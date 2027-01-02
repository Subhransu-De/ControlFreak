//! Questions about windows, and the few requests made of them.
//!
//! A window handle is a number that Windows looks up on every call. A stale, reused or made-up one
//! makes a call fail or answer about another window, but never touches this process's memory, so
//! these functions take any handle.

use std::{ffi::c_void, mem::size_of};

use windows::{
    Win32::{
        Foundation::{
            ERROR_SUCCESS, GetLastError, HWND, LPARAM, POINT, RECT, SetLastError, WIN32_ERROR,
            WPARAM,
        },
        Graphics::{
            Dwm::{
                DWM_CLOAKED_APP, DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute,
            },
            Gdi::ClientToScreen,
        },
        UI::{
            HiDpi::GetDpiForWindow,
            WindowsAndMessaging::{
                EnumWindows, FindWindowExW, GA_ROOT, GA_ROOTOWNER, GET_ANCESTOR_FLAGS,
                GUITHREADINFO, GW_OWNER, GWL_EXSTYLE, GWL_STYLE, GetAncestor, GetClassNameW,
                GetClientRect, GetForegroundWindow, GetGUIThreadInfo, GetWindow, GetWindowLongPtrW,
                GetWindowRect, GetWindowTextLengthW, GetWindowTextW, GetWindowThreadProcessId,
                HWND_TOPMOST, IsHungAppWindow, IsIconic, IsWindow, IsWindowVisible,
                SET_WINDOW_POS_FLAGS, SMTO_NORMAL, SW_HIDE, SW_RESTORE, SWP_NOACTIVATE, SWP_NOMOVE,
                SWP_NOSIZE, SWP_SHOWWINDOW, SendMessageTimeoutW, SetForegroundWindow, SetWindowPos,
                ShowWindow, ShowWindowAsync, WINDOW_LONG_PTR_INDEX, WM_NULL, WindowFromPoint,
            },
        },
    },
    core::{BOOL, Error, HSTRING},
};

use crate::walk::Walk;

/// The longest class name Windows allows, with its terminator.
const CLASS_NAME_UNITS: usize = 257;

fn existing(hwnd: HWND) -> Option<HWND> {
    (!hwnd.is_invalid()).then_some(hwnd)
}

/// The window in front, or a null handle when there is none.
pub fn foreground() -> HWND {
    // SAFETY: Takes no arguments and returns a handle value.
    unsafe { GetForegroundWindow() }
}

pub fn exists(hwnd: HWND) -> bool {
    // SAFETY: Looks a handle up.
    unsafe { IsWindow(Some(hwnd)) }.as_bool()
}

pub fn is_visible(hwnd: HWND) -> bool {
    // SAFETY: Looks a handle up.
    unsafe { IsWindowVisible(hwnd) }.as_bool()
}

pub fn is_minimized(hwnd: HWND) -> bool {
    // SAFETY: Looks a handle up.
    unsafe { IsIconic(hwnd) }.as_bool()
}

/// The thread and the process that own `hwnd`. Both are zero when it names no window.
pub fn thread_and_process(hwnd: HWND) -> (u32, u32) {
    let mut process = 0;
    // SAFETY: `process` is a writable local for this call.
    let thread = unsafe { GetWindowThreadProcessId(hwnd, Some(&raw mut process)) };
    (thread, process)
}

/// The window's rectangle, with the invisible resize border Windows adds around it.
pub fn rect(hwnd: HWND) -> Result<RECT, Error> {
    let mut rect = RECT::default();
    // SAFETY: `rect` is a writable local for this call.
    unsafe { GetWindowRect(hwnd, &raw mut rect) }?;
    Ok(rect)
}

/// The window's rectangle as it is drawn, without the invisible resize border.
pub fn frame_rect(hwnd: HWND) -> Result<RECT, Error> {
    let mut rect = RECT::default();
    let size = u32::try_from(size_of::<RECT>()).unwrap_or(0);
    // SAFETY: This attribute is a RECT; `rect` is a writable one and `size` is its size.
    unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            (&raw mut rect).cast::<c_void>(),
            size,
        )
    }?;
    Ok(rect)
}

/// Whether the compositor hides the window although it counts as visible, as it does with the
/// windows of another virtual desktop.
pub fn is_cloaked(hwnd: HWND) -> bool {
    cloaked(hwnd) != 0
}

/// Whether the shell hides the window, or the window that owns it, and its own program does not.
/// The shell does this to the windows of another virtual desktop, and also to others, such as a
/// suspended packaged app.
pub fn is_cloaked_by_shell(hwnd: HWND) -> bool {
    let cloaked = cloaked(hwnd);
    cloaked != 0 && cloaked & DWM_CLOAKED_APP == 0
}

/// Who cloaks the window, as `DWM_CLOAKED_*` bits; zero when nobody does or Windows cannot say.
fn cloaked(hwnd: HWND) -> u32 {
    let mut cloaked = 0_u32;
    let size = u32::try_from(size_of::<u32>()).unwrap_or(0);
    // SAFETY: This attribute is a u32; `cloaked` is a writable one and `size` is its size.
    let read = unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED,
            (&raw mut cloaked).cast::<c_void>(),
            size,
        )
    };
    if read.is_ok() { cloaked } else { 0 }
}

fn window_long(hwnd: HWND, index: WINDOW_LONG_PTR_INDEX) -> isize {
    // SAFETY: Reads a number that belongs to the window.
    unsafe { GetWindowLongPtrW(hwnd, index) }
}

pub fn style(hwnd: HWND) -> isize {
    window_long(hwnd, GWL_STYLE)
}

pub fn extended_style(hwnd: HWND) -> isize {
    window_long(hwnd, GWL_EXSTYLE)
}

/// The window that owns `hwnd`, or `None` when it has no owner. An error means that Windows could
/// not say.
pub fn owner(hwnd: HWND) -> Result<Option<HWND>, Error> {
    // SAFETY: Both calls only touch this thread's last-error value, which tells a window without an
    // owner from a failure; the call between them looks a handle up.
    let (owner, error) = unsafe {
        SetLastError(ERROR_SUCCESS);
        (GetWindow(hwnd, GW_OWNER), GetLastError())
    };
    match owner {
        Ok(owner) => Ok(existing(owner)),
        Err(_) if error == ERROR_SUCCESS => Ok(None),
        Err(failure) => Err(failure),
    }
}

fn ancestor(hwnd: HWND, which: GET_ANCESTOR_FLAGS) -> Option<HWND> {
    // SAFETY: Looks a handle up.
    existing(unsafe { GetAncestor(hwnd, which) })
}

/// The top-level window that holds `hwnd`.
pub fn root(hwnd: HWND) -> Option<HWND> {
    ancestor(hwnd, GA_ROOT)
}

/// The end of the chain of parents and owners that starts at `hwnd`.
pub fn root_owner(hwnd: HWND) -> Option<HWND> {
    ancestor(hwnd, GA_ROOTOWNER)
}

/// The first `length` units of `buffer`, or `None` for the zero that Windows returns on failure.
fn text(buffer: &[u16], length: i32) -> Option<String> {
    let length = usize::try_from(length).ok().filter(|length| *length > 0)?;
    Some(String::from_utf16_lossy(buffer.get(..length)?))
}

pub fn class_name(hwnd: HWND) -> Option<String> {
    let mut buffer = [0_u16; CLASS_NAME_UNITS];
    // SAFETY: The buffer is writable for the length that goes with it.
    let length = unsafe { GetClassNameW(hwnd, &mut buffer) };
    text(&buffer, length)
}

/// How many UTF-16 units the title has, zero for none.
pub fn title_length(hwnd: HWND) -> usize {
    // SAFETY: Looks a handle up.
    usize::try_from(unsafe { GetWindowTextLengthW(hwnd) }).unwrap_or(0)
}

/// At most `most` UTF-16 units of the title, or `None` when there is none.
pub fn title(hwnd: HWND, most: usize) -> Option<String> {
    let mut buffer = vec![0_u16; most.saturating_add(1)];
    // SAFETY: The buffer is writable for the length that goes with it.
    let length = unsafe { GetWindowTextW(hwnd, &mut buffer) };
    text(&buffer, length)
}

/// The window that a click at this place on the screen reaches.
pub fn at_point(point: POINT) -> Option<HWND> {
    // SAFETY: Takes two numbers and returns a handle value.
    existing(unsafe { WindowFromPoint(point) })
}

/// The first direct child of `parent` with this class name.
pub fn child_of_class(parent: HWND, class: &str) -> Option<HWND> {
    let class = HSTRING::from(class);
    // SAFETY: `class` is terminated and lives through the call.
    unsafe { FindWindowExW(Some(parent), None, &class, None) }.ok()
}

/// A place in the window's client area as a place on the screen.
pub fn client_to_screen(hwnd: HWND, mut point: POINT) -> Option<POINT> {
    // SAFETY: `point` is a writable local for this call.
    unsafe { ClientToScreen(hwnd, &raw mut point) }
        .as_bool()
        .then_some(point)
}

/// The DPI the window draws for, or zero when it names no window.
pub fn dpi(hwnd: HWND) -> u32 {
    // SAFETY: Looks a handle up.
    unsafe { GetDpiForWindow(hwnd) }
}

/// What has the keyboard focus, the caret and the mouse in the thread of the window in front.
pub fn foreground_gui() -> Result<GUITHREADINFO, Error> {
    let mut gui = GUITHREADINFO {
        cbSize: u32::try_from(size_of::<GUITHREADINFO>()).unwrap_or(0),
        ..Default::default()
    };
    // SAFETY: `gui` is writable and says its own size; thread zero asks for the thread in front.
    unsafe { GetGUIThreadInfo(0, &raw mut gui) }?;
    Ok(gui)
}

/// Asks the window to come back from the taskbar, without waiting for it.
pub fn restore(hwnd: HWND) -> bool {
    // SAFETY: Posts a request to the window's own thread.
    unsafe { ShowWindowAsync(hwnd, SW_RESTORE) }.as_bool()
}

/// Whether Windows considers the window's program to have stopped answering.
pub fn is_hung(hwnd: HWND) -> bool {
    // SAFETY: Looks a handle up.
    unsafe { IsHungAppWindow(hwnd) }.as_bool()
}

/// The part of the window a program draws in, from its own top left corner. Empty when the handle
/// names no window.
pub fn client_rect(hwnd: HWND) -> RECT {
    let mut rect = RECT::default();
    // SAFETY: `rect` is a writable local for this call.
    let _ = unsafe { GetClientRect(hwnd, &raw mut rect) };
    rect
}

fn position(
    hwnd: HWND,
    (left, top, width, height): (i32, i32, i32, i32),
    flags: SET_WINDOW_POS_FLAGS,
) -> Result<(), Error> {
    // SAFETY: Takes numbers; the window is looked up.
    unsafe {
        SetWindowPos(
            hwnd,
            Some(HWND_TOPMOST),
            left,
            top,
            width,
            height,
            flags | SWP_NOACTIVATE,
        )
    }
}

/// Moves and sizes the window (left, top, width, height) and puts it above every other, without
/// activating it. `show` shows it too.
pub fn place(hwnd: HWND, bounds: (i32, i32, i32, i32), show: bool) -> Result<(), Error> {
    let shown = if show {
        SWP_SHOWWINDOW
    } else {
        SET_WINDOW_POS_FLAGS::default()
    };
    position(hwnd, bounds, shown)
}

/// Puts the window above every other where it is, without activating it. `show` shows it too.
pub fn raise(hwnd: HWND, show: bool) -> Result<(), Error> {
    let shown = if show {
        SWP_SHOWWINDOW
    } else {
        SET_WINDOW_POS_FLAGS::default()
    };
    position(hwnd, (0, 0, 0, 0), SWP_NOMOVE | SWP_NOSIZE | shown)
}

pub fn hide(hwnd: HWND) {
    // SAFETY: Looks a handle up and changes whether the window shows.
    let _ = unsafe { ShowWindow(hwnd, SW_HIDE) };
}

/// Asks Windows to put the window in front. `false` when Windows refuses.
pub fn activate(hwnd: HWND) -> bool {
    // SAFETY: Looks a handle up and changes which window is in front.
    unsafe { SetForegroundWindow(hwnd) }.as_bool()
}

/// Sends the window a message that does nothing and waits at most `timeout_ms` for its answer.
/// `ERROR_TIMEOUT` means that it is busy.
pub fn ask(hwnd: HWND, timeout_ms: u32) -> Result<(), WIN32_ERROR> {
    let mut result = 0_usize;
    // SAFETY: WM_NULL carries no pointers, and `result` is a writable local for this call. The two
    // other calls only touch this thread's last-error value, which SendMessageTimeoutW does not
    // set on every failure.
    let (answered, error) = unsafe {
        SetLastError(ERROR_SUCCESS);
        let answered = SendMessageTimeoutW(
            hwnd,
            WM_NULL,
            WPARAM(0),
            LPARAM(0),
            SMTO_NORMAL,
            timeout_ms,
            Some(&raw mut result),
        );
        (answered, GetLastError())
    };
    if answered.0 == 0 { Err(error) } else { Ok(()) }
}

unsafe extern "system" fn visit_window<F: FnMut(HWND) -> bool>(hwnd: HWND, data: LPARAM) -> BOOL {
    // SAFETY: `data` is what `enumerate` got from `Walk::pointer` for the walk that is going on.
    unsafe { Walk::<F>::step(data, hwnd) }
}

/// Calls `visit` for every top-level window until it returns `false`, which Windows reports as an
/// error. A panic in `visit` ends the walk and goes on from here.
pub fn enumerate<F: FnMut(HWND) -> bool>(visit: F) -> Result<(), Error> {
    let mut walk = Walk::new(visit);
    // SAFETY: `walk` outlives this call and is used by nothing else during it. The callback never
    // unwinds into Windows.
    let result = unsafe { EnumWindows(Some(visit_window::<F>), walk.pointer()) };
    walk.finish();
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::panic::catch_unwind;

    /// Handles that name no window: none, and one that Windows never gives out.
    fn strangers() -> [HWND; 2] {
        [HWND::default(), HWND(0x7fff_fff0 as *mut c_void)]
    }

    #[test]
    fn a_handle_that_names_no_window_is_answered_and_never_fatal() {
        for hwnd in strangers() {
            assert!(!exists(hwnd));
            assert!(!is_visible(hwnd));
            assert!(!is_minimized(hwnd));
            assert!(!is_cloaked(hwnd));
            assert!(!is_cloaked_by_shell(hwnd));
            assert_eq!(thread_and_process(hwnd), (0, 0));
            assert!(rect(hwnd).is_err());
            assert!(frame_rect(hwnd).is_err());
            assert_eq!((style(hwnd), extended_style(hwnd)), (0, 0));
            assert!(owner(hwnd).is_err(), "not the same as having no owner");
            assert_eq!((root(hwnd), root_owner(hwnd)), (None, None));
            assert_eq!(class_name(hwnd), None);
            assert_eq!((title_length(hwnd), title(hwnd, 64)), (0, None));
            assert_eq!(client_to_screen(hwnd, POINT::default()), None);
            assert_eq!(dpi(hwnd), 0);
            assert!(!is_hung(hwnd));
            assert_eq!(client_rect(hwnd), RECT::default());
            assert!(place(hwnd, (0, 0, 1, 1), false).is_err());
            assert!(raise(hwnd, true).is_err());
            hide(hwnd);
        }
        assert!(ask(strangers()[1], 50).is_err());
    }

    #[test]
    fn a_title_is_cut_at_the_length_that_was_asked_for() {
        let window = crate::testing::HiddenWindow::new("a title", None);
        assert_eq!(title_length(window.0), 7);
        assert_eq!(title(window.0, 7).as_deref(), Some("a title"));
        assert_eq!(title(window.0, 3).as_deref(), Some("a t"));
        assert_eq!(title(window.0, 0), None);
        assert_eq!(class_name(window.0).as_deref(), Some("Static"));
    }

    #[test]
    fn a_walk_stops_when_told_and_a_panic_in_it_reaches_the_caller() {
        let mut seen = 0;
        let stopped = enumerate(|_| {
            seen += 1;
            false
        });
        assert!(stopped.is_err());
        assert_eq!(seen, 1);

        let panic = catch_unwind(|| enumerate(|_| panic!("in the walk")));
        let panic = panic.expect_err("the panic goes on");
        assert_eq!(panic.downcast_ref::<&str>(), Some(&"in the walk"));
    }
}
