//! File views (details/tree table, multi-column list & virtualized icon grids, rubber-band
//! marquee selection, Cover Flow), preview pane, and status bar with custom view mode popover.

use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use taut::geom::pt;
use taut::{Align, Color, Cursor, Flow, Font, Key, Length, Mods, Picture, Role, Selection, Ui};

use crate::assets::AppIcon;
use crate::dnd::SpotKey;
use crate::file_ops::CutFiles;
use crate::fs::{self, Entry, Sort, SortKey};
use crate::i18n;
use crate::icons::{self, IconSize};
use crate::settings::Settings;
use crate::shell;
use crate::shell_images::Bitmap;
use crate::taut_flow::{self, CoverRef};
use crate::view_mode::ViewMode;

use super::overlays::offer_menu;
use super::{
    Browser, DEFAULT_COL_WIDTHS, FlowDrag, GRID_GAP, GRID_PAD, KeepPref, MarqueeState, MenuKind, PREVIEW_WIDTH,
    PopupMenuKind, STATUS_BAR_HEIGHT, drop_over, picture_of, step_selection, tile_of, type_label, zone_of,
};

const HEADER_HEIGHT: f32 = 28.0;
const ROW_HEIGHT: f32 = 28.0;
const RESIZE_GRIP_W: f32 = 5.0;
const TREE_INDENT: f32 = 18.0;
const WHEEL_ZOOM_STEP_PX: f32 = 60.0;
const FLOW_WHEEL_STEP_PX: f32 = 40.0;
const MARQUEE_THRESHOLD: f32 = 4.0;
const TABLE_COLUMNS: [SortKey; 4] = [SortKey::Name, SortKey::Type, SortKey::Modified, SortKey::Size];
const MIN_COL_WIDTHS: [f32; 4] = [120.0, 48.0, 60.0, 48.0];
const DATE_CACHE_LIMIT: usize = 512;

thread_local! {
    static DATE_CACHE: RefCell<HashMap<u64, Arc<str>>> = RefCell::new(HashMap::with_capacity(64));
    static EMPTY_DATE: Arc<str> = Arc::from("");
}

/// Formats `SystemTime` as `"%d/%m/%Y %H:%M"` with a bounded thread-local cache keyed by
/// unix minute (matching minute-resolution output), avoiding Win32 timezone syscalls and
/// heap allocations on every visible row per hover/scroll frame.
fn format_date_cached(time: Option<SystemTime>) -> Arc<str> {
    let Some(t) = time else {
        return EMPTY_DATE.with(Arc::clone);
    };
    let Ok(dur) = t.duration_since(UNIX_EPOCH) else {
        return Arc::from(fs::format_time(Some(t)));
    };
    let minute = dur.as_secs() / 60;
    DATE_CACHE.with(|cache| {
        let mut map = cache.borrow_mut();
        if let Some(cached) = map.get(&minute) {
            return Arc::clone(cached);
        }
        if map.len() >= DATE_CACHE_LIMIT {
            map.clear();
        }
        let formatted: Arc<str> = Arc::from(fs::format_time(Some(t)));
        map.insert(minute, Arc::clone(&formatted));
        formatted
    })
}

pub(super) struct FileViewOut {
    pub(super) opened: Option<usize>,
    pub(super) open_many: bool,
    pub(super) rename_commit: Option<bool>,
}

/// Fitted image resolution for tiles, preview pane, and Cover Flow.
enum EntryImage {
    /// Ready bitmap fitted with `ObjectFit::Contain` to `(w, h)`.
    Picture(Picture, f32, f32),
    /// Thumbnail is currently loading in the background: stay blank to avoid icon->thumb flash.
    Loading,
    /// Native icon is not ready yet: render crisp Lucide fallback.
    FallbackIcon,
}

/// Zero-clone bitmap lookup result before uploading to `PictureCache`.
enum RawEntryImage {
    Bitmap(Arc<Bitmap>, f32, f32),
    Loading,
    FallbackIcon,
}

fn fit_contain(src_w: u32, src_h: u32, box_w: f32, box_h: f32) -> (f32, f32) {
    let (sw, sh) = (src_w.max(1) as f32, src_h.max(1) as f32);
    let scale = (box_w / sw).min(box_h / sh);
    ((sw * scale).round().max(1.0), (sh * scale).round().max(1.0))
}

fn lookup_entry_image(entry: &Entry, icon_size: IconSize, thumb_px: u32, max_box: f32) -> RawEntryImage {
    if thumb_px > 0 {
        match icons::thumbnail_bitmap(entry, thumb_px) {
            Some(Some(bmp)) => {
                let (dw, dh) = fit_contain(bmp.width, bmp.height, max_box, max_box);
                return RawEntryImage::Bitmap(bmp, dw, dh);
            }
            None => return RawEntryImage::Loading,
            Some(None) => {}
        }
    }
    match icons::icon_bitmap(entry, icon_size) {
        Some(bmp) => {
            let (dw, dh) = fit_contain(bmp.width, bmp.height, max_box, max_box);
            RawEntryImage::Bitmap(bmp, dw, dh)
        }
        None => RawEntryImage::FallbackIcon,
    }
}

fn materialize_entry_image(app: &mut Browser, ui: &mut Ui, raw: RawEntryImage) -> EntryImage {
    match raw {
        RawEntryImage::Bitmap(bmp, dw, dh) => EntryImage::Picture(picture_of(app, ui, &bmp), dw, dh),
        RawEntryImage::Loading => EntryImage::Loading,
        RawEntryImage::FallbackIcon => EntryImage::FallbackIcon,
    }
}

fn resolve_entry_image(
    app: &mut Browser,
    ui: &mut Ui,
    entry: &Entry,
    icon_size: IconSize,
    thumb_px: u32,
    max_box: f32,
) -> EntryImage {
    let raw = lookup_entry_image(entry, icon_size, thumb_px, max_box);
    materialize_entry_image(app, ui, raw)
}

fn zoom_file_view(app: &mut Browser, ui: &mut Ui, of: &taut::Response) {
    if let Some(zoom) = ui.zoom(of) {
        // Convert taut zoom factor (1.25^notches) into touchpad pixel equivalent (60px / step).
        let notches = zoom.factor.max(0.01).ln() / 1.25_f32.ln();
        app.here_mut().wheel_zoom_accum += notches * WHEEL_ZOOM_STEP_PX;
        let step = (app.here().wheel_zoom_accum / WHEEL_ZOOM_STEP_PX).trunc() as i32;
        if step != 0 {
            app.here_mut().wheel_zoom_accum -= step as f32 * WHEEL_ZOOM_STEP_PX;
            app.set_view(app.here().view().step(step));
            ui.rerun();
        }
    }
}

fn column_title(key: SortKey, bin: bool, s: &'static i18n::Strings) -> &'static str {
    match key {
        SortKey::Name => s.col_name,
        SortKey::Type if bin => s.col_origin,
        SortKey::Type => s.col_type,
        SortKey::Modified if bin => s.col_deleted,
        SortKey::Modified => s.col_modified,
        SortKey::Size => s.col_size,
    }
}

fn view_mode_icon(mode: ViewMode) -> AppIcon {
    match mode {
        ViewMode::Details => AppIcon::Sheet,
        ViewMode::Tree => AppIcon::ListTree,
        ViewMode::List => AppIcon::List,
        ViewMode::CoverFlow => AppIcon::GalleryHorizontal,
        _ => AppIcon::Image,
    }
}

/// Syncs `tab.cursor` and `tab.table.focused_cell` so `F2` rename and Enter work consistently.
fn set_cursor(app: &mut Browser, row: Option<usize>) {
    let tab = app.here_mut();
    tab.cursor = row;
    tab.table.focused_cell = row.map(|r| [r, 0]);
}

/// Renders the active file view (Cover Flow + Table, Details/Tree Table, or List/Icons Grid)
/// with full-view drop overlay and Ctrl+wheel zoom.
pub(super) fn describe_file_view(app: &mut Browser, ui: &mut Ui, cut: Option<&CutFiles>) -> FileViewOut {
    let p = app.palette;

    let stack = ui.el().flow(Flow::Stack).grow().open();
    let files = ui.column().grow().sense().open();
    let flow_scroll = if app.here().view() == ViewMode::CoverFlow {
        describe_flow(app, ui)
    } else {
        None
    };
    let renaming = app.rename().as_ref().map(|r| r.path.clone());
    let out = if app.here().view().is_table() {
        describe_table(app, ui, cut, renaming.as_ref(), flow_scroll)
    } else {
        describe_grid(app, ui, cut, renaming.as_ref())
    };
    zoom_file_view(app, ui, &files);
    ui.close(); // files column

    // Full-view `SpotKey::View` drop highlight over the entire file view area.
    if drop_over(app, &SpotKey::View) {
        ui.el()
            .grow()
            .fill(p.drop_target.with_alpha(0.3))
            .border(p.drag_border, 2.0)
            .show();
    }

    let _ = stack;
    ui.close(); // stack
    out
}

/// Centered empty-state placeholder matching GPUI `table.rs::render_empty`.
fn describe_empty_state(app: &mut Browser, ui: &mut Ui) {
    let t = ui.theme;
    let p = app.palette;
    let s = i18n::strings();
    let bin = app.in_bin();
    let media_filtered = app.here().view() == ViewMode::CoverFlow
        && app.settings.media_filter != fs::MediaFilter::All
        && !app.here().listed.is_empty();

    let (icon, message) = if bin {
        (AppIcon::Trash, Some(s.bin_empty))
    } else if media_filtered {
        (AppIcon::Images, Some(s.no_media))
    } else {
        (AppIcon::Inbox, None)
    };

    let muted = p.muted_fg.with_alpha(0.7);
    ui.column().grow().align(Align::Center, Align::Center).gap(8.0).open();
    app.icons.draw(ui, icon, 32.0, muted);
    if let Some(msg) = message {
        ui.text(msg, t.font, muted);
    }
    ui.close();
}

struct MarqueeViewport {
    scroll: [f32; 2],
    origin_y: f32,
    width: f32,
    height: f32,
}

/// Draws the rubber-band marquee selection rectangle over a scrollable viewport.
fn draw_marquee_overlay(
    marquee: Option<&MarqueeState>,
    view: MarqueeViewport,
    p: crate::theme::Palette,
    ui: &mut Ui,
) {
    let Some(m) = marquee.filter(|m| m.active) else { return };
    let left = (m.start.x.min(m.current.x) - view.scroll[0]).clamp(0.0, view.width.max(0.0));
    let top = (m.start.y.min(m.current.y) - view.scroll[1]).clamp(0.0, view.height.max(0.0));
    let right = (m.start.x.max(m.current.x) - view.scroll[0]).clamp(0.0, view.width.max(0.0));
    let bottom = (m.start.y.max(m.current.y) - view.scroll[1]).clamp(0.0, view.height.max(0.0));
    let (w, h) = (right - left, bottom - top);
    if w > 0.5 && h > 0.5 {
        ui.el()
            .offset(left, view.origin_y + top)
            .size(w, h)
            .fill(p.primary.with_alpha(0.15))
            .border(p.primary.with_alpha(0.7), 1.0)
            .show();
    }
}

/// Details / Tree / Cover Flow bottom details table with 1:1 GPUI column order
/// `[Name (380), Type (110), Modified (150), Size (110, right-aligned)]`, custom header with
/// pin indicator & right-click menu, column resize dividers, alternating rows, hidden/cut
/// opacity, folder sizes, marquee selection, empty states, and zero-clone row rendering.
fn describe_table(
    app: &mut Browser,
    ui: &mut Ui,
    cut: Option<&CutFiles>,
    renaming: Option<&PathBuf>,
    flow_scroll: Option<usize>,
) -> FileViewOut {
    let t = ui.theme;
    let p = app.palette;
    let s = i18n::strings();
    let show_extensions = app.settings.show_extensions;
    let show_folder_sizes = app.settings.folder_sizes;
    let bin = app.in_bin();
    let tree = app.here().view() == ViewMode::Tree;
    let rows = app.row_count();

    let table_stack = ui.el().flow(Flow::Stack).grow().clip().open();
    let table_box = ui.column().grow().fill(p.bg).sense().open();
    ui.tell(&table_box, Role::Table, None, "");

    // `body` is a direct child of `table_box`, so this id matches `body.id` for horizontal scroll sync.
    let body_probe_id = ui.id("table-body");
    let body_probe = ui.interact(body_probe_id);
    let body_scroll_prev = ui.scroll_state(&body_probe).offset;

    // --- Custom Header Row ---
    let col_widths = app.here().col_widths;
    let total_w: f32 = col_widths.iter().sum::<f32>() + RESIZE_GRIP_W * 4.0;

    ui.row()
        .w(Length::Grow(1.0))
        .h(Length::Px(HEADER_HEIGHT))
        .fill(p.bg)
        .border_sides(p.border, (0.0, 0.0, 0.0, 1.0))
        .clip()
        .open();
    ui.row()
        .offset(-body_scroll_prev[0], 0.0)
        .h(Length::Grow(1.0))
        .align(Align::Start, Align::Center)
        .open();

    for (col_ix, key) in TABLE_COLUMNS.into_iter().enumerate() {
        let w = col_widths[col_ix];
        let title = column_title(key, bin, s);
        let sort = app.here().sort;
        let sorted = sort.key == key;
        let kept = sorted && app.is_pref_kept(KeepPref::Sort);
        let is_size = key == SortKey::Size;

        let hdr_id = ui.id(("th", col_ix));
        let hdr = ui.interact(hdr_id);
        if hdr.hovered {
            ui.set_cursor(Cursor::Hand);
        }
        let bg = if hdr.hovered { p.accent_hover } else { Color::NONE };
        let fg = if kept || sorted || hdr.hovered { p.fg } else { p.muted_fg };
        let font = if kept { t.small_font.bold() } else { t.small_font };

        let hdr_resp = ui
            .row()
            .key(("th", col_ix))
            .w(Length::Px(w))
            .h(Length::Grow(1.0))
            .pad((8.0, 0.0))
            .gap(4.0)
            .align(if is_size { Align::End } else { Align::Start }, Align::Center)
            .fill(bg)
            .clip()
            .sense()
            .open();
        ui.tell(&hdr_resp, Role::ColumnHeader, None, title);

        let arrow_icon = if sort.descending { AppIcon::ChevronDown } else { AppIcon::ChevronUp };
        let arrow_color = if kept { p.primary } else { p.muted_fg };

        if is_size {
            if kept {
                app.icons.draw(ui, AppIcon::Pin, 12.0, p.primary);
            }
            if sorted {
                app.icons.draw(ui, arrow_icon, 12.0, arrow_color);
            }
            ui.el().clip().text(title, font, fg).text_align(Align::End).show();
        } else {
            ui.el().clip().text(title, font, fg).show();
            if sorted {
                app.icons.draw(ui, arrow_icon, 12.0, arrow_color);
            }
            if kept {
                app.icons.draw(ui, AppIcon::Pin, 12.0, p.primary);
            }
        }
        ui.close();

        if kept {
            ui.tooltip(&hdr_resp, s.sort_kept);
        }

        if hdr_resp.clicked {
            let descending = if sorted { !sort.descending } else { false };
            app.set_sort(Sort { key, descending });
            ui.rerun();
        }
        if hdr_resp.right_clicked && app.hwnd != 0 {
            app.open_popup_menu(PopupMenuKind::HeaderSort, app.folder().clone(), Vec::new());
            ui.rerun();
        }
        if app.hwnd == 0 && ui.context_menu(&hdr_resp) {
            let sort_kept = app.is_pref_kept(KeepPref::Sort);
            let saved = app.settings.folder(app.folder()).sort.is_some();
            if !sort_kept && ui.menu_item(s.keep_sort).clicked {
                app.keep_pref(KeepPref::Sort);
                ui.rerun();
            }
            if saved && ui.menu_item(s.forget_sort).clicked {
                app.forget_pref(KeepPref::Sort);
                ui.rerun();
            }
            ui.close();
        }

        // Column resize divider
        let grip_id = ui.id(("th-resize", col_ix));
        let grip = ui.interact(grip_id);
        if grip.hovered || grip.pressed {
            ui.set_cursor(Cursor::ResizeX);
        }
        if grip.double_clicked {
            app.here_mut().col_widths[col_ix] = DEFAULT_COL_WIDTHS[col_ix];
            ui.rerun();
        } else if let Some((gone, was)) = ui.drag_delta(&grip, [w, 0.0, 0.0, 0.0]) {
            let next = (was[0] + gone.x).round().max(MIN_COL_WIDTHS[col_ix]);
            if (next - w).abs() >= 0.5 {
                app.here_mut().col_widths[col_ix] = next;
                ui.rerun();
            }
        }
        let line_color = if grip.hovered || grip.pressed { p.drag_border } else { p.border };
        ui.row()
            .key(("th-resize", col_ix))
            .w(Length::Px(RESIZE_GRIP_W))
            .h(Length::Grow(1.0))
            .align(Align::Center, Align::Center)
            .sense()
            .open();
        ui.el().size(1.0, 14.0).fill(line_color).show();
        ui.close();
    }

    ui.close(); // shifted header row
    ui.close(); // clipped header bar

    // --- Scrollable Table Body ---
    let body = ui
        .column()
        .key("table-body")
        .grow()
        .scroll()
        .scroll_x()
        .sense()
        .focusable()
        .open();
    ui.tell(&body, Role::Group, None, "");
    let body_scroll = ui.scroll_state(&body).offset;
    zone_of(app, &body, SpotKey::View, app.folder().clone(), 0);

    // --- Keyboard Navigation & Enter in Table ---
    let mut scroll_target = app.bench.scroll_row.or(flow_scroll);
    if let Some(r) = app.here().rename.as_ref().filter(|r| r.focus)
        && let Some(ix) = app.here().entries_iter().position(|e| e.has_path(&r.path))
    {
        scroll_target = Some(ix);
    }

    let table_focused = body.focused || ui.focus() == body.id;
    let can_nav = renaming.is_none() && !app.dialog_open();
    if table_focused && can_nav && rows > 0 {
        let mods = ui.mods();
        let mut stepped = false;
        if ui.key(Key::Up, mods) {
            app.step_cursor(-1, mods);
            stepped = true;
        } else if ui.key(Key::Down, mods) {
            app.step_cursor(1, mods);
            stepped = true;
        } else if ui.key(Key::PageUp, mods) {
            let page = (body.rect.h / ROW_HEIGHT).floor().max(1.0) as isize;
            app.step_cursor(-page, mods);
            stepped = true;
        } else if ui.key(Key::PageDown, mods) {
            let page = (body.rect.h / ROW_HEIGHT).floor().max(1.0) as isize;
            app.step_cursor(page, mods);
            stepped = true;
        } else if ui.key(Key::Home, mods) {
            let cur = app.here().cursor.unwrap_or(0) as isize;
            app.step_cursor(-cur, mods);
            stepped = true;
        } else if ui.key(Key::End, mods) {
            let cur = app.here().cursor.unwrap_or(0) as isize;
            app.step_cursor(rows as isize - 1 - cur, mods);
            stepped = true;
        }
        if stepped {
            let cur = app.here().cursor;
            set_cursor(app, cur);
            scroll_target = cur;
            ui.rerun();
        }
    }

    let enter = table_focused && can_nav && ui.key(Key::Enter, Mods::NONE);
    let mut open_many = enter && app.selection().len() > 1;
    let mut opened = if enter && !open_many {
        app.selection().iter().next().or(app.here().cursor)
    } else {
        None
    };
    let mut rename_commit = None;
    let mut blur_commit = false;

    if rows == 0 && !app.here().loading {
        describe_empty_state(app, ui);
    } else {
        if let Some(row) = scroll_target {
            ui.scroll_to_row(row);
        }
        let col_w = app.here().col_widths;
        let row_min_w = total_w.max(body.rect.w);

        for row in ui.rows(rows, ROW_HEIGHT) {
            // Borrow `&Entry` in a tight scope — zero `Entry` struct clones, zero PathBuf clones
            // for files, and cached dates / borrowed type labels!
            let row_data = {
                let Some(entry) = app.entry(row) else { continue };
                let is_dir = entry.is_dir;
                let hidden = entry.hidden;
                let is_droppable = is_dir && entry.origin().is_none();
                let is_drop = is_droppable
                    && matches!(&app.drop_hover, Some(SpotKey::Item(hover)) if entry.has_path(hover));
                let is_cut = cut.is_some_and(|c| {
                    if c.paths.len() <= 8 {
                        c.paths.iter().any(|p| entry.has_path(p))
                    } else {
                        c.paths.contains(&entry.path())
                    }
                });
                let is_renaming = renaming.is_some_and(|r| entry.has_path(r));
                let expanded =
                    tree && is_dir && !app.here().children.is_empty() && app.here().children.contains_key(&entry.path());
                let drop_path = is_droppable.then(|| entry.path());
                let name = entry.shown_name(show_extensions);
                let kind: Cow<'static, str> = if let Some(origin) = entry.origin() {
                    Cow::Owned(origin.to_string_lossy().into_owned())
                } else {
                    type_label(entry)
                };
                let modified = format_date_cached(entry.modified());
                let size: Cow<'static, str> = match entry.size_label() {
                    Some(label) => Cow::Owned(label),
                    None if is_dir && show_folder_sizes => Cow::Borrowed("…"),
                    None => Cow::Borrowed(""),
                };
                let icon_bmp = icons::icon_bitmap(entry, IconSize::Small);
                (
                    is_dir,
                    hidden,
                    is_droppable,
                    is_drop,
                    is_cut,
                    is_renaming,
                    expanded,
                    drop_path,
                    name,
                    kind,
                    modified,
                    size,
                    icon_bmp,
                )
            };
            let (
                is_dir,
                hidden,
                is_droppable,
                is_drop,
                is_cut,
                is_renaming,
                expanded,
                drop_path,
                name,
                kind,
                modified,
                size,
                icon_bmp,
            ) = row_data;
            let depth = if tree { app.here().row_depth(row) } else { 0 };
            let selected = app.selection().contains(row);
            let is_cursor = app.here().cursor == Some(row);

            let row_id = ui.id(("tbl-row", row));
            let row_state = ui.interact(row_id);

            let row_bg = if is_drop {
                p.drop_target
            } else if selected {
                p.table_active
            } else if row_state.hovered || row_state.contains_pointer {
                p.accent_hover
            } else if row % 2 == 1 {
                p.table_even
            } else {
                p.bg
            };

            let mut row_el = ui
                .row()
                .key(("tbl-row", row))
                .w(Length::Grow(1.0))
                .min(row_min_w, ROW_HEIGHT)
                .h(Length::Px(ROW_HEIGHT))
                .fill(row_bg)
                .align(Align::Start, Align::Center)
                .sense();

            if is_drop {
                row_el = row_el.border(p.drag_border, 1.0);
            } else if is_cursor {
                row_el = row_el.border(p.table_active_border, 1.0);
            } else {
                row_el = row_el.border_sides(p.table_row_border, (0.0, 0.0, 0.0, 1.0));
            }
            if is_cut {
                row_el = row_el.opacity(0.50);
            } else if hidden {
                row_el = row_el.opacity(0.55);
            }

            let response = row_el.open();
            ui.tell(&response, Role::TableRow, Some(selected), "");

            // Drop zone: ONLY register SpotKey::Item for non-deleted folders.
            if let Some(p) = drop_path {
                zone_of(app, &response, SpotKey::Item(p.clone()), p, 2);
            }

            // Cell 0: Name (with optional tree indent + expander + icon + text/rename editor)
            let name_cell = ui
                .row()
                .w(Length::Px(col_w[0]))
                .h(Length::Grow(1.0))
                .pad((8.0, 0.0))
                .gap(6.0)
                .align(Align::Start, Align::Center)
                .clip()
                .open();
            ui.tell(&name_cell, Role::Cell, None, &name);

            let mut expander_clicked = false;
            if tree {
                if depth > 0 {
                    ui.el().w(Length::Px(depth as f32 * TREE_INDENT)).h(Length::Px(1.0)).show();
                }
                if is_dir {
                    let exp_id = ui.id(("tree-exp", row));
                    let exp_state = ui.press(exp_id);
                    if exp_state.hovered {
                        ui.set_cursor(Cursor::Hand);
                    }
                    let exp = ui
                        .row()
                        .key(("tree-exp", row))
                        .size(16.0, 16.0)
                        .radius(3.0)
                        .fill(if exp_state.hovered { p.accent_bg } else { Color::NONE })
                        .align(Align::Center, Align::Center)
                        .sense()
                        .focusable()
                        .open();
                    app.icons.draw(
                        ui,
                        if expanded { AppIcon::ChevronDown } else { AppIcon::ChevronRight },
                        12.0,
                        p.muted_fg,
                    );
                    ui.close();
                    ui.tell(&exp, Role::Button, Some(expanded), if expanded { "Collapse" } else { "Expand" });
                    ui.tell_separately(&exp);
                    if exp.clicked {
                        expander_clicked = true;
                        if let Some(p) = app.entry(row).map(Entry::path) {
                            app.toggle_folder(p);
                        }
                        ui.rerun();
                    }
                } else {
                    ui.el().w(Length::Px(16.0)).h(Length::Px(1.0)).show();
                }
            }

            match icon_bmp {
                Some(bitmap) => {
                    let picture = picture_of(app, ui, &bitmap);
                    ui.el().picture(picture).size(16.0, 16.0).show();
                }
                None => {
                    app.icons.draw(
                        ui,
                        if is_dir { AppIcon::Folder } else { AppIcon::File },
                        16.0,
                        if is_dir { p.primary } else { p.muted_fg },
                    );
                }
            }

            if is_renaming {
                let rename = app.here_mut().rename.as_mut().unwrap();
                let field = ui.text_box(&mut rename.name, s.col_name);
                if rename.focus {
                    ui.select_text(field.id, [0, rename.stem]);
                    rename.focus = false;
                }
                if field.focused && ui.key(Key::Enter, Mods::NONE) {
                    rename_commit = Some(true);
                }
                if field.focused && ui.key(Key::Escape, Mods::NONE) {
                    rename_commit = Some(false);
                }
                if rename.was_focused && !field.focused && rename_commit.is_none() {
                    blur_commit = true;
                }
                rename.was_focused = field.focused;
            } else {
                ui.el().w(Length::Grow(1.0)).clip().text(&name, t.font, p.fg).show();
            }
            ui.close(); // Name cell

            // Spacer matching header resize grip
            ui.el().w(Length::Px(RESIZE_GRIP_W)).h(Length::Px(1.0)).show();

            // Cell 1: Type / Original location
            let type_cell = ui
                .row()
                .w(Length::Px(col_w[1]))
                .h(Length::Grow(1.0))
                .pad((8.0, 0.0))
                .align(Align::Start, Align::Center)
                .clip()
                .open();
            ui.tell(&type_cell, Role::Cell, None, &kind);
            ui.el().w(Length::Grow(1.0)).clip().text(&kind, t.font, p.muted_fg).show();
            ui.close();

            ui.el().w(Length::Px(RESIZE_GRIP_W)).h(Length::Px(1.0)).show();

            // Cell 2: Modified / Date deleted
            let mod_cell = ui
                .row()
                .w(Length::Px(col_w[2]))
                .h(Length::Grow(1.0))
                .pad((8.0, 0.0))
                .align(Align::Start, Align::Center)
                .clip()
                .open();
            ui.tell(&mod_cell, Role::Cell, None, &modified);
            ui.el().w(Length::Grow(1.0)).clip().text(&modified, t.font, p.muted_fg).show();
            ui.close();

            ui.el().w(Length::Px(RESIZE_GRIP_W)).h(Length::Px(1.0)).show();

            // Cell 3: Size (right-aligned)
            let size_cell = ui
                .row()
                .w(Length::Px(col_w[3]))
                .h(Length::Grow(1.0))
                .pad((8.0, 0.0))
                .align(Align::End, Align::Center)
                .clip()
                .open();
            ui.tell(&size_cell, Role::Cell, None, &size);
            ui.el()
                .w(Length::Grow(1.0))
                .clip()
                .text(&size, t.font, p.muted_fg)
                .text_align(Align::End)
                .show();
            ui.close();

            ui.close(); // row

            // Row interactions (ignored while renaming or when expander was clicked)
            if !expander_clicked && !is_renaming && renaming.is_none() {
                if response.middle_clicked && is_droppable {
                    if let Some(p) = app.entry(row).map(Entry::path) {
                        app.open_tab(p);
                    }
                    ui.rerun();
                }
                if response.pressed {
                    ui.set_focus(body.id);
                    let mods = ui.mods();
                    if !mods.ctrl && !mods.shift && !app.selection().contains(row) {
                        app.here_mut().selection = Selection::default();
                        app.here_mut().selection.add(row..row + 1);
                        set_cursor(app, Some(row));
                        ui.rerun();
                    }
                    if !bin
                        && let Some((gone, _)) = ui.drag_delta(&response, [0.0; 4])
                        && gone.x.abs().max(gone.y.abs()) >= shell::drag_distance()
                    {
                        app.arm_file_drag();
                    }
                }
                if response.clicked {
                    ui.set_focus(body.id);
                    app.here_mut().selection.click(row, ui.mods());
                    set_cursor(app, Some(row));
                    ui.rerun();
                }
                if response.double_clicked {
                    opened = Some(row);
                    open_many = false;
                }
                if response.right_clicked {
                    ui.set_focus(body.id);
                    if !app.selection().contains(row) {
                        app.here_mut().selection = Selection::default();
                        app.here_mut().selection.add(row..row + 1);
                        set_cursor(app, Some(row));
                    }
                }
            }
            offer_menu(app, ui, &response, MenuKind::Items, true);
        }
        ui.close(); // ui.rows
    }

    // Background click, marquee drag & right-click on empty table space
    let mut ended_active_marquee = false;
    if body.pressed && renaming.is_none() {
        if !body.focused {
            ui.set_focus(body.id);
        }
        if let Some(at) = ui.pointer() {
            let content_pt = pt(at.x - body.rect.x + body_scroll[0], at.y - body.rect.y + body_scroll[1]);
            if app.here().marquee.is_none() {
                let mods = ui.mods();
                let keep = mods.ctrl || mods.shift;
                if !keep && !app.selection().is_empty() {
                    app.here_mut().selection = Selection::default();
                    ui.rerun();
                }
                let base = if keep { app.here().selection.clone() } else { Selection::default() };
                app.here_mut().marquee = Some(MarqueeState {
                    start: content_pt,
                    current: content_pt,
                    base,
                    active: false,
                });
            }
            if let Some(m) = app.here_mut().marquee.as_mut() {
                m.current = content_pt;
                let dist = (m.current.x - m.start.x).abs().max((m.current.y - m.start.y).abs());
                if dist >= MARQUEE_THRESHOLD {
                    m.active = true;
                }
                if m.active {
                    let top = m.start.y.min(m.current.y);
                    let bottom = m.start.y.max(m.current.y);
                    let base = m.base.clone();
                    let mut next_sel = base;
                    let mut last_hit = None;
                    if rows > 0 && bottom >= 0.0 {
                        let first = (top.max(0.0) / ROW_HEIGHT) as usize;
                        let last = ((bottom / ROW_HEIGHT) as usize).min(rows - 1);
                        if first <= last {
                            next_sel.add(first..last + 1);
                            last_hit = Some(last);
                        }
                    }
                    if app.here().selection != next_sel {
                        app.here_mut().selection = next_sel;
                        if let Some(c) = last_hit {
                            set_cursor(app, Some(c));
                        }
                        ui.rerun();
                    }
                }
            }
        }
    } else if let Some(m) = app.here_mut().marquee.take() {
        ended_active_marquee = m.active;
        ui.rerun();
    }
    ui.edge_auto_scroll(&body, app.here().marquee.is_some());

    if body.clicked && !ended_active_marquee && renaming.is_none() && !ui.mods().ctrl && !ui.mods().shift {
        if !body.focused {
            ui.set_focus(body.id);
        }
        if !app.selection().is_empty() {
            app.here_mut().selection = Selection::default();
            ui.rerun();
        }
    }
    if body.right_clicked {
        ui.set_focus(body.id);
        app.here_mut().selection = Selection::default();
    }
    offer_menu(app, ui, &body, MenuKind::Background, true);
    zoom_file_view(app, ui, &body);

    ui.close(); // body scroll column
    ui.close(); // table_box

    // Marquee selection overlay drawn over the table body (below the header)
    draw_marquee_overlay(
        app.here().marquee.as_ref(),
        MarqueeViewport {
            scroll: body_scroll,
            origin_y: HEADER_HEIGHT,
            width: body.rect.w,
            height: body.rect.h,
        },
        p,
        ui,
    );

    let _ = table_stack;
    ui.close(); // table_stack

    // Blur commit dismisses cleanly on invalid name (never stuck open).
    if blur_commit && rename_commit.is_none() {
        app.commit_rename(false);
        ui.rerun();
    }

    FileViewOut { opened, open_many, rename_commit }
}

/// Multi-column List (`260×28`) and virtualized M/L/XL Icon Grids with `ObjectFit::Contain`
/// thumbnails, blank-while-loading (no flash), marquee selection, and full-viewport background.
fn describe_grid(
    app: &mut Browser,
    ui: &mut Ui,
    cut: Option<&CutFiles>,
    renaming: Option<&PathBuf>,
) -> FileViewOut {
    let t = ui.theme;
    let p = app.palette;
    let s = i18n::strings();
    let show_extensions = app.settings.show_extensions;
    let bin = app.in_bin();
    let tile = tile_of(app.here().view());
    let count = app.row_count();

    let grid_stack = ui.el().flow(Flow::Stack).grow().fill(p.bg).clip().open();
    let grid = ui
        .column()
        .key("grid-viewport")
        .grow()
        .scroll()
        .pad((GRID_PAD, GRID_PAD * 0.5))
        .sense()
        .focusable()
        .open();
    ui.tell(&grid, Role::Group, None, "");
    let grid_scroll = ui.scroll_state(&grid).offset;
    zone_of(app, &grid, SpotKey::View, app.folder().clone(), 0);

    let avail_w = ui.available_size().w.max(tile.w);
    let columns = (((avail_w + GRID_GAP) / (tile.w + GRID_GAP)).floor().max(1.0)) as usize;
    app.grid_columns = columns;
    app.grid_row_h = tile.h + GRID_GAP;

    let mut scroll_line = None;
    if let Some(r) = app.here().rename.as_ref().filter(|r| r.focus)
        && let Some(ix) = app.here().entries_iter().position(|e| e.has_path(&r.path))
    {
        scroll_line = Some(ix / columns);
    }

    let grid_focused = grid.focused || ui.focus() == grid.id;
    let can_nav = renaming.is_none() && !app.dialog_open();
    let enter = grid_focused && can_nav && ui.key(Key::Enter, Mods::NONE);
    let mut open_many = enter && app.selection().len() > 1;
    let mut opened = if enter && !open_many {
        app.selection().iter().next().or(app.here().cursor)
    } else {
        None
    };
    let mut rename_commit = None;
    let mut blur_commit = false;

    if count == 0 && !app.here().loading {
        describe_empty_state(app, ui);
    } else {
        if let Some(y) = app.bench.scroll_y {
            ui.scroll_to(&grid, [f32::NAN, y]);
        } else if let Some(line) = scroll_line {
            ui.scroll_to_row(line);
        }

        let lines = count.div_ceil(columns).max(1);
        for line in ui.rows(lines, tile.h + GRID_GAP) {
            ui.row().w(Length::Grow(1.0)).gap(GRID_GAP).align(Align::Start, Align::Start).open();
            let start = line * columns;
            for ix in start..(start + columns).min(count) {
                let tile_data = {
                    let Some(entry) = app.entry(ix) else { continue };
                    let is_dir = entry.is_dir;
                    let hidden = entry.hidden;
                    let is_droppable = is_dir && entry.origin().is_none();
                    let is_drop = is_droppable
                        && matches!(&app.drop_hover, Some(SpotKey::Item(hover)) if entry.has_path(hover));
                    let is_cut = cut.is_some_and(|c| {
                        if c.paths.len() <= 8 {
                            c.paths.iter().any(|p| entry.has_path(p))
                        } else {
                            c.paths.contains(&entry.path())
                        }
                    });
                    let is_renaming = renaming.is_some_and(|r| entry.has_path(r));
                    let drop_path = is_droppable.then(|| entry.path());
                    let name = entry.shown_name(show_extensions);
                    let raw_img = if tile.horizontal {
                        match icons::icon_bitmap(entry, tile.icon) {
                            Some(bmp) => RawEntryImage::Bitmap(bmp, tile.image, tile.image),
                            None => RawEntryImage::FallbackIcon,
                        }
                    } else {
                        lookup_entry_image(entry, tile.icon, tile.thumb, tile.image)
                    };
                    (is_dir, hidden, is_droppable, is_drop, is_cut, is_renaming, drop_path, name, raw_img)
                };
                let (is_dir, hidden, is_droppable, is_drop, is_cut, is_renaming, drop_path, name, raw_img) = tile_data;
                let selected = app.selection().contains(ix);
                let is_cursor = app.here().cursor == Some(ix);

                let tile_id = ui.id(("grid-tile", ix));
                let tile_state = ui.interact(tile_id);

                let tile_bg = if is_drop {
                    p.drop_target
                } else if selected {
                    p.table_active
                } else if tile_state.hovered || tile_state.contains_pointer {
                    p.accent_hover
                } else {
                    Color::NONE
                };

                let mut el = if tile.horizontal {
                    ui.row()
                        .key(("grid-tile", ix))
                        .size(tile.w, tile.h)
                        .pad((8.0, 0.0))
                        .gap(8.0)
                        .align(Align::Start, Align::Center)
                } else {
                    ui.column()
                        .key(("grid-tile", ix))
                        .size(tile.w, tile.h)
                        .pad((4.0, 4.0))
                        .gap(4.0)
                        .align(Align::Start, Align::Center)
                };

                el = el.fill(tile_bg).radius(6.0).clip().sense();
                if is_drop {
                    el = el.border(p.drag_border, 1.0);
                } else if is_cursor {
                    el = el.border(p.table_active_border, 1.0);
                }
                if is_cut {
                    el = el.opacity(0.50);
                } else if hidden {
                    el = el.opacity(0.55);
                }

                let tile_box = el.open();
                ui.tell(&tile_box, Role::Row, Some(selected), &name);

                if let Some(p) = drop_path {
                    zone_of(app, &tile_box, SpotKey::Item(p.clone()), p, 2);
                }

                // Thumbnail / Icon box (ObjectFit::Contain, blank while thumb loads)
                let img = materialize_entry_image(app, ui, raw_img);
                if tile.horizontal {
                    match img {
                        EntryImage::Picture(pic, ..) => {
                            ui.el().picture(pic).size(tile.image, tile.image).show();
                        }
                        EntryImage::Loading => {}
                        EntryImage::FallbackIcon => {
                            app.icons.draw(
                                ui,
                                if is_dir { AppIcon::Folder } else { AppIcon::File },
                                tile.image,
                                if is_dir { p.primary } else { p.muted_fg },
                            );
                        }
                    }
                } else {
                    ui.row()
                        .size(tile.image, tile.image)
                        .align(Align::Center, Align::Center)
                        .open();
                    match img {
                        EntryImage::Picture(pic, dw, dh) => {
                            ui.el().picture(pic).size(dw, dh).show();
                        }
                        EntryImage::Loading => {}
                        EntryImage::FallbackIcon => {
                            let fallback_sz = tile.image.min(48.0);
                            app.icons.draw(
                                ui,
                                if is_dir { AppIcon::Folder } else { AppIcon::File },
                                fallback_sz,
                                if is_dir { p.primary } else { p.muted_fg },
                            );
                        }
                    }
                    ui.close();
                }

                // Label or inline rename editor
                if is_renaming {
                    let rename = app.here_mut().rename.as_mut().unwrap();
                    let field = ui.text_box(&mut rename.name, s.col_name);
                    ui.tell_separately(&field);
                    if rename.focus {
                        ui.select_text(field.id, [0, rename.stem]);
                        rename.focus = false;
                    }
                    if field.focused && ui.key(Key::Enter, Mods::NONE) {
                        rename_commit = Some(true);
                    }
                    if field.focused && ui.key(Key::Escape, Mods::NONE) {
                        rename_commit = Some(false);
                    }
                    if rename.was_focused && !field.focused && rename_commit.is_none() {
                        blur_commit = true;
                    }
                    rename.was_focused = field.focused;
                } else if tile.horizontal {
                    ui.el().w(Length::Grow(1.0)).clip().text(&name, t.font, p.fg).show();
                } else {
                    // 12px centered, 2-line wrapped & clamped label inside vertical tile.
                    ui.el()
                        .w(Length::Grow(1.0))
                        .max(tile.w - 8.0, 32.0)
                        .clip()
                        .text(&name, t.small_font, p.fg)
                        .text_align(Align::Center)
                        .wrap()
                        .show();
                }

                ui.close(); // tile_box

                if !is_renaming && renaming.is_none() {
                    if tile_box.middle_clicked && is_droppable {
                        if let Some(p) = app.entry(ix).map(Entry::path) {
                            app.open_tab(p);
                        }
                        ui.rerun();
                    }
                    if tile_box.pressed {
                        ui.set_focus(grid.id);
                        let mods = ui.mods();
                        if !mods.ctrl && !mods.shift && !app.selection().contains(ix) {
                            app.here_mut().selection = Selection::default();
                            app.here_mut().selection.add(ix..ix + 1);
                            set_cursor(app, Some(ix));
                            ui.rerun();
                        }
                        if !bin
                            && let Some((gone, _)) = ui.drag_delta(&tile_box, [0.0; 4])
                            && gone.x.abs().max(gone.y.abs()) >= shell::drag_distance()
                        {
                            app.arm_file_drag();
                        }
                    }
                    if tile_box.clicked {
                        ui.set_focus(grid.id);
                        app.here_mut().selection.click(ix, ui.mods());
                        set_cursor(app, Some(ix));
                        ui.rerun();
                    }
                    if tile_box.double_clicked {
                        opened = Some(ix);
                        open_many = false;
                    }
                    if tile_box.right_clicked {
                        ui.set_focus(grid.id);
                        if !app.selection().contains(ix) {
                            app.here_mut().selection = Selection::default();
                            app.here_mut().selection.add(ix..ix + 1);
                            set_cursor(app, Some(ix));
                        }
                    }
                }
                offer_menu(app, ui, &tile_box, MenuKind::Items, true);
            }
            ui.close(); // line row
        }
        ui.close(); // ui.rows
    }

    // Full-viewport background click, rubber-band marquee drag & right-click
    let mut ended_active_marquee = false;
    if grid.pressed && renaming.is_none() {
        if !grid.focused {
            ui.set_focus(grid.id);
        }
        if let Some(at) = ui.pointer() {
            let content_pt = pt(at.x - grid.rect.x + grid_scroll[0], at.y - grid.rect.y + grid_scroll[1]);
            if app.here().marquee.is_none() {
                let mods = ui.mods();
                let keep = mods.ctrl || mods.shift;
                if !keep && !app.selection().is_empty() {
                    app.here_mut().selection = Selection::default();
                    ui.rerun();
                }
                let base = if keep { app.here().selection.clone() } else { Selection::default() };
                app.here_mut().marquee = Some(MarqueeState {
                    start: content_pt,
                    current: content_pt,
                    base,
                    active: false,
                });
            }
            if let Some(m) = app.here_mut().marquee.as_mut() {
                m.current = content_pt;
                let dist = (m.current.x - m.start.x).abs().max((m.current.y - m.start.y).abs());
                if dist >= MARQUEE_THRESHOLD {
                    m.active = true;
                }
                if m.active {
                    let left = m.start.x.min(m.current.x) - GRID_PAD;
                    let right = m.start.x.max(m.current.x) - GRID_PAD;
                    let top = m.start.y.min(m.current.y) - GRID_PAD * 0.5;
                    let bottom = m.start.y.max(m.current.y) - GRID_PAD * 0.5;
                    let mut next_sel = m.base.clone();
                    let mut last_hit = None;
                    if count > 0 && right >= 0.0 && bottom >= 0.0 {
                        let col_w = tile.w + GRID_GAP;
                        let line_h = tile.h + GRID_GAP;
                        let total_lines = count.div_ceil(columns);
                        let first_line = (top.max(0.0) / line_h) as usize;
                        let last_line = ((bottom / line_h) as usize).min(total_lines - 1);
                        let first_col = (left.max(0.0) / col_w) as usize;
                        let last_col = ((right / col_w) as usize).min(columns - 1);
                        for line in first_line..=last_line {
                            for col in first_col..=last_col {
                                let ix = line * columns + col;
                                if ix >= count {
                                    continue;
                                }
                                let tx0 = col as f32 * col_w;
                                let ty0 = line as f32 * line_h;
                                let tx1 = tx0 + tile.w;
                                let ty1 = ty0 + tile.h;
                                if tx0 < right && tx1 > left && ty0 < bottom && ty1 > top {
                                    next_sel.add(ix..ix + 1);
                                    last_hit = Some(ix);
                                }
                            }
                        }
                    }
                    if app.here().selection != next_sel {
                        app.here_mut().selection = next_sel;
                        if let Some(c) = last_hit {
                            set_cursor(app, Some(c));
                        }
                        ui.rerun();
                    }
                }
            }
        }
    } else if let Some(m) = app.here_mut().marquee.take() {
        ended_active_marquee = m.active;
        ui.rerun();
    }
    ui.edge_auto_scroll(&grid, app.here().marquee.is_some());

    if grid.clicked && !ended_active_marquee && renaming.is_none() && !ui.mods().ctrl && !ui.mods().shift {
        if !grid.focused {
            ui.set_focus(grid.id);
        }
        if !app.selection().is_empty() {
            app.here_mut().selection = Selection::default();
            ui.rerun();
        }
    }
    if grid.right_clicked {
        ui.set_focus(grid.id);
        app.here_mut().selection = Selection::default();
    }
    offer_menu(app, ui, &grid, MenuKind::Background, true);
    zoom_file_view(app, ui, &grid);

    ui.close(); // grid scroll column

    draw_marquee_overlay(
        app.here().marquee.as_ref(),
        MarqueeViewport {
            scroll: grid_scroll,
            origin_y: 0.0,
            width: grid.rect.w,
            height: grid.rect.h,
        },
        p,
        ui,
    );

    let _ = grid_stack;
    ui.close(); // grid_stack

    if blur_commit && rename_commit.is_none() {
        app.commit_rename(false);
        ui.rerun();
    }

    FileViewOut { opened, open_many, rename_commit }
}

/// Right-hand 300px preview pane matching GPUI 1:1.
pub(super) fn describe_preview(app: &mut Browser, ui: &mut Ui) {
    let t = ui.theme;
    let p = app.palette;
    let s = i18n::strings();
    let show_extensions = app.settings.show_extensions;
    let sel_count = app.selection().len();
    let single = if sel_count == 1 {
        app.selection().iter().next().and_then(|row| app.entry(row).cloned())
    } else {
        None
    };

    let Some(entry) = single else {
        ui.column()
            .w(Length::Px(PREVIEW_WIDTH))
            .h(Length::Grow(1.0))
            .fill(p.sidebar)
            .border_sides(p.sidebar_border, (1.0, 0.0, 0.0, 0.0))
            .pad(12.0)
            .align(Align::Center, Align::Center)
            .open();
        let text = if sel_count > 1 {
            (s.items_selected)(sel_count)
        } else {
            s.no_selection.to_string()
        };
        ui.el().text(&text, t.font, p.muted_fg).text_align(Align::Center).wrap().show();
        ui.close();
        return;
    };

    ui.column()
        .w(Length::Px(PREVIEW_WIDTH))
        .h(Length::Grow(1.0))
        .fill(p.sidebar)
        .border_sides(p.sidebar_border, (1.0, 0.0, 0.0, 0.0))
        .pad(12.0)
        .gap(12.0)
        .open();

    // 260px-tall centered thumbnail box (512px thumb, Contain fitted, blank while loading)
    let img = resolve_entry_image(app, ui, &entry, IconSize::Jumbo, 512, 256.0);
    ui.row()
        .w(Length::Grow(1.0))
        .h(Length::Px(260.0))
        .align(Align::Center, Align::Center)
        .open();
    match img {
        EntryImage::Picture(picture, dw, dh) => {
            ui.el().picture(picture).size(dw, dh).show();
        }
        EntryImage::Loading => {}
        EntryImage::FallbackIcon => {
            app.icons.draw(
                ui,
                if entry.is_dir { AppIcon::Folder } else { AppIcon::File },
                96.0,
                if entry.is_dir { p.primary } else { p.muted_fg },
            );
        }
    }
    ui.close();

    // Filename in 16px medium/bold
    let shown_name = entry.display_name(show_extensions).to_owned();
    ui.el().w(Length::Grow(1.0)).text(&shown_name, Font::new(16.0).bold(), p.fg).wrap().show();

    // Metadata key-value rows
    let detail = |ui: &mut Ui, label: &str, value: &str| {
        ui.row()
            .w(Length::Grow(1.0))
            .gap(8.0)
            .align(Align::Start, Align::Center)
            .open();
        ui.text(label, t.small_font, p.muted_fg);
        ui.spacer();
        ui.el()
            .shrink(1)
            .clip()
            .text(value, t.small_font, p.fg)
            .text_align(Align::End)
            .show();
        ui.close();
    };

    ui.column().w(Length::Grow(1.0)).gap(4.0).open();
    detail(ui, s.col_type, &type_label(&entry));
    if let Some(origin) = entry.origin() {
        detail(ui, s.col_origin, &origin.to_string_lossy());
    }
    if let Some(size) = entry.size_label() {
        detail(ui, s.col_size, &size);
    }
    let date_label = if entry.origin().is_some() { s.col_deleted } else { s.col_modified };
    detail(ui, date_label, &format_date_cached(entry.modified()));
    ui.close();

    ui.close();
}

fn flow_hit_at(app: &Browser, pane: &taut::Response, ui: &Ui) -> Option<usize> {
    let at = ui.pointer()?;
    let local_x = at.x - pane.rect.x;
    let local_y = at.y - pane.rect.y;
    app.here()
        .flow_hits
        .iter()
        .rev()
        .find(|(_, l, top, r, b)| local_x >= *l && local_x <= *r && local_y >= *top && local_y <= *b)
        .map(|(ix, ..)| *ix)
}

/// Cover Flow pane above the details table: zero-copy `CoverRef::from_u32`, cache-key check
/// BEFORE painting, `ui.set_picture` reuse, floating overlays ON TOP of the canvas, edge-triggered
/// drag with `FlingTracker`, horizontal+vertical wheel accumulator, and 8px resize handle.
/// Returns `Some(row)` when Cover Flow wants the table below to scroll to `row`.
fn describe_flow(app: &mut Browser, ui: &mut Ui) -> Option<usize> {
    let t = ui.theme;
    let p = app.palette;
    let s = i18n::strings();
    let count = app.row_count();
    let last = count.saturating_sub(1) as f32;
    let height = app.flow_height.unwrap_or(app.settings.flow_height).max(taut_flow::MIN_HEIGHT);
    let mut scroll_table_to = None;

    let pane_id = ui.id("cover-flow-pane");
    let pane_pre = ui.interact(pane_id);
    let pane = ui
        .el()
        .key("cover-flow-pane")
        .flow(Flow::Stack)
        .w(Length::Grow(1.0))
        .h(Length::Px(height))
        .fill(p.flow_bottom)
        .border_sides(p.border, (0.0, 0.0, 0.0, 1.0))
        .clip()
        .sense()
        .open();

    let selected = app
        .here()
        .cursor
        .or_else(|| app.selection().iter().next())
        .unwrap_or(0)
        .min(count.saturating_sub(1)) as f32;
    let dragging = app.here().flow_drag.is_some();

    if !dragging {
        app.here_mut().flow_target = selected;
        let target = app.here().flow_target.clamp(0.0, last);
        if app.async_io {
            let now = Instant::now();
            let dt = app
                .here()
                .flow_last_step
                .map(|prev| now.saturating_duration_since(prev).as_secs_f32().min(0.05))
                .unwrap_or(0.016);
            let cur = app.here().flow_pos.clamp(0.0, last);
            let next = taut_flow::glide_step(cur, target, dt);
            app.here_mut().flow_pos = next;
            if (next - target).abs() > 0.002 {
                app.here_mut().flow_last_step = Some(now);
                ui.wake_after(ui.frame_period());
            } else {
                app.here_mut().flow_last_step = None;
            }
        } else {
            app.here_mut().flow_pos = target;
            app.here_mut().flow_last_step = None;
        }
    } else {
        app.here_mut().flow_pos = app.here().flow_pos.clamp(0.0, last);
    }

    let pos = app.here().flow_pos;
    let center = pos.round() as isize;
    let thumb_px = if ui.scale() > 1.25 { 512 } else { 256 };

    // Collect Arc<Bitmap> handles without cloning Entry; skip loading thumbs to prevent icon flash.
    let mut bitmaps: Vec<(usize, Arc<Bitmap>, bool)> = Vec::new();
    let around = (1..=taut_flow::SIDE_COVERS)
        .rev()
        .flat_map(|d| [center - d, center + d])
        .chain([center]);
    for index in around.filter(|&i| i >= 0 && i < count as isize) {
        let Some(entry) = app.entry(index as usize) else { continue };
        let bitmap = match icons::thumbnail_bitmap(entry, thumb_px) {
            Some(Some(bitmap)) => Some((bitmap, false)),
            Some(None) => icons::icon_bitmap(entry, IconSize::Jumbo).map(|bitmap| (bitmap, true)),
            None => None,
        };
        if let Some((bitmap, icon)) = bitmap {
            bitmaps.push((index as usize, bitmap, icon));
        }
    }

    let pane_w = pane.rect.w.max(pane_pre.rect.w).max(1.0);
    let pane_h = pane.rect.h.max(pane_pre.rect.h).max(height).max(1.0);
    let width = pane_w as usize;
    let tall = pane_h as usize;

    // Layer 0 (bottom): Cover Flow perspective canvas.
    // Check cache key BEFORE constructing CoverRefs or painting (0 bytes allocated on hit!).
    if width > 1 && tall > 1 {
        let stamp = bitmaps.iter().fold(0u64, |hash, (index, bmp, icon)| {
            hash.wrapping_mul(16777619)
                ^ (*index as u64)
                ^ (Arc::as_ptr(bmp) as u64)
                ^ ((*icon as u64) << 8)
        }) ^ ((p.flow_top.0 as u64) << 32)
            ^ (p.flow_bottom.0 as u64);
        let key = (width, tall, pos.to_bits(), stamp);
        let picture = if app.here().flow_key == Some(key) {
            app.here().flow_picture
        } else {
            let covers: Vec<CoverRef<'_>> = bitmaps
                .iter()
                .map(|(index, bmp, icon)| {
                    CoverRef::from_u32(*index, bmp.width as usize, bmp.height as usize, &bmp.pixels, *icon)
                })
                .collect();
            let tab = app.here_mut();
            taut_flow::paint_into(&mut tab.flow_buf, width, tall, p.flow_top.0, p.flow_bottom.0, &covers, pos);
            let pixels = tab.flow_buf.clone();
            let picture = if let Some(existing) = tab.flow_picture {
                ui.set_picture(existing, width, pixels);
                existing
            } else {
                ui.add_picture(width, pixels)
            };
            tab.flow_picture = Some(picture);
            tab.flow_key = Some(key);
            tab.flow_hits = taut_flow::hit_boxes(&covers, pos, pane_w, pane_h);
            Some(picture)
        };
        if let Some(picture) = picture {
            ui.el().picture(picture).grow().show();
        }
    } else if let Some(picture) = app.here().flow_picture {
        ui.el().picture(picture).grow().show();
    }

    // Layer 1 (overlay): Centered truncated caption at bottom: 22px, max_w: 60%.
    if count > 0 {
        let index = (pos.round() as usize).min(count - 1);
        let caption_name = app
            .entry(index)
            .map(|e| e.display_name(app.settings.show_extensions).to_owned());
        if let Some(name) = caption_name {
            let max_w = (pane_w * 0.6).max(120.0);
            ui.column()
                .place((Align::Center, Align::End))
                .offset(0.0, -22.0)
                .align(Align::Center, Align::Center)
                .gap(2.0)
                .open();
            ui.el()
                .max(max_w, 22.0)
                .clip()
                .text(&name, t.font.bold(), p.fg)
                .text_align(Align::Center)
                .show();
            ui.text(&(s.item_of)(index + 1, count), t.small_font, p.muted_fg);
            ui.close();
        }
    } else {
        ui.column()
            .place((Align::Center, Align::Center))
            .align(Align::Center, Align::Center)
            .open();
        ui.text(s.no_media, t.font, p.muted_fg);
        ui.close();
    }

    // Layer 2 (overlay): Centered 40%-width custom pill scrubber at bottom: 8px, h: 6px.
    let bar_w = (pane_w * 0.4).max(80.0);
    let bar_id = ui.id("flow-scrubber");
    let bar_state = ui.interact(bar_id);
    if bar_state.hovered || bar_state.pressed {
        ui.set_cursor(Cursor::Hand);
    }
    let bar = ui
        .row()
        .key("flow-scrubber")
        .place((Align::Center, Align::End))
        .offset(0.0, -3.0)
        .size(bar_w, 16.0)
        .align(Align::Center, Align::Center)
        .sense()
        .open();
    ui.el()
        .flow(Flow::Stack)
        .size(bar_w, 6.0)
        .radius(3.0)
        .fill(p.muted_fg.with_alpha(0.2))
        .clip()
        .open();
    if count > 1 {
        let fraction = (pos / last).clamp(0.0, 1.0);
        let thumb_frac = (1.0 / count as f32).max(0.06);
        let thumb_w = (bar_w * thumb_frac).max(12.0).min(bar_w);
        let thumb_x = fraction * (bar_w - thumb_w);
        let thumb_alpha = if bar_state.hovered || bar_state.pressed { 0.85 } else { 0.6 };
        ui.el()
            .offset(thumb_x, 0.0)
            .size(thumb_w, 6.0)
            .radius(3.0)
            .fill(p.muted_fg.with_alpha(thumb_alpha))
            .show();
    }
    ui.close(); // pill track
    ui.close(); // scrubber hit box

    if bar.pressed && count > 1
        && let Some(at) = ui.pointer()
    {
        let frac = ((at.x - bar.rect.x) / bar.rect.w.max(1.0)).clamp(0.0, 1.0);
        let next_pos = frac * last;
        let row = (next_pos.round() as usize).min(count - 1);
        app.here_mut().flow_pos = next_pos;
        app.here_mut().flow_target = next_pos;
        app.here_mut().selection = Selection::default();
        app.here_mut().selection.add(row..row + 1);
        set_cursor(app, Some(row));
        scroll_table_to = Some(row);
        ui.rerun();
    }

    // Layer 3 (overlay): Floating top-right media filter buttons.
    ui.row()
        .place((Align::End, Align::Start))
        .offset(-8.0, 8.0)
        .gap(4.0)
        .open();
    for filter in fs::MediaFilter::ALL {
        let active = app.settings.media_filter == filter;
        let label = s.media_filter(filter);
        let btn_id = ui.id(("media-filter", filter as usize));
        let btn_state = ui.press(btn_id);
        if btn_state.hovered {
            ui.set_cursor(Cursor::Hand);
        }
        let fill = if active {
            p.primary
        } else if btn_state.hovered {
            p.accent_hover
        } else {
            p.popover.with_alpha(0.65)
        };
        let fg = if active { p.primary_fg } else { p.fg };
        let btn = ui
            .row()
            .key(("media-filter", filter as usize))
            .h(Length::Px(24.0))
            .pad((8.0, 0.0))
            .radius(4.0)
            .fill(fill)
            .align(Align::Center, Align::Center)
            .sense()
            .focusable()
            .open();
        ui.text(label, t.small_font, fg);
        ui.close();
        ui.tell(&btn, Role::Button, Some(active), label);
        if btn.clicked {
            Settings::apply(|settings| settings.media_filter = filter);
            app.here_mut().apply_view();
            ui.rerun();
        }
    }
    ui.close(); // media filter row

    // Zoom & horizontal/vertical wheel with 40px accumulator
    zoom_file_view(app, ui, &pane);
    if let Some(wheel) = ui.wheel_delta(&pane) {
        let travel = if wheel[0].abs() > wheel[1].abs() { wheel[0] } else { wheel[1] };
        app.here_mut().flow_wheel_accum += travel;
        let steps = (app.here().flow_wheel_accum / FLOW_WHEEL_STEP_PX).trunc() as isize;
        if steps != 0 {
            app.here_mut().flow_wheel_accum -= steps as f32 * FLOW_WHEEL_STEP_PX;
            step_selection(app, steps);
            let cur = app.here().cursor;
            set_cursor(app, cur);
            scroll_table_to = cur;
            ui.rerun();
        }
    }

    // Edge-triggered Cover Flow horizontal drag with FlingTracker (never overwrites start_x while held).
    let was_dragging = app.here().flow_drag;
    if pane.pressed {
        let x = ui.pointer().map(|pt| pt.x).unwrap_or(0.0);
        match was_dragging {
            None => {
                app.here_mut().flow_fling.clear();
                app.here_mut().flow_fling.record(pos);
                app.here_mut().flow_drag = Some(FlowDrag {
                    start_x: x,
                    start_pos: pos,
                    moved: false,
                    pressed_prev: true,
                });
            }
            Some(mut drag) if drag.pressed_prev => {
                let dx = x - drag.start_x;
                drag.moved |= dx.abs() > 3.0;
                let next_pos = (drag.start_pos - dx / taut_flow::DRAG_PER_COVER).clamp(0.0, last);
                app.here_mut().flow_pos = next_pos;
                app.here_mut().flow_target = next_pos;
                app.here_mut().flow_fling.record(next_pos);
                app.here_mut().flow_drag = Some(drag);
                if count > 0 {
                    let row = (next_pos.round() as usize).min(count - 1);
                    if app.here().cursor != Some(row) {
                        app.here_mut().selection = Selection::default();
                        app.here_mut().selection.add(row..row + 1);
                        set_cursor(app, Some(row));
                        scroll_table_to = Some(row);
                    }
                }
                ui.rerun();
            }
            Some(_) => {}
        }
    } else if let Some(drag) = was_dragging {
        if !drag.moved {
            if let Some(ix) = flow_hit_at(app, &pane, ui) {
                app.here_mut().selection = Selection::default();
                app.here_mut().selection.add(ix..ix + 1);
                set_cursor(app, Some(ix));
                scroll_table_to = Some(ix);
                ui.rerun();
            }
        } else if count > 0 {
            let flung = (app.here().flow_pos + app.here().flow_fling.fling_delta()).clamp(0.0, last);
            let row = (flung.round() as usize).min(count - 1);
            app.here_mut().flow_target = row as f32;
            app.here_mut().selection = Selection::default();
            app.here_mut().selection.add(row..row + 1);
            set_cursor(app, Some(row));
            scroll_table_to = Some(row);
            ui.rerun();
        }
        app.here_mut().flow_drag = None;
        app.here_mut().flow_fling.clear();
    }

    // Double-click opens the hit-tested cover.
    if pane.double_clicked {
        let hit = flow_hit_at(app, &pane, ui).or_else(|| app.selection().iter().next());
        if let Some(row) = hit {
            app.open_row(row);
            ui.rerun();
        }
    }

    // Right-click hit-tests covers vs background.
    if pane.right_clicked {
        let hit = flow_hit_at(app, &pane, ui);
        if let Some(ix) = hit {
            if !app.selection().contains(ix) {
                app.here_mut().selection = Selection::default();
                app.here_mut().selection.add(ix..ix + 1);
                set_cursor(app, Some(ix));
            }
            let folder = app.folder().clone();
            let paths = app.here().selected_paths();
            if ui.mods().shift && !app.in_bin() {
                app.native = Some((folder, paths));
                app.close_popup_menu();
            } else if app.hwnd != 0 {
                let kind = if app.in_bin() {
                    PopupMenuKind::Bin { sidebar: false, selected: true }
                } else {
                    PopupMenuKind::Selection
                };
                app.open_popup_menu(kind, folder, paths);
            } else {
                app.open_menu(MenuKind::Items, folder, paths);
            }
        } else if app.hwnd != 0 {
            app.open_popup_menu(PopupMenuKind::CoverFlow, app.folder().clone(), Vec::new());
        } else {
            app.open_menu(MenuKind::Background, app.folder().clone(), Vec::new());
        }
        ui.rerun();
    }
    if app.hwnd == 0 && ui.context_menu(&pane) {
        super::overlays::describe_context_menu(app, ui);
        ui.close();
        app.menu_drawn = true;
    }

    ui.close(); // Cover Flow pane stack

    // 8px vertical resize handle between Cover Flow and details table:
    // 3px bar visible ONLY on hover/drag, double-click resets to 330px.
    let handle_id = ui.id("cover-flow-resize");
    let handle_state = ui.interact(handle_id);
    let resizing = app.flow_resize_drag.is_some();
    if handle_state.hovered || handle_state.pressed || resizing {
        ui.set_cursor(Cursor::ResizeY);
    }
    let bar_color = if resizing {
        p.drag_border
    } else if handle_state.hovered {
        p.drag_border.with_alpha(0.6)
    } else {
        Color::NONE
    };
    let handle = ui
        .row()
        .key("cover-flow-resize")
        .w(Length::Grow(1.0))
        .h(Length::Px(taut_flow::HANDLE))
        .align(Align::Center, Align::Center)
        .sense()
        .open();
    ui.el().w(Length::Grow(1.0)).h(Length::Px(3.0)).fill(bar_color).show();
    ui.close();

    if handle.double_clicked {
        app.flow_height = None;
        app.flow_resize_drag = None;
        Settings::apply(|settings| settings.flow_height = 330.0);
        ui.rerun();
    } else if handle.pressed {
        if let Some(at) = ui.pointer() {
            match app.flow_resize_drag {
                None => {
                    app.flow_resize_drag = Some((at.y, height));
                    ui.rerun();
                }
                Some((start_y, start_h)) => {
                    let max_h = (ui.size().h * taut_flow::MAX_SHARE).max(taut_flow::MIN_HEIGHT);
                    let next = (start_h + at.y - start_y).clamp(taut_flow::MIN_HEIGHT, max_h);
                    if app.flow_height != Some(next) {
                        app.flow_height = Some(next);
                        ui.rerun();
                    }
                }
            }
        }
    } else if app.flow_resize_drag.take().is_some() {
        if let Some(final_h) = app.flow_height {
            Settings::apply(|settings| settings.flow_height = final_h);
        }
        ui.rerun();
    }

    scroll_table_to
}

/// 30px status bar inside the right column matching GPUI 1:1:
/// Left: error banner OR single-item `name · size` OR multi-item `N items selected · total` OR empty.
/// Right: folder count + file count with icons & tooltips, divider, preview toggle, divider,
/// and custom View Mode Picker button + vertical-slider popover.
pub(super) fn describe_status_bar(app: &mut Browser, ui: &mut Ui) {
    let t = ui.theme;
    let p = app.palette;
    let s = i18n::strings();
    let show_extensions = app.settings.show_extensions;

    ui.el().w(Length::Grow(1.0)).h(Length::Px(1.0)).fill(p.status_bar_border).show();
    ui.row()
        .w(Length::Grow(1.0))
        .h(Length::Px(STATUS_BAR_HEIGHT))
        .pad((8.0, 0.0))
        .gap(8.0)
        .fill(p.status_bar)
        .align(Align::Start, Align::Center)
        .open();

    // Left status text
    let error_msg = app
        .error_banner
        .as_ref()
        .map(|(err, _)| err.as_str())
        .or_else(|| app.error().as_deref());
    let (left_text, left_color) = if let Some(err) = error_msg {
        (err.to_string(), p.danger)
    } else {
        let sel_len = app.selection().len();
        if sel_len == 0 {
            (String::new(), p.muted_fg)
        } else if sel_len == 1 {
            let text = app
                .selection()
                .iter()
                .next()
                .and_then(|row| app.entry(row))
                .map(|e| match e.size_label() {
                    Some(size) => format!("{} · {}", e.display_name(show_extensions), size),
                    None => e.display_name(show_extensions).to_owned(),
                })
                .unwrap_or_default();
            (text, p.muted_fg)
        } else {
            let total: u64 = app
                .selection()
                .iter()
                .filter_map(|row| app.entry(row))
                .filter(|e| !e.is_dir || e.origin().is_some() || e.folder_size().is_some_and(|fs| fs.done))
                .map(|e| e.size)
                .sum();
            let text = if total > 0 {
                format!("{} · {}", (s.items_selected)(sel_len), fs::format_size(total))
            } else {
                (s.items_selected)(sel_len)
            };
            (text, p.muted_fg)
        }
    };

    ui.el()
        .w(Length::Grow(1.0))
        .shrink(1)
        .clip()
        .text(&left_text, t.small_font, left_color)
        .show();

    // Right side stats & controls
    let dirs = app.here().dir_count;
    let files = app.here().file_count;

    let f_stat = ui
        .row()
        .gap(4.0)
        .pad((6.0, 0.0))
        .align(Align::Start, Align::Center)
        .sense()
        .open();
    app.icons.draw(ui, AppIcon::Folder, 12.0, p.muted_fg);
    ui.text(&dirs.to_string(), t.small_font, p.muted_fg);
    ui.close();
    ui.tooltip(&f_stat, s.folders);

    let fl_stat = ui
        .row()
        .gap(4.0)
        .pad((6.0, 0.0))
        .align(Align::Start, Align::Center)
        .sense()
        .open();
    app.icons.draw(ui, AppIcon::File, 12.0, p.muted_fg);
    ui.text(&files.to_string(), t.small_font, p.muted_fg);
    ui.close();
    ui.tooltip(&fl_stat, s.files);

    // 1x14 divider
    ui.el().size(1.0, 14.0).fill(p.border).show();

    // 24x24 ghost Preview toggle button
    let prev_id = ui.id("preview-pane-toggle");
    let prev_state = ui.press(prev_id);
    if prev_state.hovered {
        ui.set_cursor(Cursor::Hand);
    }
    let prev_bg = if app.preview_pane {
        p.accent_bg
    } else if prev_state.hovered {
        p.accent_hover
    } else {
        Color::NONE
    };
    let prev_btn = ui
        .row()
        .key("preview-pane-toggle")
        .size(24.0, 24.0)
        .radius(4.0)
        .fill(prev_bg)
        .align(Align::Center, Align::Center)
        .sense()
        .focusable()
        .open();
    app.icons.draw(
        ui,
        AppIcon::PanelRight,
        14.0,
        if app.preview_pane { p.fg } else { p.muted_fg },
    );
    ui.close();
    ui.tell(&prev_btn, Role::Button, Some(app.preview_pane), s.preview_pane);
    ui.tooltip(&prev_btn, s.preview_pane);
    if prev_btn.clicked {
        app.preview_pane = !app.preview_pane;
        let open = app.preview_pane;
        Settings::apply(|settings| settings.preview_pane = open);
        ui.rerun();
    }

    // 1x14 divider
    ui.el().size(1.0, 14.0).fill(p.border).show();

    // View Mode Picker button & custom popover
    describe_view_picker(app, ui);

    ui.close(); // status bar row
}

/// Status bar view mode picker button + custom popover with 7 modes, vertical slider (0..=6),
/// pin keep-view button, and `Ctrl + mouse wheel` hint.
fn describe_view_picker(app: &mut Browser, ui: &mut Ui) {
    let t = ui.theme;
    let p = app.palette;
    let s = i18n::strings();
    let current = app.here().view();
    let kept = app.is_pref_kept(KeepPref::View);

    let pop_id = ui.id("view-mode-picker");
    let trig_state = ui.press(pop_id);
    if trig_state.hovered {
        ui.set_cursor(Cursor::Hand);
    }
    let trig_bg = if app.view_popover_open || trig_state.hovered {
        p.accent_hover
    } else {
        Color::NONE
    };

    let trigger = ui
        .row()
        .key("view-mode-picker")
        .h(Length::Px(24.0))
        .pad((6.0, 0.0))
        .gap(4.0)
        .radius(4.0)
        .fill(trig_bg)
        .align(Align::Start, Align::Center)
        .sense()
        .focusable()
        .open();
    app.icons.draw(ui, view_mode_icon(current), 14.0, p.muted_fg);
    ui.text(s.view_mode(current), t.small_font, p.fg);
    if kept {
        app.icons.draw(ui, AppIcon::Pin, 12.0, p.primary);
    }
    ui.close();
    ui.tell(&trigger, Role::Fold, Some(app.view_popover_open), s.view_mode(current));
    if kept {
        ui.tooltip(&trigger, s.view_kept);
    }

    if trigger.right_clicked && app.hwnd != 0 {
        app.open_popup_menu(PopupMenuKind::ViewKeep, app.folder().clone(), Vec::new());
        ui.rerun();
    }
    if app.hwnd == 0 && ui.context_menu(&trigger) {
        let saved = app.settings.folder(app.folder()).view.is_some();
        if !kept && ui.menu_item(s.keep_view).clicked {
            app.keep_pref(KeepPref::View);
            ui.rerun();
        }
        if saved && ui.menu_item(s.forget_view).clicked {
            app.forget_pref(KeepPref::View);
            ui.rerun();
        }
        ui.close();
    }

    if trigger.clicked {
        if app.view_popover_open {
            ui.close_popup();
            app.view_popover_open = false;
        } else {
            ui.open_popup(pop_id, trigger.rect);
            app.view_popover_open = true;
        }
        ui.rerun();
    }

    if ui.popup(pop_id) {
        app.view_popover_open = true;
        ui.column()
            .pad(6.0)
            .gap(8.0)
            .fill(p.popover)
            .border(p.border, 1.0)
            .radius(8.0)
            .shadow(16.0)
            .sense()
            .open();

        // Modes list (150px wide, reversed) beside vertical slider (208px tall)
        ui.row().gap(10.0).align(Align::Start, Align::Spread).open();

        ui.column().w(Length::Px(150.0)).gap(2.0).open();
        for mode in ViewMode::ALL.into_iter().rev() {
            let selected = mode == current;
            let row_id = ui.id(("view-mode-opt", mode as usize));
            let row_state = ui.press(row_id);
            if row_state.hovered {
                ui.set_cursor(Cursor::Hand);
            }
            let bg = if selected {
                p.primary
            } else if row_state.hovered {
                p.accent_bg
            } else {
                Color::NONE
            };
            let fg = if selected { p.primary_fg } else { p.fg };
            let item = ui
                .row()
                .key(("view-mode-opt", mode as usize))
                .w(Length::Grow(1.0))
                .h(Length::Px(28.0))
                .pad((8.0, 0.0))
                .gap(8.0)
                .radius(6.0)
                .fill(bg)
                .align(Align::Start, Align::Center)
                .sense()
                .focusable()
                .open();
            app.icons.draw(ui, view_mode_icon(mode), 14.0, fg);
            ui.text(s.view_mode(mode), t.font, fg);
            ui.close();
            ui.tell(&item, Role::MenuItemRadio, Some(selected), s.view_mode(mode));
            if item.clicked {
                app.set_view(mode);
                ui.close_popup();
                app.view_popover_open = false;
                ui.rerun();
            }
        }
        ui.close(); // modes column

        // Vertical slider (0..=6, 208px tall)
        const SLIDER_H: f32 = 208.0;
        const KNOB: f32 = 14.0;
        const TRACK_W: f32 = 4.0;
        let sl_id = ui.id("view-mode-vslider");
        let sl_state = ui.interact(sl_id);
        if sl_state.hovered || sl_state.pressed {
            ui.set_cursor(Cursor::Hand);
        }
        let val = current.slider_value();
        let frac = (val / 6.0).clamp(0.0, 1.0);
        let travel = SLIDER_H - KNOB;
        let knob_y = (1.0 - frac) * travel;
        let fill_h = (frac * travel + KNOB * 0.5).clamp(0.0, SLIDER_H - KNOB * 0.5);

        let sl = ui
            .el()
            .key("view-mode-vslider")
            .flow(Flow::Stack)
            .size(20.0, SLIDER_H)
            .sense()
            .focusable()
            .open();
        ui.tell_value(&sl, Role::Slider, [val, 0.0, 6.0]);
        // Rail background
        ui.el()
            .offset((20.0 - TRACK_W) * 0.5, KNOB * 0.5)
            .size(TRACK_W, travel)
            .radius(2.0)
            .fill(p.muted)
            .show();
        // Filled active portion from bottom up to knob center
        if fill_h > 0.5 {
            ui.el()
                .offset((20.0 - TRACK_W) * 0.5, SLIDER_H - KNOB * 0.5 - fill_h)
                .size(TRACK_W, fill_h)
                .radius(2.0)
                .fill(p.primary)
                .show();
        }
        // Circular knob
        ui.el()
            .offset((20.0 - KNOB) * 0.5, knob_y)
            .size(KNOB, KNOB)
            .radius(KNOB * 0.5)
            .fill(p.primary)
            .border(p.bg, 2.0)
            .show();
        ui.close();

        if sl.pressed
            && let Some(at) = ui.pointer()
        {
            let f = (1.0 - (at.y - sl.rect.y - KNOB * 0.5) / (sl.rect.h - KNOB).max(1.0)).clamp(0.0, 1.0);
            let next = ViewMode::from_slider(f * 6.0);
            if next != current {
                app.set_view(next);
                ui.rerun();
            }
        }
        if sl.focused {
            if ui.key(Key::Up, Mods::NONE) || ui.key(Key::Right, Mods::NONE) {
                app.set_view(current.step(1));
                ui.rerun();
            } else if ui.key(Key::Down, Mods::NONE) || ui.key(Key::Left, Mods::NONE) {
                app.set_view(current.step(-1));
                ui.rerun();
            }
        }

        ui.close(); // modes + slider row

        // Full-width Keep / Forget view toggle button
        let keep_id = ui.id("keep-view-toggle");
        let keep_state = ui.press(keep_id);
        if keep_state.hovered {
            ui.set_cursor(Cursor::Hand);
        }
        let keep_bg = if kept {
            p.accent_bg
        } else if keep_state.hovered {
            p.accent_hover
        } else {
            Color::NONE
        };
        let keep_label = if kept { s.forget_view } else { s.keep_view };
        let keep_btn = ui
            .row()
            .key("keep-view-toggle")
            .w(Length::Grow(1.0))
            .h(Length::Px(26.0))
            .pad((8.0, 0.0))
            .gap(6.0)
            .radius(4.0)
            .fill(keep_bg)
            .align(Align::Start, Align::Center)
            .sense()
            .focusable()
            .open();
        app.icons.draw(ui, AppIcon::Pin, 13.0, if kept { p.primary } else { p.muted_fg });
        ui.text(keep_label, t.small_font, p.fg);
        ui.close();
        ui.tell(&keep_btn, Role::Button, Some(kept), keep_label);
        if keep_btn.clicked {
            app.toggle_keep_view();
            ui.rerun();
        }

        // Footer hint: "Ctrl + mouse wheel"
        ui.row().pad((8.0, 0.0)).open();
        ui.text(s.view_hint, t.small_font, p.muted_fg);
        ui.close();

        // Single close: closes popover box and its joined popup layer.
        ui.close();
    } else if app.view_popover_open {
        app.view_popover_open = false;
        ui.rerun();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;
    use taut::testing::Trial;
    use taut::Point;

    fn make_dir(tag: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!("fm-views-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("alpha")).unwrap();
        std::fs::create_dir_all(root.join("beta")).unwrap();
        std::fs::write(root.join("a.txt"), b"hello").unwrap();
        std::fs::write(root.join("b.txt"), b"world!").unwrap();
        root
    }

    #[test]
    fn fit_contain_preserves_aspect_ratio_without_stretching() {
        assert_eq!(fit_contain(1920, 1080, 192.0, 192.0), (192.0, 108.0));
        assert_eq!(fit_contain(1080, 1920, 192.0, 192.0), (108.0, 192.0));
        assert_eq!(fit_contain(256, 256, 48.0, 48.0), (48.0, 48.0));
        assert_eq!(fit_contain(0, 0, 96.0, 96.0), (96.0, 96.0));
    }

    #[test]
    fn format_date_cached_matches_format_time_and_reuses_arc() {
        use std::time::Duration;

        assert_eq!(&*format_date_cached(None), "");
        let t1 = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let t2 = UNIX_EPOCH + Duration::from_secs(1_700_000_015); // same unix minute
        let expected = fs::format_time(Some(t1));
        let a = format_date_cached(Some(t1));
        let b = format_date_cached(Some(t2));
        assert_eq!(&*a, expected);
        assert_eq!(&*b, expected);
        assert!(Arc::ptr_eq(&a, &b), "same-minute timestamps should hit the same cached Arc<str>");
    }

    #[test]
    fn details_table_columns_order_sorting_empty_states_and_marquee() {
        let _guard = crate::taut_ui::tests::lock_settings();
        Settings::install(Settings::default());
        let root = make_dir("tbl");
        let mut trial = Trial::new(Browser::new(root.clone()), |app, ui| {
            app.sync_settings();
            ui.column().grow().open();
            let out = describe_file_view(app, ui, None);
            describe_status_bar(app, ui);
            ui.close();
            if let Some(true) = out.rename_commit {
                app.commit_rename(true);
                ui.rerun();
            } else if let Some(false) = out.rename_commit {
                app.here_mut().rename = None;
                ui.rerun();
            }
        });
        crate::taut_ui::tests::settle_icons(&mut trial);
        trial.resize(900.0, 520.0, 1.0);

        // Exact 1:1 GPUI column header order: Name, Type, Modified, Size.
        let dump = trial.dump();
        let i_name = dump.find("ColumnHeader \"Name\"").expect("Name header");
        let i_type = dump.find("ColumnHeader \"Type\"").expect("Type header");
        let i_mod = dump.find("ColumnHeader \"Modified\"").expect("Modified header");
        let i_size = dump.find("ColumnHeader \"Size\"").expect("Size header");
        assert!(i_name < i_type && i_type < i_mod && i_mod < i_size, "{dump}");

        // Clicking Size header sorts by Size; right-clicking header offers Keep sorting.
        trial.press(Role::ColumnHeader, "Size");
        assert_eq!(trial.app.here().sort, Sort { key: SortKey::Size, descending: false });
        let size_hdr = trial.center_of(Role::ColumnHeader, "Size");
        trial.right_click(size_hdr);
        assert!(trial.has(Role::MenuItem, "Keep this sorting for this folder"), "{}", trial.dump());
        trial.press(Role::MenuItem, "Keep this sorting for this folder");
        assert!(trial.app.is_pref_kept(KeepPref::Sort));

        // Rubber-band marquee drag from empty area up through rows selects them.
        let table_rect = trial.find(Role::Table, "").rect;
        let from = Point { x: table_rect.x + 20.0, y: table_rect.y + table_rect.h - 20.0 };
        let to = Point { x: table_rect.x + 120.0, y: table_rect.y + HEADER_HEIGHT + 10.0 };
        trial.drag(from, to);
        assert_eq!(trial.app.selection().len(), 4, "marquee should select all 4 rows; table_rect={table_rect:?} from={from:?} to={to:?}\n{}", trial.dump());
        assert!(trial.dump().contains("4 items selected · 11 B"), "{}", trial.dump());

        // Multi-column List view uses 260px tiles across multiple columns.
        trial.app.set_view(ViewMode::List);
        trial.run();
        assert!(trial.app.grid_columns >= 3, "900px wide list should fit >= 3 columns of 260px, got {}", trial.app.grid_columns);

        // View Picker Popover opens with vertical slider and Keep View toggle.
        trial.press(Role::Fold, "List");
        assert!(trial.has(Role::Slider, ""), "{}", trial.dump());
        assert!(trial.has(Role::MenuItemRadio, "Cover Flow"), "{}", trial.dump());
        assert!(trial.has(Role::Button, "Keep this view for this folder"), "{}", trial.dump());
        trial.press(Role::Button, "Keep this view for this folder");
        assert!(trial.app.is_pref_kept(KeepPref::View));
        assert!(trial.has(Role::Button, "Forget this folder's view"), "{}", trial.dump());

        // Cover Flow mode renders caption, media filters, and supports resize double-click reset.
        trial.press(Role::MenuItemRadio, "Cover Flow");
        assert_eq!(trial.app.here().view(), ViewMode::CoverFlow);
        assert!(trial.has(Role::Button, "All files"), "{}", trial.dump());
        assert!(trial.has(Role::Button, "Photos and videos"), "{}", trial.dump());
        assert!(trial.has(Role::Button, "Photos"), "{}", trial.dump());
        trial.app.flow_height = Some(240.0);
        trial.run();
        // Double-clicking the 8px handle just below the 240px Cover Flow pane resets height to 330px.
        trial.double_click(Point { x: 200.0, y: 244.0 });
        assert_eq!(trial.app.flow_height, None);
        assert_eq!(Settings::current().flow_height, 330.0);

        // Empty folder state renders cleanly without panic.
        let empty = root.join("alpha");
        trial.app.navigate(empty, true);
        trial.app.set_view(ViewMode::Details);
        trial.run();
        assert_eq!(trial.app.row_count(), 0);

        // Recycle Bin column headers switch to Original location & Date deleted.
        trial.app.navigate(PathBuf::from(fs::RECYCLE_BIN), true);
        trial.run();
        let bin_dump = trial.dump();
        assert!(bin_dump.contains("ColumnHeader \"Original location\""), "{bin_dump}");
        assert!(bin_dump.contains("ColumnHeader \"Date deleted\""), "{bin_dump}");

        // Preview pane displays Recycle Bin origin & deleted metadata.
        trial.app.here_mut().listed.clear();
        trial.app.here_mut().listed.push(
            Entry {
                name: "gone.txt".into(),
                dir: fs::empty_dir(),
                is_dir: false,
                hidden: false,
                size: 42,
                modified_ticks: 0,
                ext: "txt".into(),
                attrs: 0,
                extra: None,
            }
            .with_extra(fs::EntryExtra {
                full_path: Some(PathBuf::from(r"C:\$Recycle.Bin\S-1\$R999")),
                origin: Some(Arc::from(Path::new(r"C:\OriginalDir"))),
                folder_size: None,
            }),
        );
        trial.app.here_mut().apply_view();
        trial.app.here_mut().selection.add(0..1);
        let mut preview_trial = Trial::new(trial.app, |app, ui| {
            describe_preview(app, ui);
        });
        preview_trial.resize(320.0, 500.0, 1.0);
        let prev_dump = preview_trial.dump();
        assert!(prev_dump.contains("Original location") && prev_dump.contains("OriginalDir"), "{prev_dump}");
        assert!(prev_dump.contains("Date deleted"), "{prev_dump}");

        Settings::install(Settings::default());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn inline_rename_enter_keeps_open_on_invalid_name_and_blur_dismisses_cleanly() {
        let _guard = crate::taut_ui::tests::lock_settings();
        Settings::install(Settings::default());
        let root = make_dir("rename");
        let mut trial = Trial::new(Browser::new(root.clone()), |app, ui| {
            app.sync_settings();
            ui.column().grow().open();
            let out = describe_file_view(app, ui, None);
            describe_status_bar(app, ui);
            ui.close();
            if let Some(true) = out.rename_commit {
                app.commit_rename(true);
                ui.rerun();
            } else if let Some(false) = out.rename_commit {
                app.here_mut().rename = None;
                ui.rerun();
            }
        });
        trial.resize(900.0, 480.0, 1.0);

        let a_entry = trial.app.here().entries_iter().find(|e| e.name.as_ref() == "a.txt").unwrap().clone();
        trial.app.here_mut().start_rename(&a_entry);
        trial.run();
        assert!(trial.app.rename().is_some());

        // Enter on an invalid name keeps rename open and shows error banner in status bar.
        trial.fill("Name", "bad:name");
        trial.key("Enter");
        assert!(trial.app.rename().is_some(), "Enter on invalid name should keep editor open");
        assert!(trial.app.error_banner.is_some(), "invalid name should set status bar error banner");

        // Blurring the rename editor (clicking empty table background) dismisses cleanly.
        let table_rect = trial.find(Role::Table, "").rect;
        trial.click(Point { x: table_rect.x + 30.0, y: table_rect.y + table_rect.h - 20.0 });
        assert!(trial.app.rename().is_none(), "blur on invalid name must dismiss cleanly");

        Settings::install(Settings::default());
        let _ = std::fs::remove_dir_all(&root);
    }
}
