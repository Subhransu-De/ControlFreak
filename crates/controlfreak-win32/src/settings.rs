//! What the user chose in Windows' own settings.

use std::{ffi::c_void, mem::size_of};

use windows::{
    Win32::{
        Foundation::{ERROR_FILE_NOT_FOUND, WIN32_ERROR},
        Graphics::Gdi::{GetSysColor, SYS_COLOR_INDEX},
        System::Registry::{HKEY_CURRENT_USER, REG_ROUTINE_FLAGS, RRF_RT_REG_DWORD, RegGetValueW},
        UI::{
            Accessibility::{HCF_HIGHCONTRASTON, HIGHCONTRASTW},
            WindowsAndMessaging::{
                SPI_GETCLIENTAREAANIMATION, SPI_GETHIGHCONTRAST,
                SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, SystemParametersInfoW,
            },
        },
    },
    core::{BOOL, HSTRING},
};

/// Whether a contrast theme is on.
pub fn high_contrast() -> bool {
    let size = u32::try_from(size_of::<HIGHCONTRASTW>()).unwrap_or(0);
    let mut contrast = HIGHCONTRASTW {
        cbSize: size,
        ..Default::default()
    };
    // SAFETY: This parameter is a HIGHCONTRASTW; `contrast` is a writable one that says its size.
    let read = unsafe {
        SystemParametersInfoW(
            SPI_GETHIGHCONTRAST,
            size,
            Some((&raw mut contrast).cast::<c_void>()),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
    };
    read.is_ok() && contrast.dwFlags.contains(HCF_HIGHCONTRASTON)
}

/// Whether "Show animations in Windows" is on. `None` when Windows does not say.
pub fn animations() -> Option<bool> {
    let mut enabled = BOOL(1);
    // SAFETY: This parameter is a BOOL; `enabled` is a writable one.
    unsafe {
        SystemParametersInfoW(
            SPI_GETCLIENTAREAANIMATION,
            0,
            Some((&raw mut enabled).cast::<c_void>()),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
    }
    .ok()?;
    Some(enabled.as_bool())
}

/// A color of the theme, as red, green and blue.
pub fn color(index: SYS_COLOR_INDEX) -> [u8; 3] {
    // SAFETY: Takes and returns numbers.
    parts(unsafe { GetSysColor(index) })
}

/// Windows keeps red in the lowest byte and blue in the third.
fn parts(color: u32) -> [u8; 3] {
    let [red, green, blue, _] = color.to_le_bytes();
    [red, green, blue]
}

/// Reads a value of the signed-in user's registry into `data` and returns its length.
fn user_value(
    key: &str,
    name: &str,
    kind: REG_ROUTINE_FLAGS,
    data: &mut [u8],
) -> Result<usize, WIN32_ERROR> {
    let mut size = u32::try_from(data.len()).unwrap_or(u32::MAX);
    // SAFETY: Both names are terminated and live through the call, and `data` is writable for
    // `size` bytes. The call writes no more than that and sets `size` to what it wrote.
    unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            &HSTRING::from(key),
            &HSTRING::from(name),
            kind,
            None,
            Some(data.as_mut_ptr().cast::<c_void>()),
            Some(&raw mut size),
        )
    }
    .ok()
    .map_err(|error| WIN32_ERROR::from_error(&error).unwrap_or(ERROR_FILE_NOT_FOUND))?;
    Ok(usize::try_from(size).unwrap_or(0))
}

/// A number in the signed-in user's registry.
pub fn user_number(key: &str, name: &str) -> Option<u32> {
    let mut data = [0; size_of::<u32>()];
    let length = user_value(key, name, RRF_RT_REG_DWORD, &mut data).ok()?;
    (length == data.len()).then(|| u32::from_ne_bytes(data))
}

/// Bytes in the signed-in user's registry, at most `most` of them. `None` when there is no such
/// value.
#[cfg(any(test, feature = "testing"))]
pub fn user_bytes(key: &str, name: &str, most: usize) -> Result<Option<Vec<u8>>, WIN32_ERROR> {
    let mut data = vec![0; most];
    match user_value(
        key,
        name,
        windows::Win32::System::Registry::RRF_RT_REG_BINARY,
        &mut data,
    ) {
        Ok(length) => {
            data.truncate(length);
            Ok(Some(data))
        }
        Err(ERROR_FILE_NOT_FOUND) => Ok(None),
        Err(error) => Err(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_value_that_does_not_exist_is_none() {
        assert_eq!(user_number("Software\\ControlFreak\\None", "none"), None);
        assert_eq!(
            user_bytes("Software\\ControlFreak\\None", "none", 16),
            Ok(None)
        );
    }

    #[test]
    fn red_is_the_lowest_byte_of_a_color() {
        assert_eq!(parts(0x0012_3456), [0x56, 0x34, 0x12]);
    }

    #[test]
    fn windows_answers_every_question() {
        assert!(animations().is_some());
        let _ = high_contrast();
        let _ = color(SYS_COLOR_INDEX(5));
    }
}
