//! What Windows reports about windows as it happens.

use windows::Win32::{
    Foundation::HWND,
    UI::{
        Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent},
        WindowsAndMessaging::{GetMessageW, MSG, WINEVENT_OUTOFCONTEXT},
    },
};

/// Gets the hook, the event, the window, the object and the child it is about, the thread it
/// happened on and when.
type EventCallback = extern "system" fn(HWINEVENTHOOK, u32, HWND, i32, i32, u32, u32);

/// Calls a function for events of every window, for as long as it lives. The calls come on the
/// thread that made it, while that thread waits in [`receive_events`].
pub(crate) struct EventHook(HWINEVENTHOOK);

impl EventHook {
    /// Listens for the events from `first` to `last`. `None` when Windows refuses.
    pub(crate) fn new(first: u32, last: u32, callback: EventCallback) -> Option<Self> {
        // SAFETY: The callback is a function that is safe to call and exists for as long as the
        // process. Out of context, Windows calls it only from this thread's own waits.
        let hook = unsafe {
            SetWinEventHook(
                first,
                last,
                None,
                Some(callback),
                0,
                0,
                WINEVENT_OUTOFCONTEXT,
            )
        };
        (!hook.is_invalid()).then_some(Self(hook))
    }
}

impl Drop for EventHook {
    fn drop(&mut self) {
        // SAFETY: This thread made the hook, because the handle cannot leave it, and ends it once.
        let _ = unsafe { UnhookWinEvent(self.0) };
    }
}

/// Waits for events until the thread is told to quit. Messages to windows are dropped, so it is for
/// a thread that has none.
pub(crate) fn receive_events() {
    let mut message = MSG::default();
    // SAFETY: `message` is a writable local for each call.
    while unsafe { GetMessageW(&raw mut message, None, 0, 0) }.0 > 0 {}
}
