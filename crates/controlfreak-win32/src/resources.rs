//! What an executable file says about itself. No code of the file is run.

use std::{ffi::OsStr, io, mem::size_of, os::windows::ffi::OsStrExt};

use windows::{
    Win32::Storage::FileSystem::{GetFileVersionInfoSizeW, GetFileVersionInfoW, VerQueryValueW},
    core::{HSTRING, PCWSTR},
};

fn terminated(path: &OsStr) -> Vec<u16> {
    path.encode_wide().chain([0]).collect()
}

/// The version resource of a file.
pub struct VersionInfo(Vec<u32>);

impl VersionInfo {
    pub fn read(path: &OsStr) -> io::Result<Self> {
        let path = terminated(path);
        let path = PCWSTR(path.as_ptr());
        // SAFETY: The path is terminated and lives through the call.
        let size = unsafe { GetFileVersionInfoSizeW(path, None) };
        if size == 0 || size > 1024 * 1024 {
            return Err(io::Error::other("Invalid version resource size"));
        }
        let bytes = usize::try_from(size).map_err(io::Error::other)?;
        let mut data = vec![0_u32; bytes.div_ceil(size_of::<u32>())];
        // SAFETY: As above, and the buffer is aligned and writable for `size` bytes.
        unsafe { GetFileVersionInfoW(path, None, size, data.as_mut_ptr().cast()) }?;
        Ok(Self(data))
    }

    /// Where a value starts in the resource, in bytes, and the length that goes with it, which is
    /// in characters for a text.
    fn find(&self, key: &str) -> Option<(usize, usize)> {
        let (mut start, mut length) = (std::ptr::null_mut(), 0);
        // SAFETY: `read` filled the resource in, the key is terminated, and both outputs are
        // writable locals.
        let found = unsafe {
            VerQueryValueW(
                self.0.as_ptr().cast(),
                &HSTRING::from(key),
                &raw mut start,
                &raw mut length,
            )
        };
        if !found.as_bool() {
            return None;
        }
        let offset = start.addr().checked_sub(self.0.as_ptr().addr())?;
        Some((offset, usize::try_from(length).ok()?))
    }

    /// `length` bytes of the resource, or `None` when it is not that long.
    fn bytes(&self, offset: usize, length: usize) -> Option<Vec<u8>> {
        let whole = size_of::<u32>() * self.0.len();
        (offset.checked_add(length)? <= whole).then(|| {
            self.0
                .iter()
                .flat_map(|word| word.to_ne_bytes())
                .skip(offset)
                .take(length)
                .collect()
        })
    }

    /// A text such as `FileDescription`, in the first language of the file.
    pub fn text(&self, field: &str) -> Option<String> {
        let (offset, length) = self.find(r"\VarFileInfo\Translation")?;
        let translation = self.bytes(offset, length)?;
        let [low, high, page_low, page_high, ..] = translation[..] else {
            return None;
        };
        let language = u16::from_le_bytes([low, high]);
        let page = u16::from_le_bytes([page_low, page_high]);
        let (offset, length) = self.find(&format!(
            r"\StringFileInfo\{language:04x}{page:04x}\{field}"
        ))?;
        let units: Vec<u16> = self
            .bytes(offset, length.checked_mul(size_of::<u16>())?)?
            .chunks_exact(size_of::<u16>())
            .map(|unit| u16::from_le_bytes([unit[0], unit[1]]))
            .take_while(|unit| *unit != 0)
            .collect();
        String::from_utf16(&units).ok()
    }
}

/// The application manifest that Windows applies to a process of the file, or `None` when the file
/// has none.
#[cfg(any(test, feature = "testing"))]
pub fn manifest(path: &OsStr) -> io::Result<Option<String>> {
    use windows::Win32::{
        Foundation::{FreeLibrary, HMODULE},
        System::LibraryLoader::{
            FindResourceW, LOAD_LIBRARY_AS_DATAFILE, LOAD_LIBRARY_AS_IMAGE_RESOURCE,
            LoadLibraryExW, LoadResource, LockResource, SizeofResource,
        },
        UI::WindowsAndMessaging::RT_MANIFEST,
    };
    struct Mapped(HMODULE);
    impl Drop for Mapped {
        fn drop(&mut self) {
            // SAFETY: The file was mapped below and is let go once, when nothing points into it.
            let _ = unsafe { FreeLibrary(self.0) };
        }
    }
    // `MAKEINTRESOURCE(1)`: the manifest Windows applies to a process.
    const PROCESS_MANIFEST: PCWSTR = PCWSTR(std::ptr::without_provenance(1));

    let path = terminated(path);
    // SAFETY: The path is terminated and lives through the call. The flags map the file only to
    // read resources, so none of its code runs.
    let file = unsafe {
        LoadLibraryExW(
            PCWSTR(path.as_ptr()),
            None,
            LOAD_LIBRARY_AS_DATAFILE | LOAD_LIBRARY_AS_IMAGE_RESOURCE,
        )
    }
    .map(Mapped)?;
    // SAFETY: The file is mapped, and both identifiers are numbers and not pointers.
    let resource = unsafe { FindResourceW(Some(file.0), PROCESS_MANIFEST, RT_MANIFEST) };
    if resource.is_invalid() {
        return Ok(None);
    }
    // SAFETY: The resource was just found in the mapped file. The three calls give its length and
    // its address in that file.
    let (size, start) = unsafe {
        (
            SizeofResource(Some(file.0), resource),
            LockResource(LoadResource(Some(file.0), resource)?),
        )
    };
    let size = usize::try_from(size).map_err(io::Error::other)?;
    if start.is_null() || size == 0 {
        return Err(io::Error::other("Unreadable manifest resource"));
    }
    // SAFETY: Windows says that `size` bytes can be read there. They are copied while the file is
    // still mapped.
    let bytes = unsafe { std::slice::from_raw_parts(start.cast::<u8>(), size) }.to_vec();
    String::from_utf8(bytes)
        .map(|text| Some(text.trim_start_matches('\u{feff}').to_owned()))
        .map_err(io::Error::other)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_program_of_windows_describes_itself() {
        let program = crate::child::system_directory().unwrap().join("cmd.exe");
        let version = VersionInfo::read(program.as_os_str()).unwrap();
        assert!(!version.text("FileDescription").unwrap().is_empty());
        assert_eq!(version.text("NoSuchField"), None);
        let end = size_of::<u32>() * version.0.len();
        assert_eq!(version.bytes(end, 1), None, "never past the resource");
        assert_eq!(version.bytes(usize::MAX, 2), None);
        assert_eq!(version.bytes(end - 2, 2).unwrap().len(), 2);
    }

    #[test]
    fn a_file_without_a_version_is_an_error() {
        assert!(VersionInfo::read(OsStr::new("no such file.exe")).is_err());
    }
}
