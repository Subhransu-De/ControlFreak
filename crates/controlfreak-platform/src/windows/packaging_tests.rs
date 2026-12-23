//! Native support for the developer-only installer harness, gated behind a feature.
use std::{
    io,
    path::{Path, PathBuf},
};

use controlfreak_win32::resources::{VersionInfo, manifest};
use winreg::{
    RegKey,
    enums::{HKEY_CURRENT_USER, KEY_READ, KEY_SET_VALUE, KEY_WOW64_64KEY},
};

pub struct Registration {
    key: String,
}
impl Registration {
    pub fn new(production: bool) -> Self {
        let identity = if production {
            "ControlFreak.Windows.x64"
        } else {
            "ControlFreak.Installer.Test"
        };
        Self {
            key: format!(r"Software\Microsoft\Windows\CurrentVersion\Uninstall\{identity}_is1"),
        }
    }
    pub fn location(&self) -> io::Result<Option<PathBuf>> {
        match RegKey::predef(HKEY_CURRENT_USER)
            .open_subkey_with_flags(&self.key, KEY_READ | KEY_WOW64_64KEY)
        {
            Ok(key) => {
                let path: String = key.get_value("InstallLocation")?;
                Ok(Some(PathBuf::from(path.trim_end_matches('\\'))))
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }
    pub fn set_version(&self, version: &str) -> io::Result<()> {
        RegKey::predef(HKEY_CURRENT_USER)
            .open_subkey_with_flags(&self.key, KEY_SET_VALUE | KEY_WOW64_64KEY)?
            .set_value("DisplayVersion", &version)
    }
}

/// Read the version resource so a production installer cannot enter a local test.
pub fn file_description(path: &Path) -> io::Result<String> {
    VersionInfo::read(path.canonicalize()?.as_os_str())?
        .text("FileDescription")
        .ok_or_else(|| io::Error::other("Missing resource translation"))
}

/// The application manifest Windows reads from `path` (resource `RT_MANIFEST` #1), or `None`
/// when the executable has none. The file is mapped as data only and never executed.
pub fn embedded_manifest(path: &Path) -> io::Result<Option<String>> {
    manifest(path.canonicalize()?.as_os_str())
}
