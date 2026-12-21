//! Hosts taut `Ui`s in Win32 windows we own, so the process has real HWNDs
//! for the folder watch, shell dialogs, OLE drop targets, custom frameless
//! Windows 11 chrome, `Win32Presenter` ClearType/GPU presentation, unclipped pop-out menus,
//! and tab drag-and-drop messages.

use std::path::PathBuf;
use std::time::Duration;

use serde::{Deserialize, Serialize};

/// A tab as it moves between windows and instances.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TabCargo {
    pub folder: PathBuf,
    pub back: Vec<PathBuf>,
    pub forward: Vec<PathBuf>,
    pub filter: String,
    pub sort: crate::fs::Sort,
    #[serde(default)]
    pub view: crate::view_mode::ViewMode,
}

/// Hit-test region inside a custom frameless titlebar.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TitlebarHit {
    Client,
    Caption,
    MinButton,
    MaxButton,
    CloseButton,
}

/// Window management command emitted by custom titlebar controls.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WindowCommand {
    Minimize,
    ToggleMaximize,
    Close,
}

/// What releasing a dragged tab at the current cursor position will do.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DropAction {
    /// Over the tab strip of its own window.
    Reorder,
    /// Outside any window of the app (when the source has more than one tab).
    NewWindow,
    /// Over another window of the app.
    MoveTo,
    /// The window's only tab, outside the window: the window follows.
    MoveWindow,
    /// Inside its own window, off the tab strip.
    Cancel,
}

/// Theme colors (`0xRRGGBB`) used to paint the floating tab drag preview window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DragPreviewTheme {
    pub bg: u32,
    pub border: u32,
    pub primary: u32,
    pub text: u32,
    pub muted: u32,
    pub dark: bool,
}

impl Default for DragPreviewTheme {
    fn default() -> Self {
        Self {
            bg: 0x22272e,
            border: 0x373e47,
            primary: 0x4c8dff,
            text: 0xe6edf3,
            muted: 0x8b949e,
            dark: true,
        }
    }
}

/// Request from the app to open or resize an unclipped floating popup window
/// (such as a Windows 11 context menu that can extend past the main window).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PopupRequest {
    /// Anchor point in physical screen pixels (typically `shell::cursor_pos()`).
    pub anchor_x: i32,
    pub anchor_y: i32,
    /// Desired popup size in logical pixels.
    pub width: f32,
    pub height: f32,
}

/// Computed screen placement of an active popup window.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PopupSpec {
    pub screen_x: i32,
    pub screen_y: i32,
    pub width: f32,
    pub height: f32,
    pub flip_up: bool,
}

/// What the host needs from the app besides describing the interface.
pub trait Hosted {
    /// The window exists: store the handle and start any watches.
    fn attach(&mut self, hwnd: isize);
    /// The listed folder changed on disk.
    fn folder_changed(&mut self);
    /// The Recycle Bin changed on disk.
    fn bin_changed(&mut self) {}
    /// Reloads if a pending folder change has settled. True when it listed again.
    fn poll_reload(&mut self) -> bool;
    /// How long until `poll_reload` should run, if a reload is waiting.
    fn reload_in(&self) -> Option<Duration>;
    /// Explorer's own menu, shown after this frame so the nested Win32 loop is not inside `describe`.
    fn take_native_menu(&mut self) -> Option<(PathBuf, Vec<PathBuf>)> {
        None
    }
    /// The native menu closed: list the folder again.
    fn after_native_menu(&mut self) {}
    /// Drop zones recorded while describing, shared with the OLE drop target.
    fn drop_zones(&self) -> crate::dnd::SharedZones {
        crate::dnd::SharedZones::default()
    }
    /// Files to drag out once this frame is done, if a drag just started.
    fn take_file_drag(&mut self) -> Option<Vec<PathBuf>> {
        None
    }
    /// A drop, hover or drag-end from the window's OLE target.
    fn on_hook(&mut self, _event: crate::hooks::HookEvent) {}
    /// A new window the app asked for: its first tab, and where to place it.
    fn take_open_request(&mut self) -> Option<(TabCargo, Option<crate::shell::ScreenPoint>)> {
        None
    }
    /// The tab being dragged, if any: its title and folder.
    fn tab_drag(&self) -> Option<(String, PathBuf)> {
        None
    }
    /// The dragged tab, taken so it can move to another window.
    fn take_dragged_tab(&mut self) -> Option<TabCargo> {
        None
    }
    /// A tab from another window lands here, at `cursor` (screen pixels).
    fn insert_tab(&mut self, _cargo: TabCargo, _cursor: crate::shell::ScreenPoint) {}
    /// A tab from another window is hovering this one.
    fn show_incoming(&mut self, _title: String, _cursor: crate::shell::ScreenPoint) {}
    /// That hover ended.
    fn clear_incoming(&mut self) {}
    /// How many tabs this window holds.
    fn tab_count(&self) -> usize {
        1
    }
    /// The drag ended without leaving this window.
    fn end_tab_drag(&mut self) {}
    /// The frame showing the current listing has been painted.
    fn after_paint(&mut self) {}
    /// Runs the next bench step, if one is due. True when the window should redraw.
    fn poll_bench(&mut self) -> bool {
        false
    }
    /// How long until `poll_bench` should run, if a bench step is waiting.
    fn bench_in(&self) -> Option<Duration> {
        None
    }
    /// The bench asked to close this window.
    fn take_quit(&mut self) -> bool {
        false
    }

    // --- Opt-in Windows 11 chrome, input, drag preview & popup hooks ---

    /// Whether this window draws its own frameless titlebar.
    fn custom_titlebar(&self) -> bool {
        false
    }
    /// Hit-tests a logical client coordinate `(x, y)` inside a custom frameless titlebar.
    fn titlebar_hit(&self, _x: f32, _y: f32) -> TitlebarHit {
        TitlebarHit::Client
    }
    /// Whether the app is currently using a dark theme (drives DWM dark titlebar/border).
    fn is_dark_theme(&self) -> bool {
        true
    }
    /// Takes a pending window command (minimize, toggle maximize, close).
    fn take_window_command(&mut self) -> Option<WindowCommand> {
        None
    }
    /// Logical client rect of the tab strip, used to distinguish tab reorder vs cancel.
    fn tab_strip_rect(&self) -> Option<taut::Rect> {
        None
    }
    /// Mouse XBUTTON1 (`forward == false`) or XBUTTON2 (`forward == true`) pressed.
    fn navigate_button(&mut self, _forward: bool) {}
    /// Colors used to paint the floating tab drag preview window.
    fn drag_preview_theme(&self) -> DragPreviewTheme {
        DragPreviewTheme::default()
    }
    /// Fallback handler for virtual keys not mapped by `taut::platform::Messages`
    /// (such as OEM punctuation keys). Returns `true` if handled.
    fn extra_key_event(&mut self, _vk: u32, _mods: taut::Mods) -> bool {
        false
    }
    /// Requests opening (or resizing/repositioning) an unclipped floating popup window.
    fn popup_request(&mut self) -> Option<PopupRequest> {
        None
    }
    /// Describes the active popup window's UI. Return `true` to keep it open, `false` to close it.
    fn describe_popup(&mut self, _ui: &mut taut::Ui, _flipped_up: bool) -> bool {
        false
    }
    /// Notifies the app that the floating popup window closed (e.g. outside click or deactivation).
    fn popup_closed(&mut self) {}
}

/// Initial title, logical size, and minimum logical size for a hosted window.
#[derive(Clone, Copy, Debug)]
pub struct WindowSpec<'a> {
    pub title: &'a str,
    pub width: f32,
    pub height: f32,
    pub min_width: f32,
    pub min_height: f32,
}

#[cfg(windows)]
pub fn run<A, F, S>(spec: WindowSpec<'_>, app: A, describe: F, spawn: S)
where
    A: Hosted,
    F: FnMut(&mut A, &mut taut::Ui),
    S: FnMut(TabCargo) -> A,
{
    win::run(spec, app, describe, spawn);
}

#[cfg(not(windows))]
pub fn run<A, F, S>(_spec: WindowSpec<'_>, _app: A, _describe: F, _spawn: S)
where
    A: Hosted,
    F: FnMut(&mut A, &mut taut::Ui),
    S: FnMut(TabCargo) -> A,
{
}

#[cfg(windows)]
mod win {
    use super::*;
    use std::cell::{Cell, RefCell};
    use std::ffi::c_void;
    use std::sync::OnceLock;
    use std::time::Instant;

    use taut::geom::{pt, rect, Size};
    use taut::platform::{Messages, SystemClipboard, Win32Presenter};
    use taut::{Button, Cursor, Event, Mods, Renderer, Screen, Ui};

    use windows::Win32::Foundation::{COLORREF, HANDLE, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
    use windows::Win32::Graphics::Dwm::{
        DwmExtendFrameIntoClientArea, DwmSetWindowAttribute, DWMWA_BORDER_COLOR, DWMWA_USE_IMMERSIVE_DARK_MODE,
        DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND,
    };
    use windows::Win32::Graphics::Gdi::{
        BeginPaint, CreateFontW, CreatePen, CreateSolidBrush, DeleteObject, DrawTextW, EndPaint, FillRect, FrameRect,
        GetMonitorInfoW, InvalidateRect, LineTo, MonitorFromWindow, MoveToEx, RoundRect, ScreenToClient, SelectObject,
        SetBkMode, SetTextColor, CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS, DEFAULT_CHARSET, DT_END_ELLIPSIS,
        DT_NOPREFIX, DT_SINGLELINE, DT_VCENTER, FW_NORMAL, FW_SEMIBOLD, HDC, MONITORINFO, MONITOR_DEFAULTTONEAREST,
        OUT_DEFAULT_PRECIS, PAINTSTRUCT, PS_SOLID, TRANSPARENT,
    };
    use windows::Win32::System::DataExchange::COPYDATASTRUCT;
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::System::Threading::{GetCurrentProcessId, INFINITE};
    use windows::Win32::UI::Controls::{MARGINS, WM_MOUSELEAVE};
    use windows::Win32::UI::HiDpi::{
        AdjustWindowRectExForDpi, GetDpiForWindow, GetSystemMetricsForDpi, SetProcessDpiAwarenessContext,
        DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
    };
    use windows::Win32::UI::Input::Ime::{
        ImmGetContext, ImmReleaseContext, ImmSetCandidateWindow, ImmSetCompositionWindow, CANDIDATEFORM, CFS_EXCLUDE,
        CFS_POINT, COMPOSITIONFORM,
    };
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        EnableWindow, GetKeyState, ReleaseCapture, SetCapture, TrackMouseEvent, TME_LEAVE, TME_NONCLIENT,
        TRACKMOUSEEVENT, VK_CONTROL, VK_F4, VK_LBUTTON, VK_MENU, VK_SHIFT, VK_SPACE,
    };
    use windows::Win32::UI::Shell::{
        SHAppBarMessage, ABE_LEFT, ABE_RIGHT, ABE_TOP, ABM_GETSTATE, ABM_GETTASKBARPOS, ABS_AUTOHIDE, APPBARDATA,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetClientRect, GetPropW, GetSystemMetrics,
        GetWindowLongPtrW, GetWindowRect, GetWindowThreadProcessId, IsZoomed, LoadCursorW, LoadIconW, LoadImageW,
        MsgWaitForMultipleObjectsEx, PeekMessageW, PostMessageW, PostQuitMessage, RegisterClassExW, RemovePropW,
        SendMessageTimeoutW, SetCursor, SetPropW, SetWindowLongPtrW, SetWindowPos, ShowWindow, TranslateMessage,
        CS_DROPSHADOW, GWLP_USERDATA, HCURSOR, HICON, HTBOTTOM, HTBOTTOMLEFT, HTBOTTOMRIGHT, HTCAPTION, HTCLIENT,
        HTCLOSE, HTLEFT, HTMAXBUTTON, HTMINBUTTON, HTRIGHT, HTTOP, HTTOPLEFT, HTTOPRIGHT, IDC_ARROW, IMAGE_ICON,
        LR_DEFAULTCOLOR, MA_NOACTIVATE, MINMAXINFO, MSG, MWMO_INPUTAVAILABLE, NCCALCSIZE_PARAMS, PM_REMOVE,
        QS_ALLINPUT, SIZE_MINIMIZED, SM_CXFRAME, SM_CXICON, SM_CXPADDEDBORDER, SM_CXSMICON, SM_CYFRAME, SM_CYICON,
        SM_CYSMICON, SMTO_ABORTIFHUNG, SMTO_BLOCK, SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE,
        SWP_NOZORDER, SW_MAXIMIZE, SW_MINIMIZE, SW_RESTORE, SW_SHOW, SW_SHOWNOACTIVATE, WA_INACTIVE, WM_ACTIVATE,
        WM_ACTIVATEAPP, WM_CANCELMODE, WM_CHAR, WM_CLOSE, WM_COPYDATA, WM_DESTROY, WM_DISPLAYCHANGE, WM_DPICHANGED,
        WM_ENTERSIZEMOVE,
        WM_ERASEBKGND, WM_EXITSIZEMOVE, WM_GETMINMAXINFO, WM_IME_COMPOSITION, WM_IME_STARTCOMPOSITION, WM_KEYDOWN,
        WM_KEYUP, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MBUTTONDOWN, WM_MBUTTONUP, WM_MOUSEACTIVATE, WM_MOUSEHWHEEL,
        WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_MOVE, WM_NCCALCSIZE, WM_NCHITTEST, WM_NCLBUTTONDBLCLK, WM_NCLBUTTONDOWN,
        WM_NCLBUTTONUP, WM_NCMOUSELEAVE, WM_NCMOUSEMOVE, WM_NCRBUTTONDOWN, WM_PAINT, WM_QUIT, WM_RBUTTONDOWN,
        WM_RBUTTONUP, WM_SETCURSOR, WM_SIZE, WM_SYSCHAR, WM_SYSKEYDOWN, WM_XBUTTONDOWN, WM_XBUTTONUP, WNDCLASSEXW,
        WNDCLASS_STYLES, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_OVERLAPPEDWINDOW, WS_POPUP,
    };
    use windows::core::{w, BOOL, PCWSTR};

    use crate::hooks;
    use crate::shell::{self, ScreenPoint};

    /// Marks taut windows; 3 so an older taut build (2) does not take our tabs.
    const PROPERTY: PCWSTR = w!("FileManager.Window");
    const PROTOCOL: usize = 3;
    const TAB_HOVER: usize = 0x464D_0001;
    const TAB_LEAVE: usize = 0x464D_0002;
    const TAB_DROP: usize = 0x464D_0003;

    const XBUTTON1: u16 = 0x0001;
    const XBUTTON2: u16 = 0x0002;

    /// Converts `0xRRGGBB` into Win32 `COLORREF` (`0x00BBGGRR`).
    #[inline]
    const fn colorref(rgb: u32) -> COLORREF {
        let r = (rgb >> 16) & 0xff;
        let g = (rgb >> 8) & 0xff;
        let b = rgb & 0xff;
        COLORREF(r | (g << 8) | (b << 16))
    }

    #[derive(Clone, PartialEq)]
    struct PreviewState {
        title: String,
        hint: String,
        action: DropAction,
        theme: DragPreviewTheme,
        scale: f32,
    }

    impl Default for PreviewState {
        fn default() -> Self {
            Self {
                title: String::new(),
                hint: String::new(),
                action: DropAction::Cancel,
                theme: DragPreviewTheme::default(),
                scale: 1.0,
            }
        }
    }

    thread_local! {
        static OPEN: RefCell<Vec<isize>> = const { RefCell::new(Vec::new()) };
        static PREVIEW: Cell<isize> = const { Cell::new(0) };
        static PREVIEW_STATE: RefCell<PreviewState> = RefCell::new(PreviewState::default());
        static CLASS_READY: Cell<bool> = const { Cell::new(false) };
    }

    /// Cached Win32 system cursor handles so `WM_SETCURSOR` never calls `LoadCursorW` per move.
    static CURSORS: OnceLock<[isize; 9]> = OnceLock::new();

    fn cached_cursor(cursor: Cursor) -> HCURSOR {
        let table = CURSORS.get_or_init(|| {
            const IDS: [u16; 9] = [
                32512, // Arrow
                32649, // Hand
                32513, // Text
                32644, // ResizeX
                32645, // ResizeY
                32642, // ResizeDown
                32643, // ResizeUp
                32646, // Move
                32648, // No
            ];
            let mut handles = [0isize; 9];
            for (i, id) in IDS.into_iter().enumerate() {
                if let Ok(h) = unsafe { LoadCursorW(None, PCWSTR(id as *const u16)) } {
                    handles[i] = h.0 as isize;
                }
            }
            handles
        });
        let idx = match cursor {
            Cursor::Arrow => 0,
            Cursor::Hand => 1,
            Cursor::Text => 2,
            Cursor::ResizeX => 3,
            Cursor::ResizeY => 4,
            Cursor::ResizeDown => 5,
            Cursor::ResizeUp => 6,
            Cursor::Move => 7,
            Cursor::No => 8,
        };
        HCURSOR(table[idx] as *mut c_void)
    }

    /// Queries the refresh rate (Hz) of the monitor containing `hwnd`.
    fn monitor_hz_for(hwnd: HWND, scale: f32) -> f32 {
        unsafe {
            let monitor = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
            let mut info = MONITORINFO {
                cbSize: std::mem::size_of::<MONITORINFO>() as u32,
                ..Default::default()
            };
            if GetMonitorInfoW(monitor, &mut info).as_bool() {
                let r = info.rcMonitor;
                let w = info.rcWork;
                let screen = Screen {
                    rect: rect(
                        r.left as f32,
                        r.top as f32,
                        (r.right - r.left) as f32,
                        (r.bottom - r.top) as f32,
                    ),
                    work_area: rect(
                        w.left as f32,
                        w.top as f32,
                        (w.right - w.left) as f32,
                        (w.bottom - w.top) as f32,
                    ),
                    scale,
                };
                return screen.refresh_hz();
            }
        }
        60.0
    }

    /// An active unclipped pop-out child popup window (context menu, submenu, etc.).
    struct PopupHost {
        hwnd: HWND,
        ui: Ui,
        presenter: Win32Presenter,
        messages: Messages,
        scale: f32,
        flipped_up: bool,
        waiting: bool,
        tracking: bool,
        last_request: PopupRequest,
        spec: PopupSpec,
    }

    #[derive(Serialize, Deserialize)]
    struct TabMessage {
        title: String,
        cursor: ScreenPoint,
        #[serde(default)]
        tab: Option<TabCargo>,
    }

    type NativeMenuFn = unsafe fn(*mut c_void) -> Option<(PathBuf, Vec<PathBuf>)>;
    type OpenRequestFn = unsafe fn(*mut c_void) -> Option<(TabCargo, Option<ScreenPoint>)>;

    struct Host {
        hwnd: HWND,
        ui: Ui,
        presenter: Win32Presenter,
        messages: Messages,
        waiting: bool,
        close_when_idle: bool,
        tracking: bool,
        nc_tracking: bool,
        nc_pressed: Option<u32>,
        in_size_move: bool,
        redrawing: bool,
        custom_titlebar: bool,
        maximized: bool,
        dark_theme: Option<bool>,
        suppress_syschar: bool,
        started: Instant,
        scale: f32,
        min: (f32, f32),
        app: *mut c_void,
        describe: unsafe fn(*mut c_void, &mut Ui),
        folder_changed: unsafe fn(*mut c_void),
        bin_changed: unsafe fn(*mut c_void),
        poll_reload: unsafe fn(*mut c_void) -> bool,
        reload_in: unsafe fn(*mut c_void) -> Option<Duration>,
        take_native_menu: NativeMenuFn,
        after_native_menu: unsafe fn(*mut c_void),
        take_file_drag: unsafe fn(*mut c_void) -> Option<Vec<PathBuf>>,
        on_hook: unsafe fn(*mut c_void, crate::hooks::HookEvent),
        take_open_request: OpenRequestFn,
        tab_drag: unsafe fn(*mut c_void) -> Option<(String, PathBuf)>,
        take_dragged_tab: unsafe fn(*mut c_void) -> Option<TabCargo>,
        insert_tab: unsafe fn(*mut c_void, TabCargo, ScreenPoint),
        show_incoming: unsafe fn(*mut c_void, String, ScreenPoint),
        clear_incoming: unsafe fn(*mut c_void),
        tab_count: unsafe fn(*mut c_void) -> usize,
        end_tab_drag: unsafe fn(*mut c_void),
        after_paint: unsafe fn(*mut c_void),
        poll_bench: unsafe fn(*mut c_void) -> bool,
        bench_in: unsafe fn(*mut c_void) -> Option<Duration>,
        take_quit: unsafe fn(*mut c_void) -> bool,
        titlebar_hit: unsafe fn(*mut c_void, f32, f32) -> TitlebarHit,
        is_dark_theme: unsafe fn(*mut c_void) -> bool,
        take_window_command: unsafe fn(*mut c_void) -> Option<WindowCommand>,
        tab_strip_rect: unsafe fn(*mut c_void) -> Option<taut::Rect>,
        navigate_button: unsafe fn(*mut c_void, bool),
        drag_preview_theme: unsafe fn(*mut c_void) -> DragPreviewTheme,
        extra_key_event: unsafe fn(*mut c_void, u32, Mods) -> bool,
        popup_request: unsafe fn(*mut c_void) -> Option<PopupRequest>,
        describe_popup: unsafe fn(*mut c_void, &mut Ui, bool) -> bool,
        popup_closed: unsafe fn(*mut c_void),
        call: *mut c_void,
        in_drag: bool,
        hover_target: isize,
        drop_outside: bool,
        last_drag_cursor: Option<ScreenPoint>,
        last_drag_action: Option<DropAction>,
        popup: Option<Box<PopupHost>>,
    }

    struct Live<A> {
        app: A,
        host: Host,
    }

    pub fn run<A, F, S>(spec: WindowSpec<'_>, app: A, mut describe: F, mut spawn: S)
    where
        A: Hosted,
        F: FnMut(&mut A, &mut Ui),
        S: FnMut(TabCargo) -> A,
    {
        unsafe {
            let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
            let _ = windows::Win32::System::Ole::OleInitialize(None);
        }
        ensure_classes();

        struct Call<A, F> {
            app: *mut A,
            describe: *mut F,
        }
        unsafe fn describe_call<A, F: FnMut(&mut A, &mut Ui)>(ptr: *mut c_void, ui: &mut Ui) {
            let call = unsafe { &mut *(ptr as *mut Call<A, F>) };
            unsafe { (&mut *call.describe)(&mut *call.app, ui) };
        }
        unsafe fn folder_changed_call<A: Hosted>(ptr: *mut c_void) {
            unsafe { (*(ptr as *mut A)).folder_changed() };
        }
        unsafe fn bin_changed_call<A: Hosted>(ptr: *mut c_void) {
            unsafe { (*(ptr as *mut A)).bin_changed() };
        }
        unsafe fn poll_reload_call<A: Hosted>(ptr: *mut c_void) -> bool {
            unsafe { (*(ptr as *mut A)).poll_reload() }
        }
        unsafe fn reload_in_call<A: Hosted>(ptr: *mut c_void) -> Option<Duration> {
            unsafe { (*(ptr as *mut A)).reload_in() }
        }
        unsafe fn take_native_menu_call<A: Hosted>(ptr: *mut c_void) -> Option<(PathBuf, Vec<PathBuf>)> {
            unsafe { (*(ptr as *mut A)).take_native_menu() }
        }
        unsafe fn after_native_menu_call<A: Hosted>(ptr: *mut c_void) {
            unsafe { (*(ptr as *mut A)).after_native_menu() };
        }
        unsafe fn take_file_drag_call<A: Hosted>(ptr: *mut c_void) -> Option<Vec<PathBuf>> {
            unsafe { (*(ptr as *mut A)).take_file_drag() }
        }
        unsafe fn on_hook_call<A: Hosted>(ptr: *mut c_void, event: crate::hooks::HookEvent) {
            unsafe { (*(ptr as *mut A)).on_hook(event) };
        }
        unsafe fn take_open_request_call<A: Hosted>(ptr: *mut c_void) -> Option<(TabCargo, Option<ScreenPoint>)> {
            unsafe { (*(ptr as *mut A)).take_open_request() }
        }
        unsafe fn tab_drag_call<A: Hosted>(ptr: *mut c_void) -> Option<(String, PathBuf)> {
            unsafe { (*(ptr as *mut A)).tab_drag() }
        }
        unsafe fn take_dragged_tab_call<A: Hosted>(ptr: *mut c_void) -> Option<TabCargo> {
            unsafe { (*(ptr as *mut A)).take_dragged_tab() }
        }
        unsafe fn insert_tab_call<A: Hosted>(ptr: *mut c_void, cargo: TabCargo, cursor: ScreenPoint) {
            unsafe { (*(ptr as *mut A)).insert_tab(cargo, cursor) };
        }
        unsafe fn show_incoming_call<A: Hosted>(ptr: *mut c_void, title: String, cursor: ScreenPoint) {
            unsafe { (*(ptr as *mut A)).show_incoming(title, cursor) };
        }
        unsafe fn clear_incoming_call<A: Hosted>(ptr: *mut c_void) {
            unsafe { (*(ptr as *mut A)).clear_incoming() };
        }
        unsafe fn tab_count_call<A: Hosted>(ptr: *mut c_void) -> usize {
            unsafe { (*(ptr as *mut A)).tab_count() }
        }
        unsafe fn end_tab_drag_call<A: Hosted>(ptr: *mut c_void) {
            unsafe { (*(ptr as *mut A)).end_tab_drag() };
        }
        unsafe fn after_paint_call<A: Hosted>(ptr: *mut c_void) {
            unsafe { (*(ptr as *mut A)).after_paint() };
        }
        unsafe fn poll_bench_call<A: Hosted>(ptr: *mut c_void) -> bool {
            unsafe { (*(ptr as *mut A)).poll_bench() }
        }
        unsafe fn bench_in_call<A: Hosted>(ptr: *mut c_void) -> Option<Duration> {
            unsafe { (*(ptr as *mut A)).bench_in() }
        }
        unsafe fn take_quit_call<A: Hosted>(ptr: *mut c_void) -> bool {
            unsafe { (*(ptr as *mut A)).take_quit() }
        }
        unsafe fn titlebar_hit_call<A: Hosted>(ptr: *mut c_void, x: f32, y: f32) -> TitlebarHit {
            unsafe { (*(ptr as *mut A)).titlebar_hit(x, y) }
        }
        unsafe fn is_dark_theme_call<A: Hosted>(ptr: *mut c_void) -> bool {
            unsafe { (*(ptr as *mut A)).is_dark_theme() }
        }
        unsafe fn take_window_command_call<A: Hosted>(ptr: *mut c_void) -> Option<WindowCommand> {
            unsafe { (*(ptr as *mut A)).take_window_command() }
        }
        unsafe fn tab_strip_rect_call<A: Hosted>(ptr: *mut c_void) -> Option<taut::Rect> {
            unsafe { (*(ptr as *mut A)).tab_strip_rect() }
        }
        unsafe fn navigate_button_call<A: Hosted>(ptr: *mut c_void, forward: bool) {
            unsafe { (*(ptr as *mut A)).navigate_button(forward) };
        }
        unsafe fn drag_preview_theme_call<A: Hosted>(ptr: *mut c_void) -> DragPreviewTheme {
            unsafe { (*(ptr as *mut A)).drag_preview_theme() }
        }
        unsafe fn extra_key_event_call<A: Hosted>(ptr: *mut c_void, vk: u32, mods: Mods) -> bool {
            unsafe { (*(ptr as *mut A)).extra_key_event(vk, mods) }
        }
        unsafe fn popup_request_call<A: Hosted>(ptr: *mut c_void) -> Option<PopupRequest> {
            unsafe { (*(ptr as *mut A)).popup_request() }
        }
        unsafe fn describe_popup_call<A: Hosted>(ptr: *mut c_void, ui: &mut Ui, flipped_up: bool) -> bool {
            unsafe { (*(ptr as *mut A)).describe_popup(ui, flipped_up) }
        }
        unsafe fn popup_closed_call<A: Hosted>(ptr: *mut c_void) {
            unsafe { (*(ptr as *mut A)).popup_closed() };
        }

        let mut windows: Vec<Box<Live<A>>> = Vec::new();
        let mut calls: Vec<Box<Call<A, F>>> = Vec::new();
        let mut spawned_drop: Option<(TabCargo, Option<ScreenPoint>)> = None;

        let open = |windows: &mut Vec<Box<Live<A>>>,
                    calls: &mut Vec<Box<Call<A, F>>>,
                    describe: &mut F,
                    mut app: A,
                    cursor: Option<ScreenPoint>| {
            let custom_tb = app.custom_titlebar();
            let dark = app.is_dark_theme();
            let hwnd = create_window(spec.title, spec.width, spec.height, custom_tb, cursor);
            let scale = unsafe { GetDpiForWindow(hwnd) }.max(96) as f32 / 96.0;
            let presenter =
                Win32Presenter::new(hwnd.0 as isize, Renderer::Cpu)
                    .expect("create Win32Presenter");
            let mut ui = Ui::new(presenter.text_system(), Box::new(SystemClipboard));
            ui.set_native_window_handle(Some(hwnd.0 as isize));
            ui.set_refresh_hz(monitor_hz_for(hwnd, scale));
            app.attach(hwnd.0 as isize);
            let mut live = Box::new(Live {
                app,
                host: Host {
                    hwnd,
                    ui,
                    presenter,
                    messages: Messages::of(hwnd.0 as isize),
                    waiting: true,
                    close_when_idle: false,
                    tracking: false,
                    nc_tracking: false,
                    nc_pressed: None,
                    in_size_move: false,
                    redrawing: false,
                    custom_titlebar: custom_tb,
                    maximized: false,
                    dark_theme: Some(dark),
                    suppress_syschar: false,
                    started: Instant::now(),
                    scale,
                    min: (spec.min_width, spec.min_height),
                    app: std::ptr::null_mut(),
                    describe: describe_call::<A, F>,
                    folder_changed: folder_changed_call::<A>,
                    bin_changed: bin_changed_call::<A>,
                    poll_reload: poll_reload_call::<A>,
                    reload_in: reload_in_call::<A>,
                    take_native_menu: take_native_menu_call::<A>,
                    after_native_menu: after_native_menu_call::<A>,
                    take_file_drag: take_file_drag_call::<A>,
                    on_hook: on_hook_call::<A>,
                    take_open_request: take_open_request_call::<A>,
                    tab_drag: tab_drag_call::<A>,
                    take_dragged_tab: take_dragged_tab_call::<A>,
                    insert_tab: insert_tab_call::<A>,
                    show_incoming: show_incoming_call::<A>,
                    clear_incoming: clear_incoming_call::<A>,
                    tab_count: tab_count_call::<A>,
                    end_tab_drag: end_tab_drag_call::<A>,
                    after_paint: after_paint_call::<A>,
                    poll_bench: poll_bench_call::<A>,
                    bench_in: bench_in_call::<A>,
                    take_quit: take_quit_call::<A>,
                    titlebar_hit: titlebar_hit_call::<A>,
                    is_dark_theme: is_dark_theme_call::<A>,
                    take_window_command: take_window_command_call::<A>,
                    tab_strip_rect: tab_strip_rect_call::<A>,
                    navigate_button: navigate_button_call::<A>,
                    drag_preview_theme: drag_preview_theme_call::<A>,
                    extra_key_event: extra_key_event_call::<A>,
                    popup_request: popup_request_call::<A>,
                    describe_popup: describe_popup_call::<A>,
                    popup_closed: popup_closed_call::<A>,
                    call: std::ptr::null_mut(),
                    in_drag: false,
                    hover_target: 0,
                    drop_outside: false,
                    last_drag_cursor: None,
                    last_drag_action: None,
                    popup: None,
                },
            });
            let mut call = Box::new(Call { app: &mut live.app as *mut A, describe: describe as *mut F });
            live.host.app = &mut live.app as *mut A as *mut c_void;
            live.host.call = &mut *call as *mut Call<A, F> as *mut c_void;
            crate::dnd::register_drop_target(hwnd.0 as isize, live.app.drop_zones());
            OPEN.with_borrow_mut(|open| open.push(hwnd.0 as isize));
            hooks::register_window(hwnd.0 as isize);
            windows.push(live);
            calls.push(call);

            // Re-point pointers after moving Boxes into Vecs (heap addresses are stable).
            if let (Some(live), Some(call)) = (windows.last_mut(), calls.last_mut()) {
                live.host.app = &mut live.app as *mut A as *mut c_void;
                call.app = &mut live.app as *mut A;
                live.host.call = &mut **call as *mut Call<A, F> as *mut c_void;
                unsafe {
                    let _ = SetPropW(hwnd, PROPERTY, Some(HANDLE(PROTOCOL as _)));
                    SetWindowLongPtrW(hwnd, GWLP_USERDATA, &mut live.host as *mut Host as isize);
                }
                apply_dwm_chrome(hwnd, dark, custom_tb);
                if custom_tb {
                    unsafe {
                        // Force WM_NCCALCSIZE now that Host is attached.
                        let _ = SetWindowPos(
                            hwnd,
                            None,
                            0,
                            0,
                            0,
                            0,
                            SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED,
                        );
                    }
                }
                if let Some(cursor) = cursor {
                    place_under_cursor(hwnd.0 as isize, cursor, scale);
                }
                let (cw, ch) = client_size(hwnd);
                let live_scale = live.host.scale;
                live.host.presenter.resize(cw as usize, ch as usize);
                live.host.ui.resize(Size { w: cw as f32 / live_scale, h: ch as f32 / live_scale }, live_scale);
                live.host.ui.set_refresh_hz(monitor_hz_for(hwnd, live_scale));
                // Paint initial frame before ShowWindow so the window never flashes white.
                redraw(&mut live.host);
                unsafe {
                    let _ = ShowWindow(hwnd, SW_SHOW);
                }
            }
        };

        open(&mut windows, &mut calls, &mut describe, app, None);

        loop {
            if !pump() {
                break;
            }
            // New windows the apps asked for, including a tab dropped outside every window.
            let mut spawned = Vec::new();
            for live in &mut windows {
                if let Some(request) = unsafe { (live.host.take_open_request)(live.host.app) } {
                    spawned.push(request);
                }
            }
            for (cargo, cursor) in spawned {
                open(&mut windows, &mut calls, &mut describe, spawn(cargo), cursor);
            }

            drain_all(&mut windows);
            let mut closed = Vec::new();
            for (ix, live) in windows.iter_mut().enumerate() {
                let host = &mut live.host;
                if host.close_when_idle && crate::file_ops::running() == 0 {
                    unsafe {
                        let _ = DestroyWindow(host.hwnd);
                    }
                    host.close_when_idle = false;
                }
                if !OPEN.with_borrow(|open| open.contains(&(host.hwnd.0 as isize))) {
                    closed.push(ix);
                    continue;
                }
                tick_tab_drag(host);
                if unsafe { (host.tab_count)(host.app) } == 0 {
                    if crate::file_ops::running() > 0 {
                        host.close_when_idle = true;
                    } else {
                        unsafe {
                            let _ = DestroyWindow(host.hwnd);
                        }
                    }
                    continue;
                }
                if unsafe { (host.poll_reload)(host.app) } {
                    host.waiting = true;
                    if let Some(popup) = host.popup.as_mut() {
                        popup.waiting = true;
                    }
                }

                // Sync DWM dark mode if the app switched themes.
                sync_dark_mode(host);

                host.ui.set_time(host.started.elapsed());
                let due = host.ui.wake_in() == Some(Duration::ZERO);
                if host.waiting || due {
                    redraw(host);
                }

                // Handle popup requests (open or resize/reposition) and popup frame updates.
                if let Some(req) = unsafe { (host.popup_request)(host.app) } {
                    open_or_update_popup(host, req);
                }
                if tick_popup(host)
                    && let Some(req) = unsafe { (host.popup_request)(host.app) }
                {
                    open_or_update_popup(host, req);
                    tick_popup(host);
                }

                // Execute any window command emitted during describe/events.
                let _ = host.ui.take_minimize();
                let _ = host.ui.take_maximized();
                if let Some(cmd) = unsafe { (host.take_window_command)(host.app) } {
                    execute_window_command(host.hwnd, cmd);
                }

                if unsafe { (host.poll_bench)(host.app) } {
                    host.waiting = true;
                }
                if unsafe { (host.take_quit)(host.app) } {
                    unsafe {
                        let _ = DestroyWindow(host.hwnd);
                    }
                    continue;
                }
                if let Some((folder, paths)) = unsafe { (host.take_native_menu)(host.app) } {
                    close_popup(host);
                    let at = crate::shell::cursor_pos();
                    if let Err(err) = crate::shell::show_context_menu(&folder, &paths, at) {
                        eprintln!("context menu: {err:?}");
                    }
                    unsafe { (host.after_native_menu)(host.app) };
                    host.waiting = true;
                }
                if let Some(paths) = unsafe { (host.take_file_drag)(host.app) } {
                    close_popup(host);
                    host.in_drag = true;
                    let dropped = crate::dnd::drag_files(&paths, host.hwnd.0 as isize);
                    host.in_drag = false;
                    unsafe { (host.on_hook)(host.app, crate::hooks::HookEvent::FileDragEnded { dropped }) };
                    drain_hooks(host);
                    host.waiting = true;
                }
                if host.drop_outside {
                    host.drop_outside = false;
                    finish_tab_drop(host, &mut spawned_drop);
                    host.waiting = true;
                }
            }
            // A tab released outside may have asked for a new window in finish_tab_drop.
            if let Some((cargo, cursor)) = spawned_drop.take() {
                open(&mut windows, &mut calls, &mut describe, spawn(cargo), cursor);
            }
            for ix in closed.into_iter().rev() {
                windows.remove(ix);
                if ix < calls.len() {
                    calls.remove(ix);
                }
            }
            if windows.is_empty() {
                if crate::file_ops::running() > 0 {
                    std::thread::sleep(Duration::from_millis(50));
                    continue;
                }
                break;
            }

            // Event-driven sleep: wait INFINITE when completely idle, otherwise wake at the
            // exact earliest deadline (animation frame, pending reload, bench step, or active drag).
            let mut wait: Option<Duration> = None;
            let mut merge = |d: Duration| {
                wait = Some(wait.map_or(d, |cur| cur.min(d)));
            };
            for live in &windows {
                if live.host.waiting {
                    merge(Duration::ZERO);
                    break;
                }
                if let Some(wake) = live.host.ui.wake_in() {
                    merge(wake);
                }
                if let Some(popup) = &live.host.popup {
                    if popup.waiting {
                        merge(Duration::ZERO);
                        break;
                    }
                    if let Some(wake) = popup.ui.wake_in() {
                        merge(wake);
                    }
                }
                if let Some(reload) = unsafe { (live.host.reload_in)(live.host.app) } {
                    merge(reload);
                }
                if let Some(bench) = unsafe { (live.host.bench_in)(live.host.app) } {
                    merge(bench);
                }
                if unsafe { (live.host.tab_drag)(live.host.app) }.is_some() {
                    merge(Duration::from_millis(8));
                }
                if live.host.close_when_idle {
                    merge(Duration::from_millis(50));
                }
            }

            match wait {
                Some(d) if d.is_zero() => continue,
                Some(d) => {
                    let ms = (d.as_millis().min((INFINITE - 1) as u128) as u32).max(1);
                    unsafe {
                        let _ = MsgWaitForMultipleObjectsEx(None, ms, QS_ALLINPUT, MWMO_INPUTAVAILABLE);
                    }
                }
                None => unsafe {
                    let _ = MsgWaitForMultipleObjectsEx(None, INFINITE, QS_ALLINPUT, MWMO_INPUTAVAILABLE);
                },
            }
        }
        close_preview();
    }

    fn apply_dwm_chrome(hwnd: HWND, dark: bool, extend_frame: bool) {
        unsafe {
            let dark_val = BOOL::from(dark);
            let _ = DwmSetWindowAttribute(
                hwnd,
                DWMWA_USE_IMMERSIVE_DARK_MODE,
                &dark_val as *const _ as *const c_void,
                std::mem::size_of::<BOOL>() as u32,
            );
            let corner = DWMWCP_ROUND;
            let _ = DwmSetWindowAttribute(
                hwnd,
                DWMWA_WINDOW_CORNER_PREFERENCE,
                &corner as *const _ as *const c_void,
                std::mem::size_of_val(&corner) as u32,
            );
            if extend_frame {
                // 1px top margin preserves Windows 11's native drop shadow & crisp frame border.
                let margins = MARGINS { cxLeftWidth: 0, cxRightWidth: 0, cyTopHeight: 1, cyBottomHeight: 0 };
                let _ = DwmExtendFrameIntoClientArea(hwnd, &margins);
            }
        }
    }

    fn sync_dark_mode(host: &mut Host) {
        let dark = unsafe { (host.is_dark_theme)(host.app) };
        if host.dark_theme != Some(dark) {
            host.dark_theme = Some(dark);
            unsafe {
                let dark_val = BOOL::from(dark);
                let _ = DwmSetWindowAttribute(
                    host.hwnd,
                    DWMWA_USE_IMMERSIVE_DARK_MODE,
                    &dark_val as *const _ as *const c_void,
                    std::mem::size_of::<BOOL>() as u32,
                );
                if let Some(popup) = &host.popup {
                    let _ = DwmSetWindowAttribute(
                        popup.hwnd,
                        DWMWA_USE_IMMERSIVE_DARK_MODE,
                        &dark_val as *const _ as *const c_void,
                        std::mem::size_of::<BOOL>() as u32,
                    );
                }
            }
        }
    }

    fn execute_window_command(hwnd: HWND, cmd: WindowCommand) {
        unsafe {
            match cmd {
                WindowCommand::Minimize => {
                    let _ = ShowWindow(hwnd, SW_MINIMIZE);
                }
                WindowCommand::ToggleMaximize => {
                    let show = if IsZoomed(hwnd).as_bool() { SW_RESTORE } else { SW_MAXIMIZE };
                    let _ = ShowWindow(hwnd, show);
                }
                WindowCommand::Close => {
                    let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
                }
            }
        }
    }

    // --- Unclipped Pop-out Popup Window Hosting ---

    fn compute_popup_spec_in(
        req: PopupRequest,
        work: (i32, i32, i32, i32),
        scale: f32,
        keep_flip: Option<bool>,
    ) -> PopupSpec {
        let (wl, wt, wr, wb) = work;
        let margin = (4.0 * scale).round() as i32;
        let max_w = (wr - wl - margin * 2).max(1);
        let max_h = (wb - wt - margin * 2).max(1);
        let pw = ((req.width * scale).round() as i32).clamp(1, max_w);
        let ph = ((req.height * scale).round() as i32).clamp(1, max_h);

        let room_below = wb - req.anchor_y;
        let room_above = req.anchor_y - wt;
        let flip_up = keep_flip.unwrap_or_else(|| ph > room_below - margin && room_above > room_below);

        let y = if flip_up {
            (req.anchor_y - ph).clamp(wt + margin, (wb - ph - margin).max(wt))
        } else {
            req.anchor_y.clamp(wt + margin, (wb - ph - margin).max(wt))
        };

        let x = if req.anchor_x + pw <= wr - margin {
            req.anchor_x.max(wl + margin)
        } else if req.anchor_x - pw >= wl + margin {
            req.anchor_x - pw
        } else {
            (wr - pw - margin).max(wl)
        };

        PopupSpec {
            screen_x: x,
            screen_y: y,
            width: pw as f32 / scale,
            height: ph as f32 / scale,
            flip_up,
        }
    }

    fn compute_popup_spec(req: PopupRequest, scale: f32, keep_flip: Option<bool>) -> PopupSpec {
        let work = shell::work_area_at((req.anchor_x, req.anchor_y));
        compute_popup_spec_in(req, work, scale, keep_flip)
    }

    fn open_or_update_popup(host: &mut Host, req: PopupRequest) {
        let scale = shell::dpi_scale_at((req.anchor_x, req.anchor_y));
        let same_anchor = host
            .popup
            .as_ref()
            .is_some_and(|p| p.last_request.anchor_x == req.anchor_x && p.last_request.anchor_y == req.anchor_y);
        let keep_flip = if same_anchor { host.popup.as_ref().map(|p| p.flipped_up) } else { None };
        let spec = compute_popup_spec(req, scale, keep_flip);
        let pw = (spec.width * scale).round().max(1.0) as i32;
        let ph = (spec.height * scale).round().max(1.0) as i32;

        if let Some(popup) = host.popup.as_mut() {
            if popup.last_request != req || popup.spec != spec {
                popup.last_request = req;
                popup.spec = spec;
                popup.scale = scale;
                popup.flipped_up = spec.flip_up;
                shell::set_window_rect(popup.hwnd.0 as isize, (spec.screen_x, spec.screen_y), (pw, ph));
                popup.presenter.resize(pw as usize, ph as usize);
                popup.ui.resize(Size { w: spec.width, h: spec.height }, scale);
                popup.ui.set_refresh_hz(monitor_hz_for(popup.hwnd, scale));
                popup.waiting = true;
            }
            return;
        }

        let created = unsafe {
            CreateWindowExW(
                WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                w!("FileManager.TautPopup"),
                w!(""),
                WS_POPUP,
                spec.screen_x,
                spec.screen_y,
                pw,
                ph,
                Some(host.hwnd),
                None,
                Some(instance()),
                None,
            )
            .unwrap_or_default()
        };
        if created.0.is_null() {
            return;
        }
        let dark = host.dark_theme.unwrap_or(true);
        apply_dwm_chrome(created, dark, false);
        let Some(mut presenter) =
            Win32Presenter::with_strip_bytes(created.0 as isize, Renderer::Cpu, 256 * 1024)
        else {
            unsafe {
                let _ = DestroyWindow(created);
            }
            return;
        };
        presenter.resize(pw as usize, ph as usize);
        let mut ui = Ui::new(presenter.text_system(), Box::new(SystemClipboard));
        ui.set_native_window_handle(Some(created.0 as isize));
        ui.set_refresh_hz(monitor_hz_for(created, scale));
        ui.resize(Size { w: spec.width, h: spec.height }, scale);
        ui.set_time(host.started.elapsed());

        let popup = Box::new(PopupHost {
            hwnd: created,
            ui,
            presenter,
            messages: Messages::of(created.0 as isize),
            scale,
            flipped_up: spec.flip_up,
            waiting: true,
            tracking: false,
            last_request: req,
            spec,
        });
        host.popup = Some(popup);
        unsafe {
            SetWindowLongPtrW(created, GWLP_USERDATA, host as *mut Host as isize);
        }
        // Paint the first frame before showing so the popup appears crisply with zero flash.
        if tick_popup(host) {
            unsafe {
                let _ = ShowWindow(created, SW_SHOWNOACTIVATE);
            }
        }
    }

    /// Updates and paints the active popup window if needed. Returns `true` if still open.
    fn tick_popup(host: &mut Host) -> bool {
        let Some(popup) = host.popup.as_mut() else {
            return false;
        };
        popup.ui.set_time(host.started.elapsed());
        let due = popup.ui.wake_in() == Some(Duration::ZERO);
        if !popup.waiting && !due {
            return true;
        }
        let describe_popup = host.describe_popup;
        let app = host.app;
        let flipped_up = popup.flipped_up;
        let mut keep_open = false;
        popup.ui.run(&mut |ui| {
            keep_open = unsafe { describe_popup(app, ui, flipped_up) };
        });
        if !keep_open {
            close_popup(host);
            host.waiting = true;
            return false;
        }
        popup.waiting = false;
        popup.presenter.present(&mut popup.ui);
        true
    }

    fn close_popup(host: &mut Host) {
        if let Some(popup) = host.popup.take() {
            let hwnd = popup.hwnd;
            unsafe {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
            }
            drop(popup);
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
            unsafe { (host.popup_closed)(host.app) };
            host.waiting = true;
        }
    }

    unsafe extern "system" fn popup_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
        let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *mut Host;
        if ptr.is_null() {
            return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
        }
        let host = unsafe { &mut *ptr };
        match msg {
            WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
            WM_ERASEBKGND => LRESULT(1),
            WM_PAINT => {
                if let Some(popup) = host.popup.as_mut() {
                    popup.presenter.paint_wm_paint(&mut popup.ui);
                } else {
                    let mut ps = PAINTSTRUCT::default();
                    unsafe {
                        let _ = BeginPaint(hwnd, &mut ps);
                        let _ = EndPaint(hwnd, &ps);
                    }
                }
                LRESULT(0)
            }
            WM_SIZE => {
                if let Some(popup) = host.popup.as_mut() {
                    let (w, h) = client_size(hwnd);
                    popup.presenter.resize(w as usize, h as usize);
                    popup.ui.resize(Size { w: w as f32 / popup.scale, h: h as f32 / popup.scale }, popup.scale);
                    popup.waiting = true;
                }
                LRESULT(0)
            }
            WM_SETCURSOR if (lparam.0 as u32 & 0xffff) == HTCLIENT => {
                if let Some(popup) = &host.popup {
                    unsafe {
                        let _ = SetCursor(Some(cached_cursor(popup.ui.cursor())));
                    }
                    return LRESULT(1);
                }
                unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
            }
            WM_MOUSEMOVE => {
                if let Some(popup) = host.popup.as_mut()
                    && !popup.tracking
                {
                    let mut track = TRACKMOUSEEVENT {
                        cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                        dwFlags: TME_LEAVE,
                        hwndTrack: hwnd,
                        dwHoverTime: 0,
                    };
                    unsafe {
                        let _ = TrackMouseEvent(&mut track);
                    }
                    popup.tracking = true;
                }
                forward_popup(host, msg, wparam, lparam);
                LRESULT(0)
            }
            WM_MOUSELEAVE => {
                if let Some(popup) = host.popup.as_mut() {
                    popup.tracking = false;
                }
                forward_popup(host, msg, wparam, lparam);
                LRESULT(0)
            }
            WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN => {
                unsafe {
                    SetCapture(hwnd);
                }
                forward_popup(host, msg, wparam, lparam);
                LRESULT(0)
            }
            WM_LBUTTONUP | WM_RBUTTONUP | WM_MBUTTONUP => {
                if wparam.0 & 0x13 == 0 {
                    unsafe {
                        let _ = ReleaseCapture();
                    }
                }
                forward_popup(host, msg, wparam, lparam);
                LRESULT(0)
            }
            WM_MOUSEWHEEL | WM_MOUSEHWHEEL => {
                forward_popup(host, msg, wparam, lparam);
                LRESULT(0)
            }
            _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
        }
    }

    fn forward_popup(host: &mut Host, msg: u32, wparam: WPARAM, lparam: LPARAM) -> bool {
        let Some(popup) = host.popup.as_mut() else {
            return false;
        };
        let mut heard = false;
        unsafe {
            popup.messages.events(msg, wparam.0, lparam.0, popup.scale, |event| {
                heard |= popup.ui.event(event);
            });
        }
        if heard {
            popup.waiting = true;
            host.waiting = true;
        }
        heard
    }

    // --- Tab Dragging & Floating Preview ---

    fn finish_tab_drop(host: &mut Host, spawned: &mut Option<(TabCargo, Option<ScreenPoint>)>) {
        let cursor = shell::cursor_pos();
        let under = shell::root_window_at(cursor);
        let title = unsafe { (host.tab_drag)(host.app) }.map(|(title, _)| title).unwrap_or_default();
        clear_hover(host, &title, cursor);
        close_preview();
        host.last_drag_cursor = None;
        host.last_drag_action = None;
        if under == 0 || under == host.hwnd.0 as isize {
            unsafe { (host.end_tab_drag)(host.app) };
            return;
        }
        if is_local(under) {
            if let Some(cargo) = unsafe { (host.take_dragged_tab)(host.app) } {
                if let Some(dest) = host_of(under) {
                    unsafe {
                        ((*dest).insert_tab)((*dest).app, cargo, cursor);
                        (*dest).waiting = true;
                    }
                    shell::activate_window(under);
                }
                close_if_empty(host);
            }
            return;
        }
        if is_foreign_taut(under)
            && let Some((drag_title, _)) = unsafe { (host.tab_drag)(host.app) }
            && let Some(cargo) = unsafe { (host.take_dragged_tab)(host.app) }
        {
            if send_tab(under, TAB_DROP, &drag_title, cursor, Some(cargo.clone())) {
                shell::activate_window(under);
                close_if_empty(host);
                return;
            }
            // The other instance refused it: put the tab back.
            unsafe { (host.insert_tab)(host.app, cargo, cursor) };
            return;
        }
        if unsafe { (host.tab_count)(host.app) } > 1 {
            if let Some(cargo) = unsafe { (host.take_dragged_tab)(host.app) } {
                *spawned = Some((cargo, Some(cursor)));
            }
        } else {
            unsafe { (host.end_tab_drag)(host.app) };
            place_under_cursor(host.hwnd.0 as isize, cursor, host.scale);
        }
    }

    fn close_if_empty(host: &mut Host) {
        if unsafe { (host.tab_count)(host.app) } != 0 {
            return;
        }
        if crate::file_ops::running() > 0 {
            host.close_when_idle = true;
        } else {
            unsafe {
                let _ = DestroyWindow(host.hwnd);
            }
        }
    }

    fn tick_tab_drag(host: &mut Host) {
        let Some((title, _)) = (unsafe { (host.tab_drag)(host.app) }) else {
            if host.hover_target != 0 || host.last_drag_cursor.is_some() {
                clear_hover(host, "", shell::cursor_pos());
                close_preview();
                host.last_drag_cursor = None;
                host.last_drag_action = None;
            }
            return;
        };
        if unsafe { GetKeyState(VK_LBUTTON.0 as i32) } >= 0 {
            return;
        }
        let cursor = shell::cursor_pos();
        let under = shell::root_window_at(cursor);
        let action = if under == host.hwnd.0 as isize {
            let inside_strip = unsafe { (host.tab_strip_rect)(host.app) }.is_none_or(|strip| {
                let (cx, cy) = shell::screen_to_client(host.hwnd.0 as isize, cursor);
                strip.contains(pt(cx as f32 / host.scale, cy as f32 / host.scale))
            });
            if inside_strip { DropAction::Reorder } else { DropAction::Cancel }
        } else if under != 0 && (is_local(under) || is_foreign_taut(under)) {
            DropAction::MoveTo
        } else if unsafe { (host.tab_count)(host.app) } > 1 {
            DropAction::NewWindow
        } else {
            DropAction::MoveWindow
        };

        let changed =
            host.last_drag_cursor != Some(cursor) || host.last_drag_action != Some(action) || under != host.hover_target;
        if !changed {
            return;
        }
        host.last_drag_cursor = Some(cursor);
        host.last_drag_action = Some(action);

        let s = crate::i18n::strings();
        let hint = match action {
            DropAction::Reorder => s.drag_reorder,
            DropAction::NewWindow => s.drag_detach,
            DropAction::MoveTo => s.drag_move_to,
            DropAction::MoveWindow => s.drag_move_window,
            DropAction::Cancel => s.drag_cancel,
        };
        let theme = unsafe { (host.drag_preview_theme)(host.app) };
        show_preview(&title, hint, action, theme, cursor);

        if under != host.hover_target {
            clear_hover(host, &title, cursor);
            host.hover_target = under;
            if under != 0 && under != host.hwnd.0 as isize {
                if is_local(under) {
                    if let Some(dest) = host_of(under) {
                        unsafe {
                            ((*dest).show_incoming)((*dest).app, title.clone(), cursor);
                            (*dest).waiting = true;
                        }
                    }
                } else if is_foreign_taut(under) {
                    send_tab(under, TAB_HOVER, &title, cursor, None);
                }
            }
        } else if under != 0
            && under != host.hwnd.0 as isize
            && is_local(under)
            && let Some(dest) = host_of(under)
        {
            unsafe {
                ((*dest).show_incoming)((*dest).app, title, cursor);
                (*dest).waiting = true;
            }
        }
        host.waiting = true;
    }

    fn clear_hover(host: &mut Host, title: &str, cursor: ScreenPoint) {
        let old = host.hover_target;
        host.hover_target = 0;
        if old == 0 || old == host.hwnd.0 as isize {
            return;
        }
        if is_local(old) {
            if let Some(dest) = host_of(old) {
                unsafe {
                    ((*dest).clear_incoming)((*dest).app);
                    (*dest).waiting = true;
                }
            }
        } else if is_foreign_taut(old) {
            send_tab(old, TAB_LEAVE, title, cursor, None);
        }
    }

    fn is_local(hwnd: isize) -> bool {
        OPEN.with_borrow(|open| open.contains(&hwnd))
    }

    fn host_of(hwnd: isize) -> Option<*mut Host> {
        let ptr = unsafe { GetWindowLongPtrW(HWND(hwnd as _), GWLP_USERDATA) } as *mut Host;
        (!ptr.is_null()).then_some(ptr)
    }

    fn is_foreign_taut(hwnd: isize) -> bool {
        if hwnd == 0 {
            return false;
        }
        unsafe {
            let mut pid = 0;
            GetWindowThreadProcessId(HWND(hwnd as _), Some(&mut pid));
            pid != GetCurrentProcessId() && GetPropW(HWND(hwnd as _), PROPERTY).0 as usize == PROTOCOL
        }
    }

    fn send_tab(target: isize, kind: usize, title: &str, cursor: ScreenPoint, tab: Option<TabCargo>) -> bool {
        let message = TabMessage { title: title.into(), cursor, tab };
        let Ok(json) = serde_json::to_vec(&message) else { return false };
        let data = COPYDATASTRUCT { dwData: kind, cbData: json.len() as u32, lpData: json.as_ptr() as *mut _ };
        let mut result = 0usize;
        let timeout = if kind == TAB_DROP { 2000 } else { 150 };
        let sent = unsafe {
            SendMessageTimeoutW(
                HWND(target as _),
                WM_COPYDATA,
                WPARAM(0),
                LPARAM(&data as *const COPYDATASTRUCT as isize),
                SMTO_BLOCK | SMTO_ABORTIFHUNG,
                timeout,
                Some(&mut result),
            )
        };
        sent.0 != 0 && result == 1
    }

    fn receive_tab(host: &mut Host, data: &COPYDATASTRUCT) -> Option<isize> {
        if !matches!(data.dwData, TAB_HOVER | TAB_LEAVE | TAB_DROP) || data.lpData.is_null() {
            return None;
        }
        let bytes = unsafe { std::slice::from_raw_parts(data.lpData as *const u8, data.cbData as usize) };
        let Ok(message) = serde_json::from_slice::<TabMessage>(bytes) else { return Some(0) };
        match (data.dwData, message.tab) {
            (TAB_HOVER, _) => unsafe { (host.show_incoming)(host.app, message.title, message.cursor) },
            (TAB_LEAVE, _) => unsafe { (host.clear_incoming)(host.app) },
            (_, Some(tab)) => unsafe { (host.insert_tab)(host.app, tab, message.cursor) },
            (_, None) => return Some(0),
        }
        host.waiting = true;
        Some(1)
    }

    fn place_under_cursor(hwnd: isize, cursor: ScreenPoint, scale: f32) {
        let grab = ((300. * scale) as i32, (52. * scale) as i32);
        shell::move_window(hwnd, (cursor.0 - grab.0, cursor.1 - grab.1), cursor);
    }

    fn ensure_classes() {
        if CLASS_READY.get() {
            return;
        }
        CLASS_READY.set(true);
        let inst = instance();
        let big_icon = unsafe {
            let w = GetSystemMetrics(SM_CXICON);
            let h = GetSystemMetrics(SM_CYICON);
            LoadImageW(Some(inst), PCWSTR(std::ptr::without_provenance::<u16>(1)), IMAGE_ICON, w, h, LR_DEFAULTCOLOR)
                .map(|h| HICON(h.0))
                .or_else(|_| LoadIconW(Some(inst), PCWSTR(std::ptr::without_provenance::<u16>(1))))
                .unwrap_or_default()
        };
        let small_icon = unsafe {
            let w = GetSystemMetrics(SM_CXSMICON);
            let h = GetSystemMetrics(SM_CYSMICON);
            LoadImageW(Some(inst), PCWSTR(std::ptr::without_provenance::<u16>(1)), IMAGE_ICON, w, h, LR_DEFAULTCOLOR)
                .map(|h| HICON(h.0))
                .unwrap_or(big_icon)
        };
        let arrow = unsafe { LoadCursorW(None, IDC_ARROW).unwrap_or_default() };

        // No CS_HREDRAW | CS_VREDRAW so resizing never invalidates or flickers unchanged pixels.
        let main_class = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            style: WNDCLASS_STYLES(0),
            lpfnWndProc: Some(wndproc),
            hInstance: inst,
            hIcon: big_icon,
            hIconSm: small_icon,
            hCursor: arrow,
            lpszClassName: w!("FileManager.Taut"),
            ..Default::default()
        };
        let preview_class = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            style: CS_DROPSHADOW,
            lpfnWndProc: Some(preview_proc),
            hInstance: inst,
            hCursor: arrow,
            lpszClassName: w!("FileManager.TautPreview"),
            ..Default::default()
        };
        let popup_class = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            style: CS_DROPSHADOW,
            lpfnWndProc: Some(popup_proc),
            hInstance: inst,
            hCursor: arrow,
            lpszClassName: w!("FileManager.TautPopup"),
            ..Default::default()
        };
        unsafe {
            RegisterClassExW(&main_class);
            RegisterClassExW(&preview_class);
            RegisterClassExW(&popup_class);
        }
    }

    /// Creates the main window centered on the primary monitor's work area (or on the monitor
    /// under `cursor` when detaching a tab) at DPI-scaled `width × height` logical pixels.
    fn create_window(
        title: &str,
        width: f32,
        height: f32,
        custom_titlebar: bool,
        cursor: Option<ScreenPoint>,
    ) -> HWND {
        let (wl, wt, wr, wb) = match cursor {
            Some(at) => shell::work_area_at(at),
            None => shell::primary_work_area(),
        };
        let scale = match cursor {
            Some(at) => shell::dpi_scale_at(at),
            None => shell::dpi_scale_at((wl + (wr - wl) / 2, wt + (wb - wt) / 2)),
        };
        let dpi = (scale * 96.0).round().max(96.0) as u32;
        let mut rect = RECT {
            left: 0,
            top: 0,
            right: (width * scale).round() as i32,
            bottom: (height * scale).round() as i32,
        };
        if !custom_titlebar {
            unsafe {
                let _ = AdjustWindowRectExForDpi(&mut rect, WS_OVERLAPPEDWINDOW, false, Default::default(), dpi);
            }
        }
        let work_w = (wr - wl).max(320);
        let work_h = (wb - wt).max(240);
        let win_w = (rect.right - rect.left).min(work_w);
        let win_h = (rect.bottom - rect.top).min(work_h);
        let x = wl + ((work_w - win_w) / 2).max(0);
        let y = wt + ((work_h - win_h) / 2).max(0);

        let title: Vec<u16> = title.encode_utf16().chain(std::iter::once(0)).collect();
        unsafe {
            CreateWindowExW(
                Default::default(),
                w!("FileManager.Taut"),
                PCWSTR(title.as_ptr()),
                WS_OVERLAPPEDWINDOW,
                x,
                y,
                win_w,
                win_h,
                None,
                None,
                Some(instance()),
                None,
            )
            .expect("create window")
        }
    }

    fn instance() -> HINSTANCE {
        unsafe { GetModuleHandleW(None).unwrap_or_default().into() }
    }

    fn client_size(hwnd: HWND) -> (i32, i32) {
        let mut rect = RECT::default();
        unsafe {
            let _ = GetClientRect(hwnd, &mut rect);
        }
        ((rect.right - rect.left).max(1), (rect.bottom - rect.top).max(1))
    }

    fn pump() -> bool {
        let mut message = MSG::default();
        unsafe {
            while PeekMessageW(&mut message, None, 0, 0, PM_REMOVE).as_bool() {
                if message.message == WM_QUIT {
                    return false;
                }
                let _ = TranslateMessage(&message);
                DispatchMessageW(&message);
            }
        }
        true
    }

    fn show_preview(title: &str, hint: &str, action: DropAction, theme: DragPreviewTheme, cursor: ScreenPoint) {
        let scale = shell::dpi_scale_at(cursor);
        let new_state = PreviewState {
            title: title.to_string(),
            hint: hint.to_string(),
            action,
            theme,
            scale,
        };
        let state_changed = PREVIEW_STATE.with_borrow_mut(|cur| {
            let changed = *cur != new_state;
            if changed {
                *cur = new_state;
            }
            changed
        });

        let pw = (340.0 * scale).round() as i32;
        let ph = (78.0 * scale).round() as i32;
        let ox = cursor.0 + (14.0 * scale).round() as i32;
        let oy = cursor.1 + (16.0 * scale).round() as i32;

        let hwnd = PREVIEW.get();
        let (hwnd, created_now) = if hwnd == 0 {
            let created = unsafe {
                CreateWindowExW(
                    WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                    w!("FileManager.TautPreview"),
                    w!(""),
                    WS_POPUP,
                    ox,
                    oy,
                    pw,
                    ph,
                    None,
                    None,
                    Some(instance()),
                    None,
                )
                .unwrap_or_default()
            };
            if created.0.is_null() {
                return;
            }
            apply_dwm_chrome(created, theme.dark, false);
            unsafe {
                let _ = EnableWindow(created, false);
                shell::disable_window(created.0 as isize);
                let _ = ShowWindow(created, SW_SHOWNOACTIVATE);
            }
            PREVIEW.set(created.0 as isize);
            (created.0 as isize, true)
        } else {
            (hwnd, false)
        };

        shell::set_window_rect(hwnd, (ox, oy), (pw, ph));

        if created_now || state_changed {
            let active = action != DropAction::Cancel;
            let border_col = colorref(if active { theme.primary } else { theme.border });
            unsafe {
                let dark_val = BOOL::from(theme.dark);
                let _ = DwmSetWindowAttribute(
                    HWND(hwnd as _),
                    DWMWA_USE_IMMERSIVE_DARK_MODE,
                    &dark_val as *const _ as *const c_void,
                    std::mem::size_of::<BOOL>() as u32,
                );
                let _ = DwmSetWindowAttribute(
                    HWND(hwnd as _),
                    DWMWA_BORDER_COLOR,
                    &border_col as *const _ as *const c_void,
                    std::mem::size_of::<COLORREF>() as u32,
                );
                let _ = InvalidateRect(Some(HWND(hwnd as _)), None, false);
            }
        }
    }

    fn close_preview() {
        let hwnd = PREVIEW.replace(0);
        if hwnd != 0 {
            unsafe {
                let _ = DestroyWindow(HWND(hwnd as _));
            }
        }
    }

    /// Draws a crisp DPI-scaled 16×16 folder icon using GDI primitives.
    unsafe fn draw_folder_glyph(hdc: HDC, x: i32, y: i32, sz: i32, color: COLORREF) {
        let s = |v: f32| (v * sz as f32 / 16.0).round() as i32;
        unsafe {
            let brush = CreateSolidBrush(color);
            let pen = CreatePen(PS_SOLID, 1, color);
            let old_b = SelectObject(hdc, brush.into());
            let old_p = SelectObject(hdc, pen.into());
            // Folder tab
            let _ = RoundRect(hdc, x + s(1.0), y + s(3.0), x + s(7.5), y + s(7.0), s(2.0), s(2.0));
            // Folder body
            let _ = RoundRect(hdc, x + s(1.0), y + s(5.0), x + s(15.0), y + s(13.5), s(2.5), s(2.5));
            SelectObject(hdc, old_b);
            SelectObject(hdc, old_p);
            let _ = DeleteObject(brush.into());
            let _ = DeleteObject(pen.into());
        }
    }

    /// Draws a crisp DPI-scaled action glyph matching `DropAction`.
    unsafe fn draw_action_glyph(hdc: HDC, x: i32, y: i32, sz: i32, action: DropAction, color: COLORREF) {
        let s = |v: f32| (v * sz as f32 / 14.0).round() as i32;
        let stroke = (sz as f32 / 10.0).round().max(1.0) as i32;
        unsafe {
            let pen = CreatePen(PS_SOLID, stroke, color);
            let old_p = SelectObject(hdc, pen.into());
            let line = |x1: f32, y1: f32, x2: f32, y2: f32| {
                let _ = MoveToEx(hdc, x + s(x1), y + s(y1), None);
                let _ = LineTo(hdc, x + s(x2), y + s(y2));
            };
            match action {
                DropAction::Reorder => {
                    // Horizontal double arrow (ArrowLeftRight)
                    line(2.0, 5.0, 12.0, 5.0);
                    line(9.5, 2.5, 12.0, 5.0);
                    line(9.5, 7.5, 12.0, 5.0);
                    line(12.0, 10.0, 2.0, 10.0);
                    line(4.5, 7.5, 2.0, 10.0);
                    line(4.5, 12.5, 2.0, 10.0);
                }
                DropAction::NewWindow => {
                    // Window frame + header bar (AppWindow)
                    line(2.0, 3.0, 12.0, 3.0);
                    line(12.0, 3.0, 12.0, 11.0);
                    line(12.0, 11.0, 2.0, 11.0);
                    line(2.0, 11.0, 2.0, 3.0);
                    line(2.0, 6.0, 12.0, 6.0);
                }
                DropAction::MoveTo => {
                    // Square with arrow out up-right (SquareArrowOutUpRight)
                    line(7.0, 3.0, 2.5, 3.0);
                    line(2.5, 3.0, 2.5, 11.5);
                    line(2.5, 11.5, 11.0, 11.5);
                    line(11.0, 11.5, 11.0, 7.0);
                    line(6.5, 7.5, 12.0, 2.0);
                    line(8.5, 2.0, 12.0, 2.0);
                    line(12.0, 2.0, 12.0, 5.5);
                }
                DropAction::MoveWindow => {
                    // 4-way move cross (Move)
                    line(7.0, 2.0, 7.0, 12.0);
                    line(2.0, 7.0, 12.0, 7.0);
                    line(5.0, 4.0, 7.0, 2.0);
                    line(9.0, 4.0, 7.0, 2.0);
                    line(5.0, 10.0, 7.0, 12.0);
                    line(9.0, 10.0, 7.0, 12.0);
                    line(4.0, 5.0, 2.0, 7.0);
                    line(4.0, 9.0, 2.0, 7.0);
                    line(10.0, 5.0, 12.0, 7.0);
                    line(10.0, 9.0, 12.0, 7.0);
                }
                DropAction::Cancel => {
                    // Info glyph (circle-like frame + i)
                    let r = RECT { left: x + s(2.0), top: y + s(2.0), right: x + s(12.0), bottom: y + s(12.0) };
                    let brush = CreateSolidBrush(color);
                    let _ = FrameRect(hdc, &r, brush);
                    let _ = DeleteObject(brush.into());
                    line(7.0, 4.5, 7.0, 5.5);
                    line(7.0, 7.0, 7.0, 10.0);
                }
            }
            SelectObject(hdc, old_p);
            let _ = DeleteObject(pen.into());
        }
    }

    unsafe extern "system" fn preview_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
        if msg == WM_ERASEBKGND {
            return LRESULT(1);
        }
        if msg == WM_PAINT {
            let state = PREVIEW_STATE.with_borrow(|s| s.clone());
            let scale = state.scale.max(1.0);
            let active = state.action != DropAction::Cancel;
            let bg = colorref(state.theme.bg);
            let border = colorref(if active { state.theme.primary } else { state.theme.border });
            let text_col = colorref(state.theme.text);
            let hint_col = colorref(if active { state.theme.text } else { state.theme.muted });
            let glyph_col = colorref(if active { state.theme.primary } else { state.theme.muted });
            let folder_col = colorref(if state.theme.dark { 0xe5b567 } else { 0xd99b26 });

            let mut ps = PAINTSTRUCT::default();
            unsafe {
                let hdc = BeginPaint(hwnd, &mut ps);
                let mut rect = RECT::default();
                let _ = GetClientRect(hwnd, &mut rect);

                let bg_brush = CreateSolidBrush(bg);
                let _ = FillRect(hdc, &rect, bg_brush);
                let _ = DeleteObject(bg_brush.into());

                let border_brush = CreateSolidBrush(border);
                let _ = FrameRect(hdc, &rect, border_brush);
                let _ = DeleteObject(border_brush.into());

                let _ = SetBkMode(hdc, TRANSPARENT);
                let pad_x = (14.0 * scale).round() as i32;
                let pad_y = (12.0 * scale).round() as i32;
                let folder_sz = (16.0 * scale).round() as i32;
                let glyph_sz = (14.0 * scale).round() as i32;
                let gap = (8.0 * scale).round() as i32;
                let row1_h = (22.0 * scale).round() as i32;
                let row2_y = pad_y + row1_h + (6.0 * scale).round() as i32;
                let row2_h = (20.0 * scale).round() as i32;

                // Row 1: folder icon + semibold title
                draw_folder_glyph(hdc, pad_x, pad_y + (row1_h - folder_sz) / 2, folder_sz, folder_col);

                let title_font = CreateFontW(
                    -(14.0 * scale).round() as i32,
                    0,
                    0,
                    0,
                    FW_SEMIBOLD.0 as i32,
                    0,
                    0,
                    0,
                    DEFAULT_CHARSET,
                    OUT_DEFAULT_PRECIS,
                    CLIP_DEFAULT_PRECIS,
                    CLEARTYPE_QUALITY,
                    0,
                    w!("Segoe UI"),
                );
                let old_font = SelectObject(hdc, title_font.into());
                let _ = SetTextColor(hdc, text_col);
                let mut title_rect = RECT {
                    left: pad_x + folder_sz + gap,
                    top: pad_y,
                    right: (rect.right - pad_x).max(pad_x + folder_sz + gap),
                    bottom: pad_y + row1_h,
                };
                let mut title_w: Vec<u16> = state.title.encode_utf16().collect();
                let _ = DrawTextW(
                    hdc,
                    &mut title_w,
                    &mut title_rect,
                    DT_SINGLELINE | DT_END_ELLIPSIS | DT_VCENTER | DT_NOPREFIX,
                );

                // Row 2: action glyph + regular hint
                draw_action_glyph(hdc, pad_x + (folder_sz - glyph_sz) / 2, row2_y + (row2_h - glyph_sz) / 2, glyph_sz, state.action, glyph_col);

                let hint_font = CreateFontW(
                    -(12.0 * scale).round() as i32,
                    0,
                    0,
                    0,
                    FW_NORMAL.0 as i32,
                    0,
                    0,
                    0,
                    DEFAULT_CHARSET,
                    OUT_DEFAULT_PRECIS,
                    CLIP_DEFAULT_PRECIS,
                    CLEARTYPE_QUALITY,
                    0,
                    w!("Segoe UI"),
                );
                SelectObject(hdc, hint_font.into());
                let _ = SetTextColor(hdc, hint_col);
                let mut hint_rect = RECT {
                    left: pad_x + folder_sz + gap,
                    top: row2_y,
                    right: (rect.right - pad_x).max(pad_x + folder_sz + gap),
                    bottom: row2_y + row2_h,
                };
                let mut hint_w: Vec<u16> = state.hint.encode_utf16().collect();
                let _ = DrawTextW(
                    hdc,
                    &mut hint_w,
                    &mut hint_rect,
                    DT_SINGLELINE | DT_END_ELLIPSIS | DT_VCENTER | DT_NOPREFIX,
                );

                SelectObject(hdc, old_font);
                let _ = DeleteObject(title_font.into());
                let _ = DeleteObject(hint_font.into());
                let _ = EndPaint(hwnd, &ps);
            }
            return LRESULT(0);
        }
        unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
    }

    // --- IME Candidate Window Positioning ---

    fn update_ime_position(hwnd: HWND, area: Option<taut::Rect>, scale: f32) {
        let Some(r) = area else { return };
        let left = (r.x * scale).floor() as i32;
        let top = (r.y * scale).floor() as i32;
        let right = (r.right() * scale).ceil() as i32;
        let bottom = (r.bottom() * scale).ceil() as i32;
        let comp = COMPOSITIONFORM {
            dwStyle: CFS_POINT,
            ptCurrentPos: POINT { x: left, y: top },
            rcArea: RECT::default(),
        };
        let cand = CANDIDATEFORM {
            dwIndex: 0,
            dwStyle: CFS_EXCLUDE,
            ptCurrentPos: POINT { x: left, y: top },
            rcArea: RECT { left, top, right, bottom },
        };
        unsafe {
            let himc = ImmGetContext(hwnd);
            if !himc.is_invalid() {
                let _ = ImmSetCompositionWindow(himc, &comp);
                let _ = ImmSetCandidateWindow(himc, &cand);
                let _ = ImmReleaseContext(hwnd, himc);
            }
        }
    }

    fn current_mods(lparam: LPARAM) -> Mods {
        unsafe {
            Mods {
                ctrl: GetKeyState(VK_CONTROL.0 as i32) < 0,
                shift: GetKeyState(VK_SHIFT.0 as i32) < 0,
                alt: GetKeyState(VK_MENU.0 as i32) < 0 || ((lparam.0 >> 29) & 1) == 1,
            }
        }
    }

    fn screen_lparam_to_logical(hwnd: HWND, lparam: LPARAM, scale: f32) -> (f32, f32) {
        let mut p = POINT {
            x: (lparam.0 & 0xffff) as i16 as i32,
            y: ((lparam.0 >> 16) & 0xffff) as i16 as i32,
        };
        unsafe {
            let _ = ScreenToClient(hwnd, &mut p);
        }
        (p.x as f32 / scale, p.y as f32 / scale)
    }

    /// Handles `WM_NCCALCSIZE` for frameless windows, accounting for maximized frame insets
    /// and auto-hide taskbar edge reveal.
    unsafe fn handle_nccalcsize(hwnd: HWND, lparam: LPARAM) -> LRESULT {
        unsafe {
            let params = &mut *(lparam.0 as *mut NCCALCSIZE_PARAMS);
            let rect = &mut params.rgrc[0];
            if IsZoomed(hwnd).as_bool() {
                let dpi = GetDpiForWindow(hwnd).max(96);
                let pad = GetSystemMetricsForDpi(SM_CXPADDEDBORDER, dpi);
                let bx = GetSystemMetricsForDpi(SM_CXFRAME, dpi) + pad;
                let by = GetSystemMetricsForDpi(SM_CYFRAME, dpi) + pad;
                rect.left += bx;
                rect.right -= bx;
                rect.top += by;
                rect.bottom -= by;

                let mut abd = APPBARDATA {
                    cbSize: std::mem::size_of::<APPBARDATA>() as u32,
                    ..Default::default()
                };
                if (SHAppBarMessage(ABM_GETSTATE, &mut abd) & ABS_AUTOHIDE as usize) != 0 {
                    let mut pos = APPBARDATA {
                        cbSize: std::mem::size_of::<APPBARDATA>() as u32,
                        ..Default::default()
                    };
                    if SHAppBarMessage(ABM_GETTASKBARPOS, &mut pos) != 0 {
                        match pos.uEdge {
                            ABE_TOP => rect.top += 1,
                            ABE_LEFT => rect.left += 1,
                            ABE_RIGHT => rect.right -= 1,
                            _ => rect.bottom -= 1,
                        }
                    } else {
                        rect.bottom -= 1;
                    }
                }
            }
        }
        LRESULT(0)
    }

    /// Handles `WM_NCHITTEST` for frameless windows: resize borders, draggable caption,
    /// and custom titlebar controls (including `HTMAXBUTTON` for Windows 11 Snap Layouts).
    fn handle_nchittest(host: &Host, hwnd: HWND, lparam: LPARAM) -> LRESULT {
        let sx = (lparam.0 & 0xffff) as i16 as i32;
        let sy = ((lparam.0 >> 16) & 0xffff) as i16 as i32;

        if !unsafe { IsZoomed(hwnd).as_bool() } {
            let mut wr = RECT::default();
            unsafe {
                let _ = GetWindowRect(hwnd, &mut wr);
            }
            let border = (6.0 * host.scale).round().max(4.0) as i32;
            let left = sx < wr.left + border;
            let right = sx >= wr.right - border;
            let top = sy < wr.top + border;
            let bottom = sy >= wr.bottom - border;
            let hit = match (left, right, top, bottom) {
                (true, _, true, _) => Some(HTTOPLEFT),
                (_, true, true, _) => Some(HTTOPRIGHT),
                (true, _, _, true) => Some(HTBOTTOMLEFT),
                (_, true, _, true) => Some(HTBOTTOMRIGHT),
                (true, _, _, _) => Some(HTLEFT),
                (_, true, _, _) => Some(HTRIGHT),
                (_, _, true, _) => Some(HTTOP),
                (_, _, _, true) => Some(HTBOTTOM),
                _ => None,
            };
            if let Some(code) = hit {
                return LRESULT(code as isize);
            }
        }

        let (lx, ly) = screen_lparam_to_logical(hwnd, lparam, host.scale);
        let code = match unsafe { (host.titlebar_hit)(host.app, lx, ly) } {
            TitlebarHit::Client => HTCLIENT,
            TitlebarHit::Caption => HTCAPTION,
            TitlebarHit::MinButton => HTMINBUTTON,
            TitlebarHit::MaxButton => HTMAXBUTTON,
            TitlebarHit::CloseButton => HTCLOSE,
        };
        LRESULT(code as isize)
    }

    unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
        let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *mut Host;
        if ptr.is_null() {
            return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
        }
        let host = unsafe { &mut *ptr };
        match msg {
            WM_CLOSE => {
                close_popup(host);
                if crate::file_ops::running() > 0 {
                    host.close_when_idle = true;
                } else {
                    unsafe {
                        let _ = DestroyWindow(hwnd);
                    }
                }
                LRESULT(0)
            }
            WM_DESTROY => {
                close_popup(host);
                hooks::unregister_window(hwnd.0 as isize);
                OPEN.with_borrow_mut(|open| open.retain(|open| *open != hwnd.0 as isize));
                unsafe {
                    let _ = RemovePropW(hwnd, PROPERTY);
                    SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                }
                if OPEN.with_borrow(|open| open.is_empty()) {
                    unsafe { PostQuitMessage(0) };
                }
                LRESULT(0)
            }
            WM_COPYDATA if lparam.0 != 0 => {
                let data = unsafe { &*(lparam.0 as *const COPYDATASTRUCT) };
                LRESULT(receive_tab(host, data).unwrap_or(0))
            }
            WM_NCCALCSIZE if wparam.0 != 0 && host.custom_titlebar => unsafe { handle_nccalcsize(hwnd, lparam) },
            WM_NCHITTEST if host.custom_titlebar => handle_nchittest(host, hwnd, lparam),
            WM_NCMOUSEMOVE if host.custom_titlebar => {
                let hit = wparam.0 as u32;
                if matches!(hit, HTMINBUTTON | HTMAXBUTTON | HTCLOSE | HTCAPTION) {
                    if !host.nc_tracking {
                        let mut track = TRACKMOUSEEVENT {
                            cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                            dwFlags: TME_LEAVE | TME_NONCLIENT,
                            hwndTrack: hwnd,
                            dwHoverTime: 0,
                        };
                        unsafe {
                            let _ = TrackMouseEvent(&mut track);
                        }
                        host.nc_tracking = true;
                    }
                    let (lx, ly) = screen_lparam_to_logical(hwnd, lparam, host.scale);
                    if host.ui.event(Event::Move(pt(lx, ly))) {
                        host.waiting = true;
                    }
                }
                unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
            }
            WM_NCMOUSELEAVE if host.custom_titlebar => {
                host.nc_tracking = false;
                if !host.tracking && host.ui.event(Event::Leave) {
                    host.waiting = true;
                }
                LRESULT(0)
            }
            WM_NCLBUTTONDOWN => {
                close_popup(host);
                let hit = wparam.0 as u32;
                if host.custom_titlebar && matches!(hit, HTMINBUTTON | HTMAXBUTTON | HTCLOSE) {
                    host.nc_pressed = Some(hit);
                    let (lx, ly) = screen_lparam_to_logical(hwnd, lparam, host.scale);
                    let mut heard = host.ui.event(Event::Move(pt(lx, ly)));
                    heard |= host.ui.event(Event::Press(Button::Left, current_mods(LPARAM(0))));
                    if heard {
                        host.waiting = true;
                    }
                    // Swallow so DefWindowProcW never draws legacy Win10 caption buttons.
                    return LRESULT(0);
                }
                unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
            }
            WM_NCLBUTTONUP => {
                let hit = wparam.0 as u32;
                if host.custom_titlebar && matches!(hit, HTMINBUTTON | HTMAXBUTTON | HTCLOSE) {
                    let matched = host.nc_pressed.take() == Some(hit);
                    let (lx, ly) = screen_lparam_to_logical(hwnd, lparam, host.scale);
                    let _ = host.ui.event(Event::Move(pt(lx, ly)));
                    let _ = host.ui.event(Event::Release(Button::Left));
                    host.waiting = true;
                    if matched {
                        redraw(host);
                        if let Some(cmd) = unsafe { (host.take_window_command)(host.app) } {
                            execute_window_command(hwnd, cmd);
                        } else {
                            let fallback = match hit {
                                HTMINBUTTON => WindowCommand::Minimize,
                                HTMAXBUTTON => WindowCommand::ToggleMaximize,
                                _ => WindowCommand::Close,
                            };
                            execute_window_command(hwnd, fallback);
                        }
                    }
                    return LRESULT(0);
                }
                host.nc_pressed = None;
                unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
            }
            WM_NCLBUTTONDBLCLK
                if host.custom_titlebar && matches!(wparam.0 as u32, HTMINBUTTON | HTMAXBUTTON | HTCLOSE) =>
            {
                LRESULT(0)
            }
            WM_NCRBUTTONDOWN => {
                close_popup(host);
                unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
            }
            WM_ERASEBKGND => LRESULT(1),
            WM_PAINT => {
                host.presenter.paint_wm_paint(&mut host.ui);
                LRESULT(0)
            }
            WM_ENTERSIZEMOVE => {
                close_popup(host);
                host.in_size_move = true;
                LRESULT(0)
            }
            WM_EXITSIZEMOVE => {
                host.in_size_move = false;
                host.ui.set_refresh_hz(monitor_hz_for(hwnd, host.scale));
                LRESULT(0)
            }
            WM_MOVE => {
                close_popup(host);
                LRESULT(0)
            }
            WM_SIZE => {
                close_popup(host);
                let zoomed = unsafe { IsZoomed(hwnd).as_bool() };
                if zoomed != host.maximized {
                    host.maximized = zoomed;
                    let mut place = host.ui.window_placement().unwrap_or_default();
                    place.maximized = zoomed;
                    host.ui.set_window_placement(place);
                }
                if wparam.0 != SIZE_MINIMIZED as usize {
                    let (w, h) = client_size(hwnd);
                    host.presenter.resize(w as usize, h as usize);
                    host.ui.resize(Size { w: w as f32 / host.scale, h: h as f32 / host.scale }, host.scale);
                    host.ui.set_refresh_hz(monitor_hz_for(hwnd, host.scale));
                    host.waiting = true;
                    // Immediate synchronous redraw eliminates black edges during live resize & snap.
                    redraw(host);
                }
                LRESULT(0)
            }
            WM_DPICHANGED => {
                close_popup(host);
                host.scale = unsafe { GetDpiForWindow(hwnd) }.max(96) as f32 / 96.0;
                let suggested = unsafe { &*(lparam.0 as *const RECT) };
                unsafe {
                    let _ = SetWindowPos(
                        hwnd,
                        None,
                        suggested.left,
                        suggested.top,
                        suggested.right - suggested.left,
                        suggested.bottom - suggested.top,
                        SWP_NOZORDER | SWP_NOACTIVATE,
                    );
                }
                let (w, h) = client_size(hwnd);
                host.presenter.resize(w as usize, h as usize);
                host.ui.resize(Size { w: w as f32 / host.scale, h: h as f32 / host.scale }, host.scale);
                host.ui.set_refresh_hz(monitor_hz_for(hwnd, host.scale));
                host.waiting = true;
                redraw(host);
                LRESULT(0)
            }
            WM_DISPLAYCHANGE => {
                host.ui.set_refresh_hz(monitor_hz_for(hwnd, host.scale));
                if let Some(popup) = host.popup.as_mut() {
                    popup.ui.set_refresh_hz(monitor_hz_for(popup.hwnd, popup.scale));
                }
                LRESULT(0)
            }
            WM_GETMINMAXINFO => {
                let info = unsafe { &mut *(lparam.0 as *mut MINMAXINFO) };
                info.ptMinTrackSize.x = (host.min.0 * host.scale).round() as i32;
                info.ptMinTrackSize.y = (host.min.1 * host.scale).round() as i32;
                LRESULT(0)
            }
            WM_SETCURSOR => {
                let hit = lparam.0 as u32 & 0xffff;
                if hit == HTCLIENT
                    || (host.custom_titlebar && matches!(hit, HTMINBUTTON | HTMAXBUTTON | HTCLOSE))
                {
                    let cur = if hit == HTCLIENT { host.ui.cursor() } else { Cursor::Arrow };
                    unsafe {
                        let _ = SetCursor(Some(cached_cursor(cur)));
                    }
                    LRESULT(1)
                } else {
                    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
                }
            }
            WM_ACTIVATE => {
                if (wparam.0 & 0xffff) == WA_INACTIVE as usize {
                    close_popup(host);
                }
                unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
            }
            WM_ACTIVATEAPP => {
                if wparam.0 == 0 {
                    close_popup(host);
                }
                unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
            }
            WM_CANCELMODE => {
                close_popup(host);
                unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
            }
            WM_MOUSEMOVE => {
                if !host.tracking {
                    let mut track = TRACKMOUSEEVENT {
                        cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                        dwFlags: TME_LEAVE,
                        hwndTrack: hwnd,
                        dwHoverTime: 0,
                    };
                    unsafe {
                        let _ = TrackMouseEvent(&mut track);
                    }
                    host.tracking = true;
                }
                forward(host, msg, wparam, lparam);
                LRESULT(0)
            }
            WM_MOUSELEAVE => {
                host.tracking = false;
                if !host.nc_tracking {
                    forward(host, msg, wparam, lparam);
                }
                LRESULT(0)
            }
            WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN => {
                host.nc_pressed = None;
                if host.popup.is_some() {
                    close_popup(host);
                    // Left/middle click outside dismisses the popup cleanly; right-click immediately
                    // forwards so right-clicking a new target opens its menu in one click.
                    if msg != WM_RBUTTONDOWN {
                        return LRESULT(0);
                    }
                }
                unsafe {
                    SetCapture(hwnd);
                }
                forward(host, msg, wparam, lparam);
                LRESULT(0)
            }
            WM_LBUTTONUP | WM_RBUTTONUP | WM_MBUTTONUP => {
                host.nc_pressed = None;
                if wparam.0 & 0x13 == 0 {
                    unsafe {
                        let _ = ReleaseCapture();
                    }
                }
                forward(host, msg, wparam, lparam);
                if msg == WM_LBUTTONUP && unsafe { (host.tab_drag)(host.app) }.is_some() {
                    let cursor = shell::cursor_pos();
                    if shell::root_window_at(cursor) != hwnd.0 as isize {
                        host.drop_outside = true;
                    } else {
                        clear_hover(host, "", cursor);
                        close_preview();
                        host.last_drag_cursor = None;
                        host.last_drag_action = None;
                        unsafe { (host.end_tab_drag)(host.app) };
                    }
                }
                LRESULT(0)
            }
            WM_XBUTTONDOWN => {
                close_popup(host);
                let button = ((wparam.0 >> 16) & 0xffff) as u16;
                if button == XBUTTON1 {
                    unsafe { (host.navigate_button)(host.app, false) };
                    host.waiting = true;
                    LRESULT(1)
                } else if button == XBUTTON2 {
                    unsafe { (host.navigate_button)(host.app, true) };
                    host.waiting = true;
                    LRESULT(1)
                } else {
                    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
                }
            }
            WM_XBUTTONUP => LRESULT(1),
            WM_IME_STARTCOMPOSITION | WM_IME_COMPOSITION => {
                update_ime_position(hwnd, host.ui.ime_area(), host.scale);
                unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
            }
            WM_KEYDOWN => {
                if host.popup.is_some() {
                    forward_popup(host, msg, wparam, lparam);
                    return LRESULT(0);
                }
                let mods = current_mods(lparam);
                if !forward(host, msg, wparam, lparam)
                    && unsafe { (host.extra_key_event)(host.app, wparam.0 as u32, mods) }
                {
                    host.waiting = true;
                }
                LRESULT(0)
            }
            WM_KEYUP | WM_CHAR => {
                if host.popup.is_some() {
                    forward_popup(host, msg, wparam, lparam);
                } else {
                    forward(host, msg, wparam, lparam);
                }
                LRESULT(0)
            }
            WM_SYSKEYDOWN => {
                if host.popup.is_some() {
                    forward_popup(host, msg, wparam, lparam);
                    return LRESULT(0);
                }
                let mods = current_mods(lparam);
                let handled = forward(host, msg, wparam, lparam)
                    || unsafe { (host.extra_key_event)(host.app, wparam.0 as u32, mods) };
                if handled {
                    host.waiting = true;
                }
                let is_system_shortcut = wparam.0 == VK_F4.0 as usize || wparam.0 == VK_SPACE.0 as usize;
                if handled && !is_system_shortcut {
                    host.suppress_syschar = true;
                    LRESULT(0)
                } else {
                    host.suppress_syschar = false;
                    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
                }
            }
            WM_SYSCHAR => {
                if std::mem::take(&mut host.suppress_syschar) && wparam.0 != ' ' as usize {
                    LRESULT(0)
                } else {
                    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
                }
            }
            _ if msg == hooks::wake_message() => {
                drain_hooks(host);
                host.waiting = true;
                if let Some(popup) = host.popup.as_mut() {
                    popup.waiting = true;
                }
                if host.in_drag && host.waiting {
                    redraw(host);
                }
                LRESULT(0)
            }
            _ if msg == hooks::folder_watch_message() || msg == hooks::bin_watch_message() => {
                hooks::unlock_shell_notify(wparam.0, lparam.0);
                if msg == hooks::folder_watch_message() {
                    unsafe { (host.folder_changed)(host.app) };
                } else {
                    unsafe { (host.bin_changed)(host.app) };
                }
                host.waiting = true;
                LRESULT(0)
            }
            _ => {
                if forward(host, msg, wparam, lparam) {
                    LRESULT(0)
                } else {
                    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
                }
            }
        }
    }

    fn drain_hooks(host: &mut Host) {
        drain_one(host);
    }

    fn drain_all<A>(windows: &mut [Box<Live<A>>]) {
        while let Some((hwnd, event)) = hooks::poll() {
            let target = windows.iter_mut().find(|live| hwnd == 0 || live.host.hwnd.0 as isize == hwnd);
            if let Some(live) = target {
                unsafe { (live.host.on_hook)(live.host.app, event) };
                live.host.waiting = true;
            }
        }
    }

    fn drain_one(host: &mut Host) {
        while let Some((hwnd, event)) = hooks::poll() {
            if hwnd != 0 && hwnd != host.hwnd.0 as isize {
                if let Some(other) = host_of(hwnd) {
                    unsafe {
                        ((*other).on_hook)((*other).app, event);
                        (*other).waiting = true;
                    }
                }
            } else {
                unsafe { (host.on_hook)(host.app, event) };
                host.waiting = true;
            }
        }
    }

    fn redraw(host: &mut Host) {
        if host.redrawing {
            return;
        }
        host.redrawing = true;
        host.ui.set_time(host.started.elapsed());
        let describe = host.describe;
        let call = host.call;
        host.ui.run(&mut |ui| unsafe { describe(call, ui) });
        host.waiting = false;
        host.presenter.present(&mut host.ui);
        unsafe { (host.after_paint)(host.app) };
        host.redrawing = false;
    }

    fn forward(host: &mut Host, msg: u32, wparam: WPARAM, lparam: LPARAM) -> bool {
        let mut heard = false;
        unsafe {
            host.messages.events(msg, wparam.0, lparam.0, host.scale, |event| {
                heard |= host.ui.event(event);
            });
        }
        if heard {
            host.waiting = true;
        }
        heard
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn colorref_uses_bgr_byte_order() {
            // 0x112233 -> R=0x11, G=0x22, B=0x33 -> COLORREF 0x00332211
            assert_eq!(colorref(0x112233).0, 0x0033_2211);
            // Blue accent 0x4C8DFF -> R=0x4C, G=0x8D, B=0xFF -> COLORREF 0x00FF8D4C
            assert_eq!(colorref(0x4C8DFF).0, 0x00FF_8D4C);
        }

        #[test]
        fn popup_spec_flips_up_near_bottom_and_left_near_right() {
            let work = (0, 0, 1920, 1040);
            let normal = compute_popup_spec_in(
                PopupRequest { anchor_x: 200, anchor_y: 200, width: 280.0, height: 300.0 },
                work,
                1.0,
                None,
            );
            assert!(!normal.flip_up);
            assert_eq!((normal.screen_x, normal.screen_y), (200, 200));

            let near_bottom_right = compute_popup_spec_in(
                PopupRequest { anchor_x: 1850, anchor_y: 950, width: 280.0, height: 300.0 },
                work,
                1.0,
                None,
            );
            assert!(near_bottom_right.flip_up);
            assert_eq!(near_bottom_right.screen_x, 1850 - 280);
            assert_eq!(near_bottom_right.screen_y, 950 - 300);

            // Growing taller with keep_flip=Some(false) preserves downward growth
            let grown = compute_popup_spec_in(
                PopupRequest { anchor_x: 200, anchor_y: 600, width: 280.0, height: 500.0 },
                work,
                1.0,
                Some(false),
            );
            assert!(!grown.flip_up);
            assert!(grown.screen_y + 500 <= 1040);
        }
    }
}
