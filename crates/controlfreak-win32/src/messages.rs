//! The messages that wait for a thread.

use windows::{
    Win32::{
        Foundation::{LPARAM, WAIT_FAILED, WAIT_TIMEOUT, WPARAM},
        System::Threading::GetCurrentThreadId,
        UI::WindowsAndMessaging::{
            DispatchMessageW, MSG, MWMO_INPUTAVAILABLE, MsgWaitForMultipleObjectsEx, PM_REMOVE,
            PeekMessageW, PostThreadMessageW, QS_ALLINPUT, TranslateMessage, WM_APP, WM_QUIT,
        },
    },
    core::Error,
};

/// A message that Windows gave this thread. Only Windows makes one, so what it carries is real.
pub struct Message(MSG);

impl Message {
    /// For a message that `GetMessageW` filled in.
    #[cfg(any(test, feature = "testing"))]
    pub(crate) const fn from_windows(message: MSG) -> Self {
        Self(message)
    }

    /// The next message that waits, or `None`. Answers calls from other threads and from hooks
    /// first, which are not messages of their own.
    pub fn waiting() -> Option<Self> {
        Self::waiting_from(0, 0)
    }

    /// The next message that waits with a number from `first` to `last`, or `None`. A request to
    /// quit comes whatever the numbers.
    pub(crate) fn waiting_from(first: u32, last: u32) -> Option<Self> {
        let mut message = MSG::default();
        // SAFETY: `message` is a writable local for this call.
        unsafe { PeekMessageW(&raw mut message, None, first, last, PM_REMOVE) }
            .as_bool()
            .then_some(Self(message))
    }

    /// Whether it asks the thread to end.
    pub const fn is_quit(&self) -> bool {
        self.0.message == WM_QUIT
    }

    /// Hands it to the window it is for.
    pub fn dispatch(&self) {
        // SAFETY: Windows filled the message in, for this thread.
        unsafe { DispatchMessageW(&raw const self.0) };
    }

    /// Makes the character message that goes with a key.
    pub fn translate(&self) {
        // SAFETY: Windows filled the message in, for this thread.
        let _ = unsafe { TranslateMessage(&raw const self.0) };
    }
}

/// Answers everything that waits for this thread. `false` when one of the messages asks it to end.
pub fn answer_waiting() -> bool {
    while let Some(message) = Message::waiting() {
        if message.is_quit() {
            return false;
        }
        message.translate();
        message.dispatch();
    }
    true
}

/// Waits until something waits for this thread, at most `timeout_ms`. `false` when the time is up.
/// Messages that were seen and left count too.
pub fn wait(timeout_ms: u32) -> Result<bool, Error> {
    // SAFETY: No handles are given; the call only waits for this thread's messages.
    let result =
        unsafe { MsgWaitForMultipleObjectsEx(None, timeout_ms, QS_ALLINPUT, MWMO_INPUTAVAILABLE) };
    if result == WAIT_FAILED {
        return Err(Error::from_thread());
    }
    Ok(result != WAIT_TIMEOUT)
}

/// The number of this thread, for [`wake`].
pub fn this_thread() -> u32 {
    // SAFETY: Takes no arguments.
    unsafe { GetCurrentThreadId() }
}

/// Ends the [`wait`] of a thread. Does nothing when the thread is gone or never had messages.
pub fn wake(thread: u32) {
    // SAFETY: Posts a message without memory to a thread that is looked up.
    let _ = unsafe { PostThreadMessageW(thread, WM_APP, WPARAM(0), LPARAM(0)) };
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};
    use windows::Win32::UI::WindowsAndMessaging::PM_NOREMOVE;

    #[test]
    fn a_wait_ends_with_its_time_or_with_a_message_even_one_already_seen() {
        assert!(answer_waiting(), "makes the queue of this thread");
        let started = Instant::now();
        assert!(!wait(60).unwrap());
        assert!(started.elapsed() >= Duration::from_millis(40));

        wake(this_thread());
        // Looking at it without taking it marks it as seen, which a plain wait sleeps through.
        let mut seen = MSG::default();
        // SAFETY: `seen` is a writable local for this call.
        assert!(unsafe { PeekMessageW(&raw mut seen, None, 0, 0, PM_NOREMOVE) }.as_bool());
        let started = Instant::now();
        assert!(wait(5_000).unwrap());
        assert!(started.elapsed() < Duration::from_secs(1));
        assert!(answer_waiting());
        assert!(Message::waiting().is_none());
    }

    #[test]
    fn a_thread_that_does_not_exist_is_not_woken() {
        wake(0);
        wake(u32::MAX);
    }
}
