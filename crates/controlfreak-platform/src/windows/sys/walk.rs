//! Passes a closure through Windows' functions that call back for every item of a list.

use std::{
    any::Any,
    ffi::c_void,
    panic::{AssertUnwindSafe, catch_unwind, resume_unwind},
};

use windows::{Win32::Foundation::LPARAM, core::BOOL};

pub(super) struct Walk<F> {
    visit: F,
    panic: Option<Box<dyn Any + Send>>,
}

impl<F> Walk<F> {
    pub(super) fn new(visit: F) -> Self {
        Self { visit, panic: None }
    }

    /// The number to give Windows, which hands it back with every item.
    pub(super) fn pointer(&mut self) -> LPARAM {
        LPARAM((&raw mut *self).cast::<c_void>() as isize)
    }

    /// Visits one item. The answer is whether to go on, which a panic is not.
    ///
    /// # Safety
    ///
    /// `data` is from [`Self::pointer`] of a walk with the same `F`, which still exists and which
    /// nothing else uses during the call.
    pub(super) unsafe fn step<T>(data: LPARAM, item: T) -> BOOL
    where
        F: FnMut(T) -> bool,
    {
        // SAFETY: As the caller promises.
        let walk = unsafe { &mut *(data.0 as *mut Self) };
        match catch_unwind(AssertUnwindSafe(|| (walk.visit)(item))) {
            Ok(more) => BOOL::from(more),
            Err(panic) => {
                walk.panic = Some(panic);
                BOOL(0)
            }
        }
    }

    /// Goes on with a panic that ended the walk, now that Windows is out of the way.
    pub(super) fn finish(self) {
        if let Some(panic) = self.panic {
            resume_unwind(panic);
        }
    }
}
