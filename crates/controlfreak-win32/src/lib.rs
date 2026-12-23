//! The calls into Windows that `ControlFreak` makes, behind functions that are safe to call with any
//! argument.
//!
//! Every Win32 function is `unsafe` in Rust, because the compiler cannot see what Windows does with
//! its arguments. This crate is where that is checked, once for each function: no caller ever has
//! to promise anything. Memory that Windows reads or writes is owned here for the whole call,
//! handles that must be closed are closed on drop, and whatever belongs to one thread cannot leave
//! it. Every other crate of the workspace forbids unsafe code.
//!
//! These functions hold no policy. Whether an action is allowed is decided where they are used.
#![cfg(target_os = "windows")]

use std::os::windows::io::{AsRawHandle, OwnedHandle};

use windows::Win32::Foundation::HANDLE;

pub mod child;
pub mod com;
pub mod drawing;
mod error;
pub mod events;
pub mod gdi;
pub mod hook;
pub mod input;
pub mod messages;
pub mod monitor;
pub mod mutex;
pub mod own_window;
pub mod process;
pub mod resources;
pub mod restart;
pub mod session;
pub mod settings;
#[cfg(any(test, feature = "testing"))]
pub mod testing;
pub mod uia;
mod walk;
pub mod window;

pub use error::CallError;

fn raw(handle: &OwnedHandle) -> HANDLE {
    HANDLE(handle.as_raw_handle())
}
