//! Windows of this process, and what answers their messages.

use std::marker::PhantomData;

use windows::{
    Win32::{
        Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, WPARAM},
        System::LibraryLoader::GetModuleHandleW,
        UI::{
            Accessibility::NotifyWinEvent,
            Shell::{DefSubclassProc, RemoveWindowSubclass, SUBCLASSPROC, SetWindowSubclass},
            WindowsAndMessaging::{
                CHILDID_SELF, CreateWindowExW, DefWindowProcW, DestroyWindow, HMENU, IDC_ARROW,
                LoadCursorW, OBJID_WINDOW, RegisterClassW, SetWindowDisplayAffinity,
                SetWindowTextW, UnregisterClassW, WDA_EXCLUDEFROMCAPTURE, WINDOW_EX_STYLE,
                WINDOW_STYLE, WM_NCDESTROY, WNDCLASSW,
            },
        },
    },
    core::{HSTRING, PCWSTR},
};

use crate::error::{CallError, Named};

/// Answers the messages of a window, on the window's thread.
///
/// The numbers that come with a message mean what Windows says for it. Some stand for memory, which
/// only this crate can read. Windows calls this again while a call it makes is still running, so
/// state must not stay borrowed across a call that can send a message.
pub trait Procedure: 'static {
    /// The answer, or `None` to let Windows do what it does by default.
    fn answer(window: HWND, message: u32, wparam: WPARAM, lparam: LPARAM) -> Option<LRESULT>;
}

unsafe extern "system" fn class_procedure<P: Procedure>(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    P::answer(window, message, wparam, lparam)
        // SAFETY: These are the arguments Windows gave this procedure, unchanged.
        .unwrap_or_else(|| unsafe { DefWindowProcW(window, message, wparam, lparam) })
}

/// This executable, which stays loaded.
fn instance() -> Result<HINSTANCE, CallError> {
    // SAFETY: No name asks for the executable of this process.
    unsafe { GetModuleHandleW(None) }
        .map(HINSTANCE::from)
        .named("GetModuleHandleW")
}

/// A kind of window whose messages `P` answers. Its name is free again once this is dropped and
/// the last window of the kind is gone.
pub struct WindowClass<P> {
    name: HSTRING,
    procedure: PhantomData<fn() -> P>,
}

impl<P: Procedure> WindowClass<P> {
    /// Fails when the process already has a class of this name. The pointer is an arrow over its
    /// windows.
    pub fn register(name: &str) -> Result<Self, CallError> {
        let class = Self {
            name: HSTRING::from(name),
            procedure: PhantomData,
        };
        let record = WNDCLASSW {
            lpfnWndProc: Some(class_procedure::<P>),
            hInstance: instance()?,
            // SAFETY: The arrow is a cursor of the system, which is never freed.
            hCursor: unsafe { LoadCursorW(None, IDC_ARROW) }.unwrap_or_default(),
            lpszClassName: PCWSTR(class.name.as_ptr()),
            ..Default::default()
        };
        // SAFETY: The record and the name live through the call, which copies them. The procedure
        // is a function and exists for as long as the process.
        if unsafe { RegisterClassW(&raw const record) } == 0 {
            let error = CallError::last("RegisterClassW");
            // Another owner has this name, so it is not this one's to give back.
            std::mem::forget(class);
            return Err(error);
        }
        Ok(class)
    }
}

impl<P> Drop for WindowClass<P> {
    fn drop(&mut self) {
        // SAFETY: The name is terminated and lives through the call, which fails while the class
        // still has windows.
        let _ = unsafe { UnregisterClassW(&self.name, instance().ok()) };
    }
}

/// How a window starts. It is hidden unless its style says otherwise.
#[derive(Clone, Copy, Default)]
pub struct WindowSpec<'a> {
    pub title: &'a str,
    pub style: WINDOW_STYLE,
    pub extended: WINDOW_EX_STYLE,
    pub left: i32,
    pub top: i32,
    pub width: i32,
    pub height: i32,
    /// The window it belongs to: the parent of a child, or the owner of any other.
    pub owner: Option<HWND>,
    /// What a child calls itself when it tells its parent something.
    pub id: usize,
}

/// A window of this thread, destroyed on drop. It cannot leave the thread, which is the only one
/// that can destroy it.
pub struct OwnWindow(HWND);

impl OwnWindow {
    pub fn new<P: Procedure>(
        class: &WindowClass<P>,
        spec: &WindowSpec<'_>,
    ) -> Result<Self, CallError> {
        Self::create(&class.name, spec)
    }

    /// A button of the system, which assistive technology knows how to press.
    pub fn button(spec: &WindowSpec<'_>) -> Result<Self, CallError> {
        Self::create(&HSTRING::from("BUTTON"), spec)
    }

    /// `class` must be one that starts without creation data.
    pub(crate) fn create(class: &HSTRING, spec: &WindowSpec<'_>) -> Result<Self, CallError> {
        // SAFETY: Both strings are terminated and live through the call. No creation data is
        // given, and the classes that get here need none. A child has its number where another
        // window has its menu; without a number there is neither.
        unsafe {
            CreateWindowExW(
                spec.extended,
                class,
                &HSTRING::from(spec.title),
                spec.style,
                spec.left,
                spec.top,
                spec.width,
                spec.height,
                spec.owner,
                (spec.id != 0).then(|| HMENU(std::ptr::without_provenance_mut(spec.id))),
                Some(instance()?),
                None,
            )
        }
        .map(Self)
        .named("CreateWindowExW")
    }

    /// Leaves the window to end with its owner, or when something closes it.
    #[cfg(any(test, feature = "testing"))]
    pub fn leave(self) -> HWND {
        let window = self.0;
        std::mem::forget(self);
        window
    }

    pub const fn handle(&self) -> HWND {
        self.0
    }

    /// Keeps the window out of screenshots and recordings.
    pub fn hide_from_capture(&self) -> Result<(), CallError> {
        // SAFETY: The window is ours.
        unsafe { SetWindowDisplayAffinity(self.0, WDA_EXCLUDEFROMCAPTURE) }
            .named("SetWindowDisplayAffinity")
    }

    /// The title is also what assistive technology calls the window.
    pub fn set_title(&self, title: &str) {
        // SAFETY: The title is terminated and lives through the call, which copies it.
        let _ = unsafe { SetWindowTextW(self.0, &HSTRING::from(title)) };
    }

    /// Tells assistive technology that something happened to the window.
    pub fn notify(&self, event: u32) {
        let itself = i32::try_from(CHILDID_SELF).unwrap_or(0);
        // SAFETY: Takes numbers.
        unsafe { NotifyWinEvent(event, self.0, OBJID_WINDOW.0, itself) };
    }
}

impl Drop for OwnWindow {
    fn drop(&mut self) {
        // SAFETY: This thread made the window. When its owner went first the window is gone too,
        // and the call fails.
        let _ = unsafe { DestroyWindow(self.0) };
    }
}

unsafe extern "system" fn subclass_procedure<P: Procedure>(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    id: usize,
    procedure: usize,
) -> LRESULT {
    if message == WM_NCDESTROY {
        // SAFETY: `Subclass::new` gave this very procedure as the number, and Windows asks for it
        // to be taken off before the window is gone.
        unsafe {
            let procedure = std::mem::transmute::<usize, SUBCLASSPROC>(procedure);
            let _ = RemoveWindowSubclass(window, procedure, id);
        }
    }
    P::answer(window, message, wparam, lparam)
        // SAFETY: These are the arguments Windows gave this procedure, unchanged.
        .unwrap_or_else(|| unsafe { DefSubclassProc(window, message, wparam, lparam) })
}

/// Lets `P` answer the messages of a system window before the window itself, until this is dropped
/// or the window is gone.
pub struct Subclass<P> {
    window: HWND,
    remove: SUBCLASSPROC,
    procedure: PhantomData<fn() -> P>,
}

/// Tells this subclass from those of others on the same window.
const SUBCLASS_ID: usize = 0x5354_4f50;

impl<P: Procedure> Subclass<P> {
    pub fn new(window: &OwnWindow) -> Result<Self, CallError> {
        let procedure: SUBCLASSPROC = Some(subclass_procedure::<P>);
        // SAFETY: An optional function pointer is as wide as a number, and the procedure only
        // turns it back into what it is.
        let number = unsafe { std::mem::transmute::<SUBCLASSPROC, usize>(procedure) };
        // SAFETY: The window belongs to this thread, and the procedure is a function and exists
        // for as long as the process.
        let done = unsafe { SetWindowSubclass(window.0, procedure, SUBCLASS_ID, number) };
        if !done.as_bool() {
            return Err(CallError::last("SetWindowSubclass"));
        }
        Ok(Self {
            window: window.0,
            remove: procedure,
            procedure: PhantomData,
        })
    }
}

impl<P> Drop for Subclass<P> {
    fn drop(&mut self) {
        // SAFETY: This is the procedure and the number that `new` put on. When the window is gone
        // the call fails.
        let _ = unsafe { RemoveWindowSubclass(self.window, self.remove, SUBCLASS_ID) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{testing, window};
    use std::cell::Cell;
    use windows::Win32::UI::WindowsAndMessaging::{BM_CLICK, WM_CLOSE, WS_POPUP};

    thread_local! {
        static ANSWERED: Cell<u32> = const { Cell::new(0) };
    }

    struct Closes;

    impl Procedure for Closes {
        fn answer(_: HWND, message: u32, _: WPARAM, _: LPARAM) -> Option<LRESULT> {
            (message == WM_CLOSE).then(|| {
                ANSWERED.set(ANSWERED.get() + 1);
                LRESULT(7)
            })
        }
    }

    #[test]
    fn a_class_answers_what_it_wants_and_leaves_the_rest_to_windows() {
        let class = WindowClass::<Closes>::register("ControlFreakTestCloses").unwrap();
        assert!(
            WindowClass::<Closes>::register("ControlFreakTestCloses").is_err(),
            "one owner at a time"
        );
        let spec = WindowSpec {
            title: "first",
            style: WS_POPUP,
            ..Default::default()
        };
        let own = OwnWindow::new(&class, &spec).unwrap();
        let handle = own.handle();
        assert_eq!(testing::send(handle, WM_CLOSE, 0, 0), 7);
        assert_eq!(ANSWERED.get(), 1);
        assert_eq!(window::title(handle, 64).as_deref(), Some("first"));
        own.set_title("second");
        assert_eq!(window::title(handle, 64).as_deref(), Some("second"));
        own.hide_from_capture().unwrap();
        assert!(testing::is_hidden_from_capture(handle));
        drop(own);
        assert!(!window::exists(handle));
        drop(class);
        drop(WindowClass::<Closes>::register("ControlFreakTestCloses").unwrap());
    }

    struct Clicks;

    impl Procedure for Clicks {
        fn answer(_: HWND, message: u32, _: WPARAM, _: LPARAM) -> Option<LRESULT> {
            (message == BM_CLICK).then_some(LRESULT(9))
        }
    }

    #[test]
    fn a_subclass_answers_first_until_it_is_dropped() {
        let spec = WindowSpec {
            style: WS_POPUP,
            ..Default::default()
        };
        let button = OwnWindow::button(&spec).unwrap();
        let clicks = Subclass::<Clicks>::new(&button).unwrap();
        assert_eq!(testing::send(button.handle(), BM_CLICK, 0, 0), 9);
        drop(clicks);
        assert_eq!(testing::send(button.handle(), BM_CLICK, 0, 0), 0);
        let clicks = Subclass::<Clicks>::new(&button).unwrap();
        drop(button);
        drop(clicks);
    }
}
