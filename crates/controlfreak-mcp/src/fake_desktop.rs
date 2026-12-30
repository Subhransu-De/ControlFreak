//! A small stateful desktop for MCP tests: windows with owners and process IDs, a foreground
//! window, popups, resizes and closes. It applies the same admission rules as the Windows
//! backend (`controlfreak-platform` `target.rs`), so tests can drive recovery paths through the
//! real tools and assert outcomes instead of reading private session state. The real rules are
//! covered by the platform tests; this model only keeps the two in step at the tool boundary.
//!
//! Rules modelled:
//! - A reference names one window. Closing it makes the reference unknown, which is fatal for the
//!   session that approved it. Resizing keeps the reference: the next input action is refused
//!   once with `target_moved`, and the session's reference takes the new bounds.
//! - Input is accepted while the foreground window belongs to the approved window's process. Any
//!   other foreground is refused for that action only; the session survives.
//! - An action may name a window that the approved window owns (through any number of owners)
//!   when the two processes have the same integrity level and the owned one has no UI Access.
//!   Its input needs that window, or a window of its process that it owns, in front. A closed or
//!   unsuitable owned window refuses that action only.
//! - Pointer input lands on the foreground window.
//! - An untitled window gets no reference and is not listed. Action evidence reports the
//!   foreground window in every observation mode, untitled windows by class and process only.
//! - A refused focus request is followed by one activation helper answer when a test sets one,
//!   as `focus_window` asks the helper once after Windows refuses the server's own request.

use controlfreak_core::{
    AccessibilityBackend, ActionObservation, ActivationHelperOutcome, BackendIdentity,
    BackendMetadata, CapabilityDescriptor, CaptureWindowRequest, DisplayBackend, DisplayBounds,
    DisplayInfo, DisplayLayout, ElementAction, ElementActionRequest, ElementActionResult,
    ElementBounds, ElementInfo, ElementPattern, ElementQueryCounts, ElementQueryStatus,
    ElementRole, FindElementsRequest, FindElementsResult, FocusWindowRequest, ForegroundWindow,
    IncludedWindow, KeyChordRequest, KeyboardActionResult, KeyboardBackend, MouseClickRequest,
    MousePosition, MutationControl, OcrBackend, PermissionDescriptor, Platform, PlatformError,
    PointerActionResult, PointerBackend, PopupWindow, TextInputRequest, UnlistedWindow,
    WaitForWindowRequest, WindowBackend, WindowBounds, WindowFocusResult, WindowInfo, WindowList,
    WindowScreenshot, WindowWaitResult,
};
use std::sync::Mutex;

/// What a window received, in order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Received {
    Click { window: u32, x: u32, y: u32 },
    Keys { window: u32, keys: Vec<String> },
    Text { window: u32, text: String },
    Focus { window: u32 },
    Element { window: u32, action: ElementAction },
}

/// How the fake UI Automation provider handles an element action.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum ActionProvider {
    #[default]
    Answers,
    /// The pattern call does not return: the helper gives up and the effect is unknown.
    Hangs,
    /// The pattern call blocks until the work is stopped or cancelled.
    BlocksUntilStopped,
}

#[derive(Clone)]
struct FakeWindow {
    key: u32,
    title: String,
    process_id: u32,
    owner: Option<u32>,
    bounds: WindowBounds,
    /// The bounds the window's reference last checked input against. A resize changes `bounds`
    /// only, as the real reference keeps the bounds it was issued or last validated with.
    checked: WindowBounds,
    open: bool,
    /// The integrity level of the window's process, as a Windows RID.
    integrity: u32,
    /// The window's process has UI Access.
    ui_access: bool,
}

#[derive(Default)]
struct State {
    windows: Vec<FakeWindow>,
    foreground: Option<u32>,
    received: Vec<Received>,
    /// How many upcoming `focus_window` calls Windows refuses to activate.
    focus_refusals: u32,
    /// What the activation helper answers after such a refusal. `None` is a server without one.
    helper: Option<ActivationHelperOutcome>,
    /// The windows' UI Automation provider does not answer.
    accessibility_unavailable: bool,
    action_provider: ActionProvider,
    /// What the readiness probe finds. `None` is a backend without a probe.
    readiness: Option<controlfreak_core::RuntimeReadiness>,
    /// How many readiness probes ran.
    probes: u32,
}

#[derive(Default)]
pub(super) struct FakeDesktop(Mutex<State>);

/// The integrity level of an ordinary user's process.
const MEDIUM: u32 = 0x2000;

/// Most owners an owner walk follows, as on Windows.
const MAX_OWNERS: usize = 32;

fn reference(window: &FakeWindow) -> String {
    format!("target-{:08X}-0000-0000-0000-000000000000", window.key)
}

/// Whether the window gets a reference and is listed. As on Windows, an untitled window, such as
/// a popup menu, does not.
fn listed(window: &FakeWindow) -> bool {
    window.open && !window.title.is_empty()
}

const fn class_name(window: &FakeWindow) -> &'static str {
    if window.title.is_empty() {
        "FakePopup"
    } else {
        "FakeWindow"
    }
}

fn info(window: &FakeWindow, state: &State) -> WindowInfo {
    WindowInfo {
        id: reference(window),
        title: window.title.clone(),
        class_name: class_name(window).into(),
        process_id: window.process_id,
        bounds: window.bounds,
        display_id: "fake".into(),
        is_foreground: state.foreground == Some(window.key),
        is_minimized: false,
        owner: window
            .owner
            .and_then(|owner| state.window(owner))
            .map(reference),
    }
}

fn unknown_reference() -> PlatformError {
    PlatformError::TargetInvalidated {
        reason: "unknown, expired, or destroyed target reference; observe again".into(),
    }
}

impl State {
    fn window(&self, key: u32) -> Option<&FakeWindow> {
        self.windows
            .iter()
            .find(|window| window.key == key && window.open)
    }

    fn resolve(&self, id: &str) -> Option<&FakeWindow> {
        self.windows
            .iter()
            .find(|window| listed(window) && reference(window) == id)
    }

    /// Whether `owner` is in `window`'s chain of owners, within a bounded walk.
    fn owns(&self, owner: u32, window: &FakeWindow) -> bool {
        let mut next = window.owner;
        for _ in 0..MAX_OWNERS {
            match next.and_then(|key| self.window(key)) {
                Some(current) if current.key == owner => return true,
                Some(current) => next = current.owner,
                None => return false,
            }
        }
        false
    }

    /// Whether the session on `target` may address `window` in its place: the target owns it,
    /// at the same integrity level, without UI Access.
    fn addressable(&self, target: &FakeWindow, window: &FakeWindow) -> bool {
        self.owns(target.key, window) && window.integrity == target.integrity && !window.ui_access
    }

    /// The refusal for a foreground window that may not take the input addressed to `target`,
    /// naming it relative to the session's `approved` window.
    fn not_foreground(
        &self,
        approved: &FakeWindow,
        foreground: Option<&FakeWindow>,
    ) -> PlatformError {
        PlatformError::TargetRefused {
            cause: controlfreak_core::RefusalCause::NotForeground,
            reason: "another process holds the foreground".into(),
            foreground: foreground.map(|window| {
                let owned_by_target =
                    window.process_id != approved.process_id && self.owns(approved.key, window);
                controlfreak_core::ForegroundHolder {
                    target_ref: listed(window).then(|| reference(window)),
                    title: (!window.title.is_empty()).then(|| window.title.clone()),
                    process_id: window.process_id,
                    owned_by_target,
                    addressable: owned_by_target
                        && listed(window)
                        && self.addressable(approved, window),
                }
            }),
        }
    }

    fn add(&mut self, window: FakeWindow) -> u32 {
        let key = window.key;
        self.windows.push(window);
        self.foreground = Some(key);
        key
    }

    fn next_key(&self) -> u32 {
        u32::try_from(self.windows.len()).unwrap_or(u32::MAX) + 1
    }

    /// The open untitled popups owned by `target` in its own process, oldest (bottom) first, as
    /// `capture_window` with `include_popups` shows them. Another process's popup is never one.
    fn popups(&self, target: &FakeWindow) -> Vec<PopupWindow> {
        self.windows
            .iter()
            .filter(|window| {
                window.open
                    && window.title.is_empty()
                    && window.owner == Some(target.key)
                    && window.process_id == target.process_id
            })
            .map(|window| PopupWindow {
                class_name: class_name(window).into(),
                process_id: window.process_id,
                bounds: window.bounds,
                instance: u64::from(window.key),
            })
            .collect()
    }
}

fn owned_window_closed() -> PlatformError {
    PlatformError::refused(
        controlfreak_core::RefusalCause::OwnedWindowClosed,
        "the window this action named closed or changed",
    )
}

fn not_owned_window() -> PlatformError {
    PlatformError::refused(
        controlfreak_core::RefusalCause::NotOwnedWindow,
        "the session's approved window does not own this window, or it runs at another integrity level or with UI Access",
    )
}

/// The admission of a window that an action names in place of the approved one. A missing
/// approved window ends the session, as for any action; anything wrong with the named window
/// refuses only this action.
fn admit_owned<'a>(
    state: &'a State,
    control: &MutationControl,
    approved: &str,
    owned: &str,
) -> Result<(&'a FakeWindow, &'a FakeWindow), PlatformError> {
    let Some(target) = state.resolve(approved) else {
        control.invalidate_target();
        return Err(PlatformError::TargetInvalidated {
            reason: "window, process lifetime, owner, or desktop changed".into(),
        });
    };
    let window = state.resolve(owned).ok_or_else(owned_window_closed)?;
    if !state.addressable(target, window) {
        return Err(not_owned_window());
    }
    Ok((target, window))
}

fn display() -> DisplayInfo {
    DisplayInfo {
        id: "fake".into(),
        name: "Fake display".into(),
        bounds: DisplayBounds {
            left: 0,
            top: 0,
            width: 1920,
            height: 1080,
        },
        is_primary: true,
    }
}

impl FakeDesktop {
    pub(super) fn new() -> std::sync::Arc<Self> {
        std::sync::Arc::new(Self::default())
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Opens a top-level window that takes the foreground. Returns its key.
    pub(super) fn open(&self, title: &str, process_id: u32) -> u32 {
        let mut state = self.state();
        let key = state.next_key();
        state.add(FakeWindow {
            key,
            title: title.into(),
            process_id,
            owner: None,
            bounds: WindowBounds {
                left: 100,
                top: 100,
                width: 800,
                height: 600,
            },
            checked: WindowBounds {
                left: 100,
                top: 100,
                width: 800,
                height: 600,
            },
            open: true,
            integrity: MEDIUM,
            ui_access: false,
        })
    }

    /// Opens a dialog or popup owned by `owner`, in the owner's process, in the foreground. An
    /// empty title opens an untitled popup, such as a popup menu, which gets no reference.
    pub(super) fn open_owned(&self, owner: u32, title: &str) -> u32 {
        let mut state = self.state();
        let key = state.next_key();
        let process_id = state.window(owner).expect("owner is open").process_id;
        state.add(FakeWindow {
            key,
            title: title.into(),
            process_id,
            owner: Some(owner),
            bounds: WindowBounds {
                left: 300,
                top: 250,
                width: 300,
                height: 150,
            },
            checked: WindowBounds {
                left: 300,
                top: 250,
                width: 300,
                height: 150,
            },
            open: true,
            integrity: MEDIUM,
            ui_access: false,
        })
    }

    /// Opens a titled dialog owned by `owner` but in process `process_id`, in the foreground, as a
    /// browser shows its file dialog from a helper process.
    pub(super) fn open_owned_in(&self, owner: u32, title: &str, process_id: u32) -> u32 {
        let key = self.open_owned(owner, title);
        let mut state = self.state();
        if let Some(window) = state.windows.iter_mut().find(|window| window.key == key) {
            window.process_id = process_id;
        }
        key
    }

    /// Sets the integrity level of the window's process, as a Windows RID.
    pub(super) fn set_integrity(&self, key: u32, rid: u32) {
        if let Some(window) = self
            .state()
            .windows
            .iter_mut()
            .find(|window| window.key == key)
        {
            window.integrity = rid;
        }
    }

    /// Gives the window's process UI Access.
    pub(super) fn grant_ui_access(&self, key: u32) {
        if let Some(window) = self
            .state()
            .windows
            .iter_mut()
            .find(|window| window.key == key)
        {
            window.ui_access = true;
        }
    }

    /// Makes every window's UI Automation provider stop answering.
    pub(super) fn stop_accessibility(&self) {
        self.state().accessibility_unavailable = true;
    }

    /// Sets how the provider handles the next element actions.
    pub(super) fn set_action_provider(&self, provider: ActionProvider) {
        self.state().action_provider = provider;
    }

    /// Opens an untitled popup at `bounds`, owned by `owner` but in process `process_id`, in the
    /// foreground. A popup of another process models a window that only looks related.
    pub(super) fn open_popup(&self, owner: u32, process_id: u32, bounds: WindowBounds) -> u32 {
        let mut state = self.state();
        let key = state.next_key();
        state.add(FakeWindow {
            key,
            title: String::new(),
            process_id,
            owner: Some(owner),
            bounds,
            checked: bounds,
            open: true,
            integrity: MEDIUM,
            ui_access: false,
        })
    }

    /// Changes the window's size. Its reference stays, as for the same window on Windows.
    pub(super) fn resize(&self, key: u32) {
        let mut state = self.state();
        let window = state
            .windows
            .iter_mut()
            .find(|window| window.key == key)
            .expect("window exists");
        window.bounds.width += 40;
    }

    /// Closes the window; the foreground falls to its owner when it has one.
    pub(super) fn close(&self, key: u32) {
        let mut state = self.state();
        let owner = state.window(key).and_then(|window| window.owner);
        if let Some(window) = state.windows.iter_mut().find(|window| window.key == key) {
            window.open = false;
        }
        if state.foreground == Some(key) {
            state.foreground = owner;
        }
    }

    /// The reference the tools use for this window right now.
    pub(super) fn id(&self, key: u32) -> String {
        let state = self.state();
        reference(state.window(key).expect("window is open"))
    }

    /// Makes the next `count` focus requests fail like Windows refusing a background activation.
    pub(super) fn refuse_focus(&self, count: u32) {
        self.state().focus_refusals = count;
    }

    /// Makes the activation helper give `answer` whenever the server's own request is refused.
    pub(super) fn answer_helper(&self, answer: ActivationHelperOutcome) {
        self.state().helper = Some(answer);
    }

    /// Makes the readiness probe find `readiness`.
    pub(super) fn set_readiness(&self, readiness: controlfreak_core::RuntimeReadiness) {
        self.state().readiness = Some(readiness);
    }

    pub(super) fn probes(&self) -> u32 {
        self.state().probes
    }

    pub(super) fn received(&self) -> Vec<Received> {
        self.state().received.clone()
    }

    /// Admission for one input action: the approved window must still exist with the bounds its
    /// reference checked last, and the foreground window must belong to its process. Returns the
    /// key of the window that receives input. An action that names a window the approved one
    /// owns is checked against that window instead (see `admit_addressed`).
    fn admit(&self, control: &MutationControl, operation: &str) -> Result<u32, PlatformError> {
        control.check(operation)?;
        control.check_target()?;
        let approved =
            control
                .approved_target()
                .ok_or_else(|| PlatformError::TargetInvalidated {
                    reason: "an approved target reference is required".into(),
                })?;
        if let Some(owned) = control.addressed_target() {
            return self.admit_addressed(control, &approved, &owned);
        }
        let mut state = self.state();
        let Some(target) = state
            .windows
            .iter_mut()
            .find(|window| window.open && reference(window) == approved)
        else {
            control.invalidate_target();
            return Err(PlatformError::TargetInvalidated {
                reason: "window, process lifetime, owner, or desktop changed".into(),
            });
        };
        if target.bounds != target.checked {
            target.checked = target.bounds;
            return Err(PlatformError::refused(
                controlfreak_core::RefusalCause::TargetMoved,
                "the approved window moved or was resized",
            ));
        }
        let target = target.clone();
        let foreground = state.foreground.and_then(|key| state.window(key));
        if let Some(window) = foreground.filter(|window| window.process_id == target.process_id) {
            return Ok(window.key);
        }
        // As on Windows, the refusal names the window in front.
        Err(state.not_foreground(&target, foreground))
    }

    /// Admission for an action that names `owned`, a window the approved one owns: both windows
    /// pass `admit_owned`, the named window has the bounds its reference checked last, and it, or
    /// a window of its process that it owns, holds the foreground.
    fn admit_addressed(
        &self,
        control: &MutationControl,
        approved: &str,
        owned: &str,
    ) -> Result<u32, PlatformError> {
        let mut state = self.state();
        let (target, window) = admit_owned(&state, control, approved, owned)?;
        let (target, window) = (target.clone(), window.clone());
        if window.bounds != window.checked {
            if let Some(stored) = state
                .windows
                .iter_mut()
                .find(|stored| stored.key == window.key)
            {
                stored.checked = stored.bounds;
            }
            return Err(PlatformError::refused(
                controlfreak_core::RefusalCause::TargetMoved,
                "the window this action named moved or was resized",
            ));
        }
        let foreground = state.foreground.and_then(|key| state.window(key));
        if let Some(front) = foreground.filter(|front| {
            front.key == window.key
                || (front.process_id == window.process_id && state.owns(window.key, front))
        }) {
            return Ok(front.key);
        }
        Err(state.not_foreground(&target, foreground))
    }

    /// Records accepted input. Every delivery follows admission or a focus of a window that serves
    /// the target, so the target's process still holds the foreground afterwards.
    fn deliver(control: &MutationControl, events: u64) {
        control.dispatch_started();
        control.dispatch_accepted(events);
        control.input_complete();
        control.target_foreground(true);
    }
}

/// The evidence after an action, in every observation mode as on Windows: the foreground window
/// without a screenshot. An untitled window has no reference, so only its class and process are
/// reported, compared with the approved window's process.
fn observe(state: &State, control: &MutationControl) -> ActionObservation {
    let target_process = control
        .input_target()
        .and_then(|id| state.resolve(&id).map(|target| target.process_id));
    let foreground_window = state
        .foreground
        .and_then(|key| state.window(key))
        .map(|window| {
            if listed(window) {
                ForegroundWindow::Listed(info(window, state))
            } else {
                ForegroundWindow::Unlisted(UnlistedWindow {
                    class_name: class_name(window).into(),
                    process_id: window.process_id,
                    same_process_as_target: target_process.map(|pid| pid == window.process_id),
                })
            }
        });
    ActionObservation {
        foreground_window,
        screenshot: None,
        settle: None,
    }
}

impl BackendMetadata for FakeDesktop {
    fn identity(&self) -> BackendIdentity {
        BackendIdentity {
            platform: Platform::Windows,
            display_server: controlfreak_core::DisplayServer::Dwm,
            backend_id: "fake-desktop".into(),
        }
    }
    fn capabilities(&self) -> Vec<CapabilityDescriptor> {
        vec![]
    }
    fn permissions(&self) -> Vec<PermissionDescriptor> {
        vec![]
    }
    fn readiness(&self) -> controlfreak_core::RuntimeReadiness {
        let mut state = self.state();
        state.probes += 1;
        state.readiness.clone().unwrap_or_default()
    }
    fn validate_target_reference(&self, target: &str) -> Result<(), PlatformError> {
        self.state()
            .resolve(target)
            .map(|_| ())
            .ok_or_else(unknown_reference)
    }
    fn validate_owned_target(
        &self,
        target: &str,
        control: &MutationControl,
    ) -> Result<(), PlatformError> {
        control.check_target()?;
        let approved = control.approved_target().unwrap_or_default();
        admit_owned(&self.state(), control, &approved, target).map(|_| ())
    }
}

impl DisplayBackend for FakeDesktop {
    fn list_displays(&self) -> Result<Vec<DisplayInfo>, PlatformError> {
        Ok(vec![display()])
    }
}

impl OcrBackend for FakeDesktop {}

impl WindowBackend for FakeDesktop {
    fn list_windows(&self) -> Result<WindowList, PlatformError> {
        let state = self.state();
        Ok(WindowList {
            windows: state
                .windows
                .iter()
                .filter(|window| listed(window))
                .map(|window| info(window, &state))
                .collect(),
            truncated: false,
        })
    }

    fn wait_for_window(
        &self,
        request: &WaitForWindowRequest,
    ) -> Result<WindowWaitResult, PlatformError> {
        let state = self.state();
        let matches: Vec<WindowInfo> = state
            .windows
            .iter()
            .filter(|window| listed(window))
            .map(|window| info(window, &state))
            .filter(|window| request.window_id.as_ref().is_none_or(|id| *id == window.id))
            .filter(|window| request.matches(window))
            .collect();
        let count = matches.len();
        Ok(WindowWaitResult::from_matches(matches, count, 0)
            .unwrap_or_else(|| WindowWaitResult::timed_out(0)))
    }

    fn capture_window(
        &self,
        request: &CaptureWindowRequest,
    ) -> Result<WindowScreenshot, PlatformError> {
        let state = self.state();
        let window = state
            .resolve(&request.window_id)
            .ok_or_else(unknown_reference)?;
        let popups = if request.include_popups {
            Some(state.popups(window))
        } else {
            None
        };
        // The window and its popups; the fake display holds them all, so nothing is clipped.
        let source_bounds = popups.iter().flatten().fold(window.bounds, |area, popup| {
            let (left, top) = (
                area.left.min(popup.bounds.left),
                area.top.min(popup.bounds.top),
            );
            let right = (area.left + area.width.cast_signed())
                .max(popup.bounds.left + popup.bounds.width.cast_signed());
            let bottom = (area.top + area.height.cast_signed())
                .max(popup.bounds.top + popup.bounds.height.cast_signed());
            WindowBounds {
                left,
                top,
                width: (right - left).cast_unsigned(),
                height: (bottom - top).cast_unsigned(),
            }
        });
        Ok(WindowScreenshot {
            window: info(window, &state),
            source_bounds,
            display_layout: DisplayLayout::from_displays(&[display()]),
            png: vec![1, 2, 3],
            image_width: source_bounds.width,
            image_height: source_bounds.height,
            cursor_marker: false,
            capture_method: "windows_print_window",
            included_windows: popups.map(|popups| {
                popups
                    .into_iter()
                    .map(|window| IncludedWindow {
                        window,
                        capture_method: "windows_print_window",
                    })
                    .collect()
            }),
        })
    }

    fn window_popups(&self, window_id: &str) -> Result<Vec<PopupWindow>, PlatformError> {
        let state = self.state();
        let window = state.resolve(window_id).ok_or_else(unknown_reference)?;
        Ok(state.popups(window))
    }

    fn focus_window_controlled(
        &self,
        request: &FocusWindowRequest,
        control: &MutationControl,
    ) -> Result<WindowFocusResult, PlatformError> {
        control.check("focus_window")?;
        control.check_target()?;
        let approved = control.approved_target().unwrap_or_default();
        let mut state = self.state();
        let Some(window) = state.resolve(&request.window_id).cloned() else {
            if approved == request.window_id {
                control.invalidate_target();
            }
            return Err(PlatformError::TargetInvalidated {
                reason: "window, process lifetime, owner, or desktop changed".into(),
            });
        };
        // The approved window or a window of its process, as in the Windows backend, or a window
        // the approved one owns, which this action then addresses.
        let serves = approved == request.window_id
            || state
                .resolve(&approved)
                .is_some_and(|target| target.process_id == window.process_id);
        if !serves {
            admit_owned(&state, control, &approved, &request.window_id)?;
            control.address(&request.window_id);
        }
        if state.focus_refusals > 0 {
            state.focus_refusals -= 1;
            if let Some(answer) = state.helper {
                control.activation_helper(answer);
            }
            // A refused activation leaves the target alone, like the Windows backend.
            if state.helper != Some(ActivationHelperOutcome::Accepted) {
                return Err(PlatformError::ActivationFailed {
                    reason: "activation_refused".into(),
                    attempts: 3,
                    elapsed_ms: 400,
                });
            }
        }
        state.foreground = Some(window.key);
        state.received.push(Received::Focus { window: window.key });
        Self::deliver(control, 1);
        Ok(WindowFocusResult {
            window: info(&window, &state),
            observation: observe(&state, control),
            attempts: 1,
            elapsed_ms: 0,
        })
    }
}

impl PointerBackend for FakeDesktop {
    fn click_mouse_controlled(
        &self,
        request: &MouseClickRequest,
        control: &MutationControl,
    ) -> Result<PointerActionResult, PlatformError> {
        let window = self.admit(control, "click_mouse")?;
        self.state().received.push(Received::Click {
            window,
            x: request.x,
            y: request.y,
        });
        Self::deliver(control, 2);
        Ok(PointerActionResult {
            position: MousePosition {
                display_id: "fake".into(),
                local_x: request.x,
                local_y: request.y,
                virtual_x: i32::try_from(request.x).unwrap_or(i32::MAX),
                virtual_y: i32::try_from(request.y).unwrap_or(i32::MAX),
            },
            observation: observe(&self.state(), control),
        })
    }
}

impl KeyboardBackend for FakeDesktop {
    fn press_keys_controlled(
        &self,
        request: &KeyChordRequest,
        control: &MutationControl,
    ) -> Result<KeyboardActionResult, PlatformError> {
        let window = self.admit(control, "press_keys")?;
        self.state().received.push(Received::Keys {
            window,
            keys: request.keys.iter().map(|key| format!("{key:?}")).collect(),
        });
        Self::deliver(control, 2);
        Ok(KeyboardActionResult {
            observation: observe(&self.state(), control),
        })
    }

    fn type_text_controlled(
        &self,
        request: &TextInputRequest,
        control: &MutationControl,
    ) -> Result<KeyboardActionResult, PlatformError> {
        let window = self.admit(control, "type_text")?;
        self.state().received.push(Received::Text {
            window,
            text: request.text.clone(),
        });
        Self::deliver(control, 2);
        Ok(KeyboardActionResult {
            observation: observe(&self.state(), control),
        })
    }
}

/// Each window exposes itself and one `Ping` button at its top-left corner. Element references
/// name the window and the element, so the same element keeps its reference.
impl AccessibilityBackend for FakeDesktop {
    fn find_elements_controlled(
        &self,
        request: &FindElementsRequest,
        control: &MutationControl,
    ) -> Result<FindElementsResult, PlatformError> {
        control.check("find_elements")?;
        request.validate()?;
        let state = self.state();
        let window = state
            .resolve(&request.target_ref)
            .ok_or_else(unknown_reference)?;
        if state.accessibility_unavailable {
            return Err(PlatformError::failed(
                controlfreak_core::FailureCause::AccessibilityUnavailable,
                "find_elements",
                "the window's UI Automation provider did not answer",
            ));
        }
        let element = |index: u32, role, name: &str, depth, bounds: WindowBounds| ElementInfo {
            element_ref: format!("element-{:x}-{index}", window.key),
            role,
            name: name.to_owned(),
            name_truncated: false,
            password: false,
            depth,
            enabled: true,
            focusable: index > 0,
            focused: false,
            offscreen: false,
            bounds: Some(ElementBounds {
                display_id: "fake".into(),
                x: bounds.left,
                y: bounds.top,
                width: bounds.width,
                height: bounds.height,
            }),
            patterns: if index > 0 {
                vec![ElementPattern::Invoke]
            } else {
                vec![ElementPattern::Window]
            },
        };
        let button = WindowBounds {
            left: window.bounds.left + 10,
            top: window.bounds.top + 10,
            width: 80,
            height: 24,
        };
        let elements = [
            element(0, ElementRole::Window, &window.title, 0, window.bounds),
            element(1, ElementRole::Button, "Ping", 1, button),
        ]
        .into_iter()
        .filter(|candidate| {
            request.role.is_none_or(|role| candidate.role == role)
                && request
                    .name
                    .as_ref()
                    .is_none_or(|name| candidate.name.to_lowercase().contains(&name.to_lowercase()))
        })
        .take(if request.first_match {
            1
        } else {
            usize::try_from(request.max_elements).unwrap_or(usize::MAX)
        })
        .collect::<Vec<_>>();
        let early = request.first_match && !elements.is_empty();
        let limits_reached = if early {
            vec![controlfreak_core::ElementQueryLimit::FirstMatch]
        } else {
            Vec::new()
        };
        Ok(FindElementsResult {
            status: if early {
                ElementQueryStatus::Partial
            } else {
                ElementQueryStatus::Complete
            },
            truncated: early,
            limits_reached,
            counts: ElementQueryCounts {
                visited: if early && elements[0].depth == 0 {
                    1
                } else {
                    2
                },
                ..ElementQueryCounts::default()
            },
            elements,
        })
    }

    /// Admission as for input, then the semantic-action rules of the Windows backend: the
    /// approved window itself is in front, and the reference names its `Ping` button, the only
    /// element with the invoke pattern.
    fn act_on_element_controlled(
        &self,
        request: &ElementActionRequest,
        control: &MutationControl,
    ) -> Result<ElementActionResult, PlatformError> {
        request.validate()?;
        let window = self.admit(control, "act_on_element")?;
        let addressed = control.input_target().unwrap_or_default();
        let state = self.state();
        let target = state.resolve(&addressed).ok_or_else(unknown_reference)?.key;
        if window != target {
            return Err(PlatformError::refused(
                controlfreak_core::RefusalCause::NotForeground,
                "a semantic action needs the window it names itself in the foreground",
            ));
        }
        if request.element_ref != format!("element-{target:x}-1") {
            return Err(PlatformError::InvalidArgument {
                argument: "element_ref".into(),
                reason: "unknown or expired element reference".into(),
            });
        }
        if request.action != ElementAction::Invoke {
            return Err(PlatformError::InvalidArgument {
                argument: "action".into(),
                reason: "the element does not support this action's pattern".into(),
            });
        }
        let provider = state.action_provider;
        drop(state);
        control.dispatch_started();
        match provider {
            ActionProvider::Answers => {}
            ActionProvider::Hangs => {
                return Err(PlatformError::failed(
                    controlfreak_core::FailureCause::AccessibilityUnavailable,
                    "act_on_element",
                    "the provider did not answer; the action may or may not have happened",
                ));
            }
            ActionProvider::BlocksUntilStopped => loop {
                control.wait("act_on_element", std::time::Duration::from_millis(10))?;
            },
        }
        self.state().received.push(Received::Element {
            window,
            action: request.action,
        });
        control.dispatch_accepted(0);
        control.input_complete();
        control.target_foreground(true);
        Ok(ElementActionResult {
            observation: observe(&self.state(), control),
        })
    }
}
