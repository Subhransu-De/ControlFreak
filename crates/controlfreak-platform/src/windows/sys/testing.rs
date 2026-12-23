//! Windows for tests. None is ever shown, takes the focus or receives input.

use windows::{
    Win32::{
        Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, WPARAM},
        System::LibraryLoader::GetModuleHandleW,
        UI::WindowsAndMessaging::{
            CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, HWND_MESSAGE, MSG,
            PM_REMOVE, PeekMessageW, RegisterClassW, UnregisterClassW, WINDOW_EX_STYLE,
            WINDOW_STYLE, WNDCLASSW, WS_CHILD, WS_POPUP,
        },
    },
    core::{HSTRING, PCWSTR},
};

/// A hidden window of this thread, destroyed on drop.
pub(crate) struct HiddenWindow(pub(crate) HWND);

/// This executable, which stays loaded.
fn instance() -> HINSTANCE {
    // SAFETY: No name asks for the executable of this process.
    unsafe { GetModuleHandleW(None) }.unwrap().into()
}

impl HiddenWindow {
    fn create(class: &str, title: &str, style: WINDOW_STYLE, parent: Option<HWND>) -> Self {
        let (class, title) = (HSTRING::from(class), HSTRING::from(title));
        // SAFETY: Both strings are terminated and live through the call, and there is no creation
        // data. The class is one of the system's or one with the default procedure.
        let window = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE::default(),
                &class,
                &title,
                style,
                0,
                0,
                10,
                10,
                parent,
                None,
                Some(instance()),
                None,
            )
        };
        Self(window.unwrap())
    }

    /// A top-level window, owned by `owner` if there is one.
    pub(crate) fn new(class: &str, title: &str, owner: Option<HWND>) -> Self {
        Self::create(class, title, WS_POPUP, owner)
    }

    pub(crate) fn child(class: &str, parent: HWND) -> Self {
        Self::create(class, "", WS_CHILD, Some(parent))
    }

    /// A window that only receives messages.
    pub(crate) fn message_only() -> Self {
        Self::create("STATIC", "", WINDOW_STYLE(0), Some(HWND_MESSAGE))
    }
}

impl Drop for HiddenWindow {
    fn drop(&mut self) {
        // SAFETY: This thread made the window, because the handle cannot leave it. When its parent
        // went first the window is gone and the call fails.
        let _ = unsafe { DestroyWindow(self.0) };
    }
}

/// A window class whose windows do nothing, removed on drop.
pub(crate) struct PlainClass {
    name: HSTRING,
}

unsafe extern "system" fn default_procedure(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    // SAFETY: These are the arguments Windows gave this procedure.
    unsafe { DefWindowProcW(window, message, wparam, lparam) }
}

impl PlainClass {
    pub(crate) fn register(name: &str) -> Self {
        let name = HSTRING::from(name);
        let class = WNDCLASSW {
            lpfnWndProc: Some(default_procedure),
            hInstance: instance(),
            lpszClassName: PCWSTR(name.as_ptr()),
            ..Default::default()
        };
        // SAFETY: The record and the name live through the call, which copies them.
        assert_ne!(unsafe { RegisterClassW(&raw const class) }, 0);
        Self { name }
    }
}

impl Drop for PlainClass {
    fn drop(&mut self) {
        // SAFETY: The name is terminated and lives through the call, which fails while the class
        // still has windows.
        let _ = unsafe { UnregisterClassW(&self.name, Some(instance())) };
    }
}

/// Answers the messages that wait for this thread's windows, without waiting for more.
pub(crate) fn answer_messages() {
    let mut message = MSG::default();
    // SAFETY: `message` is a writable local for each call.
    while unsafe { PeekMessageW(&raw mut message, None, 0, 0, PM_REMOVE) }.as_bool() {
        // SAFETY: The call above filled `message` in, for a window of this thread.
        unsafe { DispatchMessageW(&raw const message) };
    }
}
