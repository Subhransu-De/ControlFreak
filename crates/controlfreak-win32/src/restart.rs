//! Which processes use a file, as the Restart Manager sees it. Nothing is stopped or restarted.

use std::{io, os::windows::ffi::OsStrExt, path::PathBuf};

use windows::{
    Win32::{
        Foundation::{ERROR_MORE_DATA, ERROR_SUCCESS},
        System::RestartManager::{
            CCH_RM_SESSION_KEY, RM_PROCESS_INFO, RmEndSession, RmGetList, RmRegisterResources,
            RmStartSession,
        },
    },
    core::{PCWSTR, PWSTR},
};

struct Session(u32);

impl Drop for Session {
    fn drop(&mut self) {
        // SAFETY: This session was started and is ended once.
        let _ = unsafe { RmEndSession(self.0) };
    }
}

/// More processes than this are an error, not a list to read.
const MOST_PROCESSES: u32 = 4096;

/// The processes that use one of `files`.
pub fn processes_using(files: &[PathBuf]) -> io::Result<Vec<RM_PROCESS_INFO>> {
    let paths = files
        .iter()
        .map(|path| {
            let path = std::path::absolute(path)?;
            let mut wide: Vec<u16> = path.as_os_str().encode_wide().collect();
            if wide.contains(&0) {
                return Err(io::Error::other("Invalid resource path"));
            }
            wide.push(0);
            Ok(wide)
        })
        .collect::<io::Result<Vec<_>>>()?;
    let pointers: Vec<PCWSTR> = paths.iter().map(|path| PCWSTR(path.as_ptr())).collect();

    let mut session = 0;
    let mut key = [0_u16; CCH_RM_SESSION_KEY as usize + 1];
    // SAFETY: Both outputs are writable locals, and the key has the length the call asks for.
    unsafe { RmStartSession(&raw mut session, None, PWSTR(key.as_mut_ptr())) }.ok()?;
    let session = Session(session);
    // SAFETY: Every path is terminated, and the paths and the list live through the call.
    unsafe { RmRegisterResources(session.0, Some(&pointers), None, None) }.ok()?;

    let mut entries = Vec::<RM_PROCESS_INFO>::new();
    for _ in 0..4 {
        let (mut needed, mut reasons) = (0, 0);
        let mut count = u32::try_from(entries.len()).map_err(io::Error::other)?;
        let buffer = if entries.is_empty() {
            None
        } else {
            Some(entries.as_mut_ptr())
        };
        // SAFETY: The buffer is writable for `count` entries, or there is none and the call only
        // reports how many it needs. The other outputs are writable locals.
        let result = unsafe {
            RmGetList(
                session.0,
                &raw mut needed,
                &raw mut count,
                buffer,
                &raw mut reasons,
            )
        };
        if result == ERROR_SUCCESS {
            let count = usize::try_from(count).map_err(io::Error::other)?;
            if count > entries.len() {
                return Err(io::Error::other("Invalid process count"));
            }
            entries.truncate(count);
            return Ok(entries);
        }
        if result != ERROR_MORE_DATA {
            result.ok()?;
        }
        if needed == 0 || needed > MOST_PROCESSES {
            return Err(io::Error::other("Invalid blocker list size"));
        }
        let needed = usize::try_from(needed).map_err(io::Error::other)?;
        entries.resize(needed, RM_PROCESS_INFO::default());
    }
    Err(io::Error::other(
        "Process list changed repeatedly; retry inspection",
    ))
}
