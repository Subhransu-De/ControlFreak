use std::{
    ffi::{OsStr, OsString},
    fs::File,
    io,
    os::windows::process::ExitStatusExt,
    path::{Path, PathBuf},
    process::ExitStatus,
    time::Duration,
};

use controlfreak_win32::child::{Child, Job, pipe, spawn, system_directory};

pub struct ManagedChild {
    process: Child,
    helper_job: Option<Job>,
    stdin: Option<File>,
    stdout: Option<File>,
    stderr: Option<File>,
    containment_reason: Option<String>,
}

impl ManagedChild {
    pub fn id(&self) -> u32 {
        self.process.id()
    }

    pub fn take_stdin(&mut self) -> Option<File> {
        self.stdin.take()
    }

    pub fn take_stdout(&mut self) -> Option<File> {
        self.stdout.take()
    }

    pub fn take_stderr(&mut self) -> Option<File> {
        self.stderr.take()
    }

    pub fn containment(&self) -> (&'static str, Option<String>) {
        if self.helper_job.is_some() {
            ("job", None)
        } else {
            (
                "unavailable",
                self.containment_reason
                    .clone()
                    .or_else(|| Some("helper job assignment was unavailable".to_owned())),
            )
        }
    }

    pub fn try_wait(&self) -> io::Result<Option<ExitStatus>> {
        self.wait_exit_within(Duration::ZERO)
    }

    pub fn wait_exit_within(&self, timeout: Duration) -> io::Result<Option<ExitStatus>> {
        let code = self.process.wait(timeout)?;
        Ok(code.map(ExitStatus::from_raw))
    }

    pub fn terminate(&self) -> io::Result<()> {
        // A job also ends whatever the helper started.
        match &self.helper_job {
            Some(job) => job.terminate(),
            None => self.process.terminate(),
        }
    }
}

pub(super) fn system_cmd_exe() -> io::Result<PathBuf> {
    let path = system_directory()?.join("cmd.exe");
    if path.is_file() {
        Ok(path)
    } else {
        Err(io::Error::new(
            io::ErrorKind::NotFound,
            "Windows system cmd.exe was not found",
        ))
    }
}

pub(super) fn spawn_managed_child(
    program: &Path,
    arguments: &[OsString],
) -> io::Result<ManagedChild> {
    let command_line = build_command_line(program.as_os_str(), arguments);
    spawn_managed_command_line(program, &command_line, false)
}

pub(super) fn spawn_contained_child(
    program: &Path,
    arguments: &[OsString],
) -> io::Result<ManagedChild> {
    let command_line = build_command_line(program.as_os_str(), arguments);
    spawn_managed_command_line(program, &command_line, true)
}

pub(super) fn spawn_managed_command_line(
    program: &Path,
    command_line: &OsStr,
    require_job: bool,
) -> io::Result<ManagedChild> {
    let pipes = [pipe(true)?, pipe(false)?, pipe(false)?];
    let variables = normalized_environment(std::env::vars_os());
    let start = |job: Option<&Job>| {
        let streams = pipes.each_ref().map(|pipe| &pipe.child);
        spawn(program.as_os_str(), command_line, &variables, streams, job)
    };

    let job = match Job::new() {
        Ok(job) => Some(job),
        Err(error) if require_job => return Err(error),
        Err(_) => None,
    };
    let (process, containment_reason) = match &job {
        Some(job) => match start(Some(job)) {
            Ok(process) => (process, None),
            Err(error) if require_job => return Err(error),
            Err(error) => (
                start(None)?,
                Some(format!(
                    "creation-time helper job assignment failed; cooperative cleanup only: {error}"
                )),
            ),
        },
        None => (
            start(None)?,
            Some("the per-helper Windows job object could not be created".to_owned()),
        ),
    };
    let contained = containment_reason.is_none();
    // The helper has its own ends now, so these copies go.
    let [stdin, stdout, stderr] = pipes.map(|pipe| Some(File::from(pipe.parent)));
    Ok(ManagedChild {
        process,
        helper_job: job.filter(|_| contained),
        stdin,
        stdout,
        stderr,
        containment_reason,
    })
}

fn normalized_environment(
    variables: impl IntoIterator<Item = (OsString, OsString)>,
) -> Vec<(OsString, OsString)> {
    let mut variables: Vec<_> = variables.into_iter().collect();
    if !variables
        .iter()
        .any(|(key, _)| key.to_string_lossy().eq_ignore_ascii_case("windir"))
    {
        let system_root = variables
            .iter()
            .find(|(key, _)| key.to_string_lossy().eq_ignore_ascii_case("SystemRoot"))
            .map_or_else(|| OsString::from(r"C:\Windows"), |(_, value)| value.clone());
        variables.push((OsString::from("windir"), system_root));
    }
    variables.sort_by_cached_key(|(key, _)| key.to_string_lossy().to_ascii_lowercase());
    variables
}

fn build_command_line(program: &OsStr, arguments: &[OsString]) -> OsString {
    let mut command = quote_argument(program);
    for argument in arguments {
        command.push(" ");
        command.push(quote_argument(argument));
    }
    command
}

fn quote_argument(argument: &OsStr) -> OsString {
    let text = argument.to_string_lossy();
    if !text.is_empty()
        && !text
            .chars()
            .any(|character| character.is_whitespace() || character == '"')
    {
        return argument.to_os_string();
    }
    let mut quoted = String::from("\"");
    let mut backslashes = 0_usize;
    for character in text.chars() {
        if character == '\\' {
            backslashes += 1;
        } else if character == '"' {
            quoted.push_str(&"\\".repeat(backslashes * 2 + 1));
            quoted.push('"');
            backslashes = 0;
        } else {
            quoted.push_str(&"\\".repeat(backslashes));
            backslashes = 0;
            quoted.push(character);
        }
    }
    quoted.push_str(&"\\".repeat(backslashes * 2));
    quoted.push('"');
    OsString::from(quoted)
}

#[cfg(test)]
mod tests {
    use std::{
        ffi::OsString,
        fs::File,
        io::Read,
        path::PathBuf,
        sync::mpsc,
        thread,
        time::{Duration, Instant},
    };

    use super::{normalized_environment, pipe, spawn_managed_child};

    #[test]
    fn helper_inherits_only_its_declared_standard_streams() {
        let extra_pipe = pipe(false).unwrap();
        let powershell = PathBuf::from(
            std::env::var_os("SystemRoot").unwrap_or_else(|| OsString::from(r"C:\Windows")),
        )
        .join("System32")
        .join("WindowsPowerShell")
        .join("v1.0")
        .join("powershell.exe");
        let child = spawn_managed_child(
            &powershell,
            &[
                OsString::from("-NoProfile"),
                OsString::from("-NonInteractive"),
                OsString::from("-Command"),
                OsString::from("Start-Sleep -Seconds 5"),
            ],
        )
        .unwrap();
        assert!(child.try_wait().unwrap().is_none());

        drop(extra_pipe.child);
        let (eof_tx, eof_rx) = mpsc::sync_channel(1);
        let reader = thread::spawn(move || {
            let mut pipe = File::from(extra_pipe.parent);
            let mut output = Vec::new();
            let _ = eof_tx.send(pipe.read_to_end(&mut output));
        });
        let eof_before_child_exit = eof_rx.recv_timeout(Duration::from_secs(1));

        let _ = child.terminate();
        let deadline = Instant::now() + Duration::from_secs(3);
        while child.try_wait().ok().flatten().is_none() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(20));
        }
        let reader_deadline = Instant::now() + Duration::from_secs(1);
        while !reader.is_finished() && Instant::now() < reader_deadline {
            thread::sleep(Duration::from_millis(20));
        }
        if reader.is_finished() {
            let _ = reader.join();
        }

        assert!(matches!(eof_before_child_exit, Ok(Ok(0))));
    }

    #[test]
    fn helper_environment_restores_windir_from_system_root() {
        let variables = normalized_environment([
            (OsString::from("TEMP"), OsString::from(r"C:\Temp")),
            (OsString::from("SYSTEMROOT"), OsString::from(r"D:\Windows")),
        ]);

        assert!(variables.iter().any(|(key, value)| {
            key.to_string_lossy().eq_ignore_ascii_case("windir")
                && value == &OsString::from(r"D:\Windows")
        }));
    }

    #[test]
    fn helper_environment_preserves_an_existing_windir() {
        let variables = normalized_environment([
            (OsString::from("SystemRoot"), OsString::from(r"C:\Windows")),
            (OsString::from("WINDIR"), OsString::from(r"E:\Existing")),
        ]);
        let windir: Vec<_> = variables
            .iter()
            .filter(|(key, _)| key.to_string_lossy().eq_ignore_ascii_case("windir"))
            .collect();

        assert_eq!(windir.len(), 1);
        assert_eq!(windir[0].1, OsString::from(r"E:\Existing"));
    }
}
