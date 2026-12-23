#![forbid(unsafe_code)]

//! What capture, input, the indicator and the line helper share about Windows: error text, DPI
//! awareness and the walk over the displays.

use std::{
    fmt, io,
    panic::{AssertUnwindSafe, catch_unwind},
};

use controlfreak_core::DpiAwareness;
use windows::{
    Win32::{
        Foundation::E_ACCESSDENIED,
        Graphics::Gdi::HMONITOR,
        UI::HiDpi::{
            DPI_AWARENESS_PER_MONITOR_AWARE, DPI_AWARENESS_SYSTEM_AWARE, DPI_AWARENESS_UNAWARE,
        },
    },
    core::Error as WindowsError,
};

use super::sys::monitor;

/// Formats a failed Win32 call the same way for every I/O-style error in this crate.
pub(super) fn windows_error(context: &str, error: &WindowsError) -> io::Error {
    io::Error::other(format!("{context} failed: {error}"))
}

/// [`windows_error`] for the calling thread's last error.
pub(super) fn last_windows_error(context: &str) -> io::Error {
    windows_error(context, &WindowsError::from_thread())
}

/// Why the process cannot use physical-pixel coordinates.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum DpiAwarenessError {
    /// Awareness was already set, by the manifest or a compatibility override, to this mode.
    NotPerMonitor(DpiAwareness),
    /// `SetProcessDpiAwarenessContext` failed for another reason.
    Os(String),
}

impl DpiAwarenessError {
    /// The awareness in effect, as far as it is known.
    pub(super) const fn awareness(&self) -> DpiAwareness {
        match self {
            Self::NotPerMonitor(awareness) => *awareness,
            Self::Os(_) => DpiAwareness::Unknown,
        }
    }
}

impl fmt::Display for DpiAwarenessError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotPerMonitor(awareness) => write!(
                formatter,
                "Windows runs ControlFreak with DPI awareness '{awareness}', not per-monitor, so \
                 it would scale window and pointer coordinates on a scaled display. Remove the \
                 high DPI override from controlfreak.exe (Properties > Compatibility > Change \
                 high DPI settings) and restart the server from the MCP client"
            ),
            Self::Os(reason) => write!(formatter, "SetProcessDpiAwarenessContext failed: {reason}"),
        }
    }
}

/// Makes the process per-monitor v2 DPI aware and returns the awareness in effect.
///
/// The executable manifest normally sets v2 before any code runs, and Windows then refuses this
/// call with access denied, as it does for any awareness set earlier, including an unaware or
/// system-aware compatibility override. So access denied is not success: the awareness actually
/// in effect is read and accepted only if it is per-monitor.
pub(super) fn set_per_monitor_dpi_awareness() -> Result<DpiAwareness, DpiAwarenessError> {
    per_monitor_dpi_awareness(monitor::set_per_monitor_v2, effective_dpi_awareness)
}

/// [`set_per_monitor_dpi_awareness`] with the Win32 calls passed in, so tests can fake them.
fn per_monitor_dpi_awareness(
    set: impl FnOnce() -> Result<(), WindowsError>,
    effective: impl FnOnce() -> DpiAwareness,
) -> Result<DpiAwareness, DpiAwarenessError> {
    match set() {
        Ok(()) => Ok(DpiAwareness::PerMonitorV2),
        Err(error) if error.code() == E_ACCESSDENIED => {
            // Per-monitor v1 is accepted: its coordinates are physical like v2, which only adds
            // non-client and dialog scaling the server does not rely on.
            let awareness = effective();
            if awareness.is_per_monitor() {
                Ok(awareness)
            } else {
                Err(DpiAwarenessError::NotPerMonitor(awareness))
            }
        }
        Err(error) => Err(DpiAwarenessError::Os(error.to_string())),
    }
}

/// The awareness of the calling thread, which is the process awareness: the server never changes
/// a thread's awareness.
fn effective_dpi_awareness() -> DpiAwareness {
    match monitor::thread_awareness() {
        (_, true) => DpiAwareness::PerMonitorV2,
        (DPI_AWARENESS_PER_MONITOR_AWARE, _) => DpiAwareness::PerMonitor,
        (DPI_AWARENESS_SYSTEM_AWARE, _) => DpiAwareness::SystemAware,
        (DPI_AWARENESS_UNAWARE, _) => DpiAwareness::Unaware,
        _ => DpiAwareness::Unknown,
    }
}

/// Calls `visit` for every active monitor. A visitor error or panic stops the walk and is
/// returned as text; Windows' own failure is returned the same way.
pub(super) fn visit_monitors(
    mut visit: impl FnMut(HMONITOR) -> Result<(), String>,
) -> Result<(), String> {
    let mut failure = None;
    monitor::enumerate(|monitor| {
        let outcome = catch_unwind(AssertUnwindSafe(|| visit(monitor)))
            .unwrap_or_else(|_| Err("monitor callback panicked".to_owned()));
        failure = outcome.err();
        failure.is_none()
    })
    .map_err(|error| failure.unwrap_or_else(|| error.to_string()))
}

#[cfg(test)]
mod tests {
    use super::{DpiAwarenessError, per_monitor_dpi_awareness};
    use controlfreak_core::DpiAwareness;
    use windows::{
        Win32::Foundation::{E_ACCESSDENIED, E_INVALIDARG},
        core::Error as WindowsError,
    };

    fn denied() -> Result<(), WindowsError> {
        Err(WindowsError::from_hresult(E_ACCESSDENIED))
    }

    #[test]
    fn setting_awareness_is_per_monitor_v2_without_reading_it_back() {
        let awareness = per_monitor_dpi_awareness(|| Ok(()), || unreachable!("not read"));
        assert_eq!(awareness, Ok(DpiAwareness::PerMonitorV2));
    }

    #[test]
    fn access_denied_accepts_only_a_per_monitor_awareness_already_in_effect() {
        for awareness in [DpiAwareness::PerMonitorV2, DpiAwareness::PerMonitor] {
            assert_eq!(
                per_monitor_dpi_awareness(denied, || awareness),
                Ok(awareness)
            );
        }
        for awareness in [
            DpiAwareness::SystemAware,
            DpiAwareness::Unaware,
            DpiAwareness::Unknown,
        ] {
            let error = per_monitor_dpi_awareness(denied, || awareness).unwrap_err();
            assert_eq!(error, DpiAwarenessError::NotPerMonitor(awareness));
            assert_eq!(error.awareness(), awareness);
            assert!(
                error
                    .to_string()
                    .contains(&format!("DPI awareness '{awareness}'")),
                "the message names the awareness: {error}"
            );
        }
    }

    #[test]
    fn other_failures_are_reported_without_guessing_the_awareness() {
        let error = per_monitor_dpi_awareness(
            || Err(WindowsError::from_hresult(E_INVALIDARG)),
            || unreachable!("not read"),
        )
        .unwrap_err();
        assert!(matches!(error, DpiAwarenessError::Os(_)), "{error:?}");
        assert_eq!(error.awareness(), DpiAwareness::Unknown);
    }
}
