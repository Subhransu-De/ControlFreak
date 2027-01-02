//! What tests need of Windows, and the fixture window that the live tests drive. No release build
//! has any of it.

use std::marker::PhantomData;

use windows::{
    Win32::{
        Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
        Graphics::Gdi::{
            BeginPaint, CreateFontIndirectW, CreateSolidBrush, DeleteObject, EndPaint, FillRect,
            HDC, HGDIOBJ, InvalidateRect, LOGFONTW, PAINTSTRUCT, SelectObject, SetBkMode,
            SetTextColor, TRANSPARENT, TextOutW,
        },
        UI::{
            Input::KeyboardAndMouse::{IsWindowEnabled, SetFocus},
            WindowsAndMessaging::{
                AdjustWindowRectEx, BM_CLICK, ClipCursor, DestroyWindow, FindWindowW,
                GetClipCursor, GetMessageW, GetParent, GetWindowDisplayAffinity, HWND_MESSAGE, MSG,
                PostMessageW, PostQuitMessage, SW_SHOWNORMAL, SWP_NOACTIVATE, SWP_NOSIZE,
                SWP_NOZORDER, SendMessageW, SetTimer, SetWindowPos, ShowWindow,
                WDA_EXCLUDEFROMCAPTURE, WINDOW_EX_STYLE, WINDOW_STYLE, WM_APP, WM_CLOSE,
                WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEACTIVATE, WM_NCHITTEST, WM_SYSCOMMAND,
                WS_CHILD, WS_POPUP, WaitMessage,
            },
        },
    },
    core::HSTRING,
};

use crate::{
    CallError,
    error::Named,
    gdi::Surface,
    messages::Message,
    own_window::{OwnWindow, Procedure, WindowClass, WindowSpec},
};

// Windows ----------------------------------------------------------------------------------------

/// A hidden window of this thread. It never takes the focus or receives input.
pub struct HiddenWindow(pub HWND, #[allow(dead_code)] OwnWindow);

impl HiddenWindow {
    fn create(title: &str, style: WINDOW_STYLE, owner: Option<HWND>) -> Self {
        let spec = WindowSpec {
            title,
            style,
            width: 10,
            height: 10,
            owner,
            ..Default::default()
        };
        let window = OwnWindow::create(&HSTRING::from("STATIC"), &spec).expect("a hidden window");
        Self(window.handle(), window)
    }

    /// A top-level window, owned by `owner` if there is one.
    pub fn new(title: &str, owner: Option<HWND>) -> Self {
        Self::create(title, WS_POPUP, owner)
    }

    pub fn child(parent: HWND) -> Self {
        Self::create("", WS_CHILD, Some(parent))
    }

    /// A child of a class whose windows do nothing.
    pub fn child_of_class(class: &PlainClass, parent: HWND) -> Self {
        let spec = WindowSpec {
            style: WS_CHILD,
            owner: Some(parent),
            ..Default::default()
        };
        let window = OwnWindow::new(&class.0, &spec).expect("a hidden window");
        Self(window.handle(), window)
    }

    /// A window that only receives messages.
    pub fn message_only() -> Self {
        Self::create("", WINDOW_STYLE(0), Some(HWND_MESSAGE))
    }
}

/// A class whose windows do nothing.
pub struct PlainClass(WindowClass<Nothing>);

struct Nothing;

impl Procedure for Nothing {
    fn answer(_: HWND, _: u32, _: WPARAM, _: LPARAM) -> Option<LRESULT> {
        None
    }
}

impl PlainClass {
    pub fn register(name: &str) -> Self {
        Self(WindowClass::register(name).expect("a class of its own"))
    }
}

pub fn is_hidden_from_capture(hwnd: HWND) -> bool {
    let mut affinity = 0;
    // SAFETY: `affinity` is a writable local for this call.
    let read = unsafe { GetWindowDisplayAffinity(hwnd, &raw mut affinity) };
    read.is_ok() && affinity == WDA_EXCLUDEFROMCAPTURE.0
}

pub fn is_enabled(hwnd: HWND) -> bool {
    // SAFETY: Looks a handle up.
    unsafe { IsWindowEnabled(hwnd) }.as_bool()
}

/// The parent of a child window, or the owner of any other.
pub fn parent(hwnd: HWND) -> Option<HWND> {
    // SAFETY: Looks a handle up.
    unsafe { GetParent(hwnd) }.ok()
}

/// The messages that [`send`] and [`post`] accept. What comes with them is numbers, not memory.
/// `WM_APP` means nothing to a program that does not define it.
const WITHOUT_MEMORY: [u32; 8] = [
    BM_CLICK,
    WM_APP,
    WM_CLOSE,
    WM_LBUTTONDOWN,
    WM_LBUTTONUP,
    WM_MOUSEACTIVATE,
    WM_NCHITTEST,
    WM_SYSCOMMAND,
];

fn check(message: u32) {
    assert!(
        WITHOUT_MEMORY.contains(&message),
        "message {message:#x} may carry memory"
    );
}

/// Sends a message as another program could, and waits for the answer.
pub fn send(hwnd: HWND, message: u32, wparam: usize, lparam: isize) -> isize {
    check(message);
    // SAFETY: The message carries only numbers, as checked.
    unsafe { SendMessageW(hwnd, message, Some(WPARAM(wparam)), Some(LPARAM(lparam))) }.0
}

/// Leaves a message for a window as another program could.
pub fn post(hwnd: HWND, message: u32, wparam: usize, lparam: isize) -> bool {
    check(message);
    // SAFETY: The message carries only numbers, as checked.
    unsafe { PostMessageW(Some(hwnd), message, WPARAM(wparam), LPARAM(lparam)) }.is_ok()
}

/// Two numbers in one, as the messages of the pointer carry a place.
pub fn place_in(x: i32, y: i32) -> isize {
    let low = |value: i32| isize::try_from(value).unwrap_or(0) & 0xffff;
    (low(y) << 16) | low(x)
}

// The live-test fixture --------------------------------------------------------------------------

/// The first top-level window with this class or this title.
pub fn find_window(class: Option<&str>, title: Option<&str>) -> Option<HWND> {
    let (class, title) = (class.map(HSTRING::from), title.map(HSTRING::from));
    // SAFETY: The names are terminated and live through the call.
    unsafe {
        match (&class, &title) {
            (Some(class), Some(title)) => FindWindowW(class, title),
            (Some(class), None) => FindWindowW(class, None),
            (None, Some(title)) => FindWindowW(None, title),
            (None, None) => return None,
        }
    }
    .ok()
}

/// Moves a window without changing its size, its place among the others or what is in front.
pub fn move_window(hwnd: HWND, left: i32, top: i32) -> bool {
    // SAFETY: Takes numbers; the window is looked up.
    unsafe {
        SetWindowPos(
            hwnd,
            None,
            left,
            top,
            0,
            0,
            SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
        )
    }
    .is_ok()
}

/// Destroys a window of this thread.
pub fn destroy(hwnd: HWND) {
    // SAFETY: Looks a handle up; a window of another thread is refused.
    let _ = unsafe { DestroyWindow(hwnd) };
}

/// Shows a window and activates it.
pub fn show(hwnd: HWND) {
    // SAFETY: Looks a handle up.
    let _ = unsafe { ShowWindow(hwnd, SW_SHOWNORMAL) };
}

/// Gives a window of this thread the keyboard.
pub fn focus(hwnd: HWND) {
    // SAFETY: Looks a handle up; a window of another thread is refused.
    let _ = unsafe { SetFocus(Some(hwnd)) };
}

/// Asks for `WM_TIMER` with this number every `milliseconds`.
pub fn set_timer(hwnd: HWND, id: usize, milliseconds: u32) {
    // SAFETY: Without a callback the timer only sends messages.
    unsafe { SetTimer(Some(hwnd), id, milliseconds, None) };
}

/// How large a window must be for its client area to be `client`.
pub fn outer_rect(
    mut client: RECT,
    style: WINDOW_STYLE,
    extended: WINDOW_EX_STYLE,
) -> Result<RECT, CallError> {
    // SAFETY: `client` is a writable local for this call.
    unsafe { AdjustWindowRectEx(&raw mut client, style, false, extended) }
        .named("AdjustWindowRectEx")?;
    Ok(client)
}

/// Keeps the pointer inside a rectangle of the screen, or frees it.
pub fn clip_pointer(area: Option<RECT>) -> bool {
    let area = area.as_ref().map(std::ptr::from_ref);
    // SAFETY: The rectangle lives through the call, which copies it.
    unsafe { ClipCursor(area) }.is_ok()
}

/// The rectangle that the pointer is kept in now.
pub fn pointer_clip() -> Option<RECT> {
    let mut area = RECT::default();
    // SAFETY: `area` is a writable local for this call.
    unsafe { GetClipCursor(&raw mut area) }.ok()?;
    Some(area)
}

/// Asks this thread's [`run_messages`] to return.
pub fn quit() {
    // SAFETY: Posts to this thread's own queue.
    unsafe { PostQuitMessage(0) };
}

/// Answers messages until [`quit`], as a program with windows does.
pub fn run_messages() {
    let mut message = MSG::default();
    // SAFETY: `message` is a writable local for each call.
    while unsafe { GetMessageW(&raw mut message, None, 0, 0) }.0 > 0 {
        let message = Message::from_windows(message);
        message.translate();
        message.dispatch();
    }
}

/// Waits until a new message waits for this thread. Those already seen do not count.
pub fn wait_for_message() -> bool {
    // SAFETY: Takes no arguments.
    unsafe { WaitMessage() }.is_ok()
}

/// The next message that waits with a number from `first` to `last`, or one that asks to quit.
pub fn message_from(first: u32, last: u32) -> Option<Message> {
    Message::waiting_from(first, last)
}

// Drawing ----------------------------------------------------------------------------------------

/// Draws in a window, or in a picture.
pub struct Paint<'a> {
    dc: HDC,
    lifetime: PhantomData<&'a ()>,
}

/// Draws a window that was asked to. With `WM_PRINTCLIENT`, `wparam` names where to draw instead of
/// the window.
pub fn paint(hwnd: HWND, wparam: WPARAM, draw: impl FnOnce(&Paint<'_>)) {
    let on = |dc| Paint {
        dc,
        lifetime: PhantomData,
    };
    if wparam.0 != 0 {
        draw(&on(HDC(std::ptr::with_exposed_provenance_mut(wparam.0))));
        return;
    }
    let mut state = PAINTSTRUCT::default();
    // SAFETY: `state` is a writable local, and the call below ends what this begins.
    let dc = unsafe { BeginPaint(hwnd, &raw mut state) };
    draw(&on(dc));
    // SAFETY: As above.
    let _ = unsafe { EndPaint(hwnd, &raw const state) };
}

/// Draws a window again.
pub fn repaint(hwnd: HWND) {
    // SAFETY: Looks a handle up.
    let _ = unsafe { InvalidateRect(Some(hwnd), None, false) };
}

/// Draws black text on white, away from the screen, and returns its pixels as red, green, blue and
/// alpha.
pub fn picture(width: i32, height: i32, draw: impl FnOnce(&Paint<'_>)) -> Vec<u8> {
    let mut surface = Surface::new(width, height).expect("a picture");
    let paint = Paint {
        dc: surface.dc(),
        lifetime: PhantomData,
    };
    let all = RECT {
        left: 0,
        top: 0,
        right: width,
        bottom: height,
    };
    paint.fill(all, 0x00ff_ffff);
    draw(&paint);
    // SAFETY: Takes no arguments. What was drawn is in the pixels after this.
    let _ = unsafe { windows::Win32::Graphics::Gdi::GdiFlush() };
    surface
        .pixels()
        .iter()
        .flat_map(|pixel| {
            let [blue, green, red, _] = pixel.to_le_bytes();
            [red, green, blue, u8::MAX]
        })
        .collect()
}

impl Paint<'_> {
    /// Fills a rectangle. The color is `0x00BBGGRR`.
    pub fn fill(&self, rect: RECT, color: u32) {
        // SAFETY: A handle that names no context makes the calls fail. The brush is made and
        // deleted here.
        unsafe {
            let brush = CreateSolidBrush(COLORREF(color));
            FillRect(self.dc, &raw const rect, brush);
            let _ = DeleteObject(HGDIOBJ(brush.0));
        }
    }

    /// Writes black text without a background.
    pub fn text(&self, x: i32, y: i32, height: i32, text: &str) {
        let mut font = LOGFONTW {
            lfHeight: -height,
            lfWeight: 400,
            ..Default::default()
        };
        for (slot, unit) in font.lfFaceName.iter_mut().zip("Segoe UI".encode_utf16()) {
            *slot = unit;
        }
        let units: Vec<u16> = text.encode_utf16().collect();
        // SAFETY: A handle that names no context makes the calls fail. The font is made here and
        // deleted once the context has its old one back. The text goes with its length.
        unsafe {
            let font = CreateFontIndirectW(&raw const font);
            let previous = SelectObject(self.dc, HGDIOBJ(font.0));
            SetBkMode(self.dc, TRANSPARENT);
            SetTextColor(self.dc, COLORREF(0));
            let _ = TextOutW(self.dc, x, y, &units);
            SelectObject(self.dc, previous);
            let _ = DeleteObject(HGDIOBJ(font.0));
        }
    }
}

/// A place in a window as a place on the screen, or the place itself when there is no window.
pub fn on_screen(hwnd: HWND, x: i32, y: i32) -> POINT {
    let point = POINT { x, y };
    crate::window::client_to_screen(hwnd, point).unwrap_or(point)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[should_panic(expected = "may carry memory")]
    fn a_message_that_may_carry_memory_is_not_sent() {
        send(HWND::default(), 0x000c, 0, 0);
    }

    #[test]
    fn a_picture_has_the_text_and_nothing_of_the_screen() {
        let empty = picture(40, 20, |_| {});
        assert!(empty.iter().all(|value| *value == 255));
        let text = picture(40, 20, |paint| paint.text(2, 2, 14, "M"));
        assert!(text.chunks_exact(4).any(|pixel| pixel[0] < 128));
    }

    #[test]
    fn a_place_keeps_its_sign_in_sixteen_bits() {
        assert_eq!(place_in(3, 5), 0x0005_0003);
        assert_eq!(place_in(-1, 0), 0xffff);
    }
}
