//! Read-only Restart Manager and process-tree queries for installer diagnostics.
//! Never stops processes or reads process memory/command lines.
use std::{
    collections::{HashMap, HashSet},
    ffi::OsStr,
    io,
    path::PathBuf,
};

use controlfreak_win32::{
    process::{Process, snapshot},
    resources::VersionInfo,
    restart::processes_using,
};
use windows::Win32::{Foundation::FILETIME, System::RestartManager::RM_PROCESS_INFO};

const MAX_ANCESTOR_DEPTH: usize = 12;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessAncestor {
    pub pid: u32,
    pub exe_name: String,
    pub friendly_name: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstallerBlocker {
    pub pid: u32,
    pub name: String,
    pub identity_verified: bool,
    pub ancestors: Vec<ProcessAncestor>,
}

#[derive(Debug, Clone)]
struct SnapshotEntry {
    parent_pid: u32,
    exe_name: String,
}

#[derive(Debug, Clone, Default)]
struct ProcessMetadata {
    creation_time: Option<u64>,
    friendly_name: Option<String>,
}

/// List processes using exactly the registered files. An empty list is not proof
/// of writability: permissions and undetectable locks can still prevent an update.
pub fn installer_blockers(files: &[PathBuf]) -> io::Result<Vec<InstallerBlocker>> {
    if files.is_empty() {
        return Ok(Vec::new());
    }
    if files.len() > 16 {
        return Err(io::Error::other("Too many installer resources"));
    }
    let entries = processes_using(files)?;
    let snapshot = process_snapshot().unwrap_or_default();
    let mut known = HashMap::new();
    Ok(describe_with_snapshot(&entries, &snapshot, |pid| {
        known
            .entry(pid)
            .or_insert_with(|| query_process_metadata(pid))
            .clone()
    }))
}

fn describe_with_snapshot(
    entries: &[RM_PROCESS_INFO],
    snapshot: &HashMap<u32, SnapshotEntry>,
    mut metadata_for: impl FnMut(u32) -> ProcessMetadata,
) -> Vec<InstallerBlocker> {
    let mut blockers: Vec<_> = entries
        .iter()
        .filter_map(|entry| {
            let pid = entry.Process.dwProcessId;
            let name = sanitize(&utf16_nul(&entry.strAppName));
            // Verify the live snapshot process still matches Restart Manager's process instance.
            // If both creation times are known and differ, the original locker exited and the PID
            // was reused by an unrelated process — omit it so users are never told to end it.
            let rm_start = filetime_to_u64(entry.Process.ProcessStartTime);
            let live_start = metadata_for(pid).creation_time;
            let (identity_verified, ancestors) = match (rm_start, live_start) {
                (Some(expected), Some(actual)) if expected == actual => (
                    true,
                    walk_ancestors(pid, expected, snapshot, &mut metadata_for),
                ),
                (Some(_), Some(_)) => return None,
                _ => (false, Vec::new()),
            };
            Some(InstallerBlocker {
                pid,
                name: if name.is_empty() {
                    "Unknown process".into()
                } else {
                    name
                },
                identity_verified,
                ancestors,
            })
        })
        .collect();
    blockers.sort_by_key(|blocker| blocker.pid);
    blockers.dedup_by_key(|blocker| blocker.pid);
    blockers
}

fn walk_ancestors(
    pid: u32,
    start_time: u64,
    snapshot: &HashMap<u32, SnapshotEntry>,
    metadata_for: &mut impl FnMut(u32) -> ProcessMetadata,
) -> Vec<ProcessAncestor> {
    let mut ancestors = Vec::new();
    let mut visited = HashSet::from([pid]);
    let mut current_pid = pid;
    let mut current_start = start_time;

    for _ in 0..MAX_ANCESTOR_DEPTH {
        let Some(current) = snapshot.get(&current_pid) else {
            break;
        };
        let parent_pid = current.parent_pid;
        if parent_pid == 0 || parent_pid == 4 || !visited.insert(parent_pid) {
            break;
        }
        let Some(parent) = snapshot.get(&parent_pid) else {
            break;
        };
        if is_system_root(&parent.exe_name) {
            break;
        }
        let meta = metadata_for(parent_pid);
        // Guard against Windows PID reuse: stop whenever a parent's creation time cannot be
        // verified or is newer than its child.
        let Some(parent_created) = meta.creation_time else {
            break;
        };
        if parent_created > current_start {
            break;
        }
        ancestors.push(ProcessAncestor {
            pid: parent_pid,
            exe_name: parent.exe_name.clone(),
            friendly_name: meta.friendly_name,
        });
        current_pid = parent_pid;
        current_start = parent_created;
    }

    ancestors
}

fn is_system_root(exe_name: &str) -> bool {
    matches!(
        exe_name.to_ascii_lowercase().as_str(),
        "explorer.exe"
            | "services.exe"
            | "svchost.exe"
            | "wininit.exe"
            | "winlogon.exe"
            | "csrss.exe"
            | "smss.exe"
            | "lsass.exe"
            | "sihost.exe"
            | "userinit.exe"
            | "taskhostw.exe"
            | "runtimebroker.exe"
            | "dwm.exe"
            | "powertoys.exe"
            | "powertoys.powerlauncher.exe"
            | "powertoys.cmdpalui.exe"
            | "flow.launcher.exe"
            | "raycast.exe"
            | "wox.exe"
            | "keypirinha.exe"
            | "launchy.exe"
    )
}

fn process_snapshot() -> io::Result<HashMap<u32, SnapshotEntry>> {
    Ok(snapshot()?
        .iter()
        .filter_map(|entry| {
            let exe_name = sanitize(&utf16_nul(&entry.szExeFile));
            (!exe_name.is_empty()).then_some((
                entry.th32ProcessID,
                SnapshotEntry {
                    parent_pid: entry.th32ParentProcessID,
                    exe_name,
                },
            ))
        })
        .collect())
}

fn query_process_metadata(pid: u32) -> ProcessMetadata {
    let Ok(process) = Process::open(pid) else {
        return ProcessMetadata::default();
    };
    ProcessMetadata {
        creation_time: process
            .times()
            .ok()
            .and_then(|times| filetime_to_u64(times.created)),
        friendly_name: process
            .image_path()
            .and_then(|path| read_friendly_name(OsStr::new(&path))),
    }
}

fn read_friendly_name(path: &OsStr) -> Option<String> {
    let version = VersionInfo::read(path).ok()?;
    ["FileDescription", "ProductName"]
        .into_iter()
        .filter_map(|field| version.text(field))
        .map(|name| sanitize(&name))
        .find(|name| !name.is_empty())
}

fn filetime_to_u64(ft: FILETIME) -> Option<u64> {
    let value = (u64::from(ft.dwHighDateTime) << 32) | u64::from(ft.dwLowDateTime);
    (value != 0).then_some(value)
}

fn utf16_nul(slice: &[u16]) -> String {
    let length = slice.iter().position(|c| *c == 0).unwrap_or(slice.len());
    String::from_utf16_lossy(&slice[..length])
}

fn sanitize(text: &str) -> String {
    text.replace(['\r', '\n'], " ").trim().to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn running_test_executable_is_identified_without_stopping_it() {
        // OCR tests in this binary start and end copies of this executable, so the Restart
        // Manager list can change while it is read. Retry that one error, as its message asks.
        let blockers = (0..20)
            .find_map(
                |_| match installer_blockers(&[std::env::current_exe().unwrap()]) {
                    Ok(blockers) => Some(blockers),
                    Err(error) if error.to_string().contains("retry inspection") => None,
                    Err(error) => panic!("{error}"),
                },
            )
            .expect("process list kept changing for 20 attempts");
        assert!(
            blockers
                .iter()
                .any(|blocker| blocker.pid == std::process::id())
        );
    }

    #[test]
    fn descriptions_keep_every_pid_once_and_remove_newlines() {
        let mut info = RM_PROCESS_INFO::default();
        info.Process.dwProcessId = 123;
        for (slot, value) in info
            .strAppName
            .iter_mut()
            .zip("synthetic\napp".encode_utf16())
        {
            *slot = value;
        }
        assert_eq!(
            describe_with_snapshot(
                &[info, info],
                &HashMap::new(),
                |_| ProcessMetadata::default()
            ),
            vec![InstallerBlocker {
                pid: 123,
                name: "synthetic app".into(),
                identity_verified: false,
                ancestors: Vec::new(),
            }]
        );
    }

    #[test]
    fn ancestor_walk_stops_at_system_root_reused_pid_and_cycles() {
        let entry = |parent_pid, exe: &str| SnapshotEntry {
            parent_pid,
            exe_name: exe.into(),
        };
        let snapshot = HashMap::from([
            (100, entry(200, "controlfreak.exe")),
            (200, entry(300, "node.exe")),
            (300, entry(400, "Code.exe")),
            (400, entry(0, "explorer.exe")),
            // Orphaned chain where PID 501 was reused AFTER child 500 started.
            (500, entry(501, "controlfreak.exe")),
            (501, entry(400, "unrelated.exe")),
            // Synthetic cycle 600 <-> 601.
            (600, entry(601, "a.exe")),
            (601, entry(600, "b.exe")),
            // Parent 701 has unreadable creation time and must stop the walk.
            (700, entry(701, "controlfreak.exe")),
            (701, entry(400, "elevated-host.exe")),
        ]);
        let mut meta = |pid: u32| match pid {
            100 => ProcessMetadata {
                creation_time: Some(30),
                friendly_name: None,
            },
            200 => ProcessMetadata {
                creation_time: Some(20),
                friendly_name: Some("Node.js".into()),
            },
            300 => ProcessMetadata {
                creation_time: Some(10),
                friendly_name: Some("Visual Studio Code".into()),
            },
            500 => ProcessMetadata {
                creation_time: Some(50),
                friendly_name: None,
            },
            501 => ProcessMetadata {
                creation_time: Some(99),
                friendly_name: Some("Unrelated".into()),
            },
            700 => ProcessMetadata {
                creation_time: Some(40),
                friendly_name: None,
            },
            701 => ProcessMetadata::default(),
            _ => ProcessMetadata {
                creation_time: Some(1),
                friendly_name: None,
            },
        };

        let chain = walk_ancestors(100, 30, &snapshot, &mut meta);
        assert_eq!(
            chain,
            vec![
                ProcessAncestor {
                    pid: 200,
                    exe_name: "node.exe".into(),
                    friendly_name: Some("Node.js".into()),
                },
                ProcessAncestor {
                    pid: 300,
                    exe_name: "Code.exe".into(),
                    friendly_name: Some("Visual Studio Code".into()),
                },
            ]
        );
        assert!(walk_ancestors(500, 50, &snapshot, &mut meta).is_empty());
        assert!(walk_ancestors(700, 40, &snapshot, &mut meta).is_empty());
        let cycle = walk_ancestors(600, 10, &snapshot, &mut meta);
        assert_eq!(cycle.len(), 1);
        assert_eq!(cycle[0].pid, 601);

        // A blocker whose live creation time differs from Restart Manager's ProcessStartTime
        // was reused by an unrelated process and must be omitted entirely.
        let mut reused = RM_PROCESS_INFO::default();
        reused.Process.dwProcessId = 100;
        reused.Process.ProcessStartTime = FILETIME {
            dwLowDateTime: 25,
            dwHighDateTime: 0,
        };
        let blockers = describe_with_snapshot(&[reused], &snapshot, &mut meta);
        assert!(blockers.is_empty());
    }
}
