//! Taut window: core state (`Browser`, `Tab`, `Rows`, `PictureCache`), async I/O workers,
//! `Hosted` trait implementation, top-level layout, keyboard dispatch, and unit tests.
//!
//! UI rendering is split into three focused submodules:
//! - [`chrome`]: custom frameless titlebar, tab strip, sidebar, address bar, breadcrumbs
//! - [`views`]: file view (details/tree table, list & icon grids, Cover Flow, preview pane, status bar)
//! - [`overlays`]: unclipped Win32 floating popup menu, inline context menu fallback, settings, About, dialogs, snackbar

mod chrome;
mod overlays;
mod views;

use std::borrow::Cow;
use std::collections::{HashMap, VecDeque};
use std::num::NonZeroU16;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Once};
use std::time::{Duration, Instant};

use taut::{Align, Key, Mods, Picture, Selection, Table, Ui};

use crate::assets::IconBank;
use crate::bench;
use crate::dnd::{self, DropKind, SharedZones, SpotKey, Target, ZoneRect};
use crate::file_ops::{self, CutFiles, FileOp};
use crate::folder_sizes;
use crate::fs::{self, Entry, Sort, SortKey};
use crate::hooks::{self, HookEvent, Watch};
use crate::i18n;
use crate::icons::{self, IconSize};
use crate::recycle;
use crate::settings::Settings;
use crate::shell::{self, Drive, KnownFolder};
use crate::shell_images::Bitmap;
use crate::shell_menu::{self, Late, ShellItem, ShellMenu};
use crate::taut_flow;
use crate::taut_host::{self, DragPreviewTheme, Hosted, PopupRequest, TabCargo, TitlebarHit, WindowCommand};
use crate::theme::Palette;
use crate::update::{self, UpdateStatus};
use crate::view_mode::ViewMode;

pub(super) const TITLEBAR_HEIGHT: f32 = 34.0;
pub(super) const TAB_BAR_HEIGHT: f32 = 36.0;
pub(super) const STATUS_BAR_HEIGHT: f32 = 30.0;
pub(super) const SIDEBAR_MIN: f32 = 160.0;
pub(super) const SIDEBAR_MAX: f32 = 480.0;
pub(super) const SIDEBAR_DEFAULT: f32 = 230.0;
pub(super) const PREVIEW_WIDTH: f32 = 300.0;
pub(super) const GRID_GAP: f32 = 4.0;
pub(super) const GRID_PAD: f32 = 8.0;
pub(super) const DEFAULT_COL_WIDTHS: [f32; 4] = [380.0, 110.0, 150.0, 110.0];
/// Tab-drag payloads sit above this bit so they cannot be mistaken for a favorite index.
pub(super) const TAB_DRAG: u64 = 1 << 62;
/// Address-bar completions shown at once.
pub(super) const MAX_SUGGESTIONS: usize = 12;
/// Per-window LRU byte budget for taut `Picture` handles (64 MB).
pub(super) const PICTURE_CACHE_BUDGET: usize = 64 << 20;
/// How long the "Keep for this folder?" snackbar remains visible.
pub(super) const SNACKBAR_DURATION: Duration = Duration::from_secs(15);
/// How long transient errors remain visible in the status bar.
pub(super) const ERROR_BANNER_DURATION: Duration = Duration::from_secs(8);
/// Debounce delay before attaching the Win32 shell change watcher after navigation settles.
const REWATCH_DELAY: Duration = Duration::from_millis(50);

static NEXT_TAB_ID: AtomicU64 = AtomicU64::new(1);

fn next_tab_id() -> u64 {
    NEXT_TAB_ID.fetch_add(1, Ordering::Relaxed)
}

/// Compact 8-byte row reference for `ViewMode::Tree` (`NonZeroU16` depth enables niche layout).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum TreeRow {
    Top(u32),
    Child { parent_idx: u16, depth: NonZeroU16, index: u32 },
}

const _: () = assert!(std::mem::size_of::<TreeRow>() <= 12);

/// Compact visible-row mapping for `Tab`: zero allocation for unfiltered normal views.
#[derive(Default)]
pub(super) enum Rows {
    /// Implicit identity mapping `0..listed.len()` (0 bytes allocated, O(1) setup).
    #[default]
    All,
    /// Indices into `Tab::listed` when a search query or media filter is active (4 bytes/row).
    Filtered(Vec<u32>),
    /// Tree-mode rows referencing `listed` (`Top`) or `children[parents[parent_idx]]` (`Child`).
    Tree { parents: Vec<PathBuf>, items: Vec<TreeRow> },
}

/// Zero-allocation case-insensitive substring check for ASCII filenames and queries,
/// with an exact Unicode fallback whenever either string contains non-ASCII bytes.
fn contains_ignore_case(haystack: &str, needle_lower: &str) -> bool {
    if needle_lower.is_empty() {
        return true;
    }
    if needle_lower.is_ascii() && haystack.is_ascii() {
        let hb = haystack.as_bytes();
        let nb = needle_lower.as_bytes();
        let first_lo = nb[0];
        let first_hi = first_lo.to_ascii_uppercase();
        if first_lo == first_hi {
            return hb.windows(nb.len()).any(|w| w[0] == first_lo && w.eq_ignore_ascii_case(nb));
        }
        return hb
            .windows(nb.len())
            .any(|w| (w[0] == first_lo || w[0] == first_hi) && w.eq_ignore_ascii_case(nb));
    }
    haystack.to_lowercase().contains(needle_lower)
}

/// What to select once the folder has been listed again.
pub(super) enum Reselect {
    Keep,
    Paths(Vec<PathBuf>),
    Row(usize),
}

pub(super) struct Pending {
    pub(super) done: Receiver<Result<(), String>>,
    pub(super) reselect: Reselect,
    /// Cut files that were pasted: clear the clipboard if it still holds them.
    pub(super) clear_cut: Option<u32>,
    /// The tab that started the operation, so a later switch still reloads the right listing.
    pub(super) tab_id: u64,
    /// Whether this operation may change the Recycle Bin's empty/full state.
    pub(super) touches_bin: bool,
}

enum ListJob {
    Folder {
        tab_id: u64,
        generation: u64,
        folder: PathBuf,
        sort: Sort,
        record: bool,
        reselect: Reselect,
    },
    Child {
        tab_id: u64,
        generation: u64,
        parent: PathBuf,
    },
    DropEntries(Vec<Entry>),
}

pub(super) enum ListResult {
    Folder {
        tab_id: u64,
        generation: u64,
        folder: PathBuf,
        record: bool,
        reselect: Reselect,
        sorted_by: Sort,
        result: Result<Vec<Entry>, String>,
    },
    Child {
        tab_id: u64,
        generation: u64,
        parent: PathBuf,
        result: Result<Vec<Entry>, String>,
    },
}

pub(super) struct Rename {
    pub(super) path: PathBuf,
    pub(super) name: String,
    /// Hidden extension kept off the editor, as Explorer does.
    pub(super) suffix: String,
    pub(super) stem: usize,
    pub(super) focus: bool,
    pub(super) was_focused: bool,
}

pub(super) struct Taken {
    pub(super) path: PathBuf,
    pub(super) name: String,
    pub(super) free: String,
}

/// The first click of a sidebar double-click, so the second can put the tab back.
pub(super) struct SidebarClick {
    pub(super) path: PathBuf,
    pub(super) tab_id: u64,
    pub(super) folder: PathBuf,
    pub(super) back: Vec<PathBuf>,
    pub(super) forward: Vec<PathBuf>,
    pub(super) filter: String,
}

/// Active Cover Flow horizontal drag state (tracks `pressed_prev` so `start_x` never resets).
#[derive(Clone, Copy, Debug)]
pub(super) struct FlowDrag {
    pub(super) start_x: f32,
    pub(super) start_pos: f32,
    pub(super) moved: bool,
    pub(super) pressed_prev: bool,
}

/// Rubber-band marquee selection state for file views.
#[derive(Clone, Debug)]
pub(super) struct MarqueeState {
    pub(super) start: taut::Point,
    pub(super) current: taut::Point,
    pub(super) base: Selection,
    pub(super) active: bool,
}

/// Logical rects inside the custom 34px titlebar used by `Hosted::titlebar_hit`.
#[derive(Clone, Debug, Default)]
pub(super) struct TitlebarRects {
    pub(super) bar: taut::Rect,
    pub(super) min_btn: taut::Rect,
    pub(super) max_btn: taut::Rect,
    pub(super) close_btn: taut::Rect,
    /// Interactive buttons inside the titlebar (menu button, sidebar toggle, etc.).
    pub(super) interactive: Vec<taut::Rect>,
}

impl TitlebarRects {
    pub(super) fn clear(&mut self) {
        self.bar = taut::Rect::EMPTY;
        self.min_btn = taut::Rect::EMPTY;
        self.max_btn = taut::Rect::EMPTY;
        self.close_btn = taut::Rect::EMPTY;
        self.interactive.clear();
    }

    pub(super) fn hit(&self, x: f32, y: f32) -> TitlebarHit {
        let p = taut::geom::pt(x, y);
        if self.bar.is_empty() || !self.bar.contains(p) {
            return TitlebarHit::Client;
        }
        if !self.close_btn.is_empty() && self.close_btn.contains(p) {
            return TitlebarHit::CloseButton;
        }
        if !self.max_btn.is_empty() && self.max_btn.contains(p) {
            return TitlebarHit::MaxButton;
        }
        if !self.min_btn.is_empty() && self.min_btn.contains(p) {
            return TitlebarHit::MinButton;
        }
        if self.interactive.iter().any(|r| !r.is_empty() && r.contains(p)) {
            return TitlebarHit::Client;
        }
        TitlebarHit::Caption
    }
}

/// Which per-folder preference the snackbar or keep-menu operates on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum KeepPref {
    Sort,
    View,
}

/// One-time snackbar offering to keep a sorting or view for the current folder.
#[derive(Clone, Debug)]
pub(super) struct Snackbar {
    pub(super) pref: KeepPref,
    pub(super) folder: PathBuf,
    pub(super) shown_at: Instant,
    pub(super) expires_at: Instant,
}

/// Inline context menu kind (used as headless `Trial` fallback when `hwnd == 0`).
#[derive(Clone, Debug)]
pub(super) enum MenuKind {
    Items,
    Background,
    Sidebar { path: PathBuf, favorite: bool },
}

/// All 7 Windows 11 pop-out context menu kinds rendered via `taut_host`'s floating popup window.
#[derive(Clone, Debug)]
pub(super) enum PopupMenuKind {
    Selection,
    Background,
    Sidebar { path: PathBuf, favorite: bool },
    Bin { sidebar: bool, selected: bool },
    HeaderSort,
    ViewKeep,
    CoverFlow,
}

/// Active unclipped Win32 floating popup menu state.
#[derive(Clone, Debug)]
pub(super) struct PopupMenuState {
    pub(super) kind: PopupMenuKind,
    pub(super) anchor: shell::ScreenPoint,
    pub(super) width: f32,
    pub(super) height: f32,
    pub(super) open_submenu: Option<usize>,
    pub(super) highlighted: Option<usize>,
}

/// Per-window 64 MB LRU cache mapping shared `Arc<Bitmap>` pointer addresses to taut `Picture`s.
pub(super) struct PictureCache {
    entries: HashMap<usize, (Picture, usize, u64)>,
    bytes: usize,
    tick: u64,
    budget: usize,
    dropped: Vec<Picture>,
}

impl Default for PictureCache {
    fn default() -> Self {
        Self::new(PICTURE_CACHE_BUDGET)
    }
}

impl PictureCache {
    pub(super) fn new(budget: usize) -> Self {
        Self { entries: HashMap::new(), bytes: 0, tick: 0, budget, dropped: Vec::new() }
    }

    pub(super) fn get_or_insert(&mut self, ui: &mut Ui, bitmap: &Arc<Bitmap>) -> Picture {
        let key = Arc::as_ptr(bitmap) as usize;
        self.tick = self.tick.wrapping_add(1);
        let tick = self.tick;
        if let Some((pic, _, used)) = self.entries.get_mut(&key) {
            *used = tick;
            return *pic;
        }
        let pic = ui.add_shared_picture(bitmap.width as usize, bitmap.shared_pixels());
        let bytes = bitmap.byte_len();
        self.entries.insert(key, (pic, bytes, tick));
        self.bytes = self.bytes.saturating_add(bytes);
        if self.bytes > self.budget {
            let target = self.budget / 4 * 3;
            let mut by_age: Vec<(u64, usize)> = self
                .entries
                .iter()
                .filter(|&(&k, _)| k != key)
                .map(|(&k, &(_, _, used))| (used, k))
                .collect();
            by_age.sort_unstable_by_key(|(used, _)| *used);
            for (_, old_key) in by_age {
                if self.bytes <= target {
                    break;
                }
                if let Some((old_pic, old_bytes, _)) = self.entries.remove(&old_key) {
                    self.bytes = self.bytes.saturating_sub(old_bytes);
                    self.dropped.push(old_pic);
                }
            }
        }
        pic
    }

    pub(super) fn remove_keys(&mut self, keys: &[usize]) {
        for &key in keys {
            if let Some((pic, bytes, _)) = self.entries.remove(&key) {
                self.bytes = self.bytes.saturating_sub(bytes);
                self.dropped.push(pic);
            }
        }
    }

    pub(super) fn flush_dropped(&mut self, ui: &mut Ui) {
        for pic in self.dropped.drain(..) {
            ui.drop_picture(pic);
        }
    }

    #[cfg(test)]
    pub(super) fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    #[cfg(test)]
    pub(super) fn bytes(&self) -> usize {
        self.bytes
    }
}

/// One folder in the window: zero-clone listing, history, filter, tree expansion, and in-place rename.
pub(super) struct Tab {
    pub(super) id: u64,
    pub(super) folder: PathBuf,
    /// The folder as listed, after hidden-file rules.
    pub(super) listed: Vec<Entry>,
    /// The `Sort` order `listed` is currently sorted in, if already sorted (avoids redundant UI-thread re-sorting).
    pub(super) listed_sort: Option<Sort>,
    /// Listings of expanded folders (tree mode only). Collapsing drops them.
    pub(super) children: HashMap<PathBuf, Vec<Entry>>,
    /// Visible row mapping into `listed` and `children` (zero-allocation `Rows::All` in normal views).
    pub(super) rows: Rows,
    /// Cached top-level (`depth == 0`) visible folder count, computed in `apply_view()`.
    pub(super) dir_count: usize,
    /// Cached top-level (`depth == 0`) visible file count, computed in `apply_view()`.
    pub(super) file_count: usize,
    /// True while an async directory listing is in flight for this tab.
    pub(super) loading: bool,
    /// Monotonic listing generation for discarding stale async results.
    pub(super) list_gen: u64,
    pub(super) table: Table,
    pub(super) col_widths: [f32; 4],
    pub(super) selection: Selection,
    /// Independent keyboard cursor for `Ctrl+Arrow` / `Ctrl+Space`.
    pub(super) cursor: Option<usize>,
    pub(super) sort: Sort,
    /// Last sorting picked manually in this tab (restored when leaving a folder with saved prefs).
    pub(super) picked_sort: Sort,
    pub(super) view: ViewMode,
    /// Last view mode picked manually in this tab (restored when leaving a folder with saved prefs).
    pub(super) picked_view: ViewMode,
    pub(super) error: Option<String>,
    pub(super) back: Vec<PathBuf>,
    pub(super) forward: Vec<PathBuf>,
    pub(super) path: String,
    pub(super) editing_path: bool,
    pub(super) focus_path: bool,
    pub(super) completions: Vec<PathBuf>,
    pub(super) suggestion_ix: Option<usize>,
    pub(super) filter: String,
    pub(super) focus_filter: bool,
    pub(super) rename: Option<Rename>,
    pub(super) taken: Option<Taken>,
    pub(super) flow_pos: f32,
    pub(super) flow_target: f32,
    pub(super) flow_last_step: Option<Instant>,
    pub(super) flow_drag: Option<FlowDrag>,
    pub(super) flow_fling: taut_flow::FlingTracker,
    pub(super) flow_buf: Vec<u32>,
    pub(super) flow_picture: Option<Picture>,
    /// Size, position bits and cover stamp of the picture last painted.
    pub(super) flow_key: Option<(usize, usize, u32, u64)>,
    pub(super) flow_hits: Vec<(usize, f32, f32, f32, f32)>,
    pub(super) flow_wheel_accum: f32,
    pub(super) wheel_zoom_accum: f32,
    pub(super) marquee: Option<MarqueeState>,
}

impl Tab {
    fn empty_for(folder: &Path) -> Self {
        let settings = Settings::current();
        let picked_view = settings.view_mode;
        let picked_sort = settings.sort;
        let prefs = settings.folder(folder);
        let view = prefs.view.unwrap_or(picked_view);
        let sort = prefs.sort.unwrap_or(picked_sort);
        let mut tab = Self {
            id: next_tab_id(),
            folder: PathBuf::new(),
            listed: Vec::new(),
            listed_sort: None,
            children: HashMap::new(),
            rows: Rows::All,
            dir_count: 0,
            file_count: 0,
            loading: false,
            list_gen: 0,
            table: Table::default(),
            col_widths: DEFAULT_COL_WIDTHS,
            selection: Selection::default(),
            cursor: None,
            sort,
            picked_sort,
            view,
            picked_view,
            error: None,
            back: Vec::new(),
            forward: Vec::new(),
            path: folder.display().to_string(),
            editing_path: false,
            focus_path: false,
            completions: Vec::new(),
            suggestion_ix: None,
            filter: String::new(),
            focus_filter: false,
            rename: None,
            taken: None,
            flow_pos: 0.0,
            flow_target: 0.0,
            flow_last_step: None,
            flow_drag: None,
            flow_fling: taut_flow::FlingTracker::new(),
            flow_buf: Vec::new(),
            flow_picture: None,
            flow_key: None,
            flow_hits: Vec::new(),
            flow_wheel_accum: 0.0,
            wheel_zoom_accum: 0.0,
            marquee: None,
        };
        tab.sync_table_sort();
        tab
    }

    pub(super) fn open(folder: PathBuf) -> Self {
        let mut tab = Self::empty_for(&folder);
        tab.navigate(folder, false);
        tab
    }

    pub(super) fn open_pending(folder: PathBuf) -> Self {
        let mut tab = Self::empty_for(&folder);
        tab.folder = folder;
        tab.path = tab.folder.display().to_string();
        tab.loading = true;
        tab
    }

    pub(super) fn from_cargo(cargo: TabCargo) -> Self {
        let mut tab = Self::open(cargo.folder);
        tab.back = cargo.back;
        tab.forward = cargo.forward;
        tab.sort = cargo.sort;
        tab.picked_sort = cargo.sort;
        tab.filter = cargo.filter;
        tab.view = cargo.view;
        tab.picked_view = cargo.view;
        tab.sync_table_sort();
        tab.apply_view();
        tab
    }

    pub(super) fn from_cargo_pending(cargo: TabCargo) -> Self {
        let mut tab = Self::open_pending(cargo.folder);
        tab.back = cargo.back;
        tab.forward = cargo.forward;
        tab.sort = cargo.sort;
        tab.picked_sort = cargo.sort;
        tab.filter = cargo.filter;
        tab.view = cargo.view;
        tab.picked_view = cargo.view;
        tab.sync_table_sort();
        tab
    }

    pub(super) fn cargo(&self) -> TabCargo {
        TabCargo {
            folder: self.folder.clone(),
            back: self.back.clone(),
            forward: self.forward.clone(),
            filter: self.filter.clone(),
            sort: self.sort,
            view: self.view,
        }
    }

    pub(super) fn view(&self) -> ViewMode {
        self.view
    }

    pub(super) fn title(&self) -> String {
        folder_name(&self.folder)
    }

    pub(super) fn row_count(&self) -> usize {
        match &self.rows {
            Rows::All => self.listed.len(),
            Rows::Filtered(indices) => indices.len(),
            Rows::Tree { items, .. } => items.len(),
        }
    }

    pub(super) fn entry(&self, row: usize) -> Option<&Entry> {
        match &self.rows {
            Rows::All => self.listed.get(row),
            Rows::Filtered(indices) => self.listed.get(*indices.get(row)? as usize),
            Rows::Tree { parents, items } => match *items.get(row)? {
                TreeRow::Top(i) => self.listed.get(i as usize),
                TreeRow::Child { parent_idx, index, .. } => {
                    let parent = parents.get(usize::from(parent_idx))?;
                    self.children.get(parent)?.get(index as usize)
                }
            },
        }
    }

    pub(super) fn row_depth(&self, row: usize) -> u16 {
        match &self.rows {
            Rows::Tree { items, .. } => match items.get(row) {
                Some(TreeRow::Child { depth, .. }) => depth.get(),
                _ => 0,
            },
            _ => 0,
        }
    }

    pub(super) fn entries_iter(&self) -> impl Iterator<Item = &Entry> {
        (0..self.row_count()).filter_map(|row| self.entry(row))
    }

    pub(super) fn sync_table_sort(&mut self) {
        let column = match self.sort.key {
            SortKey::Name => 0,
            SortKey::Size => 1,
            SortKey::Modified => 2,
            SortKey::Type => 3,
        };
        self.table.sort = vec![(column, self.sort.descending)];
    }

    pub(super) fn apply_folder_prefs(&mut self, settings: &Settings) {
        let prefs = settings.folder(&self.folder);
        self.view = prefs.view.unwrap_or(self.picked_view);
        self.sort = prefs.sort.unwrap_or(self.picked_sort);
        self.sync_table_sort();
    }

    pub(super) fn navigate(&mut self, folder: PathBuf, record: bool) {
        if folder == self.folder && !self.listed.is_empty() {
            self.reload(Reselect::Keep);
            return;
        }
        match list_visible(&folder) {
            Ok(listed) => {
                let _ = self.finish_navigate(folder, listed, None, record);
            }
            Err(err) => self.error = Some(err),
        }
    }

    fn finish_navigate(
        &mut self,
        folder: PathBuf,
        listed: Vec<Entry>,
        sorted_by: Option<Sort>,
        record: bool,
    ) -> Vec<Entry> {
        if record && !self.folder.as_os_str().is_empty() {
            self.back.push(self.folder.clone());
            self.forward.clear();
        }
        self.folder = folder;
        let old = std::mem::replace(&mut self.listed, listed);
        self.listed_sort = sorted_by;
        self.filter.clear();
        self.rename = None;
        self.children.clear();
        self.cursor = None;
        self.loading = false;
        let settings = Settings::current();
        self.apply_folder_prefs(&settings);
        self.apply_view();
        self.path = self.folder.display().to_string();
        self.editing_path = false;
        self.error = None;
        old
    }

    pub(super) fn reload(&mut self, reselect: Reselect) {
        let keep = self.selected_paths();
        match list_visible(&self.folder) {
            Ok(listed) => {
                self.listed = listed;
                self.listed_sort = None;
                if self.view == ViewMode::Tree {
                    let paths: Vec<PathBuf> = self.children.keys().cloned().collect();
                    for path in paths {
                        match list_visible(&path) {
                            Ok(listed) => {
                                self.children.insert(path, listed);
                            }
                            Err(_) => {
                                self.children.remove(&path);
                            }
                        }
                    }
                }
                self.loading = false;
                self.apply_view();
                self.apply_reselect(reselect, &keep);
                self.error = None;
            }
            Err(err) => self.error = Some(err),
        }
    }

    fn apply_reselect(&mut self, reselect: Reselect, keep: &[PathBuf]) {
        let len = self.row_count();
        match reselect {
            Reselect::Keep => self.restore_selection(keep),
            Reselect::Paths(paths) => self.restore_selection(&paths),
            Reselect::Row(row) if len > 0 => {
                let row = row.min(len - 1);
                self.selection = Selection::default();
                self.selection.add(row..row + 1);
                self.cursor = Some(row);
            }
            Reselect::Row(_) => {
                self.cursor = None;
            }
        }
    }

    /// Rebuilds compact `rows` and cached top-level `dir_count`/`file_count`.
    /// Unfiltered non-Tree views use zero-allocation `Rows::All` with O(log N) folder counting.
    /// In tree mode, keeps any non-matching parent folder when an expanded descendant matches `filter`.
    pub(super) fn apply_view(&mut self) {
        let query = if self.filter.is_empty() { String::new() } else { self.filter.to_lowercase() };
        let media = if self.view == ViewMode::CoverFlow {
            Settings::current().media_filter
        } else {
            fs::MediaFilter::All
        };
        if self.view == ViewMode::Tree {
            let mut parents = Vec::new();
            let mut items = Vec::with_capacity(self.listed.len());
            let ctx = TreeFilter {
                listed: &self.listed,
                children: &self.children,
                sort: self.sort,
                query: &query,
                media,
            };
            push_tree_level(&mut parents, &mut items, &ctx, None, 0);
            let mut dirs = 0usize;
            let mut files = 0usize;
            for item in &items {
                if let TreeRow::Top(i) = *item
                    && let Some(e) = self.listed.get(i as usize)
                {
                    if e.is_dir {
                        dirs += 1;
                    } else {
                        files += 1;
                    }
                }
            }
            self.rows = Rows::Tree { parents, items };
            self.dir_count = dirs;
            self.file_count = files;
        } else {
            if self.listed_sort != Some(self.sort) {
                fs::sort_entries(&mut self.listed, self.sort);
                self.listed_sort = Some(self.sort);
            }
            if query.is_empty() && media == fs::MediaFilter::All {
                // `fs::compare` always partitions `is_dir == true` before `is_dir == false`.
                let dirs = self.listed.partition_point(|e| e.is_dir);
                self.rows = Rows::All;
                self.dir_count = dirs;
                self.file_count = self.listed.len() - dirs;
            } else {
                let mut indices = Vec::new();
                let mut dirs = 0usize;
                let mut files = 0usize;
                for (i, e) in self.listed.iter().enumerate() {
                    if (query.is_empty() || contains_ignore_case(&e.name, &query))
                        && media.admits(e)
                        && let Ok(idx) = u32::try_from(i)
                    {
                        indices.push(idx);
                        if e.is_dir {
                            dirs += 1;
                        } else {
                            files += 1;
                        }
                    }
                }
                self.rows = Rows::Filtered(indices);
                self.dir_count = dirs;
                self.file_count = files;
            }
        }

        let len = self.row_count();
        self.selection = Selection::default();
        if len == 0 {
            self.cursor = None;
        } else if let Some(c) = self.cursor {
            self.cursor = Some(c.min(len - 1));
        }
    }

    pub(super) fn collapse_folder(&mut self, path: &Path) {
        self.children.remove(path);
        self.children.retain(|child, _| !child.starts_with(path));
        let keep = self.selected_paths();
        self.apply_view();
        self.restore_selection(&keep);
    }

    pub(super) fn toggle_folder_sync(&mut self, path: PathBuf) {
        if self.children.contains_key(&path) {
            self.collapse_folder(&path);
            return;
        }
        if let Ok(listed) = list_visible(&path) {
            let keep = self.selected_paths();
            self.children.insert(path, listed);
            self.apply_view();
            self.restore_selection(&keep);
        }
    }

    pub(super) fn set_view(&mut self, mode: ViewMode) -> bool {
        if self.view == mode {
            return false;
        }
        let keep = self.selected_paths();
        self.view = mode;
        self.picked_view = mode;
        if mode != ViewMode::Tree {
            self.children.clear();
        }
        self.apply_view();
        self.restore_selection(&keep);
        if mode == ViewMode::CoverFlow {
            let selected = self.selection.iter().next().unwrap_or(0) as f32;
            self.flow_pos = selected;
            self.flow_target = selected;
            self.flow_last_step = None;
        }
        Settings::apply(|settings| settings.view_mode = mode);
        true
    }

    pub(super) fn restore_selection(&mut self, keep: &[PathBuf]) {
        self.selection = Selection::default();
        if keep.is_empty() {
            return;
        }
        for row in 0..self.row_count() {
            let matched = self.entry(row).is_some_and(|entry| keep.iter().any(|path| entry.has_path(path)));
            if matched {
                self.selection.add(row..row + 1);
            }
        }
        if let Some(first) = self.selection.iter().next() {
            self.cursor = Some(first);
        }
    }

    pub(super) fn selected_paths(&self) -> Vec<PathBuf> {
        self.selection.iter().filter_map(|row| self.entry(row).map(Entry::path)).collect()
    }

    pub(super) fn selected_entries(&self) -> Vec<Entry> {
        self.selection.iter().filter_map(|row| self.entry(row).cloned()).collect()
    }

    pub(super) fn begin_edit_path(&mut self) {
        self.editing_path = true;
        self.focus_path = true;
        self.path = self.folder.display().to_string();
        self.suggestion_ix = None;
    }

    pub(super) fn cancel_edit_path(&mut self) {
        self.editing_path = false;
        self.focus_path = false;
        self.path = self.folder.display().to_string();
        self.completions.clear();
        self.suggestion_ix = None;
    }

    pub(super) fn start_rename(&mut self, entry: &Entry) {
        let settings = Settings::current();
        let name = entry.display_name(settings.show_extensions).to_string();
        let suffix = entry.name[name.len()..].to_string();
        let stem = if suffix.is_empty() { file_ops::stem_len(&name, entry.is_dir) } else { name.len() };
        let entry_path = entry.path();
        self.selection = Selection::default();
        let found = self.entries_iter().position(|e| e.has_path(&entry_path));
        if let Some(row) = found {
            self.selection.add(row..row + 1);
            self.cursor = Some(row);
        }
        self.rename = Some(Rename {
            path: entry_path,
            name,
            suffix,
            stem,
            focus: true,
            was_focused: false,
        });
    }

    pub(super) fn rename_selected(&mut self) {
        if fs::is_recycle_bin(&self.folder) {
            return;
        }
        let entry = self
            .table
            .focused_cell
            .and_then(|[row, _]| self.selection.contains(row).then(|| self.entry(row)).flatten())
            .or_else(|| {
                (self.selection.len() == 1)
                    .then(|| self.selection.iter().next())
                    .flatten()
                    .and_then(|row| self.entry(row))
            })
            .cloned();
        if let Some(entry) = entry {
            self.start_rename(&entry);
        }
    }

    pub(super) fn new_folder(&mut self) {
        if fs::is_recycle_bin(&self.folder) {
            return;
        }
        let base = i18n::strings().new_folder;
        let path = self.folder.join(file_ops::unique_name(&self.folder, base, true));
        match std::fs::create_dir(&path) {
            Ok(()) => {
                self.reload(Reselect::Paths(vec![path.clone()]));
                let created = self.entries_iter().find(|e| e.has_path(&path)).cloned();
                if let Some(entry) = created {
                    self.start_rename(&entry);
                }
            }
            Err(err) => self.error = Some(err.to_string()),
        }
    }
}

struct TreeFilter<'a> {
    listed: &'a [Entry],
    children: &'a HashMap<PathBuf, Vec<Entry>>,
    sort: Sort,
    query: &'a str,
    media: fs::MediaFilter,
}

fn push_tree_level(
    parents: &mut Vec<PathBuf>,
    items: &mut Vec<TreeRow>,
    ctx: &TreeFilter<'_>,
    parent: Option<&PathBuf>,
    depth: u16,
) -> bool {
    let (list, child_meta) = match parent {
        None => (ctx.listed, None),
        Some(p) => {
            let Some(l) = ctx.children.get(p) else { return false };
            let Some(nz_depth) = NonZeroU16::new(depth) else { return false };
            let Ok(parent_idx) = u16::try_from(parents.len()) else { return false };
            (l.as_slice(), Some((p, parent_idx, nz_depth)))
        }
    };
    let parents_mark = parents.len();
    if let Some((p, _, _)) = child_meta {
        parents.push(p.clone());
    }
    let mut order: Vec<u32> = (0..list.len() as u32).filter(|&i| ctx.media.admits(&list[i as usize])).collect();
    order.sort_by(|&a, &b| fs::compare(&list[a as usize], &list[b as usize], ctx.sort.key, ctx.sort.descending));

    let mut any = false;
    for i in order {
        let e = &list[i as usize];
        let mark = items.len();
        match child_meta {
            None => items.push(TreeRow::Top(i)),
            Some((_, parent_idx, nz_depth)) => {
                items.push(TreeRow::Child { parent_idx, depth: nz_depth, index: i });
            }
        }
        let mut keep = ctx.query.is_empty() || contains_ignore_case(&e.name, ctx.query);
        if e.is_dir
            && !ctx.children.is_empty()
            && let Some(next_depth) = depth.checked_add(1)
        {
            let child_path = e.path();
            if ctx.children.contains_key(&child_path)
                && push_tree_level(parents, items, ctx, Some(&child_path), next_depth)
            {
                keep = true;
            }
        }
        if keep {
            any = true;
        } else {
            items.truncate(mark);
        }
    }
    if !any {
        parents.truncate(parents_mark);
    }
    any
}

pub(super) struct Browser {
    pub(super) tabs: Vec<Tab>,
    pub(super) active: usize,
    /// `true` in live `run()` windows (background threads + wakeups); `false` in headless tests.
    pub(super) async_io: bool,
    pub(super) settings: Settings,
    settings_rev: u64,
    pub(super) palette: Palette,
    last_dark_menu: Option<bool>,
    size_config: (bool, Vec<String>),
    sizes_pending: bool,
    pub(super) icons: IconBank,
    pub(super) window_cmd: Option<WindowCommand>,
    pub(super) titlebar_rects: TitlebarRects,
    pub(super) tab_strip_rect: Option<taut::Rect>,
    pub(super) app_menu_open: bool,
    pub(super) view_popover_open: bool,
    pub(super) snackbar: Option<Snackbar>,
    pub(super) error_banner: Option<(String, Instant)>,
    pub(super) popup_menu: Option<PopupMenuState>,
    /// `true` while startup background threads (`places`/`drives`, `shell_menu::warm_up`) are deferred until after first paint.
    startup_deferred: bool,
    pub(super) places: Vec<(KnownFolder, PathBuf)>,
    places_tx: Option<Sender<Vec<(KnownFolder, PathBuf)>>>,
    places_rx: Receiver<Vec<(KnownFolder, PathBuf)>>,
    pub(super) drives: Vec<Drive>,
    drives_tx: Sender<Vec<Drive>>,
    drives_rx: Receiver<Vec<Drive>>,
    pub(super) sidebar_width: f32,
    pub(super) sidebar_collapsed: bool,
    pub(super) sidebar_resizing: Option<f32>,
    pub(super) favorites_open: bool,
    pub(super) drives_open: bool,
    pub(super) fav_drag_over: Option<usize>,
    pub(super) sidebar_click: Option<SidebarClick>,
    pub(super) settings_open: bool,
    pub(super) about_open: bool,
    /// Size-exclusion names as typed in the settings dialog.
    pub(super) exclusions: String,
    pub(super) show_hidden: bool,
    pub(super) update_seen: u8,
    /// Our Win32 window. File operations (`file_ops::run`) and the folder watch use it.
    pub(super) hwnd: isize,
    pub(super) watch: Option<Watch>,
    pub(super) bin_watch: Option<Watch>,
    bin_watched: bool,
    pub(super) reload_at: Option<Instant>,
    pub(super) rewatch_at: Option<Instant>,
    /// The folder size walks of the listing on screen, cancelled when it is left.
    pub(super) size_cancel: folder_sizes::Cancel,
    pub(super) pending: Vec<Pending>,
    list_result_tx: Option<Sender<ListResult>>,
    list_job_tx: Option<Sender<ListJob>>,
    list_rx: Receiver<ListResult>,
    pub(super) suggest_gen: u64,
    suggest_tx: Sender<(u64, u64, Vec<PathBuf>)>,
    suggest_rx: Receiver<(u64, u64, Vec<PathBuf>)>,
    /// Per-window 64 MB LRU cache of taut pictures.
    pub(super) pictures: PictureCache,
    icon_evict_cursor: u64,
    icon_rev: u64,
    /// Inline menu fallback state (headless `Trial` tests when `hwnd == 0`).
    pub(super) menu: Option<MenuKind>,
    pub(super) menu_at: shell::ScreenPoint,
    pub(super) menu_drawn: bool,
    pub(super) shell: Option<ShellMenu>,
    pub(super) shell_load: Option<Receiver<(u64, Option<ShellMenu>)>>,
    pub(super) menu_gen: u64,
    pub(super) native: Option<(PathBuf, Vec<PathBuf>)>,
    pub(super) copy_text: Option<String>,
    pub(super) purge: Option<Vec<PathBuf>>,
    pub(super) drop_zones: SharedZones,
    pub(super) drop_hover: Option<SpotKey>,
    pub(super) dragging_folders: bool,
    /// Paths to drag out once this frame is done (OLE must not start inside describe).
    pub(super) file_drag: Option<Vec<PathBuf>>,
    /// A new window the host should open: its first tab, and where to place it.
    pub(super) open_request: Option<(TabCargo, Option<shell::ScreenPoint>)>,
    /// The tab being dragged, by id, from drag start until the button is released.
    pub(super) tab_drag: Option<u64>,
    /// A tab from another window hovering this one: title and where it would land.
    pub(super) incoming: Option<(String, usize)>,
    /// Tab strip and tab boxes from the last describe, in logical client pixels.
    pub(super) tab_strip: (f32, f32, f32, f32),
    pub(super) tab_bounds: Vec<(f32, f32, f32, f32)>,
    pub(super) preview_pane: bool,
    pub(super) grid_columns: usize,
    /// Height of one grid line, for the bench scroll.
    pub(super) grid_row_h: f32,
    pub(super) flow_height: Option<f32>,
    /// Active Cover Flow vertical resize drag: `(start_y, start_height)`.
    pub(super) flow_resize_drag: Option<(f32, f32)>,
    pub(super) bench: BenchMarks,
}

/// Scripted `FM_BENCH` session: listings log `listed` after their frame is painted.
#[derive(Default)]
pub(super) struct BenchMarks {
    pub(super) started: Option<(Instant, PathBuf)>,
    pub(super) listed: Option<serde_json::Value>,
    pub(super) steps: Vec<String>,
    pub(super) step: usize,
    pub(super) phase: BenchPhase,
    pub(super) scroll_item: usize,
    pub(super) scroll_row: Option<usize>,
    pub(super) scroll_y: Option<f32>,
    pub(super) wait_until: Option<Instant>,
    pub(super) painted_listed: bool,
    pub(super) scrolling: bool,
    pub(super) quit: bool,
    pub(super) driving: bool,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum BenchPhase {
    #[default]
    Off,
    FirstPaint,
    Run,
    Listed,
    Painted,
    Scroll,
    Wait,
}

impl Browser {
    fn build(tab: Tab, async_io: bool, initial_folder: PathBuf, listed_at: Option<Instant>) -> Self {
        let settings = Settings::current();
        let settings_rev = Settings::revision();
        let palette = crate::theme::palette(settings.theme, settings.accent);
        let size_config = (settings.folder_sizes, settings.size_exclusions.clone());
        let (list_tx, list_rx) = mpsc::channel();
        let (suggest_tx, suggest_rx) = mpsc::channel();
        let (places_tx, places_rx) = mpsc::channel();
        let (drives_tx, drives_rx) = mpsc::channel();
        let (places, drives) = if async_io {
            (Vec::new(), Vec::new())
        } else {
            (shell::known_folders(), shell::drives())
        };
        let mut app = Self {
            tabs: vec![tab],
            active: 0,
            async_io,
            sidebar_width: settings.sidebar_width.clamp(SIDEBAR_MIN, SIDEBAR_MAX),
            sidebar_collapsed: settings.sidebar_collapsed,
            sidebar_resizing: None,
            favorites_open: settings.favorites_open,
            drives_open: settings.drives_open,
            fav_drag_over: None,
            exclusions: settings.size_exclusions.join(", "),
            show_hidden: settings.show_hidden,
            preview_pane: settings.preview_pane,
            settings,
            settings_rev,
            palette,
            last_dark_menu: None,
            size_config,
            sizes_pending: false,
            icons: IconBank::new(),
            window_cmd: None,
            titlebar_rects: TitlebarRects::default(),
            tab_strip_rect: None,
            app_menu_open: false,
            view_popover_open: false,
            snackbar: None,
            error_banner: None,
            popup_menu: None,
            startup_deferred: async_io,
            places,
            places_tx: async_io.then_some(places_tx),
            places_rx,
            drives,
            drives_tx,
            drives_rx,
            sidebar_click: None,
            settings_open: false,
            about_open: false,
            update_seen: update_key(&update::status()),
            hwnd: 0,
            watch: None,
            bin_watch: None,
            bin_watched: false,
            reload_at: None,
            rewatch_at: None,
            size_cancel: folder_sizes::Cancel::default(),
            pending: Vec::new(),
            list_result_tx: Some(list_tx),
            list_job_tx: None,
            list_rx,
            suggest_gen: 0,
            suggest_tx,
            suggest_rx,
            pictures: PictureCache::default(),
            icon_evict_cursor: icons::eviction_cursor(),
            icon_rev: icons::revision(),
            menu: None,
            menu_at: (0, 0),
            menu_drawn: false,
            shell: None,
            shell_load: None,
            menu_gen: 0,
            native: None,
            copy_text: None,
            purge: None,
            drop_zones: SharedZones::default(),
            drop_hover: None,
            dragging_folders: false,
            file_drag: None,
            open_request: None,
            tab_drag: None,
            incoming: None,
            tab_strip: (0.0, 0.0, 0.0, 0.0),
            tab_bounds: Vec::new(),
            grid_columns: 1,
            grid_row_h: 26.0,
            flow_height: None,
            flow_resize_drag: None,
            bench: BenchMarks::default(),
        };
        if let Some(started) = listed_at {
            app.bench.started = Some((started, initial_folder));
            if !async_io {
                app.bench_listed(app.here().listed.len());
            }
        }
        if async_io {
            let folder = app.here().folder.clone();
            app.spawn_list_folder(0, folder, false, Reselect::Keep);
        } else {
            app.sync_folder_sizes(true, false);
        }
        app
    }

    /// Synchronous constructor used by unit & `Trial` tests.
    #[cfg(test)]
    pub(super) fn new(folder: PathBuf) -> Self {
        let listed_at = bench::enabled().then(Instant::now);
        Self::build(Tab::open(folder.clone()), false, folder, listed_at)
    }

    /// Asynchronous constructor used by live `run()` windows.
    pub(super) fn new_async(folder: PathBuf) -> Self {
        let listed_at = bench::enabled().then(Instant::now);
        Self::build(Tab::open_pending(folder.clone()), true, folder, listed_at)
    }

    pub(super) fn from_cargo_async(cargo: TabCargo) -> Self {
        let folder = cargo.folder.clone();
        let listed_at = bench::enabled().then(Instant::now);
        Self::build(Tab::from_cargo_pending(cargo), true, folder, listed_at)
    }

    pub(super) fn here(&self) -> &Tab {
        &self.tabs[self.active]
    }

    pub(super) fn here_mut(&mut self) -> &mut Tab {
        &mut self.tabs[self.active]
    }

    pub(super) fn folder(&self) -> &PathBuf {
        &self.here().folder
    }

    pub(super) fn row_count(&self) -> usize {
        self.here().row_count()
    }

    pub(super) fn entry(&self, row: usize) -> Option<&Entry> {
        self.here().entry(row)
    }

    pub(super) fn selection(&self) -> &Selection {
        &self.here().selection
    }

    pub(super) fn rename(&self) -> &Option<Rename> {
        &self.here().rename
    }

    pub(super) fn error(&self) -> &Option<String> {
        &self.here().error
    }

    pub(super) fn set_error(&mut self, msg: String) {
        self.here_mut().error = Some(msg.clone());
        self.error_banner = Some((msg, Instant::now() + ERROR_BANNER_DURATION));
    }

    /// Refreshes cached `Settings`, `Palette`, `set_menu_theme`, and cross-window settings
    /// ONLY when `Settings::revision()` has changed.
    pub(super) fn sync_settings(&mut self) -> bool {
        let rev = Settings::revision();
        if rev == self.settings_rev {
            if self.last_dark_menu.is_none() {
                let dark = self.settings.theme.is_dark();
                shell::set_menu_theme(dark);
                self.last_dark_menu = Some(dark);
            }
            return false;
        }
        let next = Settings::current();
        let hidden_changed = next.show_hidden != self.settings.show_hidden;
        let media_changed = next.media_filter != self.settings.media_filter;
        let size_cfg_changed = next.folder_sizes != self.size_config.0 || next.size_exclusions != self.size_config.1;
        let lang_changed = next.language != self.settings.language;

        self.settings = next;
        self.settings_rev = rev;
        self.palette = crate::theme::palette(self.settings.theme, self.settings.accent);

        let dark = self.settings.theme.is_dark();
        if self.last_dark_menu != Some(dark) {
            shell::set_menu_theme(dark);
            self.last_dark_menu = Some(dark);
        }
        if lang_changed {
            i18n::init();
        }
        if size_cfg_changed {
            self.size_config = (self.settings.folder_sizes, self.settings.size_exclusions.clone());
            folder_sizes::configure(self.settings.folder_sizes, &self.settings.size_exclusions);
            self.sync_folder_sizes(true, false);
        }
        if hidden_changed {
            self.show_hidden = self.settings.show_hidden;
            self.reload_all();
        }
        if media_changed {
            for tab in &mut self.tabs {
                if tab.view == ViewMode::CoverFlow {
                    let keep = tab.selected_paths();
                    tab.apply_view();
                    tab.restore_selection(&keep);
                }
            }
        }
        true
    }

    fn ensure_list_worker(&mut self) -> Option<&Sender<ListJob>> {
        if self.list_job_tx.is_none()
            && let Some(result_tx) = self.list_result_tx.take()
        {
            self.list_job_tx = start_list_worker(result_tx);
        }
        self.list_job_tx.as_ref()
    }

    fn drop_entries_async(&mut self, entries: Vec<Entry>) {
        if self.async_io
            && entries.len() > 2_000
            && let Some(tx) = self.ensure_list_worker()
        {
            let _ = tx.send(ListJob::DropEntries(entries));
        }
    }

    fn spawn_list_folder(&mut self, tab_ix: usize, folder: PathBuf, record: bool, reselect: Reselect) {
        let Some(tab) = self.tabs.get_mut(tab_ix) else { return };
        tab.list_gen = tab.list_gen.wrapping_add(1);
        tab.loading = true;
        let tab_id = tab.id;
        let generation = tab.list_gen;
        let sort = self.settings.folder(&folder).sort.unwrap_or(tab.picked_sort);
        let sent = self
            .ensure_list_worker()
            .and_then(|tx| {
                tx.send(ListJob::Folder { tab_id, generation, folder, sort, record, reselect }).ok()
            })
            .is_some();
        if !sent && let Some(tab) = self.tabs.get_mut(tab_ix) {
            tab.loading = false;
        }
    }

    fn spawn_list_child(&mut self, tab_ix: usize, parent: PathBuf) {
        let Some(tab) = self.tabs.get(tab_ix) else { return };
        let tab_id = tab.id;
        let generation = tab.list_gen;
        if let Some(tx) = self.ensure_list_worker() {
            let _ = tx.send(ListJob::Child { tab_id, generation, parent });
        }
    }

    pub(super) fn poll_listings(&mut self) -> bool {
        let mut changed = false;
        while let Ok(msg) = self.list_rx.try_recv() {
            match msg {
                ListResult::Folder { tab_id, generation, folder, record, reselect, sorted_by, result } => {
                    let Some(ix) = self.tabs.iter().position(|t| t.id == tab_id) else {
                        if let Ok(stale) = result {
                            self.drop_entries_async(stale);
                        }
                        continue;
                    };
                    if self.tabs[ix].list_gen != generation {
                        if let Ok(stale) = result {
                            self.drop_entries_async(stale);
                        }
                        continue;
                    }
                    changed = true;
                    let is_active = ix == self.active;
                    match result {
                        Ok(listed) => {
                            let same_folder = self.tabs[ix].folder == folder;
                            if same_folder {
                                let keep = self.tabs[ix].selected_paths();
                                let old = std::mem::replace(&mut self.tabs[ix].listed, listed);
                                self.tabs[ix].listed_sort = Some(sorted_by);
                                self.tabs[ix].loading = false;
                                self.tabs[ix].apply_view();
                                self.tabs[ix].apply_reselect(reselect, &keep);
                                self.tabs[ix].error = None;
                                self.drop_entries_async(old);
                            } else {
                                let old = self.tabs[ix].finish_navigate(folder, listed, Some(sorted_by), record);
                                self.drop_entries_async(old);
                                if is_active {
                                    self.schedule_rewatch();
                                    self.restart_size_walks();
                                }
                            }
                            if is_active {
                                self.bench_listed(self.here().listed.len());
                                self.sync_folder_sizes(true, false);
                            }
                        }
                        Err(err) => {
                            self.tabs[ix].loading = false;
                            self.tabs[ix].error = Some(err.clone());
                            if is_active {
                                self.error_banner = Some((err, Instant::now() + ERROR_BANNER_DURATION));
                            }
                        }
                    }
                }
                ListResult::Child { tab_id, generation, parent, result } => {
                    let Some(ix) = self.tabs.iter().position(|t| t.id == tab_id) else {
                        if let Ok(stale) = result {
                            self.drop_entries_async(stale);
                        }
                        continue;
                    };
                    if self.tabs[ix].list_gen != generation {
                        if let Ok(stale) = result {
                            self.drop_entries_async(stale);
                        }
                        continue;
                    }
                    if let Ok(listed) = result {
                        changed = true;
                        let keep = self.tabs[ix].selected_paths();
                        if let Some(old) = self.tabs[ix].children.insert(parent, listed) {
                            self.drop_entries_async(old);
                        }
                        self.tabs[ix].apply_view();
                        self.tabs[ix].restore_selection(&keep);
                        if ix == self.active {
                            self.sync_folder_sizes(true, false);
                        }
                    }
                }
            }
        }
        changed
    }

    pub(super) fn request_completions(&mut self) {
        self.suggest_gen = self.suggest_gen.wrapping_add(1);
        let generation = self.suggest_gen;
        let tab_id = self.here().id;
        let typed = self.here().path.trim().to_string();
        if !self.async_io {
            self.here_mut().completions = compute_completions(&typed);
            self.here_mut().suggestion_ix = None;
            return;
        }
        let tx = self.suggest_tx.clone();
        let _ = std::thread::Builder::new().name("path-complete".into()).spawn(move || {
            let paths = compute_completions(&typed);
            let _ = tx.send((tab_id, generation, paths));
            hooks::wake_all();
        });
    }

    pub(super) fn poll_suggestions(&mut self) -> bool {
        let mut changed = false;
        while let Ok((tab_id, generation, paths)) = self.suggest_rx.try_recv() {
            if generation != self.suggest_gen {
                continue;
            }
            if let Some(tab) = self.tabs.iter_mut().find(|t| t.id == tab_id) {
                tab.completions = paths;
                tab.suggestion_ix = None;
                changed = true;
            }
        }
        changed
    }

    fn start_deferred_startup(&mut self) {
        if !self.startup_deferred {
            return;
        }
        self.startup_deferred = false;
        if let Some(places_tx) = self.places_tx.take() {
            self.spawn_startup_places_and_drives(places_tx);
        }
        static SHELL_WARM_UP: Once = Once::new();
        SHELL_WARM_UP.call_once(|| {
            let _ = std::thread::Builder::new().name("shell-warm-up-init".into()).spawn(|| {
                if let Some(home) = shell::home() {
                    shell_menu::warm_up(home.to_path_buf());
                }
            });
        });
    }

    fn spawn_startup_places_and_drives(&self, places_tx: Sender<Vec<(KnownFolder, PathBuf)>>) {
        let drives_tx = self.drives_tx.clone();
        let _ = std::thread::Builder::new().name("startup-places-drives".into()).spawn(move || {
            let places = shell::known_folders();
            let drives = shell::drives();
            let _ = places_tx.send(places);
            let _ = drives_tx.send(drives);
            hooks::wake_all();
        });
    }

    fn spawn_drives_refresh(&self) {
        let tx = self.drives_tx.clone();
        let _ = std::thread::Builder::new().name("drives-refresh".into()).spawn(move || {
            let drives = shell::drives();
            let _ = tx.send(drives);
            hooks::wake_all();
        });
    }

    pub(super) fn poll_places(&mut self) -> bool {
        let mut latest = None;
        while let Ok(places) = self.places_rx.try_recv() {
            latest = Some(places);
        }
        if let Some(places) = latest {
            self.places = places;
            true
        } else {
            false
        }
    }

    pub(super) fn poll_drives(&mut self) -> bool {
        let mut latest = None;
        while let Ok(drives) = self.drives_rx.try_recv() {
            latest = Some(drives);
        }
        if let Some(drives) = latest {
            self.drives = drives;
            true
        } else {
            false
        }
    }

    pub(super) fn navigate(&mut self, folder: PathBuf, record: bool) {
        if folder == self.here().folder && !self.here().listed.is_empty() {
            self.reload(Reselect::Keep);
            return;
        }
        let before = self.here().folder.clone();
        self.bench_loading(&folder);
        if self.async_io {
            self.spawn_list_folder(self.active, folder, record, Reselect::Keep);
            return;
        }
        self.here_mut().navigate(folder, record);
        if let Some(err) = self.here().error.clone() {
            self.error_banner = Some((err, Instant::now() + ERROR_BANNER_DURATION));
        }
        self.bench_listed(self.here().listed.len());
        if self.here().folder != before {
            self.schedule_rewatch();
            self.restart_size_walks();
        }
        self.sync_folder_sizes(true, false);
    }

    pub(super) fn reload(&mut self, reselect: Reselect) {
        let folder = self.folder().clone();
        self.bench_loading(&folder);
        if self.async_io {
            self.spawn_list_folder(self.active, folder, false, reselect);
            return;
        }
        self.here_mut().reload(reselect);
        self.bench_listed(self.here().listed.len());
        self.sync_folder_sizes(true, false);
    }

    pub(super) fn reload_all(&mut self) {
        let folder = self.folder().clone();
        self.bench_loading(&folder);
        if self.async_io {
            for ix in 0..self.tabs.len() {
                let f = self.tabs[ix].folder.clone();
                self.spawn_list_folder(ix, f, false, Reselect::Keep);
            }
            return;
        }
        for tab in &mut self.tabs {
            tab.reload(Reselect::Keep);
        }
        self.bench_listed(self.here().listed.len());
        self.sync_folder_sizes(true, false);
    }

    pub(super) fn refresh(&mut self) {
        let folder = self.folder().clone();
        self.bench_loading(&folder);
        if self.async_io {
            self.spawn_drives_refresh();
            self.spawn_list_folder(self.active, folder, false, Reselect::Keep);
            self.sync_folder_sizes(true, true);
            return;
        }
        self.drives = shell::drives();
        self.here_mut().reload(Reselect::Keep);
        self.bench_listed(self.here().listed.len());
        self.sync_folder_sizes(true, true);
    }

    pub(super) fn toggle_folder(&mut self, path: PathBuf) {
        if self.here().children.contains_key(&path) {
            self.here_mut().collapse_folder(&path);
            self.sync_folder_sizes(true, false);
            return;
        }
        if self.async_io {
            self.spawn_list_child(self.active, path);
        } else {
            self.here_mut().toggle_folder_sync(path);
            self.sync_folder_sizes(true, false);
        }
    }

    pub(super) fn restart_size_walks(&mut self) {
        self.size_cancel.cancel();
        self.size_cancel = folder_sizes::Cancel::default();
    }

    fn size_folders(&self) -> Vec<PathBuf> {
        let tab = self.here();
        if fs::is_recycle_bin(&tab.folder) {
            return Vec::new();
        }
        let mut folders: Vec<PathBuf> = tab.listed.iter().filter(|e| e.is_dir).map(Entry::path).collect();
        for listed in tab.children.values() {
            folders.extend(listed.iter().filter(|e| e.is_dir).map(Entry::path));
        }
        folders
    }

    fn recompute_sizes_pending(&mut self) {
        if !self.settings.folder_sizes || self.in_bin() {
            self.sizes_pending = false;
            return;
        }
        let tab = self.here();
        let any_pending = |list: &[Entry]| {
            list.iter().any(|e| e.is_dir && folder_sizes::lookup(&e.path()).is_none_or(|size| !size.done))
        };
        self.sizes_pending = any_pending(&tab.listed) || tab.children.values().any(|l| any_pending(l));
    }

    /// Shows the folder sizes known for the listed folders and, when `request`, asks
    /// for the missing ones (all of them again when `force`).
    pub(super) fn sync_folder_sizes(&mut self, request: bool, force: bool) -> bool {
        if request && self.settings.folder_sizes && !self.in_bin() {
            let folders = self.size_folders();
            if !folders.is_empty() {
                folder_sizes::request(folders, &self.size_cancel, force);
            }
        }
        let changed = self.fill_folder_sizes();
        self.recompute_sizes_pending();
        changed
    }

    pub(super) fn fill_folder_sizes(&mut self) -> bool {
        let on = self.settings.folder_sizes;
        let mut changed = false;
        for tab in &mut self.tabs {
            let mut tab_changed = fill_sizes(&mut tab.listed, on);
            for listed in tab.children.values_mut() {
                tab_changed |= fill_sizes(listed, on);
            }
            if tab_changed {
                if tab.sort.key == SortKey::Size {
                    tab.listed_sort = None;
                    let keep = tab.selected_paths();
                    tab.apply_view();
                    tab.restore_selection(&keep);
                }
                changed = true;
            }
        }
        changed
    }

    fn bench_loading(&mut self, path: &Path) {
        if bench::enabled() {
            self.bench.started = Some((Instant::now(), path.to_path_buf()));
        }
    }

    fn bench_listed(&mut self, rows: usize) {
        if let Some((started, path)) = &self.bench.started {
            self.bench.listed = Some(serde_json::json!({
                "path": path,
                "rows": rows,
                "list_ms": started.elapsed().as_secs_f64() * 1000.,
            }));
        }
    }

    fn start_bench(&mut self) {
        use std::sync::atomic::AtomicBool;
        static STARTED: AtomicBool = AtomicBool::new(false);
        if !bench::enabled() || STARTED.swap(true, Ordering::Relaxed) {
            return;
        }
        self.bench.driving = true;
        self.bench.steps = std::env::var_os("FM_BENCH_STEPS")
            .and_then(|path| std::fs::read_to_string(path).ok())
            .unwrap_or_default()
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty() && !line.starts_with('#'))
            .map(str::to_string)
            .collect();
        self.bench.phase = BenchPhase::FirstPaint;
    }

    fn bench_painted(&mut self) {
        if self.bench.listed.is_some() && self.bench.started.is_some() {
            let mut fields = self.bench.listed.take().unwrap();
            let (started, _) = self.bench.started.take().unwrap();
            fields["paint_ms"] = (started.elapsed().as_secs_f64() * 1000.).into();
            if let (Some(fields), serde_json::Value::Object(memory)) = (fields.as_object_mut(), bench::memory()) {
                fields.extend(memory);
            }
            bench::event("listed", fields);
            self.bench.painted_listed = true;
        }
        match self.bench.phase {
            BenchPhase::FirstPaint if self.bench.painted_listed => {
                bench::event("startup", bench::memory());
                self.bench.phase = BenchPhase::Run;
            }
            BenchPhase::Listed if self.bench.painted_listed => self.bench.phase = BenchPhase::Run,
            BenchPhase::Painted if self.bench.scrolling => self.bench.phase = BenchPhase::Scroll,
            BenchPhase::Painted => self.bench.phase = BenchPhase::Run,
            _ => {}
        }
        self.bench.painted_listed = false;
    }

    /// Runs bench steps until one has to wait for a listing, a frame, or a timer.
    fn drive_bench(&mut self) -> bool {
        if !self.bench.driving {
            return false;
        }
        let mut redraw = false;
        loop {
            match self.bench.phase {
                BenchPhase::Wait => {
                    if self.bench.wait_until.is_some_and(|at| Instant::now() < at) {
                        return redraw;
                    }
                    self.bench.wait_until = None;
                    self.bench.phase = BenchPhase::Run;
                }
                BenchPhase::Scroll => {
                    let items = self.row_count();
                    let table = self.here().view().is_table();
                    let step = if table { 3 } else { 3 * self.grid_columns.max(1) };
                    self.bench.scroll_item += step;
                    if self.bench.scroll_item >= items {
                        bench::event("scrolled", serde_json::json!({ "items": self.bench.scroll_item }));
                        self.bench.scroll_row = None;
                        self.bench.scroll_y = None;
                        self.bench.scrolling = false;
                        self.bench.phase = BenchPhase::Run;
                    } else {
                        let row = self.bench.scroll_item.min(items.saturating_sub(1));
                        if table {
                            self.bench.scroll_row = Some(row);
                            self.bench.scroll_y = None;
                        } else {
                            let line = row / self.grid_columns.max(1);
                            self.bench.scroll_row = Some(line);
                            self.bench.scroll_y = Some(line as f32 * self.grid_row_h);
                        }
                        self.bench.phase = BenchPhase::Painted;
                        return true;
                    }
                }
                BenchPhase::Run => {
                    let Some(line) = self.bench.steps.get(self.bench.step).cloned() else {
                        self.bench.driving = false;
                        return redraw;
                    };
                    self.bench.step += 1;
                    let (step, arg) =
                        line.split_once(' ').map_or((line.as_str(), ""), |(step, arg)| (step, arg.trim()));
                    match step {
                        "open" => {
                            self.navigate(PathBuf::from(arg), true);
                            self.bench.phase = BenchPhase::Listed;
                            return !self.async_io;
                        }
                        "view" => {
                            let mode = match arg {
                                "list" => ViewMode::List,
                                "m" => ViewMode::MediumIcons,
                                "l" => ViewMode::LargeIcons,
                                "xl" => ViewMode::ExtraLargeIcons,
                                _ => ViewMode::Details,
                            };
                            self.set_view(mode);
                            self.bench.phase = BenchPhase::Painted;
                            return true;
                        }
                        "scroll" => {
                            self.bench.scroll_item = 0;
                            self.bench.scrolling = true;
                            self.bench.phase = BenchPhase::Scroll;
                        }
                        "wait" => {
                            let ms = arg.parse().unwrap_or(1000);
                            self.bench.wait_until = Some(Instant::now() + Duration::from_millis(ms));
                            self.bench.phase = BenchPhase::Wait;
                            return redraw;
                        }
                        "mem" => {
                            let mut fields = bench::memory();
                            fields["label"] = arg.into();
                            bench::event("mem", fields);
                        }
                        "quit" => {
                            self.bench.quit = true;
                            self.bench.driving = false;
                            return redraw;
                        }
                        _ => bench::event("unknown-step", serde_json::json!({ "line": line })),
                    }
                    redraw = true;
                }
                _ => return redraw,
            }
        }
    }

    pub(super) fn open_settings(&mut self) {
        self.settings_open = true;
        self.about_open = false;
        self.app_menu_open = false;
        self.exclusions = self.settings.size_exclusions.join(", ");
    }

    pub(super) fn dialog_open(&self) -> bool {
        self.settings_open || self.about_open || self.here().taken.is_some() || self.purge.is_some()
    }

    pub(super) fn in_bin(&self) -> bool {
        fs::is_recycle_bin(self.folder())
    }

    pub(super) fn open_row(&mut self, row: usize) {
        let Some(entry) = self.entry(row).cloned() else { return };
        // Block entering deleted folders inside the Recycle Bin.
        if entry.origin().is_some() {
            return;
        }
        let path = entry.path();
        if entry.is_dir {
            self.navigate(path, true);
        } else if entry.is_shortcut() {
            if let Some(target) = shell::shortcut_target(&path)
                && target.is_dir()
            {
                self.navigate(target, true);
                return;
            }
            shell::open(&path);
        } else {
            shell::open(&path);
        }
    }

    /// Enter: one item opens in this tab; several selected folders open as new tabs.
    pub(super) fn open_selection(&mut self) {
        let entries = self.here().selected_entries();
        if entries.len() <= 1 {
            let row = self
                .here()
                .selection
                .iter()
                .next()
                .or(self.here().cursor)
                .or_else(|| self.here().table.focused_cell.map(|[row, _]| row));
            if let Some(row) = row {
                self.open_row(row);
            }
            return;
        }
        let mut first_tab = None;
        for entry in entries {
            if entry.origin().is_some() {
                continue;
            }
            let path = entry.path();
            if entry.is_dir {
                let ix = self.push_tab(path);
                first_tab.get_or_insert(ix);
            } else if entry.is_shortcut() {
                if let Some(target) = shell::shortcut_target(&path)
                    && target.is_dir()
                {
                    let ix = self.push_tab(target);
                    first_tab.get_or_insert(ix);
                } else {
                    shell::open(&path);
                }
            } else {
                shell::open(&path);
            }
        }
        if let Some(ix) = first_tab {
            self.switch_tab(ix);
        }
    }

    fn push_tab(&mut self, path: PathBuf) -> usize {
        if self.async_io {
            let tab = Tab::open_pending(path.clone());
            self.tabs.push(tab);
            let ix = self.tabs.len() - 1;
            self.spawn_list_folder(ix, path, false, Reselect::Keep);
            ix
        } else {
            self.tabs.push(Tab::open(path));
            self.tabs.len() - 1
        }
    }

    pub(super) fn go_up(&mut self) {
        if let Some(parent) = fs::parent(self.folder()).map(Path::to_path_buf) {
            self.navigate(parent, true);
        }
    }

    pub(super) fn go_back(&mut self) {
        if let Some(dest) = self.here_mut().back.pop() {
            let current = self.folder().clone();
            self.here_mut().forward.push(current);
            self.navigate(dest, false);
        }
    }

    pub(super) fn go_forward(&mut self) {
        if let Some(dest) = self.here_mut().forward.pop() {
            let current = self.folder().clone();
            self.here_mut().back.push(current);
            self.navigate(dest, false);
        }
    }

    pub(super) fn go_typed_path(&mut self) {
        let target = PathBuf::from(self.here().path.trim());
        self.navigate(target, true);
    }

    pub(super) fn new_tab(&mut self) {
        self.open_tab(self.here().folder.clone());
    }

    pub(super) fn open_tab(&mut self, path: PathBuf) {
        let ix = self.push_tab(path);
        self.switch_tab(ix);
    }

    pub(super) fn open_window(&mut self, path: PathBuf) {
        self.open_request = Some((
            TabCargo {
                folder: path,
                back: Vec::new(),
                forward: Vec::new(),
                filter: String::new(),
                sort: self.settings.sort,
                view: self.settings.view_mode,
            },
            None,
        ));
    }

    pub(super) fn move_tab(&mut self, from: usize, to: usize) {
        if from == to || from >= self.tabs.len() || to >= self.tabs.len() {
            return;
        }
        let tab = self.tabs.remove(from);
        self.tabs.insert(to, tab);
        let active = self.active;
        self.active = match () {
            _ if active == from => to,
            _ if from < active && to >= active => active - 1,
            _ if from > active && to <= active => active + 1,
            _ => active,
        };
    }

    pub(super) fn insert_index(&self, cursor: shell::ScreenPoint) -> usize {
        if self.hwnd == 0 {
            return self.tabs.len();
        }
        let (x, y) = shell::screen_to_client(self.hwnd, cursor);
        let scale = shell::dpi_scale(self.hwnd).max(0.1);
        let (cx, cy) = (x as f32 / scale, y as f32 / scale);
        let (sx, sy, sw, sh) = self.tab_strip;
        if cx < sx || cy < sy || cx > sx + sw || cy > sy + sh {
            return self.tabs.len();
        }
        self.tab_bounds.iter().take(self.tabs.len()).filter(|(tx, _, tw, _)| tx + tw / 2.0 < cx).count()
    }

    pub(super) fn favorites(&self) -> Vec<PathBuf> {
        self.settings
            .favorites
            .clone()
            .unwrap_or_else(|| self.places.iter().map(|(_, path)| path.clone()).collect())
    }

    pub(super) fn favorite_label(&self, path: &Path) -> String {
        match self.places.iter().find(|(_, place)| same_path(place, path)) {
            Some((known, _)) => i18n::strings().known_folder(*known).to_string(),
            None => folder_name(path),
        }
    }

    pub(super) fn toggle_sidebar(&mut self) {
        self.sidebar_collapsed = !self.sidebar_collapsed;
        let collapsed = self.sidebar_collapsed;
        Settings::apply(|s| s.sidebar_collapsed = collapsed);
    }

    /// A click navigates the active tab. A double click opens the folder in a new tab
    /// and puts the active tab back, because the first click already navigated it.
    pub(super) fn sidebar_open(&mut self, path: PathBuf, double: bool) {
        if double {
            if let Some(first) = self
                .sidebar_click
                .take()
                .filter(|click| same_path(&click.path, &path) && click.tab_id == self.here().id)
            {
                let restore_folder = first.folder.clone();
                {
                    let tab = self.here_mut();
                    tab.folder = first.folder;
                    tab.back = first.back;
                    tab.forward = first.forward;
                    tab.filter = first.filter;
                    tab.path = tab.folder.display().to_string();
                    tab.editing_path = false;
                    tab.rename = None;
                }
                if self.async_io {
                    self.spawn_list_folder(self.active, restore_folder, false, Reselect::Keep);
                } else {
                    self.here_mut().reload(Reselect::Keep);
                }
                self.schedule_rewatch();
                self.restart_size_walks();
                self.sync_folder_sizes(true, false);
            }
            self.open_tab(path);
            return;
        }
        self.sidebar_click = Some(SidebarClick {
            path: path.clone(),
            tab_id: self.here().id,
            folder: self.here().folder.clone(),
            back: self.here().back.clone(),
            forward: self.here().forward.clone(),
            filter: self.here().filter.clone(),
        });
        self.navigate(path, true);
    }

    pub(super) fn close_tab(&mut self, ix: usize) {
        if self.tabs.len() == 1 || ix >= self.tabs.len() {
            return;
        }
        let mut closed = self.tabs.remove(ix);
        let old = std::mem::take(&mut closed.listed);
        self.drop_entries_async(old);
        let active = if self.active > ix || self.active >= self.tabs.len() {
            self.active.saturating_sub(1)
        } else {
            self.active
        };
        self.active = usize::MAX;
        self.switch_tab(active);
    }

    pub(super) fn next_tab(&mut self) {
        if !self.tabs.is_empty() {
            self.switch_tab((self.active + 1) % self.tabs.len());
        }
    }

    pub(super) fn switch_tab(&mut self, ix: usize) {
        if ix >= self.tabs.len() || ix == self.active {
            return;
        }
        self.active = ix;
        self.schedule_rewatch();
        self.restart_size_walks();
        self.sync_folder_sizes(true, false);
    }

    pub(super) fn schedule_rewatch(&mut self) {
        if self.hwnd == 0 {
            self.rewatch();
            return;
        }
        self.reload_at = None;
        self.rewatch_at = Some(Instant::now() + REWATCH_DELAY);
    }

    pub(super) fn rewatch(&mut self) {
        self.rewatch_at = None;
        self.reload_at = None;
        if self.hwnd == 0 {
            self.watch = None;
            return;
        }
        if !self.bin_watched {
            self.bin_watched = true;
            self.bin_watch = hooks::watch_bin(self.hwnd);
        }
        self.watch = (!fs::is_recycle_bin(self.folder()))
            .then(|| hooks::watch(self.hwnd, self.folder()))
            .flatten();
    }

    pub(super) fn start_op(&mut self, op: FileOp, reselect: Reselect, clear_cut: Option<u32>) {
        let touches_bin = op.touches_bin();
        let done = file_ops::run(op, self.hwnd);
        self.pending.push(Pending { done, reselect, clear_cut, tab_id: self.here().id, touches_bin });
    }

    pub(super) fn poll_icons(&mut self) -> bool {
        let _ = icons::poll();
        let evicted_keys = icons::evictions_since(&mut self.icon_evict_cursor);
        let had_evictions = !evicted_keys.is_empty();
        if had_evictions {
            self.pictures.remove_keys(&evicted_keys);
        }
        let rev = icons::revision();
        let new_results = rev != self.icon_rev;
        self.icon_rev = rev;
        new_results || had_evictions
    }

    pub(super) fn poll_ops(&mut self) -> bool {
        let mut changed = false;
        let mut finished = Vec::new();
        self.pending.retain_mut(|pending| match pending.done.try_recv() {
            Ok(result) => {
                finished.push((
                    result,
                    std::mem::replace(&mut pending.reselect, Reselect::Keep),
                    pending.clear_cut,
                    pending.tab_id,
                    pending.touches_bin,
                ));
                false
            }
            Err(mpsc::TryRecvError::Empty) => true,
            Err(mpsc::TryRecvError::Disconnected) => {
                finished.push((Err(String::new()), Reselect::Keep, None, pending.tab_id, pending.touches_bin));
                false
            }
        });
        let active_id = self.tabs.get(self.active).map(|tab| tab.id);
        for (result, reselect, clear_cut, tab_id, touches_bin) in finished {
            changed = true;
            if touches_bin {
                recycle::check_async();
            }
            if let Err(err) = result {
                let s = i18n::strings();
                let message = if err.is_empty() { s.operation_failed.to_string() } else { err };
                if let Some(tab) = self.tabs.iter_mut().find(|tab| tab.id == tab_id) {
                    tab.error = Some(message.clone());
                }
                if active_id == Some(tab_id) {
                    self.error_banner = Some((message, Instant::now() + ERROR_BANNER_DURATION));
                }
            } else if let Some(sequence) = clear_cut {
                file_ops::clear_clipboard_if(sequence, self.hwnd);
                file_ops::clear_cut_files();
            }
            let active = active_id == Some(tab_id);
            if let Some(ix) = self.tabs.iter().position(|tab| tab.id == tab_id) {
                let folder = self.tabs[ix].folder.clone();
                if active {
                    self.bench_loading(&folder);
                }
                if self.async_io {
                    self.spawn_list_folder(ix, folder, false, reselect);
                } else {
                    self.tabs[ix].reload(reselect);
                    if active {
                        self.bench_listed(self.here().listed.len());
                    }
                }
            }
        }
        changed
    }

    pub(super) fn put_on_clipboard(&mut self, cut: bool) {
        if self.in_bin() {
            return;
        }
        let paths = self.here().selected_paths();
        if paths.is_empty() {
            return;
        }
        match file_ops::set_clipboard_files(&paths, cut, self.hwnd) {
            Some(sequence) if cut => {
                file_ops::set_cut_files(Some(CutFiles { sequence, paths: paths.into_iter().collect() }))
            }
            Some(_) => file_ops::clear_cut_files(),
            None => self.set_error(i18n::strings().clipboard_failed.to_string()),
        }
    }

    pub(super) fn paste(&mut self) {
        self.paste_into(self.folder().clone());
    }

    pub(super) fn paste_into(&mut self, dest: PathBuf) {
        if self.in_bin() {
            return;
        }
        let Some((paths, cut)) = file_ops::clipboard_files() else { return };
        if cut && paths.iter().all(|p| p.parent() == Some(dest.as_path())) {
            return;
        }
        let sequence = file_ops::clipboard_sequence();
        let op = if cut { FileOp::Move { paths, dest } } else { FileOp::Copy { paths, dest } };
        let reselect = match &op {
            FileOp::Copy { paths, dest } if paths.iter().any(|p| p.parent() == Some(dest.as_path())) => {
                Reselect::Keep
            }
            _ => Reselect::Paths(op.results()),
        };
        self.start_op(op, reselect, cut.then_some(sequence));
    }

    pub(super) fn delete_selected(&mut self, recycle: bool) {
        if self.in_bin() {
            self.ask_purge();
            return;
        }
        let paths = self.here().selected_paths();
        let row = self.here().selection.iter().next().unwrap_or(0);
        if !paths.is_empty() {
            self.start_op(FileOp::Delete { paths, recycle }, Reselect::Row(row), None);
        }
    }

    fn deleted_items(entries: &[Entry]) -> Vec<(PathBuf, PathBuf)> {
        entries
            .iter()
            .filter_map(|entry| {
                let original = entry.origin()?.join(entry.name.as_ref());
                Some((entry.path(), original))
            })
            .collect()
    }

    pub(super) fn restore_selected(&mut self) {
        let items = Self::deleted_items(&self.here().selected_entries());
        let row = self.here().selection.iter().next().unwrap_or(0);
        if !items.is_empty() {
            self.start_op(FileOp::Restore { items }, Reselect::Row(row), None);
        }
    }

    pub(super) fn restore_all(&mut self) {
        let all: Vec<Entry> = self.here().entries_iter().cloned().collect();
        let items = Self::deleted_items(&all);
        if !items.is_empty() {
            self.start_op(FileOp::Restore { items }, Reselect::Keep, None);
        }
    }

    pub(super) fn ask_purge(&mut self) {
        let paths = self.here().selected_paths();
        if !paths.is_empty() {
            self.purge = Some(paths);
        }
    }

    pub(super) fn empty_bin(&mut self) {
        self.start_op(FileOp::EmptyBin, Reselect::Keep, None);
    }

    pub(super) fn set_sort(&mut self, sort: Sort) {
        let keep = self.here().selected_paths();
        let changed = self.here().sort != sort;
        self.here_mut().sort = sort;
        self.here_mut().picked_sort = sort;
        self.here_mut().sync_table_sort();
        self.here_mut().apply_view();
        self.here_mut().restore_selection(&keep);
        Settings::apply(|s| s.sort = sort);
        if changed {
            self.offer_to_keep(KeepPref::Sort);
        }
    }

    pub(super) fn set_view(&mut self, mode: ViewMode) {
        if self.here_mut().set_view(mode) {
            self.offer_to_keep(KeepPref::View);
        }
    }

    pub(super) fn is_pref_kept(&self, pref: KeepPref) -> bool {
        let prefs = self.settings.folder(self.folder());
        match pref {
            KeepPref::Sort => prefs.sort == Some(self.here().sort),
            KeepPref::View => prefs.view == Some(self.here().view()),
        }
    }

    pub(super) fn keep_pref(&mut self, pref: KeepPref) {
        let folder = self.folder().clone();
        let sort = self.here().sort;
        let view = self.here().view();
        Settings::apply(|s| {
            s.edit_folder(&folder, |p| match pref {
                KeepPref::Sort => p.sort = Some(sort),
                KeepPref::View => p.view = Some(view),
            })
        });
        if self.snackbar.as_ref().is_some_and(|bar| bar.pref == pref) {
            self.snackbar = None;
        }
    }

    pub(super) fn forget_pref(&mut self, pref: KeepPref) {
        let folder = self.folder().clone();
        Settings::apply(|s| {
            s.edit_folder(&folder, |p| match pref {
                KeepPref::Sort => p.sort = None,
                KeepPref::View => p.view = None,
            })
        });
    }

    pub(super) fn toggle_keep_view(&mut self) {
        if self.is_pref_kept(KeepPref::View) {
            self.forget_pref(KeepPref::View);
        } else {
            self.keep_pref(KeepPref::View);
        }
    }

    pub(super) fn offer_to_keep(&mut self, pref: KeepPref) {
        let shown = match pref {
            KeepPref::Sort => self.settings.sort_tip_shown,
            KeepPref::View => self.settings.view_tip_shown,
        };
        if shown || self.is_pref_kept(pref) {
            return;
        }
        Settings::apply(|s| match pref {
            KeepPref::Sort => s.sort_tip_shown = true,
            KeepPref::View => s.view_tip_shown = true,
        });
        let now = Instant::now();
        self.snackbar = Some(Snackbar {
            pref,
            folder: self.folder().clone(),
            shown_at: now,
            expires_at: now + SNACKBAR_DURATION,
        });
    }

    pub(super) fn dismiss_snackbar(&mut self) {
        self.snackbar = None;
    }

    pub(super) fn add_favorite(&mut self, path: PathBuf) {
        let mut favorites = self.favorites();
        if !favorites.iter().any(|favorite| same_path(favorite, &path)) {
            favorites.push(path);
            Settings::apply(|settings| settings.favorites = Some(favorites));
        }
    }

    pub(super) fn remove_favorite(&mut self, path: &Path) {
        let mut favorites = self.favorites();
        favorites.retain(|favorite| !same_path(favorite, path));
        Settings::apply(|settings| settings.favorites = Some(favorites));
    }

    pub(super) fn move_favorite(&mut self, from: usize, to: usize) {
        let mut favorites = self.favorites();
        if from != to && from < favorites.len() && to < favorites.len() {
            let path = favorites.remove(from);
            favorites.insert(to, path);
            Settings::apply(|settings| settings.favorites = Some(favorites));
        }
    }

    pub(super) fn arm_file_drag(&mut self) {
        if self.file_drag.is_some() || self.hwnd == 0 || self.rename().is_some() || self.in_bin() {
            return;
        }
        let paths = self.here().selected_paths();
        if !paths.is_empty() {
            self.file_drag = Some(paths);
        }
    }

    pub(super) fn drop_files(&mut self, paths: Vec<PathBuf>, target: Target, kind: DropKind) {
        match (kind, target) {
            (DropKind::Favorite, _) => {
                for folder in paths.into_iter().filter(|path| path.is_dir()) {
                    self.add_favorite(folder);
                }
                self.favorites_open = true;
                Settings::apply(|settings| settings.favorites_open = true);
            }
            (DropKind::Recycle, _) => self.start_op(FileOp::Delete { paths, recycle: true }, Reselect::Keep, None),
            (DropKind::Copy, Target::Folder(dest)) => {
                let reselect = if dest == *self.folder() {
                    Reselect::Paths(FileOp::Copy { paths: paths.clone(), dest: dest.clone() }.results())
                } else {
                    Reselect::Keep
                };
                self.start_op(FileOp::Copy { paths, dest }, reselect, None);
            }
            (DropKind::Move, Target::Folder(dest)) => {
                let reselect = if dest == *self.folder() {
                    Reselect::Paths(FileOp::Move { paths: paths.clone(), dest: dest.clone() }.results())
                } else {
                    Reselect::Keep
                };
                self.start_op(FileOp::Move { paths, dest }, reselect, None);
            }
            _ => {}
        }
        self.drop_hover = None;
        self.dragging_folders = false;
    }

    pub(super) fn on_hook(&mut self, event: HookEvent) {
        match event {
            HookEvent::DropHover(spot) => self.drop_hover = spot,
            HookEvent::DropFiles { paths, target, kind } => self.drop_files(paths, target, kind),
            HookEvent::DraggingFolders(dragging) => self.dragging_folders = dragging,
            HookEvent::FileDragEnded { dropped } => {
                self.drop_hover = None;
                self.dragging_folders = false;
                if dropped {
                    self.reload(Reselect::Keep);
                }
            }
        }
    }

    pub(super) fn reveal(&mut self, target: PathBuf) {
        let Some(folder) = target.parent().map(Path::to_path_buf) else { return };
        self.navigate(folder, true);
        self.reload(Reselect::Paths(vec![target]));
    }

    pub(super) fn show_properties(paths: &[PathBuf]) {
        match paths {
            [] => {}
            [one] => shell::show_properties(one),
            many => file_ops::show_properties_of(many),
        }
    }

    fn spawn_shell_menu(&mut self, folder: PathBuf, paths: Vec<PathBuf>) {
        self.shell = None;
        self.shell_load = None;
        self.menu_gen = self.menu_gen.wrapping_add(1);
        let bin = fs::is_recycle_bin(&folder) || paths.iter().any(|path| fs::is_recycle_bin(path));
        if self.hwnd == 0 || bin {
            return;
        }
        let (tx, rx) = mpsc::channel();
        let generation = self.menu_gen;
        let hwnd = self.hwnd;
        let _ = std::thread::Builder::new().name("shell-menu-load".into()).spawn(move || {
            let menu = futures::executor::block_on(shell_menu::load(folder, paths, false, hwnd));
            let _ = tx.send((generation, menu));
            hooks::wake_all();
        });
        self.shell_load = Some(rx);
    }

    pub(super) fn open_menu(&mut self, kind: MenuKind, folder: PathBuf, paths: Vec<PathBuf>) {
        self.menu = Some(kind);
        self.menu_at = shell::cursor_pos();
        self.spawn_shell_menu(folder, paths);
    }

    pub(super) fn open_popup_menu(&mut self, kind: PopupMenuKind, folder: PathBuf, paths: Vec<PathBuf>) {
        let anchor = shell::cursor_pos();
        self.menu_at = anchor;
        let needs_shell = matches!(kind, PopupMenuKind::Selection | PopupMenuKind::Background | PopupMenuKind::Sidebar { .. });
        self.popup_menu = Some(PopupMenuState {
            kind,
            anchor,
            width: 256.0,
            height: 220.0,
            open_submenu: None,
            highlighted: None,
        });
        if needs_shell {
            self.spawn_shell_menu(folder, paths);
        } else {
            self.shell = None;
            self.shell_load = None;
        }
    }

    pub(super) fn close_popup_menu(&mut self) {
        self.popup_menu = None;
        self.menu = None;
        self.shell = None;
        self.shell_load = None;
    }

    pub(super) fn poll_menu(&mut self) -> bool {
        let mut changed = false;
        if let Some(load) = &self.shell_load {
            match load.try_recv() {
                Ok((generation, menu)) => {
                    self.shell_load = None;
                    if generation == self.menu_gen {
                        self.shell = menu;
                        changed = true;
                    }
                }
                Err(mpsc::TryRecvError::Disconnected) => self.shell_load = None,
                Err(mpsc::TryRecvError::Empty) => {}
            }
        }
        if let Some(shell) = self.shell.as_mut()
            && let Some(late) = shell.late.as_mut()
        {
            while let Ok(late) = late.try_recv() {
                match late {
                    Late::Entries(items) => shell.items.extend(items),
                    Late::Icons(icons) => {
                        for (key, icon) in icons {
                            set_shell_icon(&mut shell.items, key, icon);
                        }
                    }
                }
                changed = true;
            }
        }
        changed
    }

    pub(super) fn close_menu_if_idle(&mut self) {
        if self.menu.is_some() && !self.menu_drawn && self.popup_menu.is_none() {
            self.menu = None;
            self.shell = None;
            self.shell_load = None;
        }
    }

    pub(super) fn commit_rename(&mut self, keep_on_error: bool) {
        let Some(rename) = self.here().rename.as_ref() else { return };
        let typed = rename.name.trim().to_string();
        let name = format!("{typed}{}", rename.suffix);
        let path = rename.path.clone();
        let unchanged = typed.is_empty() || path.file_name().is_some_and(|old| old.to_string_lossy() == name);
        if !unchanged && !file_ops::valid_name(&name) {
            self.set_error(i18n::strings().invalid_name.to_string());
            if keep_on_error {
                return;
            }
        }
        self.here_mut().rename = None;
        if unchanged || !file_ops::valid_name(&name) {
            return;
        }
        self.rename_to(path, name);
    }

    pub(super) fn rename_to(&mut self, path: PathBuf, name: String) {
        let Some(dir) = path.parent().map(Path::to_path_buf) else { return };
        let same = path.file_name().is_some_and(|old| old.to_string_lossy().eq_ignore_ascii_case(&name));
        if !same && dir.join(&name).symlink_metadata().is_ok() {
            let free = file_ops::unique_name(&dir, &name, path.is_dir());
            self.here_mut().taken = Some(Taken { path, name, free });
            return;
        }
        self.start_op(FileOp::Rename { path, name: name.clone() }, Reselect::Paths(vec![dir.join(name)]), None);
    }

    /// Moves the selection (or cursor when `ctrl` is held, or extends when `shift` is held).
    pub(super) fn step_cursor(&mut self, delta: isize, mods: Mods) {
        let len = self.row_count();
        if len == 0 {
            return;
        }
        let current = self.here().cursor.or_else(|| self.selection().iter().next()).unwrap_or(0) as isize;
        let row = (current + delta).clamp(0, len as isize - 1) as usize;
        self.here_mut().cursor = Some(row);
        if mods.ctrl && !mods.shift {
            return;
        }
        if mods.shift {
            let anchor = self.selection().iter().next().unwrap_or(current as usize);
            let (lo, hi) = if anchor <= row { (anchor, row) } else { (row, anchor) };
            self.here_mut().selection = Selection::default();
            self.here_mut().selection.add(lo..hi + 1);
        } else {
            self.here_mut().selection = Selection::default();
            self.here_mut().selection.add(row..row + 1);
        }
    }

    /// Toggles selection of the current keyboard cursor (`Ctrl+Space`).
    pub(super) fn toggle_cursor_selection(&mut self) {
        let len = self.row_count();
        if len == 0 {
            return;
        }
        let row = self.here().cursor.unwrap_or(0).min(len - 1);
        self.here_mut().cursor = Some(row);
        self.here_mut().selection.click(row, Mods { ctrl: true, ..Mods::NONE });
    }
}

/// Persistent per-window background worker for directory listings and tree-child expansions.
/// Coalesces queued folder jobs per tab so rapid navigation skips superseded folders before I/O,
/// and exits cleanly when the owning `Browser` drops its `Sender<ListJob>`.
fn start_list_worker(result_tx: Sender<ListResult>) -> Option<Sender<ListJob>> {
    let (job_tx, job_rx) = mpsc::channel::<ListJob>();
    std::thread::Builder::new()
        .name("dir-list".into())
        .spawn(move || {
            let mut queue: VecDeque<ListJob> = VecDeque::new();
            loop {
                if queue.is_empty() {
                    match job_rx.recv() {
                        Ok(job) => queue.push_back(job),
                        Err(_) => break,
                    }
                }
                while let Ok(job) = job_rx.try_recv() {
                    queue.push_back(job);
                }
                if queue.len() > 1 {
                    let mut latest_folder: HashMap<u64, u64> = HashMap::new();
                    for job in &queue {
                        if let ListJob::Folder { tab_id, generation, .. } = job {
                            latest_folder.insert(*tab_id, *generation);
                        }
                    }
                    queue.retain(|job| match job {
                        ListJob::Folder { tab_id, generation, .. } => {
                            latest_folder.get(tab_id).is_none_or(|&latest| *generation == latest)
                        }
                        ListJob::Child { tab_id, generation, .. } => {
                            latest_folder.get(tab_id).is_none_or(|&latest| *generation == latest)
                        }
                        ListJob::DropEntries(_) => true,
                    });
                }
                let Some(job) = queue.pop_front() else { continue };
                let msg = match job {
                    ListJob::DropEntries(entries) => {
                        drop(entries);
                        continue;
                    }
                    ListJob::Folder { tab_id, generation, folder, sort, record, reselect } => {
                        let result = list_visible(&folder).map(|mut entries| {
                            fs::sort_entries(&mut entries, sort);
                            entries
                        });
                        ListResult::Folder { tab_id, generation, folder, record, reselect, sorted_by: sort, result }
                    }
                    ListJob::Child { tab_id, generation, parent } => {
                        let result = list_visible(&parent);
                        ListResult::Child { tab_id, generation, parent, result }
                    }
                };
                if result_tx.send(msg).is_err() {
                    break;
                }
                hooks::wake_all();
            }
        })
        .ok()
        .map(|_| job_tx)
}

fn set_shell_icon(items: &mut [ShellItem], key: u32, icon: Bitmap) {
    for item in items {
        if item.key == key {
            item.icon = Some(icon);
            return;
        }
        set_shell_icon(&mut item.children, key, icon.clone());
    }
}

pub(super) fn forget_stale_cut() {
    if let Some(cut) = file_ops::cut_files()
        && cut.sequence != file_ops::clipboard_sequence()
    {
        file_ops::clear_cut_files();
    }
}

pub(super) fn list_visible(folder: &Path) -> Result<Vec<Entry>, String> {
    if fs::is_recycle_bin(folder) {
        return Ok(recycle::list());
    }
    let settings = Settings::current();
    let mut entries = fs::list(folder).map_err(|err| format!("{}: {err}", folder.display()))?;
    if !settings.show_hidden {
        entries.retain(|e| !e.hidden);
    }
    Ok(entries)
}

pub(super) fn compute_completions(typed: &str) -> Vec<PathBuf> {
    let (dir, prefix) = fs::split_for_completion(typed);
    match dir {
        None => shell::drives()
            .into_iter()
            .map(|drive| drive.root)
            .filter(|root| root.to_string_lossy().to_uppercase().starts_with(&prefix.to_uppercase()))
            .collect(),
        Some(dir) => fs::complete_dirs(Path::new(dir), prefix, MAX_SUGGESTIONS)
            .into_iter()
            .map(|name| Path::new(dir).join(name))
            .collect(),
    }
}

pub(super) fn same_path(a: &Path, b: &Path) -> bool {
    a.as_os_str().eq_ignore_ascii_case(b.as_os_str())
}

pub(super) fn parse_exclusions(text: &str) -> Vec<String> {
    text.split(',').map(str::trim).filter(|n| !n.is_empty()).map(str::to_string).collect()
}

pub(super) fn update_key(status: &UpdateStatus) -> u8 {
    match status {
        UpdateStatus::Idle => 0,
        UpdateStatus::Checking => 1,
        UpdateStatus::UpToDate => 2,
        UpdateStatus::Failed => 3,
        UpdateStatus::Available { .. } => 4,
    }
}

pub(super) fn drive_label(drive: &Drive) -> String {
    let root = drive.root.to_string_lossy();
    if drive.label.is_empty() {
        root.into_owned()
    } else {
        format!("{} ({})", drive.label, &root[..root.len().min(2)])
    }
}

pub(super) fn crumbs(path: &Path) -> Vec<(String, PathBuf)> {
    // The Recycle Bin is a place of its own, with nothing above it.
    if fs::is_recycle_bin(path) {
        return vec![(i18n::strings().recycle_bin.to_string(), path.to_path_buf())];
    }
    path.ancestors()
        .map(|ancestor| {
            let name = ancestor
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| ancestor.to_string_lossy().trim_end_matches(['\\', '/']).to_string());
            (name, ancestor.to_path_buf())
        })
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect()
}

/// A folder's name as a tab shows it: the last part of its path, the drive, or the Recycle Bin.
pub(super) fn folder_name(path: &Path) -> String {
    if fs::is_recycle_bin(path) {
        return i18n::strings().recycle_bin.to_string();
    }
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.to_string_lossy().into_owned())
}

pub(super) fn picture_of(app: &mut Browser, ui: &mut Ui, bitmap: &Arc<Bitmap>) -> Picture {
    app.pictures.get_or_insert(ui, bitmap)
}

pub(super) fn zone_of(app: &Browser, of: &taut::Response, key: SpotKey, target: impl Into<Target>, priority: u8) {
    dnd::record(
        &app.drop_zones,
        ZoneRect { x: of.rect.x, y: of.rect.y, w: of.rect.w, h: of.rect.h },
        key,
        target,
        priority,
    );
}

pub(super) fn drop_over(app: &Browser, key: &SpotKey) -> bool {
    app.drop_hover.as_ref() == Some(key)
}

pub(super) fn fill_sizes(entries: &mut [Entry], on: bool) -> bool {
    let mut changed = false;
    for entry in entries {
        if entry.is_dir && entry.origin().is_none() {
            let next = if on { folder_sizes::lookup(&entry.path()) } else { None };
            let next_bytes = next.map_or(0, |s| s.bytes);
            if entry.folder_size() != next || entry.size != next_bytes {
                entry.set_folder_size(next);
                entry.size = next_bytes;
                changed = true;
            }
        }
    }
    changed
}

pub(super) fn type_label(entry: &Entry) -> Cow<'static, str> {
    let s = i18n::strings();
    if entry.is_dir {
        Cow::Borrowed(s.folder)
    } else if entry.ext.is_empty() {
        Cow::Borrowed(s.file)
    } else if entry.ext.as_ref() == "lnk" {
        Cow::Borrowed(s.shortcut)
    } else if entry.ext.as_ref() == "url" {
        Cow::Borrowed(s.internet_shortcut)
    } else {
        let ext = entry.ext.as_ref();
        if ext.is_ascii() && ext.len() <= 32 {
            let mut buf = [0u8; 32];
            for (dst, &src) in buf.iter_mut().zip(ext.as_bytes()) {
                *dst = src.to_ascii_uppercase();
            }
            let upper = std::str::from_utf8(&buf[..ext.len()]).unwrap();
            Cow::Owned((s.file_of_type)(upper))
        } else {
            Cow::Owned((s.file_of_type)(&ext.to_uppercase()))
        }
    }
}

pub(super) fn step_selection(app: &mut Browser, delta: isize) {
    app.step_cursor(delta, Mods::NONE);
}

pub(super) fn tree_side(app: &mut Browser, delta: isize) {
    let Some(row) = app.here().cursor.or_else(|| app.selection().iter().next()) else { return };
    let Some(entry) = app.entry(row).cloned() else { return };
    let path = entry.path();
    let expanded = entry.is_dir && app.here().children.contains_key(&path);
    let depth = app.here().row_depth(row);
    if delta < 0 {
        if expanded {
            app.toggle_folder(path);
        } else if depth > 0
            && let Some(parent) = (0..row).rev().find(|&ix| app.here().row_depth(ix) < depth)
        {
            app.here_mut().selection = Selection::default();
            app.here_mut().selection.add(parent..parent + 1);
            app.here_mut().cursor = Some(parent);
        }
    } else if entry.is_dir && !expanded {
        app.toggle_folder(path);
    } else if expanded && row + 1 < app.row_count() && app.here().row_depth(row + 1) > depth {
        app.here_mut().selection = Selection::default();
        app.here_mut().selection.add(row + 1..row + 2);
        app.here_mut().cursor = Some(row + 1);
    }
}

pub(super) struct Tile {
    pub(super) w: f32,
    pub(super) h: f32,
    pub(super) image: f32,
    pub(super) icon: IconSize,
    pub(super) thumb: u32,
    pub(super) horizontal: bool,
}

pub(super) fn tile_of(mode: ViewMode) -> Tile {
    match mode {
        ViewMode::MediumIcons => {
            Tile { w: 100.0, h: 112.0, image: 48.0, icon: IconSize::ExtraLarge, thumb: 96, horizontal: false }
        }
        ViewMode::LargeIcons => {
            Tile { w: 148.0, h: 156.0, image: 96.0, icon: IconSize::Jumbo, thumb: 160, horizontal: false }
        }
        ViewMode::ExtraLargeIcons => {
            Tile { w: 232.0, h: 244.0, image: 192.0, icon: IconSize::Jumbo, thumb: 256, horizontal: false }
        }
        _ => Tile { w: 260.0, h: 28.0, image: 16.0, icon: IconSize::Small, thumb: 0, horizontal: true },
    }
}

/// Top-level window description matching the exact 1:1 GPUI layout hierarchy:
/// 1. `chrome::describe_titlebar` (34px full width)
/// 2. Main row (`Grow`):
///    - `chrome::describe_sidebar` (left, full height below TitleBar)
///    - Right column (`Grow`):
///      - `chrome::describe_tabs` (36px, right column only)
///      - `chrome::describe_address_bar`
///      - Files + Preview row (`Grow`) + `overlays::describe_snackbar`
///      - `views::describe_status_bar` (30px, right column only)
/// 3. Dialog overlays (`overlays::describe_settings`, `overlays::describe_about`, `overlays::describe_dialogs`)
pub(super) fn describe(app: &mut Browser, ui: &mut Ui) {
    if app.tabs.is_empty() {
        return;
    }
    if app.poll_ops()
        | app.poll_menu()
        | app.poll_listings()
        | app.poll_suggestions()
        | app.poll_places()
        | app.poll_drives()
    {
        ui.rerun();
    }
    app.drop_zones.borrow_mut().clear();
    app.titlebar_rects.clear();
    app.menu_drawn = false;
    app.pictures.flush_dropped(ui);

    app.sync_settings();
    ui.set_smooth_scroll(true);
    ui.theme = crate::theme::taut_theme(app.settings.theme, app.settings.accent);

    forget_stale_cut();
    let cut = file_ops::cut_files();

    // Root column
    ui.column().grow().open();

    // 1. Custom 34px frameless titlebar (full width)
    chrome::describe_titlebar(app, ui);

    // 2. Main row (Sidebar on left, Tabs + Address Bar + Files/Preview + Status Bar on right)
    ui.row().grow().align(Align::Start, Align::Spread).open();

    // Left: Sidebar + overlay resize handle (full height below TitleBar; handles its own spring collapse)
    if let Some(action) = chrome::describe_sidebar(app, ui) {
        match action {
            chrome::PlaceAction::Open(path) => app.sidebar_open(path, false),
            chrome::PlaceAction::Tab(path) => app.sidebar_open(path, true),
        }
        ui.rerun();
    }

    // Right column
    ui.column().grow().open();

    // 2a. Tab bar (36px, right column only)
    chrome::describe_tabs(app, ui);

    // 2b. Address bar + filter
    let addr = chrome::describe_address_bar(app, ui);

    // Keyboard shortcuts (global & file-view)
    if ui.keys("Ctrl+,") {
        app.open_settings();
        ui.rerun();
    }

    if !app.dialog_open() {
        if ui.keys("Ctrl+T") {
            app.new_tab();
            ui.rerun();
        }
        if ui.keys("Ctrl+N") {
            app.open_window(app.folder().clone());
            ui.rerun();
        }
        if ui.keys("Ctrl+W") {
            app.close_tab(app.active);
            ui.rerun();
        }
        if ui.keys("Ctrl+Tab") {
            app.next_tab();
            ui.rerun();
        }
        if ui.keys("Ctrl+B") {
            app.toggle_sidebar();
            ui.rerun();
        }
    }

    // File keys before the table: a focused table swallows F2 and Ctrl+C for its own cells.
    let chrome_typing = addr.path_focused || addr.filter_focused;
    if !chrome_typing && app.rename().is_none() && !app.dialog_open() {
        if ui.keys("Ctrl+A") {
            let len = app.row_count();
            app.here_mut().selection = Selection::default();
            app.here_mut().selection.add(0..len);
            ui.rerun();
        }
        if ui.keys("Ctrl+C") && !app.in_bin() {
            app.put_on_clipboard(false);
        }
        if ui.keys("Ctrl+X") && !app.in_bin() {
            app.put_on_clipboard(true);
            ui.rerun();
        }
        if ui.keys("Ctrl+V") {
            app.paste();
            ui.rerun();
        }
        if ui.keys("F2") && !app.in_bin() {
            app.here_mut().rename_selected();
            ui.rerun();
        }
        if ui.keys("Delete") {
            app.delete_selected(true);
            ui.rerun();
        }
        if ui.keys("Shift+Delete") {
            app.delete_selected(false);
            ui.rerun();
        }
        if ui.keys("Ctrl+Shift+N") && !app.in_bin() {
            app.here_mut().new_folder();
            ui.rerun();
        }
        if ui.keys("Ctrl+H") {
            Settings::apply(|settings| settings.show_hidden = !settings.show_hidden);
            ui.rerun();
        }
        if ui.keys("Alt+Enter") {
            let mut paths = app.here().selected_paths();
            if paths.is_empty() && !app.in_bin() {
                paths.push(app.folder().clone());
            }
            if !app.in_bin() {
                Browser::show_properties(&paths);
            }
        }
        if ui.keys("Alt+P") {
            app.preview_pane = !app.preview_pane;
            let open = app.preview_pane;
            Settings::apply(|settings| settings.preview_pane = open);
            ui.rerun();
        }
        if ui.keys("Ctrl+Space") {
            app.toggle_cursor_selection();
            ui.rerun();
        }
        if app.here().view() == ViewMode::Tree {
            if ui.key(Key::Left, Mods::NONE) {
                tree_side(app, -1);
                ui.rerun();
            }
            if ui.key(Key::Right, Mods::NONE) {
                tree_side(app, 1);
                ui.rerun();
            }
        } else if !app.here().view().is_table() {
            let cols = app.grid_columns.max(1) as isize;
            let mods = ui.mods();
            if ui.key(Key::Left, mods) {
                app.step_cursor(-1, mods);
                ui.rerun();
            }
            if ui.key(Key::Right, mods) {
                app.step_cursor(1, mods);
                ui.rerun();
            }
            if ui.key(Key::Up, mods) {
                app.step_cursor(-cols, mods);
                ui.rerun();
            }
            if ui.key(Key::Down, mods) {
                app.step_cursor(cols, mods);
                ui.rerun();
            }
        }
    }

    // 2c. Files + Preview row (Grow)
    ui.row().grow().align(Align::Start, Align::Spread).open();
    let file_out = views::describe_file_view(app, ui, cut.as_ref());
    if app.preview_pane {
        views::describe_preview(app, ui);
    }
    ui.close();

    // Snackbar pinned bottom-center over the file area
    overlays::describe_snackbar(app, ui);

    // 2d. Status bar (30px, right column only)
    views::describe_status_bar(app, ui);

    ui.close(); // Right column
    ui.close(); // Main row
    ui.close(); // Root column

    // 3. Dialog overlays
    overlays::describe_settings(app, ui);
    overlays::describe_about(app, ui);
    overlays::describe_dialogs(app, ui);

    match file_out.rename_commit {
        Some(true) => {
            app.commit_rename(true);
            ui.rerun();
        }
        Some(false) => {
            app.here_mut().rename = None;
            ui.rerun();
        }
        None => {}
    }

    if !app.dialog_open() && ui.keys("Ctrl+L") {
        app.here_mut().begin_edit_path();
        app.request_completions();
        ui.rerun();
    }
    if !app.dialog_open() && ui.keys("Ctrl+F") {
        app.here_mut().focus_filter = true;
        ui.rerun();
    }
    if !app.dialog_open() && ui.keys("F5") {
        app.refresh();
        ui.rerun();
    }
    if !app.dialog_open() && ui.keys("Alt+Left") {
        app.go_back();
        ui.rerun();
    }
    if !app.dialog_open() && ui.keys("Alt+Right") {
        app.go_forward();
        ui.rerun();
    }
    if !app.dialog_open() && ui.keys("Alt+Up") {
        app.go_up();
        ui.rerun();
    }
    if addr.path_enter {
        app.go_typed_path();
        ui.rerun();
    }
    let typing = chrome_typing || app.rename().is_some() || app.dialog_open();
    if !typing && ui.key(Key::Backspace, Mods::NONE) {
        app.go_up();
        ui.rerun();
    }
    if file_out.open_many {
        app.open_selection();
        ui.rerun();
    } else if let Some(row) = file_out.opened {
        app.open_row(row);
        ui.rerun();
    }
    if let Some(text) = app.copy_text.take() {
        ui.copy(&text);
    }
    app.close_menu_if_idle();
    // An operation can finish while this frame is being described: list again on the next run.
    if app.poll_ops()
        | app.poll_menu()
        | app.poll_listings()
        | app.poll_suggestions()
        | app.poll_places()
        | app.poll_drives()
    {
        ui.rerun();
    }
}

impl Hosted for Browser {
    fn attach(&mut self, hwnd: isize) {
        self.hwnd = hwnd;
        self.schedule_rewatch();
        self.sync_folder_sizes(true, false);
        self.start_bench();
    }

    fn after_paint(&mut self) {
        self.bench_painted();
        if self.startup_deferred && !self.here().loading {
            self.start_deferred_startup();
        }
    }

    fn poll_bench(&mut self) -> bool {
        self.drive_bench()
    }

    fn bench_in(&self) -> Option<Duration> {
        self.bench.wait_until.map(|at| at.saturating_duration_since(Instant::now()))
    }

    fn take_quit(&mut self) -> bool {
        std::mem::take(&mut self.bench.quit)
    }

    fn bin_changed(&mut self) {
        recycle::check_async();
        if fs::is_recycle_bin(self.folder()) {
            self.folder_changed();
        }
    }

    fn folder_changed(&mut self) {
        if self.rewatch_at.is_some() || self.reload_at.is_some() {
            return;
        }
        let items = self.here().listed.len() as u64;
        let delay = Duration::from_millis((100 + items / 400).min(2000));
        self.reload_at = Some(Instant::now() + delay);
    }

    fn take_native_menu(&mut self) -> Option<(PathBuf, Vec<PathBuf>)> {
        self.native.take()
    }

    fn after_native_menu(&mut self) {
        self.refresh();
    }

    fn drop_zones(&self) -> SharedZones {
        self.drop_zones.clone()
    }

    fn take_file_drag(&mut self) -> Option<Vec<PathBuf>> {
        self.file_drag.take()
    }

    fn on_hook(&mut self, event: HookEvent) {
        Browser::on_hook(self, event);
    }

    fn poll_reload(&mut self) -> bool {
        let settings = self.sync_settings();
        let places = self.poll_places();
        let drives = self.poll_drives();
        let listings = self.poll_listings();
        let suggestions = self.poll_suggestions();
        let ops = self.poll_ops();
        let icons = self.poll_icons();
        let menu = self.poll_menu();
        let sizes = if let Some(ev) = folder_sizes::poll() {
            self.sync_folder_sizes(ev.requeue, false);
            true
        } else {
            false
        };
        let update = if self.about_open {
            let key = update_key(&update::status());
            let changed = key != self.update_seen;
            self.update_seen = key;
            changed
        } else {
            false
        };
        let now = Instant::now();
        if self.rewatch_at.is_some_and(|at| now >= at) {
            self.rewatch_at = None;
            self.rewatch();
        }
        let mut expired = false;
        if self.snackbar.as_ref().is_some_and(|bar| now >= bar.expires_at) {
            self.snackbar = None;
            expired = true;
        }
        if self.error_banner.as_ref().is_some_and(|(_, at)| now >= *at) {
            self.error_banner = None;
            expired = true;
        }
        if self.reload_at.is_some_and(|at| now >= at) {
            self.reload_at = None;
            self.reload(Reselect::Keep);
            true
        } else {
            settings || places || drives || listings || suggestions || ops || icons || update || menu || sizes || expired
        }
    }

    fn reload_in(&self) -> Option<Duration> {
        let now = Instant::now();
        let reload = self.reload_at.map(|at| at.saturating_duration_since(now));
        let rewatch = self.rewatch_at.map(|at| at.saturating_duration_since(now));
        let snackbar = self.snackbar.as_ref().map(|bar| bar.expires_at.saturating_duration_since(now));
        let err_banner = self.error_banner.as_ref().map(|(_, at)| at.saturating_duration_since(now));
        let ops = (!self.pending.is_empty()).then_some(Duration::from_millis(50));
        let update = (self.about_open && matches!(update::status(), UpdateStatus::Checking))
            .then_some(Duration::from_millis(100));
        let menu = (self.shell_load.is_some() || self.shell.as_ref().is_some_and(|shell| shell.late.is_some()))
            .then_some(Duration::from_millis(50));
        let sizes = self.sizes_pending.then_some(Duration::from_millis(300));
        [reload, rewatch, snackbar, err_banner, ops, update, menu, sizes].into_iter().flatten().min()
    }

    fn take_open_request(&mut self) -> Option<(TabCargo, Option<shell::ScreenPoint>)> {
        self.open_request.take()
    }

    fn tab_drag(&self) -> Option<(String, PathBuf)> {
        let id = self.tab_drag?;
        let tab = self.tabs.iter().find(|tab| tab.id == id)?;
        Some((tab.title(), tab.folder.clone()))
    }

    fn take_dragged_tab(&mut self) -> Option<TabCargo> {
        let id = self.tab_drag.take()?;
        let ix = self.tabs.iter().position(|tab| tab.id == id)?;
        let cargo = self.tabs[ix].cargo();
        let mut removed = self.tabs.remove(ix);
        let old = std::mem::take(&mut removed.listed);
        self.drop_entries_async(old);
        if self.tabs.is_empty() {
            self.active = 0;
            self.watch = None;
            self.rewatch_at = None;
        } else {
            let active = if self.active > ix || self.active >= self.tabs.len() {
                self.active.saturating_sub(1)
            } else {
                self.active
            };
            self.active = usize::MAX;
            self.switch_tab(active.min(self.tabs.len() - 1));
        }
        Some(cargo)
    }

    fn insert_tab(&mut self, cargo: TabCargo, cursor: shell::ScreenPoint) {
        let index = self.insert_index(cursor).min(self.tabs.len());
        self.incoming = None;
        if self.async_io {
            let folder = cargo.folder.clone();
            self.tabs.insert(index, Tab::from_cargo_pending(cargo));
            self.spawn_list_folder(index, folder, false, Reselect::Keep);
        } else {
            self.tabs.insert(index, Tab::from_cargo(cargo));
        }
        self.active = usize::MAX;
        self.switch_tab(index);
    }

    fn show_incoming(&mut self, title: String, cursor: shell::ScreenPoint) {
        let index = self.insert_index(cursor);
        if self.incoming.as_ref().is_none_or(|(shown, at)| shown != &title || *at != index) {
            self.incoming = Some((title, index));
        }
    }

    fn clear_incoming(&mut self) {
        self.incoming = None;
    }

    fn tab_count(&self) -> usize {
        self.tabs.len()
    }

    fn end_tab_drag(&mut self) {
        self.tab_drag = None;
        self.incoming = None;
    }

    fn custom_titlebar(&self) -> bool {
        true
    }

    fn titlebar_hit(&self, x: f32, y: f32) -> TitlebarHit {
        self.titlebar_rects.hit(x, y)
    }

    fn is_dark_theme(&self) -> bool {
        self.settings.theme.is_dark()
    }

    fn take_window_command(&mut self) -> Option<WindowCommand> {
        self.window_cmd.take()
    }

    fn tab_strip_rect(&self) -> Option<taut::Rect> {
        self.tab_strip_rect
    }

    fn navigate_button(&mut self, forward: bool) {
        if forward {
            self.go_forward();
        } else {
            self.go_back();
        }
    }

    fn drag_preview_theme(&self) -> DragPreviewTheme {
        let p = self.palette;
        DragPreviewTheme {
            bg: p.popover.0 & 0x00ff_ffff,
            border: p.border.0 & 0x00ff_ffff,
            primary: p.primary.0 & 0x00ff_ffff,
            text: p.fg.0 & 0x00ff_ffff,
            muted: p.muted_fg.0 & 0x00ff_ffff,
            dark: p.is_dark,
        }
    }

    fn extra_key_event(&mut self, vk: u32, mods: Mods) -> bool {
        // VK_OEM_COMMA = 0xBC: Ctrl+, opens Settings.
        if vk == 0xBC && mods.ctrl && !mods.alt && !mods.shift {
            self.open_settings();
            return true;
        }
        false
    }

    fn popup_request(&mut self) -> Option<PopupRequest> {
        let state = self.popup_menu.as_ref()?;
        Some(PopupRequest {
            anchor_x: state.anchor.0,
            anchor_y: state.anchor.1,
            width: state.width,
            height: state.height,
        })
    }

    fn describe_popup(&mut self, ui: &mut Ui, flipped_up: bool) -> bool {
        self.sync_settings();
        ui.theme = crate::theme::taut_theme(self.settings.theme, self.settings.accent);
        overlays::describe_popup_menu(self, ui, flipped_up)
    }

    fn popup_closed(&mut self) {
        self.close_popup_menu();
    }
}

pub fn run(start: PathBuf) {
    Settings::install(Settings::load());
    i18n::init();
    icons::init();
    folder_sizes::init();
    hooks::init_host();

    // Register worker push wakeups so background results wake host windows immediately.
    icons::set_wake(hooks::wake_all);
    folder_sizes::set_wake(hooks::wake_all);
    file_ops::set_wake(hooks::wake_all);
    update::set_wake(hooks::wake_all);
    recycle::set_wake(hooks::wake_all);
    recycle::check_async();

    let settings = Settings::current();
    folder_sizes::configure(settings.folder_sizes, &settings.size_exclusions);
    shell::set_menu_theme(settings.theme.is_dark());
    let app = Browser::new_async(start);
    taut_host::run(
        taut_host::WindowSpec {
            title: "FileManager",
            width: 1280.0,
            height: 800.0,
            min_width: 420.0,
            min_height: 260.0,
        },
        app,
        describe,
        Browser::from_cargo_async,
    );
    while file_ops::running() > 0 {
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Mutex, MutexGuard};
    use taut::testing::Trial;
    use taut::{Point, Role};

    use crate::i18n::Language;
    use crate::theme::ThemeChoice;
    use crate::update::VERSION;

    /// Settings are process-wide, and the sidebar writes them. Tests take this so one
    /// cannot collapse the sidebar under another.
    static SETTINGS: Mutex<()> = Mutex::new(());

    pub(super) fn lock_settings() -> MutexGuard<'static, ()> {
        SETTINGS.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn made(tag: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!("fm-taut-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("docs")).unwrap();
        std::fs::create_dir_all(root.join("pictures")).unwrap();
        std::fs::write(root.join("notes.txt"), b"abc").unwrap();
        std::fs::write(root.join("docs").join("plan.txt"), b"plan").unwrap();
        root
    }

    fn names(trial: &Trial<Browser>) -> Vec<String> {
        trial.app.here().entries_iter().map(|e| e.name.to_string()).collect()
    }

    fn wait_until(trial: &mut Trial<Browser>, mut done: impl FnMut(&Trial<Browser>) -> bool) {
        for _ in 0..80 {
            trial.app.poll_ops();
            if trial.app.pending.is_empty() && done(trial) {
                trial.run();
                return;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        trial.app.poll_ops();
        trial.run();
    }

    /// Native icons arrive on worker threads. Trial panics if they show up on an idle
    /// re-describe, so tests wait until the listed rows have theirs before going on.
    pub(super) fn settle_icons(trial: &mut Trial<Browser>) {
        icons::init();
        for _ in 0..120 {
            trial.app.poll_icons();
            let listing = listing_images_ready(&trial.app);
            let places = sidebar_icons_ready(&trial.app);
            if listing && places {
                trial.run();
                return;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        trial.run();
    }

    fn listing_images_ready(app: &Browser) -> bool {
        let mode = app.here().view();
        let tile = tile_of(mode);
        let icon = if mode == ViewMode::CoverFlow {
            IconSize::Jumbo
        } else if mode.is_table() {
            IconSize::Small
        } else {
            tile.icon
        };
        let thumb = if mode == ViewMode::CoverFlow { 256 } else { tile.thumb };
        let listing = app.here().entries_iter().all(|entry| {
            icons::icon_bitmap(entry, icon).is_some()
                && (thumb == 0 || icons::thumbnail_bitmap(entry, thumb).is_some())
        });
        let preview = !app.preview_pane
            || app.here().selected_entries().iter().all(|entry| {
                icons::icon_bitmap(entry, IconSize::Jumbo).is_some()
                    && icons::thumbnail_bitmap(entry, 512).is_some()
            });
        listing && preview
    }

    fn sidebar_icons_ready(app: &Browser) -> bool {
        let mut paths = app.favorites();
        paths.extend(app.drives.iter().map(|drive| drive.root.clone()));
        paths.push(PathBuf::from(fs::RECYCLE_BIN));
        paths.iter().all(|path| icons::icon_bitmap(&Entry::folder(path), IconSize::Small).is_some())
    }

    #[test]
    fn lists_a_folder_and_goes_in_and_up() {
        let _settings = lock_settings();
        Settings::install(Settings::default());
        let root = made("m1");
        let mut trial = Trial::new(Browser::new(root.clone()), describe);
        trial.resize(760.0, 420.0, 1.0);
        settle_icons(&mut trial);
        assert_eq!(names(&trial), ["docs", "pictures", "notes.txt"]);
        assert_eq!(trial.app.here().dir_count, 2);
        assert_eq!(trial.app.here().file_count, 1);
        assert!(trial.has(Role::Cell, "docs") && trial.has(Role::Cell, "notes.txt"), "{}", trial.dump());

        let docs = trial.center_of(Role::Cell, "docs");
        trial.double_click(docs);
        assert_eq!(trial.app.folder(), &root.join("docs"));
        assert_eq!(names(&trial), ["plan.txt"]);

        trial.key("Backspace");
        settle_icons(&mut trial);
        assert_eq!(trial.app.folder(), &root);
        assert_eq!(names(&trial), ["docs", "pictures", "notes.txt"]);

        trial.press(Role::Button, "Up");
        settle_icons(&mut trial);
        assert_eq!(trial.app.folder(), root.parent().unwrap());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn history_filter_path_and_reload() {
        let _settings = lock_settings();
        Settings::install(Settings::default());
        let root = made("m2");
        let mut trial = Trial::new(Browser::new(root.clone()), describe);
        trial.resize(860.0, 480.0, 1.0);
        settle_icons(&mut trial);

        let docs = trial.center_of(Role::Cell, "docs");
        trial.double_click(docs);
        settle_icons(&mut trial);
        assert_eq!(trial.app.folder(), &root.join("docs"));
        trial.press(Role::Button, "Back");
        assert_eq!(trial.app.folder(), &root);
        trial.press(Role::Button, "Forward");
        assert_eq!(trial.app.folder(), &root.join("docs"));
        trial.key("Alt+Left");
        assert_eq!(trial.app.folder(), &root);

        trial.fill("Filter…", "note");
        assert_eq!(names(&trial), ["notes.txt"]);
        trial.fill("Filter…", "");
        assert_eq!(names(&trial), ["docs", "pictures", "notes.txt"]);

        trial.key("Ctrl+L");
        trial.fill("Path", &root.join("pictures").display().to_string());
        trial.key("Enter");
        settle_icons(&mut trial);
        assert_eq!(trial.app.folder(), &root.join("pictures"));

        trial.key("Ctrl+L");
        trial.fill("Path", "no such folder");
        trial.key("Enter");
        assert_eq!(trial.app.folder(), &root.join("pictures"));
        assert!(trial.app.error().as_ref().is_some_and(|e| e.contains("no such folder")), "{}", trial.dump());

        trial.press(Role::Button, "Back");
        assert_eq!(trial.app.folder(), &root);
        std::fs::write(root.join("later.txt"), b"x").unwrap();
        trial.key("F5");
        assert!(names(&trial).iter().any(|name| name == "later.txt"), "{:?}", names(&trial));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn selects_renames_and_makes_a_folder() {
        let _settings = lock_settings();
        Settings::install(Settings::default());
        let root = made("m4");
        let mut trial = Trial::new(Browser::new(root.clone()), describe);
        trial.resize(860.0, 480.0, 1.0);
        settle_icons(&mut trial);

        let notes = trial.center_of(Role::Cell, "notes.txt");
        trial.click(notes);
        assert_eq!(trial.app.selection().len(), 1);

        trial.key("Ctrl+A");
        assert_eq!(trial.app.selection().len(), 3);

        trial.click(notes);
        trial.key("F2");
        assert!(trial.app.rename().is_some(), "{}", trial.dump());
        trial.fill("Name", "notes-renamed.txt");
        trial.key("Enter");
        wait_until(&mut trial, |trial| root.join("notes-renamed.txt").exists() && trial.app.rename().is_none());
        assert!(root.join("notes-renamed.txt").exists(), "{:?} {:?}", names(&trial), trial.app.error());
        assert!(!root.join("notes.txt").exists());

        trial.key("Ctrl+Shift+N");
        wait_until(&mut trial, |trial| trial.app.here().entries_iter().any(|e| e.name.as_ref() == "New folder"));
        assert!(root.join("New folder").is_dir(), "{:?}", names(&trial));
        trial.key("Escape");
        assert!(trial.app.rename().is_none());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn native_icons_reach_the_rows() {
        let _settings = lock_settings();
        Settings::install(Settings::default());
        icons::init();
        let root = made("m5");
        let mut trial = Trial::new(Browser::new(root.clone()), describe);
        trial.resize(860.0, 480.0, 1.0);
        settle_icons(&mut trial);
        assert!(
            trial.app.here().entries_iter().all(|entry| icons::icon_bitmap(entry, IconSize::Small).is_some()),
            "icons did not load"
        );
        assert!(!trial.app.pictures.is_empty(), "no taut pictures were made from the icon bitmaps");
        let bitmap = icons::icon_bitmap(trial.app.entry(0).unwrap(), IconSize::Small).unwrap();
        let pixels = &bitmap.pixels;
        assert_eq!(pixels.len(), (bitmap.width * bitmap.height) as usize);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn tabs_open_switch_and_close() {
        let _settings = lock_settings();
        Settings::install(Settings::default());
        let root = made("m6");
        std::fs::create_dir_all(root.join("pictures").join("docs")).unwrap();
        std::fs::write(root.join("pictures").join("docs").join("shot.txt"), b"shot").unwrap();
        let mut trial = Trial::new(Browser::new(root.clone()), describe);
        trial.resize(960.0, 520.0, 1.0);
        settle_icons(&mut trial);
        let root_name = folder_name(&root);
        assert!(trial.has(Role::Tab, &root_name), "{}", trial.dump());
        assert_eq!(trial.app.tabs.len(), 1);

        trial.key("Ctrl+T");
        assert_eq!(trial.app.tabs.len(), 2);
        assert_eq!(trial.app.folder(), &root);

        let docs = trial.center_of(Role::Cell, "docs");
        trial.double_click(docs);
        settle_icons(&mut trial);
        assert_eq!(trial.app.folder(), &root.join("docs"));

        trial.key("Ctrl+Tab");
        settle_icons(&mut trial);
        assert_eq!(trial.app.active, 0);
        assert_eq!(trial.app.folder(), &root);
        trial.key("Ctrl+Tab");
        settle_icons(&mut trial);
        assert_eq!(trial.app.folder(), &root.join("docs"));

        trial.press(Role::Tab, &root_name);
        settle_icons(&mut trial);
        assert_eq!(trial.app.folder(), &root);

        trial.key("Ctrl+W");
        assert_eq!(trial.app.tabs.len(), 1);
        assert_eq!(trial.app.folder(), &root.join("docs"));
        trial.key("Ctrl+W");
        assert_eq!(trial.app.tabs.len(), 1, "the last tab stays");

        trial.key("Ctrl+T");
        trial.key("Ctrl+L");
        trial.fill("Path", &root.join("pictures").display().to_string());
        trial.key("Enter");
        settle_icons(&mut trial);
        assert_eq!(trial.app.folder(), &root.join("pictures"));
        let docs_here = trial.center_of(Role::Cell, "docs");
        trial.double_click(docs_here);
        settle_icons(&mut trial);
        assert_eq!(trial.app.folder(), &root.join("pictures").join("docs"));
        assert!(trial.has(Role::Tab, "docs"), "{}", trial.dump());
        let docs_tabs =
            trial.dump().lines().filter(|line| line.contains("Tab") && line.contains("\"docs\"")).count();
        assert!(docs_tabs >= 2, "two folders named docs should both appear:\n{}", trial.dump());

        trial.press(Role::Button, "New tab");
        assert_eq!(trial.app.tabs.len(), 3);

        let close = format!("Close {}", folder_name(trial.app.folder()));
        assert!(trial.has(Role::Button, &close), "{}", trial.dump());
        trial.press(Role::Button, &close);
        assert_eq!(trial.app.tabs.len(), 2);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn enter_opens_several_folders_as_tabs() {
        let _settings = lock_settings();
        Settings::install(Settings::default());
        let root = made("m6-enter");
        let mut trial = Trial::new(Browser::new(root.clone()), describe);
        trial.resize(960.0, 520.0, 1.0);
        settle_icons(&mut trial);

        let docs = trial.center_of(Role::Cell, "docs");
        trial.click(docs);
        trial.key("Ctrl+A");
        trial.key("Enter");
        settle_icons(&mut trial);
        assert_eq!(trial.app.tabs.len(), 3, "{}", trial.dump());
        assert_eq!(trial.app.folder(), &root.join("docs"));
        assert_eq!(trial.app.tabs[0].folder, root);
        assert_eq!(trial.app.tabs[1].folder, root.join("docs"));
        assert_eq!(trial.app.tabs[2].folder, root.join("pictures"));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn sidebar_opens_places_and_collapses() {
        let _settings = lock_settings();
        Settings::install(Settings::default());
        let root = made("m7");
        let mut trial = Trial::new(Browser::new(root.clone()), describe);
        trial.resize(1100.0, 640.0, 1.0);
        settle_icons(&mut trial);
        assert!(trial.has(Role::Fold, "FAVORITES") && trial.has(Role::Row, "Home"), "{}", trial.dump());
        assert!(trial.has(Role::Row, "Recycle Bin"), "{}", trial.dump());

        let from = Point { x: trial.app.sidebar_width + 2.0, y: 300.0 };
        trial.drag(from, Point { x: from.x + 70.0, y: from.y });
        assert!(trial.app.sidebar_width > SIDEBAR_DEFAULT + 40.0, "width {}", trial.app.sidebar_width);
        trial.double_click(Point { x: trial.app.sidebar_width + 2.0, y: 300.0 });
        assert_eq!(trial.app.sidebar_width, SIDEBAR_DEFAULT);

        let home =
            shell::known_folders().into_iter().find(|(known, _)| *known == KnownFolder::Home).map(|(_, path)| path);
        let home = home.expect("Home folder");
        trial.press(Role::Row, "Home");
        settle_icons(&mut trial);
        assert!(same_path(trial.app.folder(), &home), "{:?} {:?}", trial.app.folder(), home);

        trial.key("Ctrl+B");
        assert!(trial.app.sidebar_collapsed);
        assert!(!trial.has(Role::Row, "Home"), "{}", trial.dump());
        trial.key("Ctrl+B");
        settle_icons(&mut trial);
        assert!(!trial.app.sidebar_collapsed);
        assert!(trial.has(Role::Row, "Home"), "{}", trial.dump());

        trial.press(Role::Fold, "FAVORITES");
        assert!(!trial.app.favorites_open);
        assert!(!trial.has(Role::Row, "Home"), "{}", trial.dump());
        trial.press(Role::Fold, "FAVORITES");
        settle_icons(&mut trial);
        assert!(trial.app.favorites_open);

        if let Some(drive) = trial.app.drives.first() {
            let label = drive_label(drive);
            let root_drive = drive.root.clone();
            assert!(trial.has(Role::Row, &label), "{}", trial.dump());
            trial.press(Role::Row, &label);
            settle_icons(&mut trial);
            assert!(same_path(trial.app.folder(), &root_drive), "{:?} {:?}", trial.app.folder(), root_drive);
        }

        trial.press(Role::Row, "Recycle Bin");
        settle_icons(&mut trial);
        assert!(fs::is_recycle_bin(trial.app.folder()), "{:?}", trial.app.folder());
        assert!(trial.app.error().is_none(), "{:?}", trial.app.error());
        assert!(trial.has(Role::Button, "Recycle Bin") || trial.dump().contains("Recycle Bin"), "{}", trial.dump());
        assert!(!trial.dump().contains(fs::RECYCLE_BIN), "{}", trial.dump());

        let before = trial.app.tabs.len();
        let at = trial.center_of(Role::Row, "Home");
        trial.double_click(at);
        settle_icons(&mut trial);
        assert_eq!(trial.app.tabs.len(), before + 1);
        assert!(same_path(trial.app.folder(), &home));
        assert!(fs::is_recycle_bin(&trial.app.tabs[trial.app.active - 1].folder));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn settings_theme_language_and_about() {
        let _settings = lock_settings();
        Settings::install(Settings::default());
        let root = made("m8");
        let secret = root.join("secret.txt");
        std::fs::write(&secret, b"hidden").unwrap();
        let _ = std::process::Command::new("attrib").args(["+H", &secret.to_string_lossy()]).status();
        let mut trial = Trial::new(Browser::new(root.clone()), describe);
        trial.resize(1100.0, 720.0, 1.0);
        settle_icons(&mut trial);
        trial.app.reload(Reselect::Keep);
        settle_icons(&mut trial);
        assert!(names(&trial).iter().any(|name| name == "secret.txt"), "{:?}", names(&trial));

        trial.key("Ctrl+,");
        assert!(trial.app.settings_open);
        assert!(trial.has(Role::Dialog, "Settings"), "{}", trial.dump());
        assert!(trial.dump().contains("Show hidden files"), "{}", trial.dump());

        trial.press(Role::Tab, "Light");
        assert_eq!(Settings::current().theme, ThemeChoice::Light);
        trial.press(Role::Tab, "Dark");
        assert_eq!(Settings::current().theme, ThemeChoice::Dark);

        trial.press(Role::RadioButton, "Italiano");
        assert_eq!(Settings::current().language, Language::Italian);
        assert!(trial.dump().contains("Impostazioni"), "{}", trial.dump());
        assert!(trial.dump().contains("Mostra file nascosti"), "{}", trial.dump());
        trial.press(Role::RadioButton, "English");
        assert_eq!(Settings::current().language, Language::English);
        assert!(trial.dump().contains("Show hidden files"), "{}", trial.dump());

        trial.press(Role::Switch, "Show hidden files");
        settle_icons(&mut trial);
        assert!(!Settings::current().show_hidden);
        assert!(!names(&trial).iter().any(|name| name == "secret.txt"), "{:?}", names(&trial));

        trial.key("Escape");
        assert!(!trial.app.settings_open);

        trial.press(Role::Fold, "Menu");
        trial.press(Role::MenuItem, "About");
        assert!(trial.app.about_open);
        assert!(trial.has(Role::Dialog, "About"), "{}", trial.dump());
        assert!(trial.dump().contains("FileManager"), "{}", trial.dump());
        assert!(trial.dump().contains(VERSION), "{}", trial.dump());
        trial.key("Escape");
        assert!(!trial.app.about_open);

        Settings::install(Settings::default());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn context_menus_offer_item_background_and_sidebar_commands() {
        let _settings = lock_settings();
        Settings::install(Settings::default());
        let root = made("m9");
        let mut trial = Trial::new(Browser::new(root.clone()), describe);
        trial.resize(1100.0, 720.0, 1.0);
        settle_icons(&mut trial);

        let notes = trial.center_of(Role::Cell, "notes.txt");
        trial.right_click(notes);
        assert!(trial.has(Role::MenuItem, "Open"), "{}", trial.dump());
        assert!(trial.has(Role::MenuItem, "Copy"), "{}", trial.dump());
        assert!(trial.has(Role::MenuItem, "Rename"), "{}", trial.dump());
        assert!(trial.has(Role::MenuItem, "Copy path"), "{}", trial.dump());
        assert!(trial.has(Role::MenuItem, "Show more options"), "{}", trial.dump());
        trial.press(Role::MenuItem, "Copy path");
        assert_eq!(trial.app.selection().len(), 1);
        trial.key("Escape");

        let table = trial.find(Role::Table, "").rect;
        let background = Point { x: table.x + 40.0, y: table.y + table.h - 40.0 };
        trial.right_click(background);
        assert!(trial.has(Role::MenuItem, "New folder"), "{}", trial.dump());
        assert!(trial.has(Role::MenuItem, "Refresh"), "{}", trial.dump());
        assert!(trial.has(Role::Submenu, "Sort by") || trial.dump().contains("Sort by"), "{}", trial.dump());
        trial.press(Role::MenuItem, "New folder");
        settle_icons(&mut trial);
        assert!(root.join("New folder").is_dir(), "{:?}", names(&trial));
        trial.key("Escape");

        trial.right_click(trial.center_of(Role::Row, "Home"));
        assert!(trial.has(Role::MenuItem, "Open"), "{}", trial.dump());
        assert!(trial.has(Role::MenuItem, "Open in new tab"), "{}", trial.dump());
        assert!(trial.has(Role::MenuItem, "Open in new window"), "{}", trial.dump());
        assert!(trial.has(Role::MenuItem, "Remove from favorites"), "{}", trial.dump());
        trial.key("Escape");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn drops_files_and_reorders_favorites() {
        let _settings = lock_settings();
        Settings::install(Settings::default());
        let root = made("m10");
        let mut trial = Trial::new(Browser::new(root.clone()), describe);
        trial.resize(1100.0, 720.0, 1.0);
        settle_icons(&mut trial);

        let docs = trial.center_of(Role::Cell, "docs");
        let hit = trial.app.drop_zones.borrow().hit(docs.x, docs.y);
        assert!(
            matches!(hit, Some((SpotKey::Item(ref path), Target::Folder(ref dest))) if path == &root.join("docs") && dest == &root.join("docs")),
            "{hit:?}"
        );

        let notes = root.join("notes.txt");
        trial.app.drop_files(vec![notes.clone()], Target::Folder(root.join("docs")), DropKind::Move);
        wait_until(&mut trial, |trial| {
            root.join("docs").join("notes.txt").exists()
                && !trial.app.here().entries_iter().any(|entry| entry.name.as_ref() == "notes.txt")
        });
        settle_icons(&mut trial);
        assert!(root.join("docs").join("notes.txt").exists(), "{:?}", trial.app.error());
        assert!(!notes.exists());

        trial.app.drop_files(vec![root.join("pictures")], Target::Favorites, DropKind::Favorite);
        settle_icons(&mut trial);
        assert!(
            trial.app.favorites().iter().any(|path| same_path(path, &root.join("pictures"))),
            "{:?}",
            trial.app.favorites()
        );

        let favorites = trial.app.favorites();
        assert!(favorites.len() >= 2, "{favorites:?}");
        let first = trial.app.favorite_label(&favorites[0]);
        let second = trial.app.favorite_label(&favorites[1]);
        let from = trial.center_of(Role::Row, &first);
        let to = trial.center_of(Role::Row, &second);
        trial.drag(from, to);
        let after = trial.app.favorites();
        assert!(
            same_path(&after[0], &favorites[1]) && same_path(&after[1], &favorites[0]),
            "{after:?} from {favorites:?}"
        );

        let _ = std::fs::remove_dir_all(&root);
        Settings::install(Settings::default());
    }

    #[test]
    fn tabs_reorder_and_open_in_a_new_window() {
        let _settings = lock_settings();
        Settings::install(Settings::default());
        let root = made("m12");
        let mut trial = Trial::new(Browser::new(root.clone()), describe);
        trial.resize(1100.0, 640.0, 1.0);
        settle_icons(&mut trial);

        trial.key("Ctrl+T");
        trial.key("Ctrl+L");
        trial.fill("Path", &root.join("docs").display().to_string());
        trial.key("Enter");
        settle_icons(&mut trial);
        assert_eq!(trial.app.tabs.len(), 2);
        assert_eq!(trial.app.tabs[1].folder, root.join("docs"));

        let root_name = folder_name(&root);
        let from = trial.center_of(Role::Tab, "docs");
        let to = trial.center_of(Role::Tab, &root_name);
        trial.drag(from, to);
        settle_icons(&mut trial);
        assert_eq!(
            trial.app.tabs[0].folder,
            root.join("docs"),
            "{:?}",
            trial.app.tabs.iter().map(|t| t.folder.clone()).collect::<Vec<_>>()
        );
        assert_eq!(trial.app.tabs[1].folder, root);

        trial.key("Ctrl+N");
        let request = trial.app.take_open_request().expect("Ctrl+N asks for a new window");
        assert_eq!(request.0.folder, trial.app.folder().clone());

        trial.press(Role::Tab, &root_name);
        settle_icons(&mut trial);
        trial.right_click(trial.center_of(Role::Cell, "pictures"));
        assert!(trial.has(Role::MenuItem, "Open in new window"), "{}", trial.dump());
        trial.press(Role::MenuItem, "Open in new window");
        let request = trial.app.take_open_request().expect("the menu asks for a new window");
        assert_eq!(request.0.folder, root.join("pictures"));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn views_list_icons_tree_preview_and_cover_flow() {
        let _settings = lock_settings();
        Settings::install(Settings::default());
        let root = made("m11");
        std::fs::create_dir_all(root.join("docs").join("inner")).unwrap();
        std::fs::write(root.join("docs").join("inner").join("deep.txt"), b"deep").unwrap();
        let mut trial = Trial::new(Browser::new(root.clone()), describe);
        trial.resize(1100.0, 720.0, 1.0);
        settle_icons(&mut trial);

        let table = trial.find(Role::Table, "").rect;
        trial.right_click(Point { x: table.x + 40.0, y: table.y + table.h - 40.0 });
        trial.press(Role::Submenu, "View");
        trial.press(Role::MenuItemRadio, "List");
        settle_icons(&mut trial);
        assert_eq!(trial.app.here().view(), ViewMode::List);
        assert!(trial.has(Role::Row, "docs"), "{}", trial.dump());

        trial.press(Role::Fold, "List");
        trial.press(Role::MenuItemRadio, "M icons");
        settle_icons(&mut trial);
        assert_eq!(trial.app.here().view(), ViewMode::MediumIcons);
        assert!(trial.has(Role::Row, "notes.txt"), "{}", trial.dump());

        trial.press(Role::Fold, "M icons");
        trial.press(Role::MenuItemRadio, "Tree");
        settle_icons(&mut trial);
        assert_eq!(trial.app.here().view(), ViewMode::Tree);
        trial.press(Role::Button, "Expand");
        settle_icons(&mut trial);
        assert!(names(&trial).iter().any(|name| name == "plan.txt"), "{:?}", names(&trial));

        trial.key("Alt+P");
        settle_icons(&mut trial);
        assert!(trial.app.preview_pane);
        trial.click(trial.center_of(Role::Cell, "notes.txt"));
        assert!(trial.dump().contains("notes.txt"), "{}", trial.dump());

        trial.press(Role::Fold, "Tree");
        trial.press(Role::MenuItemRadio, "Cover Flow");
        settle_icons(&mut trial);
        assert_eq!(trial.app.here().view(), ViewMode::CoverFlow);
        assert!(trial.dump().contains("All files") || trial.dump().contains("Photos"), "{}", trial.dump());

        trial.key("Alt+P");
        assert!(!trial.app.preview_pane);
        Settings::install(Settings::default());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn tree_filter_keeps_parent_folder_of_matching_descendant() {
        let _settings = lock_settings();
        Settings::install(Settings::default());
        let root = made("tree-filter");
        let mut tab = Tab::open(root.clone());
        tab.set_view(ViewMode::Tree);
        tab.toggle_folder_sync(root.join("docs"));
        tab.filter = "plan".into();
        tab.apply_view();

        let visible: Vec<(String, u16)> = (0..tab.row_count())
            .map(|i| (tab.entry(i).unwrap().name.to_string(), tab.row_depth(i)))
            .collect();
        assert_eq!(visible, vec![("docs".into(), 0), ("plan.txt".into(), 1)]);
        // Cached top-level counts only count depth == 0 items!
        assert_eq!(tab.dir_count, 1);
        assert_eq!(tab.file_count, 0);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn leaving_folder_with_saved_prefs_restores_picked_view_and_sort() {
        let _settings = lock_settings();
        Settings::install(Settings::default());
        let root = made("picked-prefs");
        let docs = root.join("docs");
        let custom_sort = Sort { key: SortKey::Size, descending: true };
        Settings::apply(|s| {
            s.edit_folder(&docs, |p| {
                p.view = Some(ViewMode::LargeIcons);
                p.sort = Some(custom_sort);
            });
        });

        let mut app = Browser::new(root.clone());
        app.set_view(ViewMode::List);
        let picked_sort = Sort { key: SortKey::Modified, descending: false };
        app.set_sort(picked_sort);
        assert_eq!(Settings::current().sort, picked_sort);

        // Enter `docs`: saved folder prefs take effect.
        app.navigate(docs.clone(), true);
        assert_eq!(app.here().view(), ViewMode::LargeIcons);
        assert_eq!(app.here().sort, custom_sort);
        assert_eq!(app.here().table.sort, vec![(1, true)]);

        // Go back to `root`: restores `picked_view` and `picked_sort`.
        app.go_back();
        assert_eq!(app.here().view(), ViewMode::List);
        assert_eq!(app.here().sort, picked_sort);
        assert_eq!(app.here().table.sort, vec![(2, false)]);

        Settings::install(Settings::default());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn picture_cache_evicts_oldest_over_budget() {
        let b1 = Arc::new(Bitmap::from_bgra(2, 2, &[255; 16]));
        let b2 = Arc::new(Bitmap::from_bgra(2, 2, &[128; 16]));
        let b3 = Arc::new(Bitmap::from_bgra(2, 2, &[64; 16]));
        let _trial = Trial::new(PictureCache::new(32), move |cache, ui| {
            let _ = cache.get_or_insert(ui, &b1);
            let _ = cache.get_or_insert(ui, &b2);
            let _ = cache.get_or_insert(ui, &b1);
            let _ = cache.get_or_insert(ui, &b3);
            assert!(cache.bytes() <= 32, "bytes {}", cache.bytes());
            cache.flush_dropped(ui);
            assert!(cache.dropped.is_empty());
        });
    }

    #[test]
    fn titlebar_hit_distinguishes_caption_buttons_and_interactive_controls() {
        let rects = TitlebarRects {
            bar: taut::geom::rect(0.0, 0.0, 1280.0, TITLEBAR_HEIGHT),
            interactive: vec![taut::geom::rect(6.0, 4.0, 40.0, 26.0)],
            min_btn: taut::geom::rect(1142.0, 0.0, 46.0, TITLEBAR_HEIGHT),
            max_btn: taut::geom::rect(1188.0, 0.0, 46.0, TITLEBAR_HEIGHT),
            close_btn: taut::geom::rect(1234.0, 0.0, 46.0, TITLEBAR_HEIGHT),
        };

        assert_eq!(rects.hit(20.0, 16.0), TitlebarHit::Client);
        assert_eq!(rects.hit(500.0, 16.0), TitlebarHit::Caption);
        assert_eq!(rects.hit(1160.0, 16.0), TitlebarHit::MinButton);
        assert_eq!(rects.hit(1200.0, 16.0), TitlebarHit::MaxButton);
        assert_eq!(rects.hit(1260.0, 16.0), TitlebarHit::CloseButton);
        assert_eq!(rects.hit(500.0, 60.0), TitlebarHit::Client);
    }

    #[test]
    fn fill_sizes_updates_entry_size_and_resorts_when_sorted_by_size() {
        let _settings = lock_settings();
        Settings::install(Settings::default());
        let root = made("fill-sizes");
        let mut tab = Tab::open(root.clone());
        tab.sort = Sort { key: SortKey::Size, descending: true };
        // Give `docs` a larger computed size than `pictures` via `Entry::set_folder_size` / `Entry::size`.
        for entry in &mut tab.listed {
            if entry.name.as_ref() == "docs" {
                entry.set_folder_size(Some(fs::FolderSize { bytes: 100, partial: false, done: true }));
                entry.size = 100;
            } else if entry.name.as_ref() == "pictures" {
                entry.set_folder_size(Some(fs::FolderSize { bytes: 5000, partial: false, done: true }));
                entry.size = 5000;
            }
        }
        tab.apply_view();
        assert_eq!(tab.entry(0).unwrap().name.as_ref(), "pictures");
        assert_eq!(tab.entry(1).unwrap().name.as_ref(), "docs");

        // Verify `fill_sizes(..., false)` resets both `folder_size` and `size` to None / 0.
        assert!(fill_sizes(&mut tab.listed, false));
        assert!(tab.listed.iter().filter(|e| e.is_dir).all(|e| e.folder_size().is_none() && e.size == 0));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn bin_guards_block_rename_new_folder_and_opening_deleted_dirs() {
        let _settings = lock_settings();
        Settings::install(Settings::default());
        let mut app = Browser::new(PathBuf::from(fs::RECYCLE_BIN));
        assert!(app.in_bin());

        // Inject a fake deleted folder entry to verify `open_row` blocks entering it.
        app.here_mut().listed.push(
            Entry {
                name: "deleted_dir".into(),
                dir: fs::empty_dir(),
                is_dir: true,
                hidden: false,
                size: 0,
                modified_ticks: 0,
                ext: fs::SharedText::default(),
                attrs: 0,
                extra: None,
            }
            .with_extra(fs::EntryExtra {
                full_path: Some(PathBuf::from(r"C:\$Recycle.Bin\S-1\$R123")),
                origin: Some(Arc::from(Path::new(r"C:\Temp"))),
                folder_size: None,
            }),
        );
        app.here_mut().apply_view();
        app.here_mut().selection.add(0..1);

        let before = app.folder().clone();
        app.open_row(0);
        assert_eq!(app.folder(), &before);
        app.here_mut().rename_selected();
        assert!(app.rename().is_none());
        app.here_mut().new_folder();
        assert!(app.rename().is_none());
    }

    #[test]
    fn popup_menu_request_and_describe_popup_work() {
        let _settings = lock_settings();
        Settings::install(Settings::default());
        let root = made("popup");
        let mut app = Browser::new(root.clone());
        assert!(app.popup_request().is_none());
        app.open_popup_menu(PopupMenuKind::HeaderSort, root.clone(), Vec::new());
        assert!(app.popup_request().is_some());

        let mut trial = Trial::new(app, |app, ui| {
            let _ = app.describe_popup(ui, false);
        });
        trial.resize(260.0, 220.0, 1.0);
        assert!(trial.has(Role::MenuItem, "Keep this sorting for this folder"), "{}", trial.dump());
        trial.press(Role::MenuItem, "Keep this sorting for this folder");
        assert!(trial.app.popup_request().is_none());
        assert_eq!(Settings::current().folder(&root).sort, Some(trial.app.here().sort));

        Settings::install(Settings::default());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn middle_click_opens_folders_and_sidebar_in_new_tab_and_closes_tabs() {
        let _settings = lock_settings();
        let root = made("middle-click");
        let docs = root.join("docs");
        let pics = root.join("pictures");
        let settings = Settings {
            favorites: Some(vec![docs.clone()]),
            ..Default::default()
        };
        Settings::install(settings);

        let mut trial = Trial::new(Browser::new(root.clone()), describe);
        trial.resize(960.0, 520.0, 1.0);
        settle_icons(&mut trial);
        assert_eq!(trial.app.tabs.len(), 1);

        // Middle-click a table folder row -> opens in a new tab.
        let pic_row = trial.center_of(Role::Cell, "pictures");
        trial.click_with(pic_row, taut::Button::Middle, Mods::NONE);
        assert_eq!(trial.app.tabs.len(), 2, "table middle-click should open new tab\n{}", trial.dump());
        assert_eq!(trial.app.folder(), &pics);

        // Middle-click a tab -> closes it cleanly.
        let pic_tab = trial.center_of(Role::Tab, "pictures");
        trial.click_with(pic_tab, taut::Button::Middle, Mods::NONE);
        assert_eq!(trial.app.tabs.len(), 1, "tab middle-click should close tab\n{}", trial.dump());
        assert_eq!(trial.app.folder(), &root);

        // Middle-click a grid folder tile -> opens in a new tab.
        trial.app.set_view(ViewMode::List);
        trial.run();
        let pic_tile = trial.center_of(Role::Row, "pictures");
        trial.click_with(pic_tile, taut::Button::Middle, Mods::NONE);
        assert_eq!(trial.app.tabs.len(), 2, "grid middle-click should open new tab\n{}", trial.dump());
        assert_eq!(trial.app.folder(), &pics);

        // Middle-click a sidebar favorite -> opens in a new tab.
        let fav_row = trial.center_of(Role::Row, "docs");
        trial.click_with(fav_row, taut::Button::Middle, Mods::NONE);
        assert_eq!(trial.app.tabs.len(), 3, "sidebar middle-click should open new tab\n{}", trial.dump());
        assert_eq!(trial.app.folder(), &docs);

        Settings::install(Settings::default());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn persistent_list_worker_coalesces_and_exits_cleanly() {
        let _settings = lock_settings();
        Settings::install(Settings::default());
        let root = made("worker-list");
        let docs = root.join("docs");
        let pics = root.join("pictures");

        let mut app = Browser::new_async(root.clone());
        assert!(app.list_job_tx.is_some());

        // Rapidly queue multiple navigations on the same tab; the persistent worker finishes on `pics`.
        app.navigate(docs, true);
        app.navigate(pics.clone(), true);

        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            app.poll_listings();
            if app.folder() == &pics && !app.here().loading {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(app.folder(), &pics);
        assert!(!app.here().loading);

        drop(app);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn type_label_borrows_static_strings_without_allocation() {
        let _settings = lock_settings();
        Settings::install(Settings::default());
        i18n::init();

        let dir = Entry::folder(Path::new(r"C:\docs"));
        assert!(matches!(type_label(&dir), Cow::Borrowed("Folder")));

        let mut plain = Entry::folder(Path::new(r"C:\README"));
        plain.is_dir = false;
        assert!(matches!(type_label(&plain), Cow::Borrowed("File")));

        let mut lnk = Entry::folder(Path::new(r"C:\app.lnk"));
        lnk.is_dir = false;
        lnk.ext = "lnk".into();
        assert!(matches!(type_label(&lnk), Cow::Borrowed("Shortcut")));

        let mut url = Entry::folder(Path::new(r"C:\site.url"));
        url.is_dir = false;
        url.ext = "url".into();
        assert!(matches!(type_label(&url), Cow::Borrowed("Internet shortcut")));

        let mut pdf = Entry::folder(Path::new(r"C:\doc.pdf"));
        pdf.is_dir = false;
        pdf.ext = "pdf".into();
        assert_eq!(type_label(&pdf), "PDF file");
    }

    #[test]
    fn schedule_rewatch_debounces_and_ignores_stale_folder_changed() {
        let _settings = lock_settings();
        Settings::install(Settings::default());
        let root = made("rewatch-debounce");
        let mut app = Browser::new(root.clone());

        // Headless (`hwnd == 0`): schedule_rewatch is an immediate no-op with no timer.
        app.schedule_rewatch();
        assert!(app.rewatch_at.is_none());
        assert!(app.reload_in().is_none());

        // Live window (`hwnd != 0`): schedule_rewatch sets a 50ms deadline, clears reload_at,
        // reports a wake duration via reload_in, and ignores folder_changed until rewatch fires.
        app.hwnd = 1;
        app.reload_at = Some(Instant::now() + Duration::from_secs(1));
        app.schedule_rewatch();
        assert!(app.rewatch_at.is_some());
        assert!(app.reload_at.is_none());
        assert!(app.reload_in().is_some_and(|d| d <= REWATCH_DELAY));

        app.folder_changed();
        assert!(app.reload_at.is_none(), "folder_changed must be ignored while rewatch is pending");

        // Reset hwnd before drop/rewatch so no real Win32 handle is passed to SHChangeNotifyRegister.
        app.hwnd = 0;
        app.rewatch();
        assert!(app.rewatch_at.is_none());
        app.folder_changed();
        assert!(app.reload_at.is_some(), "folder_changed works normally once rewatch completes");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn async_startup_loads_drives_off_ui_thread() {
        let _settings = lock_settings();
        Settings::install(Settings::default());
        let root = made("async-drives");

        let mut app = Browser::new_async(root.clone());
        assert!(app.places.is_empty(), "async startup should not block on shell::known_folders()");
        assert!(app.drives.is_empty(), "async startup should not block on shell::drives()");
        assert!(app.startup_deferred, "places/drives thread should stay deferred until after first listing paint");

        // Wait for initial listing to finish, then simulate first listing paint.
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline && app.here().loading {
            app.poll_listings();
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(!app.here().loading);
        app.after_paint();
        assert!(!app.startup_deferred, "after_paint should kick off deferred startup threads");

        let deadline = Instant::now() + Duration::from_secs(5);
        let (mut got_places, mut got_drives) = (false, false);
        while Instant::now() < deadline && !(got_places && got_drives) {
            got_places |= app.poll_places();
            got_drives |= app.poll_drives();
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(!app.places.is_empty(), "background startup thread should populate known_folders");
        assert!(!app.drives.is_empty(), "background startup thread should populate drives");

        drop(app);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn contains_ignore_case_handles_ascii_mixed_case_and_unicode() {
        assert!(contains_ignore_case("anything.txt", ""));
        assert!(contains_ignore_case("Notes.TXT", "notes"));
        assert!(contains_ignore_case("Notes.TXT", ".txt"));
        assert!(contains_ignore_case("file_2026_report.pdf", "_2026_"));
        assert!(!contains_ignore_case("short", "longer_needle"));
        assert!(!contains_ignore_case("Alpha.rs", "beta"));

        // Unicode case folding, including non-ASCII characters whose lowercase form is ASCII.
        assert!(contains_ignore_case("Éclair_Café.png", "éclair"));
        assert!(contains_ignore_case("Éclair_Café.png", "café"));
        assert!(contains_ignore_case("日本語_File.txt", "file"));
        assert!(contains_ignore_case("\u{212A}elvin.txt", "k")); // Kelvin sign -> 'k'
        assert!(contains_ignore_case("\u{0130}stanbul.txt", "i")); // 'İ' -> "i\u{307}"
        assert!(!contains_ignore_case("Éclair.png", "ç"));
    }

    #[test]
    fn rows_compact_variants_and_partition_counts() {
        let _settings = lock_settings();
        Settings::install(Settings::default());
        let root = made("rows-compact");
        let mut tab = Tab::open(root.clone());

        // Unfiltered Details uses zero-allocation Rows::All and O(log N) dir/file counts.
        assert!(matches!(tab.rows, Rows::All));
        assert_eq!(tab.dir_count, 2);
        assert_eq!(tab.file_count, 1);

        // Verify partition_point counts stay exact across every SortKey & direction.
        for key in [SortKey::Name, SortKey::Type, SortKey::Modified, SortKey::Size] {
            for descending in [false, true] {
                tab.sort = Sort { key, descending };
                tab.apply_view();
                assert!(matches!(tab.rows, Rows::All));
                assert_eq!(tab.dir_count, 2);
                assert_eq!(tab.file_count, 1);
            }
        }

        // Active search filter switches to Rows::Filtered.
        tab.filter = "DOC".into();
        tab.apply_view();
        assert!(matches!(tab.rows, Rows::Filtered(_)));
        assert_eq!(tab.row_count(), 1);
        assert_eq!(tab.dir_count, 1);
        assert_eq!(tab.file_count, 0);

        // Clearing filter returns to Rows::All.
        tab.filter.clear();
        tab.apply_view();
        assert!(matches!(tab.rows, Rows::All));
        assert_eq!(tab.row_count(), 3);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn drop_entries_async_offloads_large_listings_to_worker() {
        let _settings = lock_settings();
        Settings::install(Settings::default());
        let root = made("drop-async");

        let mut app = Browser::new_async(root.clone());
        // Wait for initial listing to settle first.
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline && app.here().loading {
            app.poll_listings();
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(!app.here().loading);

        // Create > 2,000 entries sharing one `Arc<PathBuf>` so we can observe when the worker drops them.
        let sentinel: Arc<PathBuf> = Arc::new(PathBuf::from(r"C:\drop-async-sentinel"));
        let weak = Arc::downgrade(&sentinel);
        let big: Vec<Entry> = (0..2_500)
            .map(|i| Entry {
                name: fs::SmallName::from(format!("f_{i}.txt")),
                dir: Arc::clone(&sentinel),
                is_dir: false,
                hidden: false,
                size: i as u64,
                modified_ticks: 0,
                ext: fs::SharedText::from("txt"),
                attrs: 0,
                extra: None,
            })
            .collect();
        drop(sentinel);

        app.drop_entries_async(big);

        // Wait for the background worker to drop the entries; verify no spurious ListResult arrives.
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline && weak.strong_count() > 0 {
            assert!(!app.poll_listings(), "DropEntries must not emit a ListResult");
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(weak.strong_count(), 0, "worker should have dropped the offloaded entries");
        assert!(!app.poll_listings());

        drop(app);
        let _ = std::fs::remove_dir_all(&root);
    }
}
