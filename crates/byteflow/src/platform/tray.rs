//! Notification-area (tray) icon. Closing the window hides it here instead
//! of quitting; the icon's menu reopens ByteFlow or quits it.
//!
//! Windows only: a hidden window on its own thread owns the icon. The main
//! window is shown/hidden with plain Win32 calls, because a hidden eframe
//! window gets no frames to act on viewport commands.

use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};

/// The eframe window (set on the first frame).
static MAIN: AtomicIsize = AtomicIsize::new(0);
static HIDDEN: AtomicBool = AtomicBool::new(false);
/// "Quit" was chosen: the next close request really closes.
static QUIT: AtomicBool = AtomicBool::new(false);
/// The tray window, once its icon is up.
static TRAY: AtomicIsize = AtomicIsize::new(0);

pub fn set_main(hwnd: isize) {
    MAIN.store(hwnd, Ordering::SeqCst);
}
pub fn hidden() -> bool {
    HIDDEN.load(Ordering::SeqCst)
}
pub fn quitting() -> bool {
    QUIT.load(Ordering::SeqCst)
}
/// The next close request quits instead of hiding (updater, tray "Quit").
pub fn allow_close() {
    QUIT.store(true, Ordering::SeqCst);
}
/// Close-to-tray only works when there's an icon to come back from.
pub fn active() -> bool {
    TRAY.load(Ordering::SeqCst) != 0 && MAIN.load(Ordering::SeqCst) != 0
}

#[cfg(windows)]
mod imp {
    use super::*;
    use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::UI::Shell::{NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NOTIFYICONDATAW, Shell_NotifyIconW};
    use windows_sys::Win32::UI::WindowsAndMessaging::*;

    const CALLBACK: u32 = WM_APP + 1;
    const CMD_OPEN: usize = 1;
    const CMD_QUIT: usize = 2;
    static TASKBAR_CREATED: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(Some(0)).collect()
    }

    fn icon_data(hwnd: HWND) -> NOTIFYICONDATAW {
        // SAFETY: zeroed NOTIFYICONDATAW is a valid starting value.
        let mut nid: NOTIFYICONDATAW = unsafe { std::mem::zeroed() };
        nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
        nid.hWnd = hwnd;
        nid.uID = 1;
        nid
    }

    unsafe fn add_icon(hwnd: HWND) -> bool {
        let mut nid = icon_data(hwnd);
        nid.uFlags = NIF_ICON | NIF_MESSAGE | NIF_TIP;
        nid.uCallbackMessage = CALLBACK;
        // SAFETY: resource 1 is the app icon embedded by build.rs.
        nid.hIcon = unsafe { LoadIconW(GetModuleHandleW(std::ptr::null()), 1 as _) };
        for (d, s) in nid.szTip.iter_mut().zip("ByteFlow".encode_utf16()) {
            *d = s;
        }
        unsafe { Shell_NotifyIconW(NIM_ADD, &nid) != 0 }
    }

    pub fn show_main() {
        let h = MAIN.load(Ordering::SeqCst) as HWND;
        if h.is_null() {
            return;
        }
        HIDDEN.store(false, Ordering::SeqCst);
        // SAFETY: h is eframe's live top-level window.
        unsafe {
            ShowWindow(h, if IsIconic(h) != 0 { SW_RESTORE } else { SW_SHOW });
            SetForegroundWindow(h);
        }
    }

    pub fn hide_main() {
        let h = MAIN.load(Ordering::SeqCst) as HWND;
        if !h.is_null() {
            HIDDEN.store(true, Ordering::SeqCst);
            // SAFETY: as above.
            unsafe { ShowWindow(h, SW_HIDE) };
        }
    }

    pub fn quit() {
        allow_close();
        show_main();
        let h = MAIN.load(Ordering::SeqCst) as HWND;
        // SAFETY: as above; WM_CLOSE goes through eframe's normal exit path.
        unsafe { PostMessageW(h, WM_CLOSE, 0, 0) };
    }

    pub fn remove() {
        let t = TRAY.swap(0, Ordering::SeqCst) as HWND;
        if !t.is_null() {
            // SAFETY: deletes the icon this process added.
            unsafe { Shell_NotifyIconW(NIM_DELETE, &icon_data(t)) };
        }
    }

    unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
        if msg == CALLBACK {
            match lp as u32 {
                WM_LBUTTONUP | WM_LBUTTONDBLCLK => show_main(),
                WM_RBUTTONUP | WM_CONTEXTMENU => unsafe {
                    let menu = CreatePopupMenu();
                    AppendMenuW(menu, MF_STRING, CMD_OPEN, wide("Open ByteFlow").as_ptr());
                    AppendMenuW(menu, MF_SEPARATOR, 0, std::ptr::null());
                    AppendMenuW(menu, MF_STRING, CMD_QUIT, wide("Quit ByteFlow").as_ptr());
                    let mut pt = POINT { x: 0, y: 0 };
                    GetCursorPos(&mut pt);
                    // Required so the menu closes when clicking elsewhere.
                    SetForegroundWindow(hwnd);
                    let cmd = TrackPopupMenu(menu, TPM_RETURNCMD | TPM_RIGHTBUTTON | TPM_BOTTOMALIGN, pt.x, pt.y, 0, hwnd, std::ptr::null());
                    PostMessageW(hwnd, WM_NULL, 0, 0);
                    DestroyMenu(menu);
                    match cmd as usize {
                        CMD_OPEN => show_main(),
                        CMD_QUIT => quit(),
                        _ => {}
                    }
                },
                _ => {}
            }
            return 0;
        }
        // Explorer restarted: the icon is gone, put it back.
        if msg != 0 && msg == TASKBAR_CREATED.load(Ordering::SeqCst) {
            unsafe { add_icon(hwnd) };
            return 0;
        }
        unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
    }

    pub fn spawn() {
        std::thread::Builder::new()
            .name("tray".into())
            .spawn(|| unsafe {
                // SAFETY: standard window-class registration and message loop
                // on this thread; strings outlive the calls.
                let class = wide("ByteFlowTray");
                let hinst = GetModuleHandleW(std::ptr::null());
                let wc = WNDCLASSW { lpfnWndProc: Some(wndproc), hInstance: hinst, lpszClassName: class.as_ptr(), ..std::mem::zeroed() };
                RegisterClassW(&wc);
                TASKBAR_CREATED.store(RegisterWindowMessageW(wide("TaskbarCreated").as_ptr()), Ordering::SeqCst);
                let hwnd = CreateWindowExW(0, class.as_ptr(), class.as_ptr(), 0, 0, 0, 0, 0, std::ptr::null_mut(), std::ptr::null_mut(), hinst, std::ptr::null());
                if hwnd.is_null() || !add_icon(hwnd) {
                    return;
                }
                TRAY.store(hwnd as isize, Ordering::SeqCst);
                let mut msg: MSG = std::mem::zeroed();
                while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
                    TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            })
            .ok();
    }
}

#[cfg(not(windows))]
mod imp {
    pub fn show_main() {}
    pub fn hide_main() {}
    pub fn remove() {}
    pub fn spawn() {}
}

pub use imp::{hide_main, remove, show_main, spawn};
