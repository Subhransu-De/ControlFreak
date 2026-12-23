//! Every key of the desktop, before any program sees it.

use windows::Win32::{
    Foundation::{HINSTANCE, LPARAM, LRESULT, WPARAM},
    System::LibraryLoader::GetModuleHandleW,
    UI::WindowsAndMessaging::{
        CallNextHookEx, HHOOK, KBDLLHOOKSTRUCT, LLKHF_INJECTED, SetWindowsHookExW,
        UnhookWindowsHookEx, WH_KEYBOARD_LL, WM_KEYDOWN, WM_KEYUP, WM_SYSKEYDOWN, WM_SYSKEYUP,
    },
};

use crate::error::{CallError, Named};

/// A key that goes down or up.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct KeyEvent {
    /// The virtual-key code.
    pub key: u32,
    /// A program sent it, not a keyboard.
    pub injected: bool,
    pub down: bool,
    pub up: bool,
}

/// Decides about keys, on the thread that made the hook.
pub trait KeyFilter: 'static {
    /// `true` keeps the key from every program.
    fn swallows(event: KeyEvent) -> bool;
}

unsafe extern "system" fn keyboard_procedure<F: KeyFilter>(
    code: i32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if code == 0 {
        // SAFETY: With this code Windows gives a KBDLLHOOKSTRUCT that lives through the call. Only
        // the key and its flags are read.
        let record = unsafe { &*(lparam.0 as *const KBDLLHOOKSTRUCT) };
        let message = u32::try_from(wparam.0).unwrap_or(0);
        let event = KeyEvent {
            key: record.vkCode,
            injected: record.flags.contains(LLKHF_INJECTED),
            down: message == WM_KEYDOWN || message == WM_SYSKEYDOWN,
            up: message == WM_KEYUP || message == WM_SYSKEYUP,
        };
        if F::swallows(event) {
            return LRESULT(1);
        }
    }
    // SAFETY: These are the arguments Windows gave this procedure, unchanged.
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

/// Asks a [`KeyFilter`] about every key, for as long as it lives. The questions come on the thread
/// that made it, while that thread looks for messages; one that does not makes every key late.
pub struct KeyboardHook(HHOOK);

impl KeyboardHook {
    pub fn install<F: KeyFilter>() -> Result<Self, CallError> {
        // SAFETY: No name asks for the executable of this process.
        let module = unsafe { GetModuleHandleW(None) }.named("GetModuleHandleW")?;
        // SAFETY: The procedure is a function in this executable, which stays loaded.
        unsafe {
            SetWindowsHookExW(
                WH_KEYBOARD_LL,
                Some(keyboard_procedure::<F>),
                Some(HINSTANCE::from(module)),
                0,
            )
        }
        .map(Self)
        .named("SetWindowsHookExW")
    }
}

impl Drop for KeyboardHook {
    fn drop(&mut self) {
        // SAFETY: This hook is ours and is taken off once.
        let _ = unsafe { UnhookWindowsHookEx(self.0) };
    }
}
