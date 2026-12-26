//! A Windows window without the system title bar: the video reaches the top
//! edge and Nitrate draws the title and the window buttons itself.
//!
//! The window keeps its normal frame styles, so the shadow, rounded corners,
//! edge snapping, animations and the resize borders stay the system's own.
//! Only the space of the title bar goes to the client area, and hit testing
//! tells Windows where the title bar and its buttons are. That is also what
//! opens the snap layouts over the maximise button in Windows 11.
//!
//! winit has no hooks for these messages, so [`window_proc`] runs before
//! winit's own window procedure and passes on everything else.

use nitrate_ui::{Layout, TitleBarHit, WindowButton};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicIsize, AtomicU32, Ordering};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow, ScreenToClient,
};
use windows::Win32::UI::HiDpi::{GetDpiForWindow, GetSystemMetricsForDpi};
use windows::Win32::UI::Input::KeyboardAndMouse::{TME_LEAVE, TME_NONCLIENT, TRACKMOUSEEVENT, TrackMouseEvent};
use windows::Win32::UI::Shell::{
    ABE_BOTTOM, ABE_LEFT, ABE_RIGHT, ABE_TOP, ABM_GETAUTOHIDEBAREX, ABM_GETSTATE, ABS_AUTOHIDE, APPBARDATA,
    SHAppBarMessage,
};
use windows::Win32::UI::WindowsAndMessaging::*;
use winit::event_loop::ActiveEventLoop;
use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
use winit::window::{Window, WindowAttributes};

const DEFAULT_DPI: f32 = 96.0;
/// What stays free next to a hidden taskbar so the pointer can bring it back.
const AUTOHIDE_GAP: i32 = 2;
/// [`PRESSED`] when no button is held down.
const NOT_PRESSED: u32 = 0;

/// Where the pointer is in the title bar.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Pointer {
    pub over: bool,
    pub button: Option<WindowButton>,
    pub pressed: bool,
}

type Notify = Box<dyn Fn(Pointer) + Send + Sync>;

static NOTIFY: OnceLock<Notify> = OnceLock::new();
/// winit's window procedure, once ours runs before it. There is one window.
static WINIT_PROC: AtomicIsize = AtomicIsize::new(0);
/// The hit-test code of the button that is held down.
static PRESSED: AtomicU32 = AtomicU32::new(NOT_PRESSED);

/// Reports pointer changes in the title bar; winit only knows the client area.
pub fn listen(notify: impl Fn(Pointer) + Send + Sync + 'static) {
    let _ = NOTIFY.set(Box::new(notify));
}

/// Whether the title bar is Nitrate's. If not, the system's is still there.
pub fn is_ours() -> bool {
    WINIT_PROC.load(Ordering::Relaxed) != 0
}

/// Creates the player window. It is shown after the system title bar is gone.
pub fn create_window(event_loop: &ActiveEventLoop, attrs: WindowAttributes) -> Result<Window, String> {
    let window = event_loop.create_window(attrs.with_visible(false)).map_err(|e| e.to_string())?;
    if let Some(hwnd) = handle(&window)
        && let Err(e) = remove_title_bar(hwnd)
    {
        eprintln!("nitrate: keeping the system title bar: {e}");
    }
    window.set_visible(true);
    Ok(window)
}

fn handle(window: &Window) -> Option<HWND> {
    match window.window_handle().ok()?.as_raw() {
        RawWindowHandle::Win32(h) => Some(HWND(h.hwnd.get() as *mut _)),
        _ => None,
    }
}

/// A maximised window's state with the size it goes back to.
pub struct Placement(WINDOWPLACEMENT);

/// Call before fullscreen: winit saves the state only after it has changed the
/// window, so a maximised one would later be restored as large as the screen.
pub fn maximized_placement(window: &Window) -> Option<Placement> {
    let hwnd = handle(window).filter(|h| is_maximized(*h))?;
    let mut p = WINDOWPLACEMENT { length: size_of::<WINDOWPLACEMENT>() as u32, ..Default::default() };
    // SAFETY: a query with an owned, filled-in struct.
    unsafe { GetWindowPlacement(hwnd, &mut p) }.ok()?;
    Some(Placement(p))
}

/// Puts back what [`maximized_placement`] saved, after fullscreen ended.
pub fn restore_placement(window: &Window, placement: &Placement) {
    let Some(hwnd) = handle(window) else { return };
    // SAFETY: our own window, and a struct the system filled in.
    if let Err(e) = unsafe { SetWindowPlacement(hwnd, &placement.0) } {
        eprintln!("nitrate: restoring the window size: {e}");
    }
}

fn remove_title_bar(hwnd: HWND) -> windows::core::Result<()> {
    let wanted = client_size(hwnd)?;
    let proc: unsafe extern "system" fn(HWND, u32, WPARAM, LPARAM) -> LRESULT = window_proc;
    // SAFETY: this thread's own live window. The previous procedure is stored
    // before the frame change below sends the first message that needs it.
    unsafe {
        let winit_proc = GetWindowLongPtrW(hwnd, GWLP_WNDPROC);
        if winit_proc == 0 {
            return Err(windows::core::Error::from_thread());
        }
        WINIT_PROC.store(winit_proc, Ordering::Relaxed);
        if SetWindowLongPtrW(hwnd, GWLP_WNDPROC, proc as *const () as isize) == 0 {
            WINIT_PROC.store(0, Ordering::Relaxed);
            return Err(windows::core::Error::from_thread());
        }
        let keep = SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE;
        SetWindowPos(hwnd, None, 0, 0, 0, 0, keep | SWP_NOSIZE | SWP_FRAMECHANGED)?;
        // The client area grew by the title bar; keep the size that was asked for.
        let (now, mut outer) = (client_size(hwnd)?, RECT::default());
        GetWindowRect(hwnd, &mut outer)?;
        let width = outer.right - outer.left - (now.0 - wanted.0);
        let height = outer.bottom - outer.top - (now.1 - wanted.1);
        SetWindowPos(hwnd, None, 0, 0, width, height, keep)
    }
}

fn client_size(hwnd: HWND) -> windows::core::Result<(i32, i32)> {
    let mut r = RECT::default();
    // SAFETY: plain query with an owned result.
    unsafe { GetClientRect(hwnd, &mut r)? };
    Ok((r.right, r.bottom))
}

/// Fullscreen windows have no caption style and need nothing from us.
fn has_caption(hwnd: HWND) -> bool {
    // SAFETY: plain query.
    let style = unsafe { GetWindowLongPtrW(hwnd, GWL_STYLE) } as u32;
    style & WS_CAPTION.0 == WS_CAPTION.0
}

fn is_maximized(hwnd: HWND) -> bool {
    // SAFETY: plain query.
    unsafe { IsZoomed(hwnd) }.as_bool()
}

/// The height of the resize border at the window's monitor.
fn frame_height(hwnd: HWND) -> i32 {
    // SAFETY: plain queries.
    unsafe {
        let dpi = GetDpiForWindow(hwnd);
        GetSystemMetricsForDpi(SM_CYSIZEFRAME, dpi) + GetSystemMetricsForDpi(SM_CXPADDEDBORDER, dpi)
    }
}

/// Runs before winit's window procedure, on the UI thread.
unsafe extern "system" fn window_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    // SAFETY: the pointer came from GetWindowLongPtrW(GWLP_WNDPROC) of this
    // window, and a null one is a valid `None`.
    let winit_proc: WNDPROC = unsafe { std::mem::transmute(WINIT_PROC.load(Ordering::Relaxed)) };
    // SAFETY: passes on the message as it came.
    let pass_on = || unsafe { CallWindowProcW(winit_proc, hwnd, msg, wparam, lparam) };
    match msg {
        WM_NCCALCSIZE if wparam.0 != 0 && has_caption(hwnd) => {
            let params = lparam.0 as *mut NCCALCSIZE_PARAMS;
            // SAFETY: with a true wparam, lparam points to NCCALCSIZE_PARAMS.
            let top = unsafe { (*params).rgrc[0].top };
            let result = pass_on();
            if result.0 == 0 {
                // SAFETY: as above. The system took its borders and the title
                // bar off; the title bar's part goes back.
                let client = unsafe { &mut (*params).rgrc[0] };
                client.top = top;
                if is_maximized(hwnd) {
                    // A maximised window hangs over the screen by its border.
                    client.top += frame_height(hwnd);
                    leave_room_for_hidden_taskbar(hwnd, client);
                }
            }
            result
        }
        WM_NCHITTEST if has_caption(hwnd) => {
            let result = pass_on();
            if result.0 != HTCLIENT as isize { result } else { LRESULT(hit_test(hwnd, lparam) as isize) }
        }
        WM_NCMOUSEMOVE => {
            let hit = wparam.0 as u32;
            if PRESSED.load(Ordering::Relaxed) != hit {
                PRESSED.store(NOT_PRESSED, Ordering::Relaxed); // left the button: no click
            }
            let mut track = TRACKMOUSEEVENT {
                cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                dwFlags: TME_LEAVE | TME_NONCLIENT,
                hwndTrack: hwnd,
                dwHoverTime: 0,
            };
            // SAFETY: a filled-in struct for our own window. Without it the
            // hover would only end at the next move inside the window.
            let _ = unsafe { TrackMouseEvent(&mut track) };
            report(hit);
            pass_on()
        }
        WM_NCMOUSELEAVE => {
            PRESSED.store(NOT_PRESSED, Ordering::Relaxed);
            report(HTNOWHERE);
            pass_on()
        }
        // The system would draw its own old-style buttons on a press, so these
        // never reach it. A second quick press is a press like the first.
        WM_NCLBUTTONDOWN | WM_NCLBUTTONDBLCLK if button_at(wparam.0 as u32).is_some() => {
            PRESSED.store(wparam.0 as u32, Ordering::Relaxed);
            report(wparam.0 as u32);
            LRESULT(0)
        }
        WM_NCLBUTTONUP if button_at(wparam.0 as u32).is_some() => {
            let hit = wparam.0 as u32;
            if PRESSED.swap(NOT_PRESSED, Ordering::Relaxed) == hit {
                report(hit);
                let command = match button_at(hit) {
                    Some(WindowButton::Minimize) => SC_MINIMIZE,
                    Some(WindowButton::Maximize) if is_maximized(hwnd) => SC_RESTORE,
                    Some(WindowButton::Maximize) => SC_MAXIMIZE,
                    _ => SC_CLOSE,
                };
                system_command(hwnd, command);
            }
            LRESULT(0)
        }
        WM_NCRBUTTONUP if wparam.0 as u32 == HTCAPTION && has_caption(hwnd) => {
            let (x, y) = point(lparam);
            show_system_menu(hwnd, x, y);
            LRESULT(0)
        }
        WM_DPICHANGED => {
            // winit works out the new size as if the title bar were still
            // there; the system's own suggestion is right.
            // SAFETY: lparam points to the suggested RECT for this message.
            let to = unsafe { *(lparam.0 as *const RECT) };
            let result = pass_on();
            if has_caption(hwnd) && !is_maximized(hwnd) {
                let (w, h) = (to.right - to.left, to.bottom - to.top);
                // SAFETY: our own window.
                let moved = unsafe { SetWindowPos(hwnd, None, to.left, to.top, w, h, SWP_NOZORDER | SWP_NOACTIVATE) };
                if let Err(e) = moved {
                    eprintln!("nitrate: resizing for the new screen: {e}");
                }
            }
            result
        }
        _ => pass_on(),
    }
}

fn button_at(hit: u32) -> Option<WindowButton> {
    match hit {
        HTMINBUTTON => Some(WindowButton::Minimize),
        HTMAXBUTTON => Some(WindowButton::Maximize),
        HTCLOSE => Some(WindowButton::Close),
        _ => None,
    }
}

fn report(hit: u32) {
    let button = button_at(hit);
    let pressed = button.is_some() && PRESSED.load(Ordering::Relaxed) == hit;
    if let Some(notify) = NOTIFY.get() {
        notify(Pointer { over: button.is_some() || hit == HTCAPTION, button, pressed });
    }
}

/// Screen coordinates from a mouse message; negative left of the main screen.
fn point(lparam: LPARAM) -> (i32, i32) {
    let (x, y) = (lparam.0 as u16 as i16, (lparam.0 >> 16) as u16 as i16);
    (x.into(), y.into())
}

/// The title bar and the top resize border, inside what is now client area.
fn hit_test(hwnd: HWND, lparam: LPARAM) -> u32 {
    let (x, y) = point(lparam);
    let mut p = POINT { x, y };
    // SAFETY: plain queries with owned results.
    let (converted, dpi) = unsafe { (ScreenToClient(hwnd, &mut p).as_bool(), GetDpiForWindow(hwnd)) };
    let Ok((w, h)) = client_size(hwnd) else { return HTCLIENT };
    if !converted || w <= 0 || h <= 0 || p.x < 0 || p.y < 0 {
        return HTCLIENT;
    }
    let layout = Layout::new(w as u32, h as u32, dpi as f32 / DEFAULT_DPI);
    let hit = layout.hit_title_bar(p.x as f32, p.y as f32);
    if !is_maximized(hwnd) {
        let frame = frame_height(hwnd);
        // Thinner over the buttons, which would lose too much of their height.
        let edge = if matches!(hit, Some(TitleBarHit::Button(_))) { frame / 2 } else { frame };
        if p.y < edge {
            return if p.x < frame {
                HTTOPLEFT
            } else if p.x >= w - frame {
                HTTOPRIGHT
            } else {
                HTTOP
            };
        }
    }
    match hit {
        Some(TitleBarHit::Button(WindowButton::Minimize)) => HTMINBUTTON,
        Some(TitleBarHit::Button(WindowButton::Maximize)) => HTMAXBUTTON,
        Some(TitleBarHit::Button(WindowButton::Close)) => HTCLOSE,
        Some(TitleBarHit::Drag) => HTCAPTION,
        None => HTCLIENT,
    }
}

/// Queued, so it runs after the mouse message that caused it.
fn system_command(hwnd: HWND, command: u32) {
    // SAFETY: a message without pointers to our own window.
    if let Err(e) = unsafe { PostMessageW(Some(hwnd), WM_SYSCOMMAND, WPARAM(command as usize), LPARAM(0)) } {
        eprintln!("nitrate: window command {command:#x}: {e}");
    }
}

/// The menu a right click on a title bar opens.
fn show_system_menu(hwnd: HWND, x: i32, y: i32) {
    let maximized = is_maximized(hwnd);
    // SAFETY: the window's own menu, used on the thread that owns the window.
    let command = unsafe {
        let menu = GetSystemMenu(hwnd, false);
        if menu.is_invalid() {
            return;
        }
        for (item, enabled) in [
            (SC_RESTORE, maximized),
            (SC_MOVE, !maximized),
            (SC_SIZE, !maximized),
            (SC_MINIMIZE, true),
            (SC_MAXIMIZE, !maximized),
        ] {
            let _ = EnableMenuItem(menu, item, MF_BYCOMMAND | if enabled { MF_ENABLED } else { MF_GRAYED });
        }
        TrackPopupMenu(menu, TPM_RETURNCMD, x, y, None, hwnd, None).0
    };
    if command > 0 {
        system_command(hwnd, command as u32);
    }
}

/// A window that covers a whole screen keeps a hidden taskbar from coming
/// back, so a maximised one stops just short of it.
fn leave_room_for_hidden_taskbar(hwnd: HWND, client: &mut RECT) {
    let mut bar = APPBARDATA { cbSize: size_of::<APPBARDATA>() as u32, ..Default::default() };
    // SAFETY: queries with owned, filled-in structs.
    unsafe {
        if SHAppBarMessage(ABM_GETSTATE, &mut bar) as u32 & ABS_AUTOHIDE == 0 {
            return;
        }
        let mut monitor = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
        if !GetMonitorInfoW(MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST), &mut monitor).as_bool() {
            return;
        }
        for edge in [ABE_LEFT, ABE_TOP, ABE_RIGHT, ABE_BOTTOM] {
            bar.uEdge = edge;
            bar.rc = monitor.rcMonitor;
            if SHAppBarMessage(ABM_GETAUTOHIDEBAREX, &mut bar) == 0 {
                continue;
            }
            match edge {
                ABE_LEFT => client.left += AUTOHIDE_GAP,
                ABE_TOP => client.top += AUTOHIDE_GAP,
                ABE_RIGHT => client.right -= AUTOHIDE_GAP,
                _ => client.bottom -= AUTOHIDE_GAP,
            }
        }
    }
}
