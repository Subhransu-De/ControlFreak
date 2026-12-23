//! The Windows session this process runs in, and the desktop that receives input.

use std::{ffi::c_void, mem::size_of};

use windows::{
    Win32::{
        Foundation::HANDLE,
        System::{
            RemoteDesktop::{
                ProcessIdToSessionId, WTS_CONNECTSTATE_CLASS, WTSFreeMemory, WTSINFOEXW,
                WTSQuerySessionInformationW, WTSSessionInfoEx,
            },
            StationsAndDesktops::{
                CloseDesktop, DESKTOP_CONTROL_FLAGS, DESKTOP_READOBJECTS,
                GetUserObjectInformationW, HDESK, OpenInputDesktop, UOI_NAME,
            },
        },
    },
    core::PWSTR,
};

/// A call that failed, and what Windows or the check on its answer said.
#[derive(Debug)]
pub(crate) struct ApiError {
    pub(crate) api: &'static str,
    pub(crate) reason: String,
}

impl ApiError {
    fn new(api: &'static str, reason: &impl ToString) -> Self {
        Self {
            api,
            reason: reason.to_string(),
        }
    }
}

/// Whether someone is connected to the session, and the flags that say whether it is locked.
#[derive(Clone, Copy, Debug)]
pub(crate) struct SessionState {
    pub(crate) connection: WTS_CONNECTSTATE_CLASS,
    pub(crate) flags: i32,
}

/// Memory that the session service allocated.
struct SessionMemory {
    start: PWSTR,
    bytes: usize,
}

impl Drop for SessionMemory {
    fn drop(&mut self) {
        // SAFETY: The service allocated it and it is freed once. Freeing null does nothing.
        unsafe { WTSFreeMemory(self.start.as_ptr().cast::<c_void>()) };
    }
}

/// The state of the session this process runs in.
pub(crate) fn current() -> Result<SessionState, ApiError> {
    const QUERY: &str = "WTSQuerySessionInformationW";
    let mut session = 0;
    // SAFETY: `session` is a writable local for this call.
    unsafe { ProcessIdToSessionId(std::process::id(), &raw mut session) }
        .map_err(|error| ApiError::new("ProcessIdToSessionId", &error))?;

    let (mut start, mut bytes) = (PWSTR::null(), 0);
    // SAFETY: Both outputs are writable locals for this call.
    unsafe {
        WTSQuerySessionInformationW(
            None,
            session,
            WTSSessionInfoEx,
            &raw mut start,
            &raw mut bytes,
        )
    }
    .map_err(|error| ApiError::new(QUERY, &error))?;
    let record = SessionMemory {
        start,
        bytes: usize::try_from(bytes).unwrap_or(0),
    };
    if record.start.is_null() || record.bytes < size_of::<WTSINFOEXW>() {
        return Err(ApiError::new(
            QUERY,
            &"returned an undersized session record",
        ));
    }
    // SAFETY: The service returned at least a whole WTSINFOEXW, as checked, and it is copied before
    // `record` frees it.
    let info = unsafe { record.start.as_ptr().cast::<WTSINFOEXW>().read_unaligned() };
    if info.Level != 1 {
        return Err(ApiError::new(
            QUERY,
            &format!("returned unsupported WTSINFOEX level {}", info.Level),
        ));
    }
    // SAFETY: Level 1, checked above, is the one that fills this member.
    let level = unsafe { info.Data.WTSInfoExLevel1 };
    Ok(SessionState {
        connection: level.SessionState,
        flags: level.SessionFlags,
    })
}

/// The name of the desktop that receives input now, such as `Default`, or `Winlogon` for the lock
/// screen.
pub(crate) fn input_desktop_name() -> Result<String, ApiError> {
    // SAFETY: Takes flags and returns a new handle, which is closed below.
    let desktop =
        unsafe { OpenInputDesktop(DESKTOP_CONTROL_FLAGS::default(), false, DESKTOP_READOBJECTS) }
            .map_err(|error| ApiError::new("OpenInputDesktop", &error))?;
    let name = desktop_name(desktop);
    // SAFETY: The handle was opened above and is closed once.
    unsafe { CloseDesktop(desktop) }.map_err(|error| ApiError::new("CloseDesktop", &error))?;
    name
}

fn desktop_name(desktop: HDESK) -> Result<String, ApiError> {
    const QUERY: &str = "GetUserObjectInformationW";
    let desktop = HANDLE(desktop.0);
    let mut required = 0;
    // SAFETY: Without a buffer the call only reports the length in bytes that it needs.
    let _ =
        unsafe { GetUserObjectInformationW(desktop, UOI_NAME, None, 0, Some(&raw mut required)) };
    let units = usize::try_from(required)
        .unwrap_or(0)
        .div_ceil(size_of::<u16>());
    if units == 0 {
        return Err(ApiError::new(QUERY, &"returned an empty desktop name"));
    }
    let mut name = vec![0_u16; units];
    // SAFETY: The buffer is writable for at least `required` bytes.
    unsafe {
        GetUserObjectInformationW(
            desktop,
            UOI_NAME,
            Some(name.as_mut_ptr().cast::<c_void>()),
            required,
            Some(&raw mut required),
        )
    }
    .map_err(|error| ApiError::new(QUERY, &error))?;
    let length = name.iter().position(|unit| *unit == 0).unwrap_or(units);
    Ok(String::from_utf16_lossy(&name[..length]))
}
