use serde::{Deserialize, Serialize};

use crate::{
    CapabilityDescriptor, CapabilityReport, CaptureDisplayRequest, CaptureRegionRequest,
    CaptureWindowRequest, ClickTextRequest, ClickTextResult, DisplayInfo, DisplayScreenshot,
    DpiAwarenessStatus, ElementActionRequest, ElementActionResult, ElementBounds,
    FindElementsRequest, FindElementsResult, FindTextRequest, FindTextResult, FocusWindowRequest,
    KeyChordRequest, KeyboardActionResult, LocateElementRequest, MouseClickRequest,
    MouseDragRequest, MouseMoveRequest, MouseScrollRequest, MutationControl, OcrRegionRequest,
    OcrResult, PermissionDescriptor, PlatformError, PointerActionResult, PopupWindow,
    RuntimeReadiness, SecurityContext, TextInputRequest, VirtualDesktopList,
    VirtualDesktopSwitchRequest, VirtualDesktopSwitchResult, VisualBaseline, VisualBaselineRequest,
    VisualChangeResult, WaitForChangeSinceRequest, WaitForTextRequest, WaitForTextResult,
    WaitForVisualChangeRequest, WaitForWindowRequest, WindowFocusResult, WindowList,
    WindowScreenshot, WindowWaitResult,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Platform {
    Windows,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DisplayServer {
    Dwm,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackendIdentity {
    pub platform: Platform,
    pub display_server: DisplayServer,
    pub backend_id: String,
}

/// Identifies a backend and reports the capabilities it exposes.
pub trait BackendMetadata: Send + Sync + 'static {
    fn identity(&self) -> BackendIdentity;
    fn capabilities(&self) -> Vec<CapabilityDescriptor>;
    fn permissions(&self) -> Vec<PermissionDescriptor>;

    /// Validate that mutation admission is safe in the current desktop environment.
    fn check_control_environment(&self) -> Result<(), PlatformError> {
        Ok(())
    }

    /// Resets the activity indicator's action verb during a pause step inside `run_actions`, so
    /// the previous step's verb does not stay on screen while waiting.
    fn note_batch_wait(&self) {}

    fn validate_target_reference(&self, _target: &str) -> Result<(), PlatformError> {
        Err(PlatformError::unsupported(
            "approve_target",
            "the backend cannot validate target identities",
        ))
    }

    /// Admits `target`, a window other than the session's approved one, for one action of the
    /// session in `control`: the approved window is still valid, and `target` is a live window
    /// that the approved window owns and that may take the session's input. A backend that
    /// cannot tell refuses, so one session addresses only its approved window.
    fn validate_owned_target(
        &self,
        _target: &str,
        _control: &MutationControl,
    ) -> Result<(), PlatformError> {
        Err(PlatformError::TargetInvalidated {
            reason: "end the control session before approving a different target".into(),
        })
    }

    fn record_target_evidence(&self, _control: &MutationControl) {}

    fn security_context(&self) -> SecurityContext {
        SecurityContext::default()
    }

    /// The DPI awareness the server runs with, or `None` when the backend has no such notion.
    fn dpi_awareness(&self) -> Option<DpiAwarenessStatus> {
        None
    }

    /// Checks whether OCR and the helper processes work now. It blocks for at most a few
    /// seconds, so call it off async workers. It never captures the screen, reads window content
    /// or sends input. The default reports that nothing is implemented or configured.
    fn readiness(&self) -> RuntimeReadiness {
        RuntimeReadiness::default()
    }

    /// The UI Automation helper's readiness from what it last showed, without starting it. It is
    /// cheap, so a server reads it on every report instead of caching it with the probe.
    fn ui_automation_readiness(&self) -> crate::Readiness {
        crate::Readiness::Unsupported {
            reason: crate::ReadinessReason::NotConfigured,
        }
    }

    /// The full report, including a fresh [`BackendMetadata::readiness`] probe.
    fn report(&self) -> CapabilityReport {
        CapabilityReport::new(
            self.identity(),
            self.capabilities(),
            self.permissions(),
            self.security_context(),
            self.readiness(),
        )
    }
}

/// Captures displays and tracks visual changes.
pub trait DisplayBackend {
    /// Check the observation rectangle before input, including before a batch's first step.
    fn check_observation_region(
        &self,
        options: &crate::ObservationOptions,
        _control: &MutationControl,
    ) -> Result<(), PlatformError> {
        options.check_region_use()?;
        if options.region_use != crate::RegionUse::Crop {
            return Err(PlatformError::unsupported(
                "settle",
                "the backend cannot watch a region",
            ));
        }
        Ok(())
    }

    /// Fresh foreground evidence after a batch's trailing waits, under its existing lease.
    fn observe_after_wait(
        &self,
        _options: &crate::ObservationOptions,
        _control: &MutationControl,
    ) -> Result<crate::ActionObservation, PlatformError> {
        Err(PlatformError::unsupported(
            "run_actions",
            "the backend cannot observe after a wait",
        ))
    }

    fn list_displays(&self) -> Result<Vec<DisplayInfo>, PlatformError> {
        Err(PlatformError::unsupported(
            "list_displays",
            "the active platform backend has no display implementation",
        ))
    }

    fn capture_display(
        &self,
        _request: &CaptureDisplayRequest,
    ) -> Result<DisplayScreenshot, PlatformError> {
        Err(PlatformError::unsupported(
            "capture_display",
            "the active platform backend has no screen-capture implementation",
        ))
    }

    fn capture_region(
        &self,
        _request: &CaptureRegionRequest,
    ) -> Result<DisplayScreenshot, PlatformError> {
        Err(PlatformError::unsupported(
            "capture_region",
            "the active platform backend has no region-capture implementation",
        ))
    }

    fn wait_for_visual_change_controlled(
        &self,
        request: &WaitForVisualChangeRequest,
        control: &MutationControl,
    ) -> Result<VisualChangeResult, PlatformError> {
        control.check("wait_for_visual_change")?;
        let result = self.wait_for_visual_change(request)?;
        control.check("wait_for_visual_change")?;
        Ok(result)
    }

    fn wait_for_visual_change(
        &self,
        _request: &WaitForVisualChangeRequest,
    ) -> Result<VisualChangeResult, PlatformError> {
        Err(PlatformError::unsupported(
            "wait_for_visual_change",
            "the active platform backend has no visual-wait implementation",
        ))
    }

    fn capture_visual_baseline(
        &self,
        _request: &VisualBaselineRequest,
    ) -> Result<VisualBaseline, PlatformError> {
        Err(PlatformError::unsupported(
            "capture_visual_baseline",
            "the active platform backend has no visual-baseline implementation",
        ))
    }

    fn wait_for_change_since_controlled(
        &self,
        request: &WaitForChangeSinceRequest,
        control: &MutationControl,
    ) -> Result<VisualChangeResult, PlatformError> {
        control.check("wait_for_change_since")?;
        let result = self.wait_for_change_since(request)?;
        control.check("wait_for_change_since")?;
        Ok(result)
    }

    fn wait_for_change_since(
        &self,
        _request: &WaitForChangeSinceRequest,
    ) -> Result<VisualChangeResult, PlatformError> {
        Err(PlatformError::unsupported(
            "wait_for_change_since",
            "the active platform backend has no visual-baseline implementation",
        ))
    }
}

/// Gap between text-wait passes.
const TEXT_POLL_GAP: std::time::Duration = std::time::Duration::from_millis(100);

/// Repeats `pass` until the text condition holds or the timeout elapses, returning the final
/// pass. A backend can pass a closure that skips recognition when it knows nothing changed.
///
/// # Errors
///
/// Returns the first failing pass, a cancellation, or an invalid `timeout_ms`.
pub fn wait_for_text_with(
    request: &WaitForTextRequest,
    control: &MutationControl,
    mut pass: impl FnMut() -> Result<FindTextResult, PlatformError>,
) -> Result<WaitForTextResult, PlatformError> {
    if request.timeout_ms > crate::ocr::MAX_TEXT_WAIT_MS {
        return Err(PlatformError::InvalidArgument {
            argument: "timeout_ms".to_owned(),
            reason: format!("must be at most {}", crate::ocr::MAX_TEXT_WAIT_MS),
        });
    }
    let started = std::time::Instant::now();
    let deadline = started + std::time::Duration::from_millis(u64::from(request.timeout_ms));
    let mut attempts = 0_u32;
    loop {
        let last = pass()?;
        attempts = attempts.saturating_add(1);
        let visible = !last.matches.is_empty();
        let satisfied = match request.condition {
            crate::TextCondition::Appears => visible,
            crate::TextCondition::Disappears => !visible,
        };
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        // Never start a pass after the deadline: a recognition pass can take far longer
        // than the gap, so finish the wait on the last pass instead.
        if !satisfied && remaining <= TEXT_POLL_GAP {
            control.wait("wait_for_text", remaining)?;
        }
        if satisfied || remaining <= TEXT_POLL_GAP {
            return Ok(WaitForTextResult {
                condition: request.condition,
                satisfied,
                timed_out: !satisfied,
                elapsed_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
                attempts,
                last,
            });
        }
        control.wait("wait_for_text", TEXT_POLL_GAP)?;
    }
}

/// Performs local OCR and semantic text interaction.
pub trait OcrBackend {
    fn read_text_in_region_controlled(
        &self,
        request: &OcrRegionRequest,
        control: &MutationControl,
    ) -> Result<OcrResult, PlatformError> {
        control.check("read_text_in_region")?;
        let result = self.read_text_in_region(request)?;
        control.check("read_text_in_region")?;
        Ok(result)
    }

    fn read_text_in_region(&self, _request: &OcrRegionRequest) -> Result<OcrResult, PlatformError> {
        Err(PlatformError::unsupported(
            "read_text_in_region",
            "the active platform backend has no OCR implementation",
        ))
    }

    fn find_text_on_screen_controlled(
        &self,
        request: &FindTextRequest,
        control: &MutationControl,
    ) -> Result<FindTextResult, PlatformError> {
        control.check("find_text_on_screen")?;
        let result = self.find_text_on_screen(request)?;
        control.check("find_text_on_screen")?;
        Ok(result)
    }

    /// Repeats discovery until a match appears or disappears, or the timeout elapses. Each pass is
    /// a full recognition; the final pass is returned so callers act on current text.
    fn wait_for_text_controlled(
        &self,
        request: &WaitForTextRequest,
        control: &MutationControl,
    ) -> Result<WaitForTextResult, PlatformError> {
        wait_for_text_with(request, control, || {
            self.find_text_on_screen_controlled(&request.find, control)
        })
    }

    fn find_text_on_screen(
        &self,
        _request: &FindTextRequest,
    ) -> Result<FindTextResult, PlatformError> {
        Err(PlatformError::unsupported(
            "find_text_on_screen",
            "the active platform backend has no OCR implementation",
        ))
    }

    fn click_text_controlled(
        &self,
        _request: &ClickTextRequest,
        _control: &MutationControl,
    ) -> Result<ClickTextResult, PlatformError> {
        Err(PlatformError::unsupported(
            "click_text",
            "the active platform backend has no OCR interaction implementation",
        ))
    }
}

/// Controls the system pointer.
pub trait PointerBackend {
    fn move_mouse_controlled(
        &self,
        _request: &MouseMoveRequest,
        _control: &MutationControl,
    ) -> Result<PointerActionResult, PlatformError> {
        Err(PlatformError::unsupported(
            "move_mouse",
            "the active platform backend has no pointer-movement implementation",
        ))
    }

    fn click_mouse_controlled(
        &self,
        _request: &MouseClickRequest,
        _control: &MutationControl,
    ) -> Result<PointerActionResult, PlatformError> {
        Err(PlatformError::unsupported(
            "click_mouse",
            "the active platform backend has no pointer-click implementation",
        ))
    }

    fn drag_mouse_controlled(
        &self,
        _request: &MouseDragRequest,
        _control: &MutationControl,
    ) -> Result<PointerActionResult, PlatformError> {
        Err(PlatformError::unsupported(
            "drag_mouse",
            "the active platform backend has no pointer-drag implementation",
        ))
    }

    fn scroll_mouse_controlled(
        &self,
        _request: &MouseScrollRequest,
        _control: &MutationControl,
    ) -> Result<PointerActionResult, PlatformError> {
        Err(PlatformError::unsupported(
            "scroll_mouse",
            "the active platform backend has no pointer-scroll implementation",
        ))
    }
}

/// Enumerates, observes, and focuses windows and virtual desktops.
pub trait WindowBackend {
    fn list_windows(&self) -> Result<WindowList, PlatformError> {
        Err(PlatformError::unsupported(
            "list_windows",
            "the active platform backend has no window-enumeration implementation",
        ))
    }

    fn list_virtual_desktops(&self) -> Result<VirtualDesktopList, PlatformError> {
        Err(PlatformError::unsupported(
            "list_virtual_desktops",
            "the active platform backend has no virtual-desktop discovery implementation",
        ))
    }

    fn switch_virtual_desktop_controlled(
        &self,
        _request: &VirtualDesktopSwitchRequest,
        _control: &MutationControl,
    ) -> Result<VirtualDesktopSwitchResult, PlatformError> {
        Err(PlatformError::unsupported(
            "switch_virtual_desktop",
            "the active platform backend has no virtual-desktop switching implementation",
        ))
    }

    fn focus_window_controlled(
        &self,
        _request: &FocusWindowRequest,
        _control: &MutationControl,
    ) -> Result<WindowFocusResult, PlatformError> {
        Err(PlatformError::unsupported(
            "focus_window",
            "the active platform backend has no window-focus implementation",
        ))
    }

    fn capture_window(
        &self,
        _request: &CaptureWindowRequest,
    ) -> Result<WindowScreenshot, PlatformError> {
        Err(PlatformError::unsupported(
            "capture_window",
            "the active platform backend has no window-capture implementation",
        ))
    }

    /// The popups `capture_window` with `include_popups` would show for the window now, so an
    /// image point in a popup can be refused once that popup is gone.
    fn window_popups(&self, _window_id: &str) -> Result<Vec<PopupWindow>, PlatformError> {
        Err(PlatformError::unsupported(
            "capture_window",
            "the active platform backend has no window-popup discovery implementation",
        ))
    }

    fn wait_for_window_controlled(
        &self,
        request: &WaitForWindowRequest,
        control: &MutationControl,
    ) -> Result<WindowWaitResult, PlatformError> {
        control.check("wait_for_window")?;
        let result = self.wait_for_window(request)?;
        control.check("wait_for_window")?;
        Ok(result)
    }

    fn wait_for_window(
        &self,
        _request: &WaitForWindowRequest,
    ) -> Result<WindowWaitResult, PlatformError> {
        Err(PlatformError::unsupported(
            "wait_for_window",
            "the active platform backend has no window-wait implementation",
        ))
    }
}

/// Sends keyboard shortcuts and Unicode text.
pub trait KeyboardBackend {
    fn press_keys_controlled(
        &self,
        _request: &KeyChordRequest,
        _control: &MutationControl,
    ) -> Result<KeyboardActionResult, PlatformError> {
        Err(PlatformError::unsupported(
            "press_keys",
            "the active platform backend has no keyboard implementation",
        ))
    }

    fn type_text_controlled(
        &self,
        _request: &TextInputRequest,
        _control: &MutationControl,
    ) -> Result<KeyboardActionResult, PlatformError> {
        Err(PlatformError::unsupported(
            "type_text",
            "the active platform backend has no text-input implementation",
        ))
    }
}

/// Reads the accessibility tree of one window, and performs semantic actions on its elements.
/// A query changes nothing on the desktop and claims no control session; an action is a mutation
/// and runs inside one.
pub trait AccessibilityBackend {
    fn find_elements_controlled(
        &self,
        _request: &FindElementsRequest,
        _control: &MutationControl,
    ) -> Result<FindElementsResult, PlatformError> {
        Err(PlatformError::unsupported(
            "find_elements",
            "the active platform backend has no accessibility-tree implementation",
        ))
    }

    fn act_on_element_controlled(
        &self,
        _request: &ElementActionRequest,
        _control: &MutationControl,
    ) -> Result<ElementActionResult, PlatformError> {
        Err(PlatformError::unsupported(
            "act_on_element",
            "the active platform backend has no semantic-action implementation",
        ))
    }

    /// Checks, without asking the provider, that the element reference is known, unexpired and
    /// issued for the session's target in the same window and process instance.
    fn check_element_ref_controlled(
        &self,
        _request: &LocateElementRequest,
        _control: &MutationControl,
    ) -> Result<(), PlatformError> {
        Err(PlatformError::unsupported(
            "element_ref",
            "the active platform backend has no accessibility-tree implementation",
        ))
    }

    /// Finds the element again and returns its current rectangle, whose centre lies on a
    /// display. A read: it sends no input.
    fn locate_element_controlled(
        &self,
        _request: &LocateElementRequest,
        _control: &MutationControl,
    ) -> Result<ElementBounds, PlatformError> {
        Err(PlatformError::unsupported(
            "element_ref",
            "the active platform backend has no accessibility-tree implementation",
        ))
    }
}

/// Complete backend contract consumed by the MCP adapter.
pub trait PlatformBackend:
    BackendMetadata
    + DisplayBackend
    + OcrBackend
    + PointerBackend
    + WindowBackend
    + KeyboardBackend
    + AccessibilityBackend
{
}

impl<T> PlatformBackend for T where
    T: BackendMetadata
        + DisplayBackend
        + OcrBackend
        + PointerBackend
        + WindowBackend
        + KeyboardBackend
        + AccessibilityBackend
{
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Reports the query as visible on passes `visible_from..visible_until`.
    struct ScriptedText {
        passes: std::sync::atomic::AtomicU32,
        visible: std::ops::Range<u32>,
    }

    impl OcrBackend for ScriptedText {
        fn find_text_on_screen_controlled(
            &self,
            request: &crate::FindTextRequest,
            _: &MutationControl,
        ) -> Result<crate::FindTextResult, PlatformError> {
            let pass = self
                .passes
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let bounds = crate::DisplayBounds {
                left: 0,
                top: 0,
                width: 10,
                height: 10,
            };
            let matches = if self.visible.contains(&pass) {
                vec![crate::TextMatch {
                    text: request.query.clone(),
                    x: 1,
                    y: 2,
                    width: 3,
                    height: 4,
                }]
            } else {
                Vec::new()
            };
            Ok(crate::FindTextResult {
                target_ref: None,
                query: request.query.clone(),
                display: crate::DisplayInfo {
                    id: "fixture".into(),
                    name: "fixture".into(),
                    bounds,
                    is_primary: true,
                },
                source_bounds: bounds,
                language: "en-US".into(),
                details: crate::OcrMatchDetails {
                    candidates: matches.clone(),
                    candidate_count: matches.len(),
                    candidates_truncated: false,
                    text_truncated: false,
                    match_tier: None,
                    recovery: String::new(),
                },
                matches,
            })
        }
    }

    fn wait_request(condition: crate::TextCondition, timeout_ms: u32) -> crate::WaitForTextRequest {
        crate::WaitForTextRequest {
            find: crate::FindTextRequest {
                region: OcrRegionRequest {
                    display_id: "fixture".into(),
                    x: 0,
                    y: 0,
                    width: 10,
                    height: 10,
                    language: None,
                },
                query: "Saved".into(),
                case_sensitive: false,
                max_results: 20,
                match_mode: crate::TextMatchMode::default(),
                ocr_confusions: false,
            },
            condition,
            timeout_ms,
        }
    }

    #[test]
    fn text_waits_repeat_recognition_until_the_condition_holds() {
        let control = MutationControl::default();
        let appearing = ScriptedText {
            passes: 0.into(),
            visible: 2..u32::MAX,
        };
        let result = appearing
            .wait_for_text_controlled(
                &wait_request(crate::TextCondition::Appears, 5_000),
                &control,
            )
            .unwrap();
        assert!(result.satisfied && !result.timed_out);
        assert_eq!(result.attempts, 3);
        assert_eq!(result.last.matches.len(), 1);

        let disappearing = ScriptedText {
            passes: 0.into(),
            visible: 0..2,
        };
        let result = disappearing
            .wait_for_text_controlled(
                &wait_request(crate::TextCondition::Disappears, 5_000),
                &control,
            )
            .unwrap();
        assert!(result.satisfied);
        assert_eq!(result.attempts, 3);
        assert!(result.last.matches.is_empty());
    }

    #[test]
    fn text_waits_time_out_with_the_final_pass_and_reject_long_timeouts() {
        let control = MutationControl::default();
        let never = ScriptedText {
            passes: 0.into(),
            visible: 0..0,
        };
        let result = never
            .wait_for_text_controlled(&wait_request(crate::TextCondition::Appears, 0), &control)
            .unwrap();
        assert!(!result.satisfied && result.timed_out);
        assert_eq!(result.attempts, 1);
        assert!(matches!(
            never.wait_for_text_controlled(
                &wait_request(
                    crate::TextCondition::Appears,
                    crate::ocr::MAX_TEXT_WAIT_MS + 1
                ),
                &control,
            ),
            Err(PlatformError::InvalidArgument { .. })
        ));
        control.cancel();
        assert!(
            never
                .wait_for_text_controlled(
                    &wait_request(crate::TextCondition::Appears, 5_000),
                    &control
                )
                .is_err()
        );
    }
}
