//! Child processes that inherit exactly three pipes and end with a job.

use std::{
    ffi::{OsStr, OsString, c_void},
    io,
    marker::PhantomData,
    mem::{size_of, size_of_val},
    os::windows::{
        ffi::OsStrExt,
        io::{FromRawHandle, OwnedHandle},
    },
    path::PathBuf,
    ptr,
    time::Duration,
};

use windows::{
    Win32::{
        Foundation::{
            HANDLE, HANDLE_FLAG_INHERIT, SetHandleInformation, WAIT_OBJECT_0, WAIT_TIMEOUT,
        },
        System::{
            JobObjects::{
                CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
                JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
                SetInformationJobObject, TerminateJobObject,
            },
            SystemInformation::GetSystemDirectoryW,
            Threading::{
                CREATE_NO_WINDOW, CREATE_UNICODE_ENVIRONMENT, CreateProcessW,
                DeleteProcThreadAttributeList, EXTENDED_STARTUPINFO_PRESENT, GetExitCodeProcess,
                InitializeProcThreadAttributeList, LPPROC_THREAD_ATTRIBUTE_LIST,
                PROC_THREAD_ATTRIBUTE_HANDLE_LIST, PROC_THREAD_ATTRIBUTE_JOB_LIST,
                PROCESS_INFORMATION, STARTF_USESTDHANDLES, STARTUPINFOEXW, TerminateProcess,
                UpdateProcThreadAttribute, WaitForSingleObject,
            },
        },
    },
    core::{PCWSTR, PWSTR},
};

use crate::{error::io_error, raw};

/// A pipe whose ends only this process has.
///
/// The end for the child can be inherited, but [`spawn`] hands on only the ones it is given.
pub struct PipePair {
    pub parent: OwnedHandle,
    pub child: OwnedHandle,
}

pub fn pipe(parent_writes: bool) -> io::Result<PipePair> {
    // Neither end can be inherited until the one for the child is marked.
    let (reader, writer) = io::pipe()?;
    let (parent, child): (OwnedHandle, OwnedHandle) = if parent_writes {
        (writer.into(), reader.into())
    } else {
        (reader.into(), writer.into())
    };
    // SAFETY: The handle is live, and only its inheritance flag changes.
    unsafe { SetHandleInformation(raw(&child), HANDLE_FLAG_INHERIT.0, HANDLE_FLAG_INHERIT) }
        .map_err(io_error)?;
    Ok(PipePair { parent, child })
}

/// Processes that Windows ends when the last handle to the job closes, which it also does when this
/// process is gone.
pub struct Job(OwnedHandle);

impl Job {
    pub fn new() -> io::Result<Self> {
        // SAFETY: No name and no security descriptor are given.
        let job = unsafe { CreateJobObjectW(None, PCWSTR::null()) }.map_err(io_error)?;
        // SAFETY: The handle is ours alone and is closed once, on drop.
        let job = Self(unsafe { OwnedHandle::from_raw_handle(job.0) });
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        // SAFETY: The handle is live; this class of information is the record that is passed with
        // its size.
        unsafe {
            SetInformationJobObject(
                raw(&job.0),
                JobObjectExtendedLimitInformation,
                ptr::from_ref(&limits).cast::<c_void>(),
                u32::try_from(size_of_val(&limits)).unwrap_or(0),
            )
        }
        .map_err(io_error)?;
        Ok(job)
    }

    /// Ends every process of the job.
    pub fn terminate(&self) -> io::Result<()> {
        // SAFETY: The handle is live.
        unsafe { TerminateJobObject(raw(&self.0), 1) }.map_err(io_error)
    }
}

/// A process that [`spawn`] started. Dropping it leaves the process alone.
pub struct Child {
    process: OwnedHandle,
    id: u32,
}

impl Child {
    pub const fn id(&self) -> u32 {
        self.id
    }

    /// The exit code, or `None` when the process still runs after `timeout`.
    pub fn wait(&self, timeout: Duration) -> io::Result<Option<u32>> {
        // The largest number means forever, which is never asked for here.
        let millis = u32::try_from(timeout.as_millis()).unwrap_or(u32::MAX - 1);
        let process = raw(&self.process);
        // SAFETY: The handle is live for this bounded wait.
        let outcome = unsafe { WaitForSingleObject(process, millis) };
        if outcome == WAIT_TIMEOUT {
            return Ok(None);
        }
        if outcome != WAIT_OBJECT_0 {
            return Err(io::Error::last_os_error());
        }
        let mut code = 0;
        // SAFETY: The handle is live and `code` is a writable local.
        unsafe { GetExitCodeProcess(process, &raw mut code) }.map_err(io_error)?;
        Ok(Some(code))
    }

    pub fn terminate(&self) -> io::Result<()> {
        // SAFETY: The handle is live.
        unsafe { TerminateProcess(raw(&self.process), 1) }.map_err(io_error)
    }
}

/// What a child gets besides the handles it is told about.
struct Attributes<'a> {
    /// Whole words, so the list Windows builds in it is aligned.
    list: Vec<usize>,
    values: PhantomData<&'a [HANDLE]>,
}

impl<'a> Attributes<'a> {
    fn new(count: u32) -> io::Result<Self> {
        let mut bytes = 0;
        // SAFETY: Without a list the call only reports the length it needs.
        let _ = unsafe { InitializeProcThreadAttributeList(None, count, None, &raw mut bytes) };
        let mut list = vec![0_usize; bytes.div_ceil(size_of::<usize>())];
        let start = LPPROC_THREAD_ATTRIBUTE_LIST(list.as_mut_ptr().cast::<c_void>());
        // SAFETY: The list is aligned and writable for the length that was just reported.
        unsafe { InitializeProcThreadAttributeList(Some(start), count, None, &raw mut bytes) }
            .map_err(io_error)?;
        Ok(Self {
            list,
            values: PhantomData,
        })
    }

    fn raw(&mut self) -> LPPROC_THREAD_ATTRIBUTE_LIST {
        LPPROC_THREAD_ATTRIBUTE_LIST(self.list.as_mut_ptr().cast::<c_void>())
    }

    /// Sets one of the attributes whose value is a list of handles.
    fn set(&mut self, attribute: u32, handles: &'a [HANDLE]) -> io::Result<()> {
        let attribute = usize::try_from(attribute).unwrap_or(0);
        // SAFETY: `new` initialized the list. It keeps the pointer to `handles`, which the lifetime
        // keeps alive for as long as the list.
        unsafe {
            UpdateProcThreadAttribute(
                self.raw(),
                0,
                attribute,
                Some(handles.as_ptr().cast::<c_void>()),
                size_of_val(handles),
                None,
                None,
            )
        }
        .map_err(io_error)
    }
}

impl Drop for Attributes<'_> {
    fn drop(&mut self) {
        // SAFETY: `new` initialized the list, and it is ended once.
        unsafe { DeleteProcThreadAttributeList(self.raw()) };
    }
}

fn terminated(value: &OsStr) -> Vec<u16> {
    value.encode_wide().chain([0]).collect()
}

/// Every variable as `name=value`, each terminated, and one terminator after the last.
fn environment_block(variables: &[(OsString, OsString)]) -> Vec<u16> {
    let mut block = Vec::new();
    for (name, value) in variables {
        block.extend(name.encode_wide());
        block.push(u16::from(b'='));
        block.extend(value.encode_wide());
        block.push(0);
    }
    // An empty block has two terminators too.
    if block.is_empty() {
        block.push(0);
    }
    block.push(0);
    block
}

/// Starts a process without a window. It gets these variables, and of this process's handles only
/// `streams`, as its standard input, output and error. It is in `job` from its first instruction.
pub fn spawn(
    program: &OsStr,
    command_line: &OsStr,
    variables: &[(OsString, OsString)],
    streams: [&OwnedHandle; 3],
    job: Option<&Job>,
) -> io::Result<Child> {
    let program = terminated(program);
    let mut command_line = terminated(command_line);
    let environment = environment_block(variables);
    let streams = streams.map(raw);
    let jobs: Vec<HANDLE> = job.map(|job| raw(&job.0)).into_iter().collect();

    let mut attributes = Attributes::new(if jobs.is_empty() { 1 } else { 2 })?;
    attributes.set(PROC_THREAD_ATTRIBUTE_HANDLE_LIST, &streams)?;
    if !jobs.is_empty() {
        attributes.set(PROC_THREAD_ATTRIBUTE_JOB_LIST, &jobs)?;
    }
    let mut startup = STARTUPINFOEXW {
        lpAttributeList: attributes.raw(),
        ..Default::default()
    };
    startup.StartupInfo.cb = u32::try_from(size_of::<STARTUPINFOEXW>()).unwrap_or(0);
    startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
    [
        startup.StartupInfo.hStdInput,
        startup.StartupInfo.hStdOutput,
        startup.StartupInfo.hStdError,
    ] = streams;
    let mut process = PROCESS_INFORMATION::default();
    // SAFETY: Both strings and the environment are terminated, the startup record says its own size
    // and is the extended one, as the flag says, and all of it and the attribute list live through
    // the call. `process` is a writable local.
    unsafe {
        CreateProcessW(
            PCWSTR(program.as_ptr()),
            Some(PWSTR(command_line.as_mut_ptr())),
            None,
            None,
            true,
            CREATE_NO_WINDOW | CREATE_UNICODE_ENVIRONMENT | EXTENDED_STARTUPINFO_PRESENT,
            Some(environment.as_ptr().cast::<c_void>()),
            PCWSTR::null(),
            (&raw const startup).cast(),
            &raw mut process,
        )
    }
    .map_err(io_error)?;
    // SAFETY: The call returned both handles as ours alone. The one of the first thread is not
    // needed and is closed at once.
    let (process_handle, _) = unsafe {
        (
            OwnedHandle::from_raw_handle(process.hProcess.0),
            OwnedHandle::from_raw_handle(process.hThread.0),
        )
    };
    Ok(Child {
        process: process_handle,
        id: process.dwProcessId,
    })
}

/// The directory of Windows' own programs. Asked from Windows, not read from the environment, which
/// a parent process can change.
pub fn system_directory() -> io::Result<PathBuf> {
    let mut buffer = vec![0_u16; 260];
    loop {
        // SAFETY: The buffer is writable for the length that goes with it.
        let written = unsafe { GetSystemDirectoryW(Some(&mut buffer)) };
        let written = usize::try_from(written).unwrap_or(0);
        if written == 0 {
            return Err(io::Error::last_os_error());
        }
        if written < buffer.len() {
            return String::from_utf16(&buffer[..written])
                .map(PathBuf::from)
                .map_err(|_| io::Error::other("System directory is not valid UTF-16"));
        }
        // It does not fit, and this is the length it needs, terminator included.
        if written > 32_768 {
            return Err(io::Error::other("System directory path is too long"));
        }
        buffer.resize(written + 1, 0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::System::JobObjects::QueryInformationJobObject;

    #[test]
    fn a_job_ends_its_processes_when_its_last_handle_closes() {
        let job = Job::new().unwrap();
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        // SAFETY: The handle is live; the record is writable and passed with its size.
        unsafe {
            QueryInformationJobObject(
                Some(raw(&job.0)),
                JobObjectExtendedLimitInformation,
                (&raw mut limits).cast(),
                u32::try_from(size_of_val(&limits)).unwrap(),
                None,
            )
        }
        .unwrap();
        assert_eq!(
            limits.BasicLimitInformation.LimitFlags,
            JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE
        );
    }

    #[test]
    fn an_environment_ends_with_two_terminators() {
        let variables = [
            (OsString::from("A"), OsString::from("1")),
            (OsString::from("B"), OsString::new()),
        ];
        let expected: Vec<u16> = "A=1\0B=\0\0".encode_utf16().collect();
        assert_eq!(environment_block(&variables), expected);
        assert_eq!(environment_block(&[]), [0, 0]);
    }

    #[test]
    fn a_child_runs_in_its_job_and_ends_with_it() {
        let program = system_directory().unwrap().join("cmd.exe");
        let variables: Vec<_> = std::env::vars_os().collect();
        let [input, output, error] = [pipe(true), pipe(false), pipe(false)].map(Result::unwrap);
        let job = Job::new().unwrap();
        // Waits for its standard input, which stays open here.
        let child = spawn(
            program.as_os_str(),
            OsStr::new("cmd.exe /d /q"),
            &variables,
            [&input.child, &output.child, &error.child],
            Some(&job),
        )
        .unwrap();
        assert_ne!(child.id(), 0);
        assert_eq!(child.wait(Duration::ZERO).unwrap(), None, "it still runs");
        drop(job);
        let ended = child.wait(Duration::from_secs(10)).unwrap();
        assert!(ended.is_some(), "the job took it along");
    }
}
