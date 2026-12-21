//! Directory listing. Pure std, no watchers, no recursion: a listing is a
//! snapshot of one folder and costs memory proportional to its entry count.

use std::cell::RefCell;
use std::cmp::Ordering;
use std::collections::HashSet;
use std::ffi::OsString;
use std::fmt;
use std::hash::{Hash, Hasher};
use std::mem::MaybeUninit;
use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

/// Cheap-to-clone UTF-8, used for interned entry extensions.
pub type SharedText = Arc<str>;

const SMALL_NAME_INLINE_MAX: usize = 22;

#[derive(Clone)]
enum SmallNameRepr {
    Inline { len: u8, buf: [u8; SMALL_NAME_INLINE_MAX] },
    Heap(Arc<str>),
}

/// Compact 24-byte UTF-8 filename string: stores names up to 22 bytes inline with zero
/// heap allocation, falling back to `Arc<str>` for longer filenames.
#[derive(Clone)]
pub struct SmallName(SmallNameRepr);

const _: () = assert!(std::mem::size_of::<SmallName>() <= 24);

impl SmallName {
    #[inline]
    pub fn as_str(&self) -> &str {
        match &self.0 {
            SmallNameRepr::Inline { len, buf } => {
                // SAFETY: `Inline` is only ever constructed from valid UTF-8 `&str` of length `<= SMALL_NAME_INLINE_MAX`.
                unsafe { std::str::from_utf8_unchecked(&buf[..usize::from(*len)]) }
            }
            SmallNameRepr::Heap(s) => s,
        }
    }
}

impl Default for SmallName {
    #[inline]
    fn default() -> Self {
        Self(SmallNameRepr::Inline { len: 0, buf: [0u8; SMALL_NAME_INLINE_MAX] })
    }
}

impl Deref for SmallName {
    type Target = str;

    #[inline]
    fn deref(&self) -> &str {
        self.as_str()
    }
}

impl AsRef<str> for SmallName {
    #[inline]
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl From<&str> for SmallName {
    #[inline]
    fn from(s: &str) -> Self {
        if s.len() <= SMALL_NAME_INLINE_MAX {
            let mut buf = [0u8; SMALL_NAME_INLINE_MAX];
            buf[..s.len()].copy_from_slice(s.as_bytes());
            Self(SmallNameRepr::Inline { len: s.len() as u8, buf })
        } else {
            Self(SmallNameRepr::Heap(Arc::from(s)))
        }
    }
}

impl From<String> for SmallName {
    #[inline]
    fn from(s: String) -> Self {
        if s.len() <= SMALL_NAME_INLINE_MAX {
            Self::from(s.as_str())
        } else {
            Self(SmallNameRepr::Heap(Arc::from(s)))
        }
    }
}

impl fmt::Debug for SmallName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(self.as_str(), f)
    }
}

impl fmt::Display for SmallName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl PartialEq for SmallName {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        self.as_str() == other.as_str()
    }
}

impl Eq for SmallName {}

impl PartialOrd for SmallName {
    #[inline]
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for SmallName {
    #[inline]
    fn cmp(&self, other: &Self) -> Ordering {
        self.as_str().cmp(other.as_str())
    }
}

impl Hash for SmallName {
    #[inline]
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.as_str().hash(state);
    }
}

/// Shared empty parent path for standalone entries (`Entry::folder`, Recycle Bin items).
pub(crate) fn empty_dir() -> Arc<PathBuf> {
    static EMPTY: OnceLock<Arc<PathBuf>> = OnceLock::new();
    EMPTY.get_or_init(|| Arc::new(PathBuf::new())).clone()
}

/// Rare per-entry metadata kept out of line so 99.9% of `Entry` values stay compact.
#[derive(Clone, Debug, Default)]
pub struct EntryExtra {
    /// Explicit full path override (used ONLY for Recycle Bin `$R…` items, `Entry::folder(path)`,
    /// or lossy non-UTF-8 OS filenames).
    pub full_path: Option<PathBuf>,
    /// In the Recycle Bin: the folder the item was deleted from. Its `modified()` is
    /// then the time it was deleted, and its `path()` the file the bin keeps it in.
    pub origin: Option<Arc<Path>>,
    /// A folder's computed size (`folder_sizes`), once known; `size` then holds its
    /// bytes too, so sorting and sums work the same for files and folders.
    pub folder_size: Option<FolderSize>,
}

impl EntryExtra {
    #[inline]
    fn is_empty(&self) -> bool {
        self.full_path.is_none() && self.origin.is_none() && self.folder_size.is_none()
    }
}

const UNIX_EPOCH_TICKS: u64 = 116_444_736_000_000_000;
const TICKS_PER_SEC: u64 = 10_000_000;

/// Converts NTFS 100 ns ticks since 1601-01-01 (`0` = `None`) to `Option<SystemTime>`.
#[inline]
pub fn ticks_to_system_time(ticks: u64) -> Option<SystemTime> {
    if ticks == 0 {
        return None;
    }
    if ticks >= UNIX_EPOCH_TICKS {
        let diff = ticks - UNIX_EPOCH_TICKS;
        let dur = Duration::new(diff / TICKS_PER_SEC, ((diff % TICKS_PER_SEC) * 100) as u32);
        UNIX_EPOCH.checked_add(dur)
    } else {
        let diff = UNIX_EPOCH_TICKS - ticks;
        let dur = Duration::new(diff / TICKS_PER_SEC, ((diff % TICKS_PER_SEC) * 100) as u32);
        UNIX_EPOCH.checked_sub(dur)
    }
}

/// Converts `Option<SystemTime>` to NTFS 100 ns ticks since 1601-01-01 (`0` = `None`).
#[inline]
pub fn system_time_to_ticks(time: Option<SystemTime>) -> u64 {
    let Some(t) = time else { return 0 };
    match t.duration_since(UNIX_EPOCH) {
        Ok(dur) => {
            let ticks = dur
                .as_secs()
                .saturating_mul(TICKS_PER_SEC)
                .saturating_add(u64::from(dur.subsec_nanos() / 100));
            UNIX_EPOCH_TICKS.saturating_add(ticks)
        }
        Err(err) => {
            let dur = err.duration();
            let ticks = dur
                .as_secs()
                .saturating_mul(TICKS_PER_SEC)
                .saturating_add(u64::from(dur.subsec_nanos() / 100));
            UNIX_EPOCH_TICKS.saturating_sub(ticks)
        }
    }
}

#[derive(Clone, Debug)]
pub struct Entry {
    pub name: SmallName,
    /// Shared parent directory for normal listings (thin 8-byte pointer, zero per-entry path duplication).
    pub dir: Arc<PathBuf>,
    pub is_dir: bool,
    pub hidden: bool,
    pub size: u64,
    /// NTFS 100 ns ticks since 1601-01-01 (`0` = `None`). Converted lazily via `modified()`.
    pub modified_ticks: u64,
    /// Lowercased extension without the dot, empty for folders.
    pub ext: SharedText,
    /// Win32 `FILE_ATTRIBUTE_*` bits (0 on other platforms).
    pub attrs: u32,
    /// Rare per-entry metadata (`full_path`, `origin`, `folder_size`), `None` for 99.9% of entries.
    pub extra: Option<Box<EntryExtra>>,
}

const _: () = assert!(std::mem::size_of::<Entry>() <= 80);

/// The size of a folder's contents, as far as the walk got.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FolderSize {
    pub bytes: u64,
    /// Something was left out: an excluded folder, or one that couldn't be read.
    pub partial: bool,
    /// The walk finished; otherwise `bytes` is a running count.
    pub done: bool,
}

/// Where the Recycle Bin is, as the shell parses it. Tabs and favorites hold it like a
/// folder; `recycle` lists it.
pub const RECYCLE_BIN: &str = "::{645FF040-5081-101B-9F08-08002B30309D}";

pub fn is_recycle_bin(path: &Path) -> bool {
    path.as_os_str() == RECYCLE_BIN
}

/// The folder above `path`; none above a drive or the Recycle Bin.
pub fn parent(path: &Path) -> Option<&Path> {
    if is_recycle_bin(path) { None } else { path.parent().filter(|p| !p.as_os_str().is_empty()) }
}

/// Extensions Explorer never shows, whatever the setting: shortcuts.
const HIDDEN_EXTENSIONS: &[&str] = &["lnk", "url", "pif", "appref-ms"];

const PHOTOS: &[&str] = &[
    "jpg", "jpeg", "jfif", "png", "gif", "bmp", "webp", "tif", "tiff", "heic", "heif", "avif", "jxr", "dng", "cr2",
    "cr3", "nef", "arw", "orf", "rw2", "raf", "srw", "pef",
];
const VIDEOS: &[&str] =
    &["mp4", "m4v", "mov", "mkv", "avi", "wmv", "webm", "mpg", "mpeg", "ts", "m2ts", "mts", "3gp", "flv"];

pub fn is_photo(e: &Entry) -> bool {
    !e.is_dir && PHOTOS.contains(&e.ext.as_ref())
}

pub fn is_video(e: &Entry) -> bool {
    !e.is_dir && VIDEOS.contains(&e.ext.as_ref())
}

/// What the cover flow view lists.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MediaFilter {
    #[default]
    All,
    PhotosAndVideos,
    Photos,
}

impl MediaFilter {
    pub const ALL: [MediaFilter; 3] = [MediaFilter::All, MediaFilter::PhotosAndVideos, MediaFilter::Photos];

    pub fn admits(self, e: &Entry) -> bool {
        match self {
            MediaFilter::All => true,
            MediaFilter::PhotosAndVideos => is_photo(e) || is_video(e),
            MediaFilter::Photos => is_photo(e),
        }
    }
}

impl Entry {
    /// A folder known only by its path (sidebar favorites, drives, tabs), without
    /// touching the disk. It is marked read-only so its icon is looked up per folder:
    /// special folders like Desktop or Downloads have their own.
    pub fn folder(path: &Path) -> Self {
        const FILE_ATTRIBUTE_READONLY: u32 = 0x1;
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| path.to_string_lossy().into_owned());
        Self {
            name: name.into(),
            dir: empty_dir(),
            is_dir: true,
            hidden: false,
            size: 0,
            modified_ticks: 0,
            ext: SharedText::default(),
            attrs: FILE_ATTRIBUTE_READONLY,
            extra: None,
        }
        .with_extra(EntryExtra { full_path: Some(path.to_path_buf()), ..Default::default() })
    }

    #[inline]
    pub fn with_extra(mut self, extra: EntryExtra) -> Self {
        self.extra = if extra.is_empty() { None } else { Some(Box::new(extra)) };
        self
    }

    #[inline]
    pub fn full_path(&self) -> Option<&Path> {
        self.extra.as_ref().and_then(|e| e.full_path.as_deref())
    }

    #[inline]
    pub fn origin(&self) -> Option<&Path> {
        self.extra.as_ref().and_then(|e| e.origin.as_deref())
    }

    #[inline]
    pub fn folder_size(&self) -> Option<FolderSize> {
        self.extra.as_ref().and_then(|e| e.folder_size)
    }

    #[inline]
    pub fn set_folder_size(&mut self, size: Option<FolderSize>) {
        match size {
            Some(s) => self.extra.get_or_insert_with(Default::default).folder_size = Some(s),
            None => {
                if let Some(extra) = self.extra.as_mut() {
                    extra.folder_size = None;
                    if extra.is_empty() {
                        self.extra = None;
                    }
                }
            }
        }
    }

    #[inline]
    pub fn modified(&self) -> Option<SystemTime> {
        ticks_to_system_time(self.modified_ticks)
    }

    #[inline]
    pub fn modified_ticks(&self) -> u64 {
        self.modified_ticks
    }

    /// Reconstructs the entry's full filesystem path with an exact pre-sized allocation.
    pub fn path(&self) -> PathBuf {
        if let Some(p) = self.full_path() {
            return p.to_path_buf();
        }
        let dir_os = self.dir.as_os_str();
        if dir_os.is_empty() {
            return PathBuf::from(self.name.as_ref());
        }
        let dir_bytes = dir_os.as_encoded_bytes();
        let needs_sep = !matches!(dir_bytes.last(), Some(b'\\' | b'/' | b':'));
        let mut p = OsString::with_capacity(dir_bytes.len() + usize::from(needs_sep) + self.name.len());
        p.push(dir_os);
        if needs_sep {
            p.push(std::path::MAIN_SEPARATOR_STR);
        }
        p.push(self.name.as_ref());
        PathBuf::from(p)
    }

    /// Zero-allocation comparison against a target path.
    pub fn has_path(&self, target: &Path) -> bool {
        if let Some(p) = self.full_path() {
            return p == target;
        }
        if self.dir.as_os_str().is_empty() {
            return target == Path::new(self.name.as_ref());
        }
        if target.file_name().and_then(|n| n.to_str()) != Some(self.name.as_ref()) {
            return false;
        }
        let Some(parent) = target.parent() else {
            return false;
        };
        if parent == self.dir.as_path() {
            return true;
        }
        // Handle UNC share roots (`\\server\share` vs `\\server\share\`) where std's
        // `Path::parent` appends a trailing `RootDir` separator.
        let pb = parent.as_os_str().as_encoded_bytes();
        let db = self.dir.as_os_str().as_encoded_bytes();
        pb.len() == db.len() + 1
            && matches!(pb.last(), Some(b'\\' | b'/'))
            && pb.starts_with(br"\\")
            && &pb[..db.len()] == db
    }

    /// The size as shown: a file's always, a folder's once computed ("1.2 GB…" while
    /// the walk runs, "≥ 1.2 GB" when something was skipped, "—" when nothing could be
    /// read). Items in the Recycle Bin have the size the bin recorded.
    pub fn size_label(&self) -> Option<String> {
        if !self.is_dir || self.origin().is_some() {
            return Some(format_size(self.size));
        }
        let s = self.folder_size()?;
        Some(match s {
            FolderSize { done: false, bytes: 0, .. } => "…".to_string(),
            FolderSize { done: false, bytes, .. } => format!("{}…", format_size(bytes)),
            FolderSize { partial: true, bytes: 0, .. } => "—".to_string(),
            FolderSize { partial: true, bytes, .. } => format!("≥ {}", format_size(bytes)),
            FolderSize { bytes, .. } => format_size(bytes),
        })
    }

    /// A Windows shortcut (`.lnk`).
    pub fn is_shortcut(&self) -> bool {
        !self.is_dir && self.ext.as_ref() == "lnk"
    }

    /// The name as listed: without the extension when extensions are hidden, and
    /// always for shortcuts, as Explorer does.
    pub fn display_name(&self, show_extensions: bool) -> &str {
        if self.is_dir || self.ext.is_empty() || (show_extensions && !HIDDEN_EXTENSIONS.contains(&self.ext.as_ref())) {
            return &self.name;
        }
        match self.name.rfind('.') {
            Some(dot) if dot > 0 => &self.name[..dot],
            _ => &self.name,
        }
    }

    /// `display_name` as a `SmallName`, without allocating when inline or when it is the whole name.
    pub fn shown_name(&self, show_extensions: bool) -> SmallName {
        let shown = self.display_name(show_extensions);
        if shown.len() == self.name.len() { self.name.clone() } else { SmallName::from(shown) }
    }
}

#[cfg(any(not(windows), test))]
fn extension(path: &Path) -> SharedText {
    path.extension().map(|e| SharedText::from(e.to_string_lossy().to_lowercase())).unwrap_or_default()
}

/// Extracts the raw extension from a filename with the exact same semantics as
/// `Path::extension()` (ignoring a single leading dot like `.gitignore`, `..`, and
/// trailing dots whose extension is empty).
#[inline]
fn raw_extension(name: &str) -> Option<&str> {
    if name == ".." {
        return None;
    }
    let dot = name.rfind('.')?;
    if dot == 0 {
        return None;
    }
    let ext = &name[dot + 1..];
    if ext.is_empty() { None } else { Some(ext) }
}

/// Lowercases and interns an entry's extension within a single directory listing so
/// thousands of files sharing an extension share one `Arc<str>` with zero extra allocations.
fn intern_ext(name: &str, cache: &mut HashSet<SharedText>, empty: &SharedText) -> SharedText {
    let Some(raw) = raw_extension(name) else {
        return empty.clone();
    };
    if raw.len() <= 24 && raw.is_ascii() {
        let mut buf = [0u8; 24];
        for (dst, &src) in buf.iter_mut().zip(raw.as_bytes()) {
            *dst = src.to_ascii_lowercase();
        }
        // SAFETY: every byte written to `buf[..raw.len()]` is ASCII (< 0x80).
        let lower = unsafe { std::str::from_utf8_unchecked(&buf[..raw.len()]) };
        if let Some(shared) = cache.get(lower) {
            return shared.clone();
        }
        let shared = SharedText::from(lower);
        cache.insert(shared.clone());
        return shared;
    }
    let lower = raw.to_lowercase();
    if let Some(shared) = cache.get(lower.as_str()) {
        return shared.clone();
    }
    let shared = SharedText::from(lower.as_str());
    cache.insert(shared.clone());
    shared
}

#[cfg(windows)]
const NT_BUF_BYTES: usize = 256 * 1024;
#[cfg(windows)]
const NT_BUF_WORDS: usize = NT_BUF_BYTES / std::mem::size_of::<u64>();

#[cfg(windows)]
thread_local! {
    /// Reusable per-thread 256 KB 8-byte aligned buffer for `NtQueryDirectoryFile` batches.
    static NT_LIST_BUF: RefCell<Vec<u64>> = const { RefCell::new(Vec::new()) };
    /// Reusable per-thread scratch buffer for unaligned UTF-16 names from `NtQueryDirectoryFile`.
    static NT_UNALIGNED_NAME: RefCell<Vec<u16>> = const { RefCell::new(Vec::new()) };
}

#[cfg(windows)]
pub fn list(dir: &Path) -> std::io::Result<Vec<Entry>> {
    use std::os::windows::ffi::{OsStrExt, OsStringExt};

    use windows::Win32::Foundation::{
        CloseHandle, ERROR_ACCESS_DENIED, ERROR_DIRECTORY, ERROR_FILE_NOT_FOUND, ERROR_NO_MORE_FILES,
        ERROR_PATH_NOT_FOUND, FILETIME, HANDLE, INVALID_HANDLE_VALUE,
    };
    use windows::Win32::Storage::FileSystem::{
        CreateFileW, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_HIDDEN, FILE_ATTRIBUTE_SYSTEM,
        FILE_FLAG_BACKUP_SEMANTICS, FILE_LIST_DIRECTORY, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
        FIND_FIRST_EX_LARGE_FETCH, FindClose, FindExInfoBasic, FindExSearchNameMatch, FindFirstFileExW,
        FindNextFileW, OPEN_EXISTING, WIN32_FIND_DATAW,
    };
    use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
    use windows::core::{PCWSTR, s, w};

    const DIR_BIT: u32 = FILE_ATTRIBUTE_DIRECTORY.0;
    const HIDDEN_MASK: u32 = FILE_ATTRIBUTE_HIDDEN.0 | FILE_ATTRIBUTE_SYSTEM.0;
    const FILE_DIRECTORY_INFORMATION_CLASS: u32 = 1;
    const STATUS_NO_MORE_FILES: i32 = 0x8000_0006u32 as i32;
    const STATUS_NO_SUCH_FILE: i32 = 0xC000_000Fu32 as i32;
    const STATUS_NOT_A_DIRECTORY: i32 = 0xC000_0103u32 as i32;

    #[repr(C)]
    struct IoStatusBlock {
        status_or_pointer: usize,
        information: usize,
    }

    #[repr(C)]
    struct FileDirectoryInformation {
        next_entry_offset: u32,
        file_index: u32,
        creation_time: i64,
        last_access_time: i64,
        last_write_time: i64,
        change_time: i64,
        end_of_file: i64,
        allocation_size: i64,
        file_attributes: u32,
        file_name_length: u32,
        file_name: [u16; 1],
    }

    const _: () = assert!(std::mem::offset_of!(FileDirectoryInformation, file_name) == 64);

    type NtQueryDirectoryFileFn = unsafe extern "system" fn(
        file_handle: *mut std::ffi::c_void,
        event: *mut std::ffi::c_void,
        apc_routine: *const std::ffi::c_void,
        apc_context: *const std::ffi::c_void,
        io_status_block: *mut IoStatusBlock,
        file_information: *mut std::ffi::c_void,
        length: u32,
        file_information_class: u32,
        return_single_entry: u8,
        file_name: *const std::ffi::c_void,
        restart_scan: u8,
    ) -> i32;

    fn nt_query_directory_file() -> Option<NtQueryDirectoryFileFn> {
        static FN: OnceLock<Option<NtQueryDirectoryFileFn>> = OnceLock::new();
        *FN.get_or_init(|| unsafe {
            let ntdll = GetModuleHandleW(w!("ntdll.dll")).ok()?;
            let proc = GetProcAddress(ntdll, s!("NtQueryDirectoryFile"))?;
            Some(std::mem::transmute::<unsafe extern "system" fn() -> isize, NtQueryDirectoryFileFn>(proc))
        })
    }

    struct FileHandle(HANDLE);
    impl Drop for FileHandle {
        fn drop(&mut self) {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }

    struct FindHandle(HANDLE);
    impl Drop for FindHandle {
        fn drop(&mut self) {
            unsafe {
                let _ = FindClose(self.0);
            }
        }
    }

    #[inline]
    fn filetime_to_ticks(ft: FILETIME) -> u64 {
        (u64::from(ft.dwHighDateTime) << 32) | u64::from(ft.dwLowDateTime)
    }

    fn build_wide_path(dir: &Path, append_wildcard: bool) -> std::io::Result<Vec<u16>> {
        let mut wide: Vec<u16> = dir.as_os_str().encode_wide().collect();
        if wide.is_empty() {
            return Err(std::io::Error::from_raw_os_error(ERROR_PATH_NOT_FOUND.0 as i32));
        }
        if wide.contains(&0) {
            return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "path contains NUL byte"));
        }

        // Preserve long paths (>= 248 UTF-16 units) when not already verbatim-prefixed.
        let has_verbatim = wide.len() >= 4
            && wide[0] == b'\\' as u16
            && wide[1] == b'\\' as u16
            && (wide[2] == b'?' as u16 || wide[2] == b'.' as u16)
            && wide[3] == b'\\' as u16;
        if !has_verbatim && wide.len() >= 248 {
            if wide.len() >= 2 && wide[0] == b'\\' as u16 && wide[1] == b'\\' as u16 {
                let mut prefixed = Vec::with_capacity(wide.len() + 10);
                prefixed.extend_from_slice(&[
                    b'\\' as u16,
                    b'\\' as u16,
                    b'?' as u16,
                    b'\\' as u16,
                    b'U' as u16,
                    b'N' as u16,
                    b'C' as u16,
                    b'\\' as u16,
                ]);
                for &u in &wide[2..] {
                    prefixed.push(if u == b'/' as u16 { b'\\' as u16 } else { u });
                }
                wide = prefixed;
            } else if wide.len() >= 3
                && wide[1] == b':' as u16
                && (wide[2] == b'\\' as u16 || wide[2] == b'/' as u16)
            {
                let mut prefixed = Vec::with_capacity(wide.len() + 6);
                prefixed.extend_from_slice(&[b'\\' as u16, b'\\' as u16, b'?' as u16, b'\\' as u16]);
                for &u in &wide {
                    prefixed.push(if u == b'/' as u16 { b'\\' as u16 } else { u });
                }
                wide = prefixed;
            }
        }

        if append_wildcard {
            let last = *wide.last().unwrap();
            if last != b'\\' as u16 && last != b'/' as u16 && last != b':' as u16 {
                wide.push(b'\\' as u16);
            }
            wide.push(b'*' as u16);
        }
        wide.push(0);
        Ok(wide)
    }

    #[inline]
    fn lossless_override(dir: &Path, raw_name: &[u16]) -> PathBuf {
        let os_name = OsString::from_wide(raw_name);
        let dir_os = dir.as_os_str();
        let dir_bytes = dir_os.as_encoded_bytes();
        let needs_sep = !dir_bytes.is_empty() && !matches!(dir_bytes.last(), Some(b'\\' | b'/' | b':'));
        let mut p = OsString::with_capacity(dir_bytes.len() + usize::from(needs_sep) + os_name.len());
        p.push(dir_os);
        if needs_sep {
            p.push("\\");
        }
        p.push(&os_name);
        PathBuf::from(p)
    }

    struct ListCtx<'a> {
        dir: &'a Path,
        dir_arc: Arc<PathBuf>,
        empty_ext: SharedText,
        ext_cache: HashSet<SharedText>,
        out: Vec<Entry>,
        ascii_buf: [u8; 260],
    }

    impl<'a> ListCtx<'a> {
        fn new(dir: &'a Path) -> Self {
            Self {
                dir,
                dir_arc: Arc::new(dir.to_path_buf()),
                empty_ext: SharedText::default(),
                ext_cache: HashSet::with_capacity(32),
                out: Vec::new(),
                ascii_buf: [0u8; 260],
            }
        }

        #[inline]
        fn push_raw(&mut self, raw_name: &[u16], attrs: u32, size: u64, modified_ticks: u64) {
            let len = raw_name.len();
            if len == 0
                || (len == 1 && raw_name[0] == b'.' as u16)
                || (len == 2 && raw_name[0] == b'.' as u16 && raw_name[1] == b'.' as u16)
            {
                return;
            }

            let is_dir = (attrs & DIR_BIT) != 0;
            let hidden = (attrs & HIDDEN_MASK) != 0;
            let size = if is_dir { 0 } else { size };

            let is_ascii = len <= self.ascii_buf.len() && {
                let mut ok = true;
                for (i, &u) in raw_name.iter().enumerate() {
                    if u < 0x80 {
                        self.ascii_buf[i] = u as u8;
                    } else {
                        ok = false;
                        break;
                    }
                }
                ok
            };

            let (name, extra, ext) = if is_ascii {
                // SAFETY: every byte in `ascii_buf[..len]` was checked `< 0x80`.
                let name_str = unsafe { std::str::from_utf8_unchecked(&self.ascii_buf[..len]) };
                let name = SmallName::from(name_str);
                let ext = if is_dir {
                    self.empty_ext.clone()
                } else {
                    intern_ext(name_str, &mut self.ext_cache, &self.empty_ext)
                };
                (name, None, ext)
            } else {
                match String::from_utf16(raw_name) {
                    Ok(s) => {
                        let ext = if is_dir {
                            self.empty_ext.clone()
                        } else {
                            intern_ext(s.as_str(), &mut self.ext_cache, &self.empty_ext)
                        };
                        (SmallName::from(s), None, ext)
                    }
                    Err(_) => {
                        // Unpaired UTF-16 surrogates: preserve lossless OsString path override.
                        let full = lossless_override(self.dir, raw_name);
                        let lossy = OsString::from_wide(raw_name).to_string_lossy().into_owned();
                        let ext = if is_dir {
                            self.empty_ext.clone()
                        } else {
                            intern_ext(&lossy, &mut self.ext_cache, &self.empty_ext)
                        };
                        let extra = Some(Box::new(EntryExtra { full_path: Some(full), ..Default::default() }));
                        (SmallName::from(lossy), extra, ext)
                    }
                }
            };

            self.out.push(Entry {
                name,
                dir: Arc::clone(&self.dir_arc),
                is_dir,
                hidden,
                size,
                modified_ticks,
                ext,
                attrs,
                extra,
            });
        }
    }

    fn list_find_first_file_ex(dir: &Path) -> std::io::Result<Vec<Entry>> {
        let pattern = build_wide_path(dir, true)?;
        let mut data = WIN32_FIND_DATAW::default();
        let handle = unsafe {
            FindFirstFileExW(
                PCWSTR(pattern.as_ptr()),
                FindExInfoBasic,
                &mut data as *mut WIN32_FIND_DATAW as *mut _,
                FindExSearchNameMatch,
                None,
                FIND_FIRST_EX_LARGE_FETCH,
            )
        };
        let handle = match handle {
            Ok(h) if h != INVALID_HANDLE_VALUE => h,
            _ => {
                let err = std::io::Error::last_os_error();
                if matches!(
                    err.raw_os_error(),
                    Some(code) if code == ERROR_FILE_NOT_FOUND.0 as i32 || code == ERROR_NO_MORE_FILES.0 as i32
                ) {
                    return Ok(Vec::new());
                }
                return Err(err);
            }
        };
        let guard = FindHandle(handle);

        let mut ctx = ListCtx::new(dir);

        loop {
            let raw_all = &data.cFileName;
            let len = raw_all.iter().position(|&u| u == 0).unwrap_or(raw_all.len());
            let size = (u64::from(data.nFileSizeHigh) << 32) | u64::from(data.nFileSizeLow);
            let modified_ticks = filetime_to_ticks(data.ftLastWriteTime);

            ctx.push_raw(&raw_all[..len], data.dwFileAttributes, size, modified_ticks);

            if unsafe { FindNextFileW(guard.0, &mut data) }.is_err() {
                let err = std::io::Error::last_os_error();
                if err.raw_os_error() == Some(ERROR_NO_MORE_FILES.0 as i32) {
                    break;
                }
                return Err(err);
            }
        }

        Ok(ctx.out)
    }

    let Some(nt_query) = nt_query_directory_file() else {
        return list_find_first_file_ex(dir);
    };

    let wide_dir = build_wide_path(dir, false)?;
    let handle = unsafe {
        CreateFileW(
            PCWSTR(wide_dir.as_ptr()),
            FILE_LIST_DIRECTORY.0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            None,
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS,
            None,
        )
    };
    let handle = match handle {
        Ok(h) if h != INVALID_HANDLE_VALUE => h,
        _ => {
            let err = std::io::Error::last_os_error();
            if matches!(
                err.raw_os_error(),
                Some(code)
                    if code == ERROR_FILE_NOT_FOUND.0 as i32
                        || code == ERROR_PATH_NOT_FOUND.0 as i32
                        || code == ERROR_ACCESS_DENIED.0 as i32
            ) {
                return Err(err);
            }
            return list_find_first_file_ex(dir);
        }
    };
    let guard = FileHandle(handle);

    let run_nt_loop = |buf: &mut [u64], unaligned_name: &mut Vec<u16>| -> std::io::Result<Option<Vec<Entry>>> {
        let mut ctx = ListCtx::new(dir);
        let mut restart_scan: u8 = 1;

        loop {
            let mut io_status = IoStatusBlock { status_or_pointer: 0, information: 0 };
            let status = unsafe {
                nt_query(
                    guard.0.0,
                    ptr::null_mut(),
                    ptr::null(),
                    ptr::null(),
                    &mut io_status,
                    buf.as_mut_ptr() as *mut std::ffi::c_void,
                    NT_BUF_BYTES as u32,
                    FILE_DIRECTORY_INFORMATION_CLASS,
                    0,
                    ptr::null(),
                    restart_scan,
                )
            };
            let was_first = restart_scan != 0;
            restart_scan = 0;

            if status == STATUS_NO_MORE_FILES || (was_first && status == STATUS_NO_SUCH_FILE) {
                break;
            }
            if status == STATUS_NOT_A_DIRECTORY {
                return Err(std::io::Error::from_raw_os_error(ERROR_DIRECTORY.0 as i32));
            }
            if status < 0 {
                if was_first {
                    return Ok(None);
                }
                return Err(std::io::Error::from_raw_os_error(status));
            }
            if io_status.information == 0 {
                break;
            }

            let limit = io_status.information.min(NT_BUF_BYTES);
            let base_ptr = buf.as_ptr() as *const u8;
            let mut offset = 0usize;

            while offset + 64 <= limit {
                // SAFETY: `offset + 64 <= limit <= NT_BUF_BYTES` and `buf` is valid for reads.
                let entry_ptr = unsafe { base_ptr.add(offset) };
                let info = unsafe { ptr::read_unaligned(entry_ptr as *const FileDirectoryInformation) };
                let name_bytes = info.file_name_length as usize;
                let name_start = offset + 64;
                if name_bytes >= 2 && name_start + name_bytes <= limit {
                    let name_len = name_bytes / 2;
                    let name_ptr = unsafe { base_ptr.add(name_start) };
                    let raw_name: &[u16] = if (name_ptr as usize).is_multiple_of(2) {
                        unsafe { std::slice::from_raw_parts(name_ptr as *const u16, name_len) }
                    } else {
                        unaligned_name.clear();
                        unaligned_name.reserve(name_len);
                        for i in 0..name_len {
                            let unit = unsafe { ptr::read_unaligned(name_ptr.add(i * 2) as *const u16) };
                            unaligned_name.push(unit);
                        }
                        unaligned_name
                    };

                    let size = info.end_of_file.max(0) as u64;
                    let modified_ticks = info.last_write_time.max(0) as u64;

                    ctx.push_raw(raw_name, info.file_attributes, size, modified_ticks);
                }

                if info.next_entry_offset == 0 {
                    break;
                }
                match offset.checked_add(info.next_entry_offset as usize) {
                    Some(next) if next > offset && next < limit => offset = next,
                    _ => break,
                }
            }
        }

        Ok(Some(ctx.out))
    };

    let result = NT_LIST_BUF.with(|buf_cell| {
        NT_UNALIGNED_NAME.with(|name_cell| {
            if let (Ok(mut buf), Ok(mut unaligned_name)) =
                (buf_cell.try_borrow_mut(), name_cell.try_borrow_mut())
            {
                if buf.len() < NT_BUF_WORDS {
                    buf.resize(NT_BUF_WORDS, 0);
                }
                run_nt_loop(&mut buf, &mut unaligned_name)
            } else {
                // Re-entrant fallback: allocate local scratch buffers.
                let mut buf = vec![0u64; NT_BUF_WORDS];
                let mut unaligned_name = Vec::new();
                run_nt_loop(&mut buf, &mut unaligned_name)
            }
        })
    })?;

    match result {
        Some(entries) => Ok(entries),
        None => {
            drop(guard);
            list_find_first_file_ex(dir)
        }
    }
}

#[cfg(not(windows))]
pub fn list(dir: &Path) -> std::io::Result<Vec<Entry>> {
    let dir_arc: Arc<PathBuf> = Arc::new(dir.to_path_buf());
    let empty_ext = SharedText::default();
    let mut ext_cache: HashSet<SharedText> = HashSet::with_capacity(32);
    let mut out = Vec::new();
    for item in std::fs::read_dir(dir)? {
        let Ok(item) = item else { continue };
        let Ok(meta) = item.metadata() else { continue };
        let file_name = item.file_name();
        let (name, extra) = match file_name.to_str() {
            Some(s) => (SmallName::from(s), None),
            None => (
                SmallName::from(file_name.to_string_lossy().as_ref()),
                Some(Box::new(EntryExtra { full_path: Some(item.path()), ..Default::default() })),
            ),
        };
        let is_dir = meta.is_dir();
        let ext = if is_dir { empty_ext.clone() } else { intern_ext(&name, &mut ext_cache, &empty_ext) };
        out.push(Entry {
            hidden: name.starts_with('.'),
            name,
            dir: Arc::clone(&dir_arc),
            is_dir,
            size: if is_dir { 0 } else { meta.len() },
            modified_ticks: system_time_to_ticks(meta.modified().ok()),
            ext,
            attrs: 0,
            extra,
        });
    }
    Ok(out)
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SortKey {
    #[default]
    Name,
    Type,
    Modified,
    Size,
}

/// Sort column and direction of a listing.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Sort {
    pub key: SortKey,
    pub descending: bool,
}

#[cfg(test)]
impl Sort {
    /// A click on `key`'s column header: the other direction on the sorted column,
    /// ascending on any other.
    pub fn clicked(self, key: SortKey) -> Self {
        Self { key, descending: self.key == key && !self.descending }
    }
}

/// Folders always come first; `descending` only flips the order inside each group.
pub fn compare(a: &Entry, b: &Entry, key: SortKey, descending: bool) -> Ordering {
    b.is_dir.cmp(&a.is_dir).then_with(|| {
        let ord = match key {
            SortKey::Name => Ordering::Equal,
            // In the Recycle Bin the type column shows where items were deleted from.
            SortKey::Type if a.origin().is_some() || b.origin().is_some() => a.origin().cmp(&b.origin()),
            SortKey::Type => a.ext.cmp(&b.ext),
            SortKey::Modified => a.modified_ticks().cmp(&b.modified_ticks()),
            SortKey::Size => a.size.cmp(&b.size),
        }
        .then_with(|| natural_cmp(&a.name, &b.name))
        .then_with(|| a.name.cmp(&b.name))
        .then_with(|| a.full_path().cmp(&b.full_path()));
        if descending { ord.reverse() } else { ord }
    })
}

/// Sorts `entries` according to `sort`. For large directories (`>= 8_192` items), runs
/// a zero-dependency parallel merge sort via `std::thread::scope`.
pub fn sort_entries(entries: &mut [Entry], sort: Sort) {
    const PARALLEL_THRESHOLD: usize = 8_192;
    const MIN_CHUNK: usize = 2_048;

    let cmp = |a: &Entry, b: &Entry| compare(a, b, sort.key, sort.descending);
    let n = entries.len();
    if n < PARALLEL_THRESHOLD {
        entries.sort_unstable_by(cmp);
        return;
    }

    let threads = std::thread::available_parallelism().map_or(1, |p| p.get()).min(8).min(n / MIN_CHUNK);
    if threads <= 1 {
        entries.sort_unstable_by(cmp);
        return;
    }

    let mut bounds: Vec<usize> = (0..=threads).map(|t| t * n / threads).collect();

    // 1. Sort each chunk in parallel.
    std::thread::scope(|scope| {
        let mut rest = &mut *entries;
        for t in 0..threads {
            let chunk_len = bounds[t + 1] - bounds[t];
            let (chunk, tail) = rest.split_at_mut(chunk_len);
            rest = tail;
            if t + 1 < threads {
                scope.spawn(move || chunk.sort_unstable_by(cmp));
            } else {
                chunk.sort_unstable_by(cmp);
            }
        }
    });

    // 2. Bottom-up parallel 2-way merge using one reusable scratch buffer (`len <= n / 2`).
    let mut scratch_vec: Vec<Entry> = Vec::with_capacity(n / 2);
    let scratch = scratch_vec.spare_capacity_mut();
    let mut next_bounds = Vec::with_capacity(bounds.len());

    while bounds.len() > 2 {
        let run_count = bounds.len() - 1;
        let pair_count = run_count / 2;

        std::thread::scope(|scope| {
            let mut entry_rest = &mut *entries;
            let mut scratch_rest = &mut *scratch;
            for p in 0..pair_count {
                let start = bounds[2 * p];
                let mid = bounds[2 * p + 1];
                let end = bounds[2 * p + 2];
                let left_len = mid - start;
                let right_len = end - mid;
                let total_len = end - start;
                let need = left_len.min(right_len);

                let (pair_slice, rest_e) = entry_rest.split_at_mut(total_len);
                entry_rest = rest_e;
                let (pair_scratch, rest_s) = scratch_rest.split_at_mut(need);
                scratch_rest = rest_s;

                if p + 1 < pair_count {
                    scope.spawn(move || merge_adjacent(pair_slice, left_len, pair_scratch, cmp));
                } else {
                    merge_adjacent(pair_slice, left_len, pair_scratch, cmp);
                }
            }
        });

        next_bounds.clear();
        for p in 0..pair_count {
            next_bounds.push(bounds[2 * p]);
        }
        if run_count % 2 == 1 {
            next_bounds.push(bounds[run_count - 1]);
        }
        next_bounds.push(n);
        std::mem::swap(&mut bounds, &mut next_bounds);
    }
}

/// Merges two adjacent sorted runs `slice[..mid]` and `slice[mid..]` in place using
/// `scratch` (which must have length `>= mid.min(slice.len() - mid)`).
/// Panic-safe and leak-free: a `Drop` guard restores any remaining scratch elements
/// back into the exact gap in `slice`.
fn merge_adjacent<T, F: Fn(&T, &T) -> Ordering>(slice: &mut [T], mid: usize, scratch: &mut [MaybeUninit<T>], cmp: F) {
    let len = slice.len();
    let right_len = len - mid;
    if mid == 0 || right_len == 0 {
        return;
    }
    if cmp(&slice[mid - 1], &slice[mid]) != Ordering::Greater {
        return;
    }

    if mid <= right_len {
        struct LeftGuard<T> {
            slice: *mut T,
            scratch: *const T,
            i: usize,
            mid: usize,
            out: usize,
        }
        impl<T> Drop for LeftGuard<T> {
            fn drop(&mut self) {
                let rem = self.mid - self.i;
                if rem > 0 {
                    unsafe {
                        ptr::copy_nonoverlapping(self.scratch.add(self.i), self.slice.add(self.out), rem);
                    }
                }
            }
        }

        let slice_ptr = slice.as_mut_ptr();
        let scratch_ptr = scratch.as_mut_ptr() as *mut T;
        unsafe {
            ptr::copy_nonoverlapping(slice_ptr, scratch_ptr, mid);
        }
        let mut g = LeftGuard { slice: slice_ptr, scratch: scratch_ptr, i: 0, mid, out: 0 };
        let mut j = mid;

        while g.i < g.mid && j < len {
            let take_left = unsafe { cmp(&*g.scratch.add(g.i), &*g.slice.add(j)) != Ordering::Greater };
            unsafe {
                if take_left {
                    ptr::copy_nonoverlapping(g.scratch.add(g.i), g.slice.add(g.out), 1);
                    g.i += 1;
                } else {
                    ptr::copy_nonoverlapping(g.slice.add(j), g.slice.add(g.out), 1);
                    j += 1;
                }
            }
            g.out += 1;
        }
        drop(g);
    } else {
        struct RightGuard<T> {
            slice: *mut T,
            scratch: *const T,
            a_rem: usize,
            b_rem: usize,
        }
        impl<T> Drop for RightGuard<T> {
            fn drop(&mut self) {
                if self.b_rem > 0 {
                    unsafe {
                        ptr::copy_nonoverlapping(self.scratch, self.slice.add(self.a_rem), self.b_rem);
                    }
                }
            }
        }

        let slice_ptr = slice.as_mut_ptr();
        let scratch_ptr = scratch.as_mut_ptr() as *mut T;
        unsafe {
            ptr::copy_nonoverlapping(slice_ptr.add(mid), scratch_ptr, right_len);
        }
        let mut g = RightGuard { slice: slice_ptr, scratch: scratch_ptr, a_rem: mid, b_rem: right_len };
        let mut out_end = len;

        while g.a_rem > 0 && g.b_rem > 0 {
            let take_left = unsafe { cmp(&*g.slice.add(g.a_rem - 1), &*g.scratch.add(g.b_rem - 1)) == Ordering::Greater };
            out_end -= 1;
            unsafe {
                if take_left {
                    g.a_rem -= 1;
                    ptr::copy_nonoverlapping(g.slice.add(g.a_rem), g.slice.add(out_end), 1);
                } else {
                    g.b_rem -= 1;
                    ptr::copy_nonoverlapping(g.scratch.add(g.b_rem), g.slice.add(out_end), 1);
                }
            }
        }
        drop(g);
    }
}

/// Case-insensitive compare where digit runs compare numerically ("file2" < "file10").
/// Zero-allocation: compares `&[u8]` slices with an ASCII fast path and falls back to
/// Unicode `char::to_lowercase()` only when a non-ASCII byte is encountered.
pub fn natural_cmp(a: &str, b: &str) -> Ordering {
    let (ab, bb) = (a.as_bytes(), b.as_bytes());
    let (mut i, mut j) = (0usize, 0usize);
    let mut tie = Ordering::Equal;

    while i < ab.len() && j < bb.len() {
        let (x, y) = (ab[i], bb[j]);
        if x.is_ascii_digit() && y.is_ascii_digit() {
            let a_start = i;
            while i < ab.len() && ab[i].is_ascii_digit() {
                i += 1;
            }
            let b_start = j;
            while j < bb.len() && bb[j].is_ascii_digit() {
                j += 1;
            }
            let na = &ab[a_start..i];
            let nb = &bb[b_start..j];
            let sa = strip_leading_zeros(na);
            let sb = strip_leading_zeros(nb);
            let ord = sa.len().cmp(&sb.len()).then_with(|| sa.cmp(sb));
            if ord != Ordering::Equal {
                return ord;
            }
            if tie == Ordering::Equal {
                // Numerically equal digit runs (e.g. "2" vs "02"): remember the first
                // length difference as a deterministic final tie-breaker if the entire
                // strings are otherwise equal.
                tie = na.len().cmp(&nb.len());
            }
        } else if x.is_ascii() && y.is_ascii() {
            let ord = x.to_ascii_lowercase().cmp(&y.to_ascii_lowercase());
            if ord != Ordering::Equal {
                return ord;
            }
            i += 1;
            j += 1;
        } else {
            let ca = a[i..].chars().next().unwrap();
            let cb = b[j..].chars().next().unwrap();
            let ord = ca.to_lowercase().cmp(cb.to_lowercase());
            if ord != Ordering::Equal {
                return ord;
            }
            i += ca.len_utf8();
            j += cb.len_utf8();
        }
    }

    (ab.len() - i).cmp(&(bb.len() - j)).then(tie)
}

#[inline]
fn strip_leading_zeros(mut s: &[u8]) -> &[u8] {
    while let Some((&b'0', rest)) = s.split_first() {
        s = rest;
    }
    s
}

/// Splits address-bar text into the folder to list and the name prefix to match:
/// `C:\Users\pa` → (`Some("C:\Users\")`, `"pa"`), `C:` → (`None`, `"C:"`).
pub fn split_for_completion(text: &str) -> (Option<&str>, &str) {
    match text.rfind(['\\', '/']) {
        Some(i) => (Some(&text[..=i]), &text[i + 1..]),
        None => (None, text),
    }
}

/// Names of the subfolders of `dir` starting with `prefix` (case-insensitive),
/// in natural order, at most `limit`. Reads one folder, like `list`.
pub fn complete_dirs(dir: &Path, prefix: &str, limit: usize) -> Vec<String> {
    let prefix = prefix.to_lowercase();
    let Ok(items) = std::fs::read_dir(dir) else { return Vec::new() };
    let mut names: Vec<String> = items
        .filter_map(Result::ok)
        .filter(|item| {
            item.file_type()
                .map(|t| t.is_dir() || (t.is_symlink() && item.path().is_dir()))
                .unwrap_or(false)
        })
        .map(|item| item.file_name().to_string_lossy().into_owned())
        .filter(|name| name.to_lowercase().starts_with(&prefix))
        .collect();
    names.sort_by(|a, b| natural_cmp(a, b));
    names.truncate(limit);
    names
}

pub fn format_size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut v = bytes as f64;
    let mut u = 0;
    while v >= 1024.0 && u < UNITS.len() - 1 {
        v /= 1024.0;
        u += 1;
    }
    if u == 0 { format!("{bytes} B") } else { format!("{v:.1} {}", UNITS[u]) }
}

pub fn format_time(t: Option<SystemTime>) -> String {
    t.map(|t| chrono::DateTime::<chrono::Local>::from(t).format("%d/%m/%Y %H:%M").to_string())
        .unwrap_or_default()
}

/// `%TEMP%` as the shell spells it: on CI it is in its 8.3 form (`RUNNER~1`), and the
/// shell hands paths back in the long one.
#[cfg(test)]
pub(crate) fn test_temp_dir() -> std::path::PathBuf {
    let temp = std::env::temp_dir();
    let long = std::fs::canonicalize(&temp).unwrap_or_else(|_| temp.clone());
    match long.to_str().and_then(|s| s.strip_prefix(r"\\?\")) {
        Some(plain) => std::path::PathBuf::from(plain),
        None => long,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn natural_order() {
        let mut v = vec!["file10", "File2", "file1", "a", "file02b"];
        v.sort_by(|a, b| natural_cmp(a, b));
        assert_eq!(v, ["a", "file1", "File2", "file02b", "file10"]);
    }

    #[test]
    fn natural_order_edge_cases() {
        // Leading zeros: suffix still beats leading-zero tie-break, and identical numeric
        // runs tie-break deterministically by length.
        assert_eq!(natural_cmp("file02a", "file2b"), Ordering::Less);
        assert_eq!(natural_cmp("file2", "file02"), Ordering::Less);
        assert_eq!(natural_cmp("file02", "file2"), Ordering::Greater);
        assert_eq!(natural_cmp("File2", "file2"), Ordering::Equal);
        assert_eq!(natural_cmp("0", "00"), Ordering::Less);
        assert_eq!(natural_cmp("000", "1"), Ordering::Less);
        assert_eq!(natural_cmp("", ""), Ordering::Equal);
        assert_eq!(natural_cmp("", "a"), Ordering::Less);

        // Huge numbers beyond u64::MAX compare without overflow.
        assert_eq!(
            natural_cmp("n99999999999999999999999999998", "n99999999999999999999999999999"),
            Ordering::Less
        );

        // Unicode case folding and mixed ASCII / non-ASCII.
        assert_eq!(natural_cmp("Éclair2", "éclair10"), Ordering::Less);
        assert_eq!(natural_cmp("Éclair", "éclair"), Ordering::Equal);
        assert_eq!(natural_cmp("k", "\u{212A}"), Ordering::Equal); // Kelvin sign -> 'k'
        assert_eq!(natural_cmp("\u{0130}", "j"), Ordering::Less); // 'İ' -> "i\u{307}" < "j"

        // Strict weak ordering check (antisymmetry + transitivity).
        let samples = [
            "file2", "file02", "file002", "file02_1", "file2_01", "file02_01", "file02a", "file2b", "file10",
            "File2", "éclair2", "Éclair10",
        ];
        for &x in &samples {
            assert_eq!(natural_cmp(x, x), Ordering::Equal);
            for &y in &samples {
                assert_eq!(natural_cmp(x, y), natural_cmp(y, x).reverse(), "{x:?} vs {y:?}");
                for &z in &samples {
                    if natural_cmp(x, y) != Ordering::Greater && natural_cmp(y, z) != Ordering::Greater {
                        assert_ne!(natural_cmp(x, z), Ordering::Greater, "{x:?} <= {y:?} <= {z:?}");
                    }
                }
            }
        }
    }

    #[test]
    fn header_clicks_flip_only_the_sorted_column() {
        let by_name = Sort::default();
        let by_size = by_name.clicked(SortKey::Size);
        assert_eq!(by_size, Sort { key: SortKey::Size, descending: false });
        assert_eq!(by_size.clicked(SortKey::Size), Sort { key: SortKey::Size, descending: true });
        assert_eq!(by_size.clicked(SortKey::Size).clicked(SortKey::Size), by_size);
        let desc = Sort { key: SortKey::Modified, descending: true };
        assert_eq!(desc.clicked(SortKey::Name), by_name);
    }

    #[test]
    fn completion_split() {
        assert_eq!(split_for_completion(r"C:\Users\pa"), (Some(r"C:\Users\"), "pa"));
        assert_eq!(split_for_completion(r"C:\Users\"), (Some(r"C:\Users\"), ""));
        assert_eq!(split_for_completion("C:"), (None, "C:"));
        assert_eq!(split_for_completion("C:/tmp/x"), (Some("C:/tmp/"), "x"));
    }

    #[test]
    fn completes_only_matching_folders() {
        let root = std::env::temp_dir().join(format!("fm-complete-{}", std::process::id()));
        for d in ["Alpha", "alps", "Beta", "alpha10", "alpha2"] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        std::fs::write(root.join("alpha.txt"), "").unwrap();
        assert_eq!(complete_dirs(&root, "AL", 10), ["Alpha", "alpha2", "alpha10", "alps"]);
        assert_eq!(complete_dirs(&root, "al", 2), ["Alpha", "alpha2"]);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn display_names_hide_extensions_like_explorer() {
        let file = |name: &str| {
            let mut e = Entry::folder(Path::new(name));
            e.is_dir = false;
            e.ext = extension(Path::new(name));
            e
        };
        assert_eq!(file("photo.JPG").display_name(true), "photo.JPG");
        assert_eq!(file("photo.JPG").display_name(false), "photo");
        assert_eq!(file("archive.tar.gz").display_name(false), "archive.tar");
        // Shortcuts never show theirs; names that are only an extension keep it.
        assert_eq!(file("Editor.lnk").display_name(true), "Editor");
        assert_eq!(file(".gitignore").display_name(false), ".gitignore");
        assert_eq!(file("README").display_name(false), "README");
        assert_eq!(Entry::folder(Path::new("dir.d")).display_name(false), "dir.d");
    }

    #[test]
    fn parents_stop_at_drives_and_the_recycle_bin() {
        assert_eq!(parent(Path::new(r"C:\a\b")), Some(Path::new(r"C:\a")));
        assert_eq!(parent(Path::new(r"C:\")), None);
        assert_eq!(parent(Path::new(RECYCLE_BIN)), None);
        assert!(is_recycle_bin(&PathBuf::from(RECYCLE_BIN)));
    }

    #[test]
    fn sizes() {
        assert_eq!(format_size(512), "512 B");
        assert_eq!(format_size(1536), "1.5 KB");
    }

    #[test]
    fn folder_size_labels() {
        let mut dir = Entry::folder(Path::new(r"C:\d"));
        assert_eq!(dir.size_label(), None);
        dir.set_folder_size(Some(FolderSize { bytes: 0, partial: false, done: false }));
        assert_eq!(dir.size_label().unwrap(), "…");
        dir.set_folder_size(Some(FolderSize { bytes: 1536, partial: false, done: false }));
        assert_eq!(dir.size_label().unwrap(), "1.5 KB…");
        dir.set_folder_size(Some(FolderSize { bytes: 1536, partial: true, done: true }));
        assert_eq!(dir.size_label().unwrap(), "≥ 1.5 KB");
        dir.set_folder_size(Some(FolderSize { bytes: 0, partial: true, done: true }));
        assert_eq!(dir.size_label().unwrap(), "—");
        dir.set_folder_size(Some(FolderSize { bytes: 1536, partial: false, done: true }));
        assert_eq!(dir.size_label().unwrap(), "1.5 KB");
        dir.set_folder_size(None);
        assert_eq!(dir.size_label(), None);
    }

    #[test]
    fn small_name_inline_heap_and_traits() {
        use std::collections::hash_map::DefaultHasher;
        let hash_of = |v: &SmallName| {
            let mut h = DefaultHasher::new();
            v.hash(&mut h);
            h.finish()
        };

        assert!(std::mem::size_of::<SmallName>() <= 24);
        assert!(std::mem::size_of::<Entry>() <= 80);

        let empty = SmallName::default();
        assert_eq!(empty.as_str(), "");
        assert!(matches!(empty.0, SmallNameRepr::Inline { len: 0, .. }));

        // Exact inline boundary: 22 bytes inline, 23 bytes heap.
        let s22 = "a".repeat(22);
        let n22 = SmallName::from(s22.as_str());
        assert!(matches!(n22.0, SmallNameRepr::Inline { len: 22, .. }));
        assert_eq!(&*n22, s22);

        let s23 = "a".repeat(23);
        let n23 = SmallName::from(s23.as_str());
        assert!(matches!(n23.0, SmallNameRepr::Heap(_)));
        assert_eq!(&*n23, s23);
        assert!(n22 < n23);

        // From<String> also inlines <= 22 bytes and shares Arc on clone for heap names.
        let from_owned_short = SmallName::from(String::from("café.txt"));
        assert!(matches!(from_owned_short.0, SmallNameRepr::Inline { .. }));
        assert_eq!(from_owned_short.to_string(), "café.txt");
        assert_eq!(format!("{from_owned_short:?}"), "\"café.txt\"");

        let from_owned_long = SmallName::from("very_long_unicode_filename_日本語.txt".to_string());
        assert!(matches!(from_owned_long.0, SmallNameRepr::Heap(_)));
        assert_eq!(from_owned_long, SmallName::from("very_long_unicode_filename_日本語.txt"));
        assert_eq!(
            hash_of(&from_owned_long),
            hash_of(&SmallName::from("very_long_unicode_filename_日本語.txt"))
        );

        // Clearing folder_size frees `extra` when no other rare field is present.
        let mut plain = Entry {
            name: SmallName::from("dir"),
            dir: empty_dir(),
            is_dir: true,
            hidden: false,
            size: 0,
            modified_ticks: 0,
            ext: SharedText::default(),
            attrs: 0,
            extra: None,
        };
        plain.set_folder_size(Some(FolderSize { bytes: 10, partial: false, done: true }));
        assert!(plain.extra.is_some());
        plain.set_folder_size(None);
        assert!(plain.extra.is_none());
    }

    #[test]
    fn ticks_round_trip_and_ordering() {
        assert_eq!(system_time_to_ticks(None), 0);
        assert_eq!(ticks_to_system_time(0), None);

        let pre_epoch = UNIX_EPOCH - Duration::new(12_345, 678_900);
        let epoch = UNIX_EPOCH;
        let post_epoch = UNIX_EPOCH + Duration::new(1_704_067_200, 123_456_700);

        let t_none = system_time_to_ticks(None);
        let t_pre = system_time_to_ticks(Some(pre_epoch));
        let t_epoch = system_time_to_ticks(Some(epoch));
        let t_post = system_time_to_ticks(Some(post_epoch));

        assert!(t_none < t_pre && t_pre < t_epoch && t_epoch < t_post);
        assert_eq!(ticks_to_system_time(t_pre), Some(pre_epoch));
        assert_eq!(ticks_to_system_time(t_epoch), Some(epoch));
        assert_eq!(ticks_to_system_time(t_post), Some(post_epoch));
    }

    #[test]
    fn extension_interning_matches_path_extension() {
        let empty = SharedText::default();
        let mut cache = HashSet::new();
        let cases = [
            "foo.txt",
            "foo.TXT",
            "a.tar.gz",
            ".gitignore",
            ".foo.bar",
            "..foo",
            "foo.",
            "README",
            ".",
            "..",
            "...",
            "a.VeryLongExtensionExceedingTwentyFourBytes",
            "doc.ÉCLAIR",
        ];
        for name in cases {
            let expected = extension(Path::new(name));
            let actual = intern_ext(name, &mut cache, &empty);
            assert_eq!(actual, expected, "mismatch for {name:?}");
        }
        // Repeated extensions share the exact same Arc allocation.
        let e1 = intern_ext("one.TXT", &mut cache, &empty);
        let e2 = intern_ext("two.txt", &mut cache, &empty);
        assert!(Arc::ptr_eq(&e1, &e2));
    }

    #[test]
    fn list_matches_read_dir() {
        let root = test_temp_dir().join(format!("fm-list-parity-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("SubFolder/nested")).unwrap();
        std::fs::create_dir_all(root.join("EmptyDir")).unwrap();
        std::fs::create_dir_all(root.join("dir.with.dots")).unwrap();
        std::fs::create_dir_all(root.join("Ünicode_Dir")).unwrap();

        std::fs::write(root.join("Alpha.TXT"), b"hello world").unwrap();
        std::fs::write(root.join("beta.txt"), b"0123456789abcdef").unwrap();
        std::fs::write(root.join("archive.tar.gz"), [42u8; 1024]).unwrap();
        std::fs::write(root.join(".gitignore"), b"target/\n").unwrap();
        std::fs::write(root.join(".hidden.conf"), b"k=v").unwrap();
        std::fs::write(root.join("README"), b"readme").unwrap();
        std::fs::write(root.join("café_日本語.PNG"), b"\x89PNG").unwrap();
        let secret = root.join("secret.dat");
        std::fs::write(&secret, b"top secret").unwrap();

        #[cfg(windows)]
        {
            use std::os::windows::ffi::OsStrExt;
            use windows::Win32::Storage::FileSystem::{FILE_ATTRIBUTE_HIDDEN, SetFileAttributesW};
            use windows::core::PCWSTR;
            let wide: Vec<u16> = secret.as_os_str().encode_wide().chain(Some(0)).collect();
            unsafe {
                SetFileAttributesW(PCWSTR(wide.as_ptr()), FILE_ATTRIBUTE_HIDDEN).unwrap();
            }
        }

        let mut fast = list(&root).unwrap();
        // Calling `list` a second time on the same thread exercises the reused thread-local NT buffer.
        let mut fast_again = list(&root).unwrap();
        let root_arc: Arc<PathBuf> = Arc::new(root.clone());
        let mut std_entries = Vec::new();
        for item in std::fs::read_dir(&root).unwrap() {
            let item = item.unwrap();
            let meta = item.metadata().unwrap();
            let path = item.path();
            let name = item.file_name().to_string_lossy().into_owned();
            let is_dir = meta.is_dir();
            #[cfg(windows)]
            let (attrs, hidden) = {
                use std::os::windows::fs::MetadataExt;
                let a = meta.file_attributes();
                (a, a & (0x2 | 0x4) != 0)
            };
            #[cfg(not(windows))]
            let (attrs, hidden) = (0u32, name.starts_with('.'));
            std_entries.push(Entry {
                name: name.into(),
                dir: Arc::clone(&root_arc),
                is_dir,
                hidden,
                size: if is_dir { 0 } else { meta.len() },
                modified_ticks: system_time_to_ticks(meta.modified().ok()),
                ext: if is_dir { SharedText::default() } else { extension(&path) },
                attrs,
                extra: None,
            });
        }

        fast.sort_by_key(|a| a.path());
        fast_again.sort_by_key(|a| a.path());
        std_entries.sort_by_key(|a| a.path());

        assert_eq!(fast.len(), std_entries.len());
        assert_eq!(fast_again.len(), std_entries.len());
        for (a, b) in fast.iter().zip(std_entries.iter()) {
            assert_eq!(a.name, b.name);
            assert_eq!(a.path(), b.path());
            assert!(a.has_path(&b.path()), "has_path failed for {:?}", a.name);
            assert!(a.extra.is_none(), "normal UTF-8 listing should keep extra=None");
            assert_eq!(a.is_dir, b.is_dir, "is_dir mismatch on {:?}", a.name);
            assert_eq!(a.hidden, b.hidden, "hidden mismatch on {:?}", a.name);
            assert_eq!(a.size, b.size, "size mismatch on {:?}", a.name);
            assert_eq!(a.ext, b.ext, "ext mismatch on {:?}", a.name);
            assert_eq!(a.attrs, b.attrs, "attrs mismatch on {:?}", a.name);
            assert_eq!(a.modified(), b.modified(), "modified mismatch on {:?}", a.name);
            assert_eq!(a.modified_ticks(), b.modified_ticks(), "modified_ticks mismatch on {:?}", a.name);
        }
        for (a, b) in fast.iter().zip(fast_again.iter()) {
            assert_eq!(a.name, b.name);
            assert_eq!(a.size, b.size);
            assert_eq!(a.modified_ticks(), b.modified_ticks());
        }

        // Verify shared parent Arc and extension interning across Alpha.TXT and beta.txt.
        let alpha = fast.iter().find(|e| e.name.as_ref() == "Alpha.TXT").unwrap();
        let beta = fast.iter().find(|e| e.name.as_ref() == "beta.txt").unwrap();
        assert!(Arc::ptr_eq(&alpha.dir, &beta.dir));
        assert!(Arc::ptr_eq(&alpha.ext, &beta.ext));

        // Empty directory returns Ok(empty).
        assert!(list(&root.join("EmptyDir")).unwrap().is_empty());
        // Missing directory and regular file return Err.
        assert!(list(&root.join("does_not_exist")).is_err());
        assert!(list(&root.join("README")).is_err());

        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn entry_has_path_handles_roots_subfolders_unc_and_overrides() {
        let make = |dir: &str, name: &str| Entry {
            name: SmallName::from(name),
            dir: Arc::new(PathBuf::from(dir)),
            is_dir: false,
            hidden: false,
            size: 0,
            modified_ticks: 0,
            ext: SharedText::default(),
            attrs: 0,
            extra: None,
        };

        // Drive root.
        let root_file = make(r"C:\", "boot.ini");
        assert_eq!(root_file.path(), PathBuf::from(r"C:\boot.ini"));
        assert!(root_file.has_path(Path::new(r"C:\boot.ini")));
        assert!(!root_file.has_path(Path::new(r"D:\boot.ini")));
        assert!(!root_file.has_path(Path::new(r"C:\other.ini")));

        // Normal subfolder (with and without trailing separator on dir/target).
        let sub = make(r"C:\Users\me", "notes.txt");
        assert_eq!(sub.path(), PathBuf::from(r"C:\Users\me\notes.txt"));
        assert!(sub.has_path(Path::new(r"C:\Users\me\notes.txt")));
        assert!(sub.has_path(Path::new(r"C:\Users\me\notes.txt\")));
        assert!(!sub.has_path(Path::new(r"C:\Users\notes.txt")));

        let sub_trailing = make(r"C:\Users\me\", "notes.txt");
        assert_eq!(sub_trailing.path(), PathBuf::from(r"C:\Users\me\notes.txt"));
        assert!(sub_trailing.has_path(Path::new(r"C:\Users\me\notes.txt")));

        // Drive-relative dir (`C:`) must not falsely match rooted `C:\foo`.
        let rel = make("C:", "foo.txt");
        assert_eq!(rel.path(), PathBuf::from("C:foo.txt"));
        assert!(rel.has_path(Path::new("C:foo.txt")));
        assert!(!rel.has_path(Path::new(r"C:\foo.txt")));

        // UNC share root without trailing backslash.
        let unc = make(r"\\server\share", "file.txt");
        assert_eq!(unc.path(), PathBuf::from(r"\\server\share\file.txt"));
        assert!(unc.has_path(Path::new(r"\\server\share\file.txt")));
        assert!(!unc.has_path(Path::new(r"\\server\other\file.txt")));

        // Standalone Entry::folder & Recycle Bin override (`full_path: Some`).
        let folder = Entry::folder(Path::new(r"C:\"));
        assert!(folder.has_path(Path::new(r"C:\")));
        assert!(!folder.has_path(Path::new(r"D:\")));

        let bin_item = Entry {
            name: SmallName::from("deleted.txt"),
            dir: empty_dir(),
            is_dir: false,
            hidden: false,
            size: 10,
            modified_ticks: 0,
            ext: SharedText::from("txt"),
            attrs: 0,
            extra: None,
        }
        .with_extra(EntryExtra {
            full_path: Some(PathBuf::from(r"C:\$Recycle.Bin\S-1\$R1234.txt")),
            origin: Some(Arc::from(Path::new(r"C:\Temp"))),
            folder_size: None,
        });
        assert!(bin_item.has_path(Path::new(r"C:\$Recycle.Bin\S-1\$R1234.txt")));
        assert!(!bin_item.has_path(Path::new(r"C:\Temp\deleted.txt")));
    }

    #[test]
    fn parallel_sort_matches_sequential_sort() {
        const COUNT: usize = 12_000;
        let exts: [SharedText; 6] = [
            SharedText::from("txt"),
            SharedText::from("png"),
            SharedText::from("rs"),
            SharedText::from("mp4"),
            SharedText::from("zip"),
            SharedText::default(),
        ];

        // Deterministic xorshift64 so the test is 100% reproducible.
        let mut state: u64 = 0x9E37_79B9_7F4A_7C15;
        let mut next_u64 = || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };

        let dir_arc: Arc<PathBuf> = Arc::new(PathBuf::from(r"C:\bench"));
        let mut base = Vec::with_capacity(COUNT);
        for i in 0..COUNT {
            let r = next_u64();
            let is_dir = (r & 0x7) == 0;
            let ext = if is_dir { SharedText::default() } else { exts[(r as usize) % exts.len()].clone() };
            let name_str = match i % 7 {
                0 => format!("File{}.{}", r % 500, ext),
                1 => format!("file0{}.{}", r % 500, ext),
                2 => format!("Éclair_{}.{}", r % 200, ext),
                3 => format!("item_{i:05}"),
                4 => format!("DUP_NAME.{}", ext),
                5 => format!("dup_name.{}", ext),
                _ => format!("doc_{}.{}", (COUNT - i) % 1000, ext),
            };
            let modified = match r % 10 {
                0 => None,
                1 => UNIX_EPOCH.checked_sub(Duration::from_secs(r % 100_000)),
                _ => Some(UNIX_EPOCH + Duration::from_secs(1_700_000_000 + (r % 10_000))),
            };
            base.push(
                Entry {
                    name: SmallName::from(name_str.as_str()),
                    dir: Arc::clone(&dir_arc),
                    is_dir,
                    hidden: (r & 0x10) != 0,
                    size: if is_dir { 0 } else { r % 50_000 },
                    modified_ticks: system_time_to_ticks(modified),
                    ext,
                    attrs: 0,
                    extra: None,
                }
                .with_extra(EntryExtra {
                    full_path: Some(PathBuf::from(format!(r"C:\bench\{i:05}_{name_str}"))),
                    ..Default::default()
                }),
            );
        }

        for key in [SortKey::Name, SortKey::Type, SortKey::Modified, SortKey::Size] {
            for descending in [false, true] {
                let sort = Sort { key, descending };
                let mut par = base.clone();
                let mut seq = base.clone();

                sort_entries(&mut par, sort);
                seq.sort_by(|a, b| compare(a, b, sort.key, sort.descending));

                assert_eq!(par.len(), seq.len());
                for (idx, (a, b)) in par.iter().zip(seq.iter()).enumerate() {
                    assert_eq!(
                        a.path(), b.path(),
                        "order mismatch at {idx} for {key:?} descending={descending}: {:?} vs {:?}",
                        a.name, b.name
                    );
                }
            }
        }
    }
}
