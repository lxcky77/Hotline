//! The title's life cycle. A console title is never told it is closing:
//! quitting it or launching a new game first constrains it (its
//! constrained-change routines run), then suspends it (its suspend routines
//! run, and it has a second to save) and then ends the process. Closing the
//! title's window does the same here; a new launch then starts `victory`
//! again, which waits for this process to be gone.
#![allow(non_snake_case)]
#![allow(clippy::not_unsafe_ptr_arg_deref)]
#![allow(clippy::too_many_arguments)]

use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::Duration;

use windows_sys::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows_sys::Win32::System::Threading::{GetCurrentProcess, TerminateProcess};
use windows_sys::Win32::UI::WindowsAndMessaging::{self as wm, HMENU};
use windows_sys::core::{PCSTR, PCWSTR, w};

use crate::{HleModule, hle_export};

/// A suspend routine (`quiesced`) or a constrained-change routine
/// (`constrained`): both take a flag and the title's context.
type Routine = extern "system" fn(flag: u8, context: *mut c_void);

/// Registration id, routine and context.
type Registration = (usize, Routine, usize);

/// Each suspend routine.
static ROUTINES: Mutex<Vec<Registration>> = Mutex::new(Vec::new());

/// Each constrained-change routine.
static CONSTRAINED: Mutex<Vec<Registration>> = Mutex::new(Vec::new());

fn routines() -> MutexGuard<'static, Vec<Registration>> {
    ROUTINES.lock().unwrap_or_else(|e| e.into_inner())
}

fn constrained() -> MutexGuard<'static, Vec<Registration>> {
    CONSTRAINED.lock().unwrap_or_else(|e| e.into_inner())
}

/// How long the console lets suspend routines run before it ends the title.
const SUSPEND_DEADLINE: Duration = Duration::from_secs(1);

const ERROR_INVALID_PARAMETER: u32 = 87;

/// Adds `routine` to `list` and writes its registration id.
fn register(
    mut list: MutexGuard<'static, Vec<Registration>>,
    routine: Option<Routine>,
    context: *mut c_void,
    registration: *mut usize,
) -> u32 {
    let Some(routine) = routine else {
        return ERROR_INVALID_PARAMETER;
    };
    if registration.is_null() {
        return ERROR_INVALID_PARAMETER;
    }
    static NEXT: AtomicUsize = AtomicUsize::new(1);
    let id = NEXT.fetch_add(1, Ordering::Relaxed);
    list.push((id, routine, context as usize));
    // SAFETY: checked non-null; the title passes room for its registration.
    unsafe { registration.write(id) };
    0
}

pub extern "system" fn RegisterAppStateChangeNotification(
    routine: Option<Routine>,
    context: *mut c_void,
    registration: *mut usize,
) -> u32 {
    register(routines(), routine, context, registration)
}

pub extern "system" fn UnregisterAppStateChangeNotification(registration: usize) {
    routines().retain(|&(id, ..)| id != registration);
}

/// The host's own version never calls the routine (a desktop app is never
/// constrained), so a title waiting for it would never suspend.
pub extern "system" fn RegisterAppConstrainedChangeNotification(
    routine: Option<Routine>,
    context: *mut c_void,
    registration: *mut usize,
) -> u32 {
    register(constrained(), routine, context, registration)
}

pub extern "system" fn UnregisterAppConstrainedChangeNotification(registration: usize) {
    constrained().retain(|&(id, ..)| id != registration);
}

/// The window procedure a title window had before ours.
const TITLE_PROC: PCWSTR = w!("victory.wndproc");

pub extern "system" fn CreateWindowExW(
    ex_style: u32,
    class: PCWSTR,
    name: PCWSTR,
    style: u32,
    x: i32,
    y: i32,
    width: i32,
    height: i32,
    parent: HWND,
    menu: HMENU,
    instance: HINSTANCE,
    param: *const c_void,
) -> HWND {
    let (x, y, width, height) = fit(parent, x, y, width, height);
    let (ex_style, x, y) = background::place(parent, ex_style, x, y);
    // SAFETY: the title's own arguments, forwarded (the size fitted).
    let hwnd = unsafe {
        wm::CreateWindowExW(
            ex_style, class, name, style, x, y, width, height, parent, menu, instance, param,
        )
    };
    hook(hwnd);
    background::made(hwnd, parent);
    hwnd
}

/// See [`CreateWindowExW`].
pub extern "system" fn CreateWindowExA(
    ex_style: u32,
    class: PCSTR,
    name: PCSTR,
    style: u32,
    x: i32,
    y: i32,
    width: i32,
    height: i32,
    parent: HWND,
    menu: HMENU,
    instance: HINSTANCE,
    param: *const c_void,
) -> HWND {
    let (x, y, width, height) = fit(parent, x, y, width, height);
    let (ex_style, x, y) = background::place(parent, ex_style, x, y);
    // SAFETY: the title's own arguments, forwarded (the size fitted).
    let hwnd = unsafe {
        wm::CreateWindowExA(
            ex_style, class, name, style, x, y, width, height, parent, menu, instance, param,
        )
    };
    hook(hwnd);
    background::made(hwnd, parent);
    hwnd
}

/// A console title sizes its window to its render target (
/// the title: 3840x2160 on a Series X), which can exceed the host's screen.
/// A top-level window larger than the work area is shrunk to fit, keeping
/// its proportions, and centred; what it shows is scaled to it (the swap
/// chain stretches). `VICTORY_WINDOW_MAX=WIDTHxHEIGHT` applies a smaller
/// limit without changing the title's render targets.
fn fit(parent: HWND, x: i32, y: i32, width: i32, height: i32) -> (i32, i32, i32, i32) {
    let mut area = RECT::default();
    // SAFETY: `area` receives the primary monitor's work area.
    let known =
        unsafe { wm::SystemParametersInfoW(wm::SPI_GETWORKAREA, 0, (&raw mut area).cast(), 0) };
    let limit = window_limit();
    let fitted = fit_with_limit(&area, width, height, limit);
    if !parent.is_null() || known == 0 || fitted == (width, height) {
        return (x, y, width, height);
    }
    tracing::info!(width, height, to = ?fitted, ?limit, "title window fitted to the screen");
    let (w, h) = fitted;
    let left = area.left + (area.right - area.left - w) / 2;
    let top = area.top + (area.bottom - area.top - h) / 2;
    (left, top, w, h)
}

fn parse_window_limit(value: &str) -> Option<(i32, i32)> {
    let (width, height) = value.trim().split_once(['x', 'X'])?;
    let (width, height) = (width.trim().parse().ok()?, height.trim().parse().ok()?);
    (width > 0 && height > 0).then_some((width, height))
}

fn window_limit() -> Option<(i32, i32)> {
    static LIMIT: std::sync::OnceLock<Option<(i32, i32)>> = std::sync::OnceLock::new();
    *LIMIT.get_or_init(|| {
        let value = std::env::var_os("VICTORY_WINDOW_MAX")?;
        let parsed = value.to_str().and_then(parse_window_limit);
        if parsed.is_none() {
            tracing::warn!(
                ?value,
                "ignoring invalid VICTORY_WINDOW_MAX; expected positive WIDTHxHEIGHT"
            );
        }
        parsed
    })
}

fn fit_with_limit(
    area: &RECT,
    width: i32,
    height: i32,
    limit: Option<(i32, i32)>,
) -> (i32, i32) {
    let Some((max_width, max_height)) = limit else {
        return fit_into(area, width, height);
    };
    let bounded = RECT {
        left: 0,
        top: 0,
        right: (area.right - area.left).min(max_width),
        bottom: (area.bottom - area.top).min(max_height),
    };
    fit_into(&bounded, width, height)
}

/// `width` x `height` scaled down to fit `area`, or unchanged if it fits
/// (or is `CW_USEDEFAULT`).
fn fit_into(area: &RECT, width: i32, height: i32) -> (i32, i32) {
    let (aw, ah) = (area.right - area.left, area.bottom - area.top);
    if width <= 0 || height <= 0 || aw <= 0 || ah <= 0 || (width <= aw && height <= ah) {
        return (width, height);
    }
    let scale = f64::min(
        f64::from(aw) / f64::from(width),
        f64::from(ah) / f64::from(height),
    );
    (
        (f64::from(width) * scale) as i32,
        (f64::from(height) * scale) as i32,
    )
}

/// Puts our procedure in front of the title's.
fn hook(hwnd: HWND) {
    if hwnd.is_null() {
        return;
    }
    // SAFETY: a window this thread just created. The title's procedure is
    // stored before ours can run.
    unsafe {
        let title = wm::GetWindowLongPtrW(hwnd, wm::GWLP_WNDPROC);
        wm::SetPropW(hwnd, TITLE_PROC, title as *mut c_void);
        wm::SetWindowLongPtrW(hwnd, wm::GWLP_WNDPROC, window_proc as *const () as isize);
    }
}

victory_core::launch_var!("VICTORY_KEEP_ACTIVE", "0", "The title is told it stays active when its window loses focus (1)");

/// `VICTORY_KEEP_ACTIVE=1` (see [`window_proc`]).
fn keep_active() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_KEEP_ACTIVE").is_some_and(|v| v == "1"))
}

extern "system" fn window_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    // A close asked of the window ends the title as the console would (`close_request`).
    // SAFETY: the window this procedure runs for.
    let top_level = message == wm::WM_CLOSE && unsafe { wm::GetParent(hwnd) }.is_null();
    if let Some(why) = close_request(message, wparam, top_level) {
        end_title(why, Box::new(|| {}));
        return 0;
    }
    // Alt or F10 puts a window into menu mode: the system runs a modal menu
    // loop on the thread that owns the window, which is the title's. The
    // title then stops (no frames, no input) until a key ends the loop, and
    // nothing shows it, since the window has no menu bar;
    // the title aborts itself about half a minute later. A console has no window
    // menu. The mouse still opens it from the title bar.
    if message == wm::WM_SYSCOMMAND && wparam & 0xFFF0 == wm::SC_KEYMENU as usize {
        return 0;
    }
    // `VICTORY_WINDOW=background`: never activated, never topmost, kept out
    // of sight (`background`).
    if let Some(result) = background::message(hwnd, message, wparam, lparam) {
        return result;
    }
    // The mouse cursor for keyboard and mouse play (`gameinput::cursor`):
    // hidden over the window while captured, captured by a click, freed when
    // the window loses focus. The title still sees every message.
    match message {
        wm::WM_SETCURSOR
            if super::gameinput::cursor::captured() && lparam as u32 & 0xFFFF == wm::HTCLIENT =>
        {
            // SAFETY: no cursor while it is over our client area.
            unsafe { wm::SetCursor(std::ptr::null_mut()) };
            return 1;
        }
        wm::WM_LBUTTONDOWN | wm::WM_RBUTTONDOWN | wm::WM_MBUTTONDOWN => {
            super::gameinput::cursor::click();
        }
        wm::WM_KILLFOCUS => {
            super::gameinput::cursor::release();
            if keep_active() {
                return 0;
            }
        }
        _ => {}
    }
    // `VICTORY_KEEP_ACTIVE=1`: the title is told it stays the active, focused
    // window when the user switches to another one (a console title is never
    // deactivated this way; the bad-state runs may have booted unfocused).
    let wparam = if keep_active() {
        match message {
            wm::WM_ACTIVATEAPP | wm::WM_NCACTIVATE => 1,
            wm::WM_ACTIVATE if wparam & 0xFFFF == wm::WA_INACTIVE as usize => wparam & !0xFFFF | wm::WA_ACTIVE as usize,
            _ => wparam,
        }
    } else {
        wparam
    };
    // SAFETY: the procedure `hook` stored, called the way the system would.
    unsafe {
        let title = wm::GetPropW(hwnd, TITLE_PROC);
        if message == wm::WM_NCDESTROY {
            wm::RemovePropW(hwnd, TITLE_PROC);
        }
        let title = std::mem::transmute::<*mut c_void, wm::WNDPROC>(title);
        wm::CallWindowProcW(title, hwnd, message, wparam, lparam)
    }
}

/// `VICTORY_WINDOW=background` (`victory_core::window`): the title's
/// top-level windows are made with no activation, never topmost, and kept
/// out of sight: cloaked by the compositor where they would be, or shown
/// beyond the right edge of the virtual screen. Their taskbar button is
/// taken away with the shell's own `ITaskbarList::DeleteTab` (not
/// `WS_EX_TOOLWINDOW`: a screen recorder's window search leaves tool windows
/// out, and runs nobody watches are still to be recordable).
/// Either way the window stays "shown", so the swap chain is not occluded
/// (our present probe); `victory-gpu` counts occluded presents.
pub(crate) mod background {
    use std::ffi::c_void;
    use std::sync::atomic::{AtomicU32, Ordering};

    use victory_core::window::Background;
    use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
    use windows_sys::Win32::Graphics::Dwm::{DWMWA_CLOAK, DwmSetWindowAttribute};
    use windows_sys::Win32::System::Com::{CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx};
    use windows_sys::core::GUID;
    use windows_sys::Win32::UI::WindowsAndMessaging as wm;

    /// Times a background window was activated anyway.
    pub(crate) static ACTIVATED: AtomicU32 = AtomicU32::new(0);

    fn mode() -> Option<Background> {
        victory_core::window::background()
    }

    /// Beyond the right edge of the virtual screen (all monitors).
    fn off_x() -> i32 {
        // SAFETY: plain queries.
        unsafe { wm::GetSystemMetrics(wm::SM_XVIRTUALSCREEN) + wm::GetSystemMetrics(wm::SM_CXVIRTUALSCREEN) + 4000 }
    }

    /// The extended style and place of a top-level window about to be made.
    pub(crate) fn place(parent: HWND, ex_style: u32, x: i32, y: i32) -> (u32, i32, i32) {
        let Some(mode) = mode().filter(|_| parent.is_null()) else { return (ex_style, x, y) };
        let ex = (ex_style | wm::WS_EX_NOACTIVATE) & !(wm::WS_EX_TOPMOST | wm::WS_EX_APPWINDOW);
        match mode {
            Background::OffScreen => (ex, off_x(), 0),
            Background::Cloak => (ex, x, y),
        }
    }

    /// After a top-level window is made: cloaked (cloak mode), and said.
    pub(crate) fn made(hwnd: HWND, parent: HWND) {
        let Some(mode) = mode().filter(|_| parent.is_null() && !hwnd.is_null()) else { return };
        let cloaked = mode == Background::Cloak && {
            let on: i32 = 1;
            // SAFETY: our window; a BOOL-sized attribute.
            unsafe { DwmSetWindowAttribute(hwnd, DWMWA_CLOAK as u32, (&raw const on).cast(), 4) == 0 }
        };
        tracing::info!(
            mode = mode.name(),
            cloaked,
            hwnd = format_args!("{:#x}", hwnd as usize),
            "window mode background: no activation, not topmost, out of sight, taskbar button taken away; no raw mouse, no controller, no cursor clip; audio muted"
        );
        hide_tab(hwnd, &[0, 500, 2000, 5000, 15_000, 60_000]);
    }

    /// The shell's taskbar list (`CLSID_TaskbarList`, `IID_ITaskbarList`).
    const CLSID_TASKBAR_LIST: GUID = GUID::from_u128(0x56fdf344_fd6d_11d0_958a_006097c9a090);
    const IID_TASKBAR_LIST: GUID = GUID::from_u128(0x56fdf342_fd6d_11d0_958a_006097c9a090);

    /// `ITaskbarList::HrInit` then `DeleteTab(hwnd)` (vtable slots 3 and 5
    /// after IUnknown's three), on a COM thread of ours. The HRESULT.
    ///
    /// # Safety
    /// A thread of ours (COM is set up on it here).
    pub(crate) unsafe fn delete_tab(hwnd: HWND) -> i32 {
        type Method = unsafe extern "system" fn(*mut c_void) -> i32;
        type Delete = unsafe extern "system" fn(*mut c_void, HWND) -> i32;
        // SAFETY: plain COM calls on an object made here; the slots are the
        // interface's published order.
        unsafe {
            let _ = CoInitializeEx(std::ptr::null(), COINIT_MULTITHREADED as u32);
            let mut list: *mut c_void = std::ptr::null_mut();
            let hr = CoCreateInstance(&CLSID_TASKBAR_LIST, std::ptr::null_mut(), CLSCTX_INPROC_SERVER, &IID_TASKBAR_LIST, &mut list);
            if hr < 0 || list.is_null() {
                return hr;
            }
            let vtbl = *(list as *const *const usize);
            let init: Method = std::mem::transmute(*vtbl.add(3));
            let delete: Delete = std::mem::transmute(*vtbl.add(5));
            let release: Method = std::mem::transmute(*vtbl.add(2));
            let mut hr = init(list);
            if hr >= 0 {
                hr = delete(list, hwnd);
            }
            release(list);
            hr
        }
    }

    /// Takes the taskbar button away after each delay (ms): the shell adds it
    /// again when the title shows the window.
    fn hide_tab(hwnd: HWND, delays: &'static [u64]) {
        let at = hwnd as usize;
        let spawned = std::thread::Builder::new().name("victory-taskbar".into()).spawn(move || {
            let mut said = false;
            let mut waited = 0;
            for &d in delays {
                std::thread::sleep(std::time::Duration::from_millis(d.saturating_sub(waited)));
                waited = d;
                // SAFETY: our thread; a window handle (a gone window fails the call).
                let hr = unsafe { delete_tab(at as HWND) };
                if !said {
                    said = true;
                    if hr >= 0 {
                        tracing::info!("window mode background: taskbar button taken away (ITaskbarList::DeleteTab)");
                    } else {
                        tracing::warn!(hr = format_args!("{hr:#010x}"), "window mode background: taskbar button not taken away");
                    }
                }
            }
        });
        if spawned.is_err() {
            tracing::warn!("window mode background: no thread for the taskbar button");
        }
    }

    /// The window procedure's part: `Some` answers the message.
    pub(crate) fn message(hwnd: HWND, message: u32, wparam: WPARAM, lparam: LPARAM) -> Option<LRESULT> {
        let mode = mode()?;
        match message {
            wm::WM_MOUSEACTIVATE => Some(wm::MA_NOACTIVATE as LRESULT),
            wm::WM_SHOWWINDOW if wparam != 0 => {
                // SAFETY: plain query on our window.
                if unsafe { wm::GetParent(hwnd) }.is_null() {
                    hide_tab(hwnd, &[50, 500, 2000]);
                }
                None
            }
            wm::WM_WINDOWPOSCHANGING if lparam != 0 => {
                // SAFETY: the system's WINDOWPOS for this message.
                let pos = unsafe { &mut *(lparam as *mut wm::WINDOWPOS) };
                pos.flags |= wm::SWP_NOACTIVATE;
                if pos.hwndInsertAfter == wm::HWND_TOPMOST {
                    pos.flags |= wm::SWP_NOZORDER;
                }
                // SAFETY: plain query on our window.
                let top_level = unsafe { wm::GetParent(hwnd) }.is_null();
                if mode == Background::OffScreen && top_level && pos.flags & wm::SWP_NOMOVE == 0 {
                    pos.x = off_x();
                    pos.y = 0;
                }
                None
            }
            wm::WM_ACTIVATEAPP if wparam != 0 => {
                if ACTIVATED.fetch_add(1, Ordering::Relaxed) == 0 {
                    tracing::warn!("window mode background: the window was activated anyway");
                }
                None
            }
            _ => None,
        }
    }
}

/// How a close asked of the window is said in the log, if `message` is one: the
/// user's (close button, Alt+F4, the window or taskbar menu: `SC_CLOSE`), or a
/// `WM_CLOSE` to the top-level window from another program (`Process.CloseMainWindow`,
/// `taskkill` without `/F`). A console title never sees either. Passed on to the
/// title, a `WM_CLOSE` destroyed the window while the title went on presenting to
/// it, until the process was killed (#726).
fn close_request(message: u32, wparam: WPARAM, top_level: bool) -> Option<&'static str> {
    match message {
        wm::WM_SYSCOMMAND if wparam & 0xFFF0 == wm::SC_CLOSE as usize => Some("window closed"),
        wm::WM_CLOSE if top_level => Some("window closed (WM_CLOSE)"),
        _ => None,
    }
}

/// Suspends the title as the console does when it ends it, runs `then`
/// (once), then ends the process. Returns at once; later calls do nothing.
pub(crate) fn end_title(why: &'static str, then: Box<dyn FnOnce() + Send>) {
    static ENDING: AtomicBool = AtomicBool::new(false);
    if ENDING.swap(true, Ordering::SeqCst) {
        return;
    }
    let constrain = constrained().clone();
    let suspend = routines().clone();
    tracing::info!(
        constrained = constrain.len(),
        routines = suspend.len(),
        "{why}: suspending the title"
    );
    // Whoever comes first (the routines or the deadline) runs `then`; the
    // other waits for it, so the process never ends halfway through.
    let then = std::sync::Arc::new(Mutex::new(Some(then)));
    let finish = move |how: &str| {
        let mut then = then.lock().unwrap_or_else(|e| e.into_inner());
        tracing::info!("{how}; ending the title");
        if let Some(then) = then.take() {
            then();
        }
        end();
    };
    let late = finish.clone();
    // Not on the calling thread: titles hand the suspend to their window
    // thread and wait for it inside the routine.
    std::thread::spawn(move || {
        constrain_then_suspend(&constrain, &suspend);
        finish("title suspended");
    });
    std::thread::spawn(move || {
        std::thread::sleep(SUSPEND_DEADLINE);
        late("title did not finish suspending in time");
    });
}

/// Runs the constrained-change routines (constrained), then the suspend
/// routines (quiesced), as the console does when it suspends a title.
/// The title's suspend routine waits for a state that only its
/// constrained routine brings about; called alone it never returns.
fn constrain_then_suspend(constrain: &[Registration], suspend: &[Registration]) {
    for &(_, routine, context) in constrain.iter().chain(suspend) {
        routine(1, context as *mut c_void);
    }
}

/// Tells the title it is constrained (`true`) or running again (`false`):
/// its constrained-change routines run with that flag, in the order asked,
/// on a thread of their own (a routine may wait for the title's other
/// threads). The interactive mod menu with `VICTORY_MENU_INPUT=2` asks: the
/// Platform documentation's console constrains a title that loses input focus
/// and tells it so, and tells it again when it is the foreground again.
pub(crate) fn tell_constrained(constrained_now: bool) {
    use std::sync::mpsc::{Sender, channel};
    static TELL: std::sync::OnceLock<Option<Mutex<Sender<bool>>>> = std::sync::OnceLock::new();
    let tell = TELL.get_or_init(|| {
        let (send, receive) = channel::<bool>();
        let spawned = std::thread::Builder::new().name("victory-constrain".into()).spawn(move || {
            for flag in receive {
                let routines = constrained().clone();
                tracing::info!(constrained = flag, routines = routines.len(), "the title is told its constrained state");
                notify(&routines, flag);
            }
        });
        spawned.ok().map(|_| Mutex::new(send))
    });
    match tell {
        Some(send) => {
            let _ = send.lock().unwrap_or_else(|e| e.into_inner()).send(constrained_now);
        }
        None => tracing::warn!("no thread to tell the title its constrained state"),
    }
}

/// Runs each of `routines` with `flag`.
fn notify(routines: &[Registration], flag: bool) {
    for &(_, routine, context) in routines {
        routine(u8::from(flag), context as *mut c_void);
    }
}

/// Set in the environment of a relaunched `victory`: an inherited handle
/// of the process it replaces.
const RELAUNCHED_FROM: &str = "VICTORY_RELAUNCHED_FROM";

/// Starts `victory` again with `args` (after the title has suspended); the
/// new process waits until this one has ended.
pub(crate) fn relaunch(args: Vec<std::ffi::OsString>) {
    use windows_sys::Win32::Foundation::{DUPLICATE_SAME_ACCESS, DuplicateHandle, HANDLE};
    let mut me: HANDLE = std::ptr::null_mut();
    // SAFETY: an inheritable duplicate of our own process handle.
    let duplicated = unsafe {
        DuplicateHandle(
            GetCurrentProcess(),
            GetCurrentProcess(),
            GetCurrentProcess(),
            &mut me,
            0,
            1,
            DUPLICATE_SAME_ACCESS,
        )
    } != 0;
    let spawned = std::env::current_exe().and_then(|exe| {
        let mut command = std::process::Command::new(exe);
        command.args(&args);
        if duplicated {
            command.env(RELAUNCHED_FROM, (me as usize).to_string());
        }
        command.spawn()
    });
    match spawned {
        Ok(child) => tracing::info!(pid = child.id(), ?args, "relaunched"),
        Err(e) => tracing::warn!(%e, "relaunch failed; the title just ends"),
    }
}

/// In a relaunched `victory`: waits (30 s at most) for the process it
/// replaces to be gone, so the two never share the title's files.
pub fn wait_for_previous() {
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::System::Threading::WaitForSingleObject;
    let Some(handle) = std::env::var(RELAUNCHED_FROM)
        .ok()
        .and_then(|h| h.parse::<usize>().ok())
    else {
        return;
    };
    // SAFETY: removing our own variable before any other thread reads it.
    unsafe { std::env::remove_var(RELAUNCHED_FROM) };
    let handle = handle as HANDLE;
    // SAFETY: the inherited process handle the previous process gave us.
    unsafe {
        WaitForSingleObject(handle, 30_000);
        CloseHandle(handle);
    }
}

fn end() {
    // Compiled host pipelines kept for the next run.
    #[cfg(windows)]
    victory_gpu::pipeline::save_pipeline_cache();
    // SAFETY: ends this process, as the console ends a suspended title.
    unsafe { TerminateProcess(GetCurrentProcess(), 0) };
}

pub(crate) fn module() -> HleModule {
    HleModule {
        name: "lifecycle",
        dlls: &[
            "api-ms-win-core-psm-appnotify-*",
            "ext-ms-win-rtcore-ntuser-window-*",
        ],
        exports: vec![
            hle_export!(RegisterAppStateChangeNotification),
            hle_export!(UnregisterAppStateChangeNotification),
            hle_export!(RegisterAppConstrainedChangeNotification),
            hle_export!(UnregisterAppConstrainedChangeNotification),
            hle_export!(CreateWindowExW),
            hle_export!(CreateWindowExA),
        ],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    extern "system" fn noop(_: u8, _: *mut c_void) {}

    #[test]
    fn registrations_come_and_go() {
        let (mut a, mut b) = (0, 0);
        assert_eq!(
            RegisterAppStateChangeNotification(Some(noop), std::ptr::null_mut(), &mut a),
            0
        );
        assert_eq!(
            RegisterAppStateChangeNotification(Some(noop), std::ptr::null_mut(), &mut b),
            0
        );
        UnregisterAppStateChangeNotification(a);
        let left: Vec<_> = routines().iter().map(|r| r.0).collect();
        assert_eq!(left, [b]);
    }

    #[test]
    fn constrained_registrations_come_and_go() {
        let (mut a, mut b) = (0, 0);
        assert_eq!(
            RegisterAppConstrainedChangeNotification(Some(noop), std::ptr::null_mut(), &mut a),
            0
        );
        assert_eq!(
            RegisterAppConstrainedChangeNotification(Some(noop), std::ptr::null_mut(), &mut b),
            0
        );
        assert_eq!(
            RegisterAppConstrainedChangeNotification(None, std::ptr::null_mut(), &mut a),
            ERROR_INVALID_PARAMETER
        );
        UnregisterAppConstrainedChangeNotification(a);
        let left: Vec<_> = constrained().iter().map(|r| r.0).collect();
        assert_eq!(left, [b]);
    }

    /// What `recording_routine` saw: (context, flag) per call, in order.
    static CALLS: Mutex<Vec<(usize, u8)>> = Mutex::new(Vec::new());

    extern "system" fn recording_routine(flag: u8, context: *mut c_void) {
        CALLS.lock().unwrap().push((context as usize, flag));
    }

    /// What `told_routine` saw: (context, flag) per call, in order.
    static TOLD: Mutex<Vec<(usize, u8)>> = Mutex::new(Vec::new());

    extern "system" fn told_routine(flag: u8, context: *mut c_void) {
        TOLD.lock().unwrap().push((context as usize, flag));
    }

    /// The interactive mod menu's tell (`VICTORY_MENU_INPUT=2`): every
    /// constrained-change routine with true, then every one with false.
    #[test]
    fn the_title_is_told_constrained_then_running() {
        let r: Routine = told_routine;
        notify(&[(1, r, 7), (2, r, 8)], true);
        notify(&[(1, r, 7), (2, r, 8)], false);
        assert_eq!(*TOLD.lock().unwrap(), [(7, 1), (8, 1), (7, 0), (8, 0)]);
    }

    #[test]
    fn constrained_routines_run_before_suspend_routines() {
        let r: Routine = recording_routine;
        constrain_then_suspend(&[(1, r, 10), (2, r, 11)], &[(3, r, 20), (4, r, 21)]);
        assert_eq!(*CALLS.lock().unwrap(), [(10, 1), (11, 1), (20, 1), (21, 1)]);
    }

    #[test]
    fn oversized_windows_shrink_to_the_screen() {
        let area = RECT {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1040,
        };
        assert_eq!(fit_into(&area, 3840, 2160), (1848, 1040));
        assert_eq!(fit_into(&area, 1280, 720), (1280, 720));
        assert_eq!(
            fit_into(&area, wm::CW_USEDEFAULT, 0),
            (wm::CW_USEDEFAULT, 0)
        );
    }

    #[test]
    fn configured_window_limit_fits_4k_into_1080p() {
        let area = RECT {
            left: 100,
            top: 50,
            right: 2660,
            bottom: 1490,
        };
        assert_eq!(fit_with_limit(&area, 3840, 2160, Some((1920, 1080))), (1920, 1080));
        assert_eq!(fit_with_limit(&area, 640, 480, Some((1920, 1080))), (640, 480));
        assert_eq!(fit_with_limit(&area, 3840, 2160, None), (2560, 1440));
    }

    #[test]
    fn configured_window_limit_still_respects_the_work_area() {
        let area = RECT {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1040,
        };
        assert_eq!(fit_with_limit(&area, 3840, 2160, Some((2560, 1440))), (1848, 1040));
        assert_eq!(
            fit_with_limit(&area, wm::CW_USEDEFAULT, 0, Some((1920, 1080))),
            (wm::CW_USEDEFAULT, 0)
        );
    }

    #[test]
    fn configured_window_limit_preserves_non_widescreen_proportions() {
        let area = RECT {
            left: 0,
            top: 0,
            right: 2560,
            bottom: 1440,
        };
        assert_eq!(fit_with_limit(&area, 1600, 1200, Some((1920, 1080))), (1440, 1080));
    }

    #[test]
    fn window_limit_requires_two_positive_dimensions() {
        assert_eq!(parse_window_limit("1920x1080"), Some((1920, 1080)));
        assert_eq!(parse_window_limit(" 1920 X 1080 "), Some((1920, 1080)));
        for bad in [
            "",
            "1920",
            "0x1080",
            "1920x0",
            "-1x1080",
            "1920x-1",
            "1920x1080x2",
            "2147483648x1080",
        ] {
            assert_eq!(parse_window_limit(bad), None, "{bad}");
        }
    }

    /// The taskbar list answers for a window of ours (never shown: no
    /// button appears, the call must still succeed).
    #[test]
    fn the_taskbar_button_can_be_taken_away() {
        let null = std::ptr::null_mut();
        // SAFETY: a plain hidden window of this thread, destroyed after.
        unsafe {
            let hwnd = wm::CreateWindowExW(0, w!("STATIC"), w!("tab"), 0, 0, 0, 10, 10, null, null, null, std::ptr::null());
            assert!(!hwnd.is_null());
            let h = hwnd as usize;
            // SAFETY: a thread of the test's own.
            let hr = std::thread::spawn(move || unsafe { background::delete_tab(h as HWND) } as u32).join().unwrap();
            // `ITaskbarList::HrInit` returns `E_NOTIMPL` (0x80004001) when no Explorer
            // taskbar (`Shell_TrayWnd`) is reachable from the test session/desktop.
            const E_NOTIMPL: u32 = 0x8000_4001;
            assert!(hr == 0 || hr == E_NOTIMPL, "{hr:#010x}");
            wm::DestroyWindow(hwnd);
        }
    }

    #[test]
    fn hooked_windows_still_reach_the_title_procedure() {
        let null = std::ptr::null_mut();
        let hwnd = CreateWindowExW(
            0,
            w!("STATIC"),
            w!("before"),
            0,
            0,
            0,
            10,
            10,
            null,
            null,
            null,
            std::ptr::null(),
        );
        assert!(!hwnd.is_null());
        let mut text = [0u16; 16];
        // SAFETY: our window; the buffer holds 16 characters.
        unsafe {
            wm::SetWindowTextW(hwnd, w!("after"));
            let n = wm::GetWindowTextW(hwnd, text.as_mut_ptr(), 16);
            assert_eq!(String::from_utf16_lossy(&text[..n as usize]), "after");
            assert!(!wm::GetPropW(hwnd, TITLE_PROC).is_null());
            wm::DestroyWindow(hwnd);
        }
    }

    thread_local! {
        /// The system commands `recording` received, low four bits cleared.
        static COMMANDS: std::cell::RefCell<Vec<usize>> = const { std::cell::RefCell::new(Vec::new()) };
    }

    /// Stands in for a title's procedure: notes system commands and acts
    /// on none of them (no menu loop, no minimising).
    extern "system" fn recording(
        hwnd: HWND,
        message: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        if message == wm::WM_SYSCOMMAND {
            COMMANDS.with(|c| c.borrow_mut().push(wparam & 0xFFF0));
            return 0;
        }
        // SAFETY: the system's default procedure, called as the system would.
        unsafe { wm::DefWindowProcW(hwnd, message, wparam, lparam) }
    }

    #[test]
    fn the_keyboard_menu_never_reaches_the_title() {
        let null = std::ptr::null_mut();
        let hwnd = CreateWindowExW(
            0,
            w!("STATIC"),
            w!("menu"),
            0,
            0,
            0,
            10,
            10,
            null,
            null,
            null,
            std::ptr::null(),
        );
        assert!(!hwnd.is_null());
        // SAFETY: our window, owned by this thread, so each message is
        // handled before SendMessageW returns. `recording` stands in for the
        // title's procedure and the original is put back before the window
        // is destroyed.
        unsafe {
            let title = wm::GetPropW(hwnd, TITLE_PROC);
            wm::SetPropW(hwnd, TITLE_PROC, recording as *const () as *mut c_void);
            let command = |c: u32, key: u8| {
                wm::SendMessageW(hwnd, wm::WM_SYSCOMMAND, c as usize, LPARAM::from(key))
            };
            command(wm::SC_KEYMENU, 0); // Alt or F10
            command(wm::SC_KEYMENU, b' '); // Alt+Space
            command(wm::SC_KEYMENU | 1, 0); // the low bits are the system's
            command(wm::SC_MINIMIZE, 0);
            wm::SetPropW(hwnd, TITLE_PROC, title);
            wm::DestroyWindow(hwnd);
        }
        let seen = COMMANDS.with(|c| c.borrow().clone());
        assert_eq!(seen, [wm::SC_MINIMIZE as usize]);
    }

    /// The user's close and another program's WM_CLOSE to the top-level window
    /// end the title; nothing else does.
    #[test]
    fn closes_asked_of_the_window_end_the_title() {
        let command = |c: u32| close_request(wm::WM_SYSCOMMAND, c as usize, true);
        assert_eq!(command(wm::SC_CLOSE), Some("window closed"));
        assert_eq!(command(wm::SC_CLOSE | 2), Some("window closed")); // the low bits are the system's
        assert_eq!(close_request(wm::WM_CLOSE, 0, true), Some("window closed (WM_CLOSE)"));
        assert_eq!(close_request(wm::WM_CLOSE, 0, false), None); // a child window's
        for c in [wm::SC_KEYMENU, wm::SC_MINIMIZE, wm::SC_MAXIMIZE] {
            assert_eq!(command(c), None);
        }
        for message in [wm::WM_DESTROY, wm::WM_NCDESTROY, wm::WM_SIZE] {
            assert_eq!(close_request(message, wm::SC_CLOSE as usize, true), None);
        }
    }
}
