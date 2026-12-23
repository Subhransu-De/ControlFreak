//! What went wrong in Windows, and in which call.

use std::{fmt, io};

/// A call that failed, and what Windows or the check on its answer said.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CallError {
    pub call: &'static str,
    pub reason: String,
}

impl CallError {
    pub(crate) fn new(call: &'static str, reason: &impl ToString) -> Self {
        Self {
            call,
            reason: reason.to_string(),
        }
    }

    /// The failure this thread's last call left behind.
    pub(crate) fn last(call: &'static str) -> Self {
        Self::new(call, &windows::core::Error::from_thread())
    }
}

impl fmt::Display for CallError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{} failed: {}", self.call, self.reason)
    }
}

impl std::error::Error for CallError {}

impl From<CallError> for io::Error {
    fn from(error: CallError) -> Self {
        Self::other(error)
    }
}

/// Names the call that a Windows error came from.
pub(crate) trait Named<T> {
    fn named(self, call: &'static str) -> Result<T, CallError>;
}

impl<T> Named<T> for windows::core::Result<T> {
    fn named(self, call: &'static str) -> Result<T, CallError> {
        self.map_err(|error| CallError::new(call, &error))
    }
}

/// A Windows error with its number, for functions that work with files and processes.
#[allow(clippy::needless_pass_by_value)]
pub(crate) fn io_error(error: windows::core::Error) -> io::Error {
    io::Error::from_raw_os_error(error.code().0)
}
