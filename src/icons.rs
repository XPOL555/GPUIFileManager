//! Native file icons and thumbnails, with bounded memory.
//!
//! Views ask for an entry's icon or thumbnail while rendering. A miss queues a job
//! for the worker threads (`shell_images`) and draws a fallback; results come back in
//! batches, land in byte-budgeted LRU caches and trigger a redraw. Icons are cached
//! by system image list index, so every file of a type shares one bitmap.

use std::collections::{HashMap, HashSet, VecDeque};
use std::hash::Hash;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Condvar, Mutex, OnceLock};

use crate::fs::{Entry, SharedText};
pub use crate::shell_images::IconSize;
use crate::shell_images::{self, Bitmap};

/// Icon bitmaps: a few hundred distinct icons at most, but jumbo ones are 256 KB each.
const ICON_BUDGET: usize = 24 << 20;
/// Thumbnails for the icon views and the preview pane. Per-window picture caches share
/// the exact same `Arc<[u32]>` pixel buffer with zero duplication.
const THUMB_BUDGET: usize = 64 << 20;
/// Jobs waiting per queue. The newest are served first; the oldest are dropped.
const QUEUE_CAP: usize = 768;
/// Bounded eviction history so multi-window cursors can catch up without unbounded growth.
const EVICTION_LOG_CAP: usize = 8192;

/// Coalesces repeated worker wakeup requests so at most one UI wakeup is in flight at a time.
struct WakeGate(AtomicBool);

impl WakeGate {
    const fn new() -> Self {
        Self(AtomicBool::new(false))
    }

    fn trigger(&self, wake: impl FnOnce()) {
        if !self.0.swap(true, Ordering::AcqRel) {
            wake();
        }
    }

    fn clear(&self) {
        self.0.store(false, Ordering::Release);
    }

    #[cfg(test)]
    fn is_pending(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }
}

static WAKE: OnceLock<fn()> = OnceLock::new();
static WAKE_GATE: WakeGate = WakeGate::new();

/// Registers a callback invoked from worker threads whenever icon or thumbnail results
/// are ready to be polled.
pub fn set_wake(f: fn()) {
    let _ = WAKE.set(f);
}

fn notify_wake() {
    if let Some(wake) = WAKE.get() {
        WAKE_GATE.trigger(wake);
    }
}

const FILE_ATTRIBUTE_READONLY: u32 = 0x1;
const FILE_ATTRIBUTE_SYSTEM: u32 = 0x4;
const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x10;
const FILE_ATTRIBUTE_NORMAL: u32 = 0x80;

/// Extensions whose icon is stored in the file itself (or its target).
const OWN_ICON: &[&str] = &["exe", "lnk", "url", "ico", "cur", "ani", "scr", "msc", "cpl", "appref-ms", "website"];

/// Extensions the shell can make a thumbnail of (with the stock or common codecs).
const THUMBNAIL: &[&str] = &[
    "jpg", "jpeg", "jfif", "png", "gif", "bmp", "webp", "tif", "tiff", "ico", "heic", "heif", "avif", "jxr",
    "dng", "cr2", "cr3", "nef", "arw", "orf", "rw2", "raf", "psd", "tga", "dds", "svg", "mp4", "m4v", "mov",
    "mkv", "avi", "wmv", "webm", "mpg", "mpeg", "ts", "m2ts", "mts", "3gp", "flv", "pdf",
];

pub fn has_thumbnail(e: &Entry) -> bool {
    !e.is_dir && THUMBNAIL.contains(&e.ext.as_ref())
}

/// What decides an entry's icon: its type, or the item itself.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum IndexKey {
    Folder,
    Ext(SharedText),
    Path(PathBuf),
    /// The user's folder, with the icon of Windows' Home.
    Home,
    /// Empty or full.
    RecycleBin(bool),
}

/// How the icon of a key is found.
enum Probe {
    /// A file or a folder, maybe only by its name and attributes.
    File { path: PathBuf, attrs: u32, from_attributes: bool, overlay: bool },
    /// The user's home folder: tries Windows 11 Home / UsersFilesFolder first, then falls
    /// back to the directory's own icon and finally the stock folder icon so it never stalls at -1.
    Home(PathBuf),
    /// A stock icon (`SIID_*`).
    Stock(i32),
}

impl Probe {
    fn index(&self) -> Option<i32> {
        match self {
            Probe::File { path, attrs, from_attributes, overlay } => {
                shell_images::icon_index(path, *attrs, *from_attributes, *overlay)
            }
            Probe::Home(path) => shell_images::shell_icon_index(HOME_ICON)
                .or_else(|| shell_images::icon_index(path, FILE_ATTRIBUTE_DIRECTORY, false, false))
                .or_else(|| shell_images::stock_icon_index(SIID_FOLDER)),
            Probe::Stock(id) => shell_images::stock_icon_index(*id),
        }
    }
}

/// Windows 11's Home, else the folder of the user's files (Windows 10).
const HOME_ICON: &[&str] = &["shell:::{f874310e-b6b7-47dc-bc84-b9e6b38f5903}", "shell:UsersFilesFolder"];
const SIID_FOLDER: i32 = 3;
const SIID_RECYCLER: i32 = 31;
const SIID_RECYCLERFULL: i32 = 32;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct ThumbKey {
    path: PathBuf,
    modified_ticks: u64,
    px: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum Pending {
    Index(IndexKey),
    Image(i32, IconSize),
    Thumb(ThumbKey),
}

enum Job {
    /// Resolve the image list index of `probe`, then load its bitmap at `size`.
    Index { key: IndexKey, probe: Probe, size: IconSize },
    Image { index: i32, size: IconSize },
    Thumb(ThumbKey),
}

enum Done {
    Index { key: IndexKey, index: Option<i32>, size: IconSize, bitmap: Option<Bitmap> },
    Image { index: i32, size: IconSize, bitmap: Option<Bitmap> },
    Thumb { key: ThumbKey, bitmap: Option<Bitmap> },
}

impl Job {
    fn pending(&self) -> Pending {
        match self {
            Job::Index { key, .. } => Pending::Index(key.clone()),
            Job::Image { index, size } => Pending::Image(*index, *size),
            Job::Thumb(key) => Pending::Thumb(key.clone()),
        }
    }

    fn run(self) -> Done {
        match self {
            Job::Index { key, probe, size } => {
                // Retry once after a brief yield if Windows Shell is transiently busy
                // (e.g. concurrent COM/shell teardown or Explorer restart).
                let index = probe.index().or_else(|| {
                    std::thread::sleep(std::time::Duration::from_millis(15));
                    probe.index()
                });
                let bitmap = index.and_then(|i| shell_images::icon_bitmap(i, size));
                Done::Index { key, index, size, bitmap }
            }
            Job::Image { index, size } => Done::Image { index, size, bitmap: shell_images::icon_bitmap(index, size) },
            Job::Thumb(key) => {
                let bitmap = shell_images::thumbnail(&key.path, key.px);
                Done::Thumb { key, bitmap }
            }
        }
    }
}

/// LIFO job queue shared with the worker threads.
struct Queue {
    jobs: Mutex<VecDeque<Job>>,
    ready: Condvar,
}

impl Queue {
    fn new() -> Arc<Self> {
        Arc::new(Self { jobs: Mutex::new(VecDeque::new()), ready: Condvar::new() })
    }

    /// Queues `job`; returns the job pushed out when the queue is full.
    fn push(&self, job: Job) -> Option<Job> {
        let mut jobs = self.jobs.lock().unwrap();
        jobs.push_back(job);
        let dropped = (jobs.len() > QUEUE_CAP).then(|| jobs.pop_front()).flatten();
        self.ready.notify_one();
        dropped
    }

    fn pop(&self) -> Job {
        let mut jobs = self.jobs.lock().unwrap();
        loop {
            if let Some(job) = jobs.pop_back() {
                return job;
            }
            jobs = self.ready.wait(jobs).unwrap();
        }
    }

    fn spawn_workers(self: &Arc<Self>, name: &str, count: usize, done: &mpsc::Sender<Done>) {
        let mut ready_rxs = Vec::with_capacity(count);
        for i in 0..count {
            let (queue, done) = (self.clone(), done.clone());
            let (ready_tx, ready_rx) = mpsc::sync_channel(1);
            ready_rxs.push(ready_rx);
            std::thread::Builder::new()
                .name(format!("{name}-{i}"))
                .spawn(move || {
                    shell_images::init_worker_thread();
                    let _ = ready_tx.send(());
                    loop {
                        if done.send(queue.pop().run()).is_err() {
                            return;
                        }
                        notify_wake();
                    }
                })
                .expect("spawn icon worker");
        }
        for rx in ready_rxs {
            let _ = rx.recv();
        }
    }
}

struct Node<K, V> {
    key: K,
    value: V,
    bytes: usize,
    prev: Option<usize>,
    next: Option<usize>,
}

enum Slot<K, V> {
    Occupied(Node<K, V>),
    Vacant { next_free: Option<usize> },
}

/// Map with a byte budget that evicts the least recently used entries in O(1) time.
struct Lru<K, V> {
    map: HashMap<K, usize>,
    slots: Vec<Slot<K, V>>,
    free_head: Option<usize>,
    /// Most recently used entry.
    head: Option<usize>,
    /// Least recently used entry.
    tail: Option<usize>,
    bytes: usize,
    budget: usize,
}

impl<K: Eq + Hash + Clone, V: Clone> Lru<K, V> {
    fn new(budget: usize) -> Self {
        Self {
            map: HashMap::new(),
            slots: Vec::new(),
            free_head: None,
            head: None,
            tail: None,
            bytes: 0,
            budget,
        }
    }

    fn node(&self, idx: usize) -> &Node<K, V> {
        match &self.slots[idx] {
            Slot::Occupied(node) => node,
            Slot::Vacant { .. } => unreachable!("LRU index points to vacant slot"),
        }
    }

    fn node_mut(&mut self, idx: usize) -> &mut Node<K, V> {
        match &mut self.slots[idx] {
            Slot::Occupied(node) => node,
            Slot::Vacant { .. } => unreachable!("LRU index points to vacant slot"),
        }
    }

    fn detach(&mut self, idx: usize) {
        let (prev, next) = {
            let node = self.node_mut(idx);
            (node.prev.take(), node.next.take())
        };
        match prev {
            Some(p) => self.node_mut(p).next = next,
            None => self.head = next,
        }
        match next {
            Some(n) => self.node_mut(n).prev = prev,
            None => self.tail = prev,
        }
    }

    fn push_front(&mut self, idx: usize) {
        let old_head = self.head;
        {
            let node = self.node_mut(idx);
            node.prev = None;
            node.next = old_head;
        }
        match old_head {
            Some(h) => self.node_mut(h).prev = Some(idx),
            None => self.tail = Some(idx),
        }
        self.head = Some(idx);
    }

    fn move_to_front(&mut self, idx: usize) {
        if self.head == Some(idx) {
            return;
        }
        self.detach(idx);
        self.push_front(idx);
    }

    fn alloc_slot(&mut self, key: K, value: V, bytes: usize) -> usize {
        let node = Node { key, value, bytes, prev: None, next: None };
        if let Some(idx) = self.free_head {
            let Slot::Vacant { next_free } =
                std::mem::replace(&mut self.slots[idx], Slot::Occupied(node))
            else {
                unreachable!("LRU free list points to occupied slot");
            };
            self.free_head = next_free;
            idx
        } else {
            let idx = self.slots.len();
            self.slots.push(Slot::Occupied(node));
            idx
        }
    }

    fn pop_tail(&mut self) -> Option<V> {
        let idx = self.tail?;
        self.detach(idx);
        let Slot::Occupied(node) =
            std::mem::replace(&mut self.slots[idx], Slot::Vacant { next_free: self.free_head })
        else {
            unreachable!("LRU tail points to vacant slot");
        };
        self.free_head = Some(idx);
        self.map.remove(&node.key);
        self.bytes -= node.bytes;
        Some(node.value)
    }

    fn get(&mut self, key: &K) -> Option<V> {
        let &idx = self.map.get(key)?;
        self.move_to_front(idx);
        Some(self.node(idx).value.clone())
    }

    /// Inserts and returns what had to go to stay within budget.
    fn insert(&mut self, key: K, value: V, bytes: usize) -> Vec<V> {
        if let Some(&idx) = self.map.get(&key) {
            let old_bytes = {
                let node = self.node_mut(idx);
                let old = node.bytes;
                node.value = value;
                node.bytes = bytes;
                old
            };
            self.bytes -= old_bytes;
            self.bytes += bytes;
            self.move_to_front(idx);
        } else {
            let idx = self.alloc_slot(key.clone(), value, bytes);
            self.map.insert(key, idx);
            self.push_front(idx);
            self.bytes += bytes;
        }
        let mut evicted = Vec::new();
        if self.bytes > self.budget {
            // Evict oldest entries in O(1) each down to 3/4 of the budget.
            let target = self.budget.saturating_mul(3) / 4;
            while self.bytes > target {
                let Some(value) = self.pop_tail() else {
                    break;
                };
                evicted.push(value);
            }
        }
        evicted
    }
}

pub struct Icons {
    /// Image list index per icon key; -1 when the shell had no icon.
    index: HashMap<IndexKey, i32>,
    images: Lru<(i32, IconSize), Arc<Bitmap>>,
    /// `None`: the item has no thumbnail, use its icon.
    thumbs: Lru<ThumbKey, Option<Arc<Bitmap>>>,
    pending: HashSet<Pending>,
    icon_jobs: Arc<Queue>,
    thumb_jobs: Arc<Queue>,
    /// Monotonic eviction log `(seq, Arc::as_ptr(bitmap) as usize)` for multi-window GPU cleanup.
    evictions: VecDeque<(u64, usize)>,
    eviction_seq: u64,
    /// Monotonic counter incremented each time a batch of results is filed.
    revision: u64,
}

static ICONS: Mutex<Option<Icons>> = Mutex::new(None);
static DONE: Mutex<Option<mpsc::Receiver<Done>>> = Mutex::new(None);

fn with_icons<R>(f: impl FnOnce(&mut Icons) -> R) -> R {
    let mut slot = ICONS.lock().unwrap_or_else(|e| e.into_inner());
    f(slot.get_or_insert_with(Icons::empty))
}

impl Icons {
    fn empty() -> Self {
        Self {
            index: HashMap::new(),
            images: Lru::new(ICON_BUDGET),
            thumbs: Lru::new(THUMB_BUDGET),
            pending: HashSet::new(),
            icon_jobs: Queue::new(),
            thumb_jobs: Queue::new(),
            evictions: VecDeque::new(),
            eviction_seq: 0,
            revision: 0,
        }
    }
}

/// Starts the workers. Call once at startup.
pub fn init() {
    static STARTED: std::sync::OnceLock<()> = std::sync::OnceLock::new();
    STARTED.get_or_init(|| {
        start_workers();
    });
}

fn start_workers() {
    let (done_tx, done_rx) = mpsc::channel();
    let icon_jobs = Queue::new();
    let thumb_jobs = Queue::new();
    icon_jobs.spawn_workers("icons", 1, &done_tx);
    // Video thumbnails can take a while: two workers, apart from the icon one.
    thumb_jobs.spawn_workers("thumbnails", 2, &done_tx);
    *ICONS.lock().unwrap_or_else(|e| e.into_inner()) = Some(Icons {
        index: HashMap::new(),
        images: Lru::new(ICON_BUDGET),
        thumbs: Lru::new(THUMB_BUDGET),
        pending: HashSet::new(),
        icon_jobs,
        thumb_jobs,
        evictions: VecDeque::new(),
        eviction_seq: 0,
        revision: 0,
    });
    *DONE.lock().unwrap_or_else(|e| e.into_inner()) = Some(done_rx);
}

/// Returns pointer keys (`Arc::as_ptr(bitmap) as usize`) of bitmaps evicted from the
/// shared caches since `*cursor`, advancing `*cursor` to the latest sequence number.
/// Each window keeps its own cursor so multi-window setups never miss an eviction.
pub fn evictions_since(cursor: &mut u64) -> Vec<usize> {
    with_icons(|icons| icons.evictions_since(cursor))
}

/// Current head of the eviction log, for initializing a new window's cursor.
pub fn eviction_cursor() -> u64 {
    with_icons(|icons| icons.eviction_seq)
}

/// Monotonic counter incremented whenever a batch of icon/thumbnail results lands.
pub fn revision() -> u64 {
    with_icons(|icons| icons.revision)
}

/// Files any results that have arrived. Returns whether anything new landed, and
/// the bitmaps that left the cache (so a GPU adapter can drop them).
pub fn poll() -> Option<Vec<Arc<Bitmap>>> {
    WAKE_GATE.clear();
    let batch = {
        let slot = DONE.lock().unwrap_or_else(|e| e.into_inner());
        let rx = slot.as_ref()?;
        let first = rx.try_recv().ok()?;
        let mut batch = vec![first];
        while let Ok(more) = rx.try_recv() {
            batch.push(more);
        }
        batch
    };
    Some(with_icons(|icons| icons.file(batch)))
}

impl Icons {
    fn record_evictions(&mut self, evicted: &[Arc<Bitmap>]) {
        for bitmap in evicted {
            self.eviction_seq += 1;
            self.evictions.push_back((self.eviction_seq, Arc::as_ptr(bitmap) as usize));
        }
        if self.evictions.len() > EVICTION_LOG_CAP {
            let excess = self.evictions.len() - EVICTION_LOG_CAP;
            self.evictions.drain(..excess);
        }
    }

    fn evictions_since(&self, cursor: &mut u64) -> Vec<usize> {
        if *cursor >= self.eviction_seq {
            return Vec::new();
        }
        let start = self.evictions.partition_point(|&(seq, _)| seq <= *cursor);
        let out = self.evictions.range(start..).map(|&(_, ptr)| ptr).collect();
        *cursor = self.eviction_seq;
        out
    }

    fn file(&mut self, batch: Vec<Done>) -> Vec<Arc<Bitmap>> {
        let mut evicted = Vec::new();
        if !batch.is_empty() {
            self.revision += 1;
        }
        for done in batch {
            match done {
                Done::Index { key, index, size, bitmap } => {
                    self.pending.remove(&Pending::Index(key.clone()));
                    let Some(index) = index else {
                        // Never permanently poison built-in shell keys (`Folder`, `Home`, `RecycleBin`)
                        // on a transient shell error so the next frame can recover cleanly.
                        if !matches!(key, IndexKey::Folder | IndexKey::Home | IndexKey::RecycleBin(_)) {
                            self.index.insert(key, -1);
                        }
                        continue;
                    };
                    if self.index.len() > 8192 {
                        // Per-item keys (programs, shortcuts) accumulate while browsing.
                        self.index.retain(|k, _| !matches!(k, IndexKey::Path(_)));
                    }
                    self.index.insert(key, index);
                    if let Some(b) = bitmap {
                        let bytes = b.byte_len();
                        evicted.extend(self.images.insert((index, size), Arc::new(b), bytes));
                    }
                }
                Done::Image { index, size, bitmap } => {
                    self.pending.remove(&Pending::Image(index, size));
                    if let Some(b) = bitmap {
                        let bytes = b.byte_len();
                        evicted.extend(self.images.insert((index, size), Arc::new(b), bytes));
                    }
                }
                Done::Thumb { key, bitmap } => {
                    self.pending.remove(&Pending::Thumb(key.clone()));
                    let (image, bytes) = match bitmap {
                        Some(b) => {
                            let bytes = b.byte_len();
                            (Some(Arc::new(b)), bytes)
                        }
                        None => (None, 64),
                    };
                    evicted.extend(self.thumbs.insert(key, image, bytes).into_iter().flatten());
                }
            }
        }
        self.record_evictions(&evicted);
        evicted
    }

    fn request(&mut self, job: Job) {
        let pending = job.pending();
        if !self.pending.insert(pending) {
            return;
        }
        let queue = if matches!(job, Job::Thumb(_)) { &self.thumb_jobs } else { &self.icon_jobs };
        if let Some(dropped) = queue.push(job) {
            self.pending.remove(&dropped.pending());
        }
    }

    fn icon(&mut self, e: &Entry, size: IconSize) -> Option<Arc<Bitmap>> {
        let (key, probe) = index_key(e);
        match self.index.get(&key).copied() {
            Some(-1) => None,
            Some(index) => {
                let image = self.images.get(&(index, size));
                if image.is_none() {
                    self.request(Job::Image { index, size });
                }
                image
            }
            None => {
                self.request(Job::Index { key, probe, size });
                None
            }
        }
    }

    /// `Some(None)` when the item has no thumbnail.
    fn thumbnail(&mut self, e: &Entry, px: u32) -> Option<Option<Arc<Bitmap>>> {
        let key = ThumbKey { path: e.path(), modified_ticks: e.modified_ticks(), px };
        let thumb = self.thumbs.get(&key);
        if thumb.is_none() {
            self.request(Job::Thumb(key));
        }
        thumb
    }
}

fn index_key(e: &Entry) -> (IndexKey, Probe) {
    let own = |overlay| {
        let path = e.path();
        let probe = Probe::File { path: path.clone(), attrs: e.attrs, from_attributes: false, overlay };
        (IndexKey::Path(path), probe)
    };
    if e.is_dir {
        if e.has_path(Path::new(crate::fs::RECYCLE_BIN)) {
            let full = crate::recycle::looks_full();
            return (IndexKey::RecycleBin(full), Probe::Stock(if full { SIID_RECYCLERFULL } else { SIID_RECYCLER }));
        }
        let path = e.path();
        if crate::shell::is_home(&path) {
            return (IndexKey::Home, Probe::Home(path));
        }
        // Drives and customized folders (desktop.ini marks them read-only or system,
        // like Explorer checks) have their own icon; every other folder shares one.
        if path.parent().is_none() || e.attrs & (FILE_ATTRIBUTE_READONLY | FILE_ATTRIBUTE_SYSTEM) != 0 {
            let probe = Probe::File { path: path.clone(), attrs: e.attrs, from_attributes: false, overlay: false };
            (IndexKey::Path(path), probe)
        } else {
            (IndexKey::Folder, Probe::Stock(SIID_FOLDER))
        }
    } else if OWN_ICON.contains(&e.ext.as_ref()) {
        // Shortcuts get the arrow overlay.
        own(matches!(e.ext.as_ref(), "lnk" | "url"))
    } else {
        let probe = Probe::File {
            path: PathBuf::from(format!("file.{}", e.ext)),
            attrs: FILE_ATTRIBUTE_NORMAL,
            from_attributes: true,
            overlay: false,
        };
        (IndexKey::Ext(e.ext.clone()), probe)
    }
}

/// The entry's native icon bitmap, once loaded (asked for otherwise).
pub fn icon_bitmap(e: &Entry, size: IconSize) -> Option<Arc<Bitmap>> {
    with_icons(|icons| icons.icon(e, size))
}

/// The entry's thumbnail no larger than `px`: `Some(None)` when it has none (its icon
/// stands for it), `None` while it loads.
pub fn thumbnail_bitmap(e: &Entry, px: u32) -> Option<Option<Arc<Bitmap>>> {
    if !has_thumbnail(e) {
        return Some(None);
    }
    with_icons(|icons| icons.thumbnail(e, px))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn eviction_log_tracks_multiple_window_cursors() {
        let mut icons = Icons::empty();
        let b1 = Arc::new(Bitmap::from_pixels(1, 1, vec![0]));
        let b2 = Arc::new(Bitmap::from_pixels(1, 1, vec![1]));
        let b3 = Arc::new(Bitmap::from_pixels(1, 1, vec![2]));
        let (p1, p2, p3) = (Arc::as_ptr(&b1) as usize, Arc::as_ptr(&b2) as usize, Arc::as_ptr(&b3) as usize);

        let mut win_a = 0u64;
        let mut win_b = 0u64;

        icons.record_evictions(&[b1, b2]);
        assert_eq!(icons.evictions_since(&mut win_a), vec![p1, p2]);
        assert_eq!(win_a, 2);
        // Second call with no new evictions returns empty.
        assert!(icons.evictions_since(&mut win_a).is_empty());

        icons.record_evictions(&[b3]);
        // Window A sees only p3; Window B catches up on all three!
        assert_eq!(icons.evictions_since(&mut win_a), vec![p3]);
        assert_eq!(icons.evictions_since(&mut win_b), vec![p1, p2, p3]);
        assert_eq!(win_a, 3);
        assert_eq!(win_b, 3);
    }

    #[test]
    fn wake_coalesces_and_rearms_after_clear() {
        let gate = WakeGate::new();
        let mut count = 0usize;

        // Repeated worker notifications coalesce into a single wake callback.
        gate.trigger(|| count += 1);
        gate.trigger(|| count += 1);
        gate.trigger(|| count += 1);
        assert_eq!(count, 1);
        assert!(gate.is_pending());

        // Clearing re-arms future wakeups cleanly.
        gate.clear();
        assert!(!gate.is_pending());

        gate.trigger(|| count += 1);
        gate.trigger(|| count += 1);
        assert_eq!(count, 2);
        assert!(gate.is_pending());
    }

    #[test]
    fn lru_access_order_promotion_and_oldest_first_eviction() {
        let mut lru = Lru::new(100);
        assert!(lru.insert("a", 1, 25).is_empty());
        assert!(lru.insert("b", 2, 25).is_empty());
        assert!(lru.insert("c", 3, 25).is_empty());
        assert!(lru.insert("d", 4, 25).is_empty());
        assert_eq!(lru.bytes, 100);

        // Promote "a" and "b" so the LRU order (oldest -> newest) becomes: c, d, a, b.
        assert_eq!(lru.get(&"a"), Some(1));
        assert_eq!(lru.get(&"b"), Some(2));
        assert_eq!(lru.get(&"missing"), None);

        // Inserting "e" (25 bytes -> 125 > 100) evicts down to <= 75 bytes (3/4 of 100):
        // "c" (100) then "d" (75) must be evicted in oldest-first order.
        let evicted = lru.insert("e", 5, 25);
        assert_eq!(evicted, vec![3, 4]);
        assert_eq!(lru.bytes, 75);
        assert_eq!(lru.get(&"c"), None);
        assert_eq!(lru.get(&"d"), None);
        assert_eq!(lru.get(&"a"), Some(1));
        assert_eq!(lru.get(&"b"), Some(2));
        assert_eq!(lru.get(&"e"), Some(5));
    }

    #[test]
    fn lru_update_in_place_byte_accounting_and_promotion() {
        let mut lru = Lru::new(100);
        assert!(lru.insert("a", 1, 40).is_empty());
        assert!(lru.insert("b", 2, 40).is_empty());
        assert_eq!(lru.bytes, 80);

        // Updating "a" in place adjusts byte accounting (80 - 40 + 50 = 90) and promotes "a"
        // ahead of "b" (oldest -> newest: b, a).
        assert!(lru.insert("a", 10, 50).is_empty());
        assert_eq!(lru.bytes, 90);
        assert_eq!(lru.map.len(), 2);

        // Trigger eviction (90 + 30 = 120 > 100 -> evict down to <= 75):
        // "b" (40 bytes) is oldest, so removing "b" leaves 80 > 75, then "a" (50 bytes) leaves 30 <= 75.
        let evicted = lru.insert("c", 3, 30);
        assert_eq!(evicted, vec![2, 10]);
        assert_eq!(lru.bytes, 30);
        assert_eq!(lru.get(&"b"), None);
        assert_eq!(lru.get(&"a"), None);
        assert_eq!(lru.get(&"c"), Some(3));
    }

    #[test]
    fn lru_reuses_freed_slots_and_handles_oversized_entry() {
        let mut lru = Lru::new(60);
        for i in 0..20 {
            let _ = lru.insert(i, i, 20);
        }
        // Freed slots must be reused rather than growing `slots` linearly with total inserts.
        assert!(lru.slots.len() <= 4, "expected slot reuse, got {} slots", lru.slots.len());
        assert!(lru.bytes <= 60);

        // An entry larger than the budget evicts everything (including itself) cleanly.
        let evicted = lru.insert(999, 999, 100);
        assert_eq!(evicted.last().copied(), Some(999));
        assert_eq!(lru.bytes, 0);
        assert!(lru.map.is_empty());
        assert!(lru.head.is_none());
        assert!(lru.tail.is_none());
    }
}
