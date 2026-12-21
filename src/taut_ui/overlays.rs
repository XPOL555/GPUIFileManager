//! Overlays: unclipped Win32 Windows 11 floating popup menus, inline context menu fallback,
//! Settings dialog, About dialog, confirmation dialogs (Purge / Name taken), and the animated
//! per-folder preference snackbar.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::time::Duration;

use taut::{Align, Color, Cursor, Drawing, Flow, Font, Id, Key, Length, Mods, Picture, Response, Role, Ui};

use crate::assets::{AppIcon, IconBank};
use crate::file_ops::{self, FileOp};
use crate::folder_sizes;
use crate::fs::{self, Sort, SortKey};
use crate::i18n::{self, Language};
use crate::recycle;
use crate::settings::{Location, Mode, Settings};
use crate::shell;
use crate::shell_images::Bitmap;
use crate::shell_menu::{self, ShellItem};
use crate::theme::{Accent, Palette, ThemeChoice};
use crate::update::{self, REPO_URL, UpdateStatus, VERSION};
use crate::view_mode::ViewMode;

use super::{Browser, KeepPref, MenuKind, PopupMenuKind, Reselect, Taken, parse_exclusions, same_path};

// ---------------------------------------------------------------------------
// Constants matching GPUIFileManager-gpui 1:1
// ---------------------------------------------------------------------------

const MENU_ITEM_HEIGHT: f32 = 30.0;
const MENU_TEXT_SIZE: f32 = 14.0;
const MENU_SHORTCUT_SIZE: f32 = 12.0;
const MENU_TOOLBAR_HEIGHT: f32 = 44.0;
const MENU_SEPARATOR_HEIGHT: f32 = 7.0;
const MENU_PADDING: f32 = 4.0;
const MENU_MIN_WIDTH: f32 = 260.0;
const MENU_MAX_WIDTH: f32 = 420.0;
const MENU_MAX_HEIGHT: f32 = 640.0;
const SUBMENU_GAP: f32 = 4.0;

const MENU_OPEN_ANIM: Duration = Duration::from_millis(180);
const SUBMENU_OPEN_ANIM: Duration = Duration::from_millis(120);
const SUBMENU_HOVER_DELAY: Duration = Duration::from_millis(160);
const SHELL_PROGRESS_CYCLE: Duration = Duration::from_millis(1100);
const DIALOG_OPEN_ANIM: Duration = Duration::from_millis(160);
const SNACKBAR_OPEN_ANIM: Duration = Duration::from_millis(220);

// ---------------------------------------------------------------------------
// Module-local UI state (per UI thread, zero edits to mod.rs required)
// ---------------------------------------------------------------------------

#[derive(Default)]
struct PopupSession {
    /// Identity of the popup `Ui` (`ui as *const Ui as usize`).
    ui_ptr: usize,
    /// Sentinel drawing to detect a freshly created `PopupHost` `Ui` even if memory is reused.
    sentinel: Option<Drawing>,
    /// Dedicated Lucide SVG icon cache registered on the popup `Ui` (separate from main `Ui`!).
    icons: IconBank,
    /// Cached Explorer shell bitmaps registered on the popup `Ui`, keyed by content hash.
    shell_pics: HashMap<u64, Picture>,
    /// Monotonic serial incremented whenever a new popup opens.
    serial: u64,
    /// Anchor + menu_gen signature to detect a brand-new popup on the same `Ui` (e.g. `Trial`).
    signature: (u64, shell::ScreenPoint),
    /// Highlighted item index (in the raw `items` vec) per open level (`0` = root menu).
    selected: Vec<Option<usize>>,
    /// Open submenu item index per parent level (`open.len() + 1 == selected.len()`).
    open: Vec<usize>,
    /// Submenu open animation serial per level.
    submenu_serials: Vec<u64>,
    /// Pending hover transition `(level, item_ix, has_submenu, hover_serial)`.
    pending_hover: Option<(usize, usize, bool, u64)>,
    /// Monotonic counter for hover delay timers & submenu animations.
    hover_seq: u64,
    /// Current repeating cycle index for the indeterminate Explorer loading bar.
    progress_cycle: u64,
}

impl PopupSession {
    fn ensure_ui(&mut self, ui: &mut Ui, menu_gen: u64, anchor: shell::ScreenPoint) {
        let ui_ptr = ui as *const Ui as usize;
        let fresh_ui = self.ui_ptr != ui_ptr || self.sentinel.is_none_or(|d| ui.drawing_size(d).is_none());
        let new_sig = (menu_gen, anchor);
        let new_menu = fresh_ui || self.signature != new_sig;
        if fresh_ui {
            self.ui_ptr = ui_ptr;
            self.icons = IconBank::new();
            self.shell_pics.clear();
            self.sentinel = self.icons.get(ui, AppIcon::Check);
        }
        if new_menu {
            self.signature = new_sig;
            self.serial = self.serial.wrapping_add(1);
            self.selected.clear();
            self.selected.push(None);
            self.open.clear();
            self.submenu_serials.clear();
            self.pending_hover = None;
            self.progress_cycle = 0;
        }
    }

    fn reset_nav(&mut self) {
        self.selected.clear();
        self.selected.push(None);
        self.open.clear();
        self.submenu_serials.clear();
        self.pending_hover = None;
        self.progress_cycle = 0;
    }

    fn close_below(&mut self, level: usize) {
        self.open.truncate(level);
        self.submenu_serials.truncate(level);
        self.selected.truncate(level + 1);
        if self.selected.is_empty() {
            self.selected.push(None);
        }
    }

    fn open_submenu_at(&mut self, level: usize, ix: usize, first_child: Option<usize>) {
        self.close_below(level);
        if let Some(slot) = self.selected.get_mut(level) {
            *slot = Some(ix);
        }
        self.open.push(ix);
        self.hover_seq = self.hover_seq.wrapping_add(1);
        self.submenu_serials.push(self.hover_seq);
        self.selected.push(first_child);
    }

    fn shell_picture(&mut self, ui: &mut Ui, bmp: &Bitmap) -> Option<Picture> {
        if bmp.width == 0 || bmp.height == 0 || bmp.pixels.len() < (bmp.width as usize * bmp.height as usize) {
            return None;
        }
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        (bmp.width, bmp.height, &*bmp.pixels).hash(&mut hasher);
        let key = hasher.finish();
        if let Some(&pic) = self.shell_pics.get(&key)
            && ui.picture_size(pic).is_some()
        {
            return Some(pic);
        }
        let pic = ui.add_shared_picture(bmp.width as usize, bmp.shared_pixels());
        self.shell_pics.insert(key, pic);
        Some(pic)
    }
}

#[derive(Default)]
struct OverlayState {
    popup: PopupSession,
    /// Seeded one-shot entrance animations so `ui.animate` smoothly starts from `0.0 -> 1.0`.
    seeded_anims: HashSet<u64>,
    /// Tracks whether the Settings dialog was open on the previous frame (for entrance replay).
    settings_was_open: bool,
    settings_serial: u64,
    /// Tracks focus & dirty state for the size exclusions text box (commit only on Enter / Blur).
    exclusions_was_focused: bool,
    exclusions_dirty: bool,
    /// Tracks whether the About dialog was open on the previous frame.
    about_was_open: bool,
    about_serial: u64,
    /// Tracks whether a confirmation dialog was open on the previous frame.
    purge_was_open: bool,
    purge_serial: u64,
    taken_was_open: bool,
    taken_serial: u64,
}

thread_local! {
    static OVERLAY_STATE: RefCell<OverlayState> = RefCell::new(OverlayState::default());
}

#[inline]
fn ease_out_quint(t: f32) -> f32 {
    let inv = 1.0 - t.clamp(0.0, 1.0);
    1.0 - inv * inv * inv * inv * inv
}

#[inline]
fn ease_in_out_quad(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    if t < 0.5 { 2.0 * t * t } else { 1.0 - (-2.0 * t + 2.0).powi(2) / 2.0 }
}

fn hash_key(value: impl Hash) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    value.hash(&mut hasher);
    hasher.finish()
}

/// Runs a deterministic one-shot `0.0 -> 1.0` entrance animation via `ui.animate`.
/// Seeds at `0.0` on pass 1 and targets `1.0` on pass 2 (same `ui.now`), so `Trial` idle
/// stability passes are always clean while live windows animate smoothly at display refresh rate.
fn animate_01(ui: &mut Ui, id: Id, seed_key: u64, duration: Duration) -> f32 {
    let first = OVERLAY_STATE.with(|cell| {
        let mut st = cell.borrow_mut();
        if st.seeded_anims.len() > 256 {
            st.seeded_anims.clear();
        }
        st.seeded_anims.insert(seed_key)
    });
    if first {
        let _ = ui.animate(id, 0.0, duration);
        ui.rerun();
        0.0
    } else {
        ui.animate(id, 1.0, duration)
    }
}

// ---------------------------------------------------------------------------
// Popup Context Menu Data Model
// ---------------------------------------------------------------------------

#[derive(Clone)]
enum MenuIcon {
    None,
    App(AppIcon),
    Shell(Bitmap),
}

#[derive(Clone)]
enum MenuAction {
    Cut,
    Copy,
    Rename,
    Delete,
    OpenSelection,
    OpenPath(PathBuf),
    OpenTab(PathBuf),
    OpenWindow(PathBuf),
    Reveal(PathBuf),
    Paste,
    PasteInto(PathBuf),
    NewFolder,
    Refresh,
    ToggleHidden,
    SetView(ViewMode),
    SetSort(Sort),
    AddFavorite(PathBuf),
    RemoveFavorite(PathBuf),
    CopyPaths(Vec<PathBuf>),
    Properties(Vec<PathBuf>),
    NativeMenu(PathBuf, Vec<PathBuf>),
    ShellInvoke(u32),
    RestoreSelected,
    RestoreAll,
    PurgeSelected,
    EmptyBin,
    KeepPref(KeepPref),
    ForgetPref(KeepPref),
    SetMediaFilter(fs::MediaFilter),
}

#[derive(Clone)]
struct ToolButtonSpec {
    icon: AppIcon,
    tooltip: String,
    disabled: bool,
    action: MenuAction,
}

#[derive(Clone)]
struct MenuEntrySpec {
    label: String,
    icon: MenuIcon,
    shortcut: &'static str,
    disabled: bool,
    danger: bool,
    checked: bool,
    action: Option<MenuAction>,
    children: Vec<MenuItemSpec>,
}

impl MenuEntrySpec {
    fn new(label: impl Into<String>) -> Self {
        Self {
            label: label.into(),
            icon: MenuIcon::None,
            shortcut: "",
            disabled: false,
            danger: false,
            checked: false,
            action: None,
            children: Vec::new(),
        }
    }

    fn icon(mut self, icon: AppIcon) -> Self {
        self.icon = MenuIcon::App(icon);
        self
    }

    fn shell_icon(mut self, bmp: Bitmap) -> Self {
        self.icon = MenuIcon::Shell(bmp);
        self
    }

    fn shortcut(mut self, shortcut: &'static str) -> Self {
        self.shortcut = shortcut;
        self
    }

    fn disabled(mut self, disabled: bool) -> Self {
        self.disabled = disabled;
        self
    }

    fn danger(mut self) -> Self {
        self.danger = true;
        self
    }

    fn checked(mut self, checked: bool) -> Self {
        self.checked = checked;
        self
    }

    fn action(mut self, action: MenuAction) -> Self {
        self.action = Some(action);
        self
    }

    fn submenu(mut self, children: Vec<MenuItemSpec>) -> Self {
        self.children = children;
        self
    }

    fn has_submenu(&self) -> bool {
        !self.children.is_empty()
    }
}

#[derive(Clone)]
enum MenuItemSpec {
    Entry(MenuEntrySpec),
    Separator,
    Toolbar(Vec<ToolButtonSpec>),
}

impl From<MenuEntrySpec> for MenuItemSpec {
    fn from(entry: MenuEntrySpec) -> Self {
        Self::Entry(entry)
    }
}

impl MenuItemSpec {
    fn entry(&self) -> Option<&MenuEntrySpec> {
        match self {
            Self::Entry(e) => Some(e),
            _ => None,
        }
    }

    fn height(&self) -> f32 {
        match self {
            Self::Entry(_) => MENU_ITEM_HEIGHT,
            Self::Separator => MENU_SEPARATOR_HEIGHT,
            Self::Toolbar(_) => MENU_TOOLBAR_HEIGHT,
        }
    }

    fn selectable(&self) -> bool {
        self.entry().is_some_and(|e| !e.disabled)
    }
}

/// Indices of items to render: strips leading, trailing, and consecutive duplicate separators.
fn shown_indices(items: &[MenuItemSpec]) -> Vec<usize> {
    let mut out = Vec::with_capacity(items.len());
    for (ix, item) in items.iter().enumerate() {
        match item {
            MenuItemSpec::Separator if out.last().is_none_or(|&last| matches!(items[last], MenuItemSpec::Separator)) => {}
            _ => out.push(ix),
        }
    }
    while out.last().is_some_and(|&last| matches!(items[last], MenuItemSpec::Separator)) {
        out.pop();
    }
    out
}

fn items_at_level<'a>(root: &'a [MenuItemSpec], open: &[usize], level: usize) -> &'a [MenuItemSpec] {
    let mut cur = root;
    for &ix in open.iter().take(level) {
        match cur.get(ix).and_then(MenuItemSpec::entry) {
            Some(entry) if !entry.children.is_empty() => cur = &entry.children,
            _ => return &[],
        }
    }
    cur
}

fn first_selectable(items: &[MenuItemSpec]) -> Option<usize> {
    shown_indices(items).into_iter().find(|&ix| items[ix].selectable())
}

fn estimate_panel_size(items: &[MenuItemSpec], ui: &mut Ui, show_progress: bool) -> (f32, f32) {
    let shown = shown_indices(items);
    let label_font = Font::new(MENU_TEXT_SIZE);
    let shortcut_font = Font::new(MENU_SHORTCUT_SIZE);
    let mut max_w = MENU_MIN_WIDTH;
    let mut total_h = 2.0 * MENU_PADDING + 2.0;

    for &ix in &shown {
        let item = &items[ix];
        total_h += item.height();
        if let MenuItemSpec::Entry(entry) = item {
            let mut row_w = 2.0 * MENU_PADDING + 2.0 + 20.0 + 18.0 + 12.0;
            row_w += ui.text_width(&entry.label, label_font);
            if !entry.shortcut.is_empty() {
                row_w += 20.0 + ui.text_width(entry.shortcut, shortcut_font);
            }
            if entry.has_submenu() {
                row_w += 12.0 + 14.0;
            }
            max_w = max_w.max(row_w);
        }
    }
    if show_progress {
        total_h += 12.0;
    }
    (max_w.ceil().clamp(MENU_MIN_WIDTH, MENU_MAX_WIDTH), total_h.ceil().clamp(40.0, MENU_MAX_HEIGHT))
}

// ---------------------------------------------------------------------------
// Building the 7 Windows 11 Popup Menu Types
// ---------------------------------------------------------------------------

fn shell_split(app: &Browser) -> (Vec<MenuItemSpec>, Vec<MenuItemSpec>) {
    let Some(shell) = app.shell.as_ref() else {
        return (Vec::new(), Vec::new());
    };
    let (mut open_with, mut rest) = (Vec::new(), Vec::new());
    for item in &shell.items {
        if item.verb.as_deref().is_some_and(shell_menu::is_own_verb) {
            continue;
        }
        let is_open_with = item
            .children
            .iter()
            .any(|child| child.verb.as_deref().is_some_and(|verb| verb.eq_ignore_ascii_case("openas")));
        let spec = shell_item_spec(item);
        if is_open_with {
            open_with.push(spec);
        } else {
            rest.push(spec);
        }
    }
    (open_with, rest)
}

fn shell_item_spec(item: &ShellItem) -> MenuItemSpec {
    if item.separator {
        return MenuItemSpec::Separator;
    }
    let mut entry = MenuEntrySpec::new(item.label.clone()).disabled(item.disabled).checked(item.checked);
    if let Some(bmp) = &item.icon {
        entry = entry.shell_icon(bmp.clone());
    }
    if item.children.is_empty() {
        entry = entry.action(MenuAction::ShellInvoke(item.id));
    } else {
        entry = entry.submenu(item.children.iter().map(shell_item_spec).collect());
    }
    entry.into()
}

fn open_elsewhere_specs(s: &'static i18n::Strings, folder: &Path) -> [MenuItemSpec; 2] {
    [
        MenuEntrySpec::new(s.open_new_tab)
            .icon(AppIcon::SquarePlus)
            .action(MenuAction::OpenTab(folder.to_path_buf()))
            .into(),
        MenuEntrySpec::new(s.open_new_window)
            .icon(AppIcon::AppWindow)
            .action(MenuAction::OpenWindow(folder.to_path_buf()))
            .into(),
    ]
}

fn favorite_add_spec(app: &Browser, path: &Path, label: &'static str) -> Option<MenuItemSpec> {
    if app.favorites().iter().any(|fav| same_path(fav, path)) {
        return None;
    }
    Some(MenuEntrySpec::new(label).icon(AppIcon::Star).action(MenuAction::AddFavorite(path.to_path_buf())).into())
}

fn tail_specs(
    s: &'static i18n::Strings,
    folder: PathBuf,
    paths: Vec<PathBuf>,
    native: Vec<PathBuf>,
) -> Vec<MenuItemSpec> {
    let has_paths = !paths.is_empty();
    vec![
        MenuEntrySpec::new(s.copy_path)
            .icon(AppIcon::Copy)
            .disabled(!has_paths)
            .action(MenuAction::CopyPaths(paths.clone()))
            .into(),
        MenuEntrySpec::new(s.properties)
            .icon(AppIcon::Info)
            .shortcut("Alt+Enter")
            .disabled(!has_paths)
            .action(MenuAction::Properties(paths))
            .into(),
        MenuItemSpec::Separator,
        MenuEntrySpec::new(s.more_options)
            .icon(AppIcon::Ellipsis)
            .action(MenuAction::NativeMenu(folder, native))
            .into(),
    ]
}

fn view_submenu_spec(app: &Browser, s: &'static i18n::Strings) -> MenuItemSpec {
    let current = app.here().view();
    let children = ViewMode::ALL
        .iter()
        .map(|&mode| {
            MenuEntrySpec::new(s.view_mode(mode))
                .checked(mode == current)
                .action(MenuAction::SetView(mode))
                .into()
        })
        .collect();
    MenuEntrySpec::new(s.view).icon(AppIcon::LayoutGrid).submenu(children).into()
}

fn sort_submenu_spec(app: &Browser, s: &'static i18n::Strings) -> MenuItemSpec {
    let sort = app.here().sort;
    let bin = app.in_bin();
    let keys = [
        (SortKey::Name, s.col_name),
        (SortKey::Type, if bin { s.col_origin } else { s.col_type }),
        (SortKey::Modified, if bin { s.col_deleted } else { s.col_modified }),
        (SortKey::Size, s.col_size),
    ];
    let mut children: Vec<MenuItemSpec> = keys
        .into_iter()
        .map(|(key, label)| {
            MenuEntrySpec::new(label)
                .checked(sort.key == key)
                .action(MenuAction::SetSort(Sort { key, descending: sort.descending }))
                .into()
        })
        .collect();
    children.push(MenuItemSpec::Separator);
    for (descending, label) in [(false, s.ascending), (true, s.descending)] {
        children.push(
            MenuEntrySpec::new(label)
                .checked(sort.descending == descending)
                .action(MenuAction::SetSort(Sort { key: sort.key, descending }))
                .into(),
        );
    }
    MenuEntrySpec::new(s.sort_by).icon(AppIcon::ArrowUpDown).submenu(children).into()
}

fn build_popup_items(app: &Browser, kind: &PopupMenuKind, flipped_up: bool) -> Vec<MenuItemSpec> {
    let s = i18n::strings();
    let mut items: Vec<MenuItemSpec> = match kind {
        PopupMenuKind::Selection => {
            let entries = app.here().selected_entries();
            let single = (entries.len() == 1).then(|| entries[0].clone());
            let mut list = vec![
                MenuItemSpec::Toolbar(vec![
                    ToolButtonSpec {
                        icon: AppIcon::Scissors,
                        tooltip: format!("{} (Ctrl+X)", s.cut),
                        disabled: entries.is_empty(),
                        action: MenuAction::Cut,
                    },
                    ToolButtonSpec {
                        icon: AppIcon::Copy,
                        tooltip: format!("{} (Ctrl+C)", s.copy),
                        disabled: entries.is_empty(),
                        action: MenuAction::Copy,
                    },
                    ToolButtonSpec {
                        icon: AppIcon::PencilLine,
                        tooltip: format!("{} (F2)", s.rename),
                        disabled: single.is_none(),
                        action: MenuAction::Rename,
                    },
                    ToolButtonSpec {
                        icon: AppIcon::Trash,
                        tooltip: format!("{} ({})", s.delete, s.key_delete),
                        disabled: entries.is_empty(),
                        action: MenuAction::Delete,
                    },
                ]),
                MenuItemSpec::Separator,
            ];
            let open_icon = if single.as_ref().is_some_and(|e| e.is_dir) {
                AppIcon::FolderOpen
            } else {
                AppIcon::ExternalLink
            };
            list.push(
                MenuEntrySpec::new(s.open)
                    .icon(open_icon)
                    .shortcut(s.key_enter)
                    .disabled(entries.is_empty())
                    .action(MenuAction::OpenSelection)
                    .into(),
            );
            if let Some(entry) = single.as_ref() {
                let entry_path = entry.path();
                if entry.is_dir {
                    list.extend(open_elsewhere_specs(s, &entry_path));
                }
                if entry.is_shortcut()
                    && let Some(target) = shell::shortcut_target(&entry_path)
                {
                    list.push(
                        MenuEntrySpec::new(s.open_file_location)
                            .icon(AppIcon::FolderSymlink)
                            .action(MenuAction::Reveal(target))
                            .into(),
                    );
                }
            }
            let (open_with, rest) = shell_split(app);
            list.extend(open_with);
            list.push(MenuItemSpec::Separator);
            list.extend(rest);
            list.push(MenuItemSpec::Separator);
            if let Some(entry) = single.as_ref().filter(|e| e.is_dir) {
                let entry_path = entry.path();
                if file_ops::clipboard_has_files() {
                    list.push(
                        MenuEntrySpec::new(s.paste_into)
                            .icon(AppIcon::ClipboardPaste)
                            .action(MenuAction::PasteInto(entry_path.clone()))
                            .into(),
                    );
                }
                if let Some(fav) = favorite_add_spec(app, &entry_path, s.add_favorite) {
                    list.push(fav);
                }
            }
            let paths = app.here().selected_paths();
            list.extend(tail_specs(s, app.folder().clone(), paths.clone(), paths));
            list
        }
        PopupMenuKind::Background => {
            let folder = app.folder().clone();
            let hidden = app.settings.show_hidden;
            let (hidden_label, hidden_icon) =
                if hidden { (s.hide_hidden, AppIcon::EyeOff) } else { (s.show_hidden, AppIcon::Eye) };
            let mut list = vec![
                view_submenu_spec(app, s),
                sort_submenu_spec(app, s),
                MenuEntrySpec::new(s.refresh)
                    .icon(AppIcon::RefreshCw)
                    .shortcut("F5")
                    .action(MenuAction::Refresh)
                    .into(),
                MenuEntrySpec::new(hidden_label)
                    .icon(hidden_icon)
                    .shortcut("Ctrl+H")
                    .action(MenuAction::ToggleHidden)
                    .into(),
                MenuItemSpec::Separator,
                MenuEntrySpec::new(s.paste)
                    .icon(AppIcon::ClipboardPaste)
                    .shortcut("Ctrl+V")
                    .disabled(!file_ops::clipboard_has_files())
                    .action(MenuAction::Paste)
                    .into(),
                MenuEntrySpec::new(s.new_folder)
                    .icon(AppIcon::FolderPlus)
                    .shortcut("Ctrl+Shift+N")
                    .action(MenuAction::NewFolder)
                    .into(),
                MenuItemSpec::Separator,
            ];
            let (_, rest) = shell_split(app);
            list.extend(rest);
            list.push(MenuItemSpec::Separator);
            list.extend(open_elsewhere_specs(s, &folder));
            if let Some(fav) = favorite_add_spec(app, &folder, s.add_folder_favorite) {
                list.push(fav);
            }
            list.extend(tail_specs(s, folder.clone(), vec![folder], Vec::new()));
            list
        }
        PopupMenuKind::Sidebar { path, favorite } => {
            let folder = fs::parent(path).unwrap_or(path).to_path_buf();
            let mut list = vec![
                MenuEntrySpec::new(s.open)
                    .icon(AppIcon::FolderOpen)
                    .action(MenuAction::OpenPath(path.clone()))
                    .into(),
            ];
            list.extend(open_elsewhere_specs(s, path));
            list.push(MenuItemSpec::Separator);
            let (_, rest) = shell_split(app);
            list.extend(rest);
            list.push(MenuItemSpec::Separator);
            if *favorite {
                list.push(
                    MenuEntrySpec::new(s.remove_favorite)
                        .icon(AppIcon::StarOff)
                        .action(MenuAction::RemoveFavorite(path.clone()))
                        .into(),
                );
            } else if let Some(fav) = favorite_add_spec(app, path, s.add_favorite) {
                list.push(fav);
            }
            list.extend(tail_specs(s, folder, vec![path.clone()], vec![path.clone()]));
            list
        }
        PopupMenuKind::Bin { sidebar, selected } => {
            let full = recycle::looks_full();
            let empty_entry = MenuEntrySpec::new(s.empty_bin)
                .icon(AppIcon::Trash)
                .danger()
                .disabled(!full)
                .action(MenuAction::EmptyBin);
            if *sidebar {
                let bin = PathBuf::from(fs::RECYCLE_BIN);
                let mut list = vec![
                    MenuEntrySpec::new(s.open)
                        .icon(AppIcon::FolderOpen)
                        .action(MenuAction::OpenPath(bin.clone()))
                        .into(),
                ];
                list.extend(open_elsewhere_specs(s, &bin));
                list.push(MenuItemSpec::Separator);
                list.push(empty_entry.into());
                list.push(
                    MenuEntrySpec::new(s.properties)
                        .icon(AppIcon::Info)
                        .shortcut("Alt+Enter")
                        .action(MenuAction::Properties(vec![bin]))
                        .into(),
                );
                list
            } else if *selected {
                let paths = app.here().selected_paths();
                vec![
                    MenuEntrySpec::new(s.restore)
                        .icon(AppIcon::ArchiveRestore)
                        .disabled(paths.is_empty())
                        .action(MenuAction::RestoreSelected)
                        .into(),
                    MenuEntrySpec::new(s.delete_permanently)
                        .icon(AppIcon::Trash)
                        .danger()
                        .shortcut(s.key_delete)
                        .disabled(paths.is_empty())
                        .action(MenuAction::PurgeSelected)
                        .into(),
                    MenuItemSpec::Separator,
                    MenuEntrySpec::new(s.properties)
                        .icon(AppIcon::Info)
                        .shortcut("Alt+Enter")
                        .disabled(paths.is_empty())
                        .action(MenuAction::Properties(paths))
                        .into(),
                ]
            } else {
                vec![
                    view_submenu_spec(app, s),
                    sort_submenu_spec(app, s),
                    MenuEntrySpec::new(s.refresh)
                        .icon(AppIcon::RefreshCw)
                        .shortcut("F5")
                        .action(MenuAction::Refresh)
                        .into(),
                    MenuItemSpec::Separator,
                    MenuEntrySpec::new(s.restore_all)
                        .icon(AppIcon::ArchiveRestore)
                        .disabled(!full)
                        .action(MenuAction::RestoreAll)
                        .into(),
                    empty_entry.into(),
                ]
            }
        }
        PopupMenuKind::HeaderSort => {
            let kept = app.is_pref_kept(KeepPref::Sort);
            let saved = app.settings.folder(app.folder()).sort.is_some();
            let mut list = Vec::new();
            if !kept {
                list.push(MenuEntrySpec::new(s.keep_sort).icon(AppIcon::Pin).action(MenuAction::KeepPref(KeepPref::Sort)).into());
            }
            if saved {
                list.push(
                    MenuEntrySpec::new(s.forget_sort)
                        .icon(AppIcon::PinOff)
                        .action(MenuAction::ForgetPref(KeepPref::Sort))
                        .into(),
                );
            }
            list
        }
        PopupMenuKind::ViewKeep => {
            let kept = app.is_pref_kept(KeepPref::View);
            let saved = app.settings.folder(app.folder()).view.is_some();
            let mut list = Vec::new();
            if !kept {
                list.push(MenuEntrySpec::new(s.keep_view).icon(AppIcon::Pin).action(MenuAction::KeepPref(KeepPref::View)).into());
            }
            if saved {
                list.push(
                    MenuEntrySpec::new(s.forget_view)
                        .icon(AppIcon::PinOff)
                        .action(MenuAction::ForgetPref(KeepPref::View))
                        .into(),
                );
            }
            list
        }
        PopupMenuKind::CoverFlow => {
            let current_filter = app.settings.media_filter;
            let mut list: Vec<MenuItemSpec> = fs::MediaFilter::ALL
                .into_iter()
                .map(|filter| {
                    MenuEntrySpec::new(s.media_filter(filter))
                        .checked(filter == current_filter)
                        .action(MenuAction::SetMediaFilter(filter))
                        .into()
                })
                .collect();
            let entries = app.here().selected_entries();
            if !entries.is_empty() && !app.in_bin() {
                let single = (entries.len() == 1).then(|| entries[0].clone());
                let paths = app.here().selected_paths();
                list.push(MenuItemSpec::Separator);
                list.push(
                    MenuEntrySpec::new(s.open)
                        .icon(if single.as_ref().is_some_and(|e| e.is_dir) {
                            AppIcon::FolderOpen
                        } else {
                            AppIcon::ExternalLink
                        })
                        .shortcut(s.key_enter)
                        .action(MenuAction::OpenSelection)
                        .into(),
                );
                list.push(MenuEntrySpec::new(s.copy).icon(AppIcon::Copy).shortcut("Ctrl+C").action(MenuAction::Copy).into());
                list.push(
                    MenuEntrySpec::new(s.rename)
                        .icon(AppIcon::PencilLine)
                        .shortcut("F2")
                        .disabled(single.is_none())
                        .action(MenuAction::Rename)
                        .into(),
                );
                list.push(
                    MenuEntrySpec::new(s.delete)
                        .icon(AppIcon::Trash)
                        .danger()
                        .shortcut(s.key_delete)
                        .action(MenuAction::Delete)
                        .into(),
                );
                list.push(MenuItemSpec::Separator);
                list.extend(tail_specs(s, app.folder().clone(), paths.clone(), paths));
            } else {
                list.push(MenuItemSpec::Separator);
                list.push(
                    MenuEntrySpec::new(s.refresh)
                        .icon(AppIcon::RefreshCw)
                        .shortcut("F5")
                        .action(MenuAction::Refresh)
                        .into(),
                );
                if !app.in_bin() {
                    list.push(
                        MenuEntrySpec::new(s.new_folder)
                            .icon(AppIcon::FolderPlus)
                            .shortcut("Ctrl+Shift+N")
                            .action(MenuAction::NewFolder)
                            .into(),
                    );
                }
            }
            list
        }
    };

    // Keep the Windows 11 quick-action icon row closest to the cursor when opening upward.
    if flipped_up && matches!(items.first(), Some(MenuItemSpec::Toolbar(_))) {
        let toolbar = items.remove(0);
        items.push(MenuItemSpec::Separator);
        items.push(toolbar);
    }

    items
}

fn execute_menu_action(app: &mut Browser, ui: &mut Ui, action: MenuAction) {
    match action {
        MenuAction::Cut => app.put_on_clipboard(true),
        MenuAction::Copy => app.put_on_clipboard(false),
        MenuAction::Rename => app.here_mut().rename_selected(),
        MenuAction::Delete => app.delete_selected(true),
        MenuAction::OpenSelection => app.open_selection(),
        MenuAction::OpenPath(path) => app.navigate(path, true),
        MenuAction::OpenTab(path) => app.open_tab(path),
        MenuAction::OpenWindow(path) => app.open_window(path),
        MenuAction::Reveal(target) => app.reveal(target),
        MenuAction::Paste => app.paste(),
        MenuAction::PasteInto(dest) => app.paste_into(dest),
        MenuAction::NewFolder => app.here_mut().new_folder(),
        MenuAction::Refresh => app.refresh(),
        MenuAction::ToggleHidden => {
            Settings::apply(|st| st.show_hidden = !st.show_hidden);
        }
        MenuAction::SetView(mode) => app.set_view(mode),
        MenuAction::SetSort(sort) => app.set_sort(sort),
        MenuAction::AddFavorite(path) => app.add_favorite(path),
        MenuAction::RemoveFavorite(path) => app.remove_favorite(&path),
        MenuAction::CopyPaths(paths) => {
            let text = paths.iter().map(|p| p.to_string_lossy()).collect::<Vec<_>>().join("\r\n");
            ui.copy(&text);
            app.copy_text = Some(text);
        }
        MenuAction::Properties(paths) => Browser::show_properties(&paths),
        MenuAction::NativeMenu(folder, paths) => app.native = Some((folder, paths)),
        MenuAction::ShellInvoke(id) => {
            if let Some(shell) = app.shell.as_ref() {
                shell.invoke(id, app.menu_at);
                app.reload(Reselect::Keep);
            }
        }
        MenuAction::RestoreSelected => app.restore_selected(),
        MenuAction::RestoreAll => app.restore_all(),
        MenuAction::PurgeSelected => app.ask_purge(),
        MenuAction::EmptyBin => app.empty_bin(),
        MenuAction::KeepPref(pref) => app.keep_pref(pref),
        MenuAction::ForgetPref(pref) => app.forget_pref(pref),
        MenuAction::SetMediaFilter(filter) => {
            Settings::apply(|st| st.media_filter = filter);
        }
    }
}

// ---------------------------------------------------------------------------
// Offer Menu & Inline Fallback (for headless Trial tests)
// ---------------------------------------------------------------------------

fn menu_label(label: &str, shortcut: &str) -> String {
    if shortcut.is_empty() { label.to_string() } else { format!("{label}\t{shortcut}") }
}

fn pick(ui: &mut Ui, label: &str, shortcut: &str, enabled: bool) -> bool {
    ui.set_enabled(enabled);
    let clicked = ui.menu_item(&menu_label(label, shortcut)).clicked;
    ui.set_enabled(true);
    clicked
}

fn shell_request(app: &Browser, kind: &MenuKind) -> (PathBuf, Vec<PathBuf>) {
    match kind {
        MenuKind::Items => (app.folder().clone(), app.here().selected_paths()),
        MenuKind::Background => (app.folder().clone(), Vec::new()),
        MenuKind::Sidebar { path, .. } => {
            let folder = fs::parent(path).unwrap_or(path).to_path_buf();
            (folder, vec![path.clone()])
        }
    }
}

fn popup_kind_from_inline(app: &Browser, kind: &MenuKind) -> PopupMenuKind {
    let bin = app.in_bin() || matches!(kind, MenuKind::Sidebar { path, .. } if fs::is_recycle_bin(path));
    if bin {
        return match kind {
            MenuKind::Sidebar { .. } => PopupMenuKind::Bin { sidebar: true, selected: false },
            MenuKind::Items => PopupMenuKind::Bin { sidebar: false, selected: true },
            MenuKind::Background => PopupMenuKind::Bin { sidebar: false, selected: false },
        };
    }
    match kind {
        MenuKind::Items => PopupMenuKind::Selection,
        MenuKind::Background => PopupMenuKind::Background,
        MenuKind::Sidebar { path, favorite } => PopupMenuKind::Sidebar { path: path.clone(), favorite: *favorite },
    }
}

/// Attaches a right-click context menu to `of`.
/// Uses the unclipped Win32 floating popup window when `app.hwnd != 0`, and falls back to
/// inline `ui.context_menu(of)` in headless `Trial` tests (`app.hwnd == 0`).
pub(super) fn offer_menu(
    app: &mut Browser,
    ui: &mut Ui,
    of: &taut::Response,
    kind: MenuKind,
    shift_native: bool,
) {
    if of.right_clicked {
        let (folder, paths) = shell_request(app, &kind);
        let bin = fs::is_recycle_bin(&folder) || paths.iter().any(|path| fs::is_recycle_bin(path));
        if shift_native && ui.mods().shift && !bin {
            app.native = Some((folder, paths));
            app.close_popup_menu();
        } else if app.hwnd != 0 {
            let popup_kind = popup_kind_from_inline(app, &kind);
            app.open_popup_menu(popup_kind.clone(), folder, paths);
            let items = build_popup_items(app, &popup_kind, false);
            let (est_w, est_h) = estimate_panel_size(&items, ui, app.shell_load.is_some());
            if let Some(st) = app.popup_menu.as_mut() {
                st.width = est_w;
                st.height = est_h;
            }
        } else {
            app.open_menu(kind.clone(), folder, paths);
        }
        ui.rerun();
    }
    if app.hwnd == 0 && app.native.is_none() && ui.context_menu(of) {
        if app.menu.is_none() {
            let (folder, paths) = shell_request(app, &kind);
            app.open_menu(kind, folder, paths);
        }
        describe_context_menu(app, ui);
        ui.close();
        app.menu_drawn = true;
    }
}

/// Inline context menu body (used inside `ui.context_menu` in headless `Trial` tests).
pub(super) fn describe_context_menu(app: &mut Browser, ui: &mut Ui) {
    let Some(kind) = app.menu.clone() else { return };
    let bin = app.in_bin() || matches!(&kind, MenuKind::Sidebar { path, .. } if fs::is_recycle_bin(path));
    if bin {
        describe_bin_menu(app, ui, &kind);
    } else {
        match kind {
            MenuKind::Items => describe_items_menu(app, ui),
            MenuKind::Background => describe_background_menu(app, ui),
            MenuKind::Sidebar { path, favorite } => describe_sidebar_menu(app, ui, &path, favorite),
        }
    }
}

// ---------------------------------------------------------------------------
// Unclipped Win32 Windows 11 Floating Popup Menu
// ---------------------------------------------------------------------------

/// Unclipped Win32 floating popup menu rendered inside `taut_host`'s `WS_POPUP` window.
/// Returns `true` to keep the popup open, `false` to dismiss it.
pub(super) fn describe_popup_menu(app: &mut Browser, ui: &mut Ui, flipped_up: bool) -> bool {
    let Some(state) = app.popup_menu.clone() else {
        return false;
    };

    let p = app.palette;
    ui.theme.bg = p.popover;

    let items = build_popup_items(app, &state.kind, flipped_up);
    if shown_indices(&items).is_empty() {
        app.close_popup_menu();
        return false;
    }

    let loading = app.shell_load.is_some();

    // Ensure popup session & icon bank are bound to this popup `Ui`.
    let popup_serial = OVERLAY_STATE.with(|cell| {
        let mut ov = cell.borrow_mut();
        ov.popup.ensure_ui(ui, app.menu_gen, state.anchor);
        // Validate any open submenu path against the rebuilt item tree (items can arrive late).
        let mut valid_depth = 0;
        let mut cur = items.as_slice();
        for &ix in &ov.popup.open {
            match cur.get(ix).and_then(MenuItemSpec::entry) {
                Some(entry) if !entry.children.is_empty() => {
                    cur = &entry.children;
                    valid_depth += 1;
                }
                _ => break,
            }
        }
        if valid_depth < ov.popup.open.len() {
            ov.popup.close_below(valid_depth);
        }
        ov.popup.serial
    });

    // Advance pending 160ms submenu hover timer using deterministic `ui.animate`.
    let pending_hover = OVERLAY_STATE.with(|cell| cell.borrow().popup.pending_hover);
    if let Some((h_level, h_ix, has_submenu, h_seq)) = pending_hover {
        let progress = animate_01(
            ui,
            ui.id(("menu-hover-delay", popup_serial, h_seq)),
            hash_key(("menu-hover-delay", popup_serial, h_seq)),
            SUBMENU_HOVER_DELAY,
        );
        if progress >= 1.0 {
            OVERLAY_STATE.with(|cell| {
                let mut ov = cell.borrow_mut();
                if ov.popup.pending_hover == Some((h_level, h_ix, has_submenu, h_seq)) {
                    ov.popup.pending_hover = None;
                    if ov.popup.selected.get(h_level).copied().flatten() == Some(h_ix) {
                        if has_submenu {
                            ov.popup.open_submenu_at(h_level, h_ix, None);
                        } else {
                            ov.popup.close_below(h_level);
                            if let Some(slot) = ov.popup.selected.get_mut(h_level) {
                                *slot = Some(h_ix);
                            }
                        }
                    }
                }
            });
            ui.rerun();
        }
    }

    // Handle keyboard navigation on the deepest open level.
    let mut pending_action: Option<MenuAction> = None;
    let mut keep_open = true;

    if ui.key(Key::Escape, Mods::NONE) {
        let closed_sub = OVERLAY_STATE.with(|cell| {
            let mut ov = cell.borrow_mut();
            let deepest = ov.popup.open.len();
            if deepest > 0 {
                ov.popup.close_below(deepest - 1);
                ov.popup.pending_hover = None;
                true
            } else {
                false
            }
        });
        if closed_sub {
            ui.rerun();
        } else {
            keep_open = false;
        }
    }

    if keep_open {
        let step_down = ui.key(Key::Down, Mods::NONE);
        let step_up = ui.key(Key::Up, Mods::NONE);
        let go_home = ui.key(Key::Home, Mods::NONE);
        let go_end = ui.key(Key::End, Mods::NONE);
        let go_right = ui.key(Key::Right, Mods::NONE);
        let go_left = ui.key(Key::Left, Mods::NONE);
        let confirm = ui.key(Key::Enter, Mods::NONE) || ui.key(Key::Space, Mods::NONE);

        if step_down || step_up || go_home || go_end || go_right || go_left || confirm {
            OVERLAY_STATE.with(|cell| {
                let mut ov = cell.borrow_mut();
                let deepest = ov.popup.open.len();
                let level_items = items_at_level(&items, &ov.popup.open, deepest);
                let order: Vec<usize> =
                    shown_indices(level_items).into_iter().filter(|&ix| level_items[ix].selectable()).collect();

                if (step_down || step_up) && !order.is_empty() {
                    let cur = ov.popup.selected.get(deepest).copied().flatten();
                    let at = cur.and_then(|ix| order.iter().position(|&o| o == ix));
                    let next = match (at, step_down) {
                        (None, true) => 0,
                        (None, false) => order.len() - 1,
                        (Some(i), true) => (i + 1) % order.len(),
                        (Some(i), false) => (i + order.len() - 1) % order.len(),
                    };
                    if let Some(slot) = ov.popup.selected.get_mut(deepest) {
                        *slot = Some(order[next]);
                    }
                    ov.popup.pending_hover = None;
                } else if go_home && !order.is_empty() {
                    if let Some(slot) = ov.popup.selected.get_mut(deepest) {
                        *slot = order.first().copied();
                    }
                    ov.popup.pending_hover = None;
                } else if go_end && !order.is_empty() {
                    if let Some(slot) = ov.popup.selected.get_mut(deepest) {
                        *slot = order.last().copied();
                    }
                    ov.popup.pending_hover = None;
                } else if go_left && deepest > 0 {
                    ov.popup.close_below(deepest - 1);
                    ov.popup.pending_hover = None;
                } else if go_right {
                    if let Some(ix) = ov.popup.selected.get(deepest).copied().flatten()
                        && let Some(entry) = level_items.get(ix).and_then(MenuItemSpec::entry)
                        && !entry.disabled
                        && entry.has_submenu()
                    {
                        let first = first_selectable(&entry.children);
                        ov.popup.open_submenu_at(deepest, ix, first);
                        ov.popup.pending_hover = None;
                    }
                } else if confirm
                    && let Some(ix) = ov.popup.selected.get(deepest).copied().flatten()
                    && let Some(entry) = level_items.get(ix).and_then(MenuItemSpec::entry)
                    && !entry.disabled
                {
                    if entry.has_submenu() {
                        let first = first_selectable(&entry.children);
                        ov.popup.open_submenu_at(deepest, ix, first);
                        ov.popup.pending_hover = None;
                    } else if let Some(action) = entry.action.clone() {
                        pending_action = Some(action);
                        keep_open = false;
                    }
                }
            });
            ui.rerun();
        }
    }

    if !keep_open {
        if let Some(action) = pending_action {
            execute_menu_action(app, ui, action);
        }
        OVERLAY_STATE.with(|cell| cell.borrow_mut().popup.reset_nav());
        app.close_popup_menu();
        return false;
    }

    // Snapshot open path & submenu animation serials for layout measurement and rendering.
    let (open_path, submenu_serials, selected_path) = OVERLAY_STATE.with(|cell| {
        let ov = cell.borrow();
        (ov.popup.open.clone(), ov.popup.submenu_serials.clone(), ov.popup.selected.clone())
    });

    // Measure every visible panel (level 0 + any open submenus) and compute vertical alignment.
    let num_levels = open_path.len() + 1;
    let mut panel_sizes: Vec<(f32, f32)> = Vec::with_capacity(num_levels);
    let mut panel_tops: Vec<f32> = Vec::with_capacity(num_levels);

    for level in 0..num_levels {
        let level_items = items_at_level(&items, &open_path, level);
        let (pw, ph) = estimate_panel_size(level_items, ui, level == 0 && loading);
        panel_sizes.push((pw, ph));
        if level == 0 {
            panel_tops.push(0.0);
        } else {
            let parent_items = items_at_level(&items, &open_path, level - 1);
            let parent_ix = open_path[level - 1];
            let mut y = panel_tops[level - 1] + MENU_PADDING + 1.0;
            for &ix in &shown_indices(parent_items) {
                if ix == parent_ix {
                    break;
                }
                y += parent_items[ix].height();
            }
            let top = (y - MENU_PADDING - 1.0).max(0.0);
            let clamped_top = if top + ph > MENU_MAX_HEIGHT { (MENU_MAX_HEIGHT - ph).max(0.0) } else { top };
            panel_tops.push(clamped_top);
        }
    }

    let total_w: f32 =
        panel_sizes.iter().map(|(w, _)| *w).sum::<f32>() + SUBMENU_GAP * (num_levels.saturating_sub(1) as f32);
    let total_h: f32 = panel_sizes
        .iter()
        .zip(panel_tops.iter())
        .map(|((_, h), top)| *top + *h)
        .fold(40.0f32, f32::max)
        .clamp(40.0, MENU_MAX_HEIGHT);

    // Entrance animation for root panel (180ms ease_out_quint, ±10px slide + fade).
    let root_t = animate_01(
        ui,
        ui.id(("popup-menu-in", popup_serial)),
        hash_key(("popup-menu-in", popup_serial)),
        MENU_OPEN_ANIM,
    );
    let root_eased = ease_out_quint(root_t);
    let root_slide_y = (if flipped_up { 10.0 } else { -10.0 }) * (1.0 - root_eased);
    let root_opacity = 0.05 + 0.95 * root_eased;

    // Render panels side-by-side in a horizontal row.
    ui.row().gap(SUBMENU_GAP).align(Align::Start, Align::Start).open();

    let mut hovered_event: Option<(usize, usize, bool)> = None;
    let mut clicked_submenu: Option<(usize, usize)> = None;

    for level in 0..num_levels {
        let level_items = items_at_level(&items, &open_path, level);
        let shown = shown_indices(level_items);
        let (pw, ph) = panel_sizes[level];
        let top_pad = panel_tops[level];

        let (slide_x, slide_y, alpha) = if level == 0 {
            (0.0, root_slide_y, root_opacity)
        } else {
            let sub_serial = submenu_serials.get(level - 1).copied().unwrap_or(0);
            let st = animate_01(
                ui,
                ui.id(("popup-sub-in", popup_serial, level, sub_serial)),
                hash_key(("popup-sub-in", popup_serial, level, sub_serial)),
                SUBMENU_OPEN_ANIM,
            );
            let se = ease_out_quint(st);
            (-6.0 * (1.0 - se), 0.0, 0.05 + 0.95 * se)
        };

        // Vertical offset container for submenus so they align with their parent row.
        if top_pad > 0.0 {
            ui.column().pad((0.0, top_pad, 0.0, 0.0)).open();
        }

        let max_panel_h = (MENU_MAX_HEIGHT - top_pad).max(80.0);
        let mut panel = ui
            .column()
            .key(("menu-panel", popup_serial, level))
            .w(Length::Px(pw))
            .max(pw, max_panel_h)
            .fill(p.popover)
            .border(p.border, 1.0)
            .radius(8.0)
            .pad(MENU_PADDING)
            .offset(slide_x, slide_y)
            .opacity(alpha)
            .sense();
        if ph >= max_panel_h {
            panel = panel.scroll();
        }
        let panel_resp = panel.open();
        ui.tell(&panel_resp, Role::Menu, None, "");

        let level_selected = selected_path.get(level).copied().flatten();
        let level_open_child = open_path.get(level).copied();

        for &ix in &shown {
            match &level_items[ix] {
                MenuItemSpec::Separator => {
                    ui.row()
                        .w(Length::Grow(1.0))
                        .h(Length::Px(MENU_SEPARATOR_HEIGHT))
                        .align(Align::Start, Align::Center)
                        .open();
                    ui.el().w(Length::Grow(1.0)).h(Length::Px(1.0)).fill(p.border).show();
                    ui.close();
                }
                MenuItemSpec::Toolbar(buttons) => {
                    ui.row()
                        .w(Length::Grow(1.0))
                        .h(Length::Px(MENU_TOOLBAR_HEIGHT))
                        .pad((4.0, 0.0))
                        .gap(4.0)
                        .align(Align::Center, Align::Center)
                        .open();
                    for (b_ix, btn) in buttons.iter().enumerate() {
                        if b_ix > 0 {
                            ui.spacer();
                        }
                        let btn_id = ui.id(("menu-tool", level, b_ix));
                        let state = if btn.disabled { Response::default() } else { ui.interact(btn_id) };
                        if !btn.disabled && state.hovered {
                            ui.set_cursor(Cursor::Hand);
                        }
                        let fill = if !btn.disabled && state.hovered { p.accent_bg } else { Color::NONE };
                        let mut el = ui
                            .row()
                            .key(("menu-tool", level, b_ix))
                            .size(38.0, 38.0)
                            .radius(6.0)
                            .fill(fill)
                            .align(Align::Center, Align::Center);
                        if btn.disabled {
                            el = el.opacity(0.4);
                        } else {
                            el = el.sense();
                        }
                        let resp = el.open();
                        OVERLAY_STATE.with(|cell| {
                            cell.borrow_mut().popup.icons.draw(ui, btn.icon, 18.0, p.popover_fg);
                        });
                        ui.close();
                        ui.tell(&resp, Role::Button, None, &btn.tooltip);
                        ui.tooltip(&resp, &btn.tooltip);
                        if !btn.disabled && resp.clicked {
                            pending_action = Some(btn.action.clone());
                            keep_open = false;
                        }
                    }
                    ui.close();
                }
                MenuItemSpec::Entry(entry) => {
                    let row_key = ("menu-entry", level, ix);
                    let row_id = ui.id(row_key);
                    let state = if entry.disabled { Response::default() } else { ui.interact(row_id) };
                    let highlighted =
                        !entry.disabled && (state.hovered || level_selected == Some(ix) || level_open_child == Some(ix));

                    if state.hovered && !entry.disabled {
                        ui.set_cursor(Cursor::Hand);
                        hovered_event = Some((level, ix, entry.has_submenu()));
                    }

                    let row_fill = if highlighted { p.accent_bg } else { Color::NONE };
                    let label_color = if entry.disabled {
                        p.muted_fg
                    } else if entry.danger {
                        p.danger
                    } else if highlighted {
                        p.accent_fg
                    } else {
                        p.popover_fg
                    };
                    let icon_color = if entry.disabled {
                        p.muted_fg
                    } else if entry.danger {
                        p.danger
                    } else if highlighted {
                        p.accent_fg
                    } else {
                        p.popover_fg
                    };

                    let mut row = ui
                        .row()
                        .key(row_key)
                        .w(Length::Grow(1.0))
                        .h(Length::Px(MENU_ITEM_HEIGHT))
                        .pad((10.0, 0.0))
                        .gap(12.0)
                        .radius(5.0)
                        .fill(row_fill)
                        .align(Align::Start, Align::Center);
                    if !entry.disabled {
                        row = row.sense().focusable();
                    }
                    let resp = row.open();

                    // Leading 18px icon slot (Lucide SVG, Explorer shell Bitmap, or Checkmark).
                    ui.row().size(18.0, 18.0).align(Align::Center, Align::Center).open();
                    match &entry.icon {
                        MenuIcon::App(icon) => {
                            OVERLAY_STATE.with(|cell| {
                                cell.borrow_mut().popup.icons.draw(ui, *icon, 16.0, icon_color);
                            });
                        }
                        MenuIcon::Shell(bmp) => {
                            let pic = OVERLAY_STATE.with(|cell| cell.borrow_mut().popup.shell_picture(ui, bmp));
                            if let Some(pic) = pic {
                                let mut pic_el = ui.el().picture(pic).keep_aspect().size(16.0, 16.0);
                                if entry.disabled {
                                    pic_el = pic_el.opacity(0.4);
                                }
                                pic_el.show();
                            }
                        }
                        MenuIcon::None if entry.checked => {
                            OVERLAY_STATE.with(|cell| {
                                cell.borrow_mut().popup.icons.draw(ui, AppIcon::Check, 16.0, icon_color);
                            });
                        }
                        MenuIcon::None => {}
                    }
                    ui.close();

                    // Entry label (14px, truncates cleanly if wider than max menu width).
                    ui.el()
                        .w(Length::Grow(1.0))
                        .shrink(1)
                        .text(&entry.label, Font::new(MENU_TEXT_SIZE), label_color)
                        .show();

                    // Right-aligned muted shortcut text.
                    if !entry.shortcut.is_empty() {
                        ui.text(entry.shortcut, Font::new(MENU_SHORTCUT_SIZE), p.muted_fg);
                    }

                    // Right-aligned submenu chevron.
                    if entry.has_submenu() {
                        OVERLAY_STATE.with(|cell| {
                            cell.borrow_mut().popup.icons.draw(ui, AppIcon::ChevronRight, 12.0, p.muted_fg);
                        });
                    }

                    ui.close();

                    let role = if entry.has_submenu() { Role::Submenu } else { Role::MenuItem };
                    let checked_state = entry.checked.then_some(true);
                    ui.tell(&resp, role, checked_state, &entry.label);
                    if !entry.shortcut.is_empty() {
                        ui.tell_shortcut(entry.shortcut);
                    }

                    if !entry.disabled && resp.clicked {
                        if entry.has_submenu() {
                            clicked_submenu = Some((level, ix));
                        } else if let Some(action) = entry.action.clone() {
                            pending_action = Some(action);
                            keep_open = false;
                        }
                    }
                }
            }
        }

        // Animated indeterminate loading bar at the bottom of panel 0 while Explorer shell items load.
        if level == 0 && loading {
            let cycle = OVERLAY_STATE.with(|cell| cell.borrow().popup.progress_cycle);
            let t = animate_01(
                ui,
                ui.id(("shell-progress", popup_serial, cycle)),
                hash_key(("shell-progress", popup_serial, cycle)),
                SHELL_PROGRESS_CYCLE,
            );
            if t >= 1.0 {
                OVERLAY_STATE.with(|cell| {
                    let mut ov = cell.borrow_mut();
                    ov.popup.progress_cycle = ov.popup.progress_cycle.wrapping_add(1);
                });
                ui.rerun();
            }
            let track_w = (pw - 2.0 * MENU_PADDING - 22.0).max(40.0);
            let seg_w = track_w * 0.35;
            let eased = ease_in_out_quad(t);
            let left_x = track_w * (-0.35 + 1.35 * eased);

            ui.row().w(Length::Grow(1.0)).pad((10.0, 5.0)).open();
            ui.el()
                .w(Length::Px(track_w))
                .h(Length::Px(2.0))
                .radius(1.0)
                .fill(p.border)
                .clip()
                .open();
            ui.el().size(seg_w, 2.0).radius(1.0).fill(p.primary).offset(left_x, 0.0).show();
            ui.close();
            ui.close();
        }

        ui.close(); // panel

        if top_pad > 0.0 {
            ui.close(); // top_pad wrapper
        }
    }

    ui.close(); // outer horizontal panels row

    // Process click on submenu row (opens immediately).
    if let Some((level, ix)) = clicked_submenu {
        OVERLAY_STATE.with(|cell| {
            let mut ov = cell.borrow_mut();
            ov.popup.pending_hover = None;
            ov.popup.open_submenu_at(level, ix, None);
        });
        ui.rerun();
    } else if let Some((level, ix, has_submenu)) = hovered_event {
        // Process pointer hover: highlight immediately, arm 160ms timer to open/close submenu.
        let mut need_rerun = false;
        OVERLAY_STATE.with(|cell| {
            let mut ov = cell.borrow_mut();
            if level < ov.popup.selected.len() {
                if ov.popup.selected[level] != Some(ix) {
                    ov.popup.selected[level] = Some(ix);
                    need_rerun = true;
                }
                if ov.popup.open.get(level) == Some(&ix) {
                    // Pointer returned to the entry whose submenu is already open.
                    ov.popup.pending_hover = None;
                    let keep_len = ov.popup.open.len() + 1;
                    ov.popup.selected.truncate(keep_len);
                } else if !has_submenu && ov.popup.open.len() <= level {
                    ov.popup.pending_hover = None;
                } else {
                    let already_armed = ov
                        .popup
                        .pending_hover
                        .is_some_and(|(pl, pix, _, _)| pl == level && pix == ix);
                    if !already_armed {
                        ov.popup.hover_seq = ov.popup.hover_seq.wrapping_add(1);
                        let seq = ov.popup.hover_seq;
                        ov.popup.pending_hover = Some((level, ix, has_submenu, seq));
                        need_rerun = true;
                    }
                }
            }
        });
        if need_rerun {
            ui.rerun();
        }
    }

    // Sync computed popup dimensions & highlight state back to `app.popup_menu`.
    if let Some(st) = app.popup_menu.as_mut() {
        st.width = total_w.ceil().clamp(MENU_MIN_WIDTH, 960.0);
        st.height = total_h.ceil().clamp(40.0, MENU_MAX_HEIGHT);
        OVERLAY_STATE.with(|cell| {
            let ov = cell.borrow();
            st.open_submenu = ov.popup.open.first().copied();
            st.highlighted = ov.popup.selected.first().copied().flatten();
        });
    }

    if let Some(action) = pending_action {
        execute_menu_action(app, ui, action);
    }
    if !keep_open {
        OVERLAY_STATE.with(|cell| cell.borrow_mut().popup.reset_nav());
        app.close_popup_menu();
    }
    keep_open
}

// ---------------------------------------------------------------------------
// Inline Context Menu Fallback (headless `Trial` when `app.hwnd == 0`)
// ---------------------------------------------------------------------------

fn describe_items_menu(app: &mut Browser, ui: &mut Ui) {
    let s = i18n::strings();
    let entries = app.here().selected_entries();
    let single = (entries.len() == 1).then(|| entries[0].clone());
    if pick(ui, s.cut, "Ctrl+X", true) {
        app.put_on_clipboard(true);
        ui.rerun();
    }
    if pick(ui, s.copy, "Ctrl+C", true) {
        app.put_on_clipboard(false);
    }
    if pick(ui, s.rename, "F2", single.is_some()) {
        app.here_mut().rename_selected();
        ui.rerun();
    }
    if pick(ui, s.delete, s.key_delete, true) {
        app.delete_selected(true);
        ui.rerun();
    }
    ui.separator();
    if pick(ui, s.open, s.key_enter, true) {
        app.open_selection();
        ui.rerun();
    }
    if let Some(entry) = single.as_ref() {
        let entry_path = entry.path();
        if entry.is_dir {
            describe_open_elsewhere(app, ui, &entry_path);
        }
        if entry.is_shortcut()
            && let Some(target) = shell::shortcut_target(&entry_path)
            && pick(ui, s.open_file_location, "", true)
        {
            app.reveal(target);
            ui.rerun();
        }
    }
    describe_shell_slots(app, ui);
    if let Some(entry) = single.as_ref().filter(|entry| entry.is_dir) {
        let entry_path = entry.path();
        if file_ops::clipboard_has_files() && pick(ui, s.paste_into, "", true) {
            app.paste_into(entry_path.clone());
            ui.rerun();
        }
        describe_favorite_toggle(app, ui, &entry_path, s.add_favorite);
    }
    let paths = app.here().selected_paths();
    describe_tail(app, ui, paths.clone(), paths);
}

fn describe_background_menu(app: &mut Browser, ui: &mut Ui) {
    let s = i18n::strings();
    describe_view_sort(app, ui);
    if pick(ui, s.refresh, "F5", true) {
        app.refresh();
        ui.rerun();
    }
    let hidden = app.settings.show_hidden;
    if pick(ui, if hidden { s.hide_hidden } else { s.show_hidden }, "Ctrl+H", true) {
        Settings::apply(|settings| settings.show_hidden = !settings.show_hidden);
        ui.rerun();
    }
    ui.separator();
    if pick(ui, s.paste, "Ctrl+V", file_ops::clipboard_has_files()) {
        app.paste();
        ui.rerun();
    }
    if pick(ui, s.new_folder, "Ctrl+Shift+N", true) {
        app.here_mut().new_folder();
        ui.rerun();
    }
    ui.separator();
    describe_shell_slots(app, ui);
    let folder = app.folder().clone();
    describe_open_elsewhere(app, ui, &folder);
    describe_favorite_toggle(app, ui, &folder, s.add_folder_favorite);
    describe_tail(app, ui, vec![folder], Vec::new());
}

fn describe_sidebar_menu(app: &mut Browser, ui: &mut Ui, path: &Path, favorite: bool) {
    let s = i18n::strings();
    if pick(ui, s.open, "", true) {
        app.navigate(path.to_path_buf(), true);
        ui.rerun();
    }
    describe_open_elsewhere(app, ui, path);
    ui.separator();
    describe_shell_slots(app, ui);
    if favorite {
        if pick(ui, s.remove_favorite, "", true) {
            app.remove_favorite(path);
            ui.rerun();
        }
    } else {
        describe_favorite_toggle(app, ui, path, s.add_favorite);
    }
    describe_tail(app, ui, vec![path.to_path_buf()], vec![path.to_path_buf()]);
}

fn describe_bin_menu(app: &mut Browser, ui: &mut Ui, kind: &MenuKind) {
    let s = i18n::strings();
    let full = recycle::looks_full();
    match kind {
        MenuKind::Sidebar { path, .. } => {
            if pick(ui, s.open, "", true) {
                app.navigate(path.clone(), true);
                ui.rerun();
            }
            describe_open_elsewhere(app, ui, path);
            ui.separator();
            if pick(ui, s.empty_bin, "", full) {
                app.empty_bin();
                ui.rerun();
            }
        }
        MenuKind::Items => {
            if pick(ui, s.restore, "", true) {
                app.restore_selected();
                ui.rerun();
            }
            if pick(ui, s.delete_permanently, s.key_delete, true) {
                app.ask_purge();
                ui.rerun();
            }
        }
        MenuKind::Background => {
            describe_view_sort(app, ui);
            if pick(ui, s.refresh, "F5", true) {
                app.refresh();
                ui.rerun();
            }
            ui.separator();
            if pick(ui, s.restore_all, "", full) {
                app.restore_all();
                ui.rerun();
            }
            if pick(ui, s.empty_bin, "", full) {
                app.empty_bin();
                ui.rerun();
            }
        }
    }
}

fn describe_open_elsewhere(app: &mut Browser, ui: &mut Ui, path: &Path) {
    let s = i18n::strings();
    if pick(ui, s.open_new_tab, "", true) {
        app.open_tab(path.to_path_buf());
        ui.rerun();
    }
    if pick(ui, s.open_new_window, "", true) {
        app.open_window(path.to_path_buf());
        ui.rerun();
    }
}

fn describe_favorite_toggle(app: &mut Browser, ui: &mut Ui, path: &Path, label: &str) {
    if app.favorites().iter().any(|favorite| same_path(favorite, path)) {
        return;
    }
    if pick(ui, label, "", true) {
        app.add_favorite(path.to_path_buf());
        ui.rerun();
    }
}

fn describe_view_sort(app: &mut Browser, ui: &mut Ui) {
    let s = i18n::strings();
    if ui.submenu(s.view) {
        for mode in ViewMode::ALL {
            let mut current = app.here().view();
            if ui.menu_radio(&mut current, mode, s.view_mode(mode)).changed {
                app.set_view(mode);
                ui.rerun();
            }
        }
        ui.close();
    }
    if ui.submenu(s.sort_by) {
        let sort = app.here().sort;
        let bin = app.in_bin();
        let keys = [
            (SortKey::Name, s.col_name),
            (SortKey::Type, if bin { s.col_origin } else { s.col_type }),
            (SortKey::Modified, if bin { s.col_deleted } else { s.col_modified }),
            (SortKey::Size, s.col_size),
        ];
        for (key, label) in keys {
            let mut current = sort.key;
            if ui.menu_radio(&mut current, key, label).changed {
                app.set_sort(Sort { key, descending: sort.descending });
                ui.rerun();
            }
        }
        ui.separator();
        for (descending, label) in [(false, s.ascending), (true, s.descending)] {
            let mut current = sort.descending;
            if ui.menu_radio(&mut current, descending, label).changed {
                app.set_sort(Sort { key: sort.key, descending });
                ui.rerun();
            }
        }
        ui.close();
    }
}

fn describe_shell_slots(app: &mut Browser, ui: &mut Ui) {
    ui.separator();
    if app.shell_load.is_some() && app.shell.is_none() {
        ui.set_enabled(false);
        ui.menu_item("…");
        ui.set_enabled(true);
    }
    if let Some(shell) = app.shell.as_ref() {
        let items = shell.items.clone();
        let at = app.menu_at;
        let (mut open_with, mut rest) = (Vec::new(), Vec::new());
        for item in items {
            if item.verb.as_deref().is_some_and(shell_menu::is_own_verb) {
                continue;
            }
            let is_open_with = item
                .children
                .iter()
                .any(|child| child.verb.as_deref().is_some_and(|verb| verb.eq_ignore_ascii_case("openas")));
            if is_open_with {
                open_with.push(item);
            } else {
                rest.push(item);
            }
        }
        for item in open_with {
            describe_shell_item(app, ui, item, at);
        }
        if !rest.is_empty() {
            ui.separator();
            for item in rest {
                describe_shell_item(app, ui, item, at);
            }
        }
    }
    ui.separator();
}

fn describe_shell_item(app: &mut Browser, ui: &mut Ui, item: ShellItem, at: shell::ScreenPoint) {
    if item.separator {
        ui.separator();
        return;
    }
    if item.children.is_empty() {
        if pick(ui, &item.label, "", !item.disabled)
            && let Some(shell) = app.shell.as_ref()
        {
            shell.invoke(item.id, at);
            app.reload(Reselect::Keep);
            ui.rerun();
        }
    } else if ui.submenu(&item.label) {
        for child in item.children {
            describe_shell_item(app, ui, child, at);
        }
        ui.close();
    }
}

fn describe_tail(app: &mut Browser, ui: &mut Ui, paths: Vec<PathBuf>, native: Vec<PathBuf>) {
    let s = i18n::strings();
    if pick(ui, s.copy_path, "", !paths.is_empty()) {
        app.copy_text = Some(paths.iter().map(|path| path.to_string_lossy()).collect::<Vec<_>>().join("\r\n"));
    }
    if pick(ui, s.properties, "Alt+Enter", !paths.is_empty()) {
        Browser::show_properties(&paths);
    }
    ui.separator();
    if pick(ui, s.more_options, "", true) {
        let folder = app.folder().clone();
        app.native = Some((folder, native));
        ui.rerun();
    }
}

// ---------------------------------------------------------------------------
// Shared Styled Controls & Themed Modal Dialog Shell
// ---------------------------------------------------------------------------

fn ghost_close_button(icons: &mut IconBank, ui: &mut Ui, p: Palette, tooltip: &str) -> Response {
    let id = ui.next_id();
    let state = ui.press(id);
    if state.hovered {
        ui.set_cursor(Cursor::Hand);
    }
    let fill = if state.hovered { p.accent_bg } else { Color::NONE };
    let icon_color = if state.hovered { p.fg } else { p.muted_fg };
    let resp = ui
        .row()
        .size(24.0, 24.0)
        .radius(4.0)
        .fill(fill)
        .align(Align::Center, Align::Center)
        .sense()
        .focusable()
        .open();
    icons.draw(ui, AppIcon::Close, 14.0, icon_color);
    ui.close();
    ui.tell(&resp, Role::Button, None, tooltip);
    ui.tooltip(&resp, tooltip);
    resp
}

fn outline_button(ui: &mut Ui, p: Palette, label: &str, selected: bool, role: Role) -> Response {
    let id = ui.next_id();
    let state = ui.press(id);
    if state.hovered {
        ui.set_cursor(Cursor::Hand);
    }
    let fill = if selected {
        p.accent_bg
    } else if state.pressed {
        p.secondary_active
    } else if state.hovered {
        p.accent_bg
    } else {
        Color::NONE
    };
    let border = if selected {
        p.primary
    } else if state.hovered {
        p.fg.with_alpha(0.35)
    } else {
        p.border
    };
    let ink = if selected { p.primary } else { p.fg };
    let resp = ui
        .el()
        .h(Length::Px(28.0))
        .pad((12.0, 0.0))
        .fill(fill)
        .border(border, 1.0)
        .radius(6.0)
        .text(label, Font::new(13.0), ink)
        .text_align(Align::Center)
        .sense()
        .focusable()
        .show();
    ui.tell(&resp, role, (role == Role::Tab).then_some(selected), label);
    resp
}

fn solid_button(ui: &mut Ui, fill: Color, ink: Color, label: &str) -> Response {
    let id = ui.next_id();
    let state = ui.press(id);
    if state.hovered {
        ui.set_cursor(Cursor::Hand);
    }
    let bg = if state.pressed {
        fill.with_alpha(0.8)
    } else if state.hovered {
        fill.with_alpha(0.9)
    } else {
        fill
    };
    let resp = ui
        .el()
        .h(Length::Px(28.0))
        .pad((12.0, 0.0))
        .fill(bg)
        .radius(6.0)
        .text(label, Font::new(13.0).bold(), ink)
        .text_align(Align::Center)
        .sense()
        .focusable()
        .show();
    ui.tell(&resp, Role::Button, None, label);
    resp
}

struct DialogSpec<'a> {
    title: &'a str,
    dismiss_label: &'a str,
    width: f32,
    top_fraction: f32,
    anim_tag: &'static str,
    anim_serial: u64,
}

/// Opens a themed full-window modal backdrop (`p.overlay`) + top-centered dialog card
/// (`p.bg`, `1px` `p.border`, `radius(8.0)`, `pad(16.0)`, `shadow`, slide-down entrance)
/// with a `16px` semibold header row + top-right `24×24` ghost `×` close button.
///
/// Returns `(backdrop_clicked, close_btn_clicked)`. Call [`close_modal_dialog`] after the body.
fn open_modal_dialog(
    icons: &mut IconBank,
    ui: &mut Ui,
    p: Palette,
    spec: DialogSpec<'_>,
) -> (bool, bool) {
    let vp = ui.size();
    let top_margin = (vp.h * spec.top_fraction).round().clamp(16.0, 120.0);
    let card_w = spec.width.min((vp.w - 32.0).max(260.0));
    let max_h = (vp.h - top_margin - 24.0).max(160.0);

    let t = animate_01(
        ui,
        ui.id((spec.anim_tag, spec.anim_serial)),
        hash_key((spec.anim_tag, spec.anim_serial)),
        DIALOG_OPEN_ANIM,
    );
    let eased = ease_out_quint(t);
    let slide_y = -6.0 * (1.0 - eased);
    let alpha = 0.05 + 0.95 * eased;

    ui.pin(Align::Start, Align::Start);
    ui.el().flow(Flow::Stack).size(vp.w, vp.h).open();

    // Full-window themed backdrop: intercepts clicks outside the card.
    let backdrop = ui.el().size(vp.w, vp.h).fill(p.overlay).sense().show();

    // Positioning wrapper (non-sensing so clicks beside the card reach `backdrop`).
    ui.column()
        .size(vp.w, vp.h)
        .pad((16.0, top_margin, 16.0, 16.0))
        .align(Align::Start, Align::Center)
        .open();

    // Dialog card (sensing so clicks inside the card do not trigger `backdrop`).
    let card = ui
        .column()
        .w(Length::Px(card_w))
        .max(card_w, max_h)
        .fill(p.bg)
        .border(p.border, 1.0)
        .radius(8.0)
        .pad(16.0)
        .gap(8.0)
        .shadow(24.0)
        .offset(0.0, slide_y)
        .opacity(alpha)
        .sense()
        .open();
    ui.tell(&card, Role::Dialog, None, spec.title);

    // Header row: 16px semibold title + Grow spacer + 24×24 ghost × close button.
    ui.row().w(Length::Grow(1.0)).align(Align::Start, Align::Center).open();
    ui.text(spec.title, Font::new(16.0).bold(), p.fg);
    ui.spacer();
    let close_btn = ghost_close_button(icons, ui, p, spec.dismiss_label);
    ui.close();

    (backdrop.clicked, close_btn.clicked)
}

fn close_modal_dialog(ui: &mut Ui) {
    ui.close(); // card
    ui.close(); // wrapper
    ui.close(); // stack + pin layer
}

// ---------------------------------------------------------------------------
// Settings Dialog
// ---------------------------------------------------------------------------

fn commit_exclusions(app: &mut Browser) {
    let exclusions = parse_exclusions(&app.exclusions);
    Settings::apply(|st| st.size_exclusions = exclusions.clone());
    folder_sizes::configure(app.settings.folder_sizes, &exclusions);
    app.sync_folder_sizes(true, true);
}

/// Settings dialog overlay (`460px` wide, themed backdrop, 3 outline theme buttons,
/// Dimmed 26×26 ringed accent swatches with tooltips, Enter/Blur-committed exclusions).
pub(super) fn describe_settings(app: &mut Browser, ui: &mut Ui) {
    if !app.settings_open {
        OVERLAY_STATE.with(|cell| {
            let mut ov = cell.borrow_mut();
            ov.settings_was_open = false;
            ov.exclusions_was_focused = false;
            ov.exclusions_dirty = false;
        });
        return;
    }

    let (serial, just_opened) = OVERLAY_STATE.with(|cell| {
        let mut ov = cell.borrow_mut();
        let opened = !ov.settings_was_open;
        if opened {
            ov.settings_was_open = true;
            ov.settings_serial = ov.settings_serial.wrapping_add(1);
            ov.exclusions_was_focused = false;
            ov.exclusions_dirty = false;
        }
        (ov.settings_serial, opened)
    });
    if just_opened {
        ui.set_focus(0);
    }

    let p = app.palette;
    let s = i18n::strings();
    let settings = app.settings.clone();

    let (backdrop_clicked, close_clicked) = open_modal_dialog(
        &mut app.icons,
        ui,
        p,
        DialogSpec {
            title: s.settings,
            dismiss_label: s.dismiss,
            width: 460.0,
            top_fraction: 0.10,
            anim_tag: "settings-dlg",
            anim_serial: serial,
        },
    );

    let section = |ui: &mut Ui, label: &'static str| {
        ui.el().pad((0.0, 8.0, 0.0, 0.0)).text(label, Font::new(14.0), p.muted_fg).show();
    };

    ui.column().w(Length::Grow(1.0)).scroll().gap(8.0).open();

    // Language (horizontal radio buttons)
    section(ui, s.language);
    let mut language = settings.language;
    ui.row().gap(16.0).open();
    for choice in Language::ALL {
        if ui.radio(&mut language, choice, choice.native_name()).changed {
            i18n::set_language(language);
            ui.rerun();
        }
    }
    ui.close();

    // Theme (3 separate outline buttons, active highlighted with p.primary / p.accent_bg)
    section(ui, s.theme);
    ui.row().gap(8.0).open();
    for choice in ThemeChoice::ALL {
        let selected = settings.theme == choice;
        if outline_button(ui, p, s.theme_name(choice), selected, Role::Tab).clicked && !selected {
            Settings::apply(|st| st.theme = choice);
            ui.rerun();
        }
    }
    ui.close();

    // Dimmed Accent swatches (26×26 outer ring with 2px border + 3px inner gap + 16×16 circle)
    if settings.theme == ThemeChoice::Dimmed {
        section(ui, s.accent);
        ui.row().gap(12.0).open();
        for accent in Accent::ALL {
            let selected = settings.accent == accent;
            let swatch_id = ui.next_id();
            let state = ui.press(swatch_id);
            if state.hovered {
                ui.set_cursor(Cursor::Hand);
            }
            let ring_border = if selected { p.fg } else { Color::NONE };
            let swatch = ui
                .row()
                .size(26.0, 26.0)
                .radius(13.0)
                .border(ring_border, 2.0)
                .pad(3.0)
                .align(Align::Center, Align::Center)
                .sense()
                .focusable()
                .open();
            ui.el().size(16.0, 16.0).radius(8.0).fill(accent.color()).show();
            ui.close();
            let name = s.accent_name(accent);
            ui.tell(&swatch, Role::Button, Some(selected), name);
            ui.tooltip(&swatch, name);
            if swatch.clicked {
                Settings::apply(|st| st.accent = accent);
                ui.rerun();
            }
        }
        ui.close();
    }

    // Files section (3 switches)
    section(ui, s.files_section);
    let mut show_hidden = settings.show_hidden;
    if ui.switch(&mut show_hidden, s.show_hidden).changed {
        Settings::apply(|st| st.show_hidden = show_hidden);
        ui.rerun();
    }
    let mut show_extensions = settings.show_extensions;
    if ui.switch(&mut show_extensions, s.show_extensions).changed {
        Settings::apply(|st| st.show_extensions = show_extensions);
        ui.rerun();
    }
    let mut folder_sizes = settings.folder_sizes;
    if ui.switch(&mut folder_sizes, s.folder_sizes).changed {
        Settings::apply(|st| st.folder_sizes = folder_sizes);
        ui.rerun();
    }

    // Size exclusions: commit ONLY on Enter or Blur (never re-walk folders per keystroke)
    let mut commit_now = false;
    if settings.folder_sizes {
        ui.el()
            .pad((0.0, 4.0, 0.0, 0.0))
            .text(s.size_exclusions, Font::new(12.0), p.muted_fg)
            .show();
        let excl = ui.text_box(&mut app.exclusions, s.size_exclusions);
        let enter_commit = excl.focused && ui.key(Key::Enter, Mods::NONE);
        OVERLAY_STATE.with(|cell| {
            let mut ov = cell.borrow_mut();
            if excl.changed {
                ov.exclusions_dirty = true;
            }
            let blurred = ov.exclusions_was_focused && !excl.focused;
            ov.exclusions_was_focused = excl.focused;
            if (enter_commit || blurred) && ov.exclusions_dirty {
                ov.exclusions_dirty = false;
                commit_now = true;
            }
        });
        ui.el()
            .w(Length::Grow(1.0))
            .text(s.size_exclusions_hint, Font::new(12.0), p.muted_fg)
            .wrap()
            .show();
    } else {
        OVERLAY_STATE.with(|cell| {
            let mut ov = cell.borrow_mut();
            ov.exclusions_was_focused = false;
            ov.exclusions_dirty = false;
        });
    }

    ui.close(); // scroll body

    let closing = backdrop_clicked || close_clicked || ui.key(Key::Escape, Mods::NONE);
    close_modal_dialog(ui);

    if closing {
        let dirty_on_close = OVERLAY_STATE.with(|cell| {
            let mut ov = cell.borrow_mut();
            let dirty = ov.exclusions_dirty;
            ov.exclusions_dirty = false;
            ov.exclusions_was_focused = false;
            ov.settings_was_open = false;
            dirty
        });
        if dirty_on_close && settings.folder_sizes {
            commit_now = true;
        }
        app.settings_open = false;
        ui.rerun();
    }

    if commit_now {
        commit_exclusions(app);
    }
}

// ---------------------------------------------------------------------------
// About Dialog
// ---------------------------------------------------------------------------

/// About dialog overlay (`380px` wide, 64×64 vector SVG logo, version, repo link,
/// settings location, and live update checker with spinning checking button).
pub(super) fn describe_about(app: &mut Browser, ui: &mut Ui) {
    if !app.about_open {
        OVERLAY_STATE.with(|cell| cell.borrow_mut().about_was_open = false);
        return;
    }

    let (serial, just_opened) = OVERLAY_STATE.with(|cell| {
        let mut ov = cell.borrow_mut();
        let opened = !ov.about_was_open;
        if opened {
            ov.about_was_open = true;
            ov.about_serial = ov.about_serial.wrapping_add(1);
        }
        (ov.about_serial, opened)
    });
    if just_opened {
        ui.set_focus(0);
    }

    let p = app.palette;
    let s = i18n::strings();

    let (backdrop_clicked, close_clicked) = open_modal_dialog(
        &mut app.icons,
        ui,
        p,
        DialogSpec {
            title: s.about,
            dismiss_label: s.dismiss,
            width: 380.0,
            top_fraction: 0.12,
            anim_tag: "about-dlg",
            anim_serial: serial,
        },
    );

    ui.column()
        .w(Length::Grow(1.0))
        .gap(4.0)
        .pad((0.0, 4.0, 0.0, 8.0))
        .align(Align::Start, Align::Center)
        .open();

    // 64×64 full-color vector logo (`mb(8.0)`)
    ui.el().pad((0.0, 0.0, 0.0, 8.0)).open();
    app.icons.draw_logo(ui, 64.0);
    ui.close();

    // Title & version
    ui.text("FileManager", Font::new(18.0).bold(), p.fg);
    ui.text(&(s.version)(VERSION), Font::new(14.0), p.muted_fg);

    // Description
    ui.el()
        .w(Length::Grow(1.0))
        .text(s.about_description, Font::new(12.0), p.muted_fg)
        .text_align(Align::Center)
        .wrap()
        .show();

    // Repo link (12px p.link, underline on hover, Cursor::Hand)
    let repo = REPO_URL.trim_start_matches("https://");
    let link_id = ui.next_id();
    let link_state = ui.press(link_id);
    if link_state.hovered {
        ui.set_cursor(Cursor::Hand);
    }
    let link_font = if link_state.hovered || link_state.focused {
        Font::new(12.0).underlined()
    } else {
        Font::new(12.0)
    };
    let link_resp = ui.el().text(repo, link_font, p.link).radius(2.0).sense().focusable().show();
    ui.tell(&link_resp, Role::Link, None, repo);
    if link_resp.clicked {
        shell::open(Path::new(REPO_URL));
    }

    // Settings location (`pt(8.0)`, centered)
    if let Some(location) = Location::get() {
        let path = location.path.display().to_string();
        let line = match location.mode {
            Mode::User => (s.settings_user)(&path),
            Mode::Portable => (s.settings_portable)(&path),
            Mode::PortableReadOnly => (s.settings_portable_read_only)(&path),
        };
        ui.el()
            .w(Length::Grow(1.0))
            .pad((0.0, 8.0, 0.0, 0.0))
            .text(&line, Font::new(12.0), p.muted_fg)
            .text_align(Align::Center)
            .wrap()
            .show();
    }

    // Update block (`pt(12.0)`)
    ui.column()
        .w(Length::Grow(1.0))
        .pad((0.0, 12.0, 0.0, 0.0))
        .gap(8.0)
        .align(Align::Start, Align::Center)
        .open();
    match update::status() {
        UpdateStatus::Idle => {
            if outline_button(ui, p, s.check_updates, false, Role::Button).clicked {
                update::check();
                ui.rerun();
            }
        }
        UpdateStatus::Checking => {
            // Button stays rendered (disabled) with animated spinner + `s.checking`.
            let btn = ui
                .row()
                .h(Length::Px(28.0))
                .pad((12.0, 0.0))
                .gap(6.0)
                .border(p.border, 1.0)
                .radius(6.0)
                .opacity(0.65)
                .align(Align::Center, Align::Center)
                .open();
            ui.spinner();
            ui.text(s.checking, Font::new(13.0), p.muted_fg);
            ui.close();
            ui.tell(&btn, Role::Button, None, s.checking);
            ui.wake_after(Duration::from_millis(100));
        }
        UpdateStatus::UpToDate => {
            ui.text(s.up_to_date, Font::new(13.0), p.muted_fg);
            if outline_button(ui, p, s.check_updates, false, Role::Button).clicked {
                update::check();
                ui.rerun();
            }
        }
        UpdateStatus::Failed => {
            ui.text(s.update_failed, Font::new(13.0), p.danger);
            if outline_button(ui, p, s.check_updates, false, Role::Button).clicked {
                update::check();
                ui.rerun();
            }
        }
        UpdateStatus::Available { version, url } => {
            ui.text(&(s.update_available)(&version), Font::new(13.0), p.fg);
            if solid_button(ui, p.primary, p.primary_fg, s.open_release).clicked {
                shell::open(Path::new(&url));
            }
        }
    }
    ui.close(); // update block

    ui.close(); // centered column

    let closing = backdrop_clicked || close_clicked || ui.key(Key::Escape, Mods::NONE);
    close_modal_dialog(ui);

    if closing {
        OVERLAY_STATE.with(|cell| cell.borrow_mut().about_was_open = false);
        app.about_open = false;
        ui.rerun();
    }
}

// ---------------------------------------------------------------------------
// Confirmation Dialogs (Purge / Name taken)
// ---------------------------------------------------------------------------

/// Purge confirmation and Name-taken confirmation modal dialogs.
pub(super) fn describe_dialogs(app: &mut Browser, ui: &mut Ui) {
    let p = app.palette;
    let s = i18n::strings();

    if let Some(paths) = app.purge.clone() {
        let (serial, just_opened) = OVERLAY_STATE.with(|cell| {
            let mut ov = cell.borrow_mut();
            let opened = !ov.purge_was_open;
            if opened {
                ov.purge_was_open = true;
                ov.purge_serial = ov.purge_serial.wrapping_add(1);
            }
            (ov.purge_serial, opened)
        });
        if just_opened {
            ui.set_focus(0);
        }

        let (backdrop_clicked, close_clicked) = open_modal_dialog(
            &mut app.icons,
            ui,
            p,
            DialogSpec {
                title: s.purge_title,
                dismiss_label: s.dismiss,
                width: 420.0,
                top_fraction: 0.16,
                anim_tag: "purge-dlg",
                anim_serial: serial,
            },
        );

        ui.el()
            .w(Length::Grow(1.0))
            .pad((0.0, 4.0, 0.0, 8.0))
            .text(&(s.purge_message)(paths.len()), Font::new(14.0), p.fg)
            .wrap()
            .show();

        ui.row()
            .w(Length::Grow(1.0))
            .gap(8.0)
            .align(Align::End, Align::Center)
            .open();
        let cancel_btn = outline_button(ui, p, s.cancel, false, Role::Button).clicked;
        let confirm_btn = solid_button(ui, p.danger, p.danger_fg, s.delete_permanently).clicked;
        ui.close();

        let escape = ui.key(Key::Escape, Mods::NONE);
        let enter = ui.key(Key::Enter, Mods::NONE);
        close_modal_dialog(ui);

        if confirm_btn || enter {
            let row = app.here().selection.iter().next().unwrap_or(0);
            app.purge = None;
            OVERLAY_STATE.with(|cell| cell.borrow_mut().purge_was_open = false);
            app.start_op(FileOp::Purge { paths }, Reselect::Row(row), None);
            ui.rerun();
        } else if cancel_btn || close_clicked || backdrop_clicked || escape {
            app.purge = None;
            OVERLAY_STATE.with(|cell| cell.borrow_mut().purge_was_open = false);
            ui.rerun();
        }
    } else {
        OVERLAY_STATE.with(|cell| cell.borrow_mut().purge_was_open = false);
    }

    if let Some(taken) = app.here().taken.as_ref() {
        let name = taken.name.clone();
        let free = taken.free.clone();
        let (serial, just_opened) = OVERLAY_STATE.with(|cell| {
            let mut ov = cell.borrow_mut();
            let opened = !ov.taken_was_open;
            if opened {
                ov.taken_was_open = true;
                ov.taken_serial = ov.taken_serial.wrapping_add(1);
            }
            (ov.taken_serial, opened)
        });
        if just_opened {
            ui.set_focus(0);
        }

        let (backdrop_clicked, close_clicked) = open_modal_dialog(
            &mut app.icons,
            ui,
            p,
            DialogSpec {
                title: s.name_taken_title,
                dismiss_label: s.dismiss,
                width: 420.0,
                top_fraction: 0.16,
                anim_tag: "taken-dlg",
                anim_serial: serial,
            },
        );

        ui.el()
            .w(Length::Grow(1.0))
            .pad((0.0, 4.0, 0.0, 8.0))
            .text(&(s.name_taken_message)(&name, &free), Font::new(14.0), p.fg)
            .wrap()
            .show();

        ui.row()
            .w(Length::Grow(1.0))
            .gap(8.0)
            .align(Align::End, Align::Center)
            .open();
        let cancel_btn = outline_button(ui, p, s.cancel, false, Role::Button).clicked;
        let keep_btn = solid_button(ui, p.primary, p.primary_fg, s.rename).clicked;
        ui.close();

        let escape = ui.key(Key::Escape, Mods::NONE);
        let enter = ui.key(Key::Enter, Mods::NONE);
        close_modal_dialog(ui);

        if keep_btn || enter {
            let Taken { path, free, .. } = app.here_mut().taken.take().unwrap();
            OVERLAY_STATE.with(|cell| cell.borrow_mut().taken_was_open = false);
            let dest = path.parent().map(|dir| dir.join(&free)).into_iter().collect();
            app.start_op(FileOp::Rename { path, name: free }, Reselect::Paths(dest), None);
            ui.rerun();
        } else if cancel_btn || close_clicked || backdrop_clicked || escape {
            app.here_mut().taken = None;
            OVERLAY_STATE.with(|cell| cell.borrow_mut().taken_was_open = false);
            ui.rerun();
        }
    } else {
        OVERLAY_STATE.with(|cell| cell.borrow_mut().taken_was_open = false);
    }
}

// ---------------------------------------------------------------------------
// Animated Bottom-Center Snackbar
// ---------------------------------------------------------------------------

/// Floating bottom-center snackbar offering to keep a sorting or view for the current folder.
/// Uses deterministic `ui.animate` (220ms slide-up + fade) and never reads `Instant::now()`.
pub(super) fn describe_snackbar(app: &mut Browser, ui: &mut Ui) {
    let Some(bar) = app.snackbar.clone() else {
        return;
    };
    let p = app.palette;
    let s = i18n::strings();
    let (title, hint) = match bar.pref {
        KeepPref::Sort => (s.sort_tip, s.sort_tip_hint),
        KeepPref::View => (s.view_tip, s.view_tip_hint),
    };

    let bar_key = hash_key(("snackbar-in", bar.pref as u8, &bar.folder, bar.shown_at));
    let t = animate_01(ui, ui.id(("snackbar-in", bar_key)), bar_key, SNACKBAR_OPEN_ANIM);
    let eased = ease_out_quint(t);
    let slide_y = 12.0 * (1.0 - eased);
    let alpha = 0.05 + 0.95 * eased;

    ui.pin(Align::Center, Align::End);
    ui.column().pad((12.0, 0.0, 12.0, 42.0)).open();
    ui.row()
        .max(620.0, f32::INFINITY)
        .pad((12.0, 10.0))
        .gap(10.0)
        .fill(p.popover)
        .border(p.border, 1.0)
        .radius(8.0)
        .shadow(16.0)
        .offset(0.0, slide_y)
        .opacity(alpha)
        .align(Align::Start, Align::Center)
        .sense()
        .open();

    app.icons.draw(ui, AppIcon::Pin, 16.0, p.primary);

    ui.column().w(Length::Grow(1.0)).shrink(1).gap(2.0).open();
    ui.text(title, Font::new(13.5).bold(), p.popover_fg);
    ui.text(hint, Font::new(12.0), p.muted_fg);
    ui.close();

    if solid_button(ui, p.primary, p.primary_fg, s.keep).clicked {
        app.keep_pref(bar.pref);
        ui.rerun();
    }
    if ghost_close_button(&mut app.icons, ui, p, s.dismiss).clicked {
        app.dismiss_snackbar();
        ui.rerun();
    }

    ui.close(); // card
    ui.close(); // wrapper + pin layer
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;
    use taut::testing::Trial;

    use crate::taut_ui::Snackbar;

    fn temp_dir(tag: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!("fm-overlays-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("sub")).unwrap();
        std::fs::write(root.join("a.txt"), b"hello").unwrap();
        root
    }

    #[test]
    fn shown_indices_deduplicates_leading_trailing_and_consecutive_separators() {
        let item = || MenuItemSpec::from(MenuEntrySpec::new("x"));
        let list = vec![
            MenuItemSpec::Separator,
            MenuItemSpec::Separator,
            item(),
            MenuItemSpec::Separator,
            MenuItemSpec::Separator,
            item(),
            MenuItemSpec::Separator,
        ];
        assert_eq!(shown_indices(&list), vec![2, 3, 5]);
        assert!(shown_indices(&[MenuItemSpec::Separator, MenuItemSpec::Separator]).is_empty());
    }

    #[test]
    fn selection_popup_flips_toolbar_to_bottom_when_flipped_up() {
        let root = temp_dir("flip");
        let mut app = Browser::new(root.clone());
        app.here_mut().selection.add(0..1);

        let down = build_popup_items(&app, &PopupMenuKind::Selection, false);
        let down_shown = shown_indices(&down);
        assert!(matches!(down[down_shown[0]], MenuItemSpec::Toolbar(_)));
        assert!(!matches!(down[*down_shown.last().unwrap()], MenuItemSpec::Toolbar(_)));

        let up = build_popup_items(&app, &PopupMenuKind::Selection, true);
        let up_shown = shown_indices(&up);
        assert!(!matches!(up[up_shown[0]], MenuItemSpec::Toolbar(_)));
        assert!(matches!(up[*up_shown.last().unwrap()], MenuItemSpec::Toolbar(_)));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn popup_menu_keyboard_nav_and_submenu_work() {
        let root = temp_dir("kbd");
        let mut app = Browser::new(root.clone());
        app.open_popup_menu(PopupMenuKind::Background, root.clone(), Vec::new());

        let mut trial = Trial::new(app, |app, ui| {
            let _ = describe_popup_menu(app, ui, false);
        });
        trial.resize(700.0, 500.0, 1.0);

        // Down highlights first entry ("View" submenu), Right opens it, Escape closes submenu only.
        trial.key("Down");
        trial.key("Right");
        assert!(trial.app.popup_menu.as_ref().and_then(|p| p.open_submenu).is_some());
        assert!(trial.has(Role::MenuItem, "Details"), "{}", trial.dump());

        trial.key("Escape");
        assert!(trial.app.popup_menu.is_some(), "Escape from submenu should keep root menu open");
        assert!(trial.app.popup_menu.as_ref().and_then(|p| p.open_submenu).is_none());

        trial.key("Escape");
        assert!(trial.app.popup_menu.is_none(), "second Escape should close root menu");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn snackbar_keep_and_dismiss_are_deterministic_in_trial() {
        let root = temp_dir("snack");
        let mut app = Browser::new(root.clone());
        let now = Instant::now();
        app.snackbar = Some(Snackbar {
            pref: KeepPref::View,
            folder: root.clone(),
            shown_at: now,
            expires_at: now + Duration::from_secs(15),
        });

        let mut trial = Trial::new(app, |app, ui| {
            describe_snackbar(app, ui);
        });
        trial.resize(800.0, 500.0, 1.0);
        trial.wait(Duration::from_millis(250));
        assert!(trial.has(Role::Button, "Keep"), "{}", trial.dump());
        trial.press(Role::Button, "Dismiss");
        assert!(trial.app.snackbar.is_none());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn settings_exclusions_commits_only_on_enter_or_blur_not_keystroke() {
        let _settings = crate::taut_ui::tests::lock_settings();
        let root = temp_dir("excl");
        let mut app = Browser::new(root.clone());
        app.settings.folder_sizes = true;
        app.open_settings();

        let mut trial = Trial::new(app, |app, ui| {
            describe_settings(app, ui);
        });
        trial.resize(900.0, 700.0, 1.0);
        trial.wait(Duration::from_millis(200));

        // Typing into exclusions box marks dirty but must NOT commit on every keystroke.
        trial.fill("Folders left out (names, comma separated)", "fm_excl_a, fm_excl_b");
        assert!(OVERLAY_STATE.with(|c| c.borrow().exclusions_dirty));
        assert!(!Settings::current().size_exclusions.iter().any(|s| s == "fm_excl_a"));

        // Pressing Enter commits exclusions and clears the dirty flag.
        trial.key("Enter");
        assert!(!OVERLAY_STATE.with(|c| c.borrow().exclusions_dirty));
        assert!(Settings::current().size_exclusions.iter().any(|s| s == "fm_excl_a"));

        // Clean up our test tokens without clobbering other settings.
        Settings::apply(|st| st.size_exclusions.retain(|s| s != "fm_excl_a" && s != "fm_excl_b"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn all_popup_menu_kinds_and_dialogs_render_cleanly() {
        let root = temp_dir("kinds");
        let mut app = Browser::new(root.clone());
        app.here_mut().selection.add(0..1);

        for kind in [
            PopupMenuKind::Selection,
            PopupMenuKind::Background,
            PopupMenuKind::Sidebar { path: root.clone(), favorite: true },
            PopupMenuKind::Bin { sidebar: true, selected: false },
            PopupMenuKind::Bin { sidebar: false, selected: true },
            PopupMenuKind::Bin { sidebar: false, selected: false },
            PopupMenuKind::HeaderSort,
            PopupMenuKind::ViewKeep,
            PopupMenuKind::CoverFlow,
        ] {
            let items = build_popup_items(&app, &kind, false);
            assert!(!shown_indices(&items).is_empty(), "empty menu for {kind:?}");
        }

        // Purge dialog renders with danger button and cancels on Escape.
        app.purge = Some(vec![root.join("a.txt")]);
        let mut trial = Trial::new(app, |app, ui| {
            describe_dialogs(app, ui);
            describe_about(app, ui);
        });
        trial.resize(800.0, 600.0, 1.0);
        trial.wait(Duration::from_millis(200));
        assert!(trial.has(Role::Dialog, "Delete permanently?"), "{}", trial.dump());
        assert!(trial.has(Role::Button, "Delete permanently"), "{}", trial.dump());
        assert!(trial.has(Role::Button, "Cancel"), "{}", trial.dump());
        trial.key("Escape");
        assert!(trial.app.purge.is_none());

        // About dialog renders vector logo, version, repo link, and closes on ×.
        trial.app.about_open = true;
        trial.run();
        trial.wait(Duration::from_millis(200));
        assert!(trial.has(Role::Dialog, "About"), "{}", trial.dump());
        assert!(trial.dump().contains(&(i18n::strings().version)(VERSION)), "{}", trial.dump());
        assert!(trial.has(Role::Link, REPO_URL.trim_start_matches("https://")), "{}", trial.dump());
        trial.press(Role::Button, "Dismiss");
        assert!(!trial.app.about_open);

        let _ = std::fs::remove_dir_all(&root);
    }
}
