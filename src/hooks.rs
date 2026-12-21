//! Win32 hooks on the app's windows, and the channel that brings what they receive to
//! the views:
//! - the drop target (`dnd`) reports drops and what a drag hovers;
//! - the shell's change notifications for the listed folder (never recursive) are
//!   posted to the window, which unlocks them and queues `FolderChanged` / `BinChanged`;
//! - `wake` posts a message so the host drains queued events while OLE's drag loop
//!   blocks the taut host loop.
//!
//! Hooks run inside the window procedure or Windows' drag loop, so they only queue
//! `HookEvent`s. The taut host drains them with `poll`.

use std::cell::RefCell;
use std::path::{Path, PathBuf};

use futures::channel::mpsc::{UnboundedReceiver, UnboundedSender, unbounded};

use crate::dnd::{DropKind, SpotKey, Target};

pub enum HookEvent {
    /// A file drag hovers another zone (or none).
    DropHover(Option<SpotKey>),
    /// Files were dropped on a zone.
    DropFiles { paths: Vec<PathBuf>, target: Target, kind: DropKind },
    /// A drag holding folders came over the window, or left it.
    DraggingFolders(bool),
    /// A file drag started by this window is over; `dropped` if it went somewhere.
    FileDragEnded { dropped: bool },
}

thread_local! {
    static EVENTS: RefCell<Option<UnboundedSender<(isize, HookEvent)>>> = const { RefCell::new(None) };
    /// The taut host polls this.
    static HOST_RX: RefCell<Option<UnboundedReceiver<(isize, HookEvent)>>> = const { RefCell::new(None) };
}

/// Creates the channel. Call once, on the UI thread, before any window opens.
pub fn init() -> UnboundedReceiver<(isize, HookEvent)> {
    let (tx, rx) = unbounded();
    EVENTS.set(Some(tx));
    rx
}

/// Same as [`init`], keeping the receiver for [`poll`].
pub fn init_host() {
    HOST_RX.replace(Some(init()));
}

/// The next queued event, if the taut host owns the receiver.
pub fn poll() -> Option<(isize, HookEvent)> {
    HOST_RX.with_borrow_mut(|rx| rx.as_mut().and_then(|rx| rx.try_recv().ok()))
}

/// Queues an event for the view of window `hwnd`.
pub fn send(hwnd: isize, event: HookEvent) {
    EVENTS.with_borrow(|events| {
        if let Some(events) = events {
            let _ = events.unbounded_send((hwnd, event));
        }
    });
    #[cfg(windows)]
    win::wake(hwnd);
}

#[cfg(windows)]
pub use win::*;

#[cfg(windows)]
mod win {
    use super::*;
    use std::os::windows::ffi::OsStrExt;
    use std::sync::{LazyLock, Mutex, OnceLock};

    use windows::Win32::Foundation::{HANDLE, HWND, LPARAM, WPARAM};
    use windows::Win32::UI::Shell::{
        ILFree, SHCNE_ATTRIBUTES, SHCNE_CREATE, SHCNE_DELETE, SHCNE_MKDIR, SHCNE_RENAMEFOLDER, SHCNE_RENAMEITEM,
        SHCNE_RMDIR, SHCNE_UPDATEDIR, SHCNE_UPDATEITEM, SHCNRF_InterruptLevel, SHCNRF_NewDelivery, SHCNRF_ShellLevel,
        SHChangeNotification_Lock, SHChangeNotification_Unlock, SHChangeNotifyDeregister, SHChangeNotifyEntry,
        SHChangeNotifyRegister, SHParseDisplayName,
    };
    use windows::Win32::UI::WindowsAndMessaging::{PostMessageW, RegisterWindowMessageW};
    use windows::core::{PCWSTR, w};

    static FOLDER_CHANGED: OnceLock<u32> = OnceLock::new();
    static BIN_CHANGED: OnceLock<u32> = OnceLock::new();
    static HOOK_WAKE: OnceLock<u32> = OnceLock::new();
    static WINDOWS: LazyLock<Mutex<Vec<isize>>> = LazyLock::new(|| Mutex::new(Vec::new()));

    fn hook_wake_message() -> u32 {
        *HOOK_WAKE.get_or_init(|| unsafe { RegisterWindowMessageW(w!("FileManager.Hook")) })
    }

    /// Registers an open host window so background threads can wake it via [`wake_all`].
    pub fn register_window(hwnd: isize) {
        if hwnd == 0 {
            return;
        }
        if let Ok(mut list) = WINDOWS.lock()
            && !list.contains(&hwnd)
        {
            list.push(hwnd);
        }
    }

    /// Unregisters a closed host window.
    pub fn unregister_window(hwnd: isize) {
        if let Ok(mut list) = WINDOWS.lock() {
            list.retain(|&h| h != hwnd);
        }
    }

    /// Wakes `hwnd` so its host can drain queued hook events (needed while OLE's drag loop
    /// blocks the taut host loop).
    pub fn wake(hwnd: isize) {
        if hwnd == 0 {
            return;
        }
        unsafe {
            let _ = PostMessageW(Some(HWND(hwnd as _)), hook_wake_message(), WPARAM(0), LPARAM(0));
        }
    }

    /// Wakes every open host window from any thread (e.g. background icon, size, file-op, or
    /// shell-menu workers), eliminating idle polling.
    pub fn wake_all() {
        let hwnds: Vec<isize> = WINDOWS.lock().map(|list| list.clone()).unwrap_or_default();
        if hwnds.is_empty() {
            return;
        }
        let msg = hook_wake_message();
        for hwnd in hwnds {
            if hwnd != 0 {
                unsafe {
                    let _ = PostMessageW(Some(HWND(hwnd as _)), msg, WPARAM(0), LPARAM(0));
                }
            }
        }
    }

    /// The message [`wake`] and [`wake_all`] post.
    pub fn wake_message() -> u32 {
        hook_wake_message()
    }

    /// The message the shell sends when the watched folder changes.
    fn folder_changed_message() -> u32 {
        *FOLDER_CHANGED.get_or_init(|| unsafe { RegisterWindowMessageW(w!("FileManager.FolderChanged")) })
    }

    /// The message the shell sends when a Recycle Bin folder changes.
    fn bin_changed_message() -> u32 {
        *BIN_CHANGED.get_or_init(|| unsafe { RegisterWindowMessageW(w!("FileManager.BinChanged")) })
    }

    /// Change notifications for some folders (not their subfolders) while this lives.
    pub struct Watch(u32);

    impl Drop for Watch {
        fn drop(&mut self) {
            unsafe {
                let _ = SHChangeNotifyDeregister(self.0);
            }
        }
    }

    /// The message the shell posts to `hwnd` when the watched folder changes.
    pub fn folder_watch_message() -> u32 {
        folder_changed_message()
    }

    /// The message the shell posts to `hwnd` when a Recycle Bin folder changes.
    pub fn bin_watch_message() -> u32 {
        bin_changed_message()
    }

    /// Unlocks a `SHCNRF_NewDelivery` notification. Call for every folder/bin watch message.
    pub fn unlock_shell_notify(wparam: usize, lparam: isize) {
        unsafe {
            let lock = SHChangeNotification_Lock(HANDLE(wparam as _), lparam as u32, None, None);
            if !lock.is_invalid() {
                let _ = SHChangeNotification_Unlock(lock);
            }
        }
    }

    /// Watches `folder` for window `hwnd`: its window procedure queues `FolderChanged`.
    pub fn watch(hwnd: isize, folder: &Path) -> Option<Watch> {
        register(hwnd, std::slice::from_ref(&folder.to_path_buf()), folder_changed_message())
    }

    /// Watches the Recycle Bin's folders for window `hwnd`: its window procedure queues `BinChanged`.
    pub fn watch_bin(hwnd: isize) -> Option<Watch> {
        register(hwnd, &crate::recycle::bins(), bin_changed_message())
    }

    fn register(hwnd: isize, folders: &[PathBuf], message: u32) -> Option<Watch> {
        unsafe {
            let mut entries = Vec::new();
            for folder in folders {
                let path: Vec<u16> = folder.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
                let mut pidl = std::ptr::null_mut();
                if SHParseDisplayName(PCWSTR(path.as_ptr()), None, &mut pidl, 0, None).is_ok() {
                    entries.push(SHChangeNotifyEntry { pidl, fRecursive: false.into() });
                }
            }
            if entries.is_empty() {
                return None;
            }
            let events = SHCNE_CREATE
                | SHCNE_DELETE
                | SHCNE_MKDIR
                | SHCNE_RMDIR
                | SHCNE_RENAMEITEM
                | SHCNE_RENAMEFOLDER
                | SHCNE_UPDATEITEM
                | SHCNE_UPDATEDIR
                | SHCNE_ATTRIBUTES;
            let id = SHChangeNotifyRegister(
                HWND(hwnd as _),
                SHCNRF_InterruptLevel | SHCNRF_ShellLevel | SHCNRF_NewDelivery,
                events.0 as i32,
                message,
                entries.len() as i32,
                entries.as_ptr(),
            );
            // The shell keeps copies of the items.
            for entry in entries {
                ILFree(Some(entry.pidl));
            }
            (id != 0).then_some(Watch(id))
        }
    }
}

#[cfg(not(windows))]
mod fallback {
    use super::*;
    pub fn register_window(_hwnd: isize) {}
    pub fn unregister_window(_hwnd: isize) {}
    pub fn wake(_hwnd: isize) {}
    pub fn wake_all() {}
    pub fn wake_message() -> u32 {
        0
    }
    pub struct Watch;
    pub fn watch(_hwnd: isize, _folder: &Path) -> Option<Watch> {
        None
    }
    pub fn watch_bin(_hwnd: isize) -> Option<Watch> {
        None
    }
    pub fn folder_watch_message() -> u32 {
        0
    }
    pub fn bin_watch_message() -> u32 {
        0
    }
    pub fn unlock_shell_notify(_wparam: usize, _lparam: isize) {}
}
#[cfg(not(windows))]
pub use fallback::*;
