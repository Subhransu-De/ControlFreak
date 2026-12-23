#![allow(unsafe_code)]

use controlfreak_core::VirtualDesktopDirection;

use super::{
    Duration, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, Instant, KEYBD_EVENT_FLAGS, KEYBDINPUT,
    KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, KEYEVENTF_UNICODE, Key, KeyChordRequest,
    MAX_CHORD_KEYS, MAX_CLICK_COUNT, MOUSE_EVENT_FLAGS, MOUSEEVENTF_HWHEEL, MOUSEEVENTF_LEFTDOWN,
    MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_RIGHTDOWN,
    MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_WHEEL, MOUSEINPUT, MOVE_FRAME_MS, MouseButton,
    MouseClickRequest, MutationControl, POINT, PlatformError, SendInput, SetCursorPos, VIRTUAL_KEY,
    current_cursor_position, size_of, thread, win32_error,
};

/// The foot of the text caret in the foreground window, in signed virtual-desktop pixels. `None`
/// when the application draws its own caret and reports none, or when Windows scales the window, so
/// its caret coordinates are not physical pixels. Reads places only, never text.
pub(super) fn caret() -> Option<POINT> {
    use windows::Win32::{
        Graphics::Gdi::{ClientToScreen, MONITOR_DEFAULTTONEAREST, MonitorFromWindow},
        UI::{
            HiDpi::{GetDpiForMonitor, GetDpiForWindow, MDT_EFFECTIVE_DPI},
            WindowsAndMessaging::{GUITHREADINFO, GetGUIThreadInfo},
        },
    };
    let mut gui = GUITHREADINFO {
        cbSize: u32::try_from(size_of::<GUITHREADINFO>()).ok()?,
        ..Default::default()
    };
    // SAFETY: `gui` is correctly sized writable storage; thread 0 asks for the foreground thread.
    unsafe { GetGUIThreadInfo(0, &raw mut gui) }.ok()?;
    let window = gui.hwndCaret;
    if window.is_invalid() || gui.rcCaret.bottom <= gui.rcCaret.top {
        return None;
    }
    let (mut across, mut down) = (0_u32, 0_u32);
    // SAFETY: `window` is only looked up, and both outputs are writable locals. A window that
    // closed in between makes the calls fail or return zero.
    let scaled = unsafe {
        let monitor = MonitorFromWindow(window, MONITOR_DEFAULTTONEAREST);
        GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &raw mut across, &raw mut down).is_err()
            || GetDpiForWindow(window) != across
    };
    let mut foot = POINT {
        x: gui.rcCaret.left,
        y: gui.rcCaret.bottom,
    };
    // SAFETY: `foot` is a writable local for this synchronous call.
    (!scaled && unsafe { ClientToScreen(window, &raw mut foot) }.as_bool()).then_some(foot)
}

/// Whether `move_cursor` checks that Windows put the pointer where it was sent.
#[derive(Clone, Copy)]
pub(super) enum Placement {
    /// A plain move. The result reports wherever the pointer ended up.
    Unchecked,
    /// The approach of a click, scroll or drag. `SetCursorPos` succeeds even when Windows keeps
    /// the pointer inside another program's `ClipCursor` rectangle, and button and wheel events
    /// fire wherever the pointer is, so a pointer that Windows left elsewhere stops the action
    /// with `pointer_not_placed` before it can press anything there.
    Verified,
}

pub(super) fn move_cursor<F>(
    operation: &str,
    start: POINT,
    target: POINT,
    duration_ms: u32,
    placement: Placement,
    control: &MutationControl,
    validate_target: F,
) -> Result<(), PlatformError>
where
    F: FnMut(POINT) -> Result<(), PlatformError>,
{
    let _timer = controlfreak_core::timing::start("move_cursor");
    move_cursor_with(
        operation,
        start,
        target,
        duration_ms,
        control,
        validate_target,
        |point| {
            place_pointer(
                point,
                placement,
                |point| {
                    // SAFETY: SetCursorPos takes signed screen coordinates and retains no
                    // references.
                    unsafe { SetCursorPos(point.x, point.y) }
                        .map_err(|error| win32_error("SetCursorPos", &error))
                },
                current_cursor_position,
            )
        },
    )
}

/// Sets the pointer and, when placement is checked, returns where Windows left it after the
/// first and the last try. A mismatch gets one more try: a clip puts the pointer on the same
/// edge again, a hand that moved the mouse between setting and reading lets the second try
/// land, and a pointer that is still moving is somewhere else each time.
fn place_pointer(
    point: POINT,
    placement: Placement,
    mut set: impl FnMut(POINT) -> Result<(), PlatformError>,
    mut read: impl FnMut() -> Result<POINT, PlatformError>,
) -> Result<Option<[POINT; 2]>, PlatformError> {
    set(point)?;
    if matches!(placement, Placement::Unchecked) {
        return Ok(None);
    }
    let first = read()?;
    if first == point {
        return Ok(Some([first, first]));
    }
    set(point)?;
    Ok(Some([first, read()?]))
}

/// Moves the pointer from `start` to `target`, validating each point before `set_position`.
/// `set_position` returns where Windows left the pointer when placement is checked, and `None`
/// when it is not. Once `set_position` returns, the move is recorded as accepted before the
/// placement check, so a refusal there still reports that the pointer moved; if `set_position`
/// fails, including when the pointer cannot be read back, delivery stays unknown.
fn move_cursor_with(
    operation: &str,
    start: POINT,
    target: POINT,
    duration_ms: u32,
    control: &MutationControl,
    mut validate_target: impl FnMut(POINT) -> Result<(), PlatformError>,
    mut set_position: impl FnMut(POINT) -> Result<Option<[POINT; 2]>, PlatformError>,
) -> Result<(), PlatformError> {
    let mut move_to = |point: POINT| {
        validate_target(point)?;
        control.check(operation)?;
        control.dispatch_started();
        let left_at = set_position(point)?;
        control.dispatch_accepted(0);
        left_at.map_or(Ok(()), |readings| {
            ensure_pointer_placed(operation, point, readings)
        })
    };
    control.check(operation)?;
    if duration_ms == 0 {
        return move_to(target);
    }

    let steps = u64::from(duration_ms).div_ceil(MOVE_FRAME_MS).max(1);
    let started = Instant::now();
    for step in 1..=steps {
        control.check(operation)?;
        let target_elapsed = Duration::from_millis(u64::from(duration_ms) * step / steps);
        if let Some(remaining) = target_elapsed.checked_sub(started.elapsed()) {
            control.wait(operation, remaining)?;
        }
        move_to(POINT {
            x: interpolate(start.x, target.x, step, steps),
            y: interpolate(start.y, target.y, step, steps),
        })?;
    }
    Ok(())
}

/// Refuses to continue when Windows left the pointer somewhere other than `requested`.
/// `SetCursorPos` reports success when it keeps the pointer inside a `ClipCursor` rectangle,
/// so only reading the pointer back shows where it went. `readings` are the first and last
/// read-backs of `place_pointer`: the same wrong point twice is a clip, two different wrong
/// points are a pointer that someone is moving.
fn ensure_pointer_placed(
    operation: &str,
    requested: POINT,
    [first, last]: [POINT; 2],
) -> Result<(), PlatformError> {
    if last == requested {
        return Ok(());
    }
    if first != last {
        return Err(PlatformError::failed(
            controlfreak_core::FailureCause::PointerMoved,
            operation,
            "the pointer kept moving away from the requested point; observe again before retrying",
        ));
    }
    Err(PlatformError::failed(
        controlfreak_core::FailureCause::PointerNotPlaced,
        operation,
        format!(
            "Windows left the pointer at ({}, {}) instead of the requested ({}, {}) in \
             virtual-desktop pixels, usually because another program confines the pointer; \
             observe before deciding how to continue",
            last.x, last.y, requested.x, requested.y
        ),
    ))
}

fn mouse_input(flags: MOUSE_EVENT_FLAGS, data: i32) -> INPUT {
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                mouseData: u32::from_ne_bytes(data.to_ne_bytes()),
                dwFlags: flags,
                ..Default::default()
            },
        },
    }
}

pub(super) fn validate_key_chord(request: &KeyChordRequest) -> Result<(), PlatformError> {
    if request.keys.is_empty() || request.keys.len() > MAX_CHORD_KEYS {
        return Err(PlatformError::InvalidArgument {
            argument: "keys".to_owned(),
            reason: format!("must contain between 1 and {MAX_CHORD_KEYS} keys"),
        });
    }
    let unique: std::collections::HashSet<Key> = request.keys.iter().copied().collect();
    if unique.len() != request.keys.len() {
        return Err(PlatformError::InvalidArgument {
            argument: "keys".to_owned(),
            reason: "must not contain duplicate keys".to_owned(),
        });
    }
    Ok(())
}

pub(super) fn validate_modifiers(modifiers: &[Key]) -> Result<(), PlatformError> {
    if modifiers.len() > 4
        || modifiers
            .iter()
            .any(|key| !matches!(key, Key::Ctrl | Key::Alt | Key::Shift | Key::Win))
    {
        return Err(PlatformError::InvalidArgument {
            argument: "modifiers".to_owned(),
            reason: "may contain only ctrl, alt, shift, and win".to_owned(),
        });
    }
    let unique: std::collections::HashSet<Key> = modifiers.iter().copied().collect();
    if unique.len() != modifiers.len() {
        return Err(PlatformError::InvalidArgument {
            argument: "modifiers".to_owned(),
            reason: "must not contain duplicate keys".to_owned(),
        });
    }
    Ok(())
}

pub(super) fn validate_click_request(request: &MouseClickRequest) -> Result<(), PlatformError> {
    if request.click_count == 0 || request.click_count > MAX_CLICK_COUNT {
        return Err(PlatformError::InvalidArgument {
            argument: "click_count".to_owned(),
            reason: format!("must be between 1 and {MAX_CLICK_COUNT}"),
        });
    }
    validate_modifiers(&request.modifiers)
}

fn keyboard_input(key: Key, key_up: bool) -> INPUT {
    let (virtual_key, extended) = virtual_key(key);
    let mut flags = if key_up {
        KEYEVENTF_KEYUP
    } else {
        KEYBD_EVENT_FLAGS::default()
    };
    if extended {
        flags |= KEYEVENTF_EXTENDEDKEY;
    }
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: virtual_key,
                dwFlags: flags,
                ..Default::default()
            },
        },
    }
}

fn unicode_input(unit: u16, key_up: bool) -> INPUT {
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VIRTUAL_KEY(0),
                wScan: unit,
                dwFlags: KEYEVENTF_UNICODE
                    | if key_up {
                        KEYEVENTF_KEYUP
                    } else {
                        KEYBD_EVENT_FLAGS::default()
                    },
                ..Default::default()
            },
        },
    }
}

pub(super) fn send_key_chord<F>(
    operation: &str,
    keys: &[Key],
    control: &MutationControl,
    mut validate_target: F,
) -> Result<(), PlatformError>
where
    F: FnMut() -> Result<(), PlatformError>,
{
    control.check(operation)?;
    ensure_keys_press_alone(keys, native_layout_answer)?;
    let inputs = key_chord_inputs(keys);
    validate_target()?;
    send_releasing_native(operation, &inputs, control)
}

/// The operation name of the desktop switch in refusals and cancellation.
pub(super) const DESKTOP_SWITCH_OPERATION: &str = "switch_virtual_desktop";

/// Sends the desktop-switch shortcut `steps` times. `validate` runs before every hop with the
/// zero-based hop number: the first hop checks the approved target in full, later hops check
/// only what still applies once the desktop has changed (see `target::validate_after_switch`).
/// Progress is cumulative, so a failure or cancellation after some hops leaves
/// `PartiallySent` with the events of the completed hops.
pub(super) fn send_desktop_switch_hops(
    direction: VirtualDesktopDirection,
    steps: u8,
    control: &MutationControl,
    validate: impl FnMut(u8) -> Result<(), PlatformError>,
    settle: impl FnMut(),
) -> Result<(), PlatformError> {
    let arrow = match direction {
        VirtualDesktopDirection::Left => Key::ArrowLeft,
        VirtualDesktopDirection::Right => Key::ArrowRight,
    };
    send_desktop_switch_hops_with(
        DESKTOP_SWITCH_OPERATION,
        &key_chord_inputs(&[Key::Ctrl, Key::Win, arrow]),
        steps,
        control,
        validate,
        key_is_down,
        native_send_inputs,
        settle,
    )
}

#[allow(clippy::too_many_arguments)]
fn send_desktop_switch_hops_with(
    operation: &str,
    inputs: &[INPUT],
    steps: u8,
    control: &MutationControl,
    mut validate: impl FnMut(u8) -> Result<(), PlatformError>,
    mut is_down: impl FnMut(i32) -> bool,
    mut send: impl FnMut(&[INPUT]) -> Result<usize, PlatformError>,
    mut settle: impl FnMut(),
) -> Result<(), PlatformError> {
    for hop in 0..steps {
        control.check(operation)?;
        validate(hop)?;
        send_releasing_if_idle(operation, inputs, control, &mut is_down, &mut send)?;
        settle();
    }
    Ok(())
}

pub(super) fn key_chord_inputs(keys: &[Key]) -> Vec<INPUT> {
    let mut inputs = Vec::with_capacity(keys.len() * 2);
    inputs.extend(keys.iter().copied().map(|key| keyboard_input(key, false)));
    inputs.extend(
        keys.iter()
            .rev()
            .copied()
            .map(|key| keyboard_input(key, true)),
    );
    inputs
}

/// Types `utf16`, stopping between keystrokes with `deadline_reached` once `timeout` has passed
/// since the call. Without a timeout, typing runs until it is finished, refused or stopped.
pub(super) fn send_unicode_text<F>(
    utf16: &[u16],
    timeout: Option<Duration>,
    control: &MutationControl,
    validate_target: F,
) -> Result<(), PlatformError>
where
    F: FnMut() -> Result<(), PlatformError>,
{
    let deadline = TypingDeadline::after(timeout, Instant::now);
    let at = deadline.at;
    send_text_checking_held_keys(
        utf16,
        control,
        &deadline,
        validate_target,
        native_send_inputs,
        key_is_down,
        |control| wait_for_previous_keystroke(control, at),
    )
}

/// The end of one typing run's `timeout_ms`, read from a clock that tests replace.
struct TypingDeadline<C> {
    at: Option<Instant>,
    now: C,
}

impl<C: Fn() -> Instant> TypingDeadline<C> {
    /// A deadline `timeout` from now, or none.
    fn after(timeout: Option<Duration>, now: C) -> Self {
        let at = timeout.and_then(|timeout| now().checked_add(timeout));
        Self { at, now }
    }

    /// Refuses the next keystroke once the deadline has passed.
    fn check(&self) -> Result<(), PlatformError> {
        match self.at {
            Some(at) if (self.now)() >= at => Err(deadline_reached()),
            _ => Ok(()),
        }
    }
}

fn deadline_reached() -> PlatformError {
    PlatformError::failed(
        controlfreak_core::FailureCause::DeadlineReached,
        "type_text",
        "typing reached its timeout_ms before the text was finished and stopped between two \
         keystrokes; input.sent_events shows how much was sent, so observe the target before \
         typing the rest",
    )
}

#[cfg(test)]
fn send_unicode_text_with<F, S, P>(
    utf16: &[u16],
    control: &MutationControl,
    validate_target: F,
    send: S,
    pace: P,
) -> Result<(), PlatformError>
where
    F: FnMut() -> Result<(), PlatformError>,
    S: FnMut(&[INPUT]) -> Result<usize, PlatformError>,
    P: FnMut(&MutationControl) -> Result<(), PlatformError>,
{
    send_text_checking_held_keys(
        utf16,
        control,
        &TypingDeadline::after(None, Instant::now),
        validate_target,
        send,
        |_| false,
        pace,
    )
}

/// Pause between two typed keystrokes, after the keyboard-focus window has answered, so an
/// application that takes several queued keystrokes before translating them is likely to have
/// translated the earlier one. Close to the per-key delay of other input tools (`AutoHotkey`'s
/// `SendEvent` waits 10 ms, xdotool 12 ms).
const KEYSTROKE_GAP: Duration = Duration::from_millis(10);
/// Longest wait for the keyboard-focus window to answer before typing stops.
const KEYSTROKE_ANSWER_LIMIT: Duration = Duration::from_secs(5);
/// One answer wait. Cancellation is checked between them.
const KEYSTROKE_ANSWER_SLICE_MS: u32 = 100;

/// What the keyboard-focus window's thread did with one `WM_NULL`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Answer {
    /// It retrieved messages since the question was sent. That shows it is responsive, not that
    /// it took the earlier keystroke: a thread that retrieves only some messages can answer
    /// without taking keyboard input.
    Answered,
    /// It did not retrieve messages within one slice.
    Busy,
    /// It cannot be asked: no window, a window that is gone, or a refused message. Pacing falls
    /// back to the gap, and the next target validation reports a lost target.
    Unavailable,
}

/// Paces the keystroke about to be sent behind earlier input: waits until the window that
/// receives keystrokes answers (its thread is retrieving messages), pauses `KEYSTROKE_GAP`, then
/// waits for another answer (it is retrieving messages again, not stuck handling the keystroke).
/// Both waits end at `deadline`, so a busy window cannot hold typing past the run's `timeout_ms`
/// by more than one answer slice and the gap.
fn wait_for_previous_keystroke(
    control: &MutationControl,
    deadline: Option<Instant>,
) -> Result<(), PlatformError> {
    let _timer = controlfreak_core::timing::start("keystroke_pace");
    // Resolved once: if focus moves between the two waits, the second asks the old window, and
    // the target validation before the keystroke reports the move.
    let window = keystroke_recipient();
    let ask = || ask_window(window);
    wait_for_answer(control, KEYSTROKE_ANSWER_LIMIT, deadline, ask)?;
    thread::sleep(KEYSTROKE_GAP);
    wait_for_answer(control, KEYSTROKE_ANSWER_LIMIT, deadline, ask)
}

/// The window keystrokes go to: the keyboard focus of the foreground thread, which can belong
/// to another thread or process than the foreground frame, or the foreground window itself.
fn keystroke_recipient() -> windows::Win32::Foundation::HWND {
    use windows::Win32::UI::WindowsAndMessaging::{
        GUITHREADINFO, GetForegroundWindow, GetGUIThreadInfo,
    };
    let mut gui = GUITHREADINFO {
        cbSize: u32::try_from(size_of::<GUITHREADINFO>()).unwrap_or(0),
        ..Default::default()
    };
    // SAFETY: `gui` is a correctly sized writable record for the synchronous call; zero queries
    // the foreground thread.
    if unsafe { GetGUIThreadInfo(0, &raw mut gui) }.is_ok() && !gui.hwndFocus.is_invalid() {
        return gui.hwndFocus;
    }
    // SAFETY: GetForegroundWindow takes no arguments and returns a handle value only.
    unsafe { GetForegroundWindow() }
}

fn ask_window(window: windows::Win32::Foundation::HWND) -> Answer {
    use windows::Win32::{
        Foundation::{ERROR_SUCCESS, ERROR_TIMEOUT, GetLastError, LPARAM, SetLastError, WPARAM},
        UI::WindowsAndMessaging::{SMTO_NORMAL, SendMessageTimeoutW, WM_NULL},
    };
    if window.is_invalid() {
        return Answer::Unavailable;
    }
    let mut result = 0_usize;
    // SAFETY: SetLastError writes only this thread's last-error value. SendMessageTimeoutW does
    // not set it on every failure, so it is cleared first to tell a timeout from other failures.
    unsafe { SetLastError(ERROR_SUCCESS) };
    // SAFETY: WM_NULL carries no pointers and the receiver ignores it. `result` is writable for
    // the synchronous call. A window that is destroyed meanwhile fails the call instead.
    let answered = unsafe {
        SendMessageTimeoutW(
            window,
            WM_NULL,
            WPARAM(0),
            LPARAM(0),
            SMTO_NORMAL,
            KEYSTROKE_ANSWER_SLICE_MS,
            Some(&raw mut result),
        )
    };
    if answered.0 != 0 {
        return Answer::Answered;
    }
    // SAFETY: GetLastError reads only this thread's last-error value, cleared before the call.
    let error = unsafe { GetLastError() };
    if error == ERROR_TIMEOUT {
        Answer::Busy
    } else {
        Answer::Unavailable
    }
}

/// Asks until the window answers, cannot be asked, or stays busy past `limit`, and stops with
/// `deadline_reached` once the run's `deadline` has passed.
fn wait_for_answer(
    control: &MutationControl,
    limit: Duration,
    deadline: Option<Instant>,
    mut ask: impl FnMut() -> Answer,
) -> Result<(), PlatformError> {
    let started = Instant::now();
    loop {
        control.check("type_text")?;
        if deadline.is_some_and(|at| Instant::now() >= at) {
            return Err(deadline_reached());
        }
        match ask() {
            Answer::Answered | Answer::Unavailable => return Ok(()),
            Answer::Busy if started.elapsed() < limit => {}
            Answer::Busy => {
                return Err(PlatformError::failed(
                    controlfreak_core::FailureCause::TargetNotResponding,
                    "type_text",
                    format!(
                        "the window receiving keystrokes stopped processing input for {} s, so \
                         typing stopped; observe it before typing the rest",
                        limit.as_secs()
                    ),
                ));
            }
        }
    }
}

/// Virtual keys of the four modifiers: Shift, Ctrl, Alt, and the left and right Win keys.
const HELD_MODIFIER_KEYS: [i32; 5] = [0x10, 0x11, 0x12, 0x5B, 0x5C];

/// Refuses input while the person holds a modifier. Windows combines a held modifier with every
/// injected key, click and wheel turn: Delete arrives as Shift+Delete, Tab as Alt+Tab, a click as
/// a Ctrl-click, and a held Alt can turn typed characters into menu mnemonics. A modifier that the
/// request names itself is refused by the requested-key check, so any held modifier refuses.
///
/// Call it only before input that presses something, never before a release or cleanup. The
/// server's own modifiers never trigger it: a chord and a typed keystroke release what they
/// pressed before the next check, a multi-click recheck ignores the modifiers the click holds,
/// and a drag is checked before its press but not between the press and the release.
pub(super) fn ensure_no_modifier_held(operation: &str) -> Result<(), PlatformError> {
    ensure_no_modifier_held_with(operation, key_is_down)
}

fn ensure_no_modifier_held_with(
    operation: &str,
    is_down: impl FnMut(i32) -> bool,
) -> Result<(), PlatformError> {
    ensure_no_other_modifier_held(operation, &[], is_down)
}

/// The modifier check for an action that already holds the modifiers `owned` itself.
fn ensure_no_other_modifier_held(
    operation: &str,
    owned: &[i32],
    mut is_down: impl FnMut(i32) -> bool,
) -> Result<(), PlatformError> {
    if HELD_MODIFIER_KEYS
        .iter()
        .any(|key| !owned.contains(key) && is_down(*key))
    {
        return Err(PlatformError::failed(
            controlfreak_core::FailureCause::KeyHeld,
            operation,
            "a modifier key (Shift, Ctrl, Alt or Win) is held and would change this input; \
             release it before retrying",
        ));
    }
    Ok(())
}

/// Refuses input that presses a key or button the person already holds, or that a held modifier
/// would change. Nothing is sent when it refuses.
fn ensure_input_idle(
    operation: &str,
    inputs: &[INPUT],
    mut is_down: impl FnMut(i32) -> bool,
) -> Result<(), PlatformError> {
    if any_requested_input_held(inputs, &mut is_down) {
        return Err(PlatformError::failed(
            controlfreak_core::FailureCause::KeyHeld,
            operation,
            "a requested key or mouse button is already held; release it before retrying",
        ));
    }
    ensure_no_modifier_held_with(operation, is_down)
}

/// Types one keystroke per `SendInput` call, each paced behind whatever the application was
/// handling before it, including input from an earlier call such as a previous `run_actions` step.
///
/// A `WM_KEYDOWN` for a Unicode packet (`VK_PACKET`) does not carry its character. Windows keeps
/// the character of the packet most recently taken from the thread's queue, and
/// `TranslateMessage` reads it from there. An application that takes several queued keystrokes
/// before translating them, as a busy UI framework can, turns all of them into the last
/// character: a greeting sent as one burst arrived in Notepad as "Hello,!!!!!!!!!!!". So
/// every UTF-16 unit goes alone, and `pace` holds the next one back while the application looks
/// busy. Nothing outside the application can see when it took or translated a keystroke, so
/// pacing makes this unlikely rather than impossible, and the result never claims the effect.
///
/// The target is validated before every unit, because pacing leaves time for the foreground to
/// change. That includes the second half of a surrogate pair, whose halves are paced separately
/// so an application that took both before translating could not get two low surrogates. A
/// refusal or cancellation between the halves stops before the second half: a refusal because
/// it could reach another window, a cancellation because a stop means no more input. Either way
/// the progress records `split_character`, so the result says the application got half a
/// character.
///
/// The `deadline` is checked after the pacing of every unit, where cancellation is checked, and
/// stops typing the same way: it never lets the second half of a pair out once it has passed,
/// and records the split.
///
/// Every unit is refused while the person holds a modifier, like `press_keys`: a held Alt can
/// turn typed characters into menu mnemonics, and a held modifier turns Enter and Tab into
/// shortcuts (Alt+Tab, Ctrl+Enter). Unicode packets carry no virtual key, so only the Enter and
/// Tab segments can also repeat a key the person already holds. Each refusal comes before any
/// input of that unit is sent.
fn send_text_checking_held_keys<F, S, P>(
    utf16: &[u16],
    control: &MutationControl,
    deadline: &TypingDeadline<impl Fn() -> Instant>,
    mut validate_target: F,
    mut send: S,
    mut is_down: impl FnMut(i32) -> bool,
    mut pace: P,
) -> Result<(), PlatformError>
where
    F: FnMut() -> Result<(), PlatformError>,
    S: FnMut(&[INPUT]) -> Result<usize, PlatformError>,
    P: FnMut(&MutationControl) -> Result<(), PlatformError>,
{
    for segment in text_segments(utf16) {
        match segment {
            TextSegment::Text(units) => {
                for (index, unit) in units.iter().enumerate() {
                    let sent_before = control.progress().sent_events;
                    let typed = type_unit(
                        *unit,
                        control,
                        deadline,
                        &mut validate_target,
                        &mut send,
                        &mut is_down,
                        &mut pace,
                    );
                    if let Err(error) = typed {
                        if stopped_inside_pair(units, index, sent_before, control) {
                            control.split_character();
                        }
                        return Err(error);
                    }
                }
            }
            TextSegment::Key(key) => {
                pace_or_refuse(control, &mut pace, &mut validate_target)?;
                control.check("type_text")?;
                deadline.check()?;
                let inputs = [keyboard_input(key, false), keyboard_input(key, true)];
                validate_target()?;
                ensure_input_idle("type_text", &inputs, &mut is_down)?;
                send_releasing("type_text", &inputs, control, &mut send)?;
            }
        }
    }
    Ok(())
}

/// Paces, checks and sends one UTF-16 unit as a Unicode keystroke.
fn type_unit(
    unit: u16,
    control: &MutationControl,
    deadline: &TypingDeadline<impl Fn() -> Instant>,
    validate_target: &mut impl FnMut() -> Result<(), PlatformError>,
    send: &mut impl FnMut(&[INPUT]) -> Result<usize, PlatformError>,
    is_down: &mut impl FnMut(i32) -> bool,
    pace: &mut impl FnMut(&MutationControl) -> Result<(), PlatformError>,
) -> Result<(), PlatformError> {
    pace_or_refuse(control, pace, validate_target)?;
    control.check("type_text")?;
    deadline.check()?;
    validate_target()?;
    // After validation, which queries windows, so the check is the last before dispatch.
    ensure_no_modifier_held_with("type_text", is_down)?;
    let inputs = [unicode_input(unit, false), unicode_input(unit, true)];
    send_releasing("type_text", &inputs, control, send)
}

/// Whether typing that failed at `units[index]` left the application with the high half of a
/// surrogate pair and no low half. A unit arrives with its key-down, so a high half counts as
/// sent once any of its events was accepted, and a low half as not sent only when none was and
/// delivery is known; an unknown dispatch is reported by `input_outcome` instead. Well-formed
/// UTF-16 puts every low half right after its high half, inside one text segment.
fn stopped_inside_pair(
    units: &[u16],
    index: usize,
    sent_before: u64,
    control: &MutationControl,
) -> bool {
    const HIGH: std::ops::RangeInclusive<u16> = 0xD800..=0xDBFF;
    const LOW: std::ops::RangeInclusive<u16> = 0xDC00..=0xDFFF;
    let progress = control.progress();
    let unit_sent = progress.sent_events > sent_before;
    let unit = units[index];
    if HIGH.contains(&unit) {
        unit_sent && units.get(index + 1).is_some_and(|next| LOW.contains(next))
    } else if LOW.contains(&unit) {
        !unit_sent
            && progress.input_outcome != controlfreak_core::InputOutcome::Unknown
            && index > 0
            && HIGH.contains(&units[index - 1])
    } else {
        false
    }
}

/// Paces the next keystroke. If the window did not answer, it may belong to an application that
/// took the foreground meanwhile, so a target refusal is reported instead. A cancellation is
/// reported as it is.
fn pace_or_refuse(
    control: &MutationControl,
    pace: &mut impl FnMut(&MutationControl) -> Result<(), PlatformError>,
    validate_target: &mut impl FnMut() -> Result<(), PlatformError>,
) -> Result<(), PlatformError> {
    pace(control).or_else(|error| {
        if error.reason_code() == Some("target_not_responding") {
            validate_target()?;
        }
        Err(error)
    })
}

/// One run of `type_text` input: characters sent as Unicode packets, or a key that must be
/// pressed as a key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TextSegment<'a> {
    Text(&'a [u16]),
    Key(Key),
}

/// Splits text so line breaks and tabs become Enter and Tab key presses. A Unicode packet for
/// U+000A, U+000D or U+0009 reaches a control as a character, and many controls ignore it
/// instead of submitting a form, inserting a line or moving focus. `\r\n` is one Enter; a lone
/// `\r` or `\n` is also one Enter.
fn text_segments(utf16: &[u16]) -> Vec<TextSegment<'_>> {
    const TAB: u16 = 0x09;
    const LINE_FEED: u16 = 0x0A;
    const CARRIAGE_RETURN: u16 = 0x0D;
    let mut segments = Vec::new();
    let mut start = 0;
    let mut index = 0;
    while index < utf16.len() {
        let key = match utf16[index] {
            TAB => Key::Tab,
            LINE_FEED | CARRIAGE_RETURN => Key::Enter,
            _ => {
                index += 1;
                continue;
            }
        };
        if start < index {
            segments.push(TextSegment::Text(&utf16[start..index]));
        }
        segments.push(TextSegment::Key(key));
        index += if utf16[index] == CARRIAGE_RETURN && utf16.get(index + 1) == Some(&LINE_FEED) {
            2
        } else {
            1
        };
        start = index;
    }
    if start < utf16.len() {
        segments.push(TextSegment::Text(&utf16[start..]));
    }
    segments
}

/// The virtual key for `key` under the foreground window's keyboard layout.
fn virtual_key(key: Key) -> (VIRTUAL_KEY, bool) {
    virtual_key_with(key, native_layout_answer)
}

/// What the active keyboard layout says about typing one character with a single key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LayoutAnswer {
    /// This virtual key types it with no modifier.
    Unshifted(u16),
    /// The layout types it only with Shift, Ctrl or `AltGr` held, so no key on its own types it.
    NeedsModifier,
    /// The layout cannot say, or has no key for it.
    Unavailable,
}

/// Refuses a chord with a named punctuation key that the active layout types only with Shift or
/// `AltGr`. Sending the US virtual key instead would press a key that types another character
/// (on a German layout, `slash` would send the key that types `-`), and a key press cannot carry
/// the modifier without changing what the chord means. `type_text` types the character itself.
fn ensure_keys_press_alone(
    keys: &[Key],
    layout: impl Fn(char) -> LayoutAnswer,
) -> Result<(), PlatformError> {
    for key in keys {
        if let Some(character) = oem_character(*key)
            && layout(character) == LayoutAnswer::NeedsModifier
        {
            let advice = if keys.len() > 1 {
                "name the key combination your layout uses for it instead (for example ctrl+shift+7), or use type_text if you only need the character"
            } else {
                "use type_text to type it"
            };
            return Err(PlatformError::InvalidArgument {
                argument: "keys".to_owned(),
                reason: format!(
                    "the active keyboard layout types '{character}' only with Shift or AltGr held, so the key '{}' cannot be pressed on its own; {advice}",
                    key.canonical_name()
                ),
            });
        }
    }
    Ok(())
}

/// The character a layout-dependent OEM key types without modifiers. Comma, period, minus and
/// plus keep one virtual key on every layout, so they need no lookup.
const fn oem_character(key: Key) -> Option<char> {
    Some(match key {
        Key::Semicolon => ';',
        Key::Slash => '/',
        Key::Backtick => '`',
        Key::LeftBracket => '[',
        Key::Backslash => '\\',
        Key::RightBracket => ']',
        Key::Quote => '\'',
        _ => return None,
    })
}

/// Virtual keys of the punctuation, numpad, system and media keys; zero for any other key, which
/// `every_key_has_its_own_virtual_key` rules out. The punctuation codes are the US ones.
const fn symbol_and_system_code(key: Key) -> u16 {
    match key {
        Key::Semicolon => 0xBA,
        Key::Slash => 0xBF,
        Key::Backtick => 0xC0,
        Key::LeftBracket => 0xDB,
        Key::Backslash => 0xDC,
        Key::RightBracket => 0xDD,
        Key::Quote => 0xDE,
        Key::Comma => 0xBC,
        Key::Period => 0xBE,
        Key::Minus => 0xBD,
        Key::Equals => 0xBB,
        Key::Numpad0 => 0x60,
        Key::Numpad1 => 0x61,
        Key::Numpad2 => 0x62,
        Key::Numpad3 => 0x63,
        Key::Numpad4 => 0x64,
        Key::Numpad5 => 0x65,
        Key::Numpad6 => 0x66,
        Key::Numpad7 => 0x67,
        Key::Numpad8 => 0x68,
        Key::Numpad9 => 0x69,
        Key::NumpadMultiply => 0x6A,
        Key::NumpadAdd => 0x6B,
        Key::NumpadSubtract => 0x6D,
        Key::NumpadDecimal => 0x6E,
        Key::NumpadDivide => 0x6F,
        Key::NumLock => 0x90,
        Key::PrintScreen => 0x2C,
        Key::CapsLock => 0x14,
        Key::ScrollLock => 0x91,
        Key::Pause => 0x13,
        Key::Menu => 0x5D,
        Key::VolumeMute => 0xAD,
        Key::VolumeDown => 0xAE,
        Key::VolumeUp => 0xAF,
        Key::MediaNext => 0xB0,
        Key::MediaPrevious => 0xB1,
        Key::MediaStop => 0xB2,
        Key::MediaPlayPause => 0xB3,
        _ => 0,
    }
}

/// Maps a key to a virtual key. `layout` answers which unshifted virtual key types a character on
/// the active layout. A named punctuation key means "the key that types this character", so a
/// layout that types it unshifted decides the code. When the layout cannot say, or has no key for
/// the character, the US virtual key is used. A layout that needs Shift or `AltGr` for it never
/// gets this far: `ensure_keys_press_alone` refuses such a chord first.
fn virtual_key_with(key: Key, layout: impl FnOnce(char) -> LayoutAnswer) -> (VIRTUAL_KEY, bool) {
    let code = match key {
        Key::Backspace => 0x08,
        Key::Tab => 0x09,
        Key::Enter => 0x0D,
        Key::Shift => 0x10,
        Key::Ctrl => 0x11,
        Key::Alt => 0x12,
        Key::Escape => 0x1B,
        Key::Space => 0x20,
        Key::PageUp => 0x21,
        Key::PageDown => 0x22,
        Key::End => 0x23,
        Key::Home => 0x24,
        Key::ArrowLeft => 0x25,
        Key::ArrowUp => 0x26,
        Key::ArrowRight => 0x27,
        Key::ArrowDown => 0x28,
        Key::Insert => 0x2D,
        Key::Delete => 0x2E,
        Key::Digit0 => 0x30,
        Key::Digit1 => 0x31,
        Key::Digit2 => 0x32,
        Key::Digit3 => 0x33,
        Key::Digit4 => 0x34,
        Key::Digit5 => 0x35,
        Key::Digit6 => 0x36,
        Key::Digit7 => 0x37,
        Key::Digit8 => 0x38,
        Key::Digit9 => 0x39,
        Key::A => 0x41,
        Key::B => 0x42,
        Key::C => 0x43,
        Key::D => 0x44,
        Key::E => 0x45,
        Key::F => 0x46,
        Key::G => 0x47,
        Key::H => 0x48,
        Key::I => 0x49,
        Key::J => 0x4A,
        Key::K => 0x4B,
        Key::L => 0x4C,
        Key::M => 0x4D,
        Key::N => 0x4E,
        Key::O => 0x4F,
        Key::P => 0x50,
        Key::Q => 0x51,
        Key::R => 0x52,
        Key::S => 0x53,
        Key::T => 0x54,
        Key::U => 0x55,
        Key::V => 0x56,
        Key::W => 0x57,
        Key::X => 0x58,
        Key::Y => 0x59,
        Key::Z => 0x5A,
        Key::Win => 0x5B,
        Key::F1 => 0x70,
        Key::F2 => 0x71,
        Key::F3 => 0x72,
        Key::F4 => 0x73,
        Key::F5 => 0x74,
        Key::F6 => 0x75,
        Key::F7 => 0x76,
        Key::F8 => 0x77,
        Key::F9 => 0x78,
        Key::F10 => 0x79,
        Key::F11 => 0x7A,
        Key::F12 => 0x7B,
        other => symbol_and_system_code(other),
    };
    let code = match oem_character(key).map(layout) {
        Some(LayoutAnswer::Unshifted(moved)) => moved,
        _ => code,
    };
    let extended = matches!(
        key,
        Key::Win
            | Key::Insert
            | Key::Delete
            | Key::Home
            | Key::End
            | Key::PageUp
            | Key::PageDown
            | Key::ArrowUp
            | Key::ArrowDown
            | Key::ArrowLeft
            | Key::ArrowRight
            | Key::NumpadDivide
            | Key::NumLock
            | Key::PrintScreen
            | Key::Menu
    );
    (VIRTUAL_KEY(code), extended)
}

/// How the foreground thread's layout types `character`.
fn native_layout_answer(character: char) -> LayoutAnswer {
    use windows::Win32::UI::{
        Input::KeyboardAndMouse::{GetKeyboardLayout, VkKeyScanExW},
        WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId},
    };
    let Ok(unit) = u16::try_from(u32::from(character)) else {
        return LayoutAnswer::Unavailable;
    };
    // SAFETY: These queries take a borrowed window handle and a value, and retain nothing. A null
    // foreground handle or a zero thread selects the calling thread's layout.
    let scan = unsafe {
        let thread = GetWindowThreadProcessId(GetForegroundWindow(), None);
        VkKeyScanExW(unit, GetKeyboardLayout(thread))
    };
    layout_answer(scan)
}

/// Decodes a `VkKeyScan` result: -1 means no key; the high byte holds the Shift, Ctrl and Alt
/// state the character needs.
fn layout_answer(scan: i16) -> LayoutAnswer {
    let [low, high] = scan.to_le_bytes();
    if scan == -1 {
        LayoutAnswer::Unavailable
    } else if high == 0 {
        LayoutAnswer::Unshifted(u16::from(low))
    } else {
        LayoutAnswer::NeedsModifier
    }
}

fn mouse_button_flags(button: MouseButton) -> (MOUSE_EVENT_FLAGS, MOUSE_EVENT_FLAGS) {
    match button {
        MouseButton::Left => (MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP),
        MouseButton::Right => (MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP),
        MouseButton::Middle => (MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP),
    }
}

pub(super) fn click_inputs(button: MouseButton, click_count: u8, modifiers: &[Key]) -> Vec<INPUT> {
    let (down, up) = mouse_button_flags(button);
    let mut inputs = Vec::with_capacity(modifiers.len() * 2 + usize::from(click_count) * 2);
    inputs.extend(
        modifiers
            .iter()
            .copied()
            .map(|key| keyboard_input(key, false)),
    );
    for _ in 0..click_count {
        inputs.push(mouse_input(down, 0));
        inputs.push(mouse_input(up, 0));
    }
    inputs.extend(
        modifiers
            .iter()
            .rev()
            .copied()
            .map(|key| keyboard_input(key, true)),
    );
    inputs
}

fn pointer_release_inputs(button: MouseButton, modifiers: &[Key]) -> Vec<INPUT> {
    let (_, up) = mouse_button_flags(button);
    let mut inputs = Vec::with_capacity(modifiers.len() + 1);
    inputs.push(mouse_input(up, 0));
    inputs.extend(
        modifiers
            .iter()
            .rev()
            .copied()
            .map(|key| keyboard_input(key, true)),
    );
    inputs
}

pub(super) fn scroll_inputs(delta_x: i32, delta_y: i32) -> Vec<INPUT> {
    let mut inputs = Vec::with_capacity(2);
    if delta_y != 0 {
        inputs.push(mouse_input(MOUSEEVENTF_WHEEL, delta_y));
    }
    if delta_x != 0 {
        inputs.push(mouse_input(MOUSEEVENTF_HWHEEL, delta_x));
    }
    inputs
}

pub(super) fn send_click<F>(
    button: MouseButton,
    click_count: u8,
    modifiers: &[Key],
    control: &MutationControl,
    mut validate_target: F,
) -> Result<(), PlatformError>
where
    F: FnMut() -> Result<(), PlatformError>,
{
    let inputs = click_inputs(button, click_count, modifiers);
    validate_target()?;
    send_with_button_dwell_native("click_mouse", &inputs, control, validate_target)
}

/// How long a mouse button stays down. Events sent in one `SendInput` call carry the same
/// timestamp, and applications that act on the press (menus, drag sources, custom buttons)
/// can miss a button that is released in the same instant.
pub(super) const BUTTON_DWELL: Duration = Duration::from_millis(20);

/// Splits an input sequence after every mouse-button press, so the caller can pause with the
/// button held. Sequences with no press come back whole.
fn split_after_button_down(inputs: &[INPUT]) -> Vec<&[INPUT]> {
    let is_button_down = |input: &INPUT| {
        // SAFETY: INPUT values in these sequences are built locally with a matching union tag.
        input.r#type == INPUT_MOUSE
            && unsafe { input.Anonymous.mi.dwFlags }.0
                & (MOUSEEVENTF_LEFTDOWN.0 | MOUSEEVENTF_RIGHTDOWN.0 | MOUSEEVENTF_MIDDLEDOWN.0)
                != 0
    };
    let mut steps = Vec::new();
    let mut start = 0;
    for (index, input) in inputs.iter().enumerate() {
        if is_button_down(input) {
            steps.push(&inputs[start..=index]);
            start = index + 1;
        }
    }
    if start < inputs.len() {
        steps.push(&inputs[start..]);
    }
    steps
}

/// Whether a step holds new input (a button or key going down) rather than only releasing.
fn step_presses_something(step: &[INPUT]) -> bool {
    step.iter().any(|input| {
        // SAFETY: INPUT values in these sequences are built locally with a matching union tag.
        unsafe {
            if input.r#type == INPUT_KEYBOARD {
                !input.Anonymous.ki.dwFlags.contains(KEYEVENTF_KEYUP)
            } else if input.r#type == INPUT_MOUSE {
                input.Anonymous.mi.dwFlags.0
                    & (MOUSEEVENTF_LEFTDOWN.0 | MOUSEEVENTF_RIGHTDOWN.0 | MOUSEEVENTF_MIDDLEDOWN.0)
                    != 0
            } else {
                false
            }
        }
    })
}

fn send_with_button_dwell_native(
    operation: &str,
    inputs: &[INPUT],
    control: &MutationControl,
    validate: impl FnMut() -> Result<(), PlatformError>,
) -> Result<(), PlatformError> {
    send_with_button_dwell_if_idle(
        operation,
        inputs,
        control,
        key_is_down,
        validate,
        native_send_inputs,
        || control.wait(operation, BUTTON_DWELL),
    )
}

fn send_with_button_dwell_if_idle(
    operation: &str,
    inputs: &[INPUT],
    control: &MutationControl,
    mut is_down: impl FnMut(i32) -> bool,
    mut validate: impl FnMut() -> Result<(), PlatformError>,
    send: impl FnMut(&[INPUT]) -> Result<usize, PlatformError>,
    dwell: impl FnMut() -> Result<(), PlatformError>,
) -> Result<(), PlatformError> {
    control.check(operation)?;
    ensure_input_idle(operation, inputs, &mut is_down)?;
    // A modifier pressed during a dwell would change the next press of a double or triple click.
    // The click's own modifiers are down by then, so only the others refuse it.
    let owned = pressed_virtual_keys(inputs);
    let validate_next_press = || {
        validate()?;
        ensure_no_other_modifier_held(operation, &owned, &mut is_down)
    };
    send_with_button_dwell(operation, inputs, control, validate_next_press, send, dwell)
}

/// Virtual keys that `inputs` press.
fn pressed_virtual_keys(inputs: &[INPUT]) -> Vec<i32> {
    inputs
        .iter()
        .filter_map(|input| {
            if input.r#type != INPUT_KEYBOARD {
                return None;
            }
            // SAFETY: The tag says this locally built INPUT holds its keyboard member.
            let key = unsafe { input.Anonymous.ki };
            (!key.dwFlags.contains(KEYEVENTF_KEYUP)).then_some(i32::from(key.wVk.0))
        })
        .collect()
}

/// Sends `inputs` in steps with a pause after each button press. The caller validated the
/// target before the first step; `validate` runs again after every pause, immediately before
/// the next step, because that step holds new input (a second press of a double click) and the
/// foreground, destination or cursor may have changed during the dwell. Whatever the sent steps
/// left held (the button, and modifiers pressed before it) is released if a later step fails,
/// validation refuses or the pause is cancelled; that cleanup never contains a new press.
fn send_with_button_dwell(
    operation: &str,
    inputs: &[INPUT],
    control: &MutationControl,
    mut validate: impl FnMut() -> Result<(), PlatformError>,
    mut send: impl FnMut(&[INPUT]) -> Result<usize, PlatformError>,
    mut dwell: impl FnMut() -> Result<(), PlatformError>,
) -> Result<(), PlatformError> {
    control.check(operation)?;
    // If dispatch unwinds, release state is unknown until cleanup has acknowledged it.
    control.cleanup_status(controlfreak_core::CleanupStatus::Unknown);
    let steps = split_after_button_down(inputs);
    let mut accepted = 0;
    for (index, step) in steps.iter().enumerate() {
        let delivered = match dispatch_inputs(step, control, &mut send) {
            Ok(count) => count,
            Err(error) => {
                if accepted > 0 {
                    release_sent(&inputs[..accepted], control, &mut send);
                }
                return Err(error);
            }
        };
        accepted += delivered;
        if delivered != step.len() {
            release_sent(&inputs[..accepted], control, &mut send);
            return Err(incomplete_input_error(operation, accepted, inputs.len()));
        }
        if let Some(next) = steps.get(index + 1) {
            // A step that only releases is never held back by a refusal: whatever the person or
            // the target changed during the pause, the release is what puts the input right.
            let pause = control.check(operation).and_then(|()| dwell());
            let checked = if step_presses_something(next) {
                pause.and_then(|()| validate())
            } else {
                pause
            };
            if let Err(error) = checked {
                release_sent(&inputs[..accepted], control, &mut send);
                return Err(error);
            }
        }
    }
    control.cleanup_status(controlfreak_core::CleanupStatus::NotNeeded);
    Ok(())
}

fn release_sent(
    acknowledged: &[INPUT],
    control: &MutationControl,
    send: impl FnOnce(&[INPUT]) -> Result<usize, PlatformError>,
) {
    let owned = owned_releases(acknowledged);
    if owned.is_empty() {
        control.cleanup_status(controlfreak_core::CleanupStatus::NotNeeded);
    } else {
        send_cleanup(&owned, control, send);
    }
}

pub(super) fn send_drag_press<F>(
    button: MouseButton,
    modifiers: &[Key],
    control: &MutationControl,
    mut validate_target: F,
) -> Result<(), PlatformError>
where
    F: FnMut() -> Result<(), PlatformError>,
{
    let inputs = drag_press_inputs(button, modifiers);
    validate_target()?;
    send_releasing_native("drag_mouse", &inputs, control)
}

fn drag_press_inputs(button: MouseButton, modifiers: &[Key]) -> Vec<INPUT> {
    let (down, _) = mouse_button_flags(button);
    let mut inputs = Vec::with_capacity(modifiers.len() + 1);
    inputs.extend(
        modifiers
            .iter()
            .copied()
            .map(|key| keyboard_input(key, false)),
    );
    inputs.push(mouse_input(down, 0));
    inputs
}

pub(super) fn send_drag_release<F>(
    button: MouseButton,
    modifiers: &[Key],
    control: &MutationControl,
    cleanup_only: bool,
    mut validate_target: F,
) -> Result<(), PlatformError>
where
    F: FnMut() -> Result<(), PlatformError>,
{
    let releases = pointer_release_inputs(button, modifiers);
    if cleanup_only {
        send_cleanup(&releases, control, native_send_inputs);
        return Ok(());
    }
    if let Err(error) = validate_target() {
        // Bounded release cleanup must still run after revalidation fails.
        send_cleanup(&releases, control, native_send_inputs);
        return Err(error);
    }
    release_inputs(&releases, control, native_send_inputs)
}

pub(super) fn send_scroll<F>(
    delta_x: i32,
    delta_y: i32,
    control: &MutationControl,
    validate_target: F,
) -> Result<(), PlatformError>
where
    F: FnMut() -> Result<(), PlatformError>,
{
    send_scroll_with(
        &scroll_inputs(delta_x, delta_y),
        control,
        validate_target,
        key_is_down,
        native_send_inputs,
    )
}

fn send_scroll_with(
    inputs: &[INPUT],
    control: &MutationControl,
    mut validate_target: impl FnMut() -> Result<(), PlatformError>,
    is_down: impl FnMut(i32) -> bool,
    send: impl FnOnce(&[INPUT]) -> Result<usize, PlatformError>,
) -> Result<(), PlatformError> {
    validate_target()?;
    control.check("scroll_mouse")?;
    // A held Ctrl zooms and a held Shift scrolls sideways in many applications.
    ensure_no_modifier_held_with("scroll_mouse", is_down)?;
    let inserted = dispatch_inputs(inputs, control, send)?;
    if inserted == inputs.len() {
        Ok(())
    } else {
        Err(incomplete_input_error(
            "scroll_mouse",
            inserted,
            inputs.len(),
        ))
    }
}

fn any_requested_input_held(inputs: &[INPUT], mut is_down: impl FnMut(i32) -> bool) -> bool {
    for input in inputs {
        // SAFETY: Each INPUT is locally constructed with its matching union tag;
        // The query receives a virtual-key code and no native references.
        let held = unsafe {
            if input.r#type == INPUT_KEYBOARD {
                let key = input.Anonymous.ki;
                !key.dwFlags.contains(KEYEVENTF_KEYUP)
                    && key.wVk.0 != 0
                    && is_down(i32::from(key.wVk.0))
            } else if input.r#type == INPUT_MOUSE {
                let flags = input.Anonymous.mi.dwFlags;
                [
                    (MOUSEEVENTF_LEFTDOWN, 1),
                    (MOUSEEVENTF_RIGHTDOWN, 2),
                    (MOUSEEVENTF_MIDDLEDOWN, 4),
                ]
                .into_iter()
                .any(|(down, key)| flags.contains(down) && is_down(key))
            } else {
                false
            }
        };
        if held {
            return true;
        }
    }
    false
}

/// Whether a key or mouse button is down now, by virtual-key code.
fn key_is_down(key: i32) -> bool {
    // SAFETY: GetAsyncKeyState takes a virtual-key code and retains no references.
    unsafe { windows::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState(key) < 0 }
}

// Use only before ControlFreak presses a drag button. Recheck on every approach frame.
pub(super) fn ensure_pointer_idle(operation: &str) -> Result<(), PlatformError> {
    ensure_pointer_idle_with(operation, key_is_down)
}

fn ensure_pointer_idle_with(
    operation: &str,
    mut is_down: impl FnMut(i32) -> bool,
) -> Result<(), PlatformError> {
    if [1, 2, 4, 5, 6].into_iter().any(&mut is_down) {
        return Err(PlatformError::failed(
            controlfreak_core::FailureCause::KeyHeld,
            operation,
            "a mouse button is already held; refusing to move the user's drag",
        ));
    }
    Ok(())
}

fn send_releasing_native(
    operation: &str,
    inputs: &[INPUT],
    control: &MutationControl,
) -> Result<(), PlatformError> {
    send_releasing_if_idle(operation, inputs, control, key_is_down, native_send_inputs)
}

fn send_releasing_if_idle(
    operation: &str,
    inputs: &[INPUT],
    control: &MutationControl,
    is_down: impl FnMut(i32) -> bool,
    send: impl FnMut(&[INPUT]) -> Result<usize, PlatformError>,
) -> Result<(), PlatformError> {
    control.check(operation)?;
    ensure_input_idle(operation, inputs, is_down)?;
    send_releasing(operation, inputs, control, send)
}

fn native_send_inputs(inputs: &[INPUT]) -> Result<usize, PlatformError> {
    let _timer = controlfreak_core::timing::start("send_input");
    let input_size =
        i32::try_from(size_of::<INPUT>()).map_err(|_| PlatformError::OperationFailed {
            operation: "SendInput".to_owned(),
            reason: "INPUT size exceeds the Win32 parameter width".to_owned(),
        })?;
    // SAFETY: `inputs` is a valid contiguous INPUT slice for the duration of the synchronous call,
    // and `input_size` is the checked platform size of INPUT.
    let inserted = unsafe { SendInput(inputs, input_size) };
    usize::try_from(inserted).map_err(|_| PlatformError::OperationFailed {
        operation: "SendInput".to_owned(),
        reason: "Windows returned an invalid inserted-input count".to_owned(),
    })
}

fn dispatch_inputs(
    inputs: &[INPUT],
    control: &MutationControl,
    send: impl FnOnce(&[INPUT]) -> Result<usize, PlatformError>,
) -> Result<usize, PlatformError> {
    let previous = control.dispatch_started();
    let inserted = send(inputs)?;
    if inserted == 0 {
        control.dispatch_rejected(previous);
    } else {
        control.dispatch_accepted(inserted as u64);
    }
    Ok(inserted)
}

fn send_releasing(
    operation: &str,
    inputs: &[INPUT],
    control: &MutationControl,
    mut send: impl FnMut(&[INPUT]) -> Result<usize, PlatformError>,
) -> Result<(), PlatformError> {
    control.check(operation)?;
    // If dispatch unwinds, release state is unknown until cleanup has acknowledged it.
    control.cleanup_status(controlfreak_core::CleanupStatus::Unknown);
    let result = dispatch_inputs(inputs, control, &mut send);
    match result {
        Ok(inserted) if inserted == inputs.len() => {
            control.cleanup_status(controlfreak_core::CleanupStatus::NotNeeded);
            Ok(())
        }
        Ok(inserted) => {
            let owned = owned_releases(&inputs[..inserted.min(inputs.len())]);
            if owned.is_empty() {
                control.cleanup_status(controlfreak_core::CleanupStatus::NotNeeded);
            } else {
                send_cleanup(&owned, control, send);
            }
            Err(incomplete_input_error(operation, inserted, inputs.len()))
        }
        Err(error) => Err(error),
    }
}

// Derive compensating releases only from acknowledged downs without matching ups.
// This is also the cleanup hook for a future managed hold.
fn owned_releases(inputs: &[INPUT]) -> Vec<INPUT> {
    let mut held: Vec<((u32, u16, u16), INPUT)> = Vec::new();
    for input in inputs {
        // SAFETY: INPUT is constructed locally and the union member is selected by r#type.
        let event = unsafe {
            if input.r#type == INPUT_KEYBOARD {
                let key = input.Anonymous.ki;
                let identity = (0, key.wVk.0, key.wScan);
                let mut release = *input;
                release.Anonymous.ki.dwFlags |= KEYEVENTF_KEYUP;
                Some((identity, !key.dwFlags.contains(KEYEVENTF_KEYUP), release))
            } else if input.r#type == INPUT_MOUSE {
                let flags = input.Anonymous.mi.dwFlags;
                [MouseButton::Left, MouseButton::Right, MouseButton::Middle]
                    .into_iter()
                    .find_map(|button| {
                        let (down, up) = mouse_button_flags(button);
                        if flags.contains(down) || flags.contains(up) {
                            Some(((down.0, 0, 0), flags.contains(down), mouse_input(up, 0)))
                        } else {
                            None
                        }
                    })
            } else {
                None
            }
        };
        if let Some((identity, down, release)) = event {
            if down {
                if !held.iter().any(|(key, _)| *key == identity) {
                    held.push((identity, release));
                }
            } else {
                held.retain(|(key, _)| *key != identity);
            }
        }
    }
    held.into_iter().rev().map(|(_, release)| release).collect()
}

fn release_inputs(
    releases: &[INPUT],
    control: &MutationControl,
    mut send: impl FnMut(&[INPUT]) -> Result<usize, PlatformError>,
) -> Result<(), PlatformError> {
    let inserted = match dispatch_inputs(releases, control, &mut send) {
        Ok(inserted) => inserted,
        Err(error) => {
            send_cleanup(releases, control, &mut send);
            return Err(error);
        }
    };
    if inserted == releases.len() {
        control.cleanup_status(controlfreak_core::CleanupStatus::NotNeeded);
        Ok(())
    } else {
        // Preserve the original release order without replaying already accepted key-ups.
        send_cleanup(
            &releases[inserted.min(releases.len())..],
            control,
            &mut send,
        );
        Err(incomplete_input_error(
            "drag_mouse",
            inserted,
            releases.len(),
        ))
    }
}

fn send_cleanup(
    inputs: &[INPUT],
    control: &MutationControl,
    send: impl FnOnce(&[INPUT]) -> Result<usize, PlatformError>,
) {
    use controlfreak_core::CleanupStatus;
    control.cleanup_status(CleanupStatus::Unknown);
    if send(inputs).is_ok_and(|sent| sent == inputs.len()) {
        control.cleanup_status(CleanupStatus::Succeeded);
    }
}

fn incomplete_input_error(operation: &str, inserted: usize, requested: usize) -> PlatformError {
    PlatformError::failed(
        controlfreak_core::FailureCause::InputBlocked,
        operation,
        format!(
            "SendInput inserted {inserted} of {requested} events; Windows may block input targeting a higher-integrity application"
        ),
    )
}

pub(super) fn interpolate(start: i32, end: i32, step: u64, steps: u64) -> i32 {
    let start = i64::from(start);
    let distance = i64::from(end) - start;
    let step = i64::try_from(step).unwrap_or(i64::MAX);
    let steps = i64::try_from(steps).unwrap_or(i64::MAX);
    let value = start + distance * step / steps;
    i32::try_from(value).unwrap_or(if value.is_negative() {
        i32::MIN
    } else {
        i32::MAX
    })
}

#[cfg(test)]
mod progress_tests {
    use super::*;
    use controlfreak_core::{CleanupStatus, InputOutcome};

    fn failure() -> PlatformError {
        PlatformError::OperationFailed {
            operation: "synthetic".into(),
            reason: "injected".into(),
        }
    }

    #[test]
    fn held_buttons_refuse_cursor_dispatch_before_click_or_drag() {
        for button in [1, 2, 4, 5, 6] {
            for duration in [0, 20] {
                let control = MutationControl::default();
                let mut dispatched = false;
                let result = move_cursor_with(
                    "approach",
                    POINT::default(),
                    POINT { x: 100, y: 100 },
                    duration,
                    &control,
                    |_| ensure_pointer_idle_with("approach", |key| key == button),
                    |_| {
                        dispatched = true;
                        Ok(None)
                    },
                );
                assert!(result.is_err());
                assert!(!dispatched);
                assert_eq!(control.progress(), MutationControl::default().progress());
            }
        }
        assert!(ensure_pointer_idle_with("approach", |_| false).is_ok());
    }

    /// A pointer that another program confined to `x < clip_right`, as `ClipCursor` does:
    /// `SetCursorPos` succeeds and Windows moves the pointer to the clip edge instead.
    struct ClippedPointer {
        clip_right: i32,
        live: std::cell::Cell<POINT>,
        moves: std::cell::Cell<u32>,
    }

    impl ClippedPointer {
        fn new(clip_right: i32) -> Self {
            Self {
                clip_right,
                live: std::cell::Cell::new(POINT::default()),
                moves: std::cell::Cell::new(0),
            }
        }

        fn approach(
            &self,
            target: POINT,
            duration_ms: u32,
            control: &MutationControl,
        ) -> Result<(), PlatformError> {
            move_cursor_with(
                "click_mouse",
                POINT::default(),
                target,
                duration_ms,
                control,
                |_| Ok(()),
                |point| {
                    place_pointer(
                        point,
                        Placement::Verified,
                        |point| {
                            self.moves.set(self.moves.get() + 1);
                            self.live.set(POINT {
                                x: point.x.min(self.clip_right - 1),
                                y: point.y,
                            });
                            Ok(())
                        },
                        || Ok(self.live.get()),
                    )
                },
            )
        }
    }

    #[test]
    fn a_clipped_pointer_stops_the_approach_where_windows_left_it() {
        let target = POINT { x: 580, y: 222 };
        for duration in [0, 48] {
            let pointer = ClippedPointer::new(440);
            let control = MutationControl::default();
            let error = pointer.approach(target, duration, &control).unwrap_err();
            assert_eq!(error.reason_code(), Some("pointer_not_placed"));
            assert!(!error.retryable(), "the same request is clamped again");
            assert!(error.to_string().contains("(439, 222)"), "{error}");
            // The pointer did move, so the progress says so, but no button or wheel event went.
            assert_eq!(control.progress().sent_events, 0);
            assert_eq!(
                control.progress().input_outcome,
                InputOutcome::PartiallySent
            );
        }

        // A stepped approach stops at the first point Windows clamped: (600, 200) of
        // (300, 100), (600, 200), (900, 300). That point is tried twice, so three moves.
        let pointer = ClippedPointer::new(440);
        let control = MutationControl::default();
        assert!(
            pointer
                .approach(POINT { x: 900, y: 300 }, 48, &control)
                .is_err()
        );
        assert_eq!(pointer.moves.get(), 3);
        let progress = control.progress();
        assert_eq!(progress.input_outcome, InputOutcome::PartiallySent);
        assert_eq!(progress.sent_events, 0);
        assert_eq!(progress.cleanup, CleanupStatus::NotNeeded);
    }

    #[test]
    fn a_clip_is_tried_once_more_and_a_hand_movement_is_not_taken_for_one() {
        let target = POINT { x: 580, y: 222 };
        let clamped = POINT { x: 439, y: 222 };
        // A clip puts the pointer on its edge every time.
        let mut sets = 0;
        let left_at = place_pointer(
            target,
            Placement::Verified,
            |_| {
                sets += 1;
                Ok(())
            },
            || Ok(clamped),
        );
        assert_eq!(left_at.unwrap(), Some([clamped, clamped]));
        assert_eq!(sets, 2);

        // The user's hand moved the mouse between the first set and read; the retry lands.
        let nudged = POINT { x: 583, y: 220 };
        let mut reads = [Ok(nudged), Ok(target)].into_iter();
        let left_at = place_pointer(
            target,
            Placement::Verified,
            |_| Ok(()),
            || reads.next().unwrap(),
        );
        assert_eq!(left_at.unwrap(), Some([nudged, target]));
    }

    #[test]
    fn a_pointer_that_cannot_be_read_back_leaves_delivery_unknown() {
        let control = MutationControl::default();
        let error = move_cursor_with(
            "click_mouse",
            POINT::default(),
            POINT { x: 10, y: 10 },
            0,
            &control,
            |_| Ok(()),
            |point| place_pointer(point, Placement::Verified, |_| Ok(()), || Err(failure())),
        )
        .unwrap_err();
        assert_eq!(error.reason_code(), Some("os_call_failed"));
        assert_eq!(control.progress().input_outcome, InputOutcome::Unknown);
    }

    #[test]
    fn a_plain_move_neither_reads_back_nor_refuses_a_clamped_pointer() {
        let left_at = place_pointer(
            POINT { x: 580, y: 222 },
            Placement::Unchecked,
            |_| Ok(()),
            || panic!("a plain move must not read the pointer back"),
        );
        assert_eq!(left_at.unwrap(), None);
    }

    #[test]
    fn an_unclipped_approach_reaches_the_requested_point() {
        for duration in [0, 48] {
            let pointer = ClippedPointer::new(i32::MAX);
            let control = MutationControl::default();
            let target = POINT {
                x: -1_920,
                y: 1_079,
            };
            pointer.approach(target, duration, &control).unwrap();
            assert_eq!(pointer.live.get(), target);
        }
    }

    #[test]
    fn placement_compares_the_exact_requested_point() {
        let requested = POINT { x: -100, y: 20 };
        let nudged = POINT { x: -99, y: 20 };
        assert!(ensure_pointer_placed("drag_mouse", requested, [requested, requested]).is_ok());
        assert!(ensure_pointer_placed("drag_mouse", requested, [nudged, requested]).is_ok());
        for actual in [nudged, POINT { x: -100, y: 19 }] {
            let error =
                ensure_pointer_placed("drag_mouse", requested, [actual, actual]).unwrap_err();
            assert_eq!(error.reason_code(), Some("pointer_not_placed"));
        }
        // Somewhere else on each try: the pointer is being moved, not held by a clip.
        let error =
            ensure_pointer_placed("drag_mouse", requested, [nudged, POINT { x: -98, y: 21 }])
                .unwrap_err();
        assert_eq!(error.reason_code(), Some("pointer_moved"));
        assert!(error.retryable());
    }

    #[test]
    fn cancellation_after_target_validation_does_not_dispatch_or_release_unowned_keys() {
        let control = MutationControl::default();
        let result = send_unicode_text_with(
            &[65, 66],
            &control,
            || {
                control.cancel();
                Ok(())
            },
            |_| panic!("cancelled keystroke must not dispatch or clean up unowned keys"),
            |_| Ok(()),
        );
        assert!(result.is_err());
        assert_eq!(control.progress().sent_events, 0);
        assert_eq!(control.progress().cleanup, CleanupStatus::NotNeeded);
    }

    #[test]
    fn partial_chords_release_only_acknowledged_unmatched_downs() {
        let inputs = key_chord_inputs(&[Key::Ctrl, Key::Shift, Key::A]);
        for (accepted, expected) in [(0, 0), (1, 1), (2, 2), (3, 3), (4, 2), (5, 1), (6, 0)] {
            assert_eq!(owned_releases(&inputs[..accepted]).len(), expected);
        }
        let clicks = click_inputs(MouseButton::Left, 2, &[Key::Ctrl]);
        for accepted in 0..=clicks.len() {
            let releases = owned_releases(&clicks[..accepted]);
            assert!(releases.len() <= 2);
        }
        assert!(owned_releases(&clicks).is_empty());
    }

    /// A fake desktop for the switch shortcut: each accepted hop moves the approved window off
    /// the current desktop, as the real shortcut does.
    struct FakeDesktops {
        target_on_current: std::cell::Cell<bool>,
        sent: std::cell::Cell<u32>,
    }

    fn run_switch(
        steps: u8,
        control: &MutationControl,
        world: &FakeDesktops,
        fail_send_on: Option<u32>,
        cancel_after_hop: Option<u8>,
    ) -> Result<(), PlatformError> {
        let inputs = key_chord_inputs(&[Key::Ctrl, Key::Win, Key::ArrowRight]);
        send_desktop_switch_hops_with(
            "switch_virtual_desktop",
            &inputs,
            steps,
            control,
            |hop| {
                if hop == 0 {
                    // The full validation: the approved window must be on the current desktop.
                    assert!(world.target_on_current.get(), "first hop needs the target");
                } else if cancel_after_hop == Some(hop) {
                    control.cancel();
                }
                Ok(())
            },
            |_| false,
            |batch| {
                if fail_send_on == Some(world.sent.get()) {
                    return Err(failure());
                }
                world.sent.set(world.sent.get() + 1);
                world.target_on_current.set(false);
                Ok(batch.len())
            },
            || {},
        )
    }

    #[test]
    fn a_multi_step_switch_continues_after_the_target_leaves_the_current_desktop() {
        let control = MutationControl::default();
        let world = FakeDesktops {
            target_on_current: true.into(),
            sent: 0.into(),
        };
        run_switch(3, &control, &world, None, None).unwrap();
        assert_eq!(world.sent.get(), 3);
        assert_eq!(control.progress().sent_events, 18);
        assert_eq!(control.progress().cleanup, CleanupStatus::NotNeeded);
    }

    #[test]
    fn a_failed_later_hop_keeps_the_completed_hops_and_reports_its_own_delivery_unknown() {
        let control = MutationControl::default();
        let world = FakeDesktops {
            target_on_current: true.into(),
            sent: 0.into(),
        };
        assert!(run_switch(4, &control, &world, Some(2), None).is_err());
        assert_eq!(world.sent.get(), 2);
        let progress = control.progress();
        // The two completed hops are counted; the hop whose send failed is honestly unknown.
        assert_eq!(progress.sent_events, 12);
        assert_eq!(progress.input_outcome, InputOutcome::Unknown);
    }

    #[test]
    fn a_failed_validation_after_the_first_hop_keeps_the_first_hop_progress() {
        let control = MutationControl::default();
        let inputs = key_chord_inputs(&[Key::Ctrl, Key::Win, Key::ArrowLeft]);
        let mut sent = 0;
        let result = send_desktop_switch_hops_with(
            "switch_virtual_desktop",
            &inputs,
            3,
            &control,
            |hop| if hop == 1 { Err(failure()) } else { Ok(()) },
            |_| false,
            |batch| {
                sent += 1;
                Ok(batch.len())
            },
            || {},
        );
        assert!(result.is_err());
        assert_eq!(sent, 1);
        assert_eq!(control.progress().sent_events, 6);
        assert_eq!(
            control.progress().input_outcome,
            InputOutcome::PartiallySent
        );
    }

    #[test]
    fn cancellation_after_the_first_hop_stops_before_the_next_shortcut() {
        let control = MutationControl::default();
        let world = FakeDesktops {
            target_on_current: true.into(),
            sent: 0.into(),
        };
        let error = run_switch(5, &control, &world, None, Some(1)).unwrap_err();
        assert!(error.to_string().contains("cancelled"));
        assert_eq!(world.sent.get(), 1);
        assert_eq!(control.progress().sent_events, 6);
        assert_eq!(
            control.progress().input_outcome,
            InputOutcome::PartiallySent
        );
    }

    #[test]
    fn held_input_refusal_reports_no_dispatch_or_cleanup() {
        for inputs in [
            key_chord_inputs(&[Key::Ctrl, Key::C]),
            click_inputs(MouseButton::Left, 1, &[]),
        ] {
            let control = MutationControl::default();
            let error = send_releasing_if_idle(
                "test",
                &inputs,
                &control,
                |_| true,
                |_| panic!("held input must not dispatch or release user input"),
            )
            .unwrap_err();
            assert!(error.to_string().contains("release it before retrying"));
            assert!(!error.to_string().contains("integrity"));
            assert_eq!(control.progress(), MutationControl::default().progress());
        }
    }

    #[test]
    fn overlapping_user_modifiers_are_refused_but_owned_releases_remain_available() {
        let chord = key_chord_inputs(&[Key::Ctrl, Key::A]);
        assert!(any_requested_input_held(&chord, |key| key == 0x11));
        assert!(!any_requested_input_held(&chord, |_| false));
        let releases = owned_releases(&chord[..2]);
        assert!(!any_requested_input_held(&releases, |_| true));
        let click = click_inputs(MouseButton::Left, 1, &[]);
        assert!(any_requested_input_held(&click, |key| key == 1));
        assert!(!any_requested_input_held(
            &owned_releases(&click[..1]),
            |_| true
        ));
    }

    fn refuses_untouched(result: Result<(), PlatformError>, control: &MutationControl) -> String {
        let error = result.expect_err("held input must be refused");
        assert_eq!(error.reason_code(), Some("key_held"), "{error}");
        assert_eq!(control.progress(), MutationControl::default().progress());
        error.to_string()
    }

    #[test]
    fn a_held_modifier_the_request_does_not_name_refuses_a_key_press_before_dispatch() {
        let shortcuts: [(&[Key], i32); 6] = [
            (&[Key::Delete], 0x10),       // Shift+Delete deletes permanently
            (&[Key::Tab], 0x12),          // Alt+Tab
            (&[Key::L], 0x5B),            // Win+L locks the PC
            (&[Key::L], 0x5C),            // the right Win key
            (&[Key::Win, Key::L], 0x5C),  // the request's Win is the left key
            (&[Key::Ctrl, Key::C], 0x10), // Ctrl+Shift+C
        ];
        for (keys, held) in shortcuts {
            let control = MutationControl::default();
            let reason = refuses_untouched(
                send_releasing_if_idle(
                    "press_keys",
                    &key_chord_inputs(keys),
                    &control,
                    |key| key == held,
                    |_| panic!("a held modifier must refuse before dispatch"),
                ),
                &control,
            );
            assert!(
                reason.contains("modifier key"),
                "{keys:?} {held:#x}: {reason}"
            );
        }
        // A held key that the request names keeps the requested-key refusal.
        let control = MutationControl::default();
        let reason = refuses_untouched(
            send_releasing_if_idle(
                "press_keys",
                &key_chord_inputs(&[Key::Ctrl, Key::C]),
                &control,
                |key| key == 0x11,
                |_| panic!("a held requested key must refuse before dispatch"),
            ),
            &control,
        );
        assert!(reason.contains("requested key"), "{reason}");
        // A key that is not a modifier, held by the person, does not refuse an unrelated chord.
        let control = MutationControl::default();
        send_releasing_if_idle(
            "press_keys",
            &key_chord_inputs(&[Key::Delete]),
            &control,
            |key| key == 0x41,
            |inputs| Ok(inputs.len()),
        )
        .unwrap();
        assert_eq!(control.progress().sent_events, 2);
    }

    #[test]
    fn a_held_modifier_refuses_a_click_or_drag_press_unless_the_request_names_it() {
        for modifier in HELD_MODIFIER_KEYS {
            for inputs in [
                click_inputs(MouseButton::Left, 1, &[]),
                click_inputs(MouseButton::Right, 2, &[]),
            ] {
                let control = MutationControl::default();
                let reason = refuses_untouched(
                    send_with_button_dwell_if_idle(
                        "click_mouse",
                        &inputs,
                        &control,
                        |key| key == modifier,
                        || Ok(()),
                        |_| panic!("a held modifier must refuse the click before dispatch"),
                        || Ok(()),
                    ),
                    &control,
                );
                assert!(reason.contains("modifier key"), "{modifier:#x}: {reason}");
            }
            let control = MutationControl::default();
            refuses_untouched(
                send_releasing_if_idle(
                    "drag_mouse",
                    &drag_press_inputs(MouseButton::Left, &[]),
                    &control,
                    |key| key == modifier,
                    |_| panic!("a held modifier must refuse the drag press"),
                ),
                &control,
            );
        }
        // `modifiers: ["ctrl"]` with Ctrl held follows the requested-key rule.
        let control = MutationControl::default();
        let reason = refuses_untouched(
            send_with_button_dwell_if_idle(
                "click_mouse",
                &click_inputs(MouseButton::Left, 1, &[Key::Ctrl]),
                &control,
                |key| key == 0x11,
                || Ok(()),
                |_| panic!("a held requested modifier must refuse the click"),
                || Ok(()),
            ),
            &control,
        );
        assert!(reason.contains("requested key"), "{reason}");
    }

    #[test]
    fn a_modifier_pressed_during_a_double_click_stops_the_second_press() {
        // Shift goes down during the first dwell. The click's own Ctrl is held then too.
        for modifiers in [&[][..], &[Key::Ctrl][..]] {
            let inputs = click_inputs(MouseButton::Left, 2, modifiers);
            let control = MutationControl::default();
            let keys = FakeKeyState::default();
            let shift = std::cell::Cell::new(false);
            let batches = std::cell::RefCell::new(Vec::new());
            let error = send_with_button_dwell_if_idle(
                "click_mouse",
                &inputs,
                &control,
                |key| keys.is_down(key) || (key == 0x10 && shift.get()),
                || Ok(()),
                |batch| {
                    batches.borrow_mut().push(batch.len());
                    Ok(keys.accept(batch))
                },
                || {
                    shift.set(true);
                    Ok(())
                },
            )
            .expect_err("a modifier pressed during the dwell must stop the next press");
            assert_eq!(error.reason_code(), Some("key_held"), "{modifiers:?}");
            // The first press went out, then only its release: no second press.
            let pressed = modifiers.len() + 1;
            assert_eq!(*batches.borrow(), [pressed, pressed], "{modifiers:?}");
            assert!(keys.0.borrow().is_empty(), "{modifiers:?}");
            assert_eq!(
                control.progress().input_outcome,
                InputOutcome::PartiallySent
            );
            assert_eq!(control.progress().cleanup, CleanupStatus::Succeeded);
        }
    }

    #[test]
    fn a_held_modifier_refuses_a_scroll_before_dispatch() {
        for modifier in HELD_MODIFIER_KEYS {
            let control = MutationControl::default();
            refuses_untouched(
                send_scroll_with(
                    &scroll_inputs(0, -120),
                    &control,
                    || Ok(()),
                    |key| key == modifier,
                    |_| panic!("a held modifier must refuse the wheel event"),
                ),
                &control,
            );
        }
        let control = MutationControl::default();
        send_scroll_with(
            &scroll_inputs(120, -120),
            &control,
            || Ok(()),
            |_| false,
            |inputs| Ok(inputs.len()),
        )
        .unwrap();
        assert_eq!(control.progress().sent_events, 2);
    }

    #[test]
    fn a_held_modifier_refuses_the_approach_before_the_pointer_moves() {
        for modifier in HELD_MODIFIER_KEYS {
            for duration in [0, 20] {
                let control = MutationControl::default();
                let mut moved = false;
                let result = move_cursor_with(
                    "click_mouse",
                    POINT::default(),
                    POINT { x: 100, y: 100 },
                    duration,
                    &control,
                    |_| ensure_no_modifier_held_with("click_mouse", |key| key == modifier),
                    |_| {
                        moved = true;
                        Ok(None)
                    },
                );
                refuses_untouched(result, &control);
                assert!(!moved);
            }
        }
        assert!(ensure_no_modifier_held_with("click_mouse", |key| key == 1).is_ok());
    }

    /// Key and button state that follows the events a fake `send` accepted, as Windows' does.
    #[derive(Default)]
    struct FakeKeyState(std::cell::RefCell<Vec<i32>>);

    impl FakeKeyState {
        fn accept(&self, inputs: &[INPUT]) -> usize {
            let mut held = self.0.borrow_mut();
            for input in inputs {
                // SAFETY: the INPUT values under test are built locally with a matching union tag.
                let event = unsafe {
                    if input.r#type == INPUT_KEYBOARD {
                        let key = input.Anonymous.ki;
                        Some((i32::from(key.wVk.0), !key.dwFlags.contains(KEYEVENTF_KEYUP)))
                    } else {
                        let flags = input.Anonymous.mi.dwFlags;
                        if flags.contains(MOUSEEVENTF_LEFTDOWN) {
                            Some((1, true))
                        } else if flags.contains(MOUSEEVENTF_LEFTUP) {
                            Some((1, false))
                        } else {
                            None
                        }
                    }
                };
                match event {
                    Some((code, true)) => held.push(code),
                    Some((code, false)) => held.retain(|key| *key != code),
                    None => {}
                }
            }
            inputs.len()
        }

        fn is_down(&self, key: i32) -> bool {
            self.0.borrow().contains(&key)
        }
    }

    #[test]
    fn the_servers_own_keys_never_refuse_its_next_event() {
        let keys = FakeKeyState::default();
        // A Ctrl-double-click holds Ctrl through both presses and the dwells between them.
        let click = click_inputs(MouseButton::Left, 2, &[Key::Ctrl]);
        let control = MutationControl::default();
        send_with_button_dwell_if_idle(
            "click_mouse",
            &click,
            &control,
            |key| keys.is_down(key),
            || Ok(()),
            |inputs| Ok(keys.accept(inputs)),
            || Ok(()),
        )
        .unwrap();
        assert_eq!(
            control.progress().sent_events,
            u64::try_from(click.len()).unwrap()
        );
        // Each desktop-switch hop and each typed unit follows the release of the one before.
        let control = MutationControl::default();
        send_desktop_switch_hops_with(
            "switch_virtual_desktop",
            &key_chord_inputs(&[Key::Ctrl, Key::Win, Key::ArrowRight]),
            3,
            &control,
            |_| Ok(()),
            |key| keys.is_down(key),
            |inputs| Ok(keys.accept(inputs)),
            || {},
        )
        .unwrap();
        assert_eq!(control.progress().sent_events, 18);
        let control = MutationControl::default();
        send_text_checking_held_keys(
            &utf16("a\tb\n"),
            &control,
            &TypingDeadline::after(None, Instant::now),
            || Ok(()),
            |inputs| Ok(keys.accept(inputs)),
            |key| keys.is_down(key),
            |_| Ok(()),
        )
        .unwrap();
        assert_eq!(control.progress().sent_events, 8);
        assert!(keys.0.borrow().is_empty());
    }

    #[test]
    fn keystroke_failures_preserve_cumulative_progress_and_cleanup() {
        let text: Vec<u16> = "a\u{1f980}".repeat(4).encode_utf16().collect();
        for failed_call in [0_usize, 1, 2, 5] {
            for accepted in [0_usize, 1] {
                for cleanup_succeeds in [false, true] {
                    let control = MutationControl::default();
                    let mut call = 0;
                    let result = send_unicode_text_with(
                        &text,
                        &control,
                        || Ok(()),
                        |inputs| {
                            let current = call;
                            call += 1;
                            if current == failed_call {
                                Ok(accepted)
                            } else if current > failed_call && !cleanup_succeeds {
                                Err(failure())
                            } else {
                                Ok(inputs.len())
                            }
                        },
                        |_| Ok(()),
                    );
                    assert!(result.is_err());
                    let progress = control.progress();
                    // Every earlier call sent one unit's down and up.
                    assert_eq!(
                        progress.sent_events,
                        (failed_call * 2 + accepted) as u64,
                        "call {failed_call}, accepted {accepted}"
                    );
                    // Calls 1 and 4 send a high half, 2 and 5 its low half. A unit arrives with
                    // its key-down, so the pair is split when the high half got any event and
                    // the low half none.
                    let split = (failed_call % 3 == 1 && accepted == 1)
                        || (failed_call % 3 == 2 && accepted == 0);
                    assert_eq!(
                        progress.split_character, split,
                        "call {failed_call}, accepted {accepted}"
                    );
                    // A half-sent keystroke gets one compensating up; nothing else is sent after.
                    assert_eq!(call, failed_call + 1 + accepted);
                    assert_eq!(
                        progress.input_outcome,
                        if failed_call == 0 && accepted == 0 {
                            InputOutcome::NotStarted
                        } else {
                            InputOutcome::PartiallySent
                        }
                    );
                    assert_eq!(
                        progress.cleanup,
                        if accepted == 0 {
                            CleanupStatus::NotNeeded
                        } else if cleanup_succeeds {
                            CleanupStatus::Succeeded
                        } else {
                            CleanupStatus::Unknown
                        }
                    );
                }
            }
        }
    }

    #[test]
    fn a_target_lost_while_pacing_a_pair_gets_no_second_half() {
        let control = MutationControl::default();
        let mut validations = 0;
        let mut sent = Vec::new();
        let result = send_unicode_text_with(
            &utf16("\u{1f980}"),
            &control,
            || {
                validations += 1;
                // The foreground changes while the first half is paced.
                if validations == 2 {
                    Err(failure())
                } else {
                    Ok(())
                }
            },
            |inputs| {
                // SAFETY: Every INPUT here was built by this module as a keyboard event.
                sent.push(unsafe { inputs[0].Anonymous.ki.wScan });
                Ok(inputs.len())
            },
            |_| Ok(()),
        );
        assert!(result.is_err());
        assert_eq!(sent, [0xD83E]);
        assert_eq!(control.progress().sent_events, 2);
        assert!(control.progress().split_character);
    }

    #[test]
    fn later_validation_cancellation_and_provider_failure_keep_earlier_keystrokes() {
        for mode in 0..3 {
            let control = MutationControl::default();
            let mut validations = 0;
            let mut calls = 0;
            let result = send_unicode_text_with(
                &[65; 5],
                &control,
                || {
                    validations += 1;
                    if mode == 0 && validations == 2 {
                        Err(failure())
                    } else {
                        Ok(())
                    }
                },
                |inputs| {
                    calls += 1;
                    if mode == 2 && calls == 2 {
                        return Err(failure());
                    }
                    if mode == 1 {
                        control.cancel();
                    }
                    Ok(inputs.len())
                },
                |_| Ok(()),
            );
            assert!(result.is_err());
            assert_eq!(control.progress().sent_events, 2, "mode {mode}");
            assert_eq!(
                control.progress().input_outcome,
                if mode == 2 {
                    InputOutcome::Unknown
                } else {
                    InputOutcome::PartiallySent
                }
            );
        }
    }

    /// One step of a typing run, in the order the run took it.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Step {
        Validate,
        Send(u16),
        Pace,
    }

    fn typing_steps(text: &str) -> Vec<Step> {
        let steps = std::cell::RefCell::new(Vec::new());
        send_unicode_text_with(
            &utf16(text),
            &MutationControl::default(),
            || {
                steps.borrow_mut().push(Step::Validate);
                Ok(())
            },
            |inputs| {
                assert_eq!(inputs.len(), 2, "one keystroke per SendInput call");
                // SAFETY: Every INPUT here was built by this module as a keyboard event.
                let key = unsafe { inputs[0].Anonymous.ki };
                let unit = if key.wVk.0 == 0 { key.wScan } else { key.wVk.0 };
                steps.borrow_mut().push(Step::Send(unit));
                Ok(inputs.len())
            },
            |_| {
                steps.borrow_mut().push(Step::Pace);
                Ok(())
            },
        )
        .unwrap();
        steps.into_inner()
    }

    #[test]
    fn every_keystroke_is_paced_then_validated_then_sent_alone() {
        use Step::{Pace, Send, Validate};
        assert_eq!(
            typing_steps("Hi\u{1f980}\n"),
            [
                // The first keystroke waits too: the application may still be handling input
                // from an earlier call, such as a previous run_actions step.
                Pace,
                Validate,
                Send(0x48),
                Pace,
                Validate,
                Send(0x69),
                // Both halves of a pair are paced and validated like any other unit.
                Pace,
                Validate,
                Send(0xD83E),
                Pace,
                Validate,
                Send(0xDD80),
                Pace,
                Validate,
                Send(0x0D),
            ]
        );
        assert_eq!(typing_steps("x"), [Pace, Validate, Send(0x78)]);
    }

    #[test]
    fn a_window_that_stops_answering_stops_typing_and_keeps_earlier_keystrokes() {
        let control = MutationControl::default();
        let mut paces = 0;
        let mut calls = 0;
        let error = send_unicode_text_with(
            &utf16("abcd"),
            &control,
            || Ok(()),
            |inputs| {
                calls += 1;
                Ok(inputs.len())
            },
            |control| {
                paces += 1;
                if paces == 3 {
                    wait_for_answer(control, Duration::ZERO, None, || Answer::Busy)
                } else {
                    Ok(())
                }
            },
        )
        .expect_err("a window that never answers must stop typing");
        assert_eq!(error.reason_code(), Some("target_not_responding"));
        assert_eq!(calls, 2);
        assert_eq!(control.progress().sent_events, 4);
        assert_eq!(
            control.progress().input_outcome,
            InputOutcome::PartiallySent
        );

        // A window that is not answering before anything was typed gets nothing.
        let control = MutationControl::default();
        let error = send_unicode_text_with(
            &utf16("ab"),
            &control,
            || Ok(()),
            |_| panic!("nothing may be sent to a window that does not answer"),
            |control| wait_for_answer(control, Duration::ZERO, None, || Answer::Busy),
        )
        .expect_err("a window that never answers must stop typing");
        assert_eq!(error.reason_code(), Some("target_not_responding"));
        assert_eq!(control.progress().input_outcome, InputOutcome::NotStarted);
    }

    #[test]
    fn a_window_that_stops_answering_after_the_target_was_lost_reports_the_lost_target() {
        let control = MutationControl::default();
        let mut validations = 0;
        let mut paces = 0;
        let error = send_unicode_text_with(
            &utf16("ab"),
            &control,
            || {
                validations += 1;
                // Another application took the foreground after the first keystroke.
                if validations >= 2 {
                    Err(failure())
                } else {
                    Ok(())
                }
            },
            |inputs| Ok(inputs.len()),
            |control| {
                paces += 1;
                if paces == 2 {
                    // Its hung focus window is the one pacing asks.
                    wait_for_answer(control, Duration::ZERO, None, || Answer::Busy)
                } else {
                    Ok(())
                }
            },
        )
        .expect_err("a lost target must stop typing");
        assert!(
            matches!(error, PlatformError::OperationFailed { ref reason, .. } if reason == "injected"),
            "the refusal, not the unresponsive window, is reported: {error:?}"
        );
        assert_eq!(control.progress().sent_events, 2);

        // A cancellation while pacing stays a cancellation even when the target is gone too.
        let control = MutationControl::default();
        let mut paces = 0;
        let error = send_unicode_text_with(
            &utf16("ab"),
            &control,
            || Err(failure()),
            |inputs| Ok(inputs.len()),
            |control| {
                paces += 1;
                control.cancel();
                wait_for_answer(control, Duration::ZERO, None, || Answer::Busy)
            },
        )
        .expect_err("a cancelled run must stop");
        assert_eq!(error.reason_code(), Some("cancelled"));
        assert_eq!(paces, 1);
    }

    #[test]
    fn cancellation_while_pacing_a_pair_sends_no_second_half() {
        let control = MutationControl::default();
        let mut sent = Vec::new();
        let mut paces = 0;
        let result = send_unicode_text_with(
            &utf16("\u{1f980}"),
            &control,
            || Ok(()),
            |inputs| {
                // SAFETY: Every INPUT here was built by this module as a keyboard event.
                sent.push(unsafe { inputs[0].Anonymous.ki.wScan });
                Ok(inputs.len())
            },
            |control| {
                paces += 1;
                if paces == 2 {
                    control.cancel();
                }
                Ok(())
            },
        );
        assert!(result.is_err());
        assert_eq!(sent, [0xD83E]);
        assert_eq!(control.progress().sent_events, 2);
        // A stop means no more input: the pair stays split, and the result says so.
        assert!(control.progress().split_character);
    }

    #[test]
    fn a_split_pair_is_reported_only_when_it_is_known() {
        // A modifier pressed between the halves refuses the low half.
        let control = MutationControl::default();
        let mut sent = 0;
        let mut checks = 0;
        let result = send_text_checking_held_keys(
            &utf16("a\u{1f980}"),
            &control,
            &TypingDeadline::after(None, Instant::now),
            || Ok(()),
            |inputs| {
                sent += 1;
                Ok(inputs.len())
            },
            |_| {
                checks += 1;
                // Five modifier keys are read per unit; the third unit sees Shift held.
                checks > 10
            },
            |_| Ok(()),
        );
        assert_eq!(result.unwrap_err().reason_code(), Some("key_held"));
        assert_eq!(sent, 2);
        assert!(control.progress().split_character);

        // A failed dispatch of the low half leaves delivery unknown, not known to be split.
        let control = MutationControl::default();
        let mut calls = 0;
        let result = send_unicode_text_with(
            &utf16("\u{1f980}"),
            &control,
            || Ok(()),
            |inputs| {
                calls += 1;
                if calls == 2 {
                    Err(failure())
                } else {
                    Ok(inputs.len())
                }
            },
            |_| Ok(()),
        );
        assert!(result.is_err());
        let progress = control.progress();
        assert_eq!(progress.input_outcome, InputOutcome::Unknown);
        assert!(!progress.split_character);

        // Stopping anywhere in text without a pair, or before a pair starts, splits nothing.
        for text in ["abc", "a\u{1f980}"] {
            let control = MutationControl::default();
            let result = send_unicode_text_with(
                &utf16(text),
                &control,
                || Ok(()),
                |inputs| {
                    control.cancel();
                    Ok(inputs.len())
                },
                |_| Ok(()),
            );
            assert!(result.is_err());
            assert_eq!(control.progress().sent_events, 2, "{text:?}");
            assert!(!control.progress().split_character, "{text:?}");
            let serialized = serde_json::to_value(control.progress()).unwrap();
            assert!(serialized.get("split_character").is_none(), "{serialized}");
        }
    }

    /// What a typing run with `timeout_ms` sent, on a fake clock that each pacing advances by
    /// `pace_ms`: the result, the run's progress, and every keystroke's unit in order.
    fn type_on_fake_clock(
        text: &str,
        timeout_ms: Option<u64>,
        pace_ms: u64,
    ) -> (Result<(), PlatformError>, MutationControl, Vec<u16>) {
        let clock = std::cell::Cell::new(Instant::now());
        let deadline = TypingDeadline::after(timeout_ms.map(Duration::from_millis), || clock.get());
        let control = MutationControl::default();
        let mut sent = Vec::new();
        let result = send_text_checking_held_keys(
            &utf16(text),
            &control,
            &deadline,
            || Ok(()),
            |inputs| {
                // SAFETY: Every INPUT here was built by this module as a keyboard event.
                let key = unsafe { inputs[0].Anonymous.ki };
                sent.push(if key.wVk.0 == 0 { key.wScan } else { key.wVk.0 });
                Ok(inputs.len())
            },
            |_| false,
            |_| {
                clock.set(clock.get() + Duration::from_millis(pace_ms));
                Ok(())
            },
        );
        (result, control, sent)
    }

    #[test]
    fn a_deadline_stops_typing_between_keystrokes_and_keeps_what_was_sent() {
        // Paced at 10, 20 and 30 ms, then at 40 ms, past the 35 ms deadline.
        let (result, control, sent) = type_on_fake_clock("abcdef", Some(35), 10);
        let error = result.unwrap_err();
        assert_eq!(error.reason_code(), Some("deadline_reached"));
        assert!(!error.retryable(), "part of the text was sent");
        assert_eq!(sent, utf16("abc"));
        let progress = control.progress();
        assert_eq!(progress.sent_events, 6);
        assert_eq!(progress.input_outcome, InputOutcome::PartiallySent);
        assert_eq!(progress.cleanup, CleanupStatus::NotNeeded);
        assert!(!progress.split_character);

        // A deadline reached at exactly a keystroke's pacing stops before that keystroke.
        let (result, _, sent) = type_on_fake_clock("abcdef", Some(30), 10);
        assert_eq!(result.unwrap_err().reason_code(), Some("deadline_reached"));
        assert_eq!(sent, utf16("ab"));

        // Enter and Tab are keystrokes too: the deadline stops before them like before a character.
        let (result, _, sent) = type_on_fake_clock("a\nb", Some(15), 10);
        assert_eq!(result.unwrap_err().reason_code(), Some("deadline_reached"));
        assert_eq!(sent, utf16("a"));
    }

    #[test]
    fn a_deadline_reached_while_pacing_the_first_keystroke_sends_nothing() {
        let (result, control, sent) = type_on_fake_clock("abc", Some(5), 10);
        assert_eq!(result.unwrap_err().reason_code(), Some("deadline_reached"));
        assert!(sent.is_empty());
        let progress = control.progress();
        assert_eq!(progress.sent_events, 0);
        assert_eq!(progress.input_outcome, InputOutcome::NotStarted);
    }

    #[test]
    fn without_a_timeout_slow_typing_finishes() {
        // Four units at a minute each, far past any timeout_ms a request may set.
        let (result, control, sent) = type_on_fake_clock("a\u{1f980}\n", None, 60_000);
        result.unwrap();
        assert_eq!(sent, [0x61, 0xD83E, 0xDD80, 0x0D]);
        assert_eq!(control.progress().sent_events, 8);
        // A deadline the run never reaches changes nothing either.
        let (result, _, sent) = type_on_fake_clock("a\u{1f980}\n", Some(300_000), 10);
        result.unwrap();
        assert_eq!(sent, [0x61, 0xD83E, 0xDD80, 0x0D]);
    }

    #[test]
    fn a_deadline_between_the_halves_of_a_pair_sends_no_low_half_and_reports_the_split() {
        // `a` at 10 ms and the high half at 20 ms; the low half is paced at 30 ms, past 25 ms.
        let (result, control, sent) = type_on_fake_clock("a\u{1f980}b", Some(25), 10);
        assert_eq!(result.unwrap_err().reason_code(), Some("deadline_reached"));
        assert_eq!(sent, [0x61, 0xD83E]);
        let progress = control.progress();
        assert_eq!(progress.sent_events, 4);
        assert!(progress.split_character);

        // A deadline reached before the pair starts splits nothing.
        let (result, control, sent) = type_on_fake_clock("a\u{1f980}b", Some(15), 10);
        assert_eq!(result.unwrap_err().reason_code(), Some("deadline_reached"));
        assert_eq!(sent, [0x61]);
        assert!(!control.progress().split_character);
    }

    #[test]
    fn pacing_stops_at_the_deadline_instead_of_waiting_for_a_busy_window() {
        let control = MutationControl::default();
        let error = wait_for_answer(
            &control,
            Duration::from_mins(1),
            Some(Instant::now()),
            || panic!("a run past its deadline must not ask the window"),
        )
        .expect_err("the deadline ends the wait");
        assert_eq!(error.reason_code(), Some("deadline_reached"));
        // A cancellation still wins over the deadline.
        control.cancel();
        let error = wait_for_answer(
            &control,
            Duration::from_mins(1),
            Some(Instant::now()),
            || panic!("a cancelled run must not ask the window"),
        )
        .unwrap_err();
        assert_eq!(error.reason_code(), Some("cancelled"));
        // A deadline still ahead leaves the answer to the window.
        let ahead = Instant::now().checked_add(Duration::from_mins(1));
        wait_for_answer(&MutationControl::default(), Duration::ZERO, ahead, || {
            Answer::Answered
        })
        .unwrap();
    }

    /// A window handle carried to the test thread. Only its value is used there.
    struct WindowValue(windows::Win32::Foundation::HWND);
    // SAFETY: The handle is a plain value; the receiving thread only passes it to
    // SendMessageTimeoutW, which accepts handles of windows owned by other threads.
    unsafe impl Send for WindowValue {}

    #[test]
    fn asking_a_real_window_tells_answered_busy_and_gone_apart() {
        use std::sync::mpsc;
        use windows::{
            Win32::{
                Foundation::HWND,
                UI::WindowsAndMessaging::{
                    CreateWindowExW, DestroyWindow, DispatchMessageW, HWND_MESSAGE, MSG, PM_REMOVE,
                    PeekMessageW, WINDOW_EX_STYLE, WINDOW_STYLE,
                },
            },
            core::{PCWSTR, w},
        };
        let (window_sender, window_receiver) = mpsc::channel();
        let (step_sender, step_receiver) = mpsc::channel::<()>();
        let owner = thread::spawn(move || {
            // SAFETY: Creates a message-only window of the system STATIC class, owned by this
            // thread; no pointers are retained.
            let window = unsafe {
                CreateWindowExW(
                    WINDOW_EX_STYLE(0),
                    w!("STATIC"),
                    PCWSTR::null(),
                    WINDOW_STYLE(0),
                    0,
                    0,
                    0,
                    0,
                    Some(HWND_MESSAGE),
                    None,
                    None,
                    None,
                )
            }
            .expect("message-only window");
            window_sender.send(WindowValue(window)).unwrap();
            // Busy: retrieves no messages until the test moves on. A test that panicked drops
            // the sender, which ends both phases so the window is still destroyed.
            let _ = step_receiver.recv();
            let mut message = MSG::default();
            while matches!(step_receiver.try_recv(), Err(mpsc::TryRecvError::Empty)) {
                // SAFETY: `message` is writable; this thread owns the window.
                while unsafe { PeekMessageW(&raw mut message, None, 0, 0, PM_REMOVE) }.as_bool() {
                    // SAFETY: `message` was filled by PeekMessageW just above.
                    unsafe { DispatchMessageW(&raw const message) };
                }
                thread::sleep(Duration::from_millis(1));
            }
            // SAFETY: The window is owned by this thread and destroyed once.
            unsafe { DestroyWindow(window) }.expect("destroy the window");
        });
        let window = window_receiver.recv().unwrap().0;
        assert_eq!(ask_window(window), Answer::Busy);
        step_sender.send(()).unwrap();
        // A loaded machine may start the pumping thread late, so allow up to 50 slices (5 s).
        let first_reply = (0..50)
            .map(|_| ask_window(window))
            .find(|answer| *answer != Answer::Busy);
        assert_eq!(first_reply, Some(Answer::Answered));
        step_sender.send(()).unwrap();
        owner.join().unwrap();
        assert_eq!(ask_window(window), Answer::Unavailable);
        assert_eq!(ask_window(HWND::default()), Answer::Unavailable);
    }

    #[test]
    fn waiting_for_an_answer_is_bounded_and_cancellable() {
        let control = MutationControl::default();
        for answers in [
            vec![Answer::Answered],
            vec![Answer::Unavailable],
            vec![Answer::Busy, Answer::Busy, Answer::Answered],
        ] {
            let mut remaining = answers.clone().into_iter();
            let mut asked = 0;
            wait_for_answer(&control, Duration::from_mins(1), None, || {
                asked += 1;
                remaining.next().unwrap()
            })
            .unwrap();
            assert_eq!(asked, answers.len());
        }
        let error = wait_for_answer(&control, Duration::ZERO, None, || Answer::Busy)
            .expect_err("a busy window past the limit stops typing");
        assert_eq!(error.reason_code(), Some("target_not_responding"));
        assert!(!error.retryable());
        let cancelled = MutationControl::default();
        cancelled.cancel();
        let error = wait_for_answer(&cancelled, Duration::from_mins(1), None, || {
            panic!("a cancelled run must not ask the window")
        })
        .expect_err("cancellation ends the wait");
        assert_eq!(error.reason_code(), Some("cancelled"));
    }

    /// How Windows hands Unicode packets to an application that takes every queued keystroke
    /// before translating any, as Notepad did while busy. A packet's character is not in its
    /// message: translation reads the character of the packet taken last. The tests let the
    /// application take its queue while it answers pacing, which is the case pacing is built
    /// for; an application that answers without taking keyboard input is not covered.
    #[derive(Default)]
    struct DrainingApp {
        queue: Vec<INPUT>,
        typed: Vec<u16>,
    }

    impl DrainingApp {
        fn receive(&mut self, inputs: &[INPUT]) -> usize {
            self.queue.extend_from_slice(inputs);
            inputs.len()
        }

        fn take_and_translate(&mut self) {
            let mut last_packet = 0;
            let mut downs = Vec::new();
            for input in std::mem::take(&mut self.queue) {
                // SAFETY: Every INPUT here was built by this module as a keyboard event.
                let key = unsafe { input.Anonymous.ki };
                if key.dwFlags.contains(KEYEVENTF_UNICODE) {
                    last_packet = key.wScan;
                }
                if !key.dwFlags.contains(KEYEVENTF_KEYUP) {
                    downs.push(key);
                }
            }
            for key in downs {
                self.typed.push(if key.dwFlags.contains(KEYEVENTF_UNICODE) {
                    last_packet
                } else {
                    key.wVk.0
                });
            }
        }
    }

    #[test]
    fn an_app_that_takes_queued_keystrokes_before_translating_gets_every_character() {
        let text = "Hello, world! \u{1f44b}\u{65e5}\tz\n";
        let app = std::cell::RefCell::new(DrainingApp::default());
        send_unicode_text_with(
            &utf16(text),
            &MutationControl::default(),
            || Ok(()),
            |inputs| Ok(app.borrow_mut().receive(inputs)),
            |_| {
                app.borrow_mut().take_and_translate();
                Ok(())
            },
        )
        .unwrap();
        let mut app = app.into_inner();
        app.take_and_translate();
        // Tab and Enter arrive as VK_TAB and VK_RETURN, which translate to '\t' and '\r'.
        assert_eq!(app.typed, utf16(&text.replace('\n', "\r")));

        // The same application given the whole text as one burst, as type_text used to send it,
        // reproduces what Notepad showed: every character becomes the last one.
        let mut burst = DrainingApp::default();
        let inputs: Vec<INPUT> = utf16("world!")
            .into_iter()
            .flat_map(|unit| [unicode_input(unit, false), unicode_input(unit, true)])
            .collect();
        burst.receive(&inputs);
        burst.take_and_translate();
        assert_eq!(burst.typed, utf16("!!!!!!"));
    }

    #[test]
    fn drag_cleanup_sends_only_unaccepted_releases() {
        let releases = pointer_release_inputs(MouseButton::Left, &[Key::Ctrl, Key::Shift]);
        for accepted in 0..=releases.len() {
            let control = MutationControl::default();
            control.dispatch_accepted(3);
            control.cancel();
            let mut calls = Vec::new();
            let result = release_inputs(&releases, &control, |inputs| {
                calls.push(inputs.len());
                Ok(if calls.len() == 1 {
                    accepted
                } else {
                    inputs.len()
                })
            });
            assert_eq!(result.is_ok(), accepted == releases.len());
            assert_eq!(control.progress().sent_events, 3 + accepted as u64);
            if accepted == releases.len() {
                assert_eq!(calls, [3]);
                assert_eq!(control.progress().cleanup, CleanupStatus::NotNeeded);
            } else {
                assert_eq!(calls, [3, 3 - accepted]);
                assert_eq!(control.progress().cleanup, CleanupStatus::Succeeded);
            }
        }
    }

    #[test]
    fn complete_unicode_dispatch_counts_events_without_claiming_application_effect() {
        let control = MutationControl::default();
        let text: Vec<u16> = "\u{65e5}\u{672c}\u{8a9e}\u{1f980}"
            .repeat(30)
            .encode_utf16()
            .collect();
        send_unicode_text_with(
            &text,
            &control,
            || Ok(()),
            |inputs| Ok(inputs.len()),
            |_| Ok(()),
        )
        .unwrap();
        control.input_complete();
        assert_eq!(control.progress().sent_events, text.len() as u64 * 2);
        assert_eq!(control.progress().input_outcome, InputOutcome::InputSent);
        assert_eq!(control.progress().cleanup, CleanupStatus::NotNeeded);
        let next = control.for_operation();
        assert_eq!(
            next.progress(),
            controlfreak_core::MutationProgress::default()
        );
        assert_ne!(control.progress(), next.progress());
    }

    fn utf16(text: &str) -> Vec<u16> {
        text.encode_utf16().collect()
    }

    #[test]
    fn line_breaks_and_tabs_become_enter_and_tab_key_presses() {
        let text = utf16("a\r\nb\n\tc\r");
        let segments = text_segments(&text);
        assert_eq!(
            segments,
            [
                TextSegment::Text(&text[0..1]),
                TextSegment::Key(Key::Enter),
                TextSegment::Text(&text[3..4]),
                TextSegment::Key(Key::Enter),
                TextSegment::Key(Key::Tab),
                TextSegment::Text(&text[6..7]),
                TextSegment::Key(Key::Enter),
            ]
        );
        assert!(text_segments(&[]).is_empty());
        let plain = utf16("no controls \u{1f980}");
        assert_eq!(text_segments(&plain), [TextSegment::Text(&plain)]);
        // Consecutive breaks are separate presses, and a CR LF pair is one.
        let blank = utf16("\n\n\r\n\r\r");
        assert_eq!(text_segments(&blank), [TextSegment::Key(Key::Enter); 5]);
    }

    #[test]
    fn typed_text_sends_return_and_tab_as_virtual_keys_between_unicode_packets() {
        let control = MutationControl::default();
        let mut sent: Vec<Vec<(u16, u16, bool)>> = Vec::new();
        let mut validations = 0;
        send_unicode_text_with(
            &utf16("ab\r\n\tc"),
            &control,
            || {
                validations += 1;
                Ok(())
            },
            |inputs| {
                sent.push(
                    inputs
                        .iter()
                        .map(|input| {
                            // SAFETY: Every INPUT here was built by this module as a keyboard event.
                            let key = unsafe { input.Anonymous.ki };
                            (key.wVk.0, key.wScan, key.dwFlags.contains(KEYEVENTF_KEYUP))
                        })
                        .collect(),
                );
                Ok(inputs.len())
            },
            |_| Ok(()),
        )
        .unwrap();
        // Every character, Enter and Tab is validated and sent as its own keystroke.
        assert_eq!(validations, 5);
        assert_eq!(
            sent,
            [
                [(0, 97, false), (0, 97, true)],
                [(0, 98, false), (0, 98, true)],
                [(0x0D, 0, false), (0x0D, 0, true)],
                [(0x09, 0, false), (0x09, 0, true)],
                [(0, 99, false), (0, 99, true)],
            ]
        );
        assert_eq!(control.progress().sent_events, 10);
    }

    #[test]
    fn a_held_enter_or_tab_is_refused_without_sending_anything_for_that_segment() {
        for (text, held, earlier) in [
            ("a\nb", 0x0D, 2),
            ("a\tb", 0x09, 2),
            ("\n", 0x0D, 0),
            ("ab\tc", 0x09, 4),
        ] {
            let control = MutationControl::default();
            let mut batches = 0;
            let result = send_text_checking_held_keys(
                &utf16(text),
                &control,
                &TypingDeadline::after(None, Instant::now),
                || Ok(()),
                |inputs| {
                    batches += 1;
                    Ok(inputs.len())
                },
                |key| key == held,
                |_| Ok(()),
            );
            let error = result.expect_err("a held key must be refused");
            assert_eq!(error.reason_code(), Some("key_held"), "{text:?}");
            // Only the text before the key was sent; no down and no compensating up for the key.
            assert_eq!(control.progress().sent_events, earlier, "{text:?}");
            assert_eq!(batches * 2, earlier, "{text:?}");
        }
    }

    #[test]
    fn a_held_modifier_refuses_text_before_the_first_unit() {
        for modifier in HELD_MODIFIER_KEYS {
            for text in ["abc", "\tc", "\n", "\u{1f980}"] {
                let control = MutationControl::default();
                let error = send_text_checking_held_keys(
                    &utf16(text),
                    &control,
                    &TypingDeadline::after(None, Instant::now),
                    || Ok(()),
                    |_| panic!("a held modifier must refuse before any keystroke"),
                    |key| key == modifier,
                    |_| Ok(()),
                )
                .expect_err("a held modifier must refuse the text");
                assert_eq!(error.reason_code(), Some("key_held"), "{modifier:#x}");
                assert!(error.to_string().contains("modifier key"), "{error}");
                assert_eq!(control.progress(), MutationControl::default().progress());
            }
        }
    }

    #[test]
    fn a_modifier_pressed_while_typing_stops_before_the_next_unit() {
        // Alt goes down after two characters, as a person reaching for a shortcut would.
        for text in ["abcd", "ab\tc"] {
            let control = MutationControl::default();
            let batches = std::cell::Cell::new(0);
            let error = send_text_checking_held_keys(
                &utf16(text),
                &control,
                &TypingDeadline::after(None, Instant::now),
                || Ok(()),
                |inputs| {
                    batches.set(batches.get() + 1);
                    Ok(inputs.len())
                },
                |key| key == 0x12 && batches.get() >= 2,
                |_| Ok(()),
            )
            .expect_err("a modifier pressed mid-text must stop typing");
            assert_eq!(error.reason_code(), Some("key_held"), "{text:?}");
            assert_eq!(batches.get(), 2, "{text:?}");
            assert_eq!(control.progress().sent_events, 4, "{text:?}");
            assert_eq!(
                control.progress().input_outcome,
                InputOutcome::PartiallySent
            );
            // Each sent unit was released in its own batch, so nothing is left to clean up.
            assert_eq!(control.progress().cleanup, CleanupStatus::NotNeeded);
        }
    }

    #[test]
    fn a_key_that_becomes_held_after_earlier_text_is_refused_at_its_segment() {
        let control = MutationControl::default();
        let mut sent_batches = 0;
        let mut queries = 0;
        let result = send_text_checking_held_keys(
            &utf16("a\nb\n"),
            &control,
            &TypingDeadline::after(None, Instant::now),
            || Ok(()),
            |inputs| {
                sent_batches += 1;
                Ok(inputs.len())
            },
            |key| {
                if key != 0x0D {
                    return false;
                }
                queries += 1;
                queries > 1
            },
            |_| Ok(()),
        );
        assert!(result.is_err());
        // Text and the first Enter went out; the second Enter was refused before sending.
        assert_eq!(sent_batches, 3);
        assert_eq!(control.progress().sent_events, 2 + 2 + 2);
    }

    #[test]
    fn a_refused_revalidation_before_a_line_break_keeps_the_earlier_text() {
        let control = MutationControl::default();
        let mut validations = 0;
        let mut batches = 0;
        let result = send_unicode_text_with(
            &utf16("ab\ncd"),
            &control,
            || {
                validations += 1;
                // The third validation is the one before the Enter.
                if validations == 3 {
                    Err(failure())
                } else {
                    Ok(())
                }
            },
            |inputs| {
                batches += 1;
                Ok(inputs.len())
            },
            |_| Ok(()),
        );
        assert!(result.is_err());
        assert_eq!(batches, 2);
        assert_eq!(control.progress().sent_events, 4);
    }

    #[test]
    fn punctuation_keys_use_the_layout_when_it_types_them_unshifted() {
        for (key, character, us) in [
            (Key::Semicolon, ';', 0xBA),
            (Key::Slash, '/', 0xBF),
            (Key::Backtick, '`', 0xC0),
            (Key::LeftBracket, '[', 0xDB),
            (Key::Backslash, '\\', 0xDC),
            (Key::RightBracket, ']', 0xDD),
            (Key::Quote, '\'', 0xDE),
        ] {
            // Without a layout answer the US key position is used.
            assert_eq!(
                virtual_key_with(key, |_| LayoutAnswer::Unavailable),
                (VIRTUAL_KEY(us), false)
            );
            // A layout that moves the character to another key wins.
            let (vk, extended) = virtual_key_with(key, |asked| {
                assert_eq!(asked, character);
                LayoutAnswer::Unshifted(0x41)
            });
            assert_eq!((vk.0, extended), (0x41, false));
        }
        // Keys that never move do not consult the layout at all.
        for (key, vk) in [
            (Key::Comma, 0xBC),
            (Key::Period, 0xBE),
            (Key::Minus, 0xBD),
            (Key::Equals, 0xBB),
        ] {
            assert_eq!(
                virtual_key_with(key, |_| panic!("layout lookup is not needed")),
                (VIRTUAL_KEY(vk), false)
            );
        }
    }

    #[test]
    fn layout_results_are_classified_by_the_modifiers_they_need() {
        assert_eq!(layout_answer(0x00BA), LayoutAnswer::Unshifted(0xBA));
        assert_eq!(layout_answer(0x01BA), LayoutAnswer::NeedsModifier);
        assert_eq!(layout_answer(0x06BA), LayoutAnswer::NeedsModifier);
        assert_eq!(layout_answer(-1), LayoutAnswer::Unavailable);
    }

    #[test]
    fn a_punctuation_key_that_needs_shift_or_altgr_on_the_layout_is_refused_not_guessed() {
        // A German-style layout: slash needs Shift, backslash needs AltGr, the rest are plain.
        let german = |character: char| match character {
            '/' | '\\' => LayoutAnswer::NeedsModifier,
            ';' => LayoutAnswer::Unshifted(0xC0),
            _ => LayoutAnswer::Unavailable,
        };
        for keys in [
            vec![Key::Slash],
            vec![Key::Ctrl, Key::Backslash],
            vec![Key::Ctrl, Key::Semicolon, Key::Slash],
        ] {
            let error = ensure_keys_press_alone(&keys, german).unwrap_err();
            assert!(
                matches!(&error, PlatformError::InvalidArgument { argument, .. } if argument == "keys"),
                "{error}"
            );
            assert!(error.to_string().contains("type_text"), "{error}");
            // A chord is told to name the layout's own combination; a single key is not.
            assert_eq!(
                error.to_string().contains("ctrl+shift+7"),
                keys.len() > 1,
                "{error}"
            );
        }
        // Keys that the layout types plainly, or cannot say anything about, are not refused, and
        // neither are keys that are not layout-dependent punctuation.
        ensure_keys_press_alone(&[Key::Ctrl, Key::Semicolon, Key::Quote, Key::A], german).unwrap();
        ensure_keys_press_alone(&[Key::Comma, Key::Enter], |_| LayoutAnswer::NeedsModifier)
            .unwrap();
    }

    #[test]
    fn numpad_system_and_media_keys_map_to_their_virtual_keys() {
        for (key, vk, extended) in [
            (Key::Numpad0, 0x60, false),
            (Key::Numpad9, 0x69, false),
            (Key::NumpadMultiply, 0x6A, false),
            (Key::NumpadAdd, 0x6B, false),
            (Key::NumpadSubtract, 0x6D, false),
            (Key::NumpadDecimal, 0x6E, false),
            (Key::NumpadDivide, 0x6F, true),
            (Key::NumLock, 0x90, true),
            (Key::PrintScreen, 0x2C, true),
            (Key::CapsLock, 0x14, false),
            (Key::ScrollLock, 0x91, false),
            (Key::Pause, 0x13, false),
            (Key::Menu, 0x5D, true),
            (Key::VolumeMute, 0xAD, false),
            (Key::VolumeDown, 0xAE, false),
            (Key::VolumeUp, 0xAF, false),
            (Key::MediaNext, 0xB0, false),
            (Key::MediaPrevious, 0xB1, false),
            (Key::MediaStop, 0xB2, false),
            (Key::MediaPlayPause, 0xB3, false),
        ] {
            assert_eq!(
                virtual_key_with(key, |_| panic!("not a layout-dependent key")),
                (VIRTUAL_KEY(vk), extended),
                "{key:?}"
            );
        }
    }

    #[test]
    fn every_key_has_its_own_virtual_key() {
        let mut seen = std::collections::HashMap::new();
        for key in Key::ALL.iter().copied() {
            let (vk, _) = virtual_key_with(key, |_| LayoutAnswer::Unavailable);
            assert_ne!(vk.0, 0, "{key:?}");
            if let Some(previous) = seen.insert(vk.0, key) {
                panic!("{previous:?} and {key:?} share virtual key {:#x}", vk.0);
            }
        }
    }

    fn event_kinds(inputs: &[INPUT]) -> Vec<&'static str> {
        inputs
            .iter()
            .map(|input| {
                if input.r#type == INPUT_MOUSE {
                    // SAFETY: Every INPUT here was built by this module with a matching tag.
                    let flags = unsafe { input.Anonymous.mi.dwFlags };
                    if flags.contains(MOUSEEVENTF_LEFTDOWN) {
                        "down"
                    } else {
                        "up"
                    }
                } else {
                    // SAFETY: As above, for a keyboard event.
                    let up = unsafe { input.Anonymous.ki.dwFlags }.contains(KEYEVENTF_KEYUP);
                    if up { "key-up" } else { "key-down" }
                }
            })
            .collect()
    }

    #[test]
    fn clicks_pause_with_the_button_held_and_not_after_the_last_event() {
        let inputs = click_inputs(MouseButton::Left, 2, &[Key::Ctrl]);
        let steps = split_after_button_down(&inputs);
        assert_eq!(
            steps
                .iter()
                .map(|step| event_kinds(step))
                .collect::<Vec<_>>(),
            [
                vec!["key-down", "down"],
                vec!["up", "down"],
                vec!["up", "key-up"]
            ]
        );
        let control = MutationControl::default();
        let events_cell = std::cell::RefCell::new(Vec::<String>::new());
        send_with_button_dwell(
            "click_mouse",
            &inputs,
            &control,
            || Ok(()),
            |batch| {
                events_cell
                    .borrow_mut()
                    .push(format!("send:{}", batch.len()));
                Ok(batch.len())
            },
            || {
                events_cell.borrow_mut().push("dwell".to_owned());
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(
            *events_cell.borrow(),
            ["send:2", "dwell", "send:2", "dwell", "send:2"]
        );
        assert_eq!(control.progress().cleanup, CleanupStatus::NotNeeded);
        // No press, no pause.
        let keys = key_chord_inputs(&[Key::Ctrl, Key::C]);
        assert_eq!(split_after_button_down(&keys).len(), 1);
    }

    #[test]
    fn a_failed_or_cancelled_pause_releases_the_button_and_modifiers_that_were_sent() {
        let inputs = click_inputs(MouseButton::Left, 1, &[Key::Ctrl]);
        let control = MutationControl::default();
        let mut sent = Vec::new();
        let result = send_with_button_dwell(
            "click_mouse",
            &inputs,
            &control,
            || Ok(()),
            |batch| {
                sent.push(event_kinds(batch));
                Ok(batch.len())
            },
            || Err(failure()),
        );
        assert!(result.is_err());
        // The release of everything still held follows the first step, in reverse order.
        assert_eq!(sent, [vec!["key-down", "down"], vec!["up", "key-up"]]);
        assert_eq!(control.progress().cleanup, CleanupStatus::Succeeded);

        // A click cancelled before anything was sent has nothing to release.
        let control = MutationControl::default();
        control.cancel();
        assert!(
            send_with_button_dwell(
                "click_mouse",
                &inputs,
                &control,
                || Ok(()),
                |_| panic!("cancelled click must not dispatch"),
                || Ok(()),
            )
            .is_err()
        );
    }

    #[test]
    fn a_partially_accepted_click_step_releases_only_what_was_accepted() {
        let inputs = click_inputs(MouseButton::Left, 1, &[Key::Ctrl]);
        let control = MutationControl::default();
        let mut calls = Vec::new();
        let result = send_with_button_dwell(
            "click_mouse",
            &inputs,
            &control,
            || Ok(()),
            |batch| {
                calls.push(event_kinds(batch));
                // The first call accepts only the modifier press.
                Ok(if calls.len() == 1 { 1 } else { batch.len() })
            },
            || Ok(()),
        );
        assert!(result.is_err());
        assert_eq!(calls, [vec!["key-down", "down"], vec!["key-up"]]);
        assert_eq!(control.progress().cleanup, CleanupStatus::Succeeded);
    }

    #[test]
    fn held_buttons_refuse_a_click_before_any_dispatch() {
        let inputs = click_inputs(MouseButton::Left, 1, &[]);
        let control = MutationControl::default();
        let error = send_with_button_dwell_if_idle(
            "click_mouse",
            &inputs,
            &control,
            |_| true,
            || Ok(()),
            |_| panic!("held button must not dispatch"),
            || Ok(()),
        )
        .unwrap_err();
        assert!(error.to_string().contains("already held"));
    }

    #[test]
    fn a_target_that_stops_being_valid_during_the_dwell_gets_no_second_press() {
        // A double click is three batches. Validation turns false during the first dwell.
        let inputs = click_inputs(MouseButton::Left, 2, &[Key::Ctrl]);
        let control = MutationControl::default();
        let mut sent = Vec::new();
        let mut validations = 0;
        let result = send_with_button_dwell(
            "click_mouse",
            &inputs,
            &control,
            || {
                validations += 1;
                Err(PlatformError::TargetInvalidated {
                    reason: "the foreground changed during the dwell".into(),
                })
            },
            |batch| {
                sent.push(event_kinds(batch));
                Ok(batch.len())
            },
            || Ok(()),
        );
        assert!(matches!(
            result,
            Err(PlatformError::TargetInvalidated { .. })
        ));
        assert_eq!(validations, 1);
        // Only the acknowledged press and modifier are released; no new press follows.
        assert_eq!(sent, [vec!["key-down", "down"], vec!["up", "key-up"]]);
        assert_eq!(control.progress().cleanup, CleanupStatus::Succeeded);
    }

    #[test]
    fn every_batch_with_new_input_is_validated_right_before_it_is_sent() {
        let inputs = click_inputs(MouseButton::Left, 3, &[]);
        let control = MutationControl::default();
        let log = std::cell::RefCell::new(Vec::<&str>::new());
        send_with_button_dwell(
            "click_mouse",
            &inputs,
            &control,
            || {
                log.borrow_mut().push("validate");
                Ok(())
            },
            |batch| {
                log.borrow_mut().push("send");
                Ok(batch.len())
            },
            || {
                log.borrow_mut().push("dwell");
                Ok(())
            },
        )
        .unwrap();
        // down | up down | up down | up (four batches): the caller validated the first batch
        // itself, and the last batch only releases, so it is not validated.
        assert_eq!(
            *log.borrow(),
            [
                "send", "dwell", "validate", "send", "dwell", "validate", "send", "dwell", "send"
            ]
        );
    }

    #[test]
    fn a_release_only_batch_is_sent_even_when_validation_would_refuse() {
        let inputs = click_inputs(MouseButton::Left, 1, &[Key::Ctrl]);
        let control = MutationControl::default();
        let mut sent = Vec::new();
        send_with_button_dwell(
            "click_mouse",
            &inputs,
            &control,
            || panic!("a batch that only releases must not be validated"),
            |batch| {
                sent.push(batch.len());
                Ok(batch.len())
            },
            || Ok(()),
        )
        .unwrap();
        // Ctrl down + button down, then button up + Ctrl up.
        assert_eq!(sent, [2, 2]);
        assert_eq!(control.progress().cleanup, CleanupStatus::NotNeeded);
    }
}
