//! A mutex that other processes can see.

use std::{
    marker::PhantomData,
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
};

use windows::{
    Win32::{
        Foundation::{HANDLE, WAIT_ABANDONED, WAIT_OBJECT_0},
        System::Threading::{CreateMutexW, ReleaseMutex, WaitForSingleObject},
    },
    core::{Error, HSTRING},
};

/// A named Windows mutex. Windows gives it to a thread, and only that thread can give it back, so
/// it cannot leave the thread that opened it.
pub(crate) struct NamedMutex {
    handle: OwnedHandle,
    thread: PhantomData<*const ()>,
}

impl NamedMutex {
    /// Opens the mutex, or makes it if no process has yet, without taking it.
    pub(crate) fn open(name: &str) -> Result<Self, Error> {
        // SAFETY: The name is terminated and lives through the call.
        let handle = unsafe { CreateMutexW(None, false, &HSTRING::from(name)) }?;
        Ok(Self {
            // SAFETY: The handle is ours alone and is closed once, on drop.
            handle: unsafe { OwnedHandle::from_raw_handle(handle.0) },
            thread: PhantomData,
        })
    }

    fn raw(&self) -> HANDLE {
        HANDLE(self.handle.as_raw_handle())
    }

    /// Takes the mutex if no other thread has it, including one whose owner ended without giving it
    /// back. Never waits. A thread that takes it twice has to give it back twice.
    pub(crate) fn try_lock(&self) -> bool {
        // SAFETY: The handle is live.
        let outcome = unsafe { WaitForSingleObject(self.raw(), 0) };
        outcome == WAIT_OBJECT_0 || outcome == WAIT_ABANDONED
    }

    /// Gives the mutex back. Does nothing when this thread does not have it.
    pub(crate) fn unlock(&self) {
        // SAFETY: The handle is live, and Windows refuses a thread that does not own the mutex.
        let _ = unsafe { ReleaseMutex(self.raw()) };
    }
}

#[cfg(test)]
mod tests {
    use super::NamedMutex;

    #[test]
    fn only_one_thread_has_it_and_the_next_gets_it_when_the_first_ends() {
        let name = format!("Local\\ControlFreakMutexTest{}", std::process::id());
        let mine = NamedMutex::open(&name).unwrap();
        assert!(mine.try_lock());
        let try_elsewhere = || {
            let name = name.clone();
            // Ends without giving it back.
            std::thread::spawn(move || NamedMutex::open(&name).unwrap().try_lock())
                .join()
                .unwrap()
        };
        assert!(!try_elsewhere(), "this thread has it");
        mine.unlock();
        assert!(try_elsewhere());
        assert!(mine.try_lock(), "a thread that ended does not keep it");
        mine.unlock();
        mine.unlock();
    }
}
