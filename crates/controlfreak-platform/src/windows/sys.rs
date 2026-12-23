#![allow(unsafe_code)]

//! Calls into Windows, behind functions that are safe to call with any argument.
//!
//! Every Win32 function is `unsafe` in Rust, because the compiler cannot see what Windows does with
//! its arguments. This is where that is checked, once for each function: a caller outside this
//! module never has to promise anything. Memory that Windows reads or writes is owned here for the
//! whole call, handles that must be closed are closed on drop, and whatever belongs to one thread
//! cannot leave it.
//!
//! These functions hold no policy. Whether an action is allowed is decided by the modules that use
//! them, which forbid unsafe code.

pub(crate) mod com;
pub(crate) mod events;
pub(crate) mod input;
pub(crate) mod monitor;
pub(crate) mod mutex;
pub(crate) mod process;
pub(crate) mod session;
#[cfg(test)]
pub(crate) mod testing;
mod walk;
pub(crate) mod window;
