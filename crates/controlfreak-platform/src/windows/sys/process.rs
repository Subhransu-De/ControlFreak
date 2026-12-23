//! What Windows says about other processes and about the rights a process runs with.

use std::{
    ffi::c_void,
    mem::size_of,
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
};

use windows::{
    Win32::{
        Foundation::{FILETIME, HANDLE},
        Security::{
            GetSidSubAuthority, GetSidSubAuthorityCount, GetTokenInformation, TOKEN_ELEVATION,
            TOKEN_MANDATORY_LABEL, TOKEN_QUERY, TokenElevation, TokenIntegrityLevel,
        },
        System::{
            SystemInformation::GetSystemWindowsDirectoryW,
            Threading::{
                GetCurrentProcess, GetProcessTimes, OpenProcess, OpenProcessToken,
                PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
            },
        },
    },
    core::{Error, PWSTR},
};

fn raw(handle: &OwnedHandle) -> HANDLE {
    HANDLE(handle.as_raw_handle())
}

/// Another process, opened only to ask about it.
pub(crate) struct Process(OwnedHandle);

/// When a process started and ended. The end is zero while it runs.
pub(crate) struct ProcessTimes {
    pub(crate) created: FILETIME,
    pub(crate) exited: FILETIME,
}

impl Process {
    pub(crate) fn open(id: u32) -> Result<Self, Error> {
        // SAFETY: Takes numbers and returns a new handle.
        let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, id) }?;
        // SAFETY: The handle is ours alone and is closed once, on drop.
        Ok(Self(unsafe { OwnedHandle::from_raw_handle(handle.0) }))
    }

    pub(crate) fn times(&self) -> Result<ProcessTimes, Error> {
        let (mut created, mut exited) = (FILETIME::default(), FILETIME::default());
        let (mut kernel, mut user) = (FILETIME::default(), FILETIME::default());
        // SAFETY: The handle is live and all four outputs are writable locals for this call.
        unsafe {
            GetProcessTimes(
                raw(&self.0),
                &raw mut created,
                &raw mut exited,
                &raw mut kernel,
                &raw mut user,
            )
        }?;
        Ok(ProcessTimes { created, exited })
    }

    /// The path of the executable, or `None` when Windows does not say or it is very long.
    pub(crate) fn image_path(&self) -> Option<String> {
        let mut buffer = [0_u16; 1024];
        let mut length = u32::try_from(buffer.len()).ok()?;
        // SAFETY: The buffer is writable for `length` units, and `length` is set to the number
        // written, without the terminator.
        unsafe {
            QueryFullProcessImageNameW(
                raw(&self.0),
                PROCESS_NAME_WIN32,
                PWSTR(buffer.as_mut_ptr()),
                &raw mut length,
            )
        }
        .ok()?;
        let path = buffer.get(..usize::try_from(length).ok()?)?;
        Some(String::from_utf16_lossy(path))
    }

    pub(crate) fn token(&self) -> Result<Token, String> {
        Token::open(raw(&self.0))
    }
}

/// The rights a process runs with.
pub(crate) struct Token(OwnedHandle);

impl Token {
    fn open(process: HANDLE) -> Result<Self, String> {
        let mut token = HANDLE::default();
        // SAFETY: `token` is a writable local for this call.
        unsafe { OpenProcessToken(process, TOKEN_QUERY, &raw mut token) }
            .map_err(|error| format!("OpenProcessToken failed: {error}"))?;
        // SAFETY: The handle is ours alone and is closed once, on drop.
        Ok(Self(unsafe { OwnedHandle::from_raw_handle(token.0) }))
    }

    /// The rights of this process.
    pub(crate) fn current() -> Result<Self, String> {
        // SAFETY: Returns a constant that stands for this process and is never closed.
        Self::open(unsafe { GetCurrentProcess() })
    }

    pub(crate) fn is_elevated(&self) -> Result<bool, String> {
        let mut elevation = TOKEN_ELEVATION::default();
        let mut returned = 0;
        // SAFETY: This class of information is a TOKEN_ELEVATION; the output is a writable one, and
        // the length is its size.
        unsafe {
            GetTokenInformation(
                raw(&self.0),
                TokenElevation,
                Some((&raw mut elevation).cast::<c_void>()),
                u32::try_from(size_of::<TOKEN_ELEVATION>()).unwrap_or(0),
                &raw mut returned,
            )
        }
        .map_err(|error| format!("TokenElevation query failed: {error}"))?;
        if usize::try_from(returned).unwrap_or(0) < size_of::<TOKEN_ELEVATION>() {
            return Err("TokenElevation returned a truncated record".to_owned());
        }
        Ok(elevation.TokenIsElevated != 0)
    }

    /// The last part of the security identifier that names the integrity level.
    pub(crate) fn integrity_rid(&self) -> Result<u32, String> {
        let mut required = 0;
        // SAFETY: Without a buffer the call only reports the length it needs.
        let first = unsafe {
            GetTokenInformation(
                raw(&self.0),
                TokenIntegrityLevel,
                None,
                0,
                &raw mut required,
            )
        };
        if required == 0 {
            return Err(format!(
                "TokenIntegrityLevel size query failed without a required size: {:?}",
                first.err()
            ));
        }
        // Whole words, so the record at the start is aligned.
        let bytes = usize::try_from(required).map_err(|error| error.to_string())?;
        let mut buffer = vec![0_usize; bytes.div_ceil(size_of::<usize>())];
        let mut returned = 0;
        // SAFETY: The buffer is writable for at least `required` bytes.
        unsafe {
            GetTokenInformation(
                raw(&self.0),
                TokenIntegrityLevel,
                Some(buffer.as_mut_ptr().cast::<c_void>()),
                required,
                &raw mut returned,
            )
        }
        .map_err(|error| format!("TokenIntegrityLevel query failed: {error}"))?;
        if usize::try_from(returned).unwrap_or(0) < size_of::<TOKEN_MANDATORY_LABEL>() {
            return Err("TokenIntegrityLevel returned a truncated record".to_owned());
        }
        // SAFETY: The buffer is aligned and starts with a whole TOKEN_MANDATORY_LABEL, as checked.
        let label = unsafe { &*buffer.as_ptr().cast::<TOKEN_MANDATORY_LABEL>() };
        let sid = label.Label.Sid;
        // SAFETY: The identifier lies in the live buffer; the result points into it or is null.
        let count = unsafe { GetSidSubAuthorityCount(sid).as_ref() }
            .copied()
            .ok_or_else(|| "integrity SID has no sub-authority count".to_owned())?;
        if count == 0 {
            return Err("integrity SID has no sub-authorities".to_owned());
        }
        // SAFETY: As above, and the index is below the count that was just read.
        unsafe { GetSidSubAuthority(sid, u32::from(count - 1)).as_ref() }
            .copied()
            .ok_or_else(|| "integrity SID has no terminal RID".to_owned())
    }
}

/// The directory Windows is installed in. Asked from Windows, because a parent process can change
/// the environment variable that also names it.
pub(crate) fn windows_directory() -> Option<String> {
    let mut buffer = [0_u16; 512];
    // SAFETY: The buffer is writable for the length that goes with it.
    let length = unsafe { GetSystemWindowsDirectoryW(Some(&mut buffer)) };
    let length = usize::try_from(length).ok().filter(|length| *length > 0)?;
    // A longer path returns the length it needs, terminator included, and writes nothing.
    (length < buffer.len()).then(|| String::from_utf16_lossy(&buffer[..length]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn this_process_can_be_asked_about() {
        let process = Process::open(std::process::id()).unwrap();
        let times = process.times().unwrap();
        assert_ne!(times.created, FILETIME::default());
        assert_eq!(times.exited, FILETIME::default(), "it still runs");
        let path = process.image_path().unwrap();
        assert!(path.to_ascii_lowercase().ends_with(".exe"), "{path}");

        let (opened, current) = (process.token().unwrap(), Token::current().unwrap());
        assert_eq!(opened.integrity_rid(), current.integrity_rid());
        assert_eq!(opened.is_elevated(), current.is_elevated());
        assert!(opened.integrity_rid().unwrap() > 0);
    }

    #[test]
    fn a_process_that_does_not_exist_is_an_error() {
        // Process IDs are multiples of four.
        assert!(Process::open(3).is_err());
        assert!(Process::open(0).is_err());
    }

    #[test]
    fn the_windows_directory_is_a_full_path() {
        let directory = windows_directory().unwrap();
        assert!(directory.contains(":\\"), "{directory}");
        assert!(!directory.contains('\0'));
    }
}
