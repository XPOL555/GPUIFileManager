//! Window chrome: custom frameless Windows 11 titlebar, tab strip with live reordering,
//! spring-animated sidebar with overlay resize handle, address bar with breadcrumbs,
//! inline path editor + autocomplete popover, and filter box.

use std::cell::Cell;
use std::path::{Path, PathBuf};

use taut::{Align, Color, Cursor, Flow, Key, Length, Mods, Role, Selection, Spring, Ui};

use crate::assets::AppIcon;
use crate::dnd::{SpotKey, Target};
use crate::fs::{self, Entry};
use crate::i18n;
use crate::icons::{self, IconSize};
use crate::settings::Settings;
use crate::taut_host::WindowCommand;

use super::overlays::offer_menu;
use super::{
    Browser, MenuKind, SIDEBAR_DEFAULT, SIDEBAR_MAX, SIDEBAR_MIN, TAB_BAR_HEIGHT, TAB_DRAG, TITLEBAR_HEIGHT, crumbs,
    drive_label, drop_over, picture_of, same_path, zone_of,
};

pub(super) enum PlaceAction {
    Open(PathBuf),
    Tab(PathBuf),
}

pub(super) struct AddressBarOut {
    pub(super) path_focused: bool,
    pub(super) path_enter: bool,
    pub(super) filter_focused: bool,
}

thread_local! {
    /// Tracks whether the inline path editor has actually received focus yet, so blur only fires after focus arrives.
    static PATH_WAS_FOCUSED: Cell<u64> = const { Cell::new(0) };
}

/// Draws a 16×16 native Windows shell folder icon, falling back to `AppIcon::Folder`.
fn draw_folder_icon(app: &mut Browser, ui: &mut Ui, path: &Path, fallback_color: Color) {
    let entry = Entry::folder(path);
    match icons::icon_bitmap(&entry, IconSize::Small) {
        Some(bitmap) => {
            let picture = picture_of(app, ui, &bitmap);
            ui.el().picture(picture).size(16.0, 16.0).show();
        }
        None => {
            app.icons.draw(ui, AppIcon::Folder, 16.0, fallback_color);
        }
    }
}

struct GhostBtn<'a> {
    key: &'a str,
    icon: AppIcon,
    selected: bool,
    enabled: bool,
    role: Role,
    state_on: Option<bool>,
    name: &'a str,
    tooltip: &'a str,
}

/// Reusable 24×24 ghost icon button (14px icon) matching `gpui-component`'s `Button::ghost().small()`.
fn ghost_icon_btn(app: &mut Browser, ui: &mut Ui, btn: GhostBtn<'_>) -> taut::Response {
    let p = app.palette;
    ui.with_enabled(btn.enabled, |ui| {
        let id = ui.id(btn.key);
        let state = ui.press(id);
        if btn.enabled && state.hovered {
            ui.set_cursor(Cursor::Hand);
        }
        let fill = if !btn.enabled {
            Color::NONE
        } else if state.pressed {
            p.secondary_active
        } else if btn.selected || state.hovered {
            p.accent_bg
        } else {
            Color::NONE
        };
        let ink = if !btn.enabled {
            p.muted_fg.with_alpha(0.4)
        } else if btn.selected {
            p.accent_fg
        } else {
            p.fg
        };
        ui.row()
            .key(btn.key)
            .size(24.0, 24.0)
            .align(Align::Center, Align::Center)
            .fill(fill)
            .radius(6.0)
            .sense()
            .focusable()
            .open();
        app.icons.draw(ui, btn.icon, 14.0, ink);
        ui.close();
        ui.tell(&state, btn.role, btn.state_on, btn.name);
        if btn.enabled && !btn.tooltip.is_empty() {
            ui.tooltip(&state, btn.tooltip);
        }
        state
    })
}

/// One row inside the App Menu dropdown (`Settings` / `About`).
fn app_menu_row(app: &mut Browser, ui: &mut Ui, key: &str, icon: AppIcon, label: &str) -> taut::Response {
    let p = app.palette;
    let id = ui.id(key);
    let state = ui.press(id);
    if state.hovered {
        ui.set_cursor(Cursor::Hand);
    }
    let fill = if state.hovered || state.focused { p.accent_bg } else { Color::NONE };
    ui.row()
        .key(key)
        .w(Length::Grow(1.0))
        .h(Length::Px(28.0))
        .pad((8.0, 0.0))
        .gap(8.0)
        .align(Align::Start, Align::Center)
        .fill(fill)
        .radius(4.0)
        .sense()
        .focusable()
        .open();
    app.icons.draw(ui, icon, 14.0, p.popover_fg);
    ui.text(label, ui.theme.font, p.popover_fg);
    ui.close();
    ui.tell(&state, Role::MenuItem, None, label);
    state
}

/// Custom 34px frameless Windows 11 titlebar:
/// vertical gradient, 1px bottom border, left cluster (App Menu, Sidebar Toggle, Logo, Title),
/// draggable caption spacer, and right Windows 11 34×34 window controls.
pub(super) fn describe_titlebar(app: &mut Browser, ui: &mut Ui) {
    let p = app.palette;
    let s = i18n::strings();

    let bar = ui
        .row()
        .w(Length::Grow(1.0))
        .h(Length::Px(TITLEBAR_HEIGHT))
        .gradient(p.title_bar_top, p.title_bar_bottom)
        .border_sides(p.title_bar_border, (0.0, 0.0, 0.0, 1.0))
        .pad((4.0, 0.0, 0.0, 0.0))
        .align(Align::Start, Align::Center)
        .sense()
        .open();
    app.titlebar_rects.bar = bar.rect;

    // Left cluster (gap 2px): Menu, Sidebar Toggle, 16px vector logo (6px left margin), "FileManager"
    ui.row().gap(2.0).align(Align::Start, Align::Center).open();

    // 1. App Menu button (24×24, ghost hover, AppIcon::Menu 14px, opens 180px dropdown)
    let menu_btn = ghost_icon_btn(
        app,
        ui,
        GhostBtn {
            key: "app-menu",
            icon: AppIcon::Menu,
            selected: app.app_menu_open,
            enabled: true,
            role: Role::Fold,
            state_on: Some(app.app_menu_open),
            name: s.menu,
            tooltip: s.menu,
        },
    );
    app.titlebar_rects.interactive.push(menu_btn.rect);
    if menu_btn.clicked {
        if app.app_menu_open {
            ui.close_popup();
            app.app_menu_open = false;
        } else {
            ui.open_popup(menu_btn.id, menu_btn.rect);
            app.app_menu_open = true;
        }
        ui.rerun();
    }
    let menu_open = ui.popup(menu_btn.id);
    app.app_menu_open = menu_open;
    if menu_open {
        let step = ui.key(Key::Down, Mods::NONE) as i8 - ui.key(Key::Up, Mods::NONE) as i8;
        if step != 0 {
            ui.move_focus(step > 0);
        }
        let menu_box = ui
            .column()
            .min(180.0, 0.0)
            .pad(4.0)
            .gap(2.0)
            .fill(p.popover)
            .border(p.border, 1.0)
            .radius(6.0)
            .shadow(12.0)
            .sense()
            .open();
        ui.tell(&menu_box, Role::Menu, None, "");
        if app_menu_row(app, ui, "menu-settings", AppIcon::Settings, s.settings).clicked {
            ui.close_popup();
            app.open_settings();
            ui.rerun();
        }
        if app_menu_row(app, ui, "menu-about", AppIcon::Info, s.about).clicked {
            ui.close_popup();
            app.app_menu_open = false;
            app.about_open = true;
            app.settings_open = false;
            ui.rerun();
        }
        ui.close();
    }

    // 2. Sidebar toggle button (24×24, ghost hover, selected bg when expanded)
    let sidebar_btn = ghost_icon_btn(
        app,
        ui,
        GhostBtn {
            key: "toggle-sidebar",
            icon: AppIcon::PanelLeft,
            selected: !app.sidebar_collapsed,
            enabled: true,
            role: Role::Button,
            state_on: Some(!app.sidebar_collapsed),
            name: s.toggle_sidebar,
            tooltip: s.toggle_sidebar,
        },
    );
    app.titlebar_rects.interactive.push(sidebar_btn.rect);
    if sidebar_btn.clicked {
        app.toggle_sidebar();
        ui.rerun();
    }

    // 3. Full-color vector logo (16×16, 6px left margin)
    ui.row().pad((6.0, 0.0, 4.0, 0.0)).align(Align::Center, Align::Center).open();
    app.icons.draw_logo(ui, 16.0);
    ui.close();

    // 4. App title label (12px muted)
    ui.text("FileManager", ui.theme.small_font, p.muted_fg);

    ui.close(); // Left cluster

    // Center draggable caption spacer
    ui.spacer();

    // Right Windows 11 window controls (34×34 each) via taut's built-in WindowControls.
    let controls = ui
        .window_controls()
        .size(TITLEBAR_HEIGHT, TITLEBAR_HEIGHT)
        .intercept_close(true)
        .show();
    app.titlebar_rects.min_btn = controls.minimize.rect;
    app.titlebar_rects.max_btn = controls.maximize.rect;
    app.titlebar_rects.close_btn = controls.close.rect;
    if controls.minimize.clicked {
        app.window_cmd = Some(WindowCommand::Minimize);
        ui.rerun();
    }
    if controls.maximize.clicked {
        app.window_cmd = Some(WindowCommand::ToggleMaximize);
        ui.rerun();
    }
    if controls.close.clicked {
        app.window_cmd = Some(WindowCommand::Close);
        ui.rerun();
    }

    ui.close(); // Titlebar row
    ui.set_title_bar(&bar);
}

/// Incoming cross-window tab landing placeholder on the tab strip.
fn describe_incoming_tab(app: &mut Browser, ui: &mut Ui, title: &str) {
    let p = app.palette;
    ui.row()
        .h(Length::Px(28.0))
        .max(220.0, 28.0)
        .pad((12.0, 0.0))
        .gap(8.0)
        .align(Align::Start, Align::Center)
        .fill(p.bg.with_alpha(0.7))
        .border(p.drag_border, 1.0)
        .radius(6.0)
        .shrink(1)
        .open();
    app.icons.draw(ui, AppIcon::Folder, 14.0, p.drag_border);
    let font = ui.theme.font;
    ui.el().text(title, font, p.fg).shrink(1).show();
    ui.close();
}

/// Single-row 36px tab strip inside the right column (to the right of the sidebar).
pub(super) fn describe_tabs(app: &mut Browser, ui: &mut Ui) {
    let p = app.palette;
    let s = i18n::strings();
    let tabs_meta: Vec<(u64, String, PathBuf, bool)> = app
        .tabs
        .iter()
        .enumerate()
        .map(|(ix, tab)| (tab.id, tab.title(), tab.folder.clone(), ix == app.active))
        .collect();
    let closable = tabs_meta.len() > 1;
    let mut switched = None;
    let mut closed = None;
    let mut any_tab_pressed = false;
    let mut dragging_now: Option<(usize, u64)> = None;
    app.tab_bounds.clear();

    let strip_bg = if app.incoming.is_some() { p.drop_target } else { p.tab_bar };
    let strip = ui
        .row()
        .w(Length::Grow(1.0))
        .h(Length::Px(TAB_BAR_HEIGHT))
        .pad((4.0, 4.0))
        .gap(4.0)
        .fill(strip_bg)
        .border_sides(p.border, (0.0, 0.0, 0.0, 1.0))
        .align(Align::Start, Align::Center)
        .clip()
        .sense()
        .open();
    ui.tell(&strip, Role::Tabs, None, "");
    app.tab_strip = (strip.rect.x, strip.rect.y, strip.rect.w, strip.rect.h);
    app.tab_strip_rect = Some(strip.rect);

    let incoming = app.incoming.clone();
    for (ix, (id, title, folder, active)) in tabs_meta.iter().enumerate() {
        if incoming.as_ref().is_some_and(|(_, at)| *at == ix) {
            describe_incoming_tab(app, ui, &incoming.as_ref().unwrap().0);
        }

        let over = drop_over(app, &SpotKey::Tab(ix));
        let tab_id = ui.id(*id);
        let tab = ui.press(tab_id);
        any_tab_pressed |= tab.pressed;

        // Track tab drag via `drag_delta` without creating a duplicate taut ghost layer:
        // `taut_host` renders the native floating preview window.
        let mut lifted = app.tab_drag == Some(*id);
        if let Some((gone, _)) = ui.drag_delta(&tab, [0.0; 4])
            && (lifted || gone.x.abs().max(gone.y.abs()) > 4.0)
        {
            app.tab_drag = Some(*id);
            lifted = true;
            dragging_now = Some((ix, *id));
            ui.follow_pointer();
        }

        if tab.hovered {
            ui.set_cursor(if lifted { Cursor::Move } else { Cursor::Hand });
        }

        let (fill, border_col) = if over {
            (p.drop_target, p.drag_border)
        } else if lifted {
            (p.bg, p.primary)
        } else if tab.hovered {
            (p.accent_bg, Color::NONE)
        } else if *active {
            (p.bg, Color::NONE)
        } else {
            (Color::NONE, Color::NONE)
        };

        let mut tab_el = ui
            .row()
            .key(*id)
            .h(Length::Px(28.0))
            .max(220.0, 28.0)
            .pad((12.0, 4.0, if closable { 4.0 } else { 12.0 }, 4.0))
            .gap(8.0)
            .align(Align::Start, Align::Center)
            .fill(fill)
            .border(border_col, 1.0)
            .radius(6.0)
            .shrink(1)
            .sense()
            .focusable();
        if lifted {
            tab_el = tab_el.shadow(8.0);
        }
        let tab = tab_el.open();
        ui.tell(&tab, Role::Tab, Some(*active), title);
        ui.tell_position(ix + 1, tabs_meta.len());

        draw_folder_icon(app, ui, folder, p.muted_fg);
        let font = ui.theme.font;
        ui.el().text(title, font, p.fg).shrink(1).show();

        if closable {
            let close_hint = (s.close_tab)(title);
            let close_id = ui.id(("close-tab", *id));
            let close = ui.press(close_id);
            if close.hovered {
                ui.set_cursor(Cursor::Hand);
            }
            let c_fill = if close.pressed {
                p.secondary_active
            } else if close.hovered {
                p.secondary_hover
            } else {
                Color::NONE
            };
            ui.row()
                .key(("close-tab", *id))
                .size(20.0, 20.0)
                .align(Align::Center, Align::Center)
                .fill(c_fill)
                .radius(4.0)
                .sense()
                .focusable()
                .open();
            app.icons.draw(ui, AppIcon::Close, 12.0, if close.hovered { p.fg } else { p.muted_fg });
            ui.close();
            ui.tell(&close, Role::Button, None, &close_hint);
            ui.tell_separately(&close);
            ui.tooltip(&close, &close_hint);
            if close.clicked || close.middle_clicked {
                closed = Some(ix);
            }
        }
        ui.close(); // Tab row

        app.tab_bounds.push((tab.rect.x, tab.rect.y, tab.rect.w, tab.rect.h));
        zone_of(app, &tab, SpotKey::Tab(ix), folder.clone(), 2);

        if closable && tab.middle_clicked {
            closed = Some(ix);
        }
        if tab.clicked && closed != Some(ix) && !lifted {
            switched = Some(ix);
        }
    }

    if incoming.as_ref().is_some_and(|(_, at)| *at >= tabs_meta.len()) {
        describe_incoming_tab(app, ui, &incoming.as_ref().unwrap().0);
    }

    // `+` New tab button (24×24 ghost icon button)
    let new_tab = ghost_icon_btn(
        app,
        ui,
        GhostBtn {
            key: "new-tab",
            icon: AppIcon::Plus,
            selected: false,
            enabled: true,
            role: Role::Button,
            state_on: None,
            name: s.new_tab,
            tooltip: s.new_tab,
        },
    );
    if new_tab.clicked {
        app.new_tab();
        ui.rerun();
    }

    ui.close(); // Tab strip

    // Live tab reordering on mouse move as cursor crosses sibling tab centers.
    // Wait until laid-out `tab_bounds` match the current left-to-right order so a catch-up
    // rerun pass after `move_tab` never compares stale pre-swap rects and ping-pongs.
    let mut live_moved = false;
    let bounds_ordered = app.tab_bounds.windows(2).all(|w| w[0].2 > 0.0 && w[1].2 > 0.0 && w[0].0 < w[1].0);
    if let Some((from, _)) = dragging_now {
        if bounds_ordered && let Some(ptr) = ui.pointer() {
            let in_strip = strip.rect.is_empty() || strip.rect.contains(ptr);
            if in_strip {
                let to = app
                    .tab_bounds
                    .iter()
                    .take(tabs_meta.len())
                    .enumerate()
                    .filter(|&(i, &(tx, _, tw, _))| {
                        if i == from || tw <= 0.0 {
                            return false;
                        }
                        let center = tx + tw * 0.5;
                        if i > from { center - 1.0 <= ptr.x } else { center + 1.0 < ptr.x }
                    })
                    .count()
                    .min(tabs_meta.len().saturating_sub(1));
                if to != from {
                    app.move_tab(from, to);
                    live_moved = true;
                    ui.rerun();
                }
            }
        }
    } else if !any_tab_pressed && app.hwnd == 0 && app.tab_drag.is_some() {
        // Headless `Trial` tests have no `taut_host` `WM_LBUTTONUP` handler; clear drag on release.
        app.tab_drag = None;
        ui.rerun();
    }

    if !live_moved {
        if let Some(ix) = closed {
            app.close_tab(ix);
            ui.rerun();
        } else if let Some(ix) = switched {
            app.switch_tab(ix);
            ui.rerun();
        }
    }
}

fn note_place(action: &mut Option<PlaceAction>, row: &taut::Response, path: PathBuf) {
    if row.middle_clicked || row.double_clicked {
        *action = Some(PlaceAction::Tab(path));
    } else if row.clicked {
        *action = Some(PlaceAction::Open(path));
    }
}

fn place_row(
    app: &mut Browser,
    ui: &mut Ui,
    path: &Path,
    label: &str,
    picked: bool,
    dragging_fav: bool,
) -> taut::Response {
    let p = app.palette;
    let over = drop_over(app, &SpotKey::Sidebar(path.to_path_buf()));
    let id = ui.id(path);
    let row = ui.press(id);
    let fav_over = dragging_fav && ui.pointer().is_some_and(|pt| row.rect.contains(pt));
    if row.hovered {
        ui.set_cursor(Cursor::Hand);
    }
    let (fill, border_col) = if over {
        (p.drop_target, p.drag_border)
    } else if fav_over {
        (p.drop_target, Color::NONE)
    } else if picked {
        (p.accent_bg, Color::NONE)
    } else if row.hovered {
        (p.accent_hover, Color::NONE)
    } else {
        (Color::NONE, Color::NONE)
    };

    let row = ui
        .row()
        .key(path)
        .w(Length::Grow(1.0))
        .pad((8.0, 4.0))
        .gap(8.0)
        .align(Align::Start, Align::Center)
        .fill(fill)
        .border(border_col, 1.0)
        .radius(6.0)
        .sense()
        .focusable()
        .open();
    ui.tell(&row, Role::Row, Some(picked), label);
    draw_folder_icon(app, ui, path, p.muted_fg);
    let font = ui.theme.font;
    ui.el().text(label, font, p.fg).shrink(1).show();
    ui.close();
    zone_of(app, &row, SpotKey::Sidebar(path.to_path_buf()), path.to_path_buf(), 2);
    row
}

/// Full-height left sidebar: spring collapse animation, accordion Favorites & Drives,
/// Recycle Bin bottom section, and 5px overlay resize handle.
pub(super) fn describe_sidebar(app: &mut Browser, ui: &mut Ui) -> Option<PlaceAction> {
    let p = app.palette;
    let s = i18n::strings();

    let open = if app.hwnd == 0 {
        if app.sidebar_collapsed { 0.0 } else { 1.0 }
    } else {
        ui.spring(ui.id("sidebar-open"), if app.sidebar_collapsed { 0.0 } else { 1.0 }, Spring::SNAPPY)
            .clamp(0.0, 1.0)
    };
    let visible_w = (app.sidebar_width * open).max(0.0);
    if visible_w < 1.0 {
        return None;
    }

    let current = app.folder().clone();
    let favorites = app.favorites();
    let labels: Vec<String> = favorites.iter().map(|path| app.favorite_label(path)).collect();
    let drives = app.drives.clone();
    let mut action = None;
    let mut favorites_open = app.favorites_open;
    let mut drives_open = app.drives_open;

    // Outer spring-width clip box + 1px right border when open
    let mut outer = ui
        .column()
        .w(Length::Px(visible_w))
        .h(Length::Grow(1.0))
        .clip()
        .fill(p.sidebar);
    if open >= 0.99 {
        outer = outer.border_sides(p.sidebar_border, (0.0, 0.0, 1.0, 0.0));
    }
    outer.open();

    // Fixed-width inner sidebar column (slides cleanly under clip without reflowing)
    ui.column().w(Length::Px(app.sidebar_width)).h(Length::Grow(1.0)).open();

    // Scrollable Favorites & Drives sections
    ui.column().grow().scroll().pad(4.0).gap(2.0).open();

    // --- Favorites accordion heading ---
    let heading_over = drop_over(app, &SpotKey::Favorites);
    let fav_heading_id = ui.id("favorites-heading");
    let fav_heading = ui.press(fav_heading_id);
    if fav_heading.hovered {
        ui.set_cursor(Cursor::Hand);
    }
    let fav_heading = ui
        .row()
        .key("favorites-heading")
        .w(Length::Grow(1.0))
        .min(0.0, 26.0)
        .pad((8.0, 4.0))
        .gap(8.0)
        .align(Align::Start, Align::Center)
        .radius(6.0)
        .fill(if heading_over { p.drop_target } else { Color::NONE })
        .sense()
        .focusable()
        .open();
    ui.text(s.favorites, ui.theme.small_font.bold(), p.muted_fg);
    ui.spacer();
    if app.dragging_folders {
        let badge_ink = if heading_over { p.fg } else { p.muted_fg };
        ui.row()
            .gap(4.0)
            .pad((8.0, 2.0))
            .align(Align::Center, Align::Center)
            .radius(6.0)
            .border(p.drag_border, 1.0)
            .fill(if heading_over { p.drop_target } else { Color::NONE })
            .open();
        app.icons.draw(ui, AppIcon::Plus, 12.0, badge_ink);
        ui.text(s.favorites_drop, ui.theme.small_font, badge_ink);
        ui.close();
    }
    app.icons.draw(
        ui,
        if favorites_open { AppIcon::ChevronDown } else { AppIcon::ChevronRight },
        12.0,
        p.muted_fg,
    );
    ui.close();
    ui.tell(&fav_heading, Role::Fold, Some(favorites_open), s.favorites);
    zone_of(app, &fav_heading, SpotKey::Favorites, Target::Favorites, 3);
    if fav_heading.clicked {
        favorites_open = !favorites_open;
    }

    let dragging_fav = ui.drag_payload().is_some_and(|payload| payload & TAB_DRAG == 0);
    app.fav_drag_over = None;
    if favorites_open {
        for (ix, (path, label)) in favorites.iter().zip(labels.iter()).enumerate() {
            let row = place_row(app, ui, path, label, same_path(path, &current), dragging_fav);
            if dragging_fav && ui.pointer().is_some_and(|pt| row.rect.contains(pt)) {
                app.fav_drag_over = Some(ix);
            }
            if ui.drag_source(&row, ix as u64 + 1) {
                if !dragging_fav {
                    ui.rerun();
                }
                ui.row()
                    .pad((8.0, 2.0))
                    .gap(6.0)
                    .align(Align::Start, Align::Center)
                    .fill(p.popover)
                    .border(p.border, 1.0)
                    .radius(6.0)
                    .open();
                ui.text(label, ui.theme.font, p.popover_fg);
                ui.close();
                ui.close();
            }
            if let Some(from) = ui.dropped(&row).filter(|from| from & TAB_DRAG == 0) {
                app.move_favorite(from as usize - 1, ix);
                app.fav_drag_over = None;
                ui.rerun();
            } else if ui.drag_payload().is_none() {
                note_place(&mut action, &row, path.clone());
            }
            offer_menu(app, ui, &row, MenuKind::Sidebar { path: path.clone(), favorite: true }, true);
        }
    }

    // 1px horizontal divider between Favorites and Drives
    ui.row().w(Length::Grow(1.0)).pad((4.0, 3.0)).open();
    ui.el().w(Length::Grow(1.0)).h(Length::Px(1.0)).fill(p.border).show();
    ui.close();

    // --- Drives accordion heading ---
    let drives_heading_id = ui.id("drives-heading");
    let drives_heading = ui.press(drives_heading_id);
    if drives_heading.hovered {
        ui.set_cursor(Cursor::Hand);
    }
    let drives_heading = ui
        .row()
        .key("drives-heading")
        .w(Length::Grow(1.0))
        .min(0.0, 26.0)
        .pad((8.0, 4.0))
        .gap(8.0)
        .align(Align::Start, Align::Center)
        .radius(6.0)
        .sense()
        .focusable()
        .open();
    ui.text(s.drives, ui.theme.small_font.bold(), p.muted_fg);
    ui.spacer();
    app.icons.draw(
        ui,
        if drives_open { AppIcon::ChevronDown } else { AppIcon::ChevronRight },
        12.0,
        p.muted_fg,
    );
    ui.close();
    ui.tell(&drives_heading, Role::Fold, Some(drives_open), s.drives);
    if drives_heading.clicked {
        drives_open = !drives_open;
    }

    if drives_open {
        for drive in &drives {
            let label = drive_label(drive);
            let row = place_row(app, ui, &drive.root, &label, same_path(&drive.root, &current), false);
            note_place(&mut action, &row, drive.root.clone());
            offer_menu(app, ui, &row, MenuKind::Sidebar { path: drive.root.clone(), favorite: false }, true);
            if drive.total > 0 {
                let used = (1.0 - drive.free as f32 / drive.total as f32).clamp(0.0, 1.0);
                let bar = if used > 0.9 { p.danger } else { p.primary };
                // Single 3px continuous track with nested pill fill (no pinched double-pill split)
                ui.row().w(Length::Grow(1.0)).pad((32.0, 0.0, 8.0, 4.0)).open();
                ui.row().w(Length::Grow(1.0)).h(Length::Px(3.0)).fill(p.muted).radius(1.5).clip().open();
                if used > 0.0 {
                    ui.el().w(Length::Grow(used)).h(Length::Px(3.0)).fill(bar).radius(1.5).show();
                }
                if used < 1.0 {
                    ui.el().w(Length::Grow(1.0 - used)).h(Length::Px(3.0)).show();
                }
                ui.close();
                ui.close();
            }
        }
    }

    ui.close(); // Scrollable content

    // --- Recycle Bin bottom section ---
    let bin = PathBuf::from(fs::RECYCLE_BIN);
    ui.column()
        .w(Length::Grow(1.0))
        .pad(4.0)
        .border_sides(p.sidebar_border, (0.0, 1.0, 0.0, 0.0))
        .open();
    let row = place_row(app, ui, &bin, s.recycle_bin, same_path(&bin, &current), false);
    note_place(&mut action, &row, bin.clone());
    offer_menu(app, ui, &row, MenuKind::Sidebar { path: bin, favorite: false }, false);
    ui.close();

    ui.close(); // Inner fixed-width column
    ui.close(); // Outer spring clip box

    if favorites_open != app.favorites_open || drives_open != app.drives_open {
        app.favorites_open = favorites_open;
        app.drives_open = drives_open;
        Settings::apply(|s| {
            s.favorites_open = favorites_open;
            s.drives_open = drives_open;
        });
    }

    // --- 5px Overlay Resize Handle (0 layout width, straddles right edge of sidebar) ---
    if !app.sidebar_collapsed && open >= 0.99 && !app.dialog_open() && !app.app_menu_open {
        let win_h = ui.size().h;
        let handle_h = (win_h - TITLEBAR_HEIGHT).max(0.0);
        if handle_h > 0.0 {
            ui.pin_with(Align::Start, Align::Start, |ui| {
                ui.el().flow(Flow::Stack).size(0.0, 0.0).open();
                let handle_id = ui.id("sidebar-resize");
                let handle = ui.interact(handle_id);
                if handle.hovered || handle.pressed {
                    ui.set_cursor(Cursor::ResizeX);
                }
                if handle.double_clicked {
                    app.sidebar_width = SIDEBAR_DEFAULT;
                    app.sidebar_resizing = None;
                    Settings::apply(|s| s.sidebar_width = SIDEBAR_DEFAULT);
                    ui.rerun();
                } else if let Some((gone, caught)) = ui.drag_delta(&handle, [app.sidebar_width, 0.0, 0.0, 0.0]) {
                    let next = (caught[0] + gone.x).clamp(SIDEBAR_MIN, SIDEBAR_MAX);
                    if (next - app.sidebar_width).abs() > 0.01 {
                        app.sidebar_width = next;
                        ui.rerun();
                    }
                    app.sidebar_resizing = Some(app.sidebar_width);
                } else if let Some(final_w) = app.sidebar_resizing.take() {
                    let save_w = final_w.clamp(SIDEBAR_MIN, SIDEBAR_MAX);
                    app.sidebar_width = save_w;
                    Settings::apply(|s| s.sidebar_width = save_w);
                }
                let handle_fill = if handle.pressed || app.sidebar_resizing.is_some() {
                    p.drag_border
                } else if handle.hovered {
                    p.drag_border.with_alpha(0.6)
                } else {
                    Color::NONE
                };
                ui.el()
                    .key("sidebar-resize")
                    .offset((visible_w - 2.0).max(0.0).round(), TITLEBAR_HEIGHT)
                    .size(5.0, handle_h)
                    .fill(handle_fill)
                    .sense()
                    .show();
                ui.close();
            });
        }
    }

    action
}

/// Formats a completion path for the autocomplete dropdown: drive label for drives, folder name otherwise.
fn suggestion_label(app: &Browser, path: &Path) -> String {
    app.drives
        .iter()
        .find(|d| same_path(&d.root, path))
        .map(drive_label)
        .unwrap_or_else(|| {
            path.file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| path.to_string_lossy().into_owned())
        })
}

/// Address bar: Back / Forward / Up / Refresh navigation buttons, interactive breadcrumbs
/// (or inline editable path with styled autocomplete popover), and 220px filter box.
pub(super) fn describe_address_bar(app: &mut Browser, ui: &mut Ui) -> AddressBarOut {
    let p = app.palette;
    let s = i18n::strings();

    ui.row()
        .w(Length::Grow(1.0))
        .pad((8.0, 4.0))
        .gap(4.0)
        .fill(p.bg)
        .border_sides(p.border, (0.0, 0.0, 0.0, 1.0))
        .align(Align::Start, Align::Center)
        .open();

    // Navigation buttons: Back, Forward, Up, Refresh (24×24 ghost icon buttons, 14px Lucide icons)
    let can_back = !app.here().back.is_empty();
    if ghost_icon_btn(
        app,
        ui,
        GhostBtn {
            key: "nav-back",
            icon: AppIcon::ArrowLeft,
            selected: false,
            enabled: can_back,
            role: Role::Button,
            state_on: None,
            name: "Back",
            tooltip: "Back",
        },
    )
    .clicked
    {
        app.go_back();
        ui.rerun();
    }
    let can_forward = !app.here().forward.is_empty();
    if ghost_icon_btn(
        app,
        ui,
        GhostBtn {
            key: "nav-forward",
            icon: AppIcon::ArrowRight,
            selected: false,
            enabled: can_forward,
            role: Role::Button,
            state_on: None,
            name: "Forward",
            tooltip: "Forward",
        },
    )
    .clicked
    {
        app.go_forward();
        ui.rerun();
    }
    let can_up = fs::parent(app.folder()).is_some();
    if ghost_icon_btn(
        app,
        ui,
        GhostBtn {
            key: "nav-up",
            icon: AppIcon::ArrowUp,
            selected: false,
            enabled: can_up,
            role: Role::Button,
            state_on: None,
            name: "Up",
            tooltip: "Up",
        },
    )
    .clicked
    {
        app.go_up();
        ui.rerun();
    }
    if ghost_icon_btn(
        app,
        ui,
        GhostBtn {
            key: "nav-refresh",
            icon: AppIcon::RefreshCw,
            selected: false,
            enabled: true,
            role: Role::Button,
            state_on: None,
            name: s.refresh,
            tooltip: s.refresh,
        },
    )
    .clicked
    {
        app.refresh();
        ui.rerun();
    }

    let mut path_focused = false;
    let mut path_enter = false;
    if app.here().editing_path {
        // Wrap path input + invisible Tab-catch sentinel in a growing row.
        ui.row().w(Length::Grow(1.0)).align(Align::Start, Align::Center).open();

        let path_box_id = ui.next_id();
        let has_completions = !app.here().completions.is_empty();
        // Intercept Up / Down before `text_box` so they navigate suggestions instead of jumping to line ends.
        if ui.focus() == path_box_id && has_completions {
            let count = app.here().completions.len();
            if ui.key(Key::Down, Mods::NONE) {
                let next = match app.here().suggestion_ix {
                    None => 0,
                    Some(ix) => (ix + 1) % count,
                };
                app.here_mut().suggestion_ix = Some(next);
                ui.rerun();
            } else if ui.key(Key::Up, Mods::NONE) {
                let prev = match app.here().suggestion_ix {
                    None => count - 1,
                    Some(ix) => (ix + count - 1) % count,
                };
                app.here_mut().suggestion_ix = Some(prev);
                ui.rerun();
            }
        }

        let saved_h = ui.theme.control_height;
        ui.theme.control_height = 26.0;
        let bar = ui.text_box(&mut app.here_mut().path, "Path");
        ui.theme.control_height = saved_h;

        // Invisible 0×0 focusable sentinel immediately after the path input catches Tab presses
        // (since taut turns Tab into `move_focus(true)` on regular text boxes).
        let mut tab_accepted = ui.focus() == bar.id && ui.key(Key::Tab, Mods::NONE);
        if has_completions {
            let tab_catch = ui.el().key("path-tab-catch").size(0.0, 0.0).focusable().show();
            if ui.focus() == tab_catch.id && ui.focus_visible() {
                tab_accepted = true;
            }
        }
        ui.close(); // Path input row

        if app.here().focus_path {
            ui.set_focus(bar.id);
            ui.select_all();
            app.here_mut().focus_path = false;
            PATH_WAS_FOCUSED.set(0);
        } else if bar.focused {
            PATH_WAS_FOCUSED.set(bar.id);
        }

        if bar.changed {
            app.request_completions();
        }

        // Tab: accept highlighted (or first) suggestion, append '\', and keep completing inside it.
        if tab_accepted {
            let ix = app.here().suggestion_ix.unwrap_or(0);
            if let Some(choice) = app.here().completions.get(ix).cloned() {
                let mut text = choice.to_string_lossy().into_owned();
                if !text.ends_with(['\\', '/']) {
                    text.push('\\');
                }
                let end = text.len();
                app.here_mut().path = text;
                app.request_completions();
                ui.select_text(bar.id, [end, end]);
                PATH_WAS_FOCUSED.set(bar.id);
                ui.rerun();
            }
        }

        path_focused = bar.focused || tab_accepted;

        // Escape cancels path editing back to breadcrumbs.
        let mut exited = false;
        if path_focused && ui.key(Key::Escape, Mods::NONE) {
            app.here_mut().cancel_edit_path();
            PATH_WAS_FOCUSED.set(0);
            ui.set_focus(0);
            path_focused = false;
            exited = true;
            ui.rerun();
        }

        // Enter navigates to the highlighted suggestion (if any) or the typed path.
        if !exited && path_focused && ui.key(Key::Enter, Mods::NONE) {
            if let Some(choice) =
                app.here().suggestion_ix.and_then(|ix| app.here().completions.get(ix)).cloned()
            {
                app.here_mut().path = choice.to_string_lossy().into_owned();
            }
            PATH_WAS_FOCUSED.set(0);
            path_enter = true;
        }

        // Render styled autocomplete popover below the path input (non-blocking pin layer so focus stays in input).
        let show_popover = !exited
            && !path_enter
            && !bar.rect.is_empty()
            && !app.here().completions.is_empty()
            && (app.here().path.trim() != app.folder().to_string_lossy() || app.here().suggestion_ix.is_some());

        let mut picked_suggestion: Option<PathBuf> = None;
        let mut popover_interacted = false;
        if show_popover {
            let completions = app.here().completions.clone();
            let sel_ix = app.here().suggestion_ix;
            let anchor_x = bar.rect.x.round();
            let anchor_y = (bar.rect.bottom() + 4.0).round();
            let pop_w = bar.rect.w.max(200.0);

            ui.pin_with(Align::Start, Align::Start, |ui| {
                ui.el().flow(Flow::Stack).size(0.0, 0.0).open();
                let pop = ui
                    .column()
                    .offset(anchor_x, anchor_y)
                    .w(Length::Px(pop_w))
                    .pad(4.0)
                    .gap(2.0)
                    .fill(p.popover)
                    .border(p.border, 1.0)
                    .radius(6.0)
                    .shadow(12.0)
                    .sense()
                    .open();
                popover_interacted |= pop.pressed || pop.contains_pointer;

                for (ix, choice) in completions.iter().enumerate() {
                    let label = suggestion_label(app, choice);
                    let row_id = ui.id(("path-suggestion", ix));
                    let row = ui.interact(row_id);
                    if row.hovered {
                        ui.set_cursor(Cursor::Hand);
                    }
                    let fill = if sel_ix == Some(ix) {
                        p.accent_bg
                    } else if row.hovered {
                        p.accent_hover
                    } else {
                        Color::NONE
                    };
                    let row = ui
                        .row()
                        .key(("path-suggestion", ix))
                        .w(Length::Grow(1.0))
                        .pad((8.0, 4.0))
                        .gap(8.0)
                        .align(Align::Start, Align::Center)
                        .fill(fill)
                        .radius(6.0)
                        .sense()
                        .open();
                    draw_folder_icon(app, ui, choice, p.muted_fg);
                    let font = ui.theme.font;
                    ui.el().text(&label, font, p.popover_fg).shrink(1).show();
                    ui.close();
                    ui.tell(&row, Role::MenuItem, Some(sel_ix == Some(ix)), &label);
                    // Act on mouse-down (`pressed`) or `clicked` because clicking blurs the input on press.
                    if row.pressed || row.clicked {
                        picked_suggestion = Some(choice.clone());
                        popover_interacted = true;
                    }
                }
                ui.close(); // Popover column
                ui.close(); // Stack wrapper
            });
        }

        if let Some(dest) = picked_suggestion {
            app.here_mut().cancel_edit_path();
            PATH_WAS_FOCUSED.set(0);
            ui.set_focus(0);
            app.navigate(dest, true);
            path_focused = false;
            ui.rerun();
        } else if !exited && !path_enter && !path_focused && !popover_interacted && PATH_WAS_FOCUSED.get() == bar.id {
            // Blurring the path input exits editing mode back to breadcrumbs.
            app.here_mut().cancel_edit_path();
            PATH_WAS_FOCUSED.set(0);
            ui.rerun();
        }
    } else {
        PATH_WAS_FOCUSED.set(0);
        if let Some(ix) = describe_crumbs(app, ui) {
            let dest = crumbs(app.folder())[ix].1.clone();
            app.navigate(dest, true);
            ui.rerun();
        }
    }

    // --- 220px Filter Box (26px tall, leading 14px Search icon, trailing 12px Close clear button) ---
    let has_filter = !app.here().filter.is_empty();
    ui.el().flow(Flow::Stack).w(Length::Px(220.0)).h(Length::Px(26.0)).open();
    ui.text_margin(22.0, if has_filter { 22.0 } else { 0.0 });
    let saved_h = ui.theme.control_height;
    ui.theme.control_height = 26.0;
    let mut filter = ui.text_box(&mut app.here_mut().filter, s.filter);
    ui.theme.control_height = saved_h;

    // Leading 14px Search icon
    ui.row()
        .size(14.0, 14.0)
        .align(Align::Center, Align::Center)
        .place((Align::Start, Align::Center))
        .offset(8.0, 0.0)
        .open();
    app.icons.draw(ui, AppIcon::Search, 14.0, p.muted_fg);
    ui.close();

    // Trailing 12px clear button when filter is non-empty
    let mut cleared = false;
    if has_filter {
        let clear_id = ui.id("filter-clear");
        let clear = ui.interact(clear_id);
        if clear.hovered {
            ui.set_cursor(Cursor::Hand);
        }
        let c_fill = if clear.pressed {
            p.secondary_active
        } else if clear.hovered {
            p.accent_bg
        } else {
            Color::NONE
        };
        let clear = ui
            .row()
            .key("filter-clear")
            .size(18.0, 18.0)
            .align(Align::Center, Align::Center)
            .fill(c_fill)
            .radius(4.0)
            .place((Align::End, Align::Center))
            .offset(-4.0, 0.0)
            .sense()
            .open();
        app.icons.draw(ui, AppIcon::Close, 12.0, if clear.hovered { p.fg } else { p.muted_fg });
        ui.close();
        ui.tell(&clear, Role::Button, None, "Clear filter");
        if clear.clicked {
            cleared = true;
        }
    }
    ui.close(); // Filter stack

    if app.here().focus_filter {
        ui.set_focus(filter.id);
        ui.select_all();
        app.here_mut().focus_filter = false;
    }

    if cleared || (filter.focused && has_filter && ui.key(Key::Escape, Mods::NONE)) {
        app.here_mut().filter.clear();
        filter.changed = true;
        ui.set_focus(filter.id);
    }

    if filter.changed {
        let keep = app.here().selected_paths();
        app.here_mut().apply_view();
        app.here_mut().restore_selection(&keep);
    }

    let mut filter_focused = filter.focused;
    if filter_focused && ui.key(Key::Enter, Mods::NONE) {
        if app.row_count() > 0 {
            app.here_mut().selection = Selection::default();
            app.here_mut().selection.add(0..1);
            app.here_mut().cursor = Some(0);
            app.here_mut().table.focused_cell = Some([0, 0]);
            app.here_mut().flow_target = 0.0;
            ui.scroll_to_row(0);
        }
        ui.set_focus(0);
        filter_focused = false;
        ui.rerun();
    }

    ui.close(); // Address bar row

    AddressBarOut { path_focused, path_enter, filter_focused }
}

/// Interactive breadcrumb trail for the current folder.
/// Clicking empty space after the crumbs enters inline path edit mode.
pub(super) fn describe_crumbs(app: &mut Browser, ui: &mut Ui) -> Option<usize> {
    let p = app.palette;
    let places = crumbs(app.folder());
    let mut went = None;

    let bar_id = ui.id("breadcrumb");
    let container = ui.interact(bar_id);
    if container.hovered {
        ui.set_cursor(Cursor::Text);
    }
    let container = ui
        .row()
        .key("breadcrumb")
        .w(Length::Grow(1.0))
        .h(Length::Px(26.0))
        .gap(2.0)
        .align(Align::Start, Align::Center)
        .clip()
        .sense()
        .open();

    for (ix, (name, path)) in places.iter().enumerate() {
        if ix > 0 {
            app.icons.draw(ui, AppIcon::ChevronRight, 12.0, p.muted_fg);
        }
        let over = drop_over(app, &SpotKey::Crumb(ix));
        let crumb_id = ui.id(("crumb", ix));
        let crumb = ui.press(crumb_id);
        if crumb.hovered {
            ui.set_cursor(Cursor::Hand);
        }
        let fill = if over {
            p.drop_target
        } else if crumb.pressed {
            p.secondary_active
        } else if crumb.hovered {
            p.accent_bg
        } else {
            Color::NONE
        };
        let border_col = if over { p.drag_border } else { Color::NONE };
        let font = ui.theme.font;
        let crumb = ui
            .el()
            .key(("crumb", ix))
            .text(name, font, p.fg)
            .h(Length::Px(24.0))
            .pad((8.0, 0.0))
            .fill(fill)
            .border(border_col, 1.0)
            .radius(6.0)
            .sense()
            .focusable()
            .show();
        ui.tell(&crumb, Role::Button, None, name);
        zone_of(app, &crumb, SpotKey::Crumb(ix), path.clone(), 2);
        if crumb.clicked {
            went = Some(ix);
        }
    }

    ui.close(); // Breadcrumb row

    if container.clicked && went.is_none() {
        app.here_mut().begin_edit_path();
        app.request_completions();
        ui.rerun();
    }

    went
}

#[cfg(test)]
mod tests {
    use super::*;
    use taut::geom::pt;
    use taut::testing::Trial;

    fn temp_tree(tag: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!("fm-chrome-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("alpha_dir")).unwrap();
        std::fs::create_dir_all(root.join("beta_dir")).unwrap();
        std::fs::write(root.join("readme.txt"), b"hi").unwrap();
        root
    }

    #[test]
    fn titlebar_records_rects_emits_window_commands_and_opens_app_menu() {
        let root = temp_tree("tb");
        let mut trial = Trial::new(Browser::new(root.clone()), |app, ui| {
            app.titlebar_rects.clear();
            ui.column().grow().open();
            describe_titlebar(app, ui);
            ui.close();
        });
        trial.resize(900.0, 240.0, 1.0);

        assert!(!trial.app.titlebar_rects.bar.is_empty());
        assert_eq!(trial.app.titlebar_rects.bar.h, TITLEBAR_HEIGHT);
        assert_eq!(trial.app.titlebar_rects.min_btn.w, TITLEBAR_HEIGHT);
        assert_eq!(trial.app.titlebar_rects.max_btn.w, TITLEBAR_HEIGHT);
        assert_eq!(trial.app.titlebar_rects.close_btn.w, TITLEBAR_HEIGHT);
        assert_eq!(trial.app.titlebar_rects.interactive.len(), 2);

        trial.press(Role::Button, "Minimize");
        assert_eq!(trial.app.window_cmd.take(), Some(WindowCommand::Minimize));
        trial.press(Role::Button, "Maximize");
        assert_eq!(trial.app.window_cmd.take(), Some(WindowCommand::ToggleMaximize));
        trial.press(Role::Button, "Close");
        assert_eq!(trial.app.window_cmd.take(), Some(WindowCommand::Close));

        trial.press(Role::Fold, "Menu");
        assert!(trial.has(Role::MenuItem, "Settings") && trial.has(Role::MenuItem, "About"), "{}", trial.dump());
        trial.press(Role::MenuItem, "Settings");
        assert!(trial.app.settings_open);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn address_bar_crumb_click_tab_complete_blur_and_filter_enter() {
        let _settings = crate::taut_ui::tests::lock_settings();
        let root = temp_tree("addr");
        let mut trial = Trial::new(Browser::new(root.clone()), |app, ui| {
            ui.column().grow().open();
            let out = describe_address_bar(app, ui);
            if out.path_enter {
                app.go_typed_path();
                ui.rerun();
            }
            // Clickable area outside the address bar to test blur
            let _ = ui.el().grow().sense().show();
            ui.close();
        });
        trial.resize(1200.0, 300.0, 1.0);

        // Clicking empty breadcrumb space enters inline path edit mode.
        // The last crumb's right edge moves with the temp path (pid length, 8.3 names),
        // so the click is placed in the gap before the filter box.
        assert!(!trial.app.here().editing_path);
        let last = root.file_name().unwrap().to_string_lossy();
        let crumb = trial.find(Role::Button, &last).rect;
        let filter = trial.find(Role::TextBox, i18n::strings().filter).rect;
        let gap = filter.x - crumb.right();
        assert!(gap > 8.0, "need empty breadcrumb space after the last crumb, gap={gap}\n{}", trial.dump());
        trial.click(pt(crumb.right() + gap * 0.5, crumb.y + crumb.h * 0.5));
        assert!(trial.app.here().editing_path, "clicking empty breadcrumb area should enter edit mode\n{}", trial.dump());

        // Typing a prefix requests completions without auto-navigating.
        let prefix = format!("{}\\alp", root.display());
        trial.fill("Path", &prefix);
        assert_eq!(trial.app.folder(), &root, "typing should not auto-navigate");
        assert!(
            trial.app.here().completions.iter().any(|p| p == &root.join("alpha_dir")),
            "{:?}",
            trial.app.here().completions
        );

        // Tab accepts the highlighted/first suggestion and appends '\'.
        trial.key("Tab");
        assert_eq!(trial.app.here().path, format!("{}\\", root.join("alpha_dir").display()));
        assert!(trial.app.here().editing_path);

        // Clicking outside blurs the path editor back to breadcrumbs.
        trial.click(pt(500.0, 200.0));
        assert!(!trial.app.here().editing_path, "blur should exit edit mode");

        // Filter box: typing filters, Enter selects row 0 and clears focus, clear button resets.
        trial.fill(i18n::strings().filter, "beta");
        assert_eq!(trial.app.row_count(), 1);
        assert!(trial.has(Role::Button, "Clear filter"), "{}", trial.dump());
        trial.key("Enter");
        assert!(trial.app.selection().contains(0));
        assert_eq!(trial.ui.focus(), 0);
        trial.press(Role::Button, "Clear filter");
        assert!(trial.app.here().filter.is_empty());
        assert_eq!(trial.app.row_count(), 3);

        let _ = std::fs::remove_dir_all(&root);
    }
}
