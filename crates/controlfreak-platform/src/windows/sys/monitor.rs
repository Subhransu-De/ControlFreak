//! The displays. A monitor handle is looked up by Windows on every call, like a window handle.

use std::mem::size_of;

use windows::{
    Win32::{
        Foundation::{HWND, LPARAM, RECT},
        Graphics::Gdi::{
            EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITOR_DEFAULTTONEAREST,
            MONITORINFOEXW, MonitorFromWindow,
        },
        UI::HiDpi::{
            AreDpiAwarenessContextsEqual, DPI_AWARENESS,
            DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, GetAwarenessFromDpiAwarenessContext,
            GetDpiForMonitor, GetThreadDpiAwarenessContext, MDT_EFFECTIVE_DPI,
            SetProcessDpiAwarenessContext,
        },
    },
    core::{BOOL, Error},
};

use super::walk::Walk;

/// The name, the bounds and the work area of a display.
pub(crate) fn info(monitor: HMONITOR) -> Result<MONITORINFOEXW, Error> {
    let mut info = MONITORINFOEXW::default();
    info.monitorInfo.cbSize = u32::try_from(size_of::<MONITORINFOEXW>()).unwrap_or(0);
    // SAFETY: `info` is writable and says its own size, so Windows fills in the long form of the
    // record that the pointer to its first field stands for.
    if unsafe { GetMonitorInfoW(monitor, (&raw mut info).cast()) }.as_bool() {
        Ok(info)
    } else {
        Err(Error::from_thread())
    }
}

/// The display that shows most of the window, or the one nearest to it.
pub(crate) fn nearest(hwnd: HWND) -> Option<HMONITOR> {
    // SAFETY: Looks a handle up and returns another handle value.
    let monitor = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
    (!monitor.is_invalid()).then_some(monitor)
}

/// The DPI that applications draw for on this display.
pub(crate) fn dpi(monitor: HMONITOR) -> Result<u32, Error> {
    let (mut across, mut down) = (0, 0);
    // SAFETY: Both outputs are writable locals for this call.
    unsafe { GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &raw mut across, &raw mut down) }?;
    Ok(across)
}

/// Asks Windows for physical pixels on every display, for the whole process.
pub(crate) fn set_per_monitor_v2() -> Result<(), Error> {
    // SAFETY: Takes one of the constants Windows defines.
    unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) }
}

/// The DPI awareness of this thread, and whether it is the second version of per-monitor
/// awareness, which has the same number as the first.
pub(crate) fn thread_awareness() -> (DPI_AWARENESS, bool) {
    // SAFETY: The first call returns a value that stays good for as long as the thread runs, and
    // the others only compare and read it.
    unsafe {
        let context = GetThreadDpiAwarenessContext();
        let v2 = DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2;
        (
            GetAwarenessFromDpiAwarenessContext(context),
            AreDpiAwarenessContextsEqual(context, v2).as_bool(),
        )
    }
}

unsafe extern "system" fn visit_monitor<F: FnMut(HMONITOR) -> bool>(
    monitor: HMONITOR,
    _: HDC,
    _: *mut RECT,
    data: LPARAM,
) -> BOOL {
    // SAFETY: `data` is what `enumerate` got from `Walk::pointer` for the walk that is going on.
    unsafe { Walk::<F>::step(data, monitor) }
}

/// Calls `visit` for every active display until it returns `false`, which Windows reports as an
/// error. A panic in `visit` ends the walk and goes on from here.
pub(crate) fn enumerate<F: FnMut(HMONITOR) -> bool>(visit: F) -> Result<(), Error> {
    let mut walk = Walk::new(visit);
    // SAFETY: `walk` outlives this call and is used by nothing else during it. The callback never
    // unwinds into Windows.
    let done = unsafe { EnumDisplayMonitors(None, None, Some(visit_monitor::<F>), walk.pointer()) };
    // Read before anything else can change it.
    let error = Error::from_thread();
    walk.finish();
    if done.as_bool() { Ok(()) } else { Err(error) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_handle_that_names_no_display_is_answered_and_never_fatal() {
        for monitor in [
            HMONITOR::default(),
            HMONITOR(0x7fff_fff0 as *mut std::ffi::c_void),
        ] {
            assert!(info(monitor).is_err());
            assert!(dpi(monitor).is_err());
        }
    }

    #[test]
    fn every_display_has_a_name_and_a_size() {
        let mut displays = 0;
        enumerate(|monitor| {
            let info = info(monitor).expect("a display that was just listed");
            assert_ne!(info.szDevice[0], 0);
            assert!(info.monitorInfo.rcMonitor.right > info.monitorInfo.rcMonitor.left);
            displays += 1;
            true
        })
        .unwrap();
        assert!(displays > 0);
    }
}
