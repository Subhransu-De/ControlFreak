//! The pointer and the keyboard.

use std::mem::size_of;

use windows::{
    Win32::{
        Foundation::POINT,
        UI::{
            Input::KeyboardAndMouse::{
                GetAsyncKeyState, GetKeyboardLayout, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE,
                KEYBDINPUT, MOUSEINPUT, SendInput, VkKeyScanExW,
            },
            WindowsAndMessaging::{GetCursorPos, SetCursorPos},
        },
    },
    core::Error,
};

/// One event to send. Windows takes a union with a number that says which member is meant; here the
/// two cannot disagree.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Input {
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
pub(crate) fn send(inputs: &[Input]) -> usize {
    let inputs: Vec<INPUT> = inputs.iter().map(|input| input.raw()).collect();
    let size = i32::try_from(size_of::<INPUT>()).unwrap_or(0);
    // SAFETY: The list lives through the call, `size` is the size of one entry, and every entry
    // holds the member its number names.
    let accepted = unsafe { SendInput(&inputs, size) };
    usize::try_from(accepted).unwrap_or(0)
}

/// Whether a key or mouse button is down now, by virtual-key code.
pub(crate) fn is_down(key: i32) -> bool {
    // SAFETY: Takes and returns a number.
    unsafe { GetAsyncKeyState(key) < 0 }
}

/// The key and the modifiers that type this UTF-16 unit with the keyboard layout of `thread`, as
/// `VkKeyScanExW` packs them. Thread zero stands for this one.
pub(crate) fn key_for(unit: u16, thread: u32) -> i16 {
    // SAFETY: Takes and returns numbers.
    unsafe { VkKeyScanExW(unit, GetKeyboardLayout(thread)) }
}

pub(crate) fn pointer() -> Result<POINT, Error> {
    let mut point = POINT::default();
    // SAFETY: `point` is a writable local for this call.
    unsafe { GetCursorPos(&raw mut point) }?;
    Ok(point)
}

pub(crate) fn set_pointer(point: POINT) -> Result<(), Error> {
    // SAFETY: Takes two numbers.
    unsafe { SetCursorPos(point.x, point.y) }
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
