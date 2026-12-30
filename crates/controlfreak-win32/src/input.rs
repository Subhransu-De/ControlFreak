//! The pointer and the keyboard.

use std::mem::size_of;

use windows::{
    Win32::{
        Foundation::{HWND, POINT},
        UI::{
            Input::{
                GetCurrentInputMessageSource, INPUT_MESSAGE_SOURCE,
                KeyboardAndMouse::{
                    GetAsyncKeyState, GetCapture, GetKeyboardLayout, INPUT, INPUT_0,
                    INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT, MOUSEINPUT, ReleaseCapture, SendInput,
                    SetCapture, TME_LEAVE, TRACKMOUSEEVENT, TrackMouseEvent, VkKeyScanExW,
                },
            },
            WindowsAndMessaging::{GetCursorPos, SetCursorPos},
        },
    },
    core::Error,
};

/// One event to send. Windows takes a union with a number that says which member is meant; here the
/// two cannot disagree.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Input {
    Key(KEYBDINPUT),
    Mouse(MOUSEINPUT),
}

impl Input {
    fn raw(self) -> INPUT {
        match self {
            Self::Key(ki) => INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 { ki },
            },
            Self::Mouse(mi) => INPUT {
                r#type: INPUT_MOUSE,
                Anonymous: INPUT_0 { mi },
            },
        }
    }
}

/// Sends the events in one piece, so nothing else comes between them. Returns how many Windows
/// accepted.
pub fn send(inputs: &[Input]) -> usize {
    let inputs: Vec<INPUT> = inputs.iter().map(|input| input.raw()).collect();
    let size = i32::try_from(size_of::<INPUT>()).unwrap_or(0);
    // SAFETY: The list lives through the call, `size` is the size of one entry, and every entry
    // holds the member its number names.
    let accepted = unsafe { SendInput(&inputs, size) };
    usize::try_from(accepted).unwrap_or(0)
}

/// Whether a key or mouse button is down now, by virtual-key code.
pub fn is_down(key: i32) -> bool {
    // SAFETY: Takes and returns a number.
    unsafe { GetAsyncKeyState(key) < 0 }
}

/// The key and the modifiers that type this UTF-16 unit with the keyboard layout of `thread`, as
/// `VkKeyScanExW` packs them. Thread zero stands for this one.
pub fn key_for(unit: u16, thread: u32) -> i16 {
    // SAFETY: Takes and returns numbers.
    unsafe { VkKeyScanExW(unit, GetKeyboardLayout(thread)) }
}

pub fn pointer() -> Result<POINT, Error> {
    let mut point = POINT::default();
    // SAFETY: `point` is a writable local for this call.
    unsafe { GetCursorPos(&raw mut point) }?;
    Ok(point)
}

pub fn set_pointer(point: POINT) -> Result<(), Error> {
    // SAFETY: Takes two numbers.
    unsafe { SetCursorPos(point.x, point.y) }
}

/// What sent the input message that this thread handles now, and with which kind of device.
pub fn message_source() -> Result<INPUT_MESSAGE_SOURCE, Error> {
    let mut source = INPUT_MESSAGE_SOURCE::default();
    // SAFETY: `source` is a writable local for this call.
    unsafe { GetCurrentInputMessageSource(&raw mut source) }?;
    Ok(source)
}

/// The window of this thread that gets the pointer's messages wherever it is, or a null handle.
pub fn capture() -> HWND {
    // SAFETY: Takes no arguments and returns a handle value.
    unsafe { GetCapture() }
}

/// Sends the pointer's messages to a window of this thread wherever the pointer is.
pub fn set_capture(hwnd: HWND) {
    // SAFETY: Looks a handle up; a window of another thread is refused.
    unsafe { SetCapture(hwnd) };
}

pub fn release_capture() {
    // SAFETY: Takes no arguments.
    let _ = unsafe { ReleaseCapture() };
}

/// Asks for one message when the pointer leaves the window.
pub fn tell_when_pointer_leaves(hwnd: HWND) {
    let mut request = TRACKMOUSEEVENT {
        cbSize: u32::try_from(size_of::<TRACKMOUSEEVENT>()).unwrap_or(0),
        dwFlags: TME_LEAVE,
        hwndTrack: hwnd,
        dwHoverTime: 0,
    };
    // SAFETY: `request` is a local that says its own size.
    let _ = unsafe { TrackMouseEvent(&raw mut request) };
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        KEYEVENTF_UNICODE, MOUSEEVENTF_WHEEL, VIRTUAL_KEY,
    };

    #[test]
    fn an_event_reaches_windows_with_the_number_of_its_member() {
        let key = KEYBDINPUT {
            wVk: VIRTUAL_KEY(7),
            wScan: 9,
            dwFlags: KEYEVENTF_UNICODE,
            ..Default::default()
        };
        let raw = Input::Key(key).raw();
        assert_eq!(raw.r#type, INPUT_KEYBOARD);
        // SAFETY: The number above names this member.
        assert_eq!(unsafe { raw.Anonymous.ki }, key);

        let mouse = MOUSEINPUT {
            mouseData: 120,
            dwFlags: MOUSEEVENTF_WHEEL,
            ..Default::default()
        };
        let raw = Input::Mouse(mouse).raw();
        assert_eq!(raw.r#type, INPUT_MOUSE);
        // SAFETY: The number above names this member.
        assert_eq!(unsafe { raw.Anonymous.mi }, mouse);
    }

    #[test]
    fn sending_nothing_is_accepted_as_nothing() {
        assert_eq!(send(&[]), 0);
    }
}
