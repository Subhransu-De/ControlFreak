use super::win32::{DpiAwarenessError, set_per_monitor_dpi_awareness, visit_monitors};
use super::{
    AssertUnwindSafe, DisplayBounds, DisplayInfo, HMONITOR, HWND, MAX_WAIT_MS,
    MAX_WINDOW_TITLE_UTF16_UNITS, MAX_WINDOWS, MONITORINFOF_PRIMARY, OnceLock, POINT,
    PlatformError, RECT, WS_EX_TOOLWINDOW, WaitForWindowRequest, WindowBounds, WindowInfo,
    catch_unwind, last_win32_error, win32_error,
};
use controlfreak_core::{
    DpiAwareness, DpiAwarenessStatus, FailureCause, ForegroundWindow, UnlistedWindow,
};
use controlfreak_win32::{
    com::{ComApartment, VirtualDesktops, keep_multithreaded_apartment},
    input::pointer,
    monitor, window,
};
use windows::Win32::UI::WindowsAndMessaging::WS_POPUP;

pub(super) fn foreground_window_handle() -> HWND {
    window::foreground()
}

pub(super) fn restore_window(hwnd: HWND) -> bool {
    window::restore(hwnd)
}

pub(super) fn activate_window(hwnd: HWND) -> bool {
    window::activate(hwnd)
}

/// The process that owns `hwnd`, or `None` when the handle no longer names a window.
pub(super) fn window_process_id(hwnd: HWND) -> Option<u32> {
    let (thread, process) = window::thread_and_process(hwnd);
    (thread != 0 && process != 0).then_some(process)
}

pub(super) fn current_cursor_position() -> Result<POINT, PlatformError> {
    pointer().map_err(|error| win32_error("GetCursorPos", &error))
}

/// Joins the multithreaded apartment for Win32 calls that need COM.
pub(super) fn initialize_com() -> Result<ComApartment, PlatformError> {
    ComApartment::multithreaded().map_err(|error| win32_error("CoInitializeEx", &error))
}

fn manager_error(error: &windows::core::Error) -> PlatformError {
    win32_error("CoCreateInstance(VirtualDesktopManager)", error)
}

pub(super) fn virtual_desktops(
    apartment: &ComApartment,
) -> Result<VirtualDesktops<'_>, PlatformError> {
    VirtualDesktops::new(apartment).map_err(|error| manager_error(&error))
}

/// Runs a virtual-desktop query through a process-wide manager. Creating a manager is a
/// cross-process activation in the shell that costs milliseconds, and target checks need several
/// per action. A failed query is retried once with a new manager, for example after the shell
/// restarts. The outer error reports COM setup failure; the inner result is the query's own.
pub(super) fn with_virtual_desktops<T>(
    query: impl Fn(&VirtualDesktops<'_>) -> windows::core::Result<T>,
) -> Result<windows::core::Result<T>, PlatformError> {
    let apartment = initialize_com()?;
    keep_multithreaded_apartment().map_err(|error| win32_error("CoIncrementMTAUsage", &error))?;
    let shared =
        |fresh| VirtualDesktops::shared(&apartment, fresh).map_err(|error| manager_error(&error));
    match query(&shared(false)?) {
        Ok(value) => Ok(Ok(value)),
        Err(_) => Ok(query(&shared(true)?)),
    }
}

/// The desktop of the foreground window, `None` when that window names none.
pub(super) fn current_virtual_desktop_id(desktops: &VirtualDesktops<'_>) -> Option<String> {
    locate(desktops, window::foreground()).map(|(desktop, _)| desktop)
}

/// The ID of the desktop `hwnd` is on, as tools report it, and whether that is the current one. The
/// shell does not track many owned windows, such as dialogs: it names no desktop for them and says
/// that they are on the current one wherever they are. Both are then read from the nearest owner it
/// does track.
pub(super) fn locate(desktops: &VirtualDesktops<'_>, hwnd: HWND) -> Option<(String, bool)> {
    std::iter::successors(Some(hwnd), |window| window::owner(*window).ok().flatten())
        .take(MAX_OWNER_DEPTH)
        .find_map(|window| {
            let desktop = known_desktop(window_desktop(desktops, window))?;
            Some((desktop, desktops.is_on_current(window).ok()?))
        })
}

/// The ID of a desktop as tools report it. The shell gives an all-zero ID for a window it does not
/// track, which names no desktop.
fn known_desktop(desktop: Option<windows::core::GUID>) -> Option<String> {
    desktop
        .filter(|desktop| *desktop != windows::core::GUID::zeroed())
        .map(|desktop| format!("{desktop:?}"))
}

pub(super) fn is_cloaked(hwnd: HWND) -> bool {
    window::is_cloaked(hwnd)
}

/// Whether the window is hidden only because it is on another virtual desktop. The shell hides
/// other windows in the same way, such as a suspended packaged app, so the virtual desktop manager
/// must also place it on a desktop that is not the current one.
fn is_on_other_desktop(hwnd: HWND) -> bool {
    window::is_cloaked_by_shell(hwnd)
        && matches!(
            with_virtual_desktops(|desktops| {
                // Fails for a manager of a shell that has restarted, which gets a new one.
                desktops.is_on_current(hwnd)?;
                Ok(locate(desktops, hwnd).is_some_and(|(_, is_current)| !is_current))
            }),
            Ok(Ok(true))
        )
}

/// The foreground window's desktop as the shell reports it, including the all-zero ID.
pub(super) fn foreground_desktop(desktops: &VirtualDesktops<'_>) -> Option<windows::core::GUID> {
    window_desktop(desktops, window::foreground())
}

/// `hwnd`'s desktop as the shell reports it, including the all-zero ID; `None` for no window.
pub(super) fn window_desktop(
    desktops: &VirtualDesktops<'_>,
    hwnd: HWND,
) -> Option<windows::core::GUID> {
    if hwnd.is_invalid() {
        return None;
    }
    desktops.desktop_of(hwnd).ok()
}

/// Whether `window`, in front before a switch, is still on its desktop `before` and that desktop
/// is no longer current. This reads the current desktop through the window, not the foreground,
/// so it still answers after a switch to an empty desktop, where the shell's desktop window is in
/// front and names no desktop. A window that closed, moved or shows on every desktop gives `false`.
pub(super) fn start_desktop_left(
    desktops: &VirtualDesktops<'_>,
    window: HWND,
    before: Option<windows::core::GUID>,
) -> bool {
    before.is_some_and(|before| {
        before != windows::core::GUID::zeroed()
            && window_desktop(desktops, window) == Some(before)
            && desktops
                .is_on_current(window)
                .is_ok_and(|on_current| !on_current)
    })
}

/// Builds a switch result from the raw readings before and after the shortcuts, and
/// `before_left` from `start_desktop_left`. A reading that names no desktop (see `known_desktop`)
/// is unknown for `transition` and reported as `None`.
/// `changed` keeps comparing the raw readings, as before.
pub(super) fn desktop_switch_result(
    request: &controlfreak_core::VirtualDesktopSwitchRequest,
    before: Option<windows::core::GUID>,
    after: Option<windows::core::GUID>,
    before_left: bool,
    observation: controlfreak_core::ActionObservation,
) -> controlfreak_core::VirtualDesktopSwitchResult {
    let (before_id, after_id) = (known_desktop(before), known_desktop(after));
    controlfreak_core::VirtualDesktopSwitchResult {
        direction: request.direction,
        requested_steps: request.steps,
        changed: before != after,
        transition: controlfreak_core::VirtualDesktopTransition::classify(
            before_id.as_deref(),
            after_id.as_deref(),
            before_left,
        ),
        before_id,
        after_id,
        observation,
    }
}

/// Sets per-monitor awareness once and caches the outcome, refusals included: a process's
/// awareness cannot change after it is set, so a later attempt would fail the same way.
fn dpi_awareness() -> &'static Result<DpiAwareness, DpiAwarenessError> {
    static DPI_RESULT: OnceLock<Result<DpiAwareness, DpiAwarenessError>> = OnceLock::new();
    DPI_RESULT.get_or_init(set_per_monitor_dpi_awareness)
}

pub(super) fn ensure_dpi_awareness() -> Result<(), PlatformError> {
    match dpi_awareness() {
        Ok(_) => Ok(()),
        Err(error @ DpiAwarenessError::NotPerMonitor(_)) => Err(PlatformError::failed(
            FailureCause::DpiAwarenessUnsupported,
            "SetProcessDpiAwarenessContext",
            error.to_string(),
        )),
        Err(DpiAwarenessError::Os(reason)) => Err(PlatformError::OperationFailed {
            operation: "SetProcessDpiAwarenessContext".to_owned(),
            reason: reason.clone(),
        }),
    }
}

pub(super) fn dpi_awareness_status() -> DpiAwarenessStatus {
    match dpi_awareness() {
        Ok(awareness) => DpiAwarenessStatus {
            awareness: *awareness,
            reason: None,
        },
        Err(error) => DpiAwarenessStatus {
            awareness: error.awareness(),
            reason: Some(error.to_string()),
        },
    }
}

fn monitor_info(monitor: HMONITOR) -> Result<DisplayInfo, PlatformError> {
    let info = monitor::info(monitor).map_err(|error| win32_error("GetMonitorInfoW", &error))?;
    let rect = info.monitorInfo.rcMonitor;
    let width = rect
        .right
        .checked_sub(rect.left)
        .and_then(|value| u32::try_from(value).ok())
        .filter(|value| *value > 0)
        .ok_or_else(|| PlatformError::OperationFailed {
            operation: "GetMonitorInfoW".to_owned(),
            reason: "monitor reported an invalid width".to_owned(),
        })?;
    let height = rect
        .bottom
        .checked_sub(rect.top)
        .and_then(|value| u32::try_from(value).ok())
        .filter(|value| *value > 0)
        .ok_or_else(|| PlatformError::OperationFailed {
            operation: "GetMonitorInfoW".to_owned(),
            reason: "monitor reported an invalid height".to_owned(),
        })?;
    let name_length = info
        .szDevice
        .iter()
        .position(|unit| *unit == 0)
        .unwrap_or(info.szDevice.len());
    let name = String::from_utf16_lossy(&info.szDevice[..name_length]);

    Ok(DisplayInfo {
        id: name.clone(),
        name,
        bounds: DisplayBounds {
            left: rect.left,
            top: rect.top,
            width,
            height,
        },
        is_primary: info.monitorInfo.dwFlags & MONITORINFOF_PRIMARY != 0,
    })
}

pub(super) fn enumerate_displays() -> Result<Vec<DisplayInfo>, PlatformError> {
    let mut displays = Vec::new();
    visit_monitors(|monitor| {
        displays.push(monitor_info(monitor).map_err(|error| error.to_string())?);
        Ok(())
    })
    .map_err(|reason| PlatformError::OperationFailed {
        operation: "EnumDisplayMonitors".to_owned(),
        reason,
    })?;
    if displays.is_empty() {
        return Err(PlatformError::OperationFailed {
            operation: "EnumDisplayMonitors".to_owned(),
            reason: "Windows reported no active displays".to_owned(),
        });
    }

    displays.sort_by(|left, right| {
        right
            .is_primary
            .cmp(&left.is_primary)
            .then_with(|| left.bounds.left.cmp(&right.bounds.left))
            .then_with(|| left.bounds.top.cmp(&right.bounds.top))
            .then_with(|| left.id.cmp(&right.id))
    });
    Ok(displays)
}

pub(super) fn find_display(display_id: &str) -> Result<DisplayInfo, PlatformError> {
    enumerate_displays()?
        .into_iter()
        .find(|display| display.id.eq_ignore_ascii_case(display_id))
        .ok_or_else(|| PlatformError::InvalidArgument {
            argument: "display_id".to_owned(),
            reason: format!(
                "active display '{display_id}' was not found; call list_displays again"
            ),
        })
}

/// ID of the display nearest to `hwnd`, for any window that exists, listed or not. `None` for a
/// null or destroyed handle, or when Windows cannot describe the display.
pub(super) fn window_display_id(hwnd: HWND) -> Option<String> {
    if hwnd.is_invalid() {
        return None;
    }
    let display = monitor_info(monitor::nearest(hwnd)?).ok()?;
    Some(display.id)
}

pub(super) fn find_display_at_point(point: POINT) -> Option<DisplayInfo> {
    enumerate_displays().ok()?.into_iter().find(|display| {
        let right = i64::from(display.bounds.left) + i64::from(display.bounds.width);
        let bottom = i64::from(display.bounds.top) + i64::from(display.bounds.height);
        i64::from(point.x) >= i64::from(display.bounds.left)
            && i64::from(point.x) < right
            && i64::from(point.y) >= i64::from(display.bounds.top)
            && i64::from(point.y) < bottom
    })
}

// Bounds native enumeration work on desktops with unusually many top-level windows.
const MAX_WINDOW_CANDIDATES: usize = 4_096;

/// Which windows that the compositor hides (cloaks) a lookup accepts besides the shown ones.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Hidden {
    None,
    /// Those on another virtual desktop.
    OtherDesktop,
    /// Any. Only for a window accepted as `OtherDesktop` while Windows switches to its desktop: it
    /// can already be on the current desktop and still be cloaked.
    Any,
}

impl Hidden {
    fn accepts(self, hwnd: HWND) -> bool {
        match self {
            Self::None => false,
            Self::OtherDesktop => is_on_other_desktop(hwnd),
            Self::Any => true,
        }
    }
}

/// A described window that has not yet been issued a target reference.
pub(super) struct WindowCandidate {
    pub(super) hwnd: HWND,
    pub(super) window: WindowInfo,
    hidden: bool,
}

#[derive(Default)]
struct WindowEnumeration {
    candidates: Vec<WindowCandidate>,
    truncated: bool,
    error: Option<PlatformError>,
}

impl WindowEnumeration {
    fn accept(&mut self, hwnd: HWND, outcome: Result<WindowInfo, PlatformError>) -> bool {
        match outcome {
            Ok(window) => {
                if self.candidates.len() < MAX_WINDOW_CANDIDATES {
                    self.candidates.push(WindowCandidate {
                        hwnd,
                        window,
                        hidden: window::is_cloaked(hwnd),
                    });
                    true
                } else {
                    self.truncated = true;
                    false
                }
            }
            Err(error @ PlatformError::Unavailable { .. }) => {
                self.error = Some(error);
                false
            }
            // Windows can disappear or become inaccessible during enumeration.
            Err(_) => true,
        }
    }
}

/// Describes eligible windows without issuing references: the foreground first, then the shown
/// windows by title, then the `hidden` ones by title.
pub(super) fn enumerate_window_candidates(
    hidden: Hidden,
) -> Result<(Vec<WindowCandidate>, bool), PlatformError> {
    let _timer = controlfreak_core::timing::start("enumerate_windows");
    super::target::ensure_available()?;
    let mut enumeration = WindowEnumeration::default();
    let result = window::enumerate(|hwnd| {
        if let Ok(outcome) = catch_unwind(AssertUnwindSafe(|| describe_window(hwnd, hidden))) {
            enumeration.accept(hwnd, outcome)
        } else {
            enumeration.error = Some(PlatformError::OperationFailed {
                operation: "EnumWindows".into(),
                reason: "window callback panicked".into(),
            });
            false
        }
    });
    if let Some(error) = enumeration.error {
        return Err(error);
    }
    // EnumWindows reports failure when the callback stops early at the candidate cap.
    if !enumeration.truncated {
        result.map_err(|error| win32_error("EnumWindows", &error))?;
    }
    sort_candidates(&mut enumeration.candidates);
    Ok((enumeration.candidates, enumeration.truncated))
}

fn sort_candidates(candidates: &mut [WindowCandidate]) {
    candidates.sort_by(|left, right| {
        right
            .window
            .is_foreground
            .cmp(&left.window.is_foreground)
            .then_with(|| left.hidden.cmp(&right.hidden))
            .then_with(|| {
                left.window
                    .title
                    .to_lowercase()
                    .cmp(&right.window.title.to_lowercase())
            })
            .then_with(|| (left.hwnd.0 as usize).cmp(&(right.hwnd.0 as usize)))
    });
}

/// Issues a reference for a described window, or `None` if it vanished or became ineligible.
pub(super) fn issue_candidate(
    candidate: WindowCandidate,
) -> Result<Option<WindowInfo>, PlatformError> {
    match super::target::issue(candidate.hwnd) {
        Ok(id) => Ok(Some(WindowInfo {
            id,
            owner: owner_reference(candidate.hwnd),
            ..candidate.window
        })),
        Err(error @ PlatformError::Unavailable { .. }) => Err(error),
        Err(_) => Ok(None),
    }
}

/// Lists at most `MAX_WINDOWS` windows; references are issued only for returned windows.
pub(super) fn enumerate_windows(hidden: Hidden) -> Result<(Vec<WindowInfo>, bool), PlatformError> {
    let (candidates, mut truncated) = enumerate_window_candidates(hidden)?;
    let mut windows = Vec::with_capacity(candidates.len().min(MAX_WINDOWS));
    for candidate in candidates {
        if windows.len() == MAX_WINDOWS {
            truncated = true;
            break;
        }
        if let Some(window) = issue_candidate(candidate)? {
            windows.push(window);
        }
    }
    Ok((windows, truncated))
}

pub(super) fn window_info(hwnd: HWND) -> Result<WindowInfo, PlatformError> {
    window_info_with(hwnd, Hidden::None)
}

fn window_info_with(hwnd: HWND, hidden: Hidden) -> Result<WindowInfo, PlatformError> {
    let window = describe_window(hwnd, hidden)?;
    Ok(WindowInfo {
        id: super::target::issue(hwnd)?,
        owner: owner_reference(hwnd),
        ..window
    })
}

/// The foreground window for an action result: the full description when a reference can be
/// issued for it, otherwise only its class and process, compared with `target_process`. The
/// title of a window without a reference is never reported, so a result reveals no more about
/// another process than `list_windows` does. `None` only when no window holds the foreground or
/// it closed while it was read.
pub(super) fn foreground_window(target_process: Option<u32>) -> Option<ForegroundWindow> {
    describe_foreground(foreground_window_handle(), target_process)
}

/// [`foreground_window`] for a foreground handle the caller already read, so that a caller can
/// also locate the same window.
pub(super) fn describe_foreground(
    hwnd: HWND,
    target_process: Option<u32>,
) -> Option<ForegroundWindow> {
    if hwnd.is_invalid() {
        return None;
    }
    if let Ok(window) = window_info(hwnd) {
        return Some(ForegroundWindow::Listed(window));
    }
    let (_, process_id) = window::thread_and_process(hwnd);
    if process_id == 0 {
        return None;
    }
    Some(ForegroundWindow::Unlisted(UnlistedWindow {
        class_name: window::class_name(hwnd).unwrap_or_default(),
        process_id,
        same_process_as_target: target_process.map(|target| target == process_id),
    }))
}

/// Reads window metadata with an empty `id`; callers issue a reference only when they return it.
fn describe_window(hwnd: HWND, hidden: Hidden) -> Result<WindowInfo, PlatformError> {
    ensure_window_target(hwnd, hidden)?;
    let title = window_title(hwnd)?;
    let class_name = window::class_name(hwnd).unwrap_or_default();
    let rect = visible_window_bounds(hwnd)?;
    let width = rect
        .right
        .checked_sub(rect.left)
        .and_then(|value| u32::try_from(value).ok())
        .filter(|value| *value > 0)
        .ok_or_else(|| window_not_available("window has invalid bounds"))?;
    let height = rect
        .bottom
        .checked_sub(rect.top)
        .and_then(|value| u32::try_from(value).ok())
        .filter(|value| *value > 0)
        .ok_or_else(|| window_not_available("window has invalid bounds"))?;

    let monitor = monitor::nearest(hwnd).ok_or_else(|| last_win32_error("MonitorFromWindow"))?;
    let display_id = monitor_info(monitor)?.id;
    let (_, process_id) = window::thread_and_process(hwnd);
    if process_id == 0 {
        return Err(window_not_available("window process ID is unavailable"));
    }

    Ok(WindowInfo {
        id: String::new(),
        title,
        class_name,
        process_id,
        bounds: WindowBounds {
            left: rect.left,
            top: rect.top,
            width,
            height,
        },
        display_id,
        is_foreground: foreground_window_handle() == hwnd,
        is_minimized: window::is_minimized(hwnd),
        owner: None,
    })
}

fn ensure_window_target(hwnd: HWND, hidden: Hidden) -> Result<(), PlatformError> {
    if !window::exists(hwnd) || !window::is_visible(hwnd) {
        return Err(window_not_available(
            "window is not a visible top-level target",
        ));
    }
    if window::is_cloaked(hwnd) && !hidden.accepts(hwnd) {
        return Err(window_not_available(
            "window is cloaked by the desktop compositor",
        ));
    }
    let tool_window_mask = isize::try_from(WS_EX_TOOLWINDOW.0).unwrap_or(isize::MAX);
    let is_tool_window = window::extended_style(hwnd) & tool_window_mask != 0;
    // Owned windows are eligible: the dialogs of an application are owned by its main window, and
    // an agent must be able to find, capture and focus them. Tool windows (tooltips, palettes,
    // taskbar-hidden helpers) are not. `describe_window` still requires a title, which rules out
    // the untitled popups and tracking windows that owned windows also include.
    if is_tool_window {
        return Err(window_not_available("window is a tool window"));
    }
    Ok(())
}

/// The target reference of the window that owns `hwnd`, for an owned window such as a dialog.
/// `None` for an unowned window, and when the owner cannot be given a reference (it is gone or
/// is not a window the server can verify), so a listed dialog never fails because of its owner.
fn owner_reference(hwnd: HWND) -> Option<String> {
    let owner = window::owner(hwnd).ok()??;
    super::target::issue(owner).ok()
}

fn window_title(hwnd: HWND) -> Result<String, PlatformError> {
    let length = window::title_length(hwnd);
    if length == 0 {
        return Err(window_not_available("window has no title"));
    }
    window::title(hwnd, length.min(MAX_WINDOW_TITLE_UTF16_UNITS))
        .ok_or_else(|| window_not_available("window title became unavailable"))
}

fn visible_window_bounds(hwnd: HWND) -> Result<RECT, PlatformError> {
    window::frame_rect(hwnd)
        .or_else(|_| window::rect(hwnd))
        .map_err(|error| win32_error("GetWindowRect", &error))
}

pub(super) fn find_window(window_id: &str) -> Result<WindowInfo, PlatformError> {
    find_window_with(window_id, Hidden::None)
}

/// Checks that the referenced window is still one `find_window_with` accepts, without renewing its
/// reference. Issuing one fails while the foreground changes, which it does when Windows switches
/// desktops, so a check that runs meanwhile must not do that.
pub(super) fn ensure_window(window_id: &str, hidden: Hidden) -> Result<(), PlatformError> {
    let (hwnd, _) = resolve_window_reference(window_id)?;
    ensure_window_target(hwnd, hidden)
}

pub(super) fn find_window_with(
    window_id: &str,
    hidden: Hidden,
) -> Result<WindowInfo, PlatformError> {
    let (hwnd, expected_process_id) = resolve_window_reference(window_id)?;
    let window = window_info_with(hwnd, hidden).map_err(|_| PlatformError::InvalidArgument {
        argument: "window_id".to_owned(),
        reason: if is_on_other_desktop(hwnd) {
            format!("window '{window_id}' is on another virtual desktop; begin a control session on it and call focus_window to switch there")
        } else {
            format!("visible window '{window_id}' was not found; call list_windows again")
        },
    })?;
    if window.process_id != expected_process_id {
        return Err(PlatformError::InvalidArgument {
            argument: "window_id".to_owned(),
            reason: "stale or recycled window ID; call list_windows again".to_owned(),
        });
    }
    Ok(WindowInfo {
        id: window_id.to_owned(),
        ..window
    })
}

pub(super) fn validate_window_wait(request: &WaitForWindowRequest) -> Result<(), PlatformError> {
    if request.window_id.is_none()
        && request.title_contains.is_none()
        && request.class_name.is_none()
        && request.process_id.is_none()
        && request.is_foreground.is_none()
    {
        return Err(PlatformError::InvalidArgument {
            argument: "match".to_owned(),
            reason: "provide at least one window match criterion".to_owned(),
        });
    }
    if request.timeout_ms > MAX_WAIT_MS {
        return Err(PlatformError::InvalidArgument {
            argument: "timeout_ms".to_owned(),
            reason: format!("must be at most {MAX_WAIT_MS}"),
        });
    }
    for (argument, value) in [
        ("window_id", request.window_id.as_deref()),
        ("title_contains", request.title_contains.as_deref()),
        ("class_name", request.class_name.as_deref()),
    ] {
        if value.is_some_and(str::is_empty) {
            return Err(PlatformError::InvalidArgument {
                argument: argument.to_owned(),
                reason: "must not be empty".to_owned(),
            });
        }
    }
    Ok(())
}

/// Matches every criterion except `window_id`, which callers resolve to a handle first.
pub(super) fn window_matches(window: &WindowInfo, request: &WaitForWindowRequest) -> bool {
    request.matches(window)
}

pub(super) fn resolve_window_reference(window_id: &str) -> Result<(HWND, u32), PlatformError> {
    super::target::resolve(window_id)
}

/// Class of the popup menus Windows creates in the process that opens them.
const MENU_CLASS: &str = "#32768";
/// Class of the list a drop-down combo box opens as a top-level window.
const DROP_DOWN_LIST_CLASS: &str = "ComboLBox";
/// Most popups one window capture shows. Each one is a bounded render, so this bounds the call;
/// a cascade of submenus stays well below it.
const MAX_CAPTURED_POPUPS: usize = 8;
/// Owner links followed to find whether a popup belongs to the captured window, or the desktop of
/// an owned window.
const MAX_OWNER_DEPTH: usize = 32;

/// What makes a top-level window one of a captured window's popups, apart from the same-process
/// rule: a menu or drop-down list, or an untitled `WS_POPUP` window whose owner chain reaches the
/// captured window.
struct PopupTraits<'a> {
    class: &'a str,
    titled: bool,
    popup_style: bool,
    owned_by_target: bool,
}

fn is_popup_kind(traits: &PopupTraits<'_>) -> bool {
    traits.class == MENU_CLASS
        || traits.class == DROP_DOWN_LIST_CLASS
        || (!traits.titled && traits.popup_style && traits.owned_by_target)
}

/// Whether `owner` is in `hwnd`'s owner chain.
fn owned_by(hwnd: HWND, owner: HWND) -> bool {
    let mut current = hwnd;
    for _ in 0..MAX_OWNER_DEPTH {
        match window::owner(current) {
            Ok(Some(next)) if next == owner => return true,
            Ok(Some(next)) => current = next,
            _ => return false,
        }
    }
    false
}

/// Visible and not cloaked by the compositor, such as a window on another virtual desktop.
fn is_shown(hwnd: HWND) -> bool {
    window::is_visible(hwnd) && !window::is_cloaked(hwnd)
}

/// Describes `hwnd` as a popup of `target` (reference `target_id`), or `None` if it is not one.
/// A popup must belong to the target's application by the same rule that admits input to it, so
/// a window of another process is never one, and a shell-host target keeps its narrow rule.
fn describe_popup(
    hwnd: HWND,
    target: HWND,
    target_id: &str,
    target_process: u32,
) -> Option<controlfreak_core::PopupWindow> {
    if hwnd == target || window_process_id(hwnd) != Some(target_process) || !is_shown(hwnd) {
        return None;
    }
    let class_name = window::class_name(hwnd).unwrap_or_default();
    let titled = window::title_length(hwnd) > 0;
    let popup_style = window::style(hwnd) & isize::try_from(WS_POPUP.0).unwrap_or(isize::MAX) != 0;
    let traits = PopupTraits {
        class: &class_name,
        titled,
        popup_style,
        owned_by_target: owned_by(hwnd, target),
    };
    if !is_popup_kind(&traits) || !super::target::window_serves_target(target_id, false, hwnd) {
        return None;
    }
    let rect = visible_window_bounds(hwnd).ok()?;
    let width = u32::try_from(rect.right.checked_sub(rect.left)?).ok()?;
    let height = u32::try_from(rect.bottom.checked_sub(rect.top)?).ok()?;
    if width == 0 || height == 0 {
        return None;
    }
    Some(controlfreak_core::PopupWindow {
        class_name,
        process_id: target_process,
        bounds: WindowBounds {
            left: rect.left,
            top: rect.top,
            width,
            height,
        },
        instance: hwnd.0 as u64,
    })
}

/// The visible popups of `target` (reference `target_id`), bottom first, so the topmost popup is
/// last. At most `MAX_CAPTURED_POPUPS`, the topmost ones.
pub(super) fn window_popups(
    target: HWND,
    target_id: &str,
) -> Result<Vec<(HWND, controlfreak_core::PopupWindow)>, PlatformError> {
    let _timer = controlfreak_core::timing::start("enumerate_popups");
    let target_process = window_process_id(target)
        .ok_or_else(|| window_not_available("window process ID is unavailable"))?;
    let mut handles = Vec::new();
    let result = window::enumerate(|hwnd| {
        handles.push(hwnd);
        handles.len() < MAX_WINDOW_CANDIDATES
    });
    // EnumWindows reports failure when the callback stops early at the candidate cap.
    if handles.len() < MAX_WINDOW_CANDIDATES {
        result.map_err(|error| win32_error("EnumWindows", &error))?;
    }
    Ok(popups_above(handles, target, |hwnd| {
        describe_popup(hwnd, target, target_id, target_process)
    }))
}

/// The described popups among `handles` (in z-order from the top, as `EnumWindows` gives them)
/// that lie above `target`, bottom first and at most `MAX_CAPTURED_POPUPS`, the topmost ones. A
/// popup below the target belongs to another window and would be drawn over the target.
fn popups_above<T>(
    handles: Vec<HWND>,
    target: HWND,
    mut describe: impl FnMut(HWND) -> Option<T>,
) -> Vec<(HWND, T)> {
    let mut popups: Vec<_> = handles
        .into_iter()
        .take_while(|hwnd| *hwnd != target)
        .filter_map(|hwnd| describe(hwnd).map(|popup| (hwnd, popup)))
        .take(MAX_CAPTURED_POPUPS)
        .collect();
    popups.reverse();
    popups
}

fn window_not_available(reason: &str) -> PlatformError {
    PlatformError::InvalidArgument {
        argument: "window".to_owned(),
        reason: reason.to_owned(),
    }
}

#[cfg(test)]
mod switch_result_tests {
    use super::*;
    use controlfreak_core::{
        ActionObservation, ObservationOptions, VirtualDesktopDirection,
        VirtualDesktopSwitchRequest, VirtualDesktopSwitchResult, VirtualDesktopTransition,
    };
    use windows::core::GUID;

    fn switch(
        before: Option<GUID>,
        after: Option<GUID>,
        before_left: bool,
    ) -> VirtualDesktopSwitchResult {
        let request = VirtualDesktopSwitchRequest {
            direction: VirtualDesktopDirection::Left,
            steps: 2,
            observation: ObservationOptions::default(),
        };
        let observation = ActionObservation {
            foreground_window: None,
            screenshot: None,
            settle: None,
        };
        desktop_switch_result(&request, before, after, before_left, observation)
    }

    #[test]
    fn a_missing_or_untracked_reading_confirms_only_a_left_start_and_changed_stays_raw() {
        let a = Some(GUID::from_u128(0xa));
        let b = Some(GUID::from_u128(0xb));
        let zero = Some(GUID::zeroed());
        for (before, after, before_left, expected) in [
            (a, None, false, (true, VirtualDesktopTransition::Unknown)),
            (
                a,
                None,
                true,
                (true, VirtualDesktopTransition::ConfirmedChanged),
            ),
            (
                None,
                None,
                false,
                (false, VirtualDesktopTransition::Unknown),
            ),
            (a, zero, false, (true, VirtualDesktopTransition::Unknown)),
            // The shell's desktop window in front after a switch to an empty desktop.
            (
                a,
                zero,
                true,
                (true, VirtualDesktopTransition::ConfirmedChanged),
            ),
            (
                zero,
                zero,
                false,
                (false, VirtualDesktopTransition::Unknown),
            ),
            (zero, None, true, (true, VirtualDesktopTransition::Unknown)),
            (None, zero, false, (true, VirtualDesktopTransition::Unknown)),
            (
                a,
                a,
                false,
                (false, VirtualDesktopTransition::ConfirmedUnchanged),
            ),
            (
                a,
                b,
                false,
                (true, VirtualDesktopTransition::ConfirmedChanged),
            ),
        ] {
            let result = switch(before, after, before_left);
            assert_eq!(
                (result.changed, result.transition),
                expected,
                "{before:?} -> {after:?}, before_left={before_left}"
            );
        }
    }

    #[test]
    fn an_untracked_reading_is_reported_as_an_unknown_id() {
        let a = GUID::from_u128(0xa);
        let result = switch(Some(a), Some(GUID::zeroed()), true);
        assert_eq!(result.before_id, Some(format!("{a:?}")));
        assert_eq!(result.after_id, None);
        assert_eq!(result.direction, VirtualDesktopDirection::Left);
        assert_eq!(result.requested_steps, 2);
    }
}

#[cfg(test)]
mod enumeration_tests {
    use super::*;

    #[test]
    fn menus_and_drop_down_lists_are_popups_and_other_windows_only_when_untitled_owned_popups() {
        let kind = |class: &str, titled: bool, popup_style: bool, owned_by_target: bool| {
            is_popup_kind(&PopupTraits {
                class,
                titled,
                popup_style,
                owned_by_target,
            })
        };
        assert!(kind(MENU_CLASS, false, true, false));
        assert!(kind(DROP_DOWN_LIST_CLASS, false, true, false));
        assert!(kind("Chrome_WidgetWin_1", false, true, true));
        // A titled window is a dialog or another top-level window, not a popup.
        assert!(!kind("Chrome_WidgetWin_1", true, true, true));
        assert!(!kind("Chrome_WidgetWin_1", false, false, true));
        // An untitled popup of the same process that the window does not own belongs to another
        // of its windows.
        assert!(!kind("Chrome_WidgetWin_1", false, true, false));
    }

    #[test]
    fn only_popups_above_the_window_are_taken_bottom_first_and_bounded() {
        let handle = |value: usize| HWND(value as *mut std::ffi::c_void);
        // z-order from the top: two popups, a plain window, the target, then a popup below it.
        let handles = [1, 2, 3, 10, 4].map(handle).to_vec();
        let popups = popups_above(handles, handle(10), |hwnd| {
            (hwnd != handle(3)).then_some(hwnd.0 as usize)
        });
        assert_eq!(
            popups.iter().map(|(_, value)| *value).collect::<Vec<_>>(),
            [2, 1]
        );
        // Many popups: the topmost ones are kept.
        let many: Vec<_> = (1..=20).map(handle).chain([handle(100)]).collect();
        let kept = popups_above(many, handle(100), |hwnd| Some(hwnd.0 as usize));
        assert_eq!(kept.len(), MAX_CAPTURED_POPUPS);
        assert_eq!(
            kept.first().map(|(_, value)| *value),
            Some(MAX_CAPTURED_POPUPS)
        );
        assert_eq!(kept.last().map(|(_, value)| *value), Some(1));
    }

    #[test]
    fn shared_reference_failures_abort_instead_of_reporting_an_empty_desktop() {
        let mut enumeration = WindowEnumeration::default();
        assert!(enumeration.accept(
            HWND::default(),
            Err(window_not_available("window disappeared"))
        ));
        assert!(enumeration.error.is_none());
        assert!(enumeration.accept(
            HWND::default(),
            Err(super::super::target::invalid("process exited"))
        ));
        assert!(enumeration.error.is_none());
        let failure = PlatformError::Unavailable {
            reason: "target reference initialization failed".into(),
        };
        assert!(!enumeration.accept(HWND::default(), Err(failure.clone())));
        assert_eq!(enumeration.error, Some(failure));
    }

    fn synthetic_window() -> WindowInfo {
        WindowInfo {
            id: String::new(),
            title: "fixture".into(),
            class_name: "fixture".into(),
            process_id: 1,
            bounds: WindowBounds {
                left: 0,
                top: 0,
                width: 1,
                height: 1,
            },
            display_id: "display".into(),
            is_foreground: false,
            is_minimized: false,
            owner: None,
        }
    }

    #[test]
    fn enumeration_stops_and_reports_truncation_at_the_candidate_cap() {
        let window = synthetic_window();
        let mut enumeration = WindowEnumeration::default();
        for _ in 0..MAX_WINDOW_CANDIDATES {
            assert!(enumeration.accept(HWND::default(), Ok(window.clone())));
        }
        assert!(!enumeration.truncated);
        assert!(!enumeration.accept(HWND::default(), Ok(window)));
        assert!(enumeration.truncated);
        assert_eq!(enumeration.candidates.len(), MAX_WINDOW_CANDIDATES);
    }

    /// The cap of `enumerate_windows` cuts the end of the list, so it must drop windows of other desktops first.
    #[test]
    fn windows_of_other_desktops_sort_after_every_window_of_the_current_one() {
        let candidate = |title: &str, hidden: bool, is_foreground: bool| WindowCandidate {
            hwnd: HWND::default(),
            window: WindowInfo {
                title: title.into(),
                is_foreground,
                ..synthetic_window()
            },
            hidden,
        };
        let mut candidates = [
            candidate("a elsewhere", true, false),
            candidate("z here", false, false),
            candidate("B elsewhere", true, false),
            candidate("m front", false, true),
            candidate("c here", false, false),
        ];
        sort_candidates(&mut candidates);
        assert_eq!(
            candidates.map(|candidate| candidate.window.title),
            ["m front", "c here", "z here", "a elsewhere", "B elsewhere"]
        );
    }

    #[test]
    fn a_desktop_the_shell_does_not_track_is_not_a_known_one() {
        use windows::core::GUID;
        let desktop = GUID::from_u128(0xa);
        assert_eq!(known_desktop(None), None);
        assert_eq!(known_desktop(Some(GUID::zeroed())), None);
        assert_eq!(known_desktop(Some(desktop)), Some(format!("{desktop:?}")));
    }
}
