//! The published tool contract: output schemas that accept every real error, annotations,
//! aliases, defaults and the recovery rules an agent relies on.

use super::output_schema_tests::ObservationBackend;
use super::session_error_tests::{call, harness_with_backend};
use super::*;
use controlfreak_core::{
    BackendMetadata, DisplayBackend, DisplayBounds, DisplayInfo, DisplayLayout, DisplayScreenshot,
    KeyboardBackend, MouseButton, MutationProgress, ObservationMode, ObservationOptions,
    OcrBackend, PointerBackend, WindowBackend, WindowBounds, WindowInfo,
};

fn bounds(left: i32, width: u32) -> DisplayBounds {
    DisplayBounds {
        left,
        top: 0,
        width,
        height: 600,
    }
}

fn display(id: &str, is_primary: bool, left: i32) -> DisplayInfo {
    DisplayInfo {
        id: id.into(),
        name: id.into(),
        bounds: bounds(left, 800),
        is_primary,
    }
}

fn window(id: &str) -> WindowInfo {
    WindowInfo {
        id: id.into(),
        title: id.into(),
        class_name: "fixture".into(),
        process_id: 7,
        bounds: WindowBounds {
            left: 0,
            top: 0,
            width: 400,
            height: 300,
        },
        display_id: "main".into(),
        is_foreground: id == "target-00000000-0000-0000-0000-000000000001",
        is_minimized: false,
        owner: None,
    }
}

#[derive(Default)]
struct Recorded {
    captures: Vec<CaptureDisplayRequest>,
    regions: Vec<CaptureRegionRequest>,
    visual_waits: Vec<WaitForVisualChangeRequest>,
    clicks: Vec<MouseClickRequest>,
    key_chords: Vec<KeyChordRequest>,
    focused: Vec<FocusWindowRequest>,
    validated: Vec<String>,
    switches: usize,
}

/// Two displays, the primary one listed second, and a display layout and window list the test
/// can change.
struct ContractBackend {
    recorded: Mutex<Recorded>,
    displays: Mutex<Vec<DisplayInfo>>,
    windows: Mutex<Vec<WindowInfo>>,
    click_error: Mutex<Option<PlatformError>>,
    /// Truncates `list_windows` like the real backend's cap, without hiding windows from
    /// `wait_for_window`.
    list_cap: Mutex<Option<usize>>,
    dpi_awareness: Mutex<Option<controlfreak_core::DpiAwarenessStatus>>,
}

impl ContractBackend {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            recorded: Mutex::default(),
            windows: Mutex::new(vec![
                window("target-00000000-0000-0000-0000-000000000001"),
                window("target-00000000-0000-0000-0000-000000000002"),
            ]),
            displays: Mutex::new(displays()),
            click_error: Mutex::new(None),
            list_cap: Mutex::new(None),
            dpi_awareness: Mutex::new(None),
        })
    }

    fn recorded<T>(&self, read: impl FnOnce(&Recorded) -> T) -> T {
        read(&self.recorded.lock().unwrap())
    }

    /// A capture of the main display on the current layout.
    fn screenshot(&self, request_width: Option<u32>) -> DisplayScreenshot {
        DisplayScreenshot {
            display_layout: self.layout(),
            ..screenshot(request_width)
        }
    }

    fn layout(&self) -> DisplayLayout {
        DisplayLayout::from_displays(&self.displays.lock().unwrap())
    }

    #[allow(clippy::unused_self, clippy::unnecessary_wraps)] // mirrors the other fixture backends
    fn act<T>(&self, control: &MutationControl, value: T) -> Result<T, PlatformError> {
        control.dispatch_started();
        control.dispatch_accepted(2);
        control.input_complete();
        Ok(value)
    }
}

fn observation() -> ActionObservation {
    ActionObservation {
        foreground_window: None,
        screenshot: None,
        settle: None,
    }
}

/// The fixture's displays until a test moves one.
fn displays() -> Vec<DisplayInfo> {
    vec![display("second", false, -800), display("main", true, 0)]
}

fn screenshot(request_width: Option<u32>) -> DisplayScreenshot {
    let width = request_width.unwrap_or(800).min(800);
    DisplayScreenshot {
        target_ref: None,
        display: display("main", true, 0),
        source_bounds: bounds(0, 800),
        display_layout: DisplayLayout::from_displays(&displays()),
        png: vec![1, 2, 3],
        image_width: width,
        image_height: 600,
        cursor_marker: false,
    }
}

impl BackendMetadata for ContractBackend {
    fn validate_target_reference(&self, target: &str) -> Result<(), PlatformError> {
        self.recorded
            .lock()
            .unwrap()
            .validated
            .push(target.to_owned());
        if target.starts_with("target-") {
            Ok(())
        } else {
            Err(PlatformError::TargetInvalidated {
                reason: "unknown fixture target".into(),
            })
        }
    }
    fn identity(&self) -> controlfreak_core::BackendIdentity {
        controlfreak_core::BackendIdentity {
            platform: controlfreak_core::Platform::Windows,
            display_server: controlfreak_core::DisplayServer::Dwm,
            backend_id: "contract".into(),
        }
    }
    fn capabilities(&self) -> Vec<controlfreak_core::CapabilityDescriptor> {
        vec![]
    }
    fn permissions(&self) -> Vec<controlfreak_core::PermissionDescriptor> {
        vec![]
    }
    fn dpi_awareness(&self) -> Option<controlfreak_core::DpiAwarenessStatus> {
        self.dpi_awareness.lock().unwrap().clone()
    }
}

impl DisplayBackend for ContractBackend {
    fn observe_after_wait(
        &self,
        options: &ObservationOptions,
        control: &controlfreak_core::MutationControl,
    ) -> Result<ActionObservation, PlatformError> {
        control.check("run_actions")?;
        Ok(ActionObservation {
            screenshot: (options.mode == ObservationMode::Screenshot)
                .then(|| self.screenshot(options.max_width)),
            ..observation()
        })
    }
    fn list_displays(&self) -> Result<Vec<DisplayInfo>, PlatformError> {
        Ok(self.displays.lock().unwrap().clone())
    }
    fn capture_display(
        &self,
        request: &CaptureDisplayRequest,
    ) -> Result<DisplayScreenshot, PlatformError> {
        self.recorded.lock().unwrap().captures.push(request.clone());
        Ok(self.screenshot(request.max_width))
    }
    fn capture_region(
        &self,
        request: &CaptureRegionRequest,
    ) -> Result<DisplayScreenshot, PlatformError> {
        self.recorded.lock().unwrap().regions.push(request.clone());
        Ok(self.screenshot(request.max_width))
    }
    fn wait_for_visual_change(
        &self,
        request: &WaitForVisualChangeRequest,
    ) -> Result<controlfreak_core::VisualChangeResult, PlatformError> {
        self.recorded
            .lock()
            .unwrap()
            .visual_waits
            .push(request.clone());
        Ok(controlfreak_core::VisualChangeResult {
            changed_once: false,
            currently_changed: false,
            settled: false,
            difference: 0.0,
            elapsed_ms: 1,
            screenshot: self.screenshot(None),
        })
    }
}

impl OcrBackend for ContractBackend {
    fn read_text_in_region(
        &self,
        request: &OcrRegionRequest,
    ) -> Result<controlfreak_core::OcrResult, PlatformError> {
        if request.x == 98 {
            return Err(PlatformError::failed(
                controlfreak_core::FailureCause::Cancelled,
                "read_text_in_region",
                "synthetic interruption",
            ));
        }
        if request.x == 99 {
            return Err(PlatformError::Unavailable {
                reason: "synthetic OCR failure".into(),
            });
        }
        Ok(controlfreak_core::OcrResult {
            target_ref: None,
            display: display(&request.display_id, true, 0),
            source_bounds: DisplayBounds {
                left: 0,
                top: 0,
                width: request.width,
                height: request.height,
            },
            language: "en-US".into(),
            text: "Next row".into(),
            lines: Vec::new(),
        })
    }
}

impl PointerBackend for ContractBackend {
    fn scroll_mouse_controlled(
        &self,
        request: &MouseScrollRequest,
        control: &MutationControl,
    ) -> Result<PointerActionResult, PlatformError> {
        self.act(control, pointer(&request.display_id))
    }
    fn move_mouse_controlled(
        &self,
        request: &MouseMoveRequest,
        control: &MutationControl,
    ) -> Result<PointerActionResult, PlatformError> {
        self.act(control, pointer(&request.display_id))
    }
    fn click_mouse_controlled(
        &self,
        request: &MouseClickRequest,
        control: &MutationControl,
    ) -> Result<PointerActionResult, PlatformError> {
        self.recorded.lock().unwrap().clicks.push(request.clone());
        if let Some(error) = self.click_error.lock().unwrap().clone() {
            return Err(error);
        }
        self.act(control, pointer(&request.display_id))
    }
}

fn pointer(display_id: &str) -> PointerActionResult {
    PointerActionResult {
        position: controlfreak_core::MousePosition {
            display_id: display_id.into(),
            local_x: 1,
            local_y: 1,
            virtual_x: 1,
            virtual_y: 1,
        },
        observation: observation(),
    }
}

impl controlfreak_core::AccessibilityBackend for ContractBackend {}

impl KeyboardBackend for ContractBackend {
    fn press_keys_controlled(
        &self,
        request: &KeyChordRequest,
        control: &MutationControl,
    ) -> Result<KeyboardActionResult, PlatformError> {
        self.recorded
            .lock()
            .unwrap()
            .key_chords
            .push(request.clone());
        self.act(
            control,
            KeyboardActionResult {
                observation: observation(),
            },
        )
    }
}

impl WindowBackend for ContractBackend {
    fn list_windows(&self) -> Result<controlfreak_core::WindowList, PlatformError> {
        let mut windows = self.windows.lock().unwrap().clone();
        let cap = *self.list_cap.lock().unwrap();
        let truncated = cap.is_some_and(|cap| windows.len() > cap);
        if let Some(cap) = cap {
            windows.truncate(cap);
        }
        Ok(controlfreak_core::WindowList { windows, truncated })
    }
    fn wait_for_window(
        &self,
        request: &controlfreak_core::WaitForWindowRequest,
    ) -> Result<controlfreak_core::WindowWaitResult, PlatformError> {
        let window = self
            .windows
            .lock()
            .unwrap()
            .iter()
            .find(|window| request.window_id.as_ref().is_none_or(|id| *id == window.id))
            .cloned();
        Ok(window.map_or_else(
            || controlfreak_core::WindowWaitResult::timed_out(0),
            |window| controlfreak_core::WindowWaitResult::from_matches(vec![window], 1, 0).unwrap(),
        ))
    }
    fn capture_window(
        &self,
        request: &CaptureWindowRequest,
    ) -> Result<controlfreak_core::WindowScreenshot, PlatformError> {
        let window = self
            .windows
            .lock()
            .unwrap()
            .iter()
            .find(|window| window.id == request.window_id)
            .cloned()
            .ok_or_else(|| PlatformError::TargetInvalidated {
                reason: "unknown window".into(),
            })?;
        Ok(controlfreak_core::WindowScreenshot {
            source_bounds: window.bounds,
            display_layout: self.layout(),
            window,
            png: vec![1, 2, 3],
            image_width: request.max_width.map_or(400, |width| width.min(400)),
            image_height: 300,
            cursor_marker: false,
            capture_method: "windows_print_window",
            included_windows: None,
        })
    }
    fn focus_window_controlled(
        &self,
        request: &FocusWindowRequest,
        control: &MutationControl,
    ) -> Result<WindowFocusResult, PlatformError> {
        self.recorded.lock().unwrap().focused.push(request.clone());
        self.act(
            control,
            WindowFocusResult {
                window: window(&request.window_id),
                observation: observation(),
                attempts: 1,
                elapsed_ms: 0,
            },
        )
    }
    fn switch_virtual_desktop_controlled(
        &self,
        request: &VirtualDesktopSwitchRequest,
        control: &MutationControl,
    ) -> Result<VirtualDesktopSwitchResult, PlatformError> {
        self.recorded.lock().unwrap().switches += 1;
        self.act(
            control,
            // A known desktop, then none, and nothing confirmed that the start desktop was left.
            VirtualDesktopSwitchResult {
                direction: request.direction,
                requested_steps: request.steps,
                changed: true,
                before_id: Some("desktop-a".to_owned()),
                after_id: None,
                transition: controlfreak_core::VirtualDesktopTransition::Unknown,
                observation: observation(),
            },
        )
    }
}

async fn harness(backend: Arc<dyn PlatformBackend>) -> super::session_error_tests::Harness {
    harness_with_backend(backend, Arc::new(AtomicBool::new(false))).await
}

fn tool_named(name: &str) -> Tool {
    tools().into_iter().find(|tool| tool.name == name).unwrap()
}

fn validator_for(name: &str) -> jsonschema::Validator {
    let schema = Value::Object((*tool_named(name).output_schema.unwrap()).clone());
    jsonschema::validator_for(&schema).unwrap()
}

fn structured(result: &CallToolResult) -> Value {
    result.structured_content.clone().expect("structured")
}

fn all_platform_errors() -> Vec<PlatformError> {
    let details = controlfreak_core::OcrMatchDetails {
        candidates: vec![],
        candidate_count: 0,
        candidates_truncated: false,
        text_truncated: false,
        match_tier: None,
        recovery: "narrow the region".into(),
    };
    vec![
        PlatformError::TargetInvalidated {
            reason: "moved".into(),
        },
        PlatformError::ActivationFailed {
            reason: "foreground_activation_failed".into(),
            attempts: 3,
            elapsed_ms: 400,
        },
        PlatformError::OcrNoMatch {
            details: details.clone(),
        },
        PlatformError::OcrAmbiguousMatch { details },
        PlatformError::Unsupported {
            operation: "x".into(),
            reason: "y".into(),
        },
        PlatformError::PermissionDenied {
            permission: "p".into(),
        },
        PlatformError::HigherIntegrityTarget {
            operation: "x".into(),
            process_id: 1,
            server_integrity: controlfreak_core::IntegrityLevel::Medium,
            target_integrity: controlfreak_core::IntegrityLevel::High,
        },
        PlatformError::TargetIntegrityUnavailable {
            operation: "x".into(),
            reason: "y".into(),
        },
        PlatformError::InvalidArgument {
            argument: "a".into(),
            reason: "b".into(),
        },
        PlatformError::OperationFailed {
            operation: "x".into(),
            reason: "the pointer moved after target validation".into(),
        },
        PlatformError::failed(controlfreak_core::FailureCause::KeyHeld, "x", "held"),
        PlatformError::refused(controlfreak_core::RefusalCause::NotForeground, "x"),
        PlatformError::refused(controlfreak_core::RefusalCause::OwnIndicator, "x"),
        PlatformError::Unavailable { reason: "r".into() },
    ]
}

fn progress_variants() -> Vec<MutationProgress> {
    let untouched = MutationControl::default();
    let started = MutationControl::default();
    started.dispatch_started();
    let partial = MutationControl::default();
    partial.dispatch_started();
    partial.dispatch_accepted(1);
    partial.steps_incomplete();
    let sent = MutationControl::default();
    sent.dispatch_started();
    sent.dispatch_accepted(2);
    sent.input_complete();
    [untouched, started, partial, sent]
        .iter()
        .map(MutationControl::progress)
        .collect()
}

/// F-12: a client that validates `structuredContent` against `outputSchema` must accept the
/// error results the server really returns, for every tool.
#[test]
fn every_error_the_server_builds_validates_against_every_tool_schema() {
    let session_errors = || {
        let stop = controlfreak_core::StopController::default();
        vec![
            SessionError::DesktopInUse { retry_after_ms: 25 },
            SessionError::ArbitrationUnavailable { reason: "r".into() },
            SessionError::ShuttingDown,
            SessionError::StillClosing,
            SessionError::stopped(&stop),
            SessionError::Environment("locked".into()),
            SessionError::Indicator("dead".into()),
            SessionError::Worker("join".into()),
        ]
    };
    let indicator = SafetyIndicator::dormant();
    let mut checked = 0;
    for tool in tools() {
        let validator = validator_for(&tool.name);
        let full = output_schema_tests::full_validator(&tool.name);
        let mutating = is_mutating_tool(&tool.name);
        let mut results: Vec<CallToolResult> = Vec::new();
        for error in all_platform_errors() {
            results.push(tool_error(&error));
        }
        for error in session_errors() {
            results.push(error.into_tool_result(&indicator));
        }
        results.push(tool_execution_error(&ErrorData::invalid_params(
            "bad",
            Some(json!({"reason": "x"})),
        )));
        results.push(tool_execution_error(&ErrorData::internal_error(
            "boom", None,
        )));
        for result in results {
            let responses = if mutating {
                progress_variants()
                    .into_iter()
                    .map(|progress| results::with_progress(result.clone().into(), progress))
                    .collect()
            } else {
                vec![CallToolResponse::from(result)]
            };
            for response in responses {
                let CallToolResponse::Complete(result) = response else {
                    panic!("complete result expected");
                };
                let content = structured(&result);
                assert!(
                    validator.is_valid(&content),
                    "{} error does not match its outputSchema: {content}\n{:?}",
                    tool.name,
                    validator.iter_errors(&content).collect::<Vec<_>>()
                );
                assert!(
                    full.is_valid(&content),
                    "{} error does not match the full contract: {content}",
                    tool.name
                );
                // Every refused or interrupted input action keeps the safety guidance.
                if mutating {
                    assert_eq!(content["retry_action"], false, "{}", tool.name);
                }
                assert!(content.get("effect_verification").is_none());
                checked += 1;
            }
        }
    }
    assert!(checked > 29 * 15, "{checked}");
}

/// The same check over the real transport, so the wire form and the schema agree.
#[tokio::test]
async fn real_error_results_over_the_transport_validate_for_all_tools() {
    let mut harness = harness(ContractBackend::new()).await;
    for tool in tools() {
        let result = call(&mut harness, &tool.name, json!({"unknown_option": true})).await;
        assert_eq!(result["isError"], true, "{}: {result}", tool.name);
        let content = &result["structuredContent"];
        assert_eq!(
            content["error"]["code"], "invalid_arguments",
            "{}",
            tool.name
        );
        assert_eq!(content["error"]["retryable"], false, "{}", tool.name);
        let validator = validator_for(&tool.name);
        assert!(
            validator.is_valid(content),
            "{} error does not validate: {content}",
            tool.name
        );
        if is_mutating_tool(&tool.name) {
            assert_eq!(content["status"], "not_started", "{}", tool.name);
        }
    }
    harness.finish().await;
}

/// F-11: every error says whether repeating can help, and the shared wire code has a reason.
#[tokio::test]
async fn platform_failures_carry_retryable_and_a_stable_reason() {
    let backend = ContractBackend::new();
    *backend.click_error.lock().unwrap() = Some(PlatformError::failed(
        controlfreak_core::FailureCause::PointerMoved,
        "click_mouse",
        "the pointer moved after target validation; observe again",
    ));
    let mut harness = harness(backend).await;
    let result = call(
        &mut harness,
        CLICK_MOUSE,
        json!({"target_ref": "target-00000000-0000-0000-0000-000000000001", "x": 1, "y": 1}),
    )
    .await;
    let error = &result["structuredContent"]["error"];
    assert_eq!(error["code"], "platform_operation_failed", "{result}");
    assert_eq!(error["reason"], "pointer_moved");
    assert_eq!(error["retryable"], true);
    // retry_action still tells the agent not to replay the action automatically.
    assert_eq!(result["structuredContent"]["retry_action"], false);
    let unsupported = call(
        &mut harness,
        FIND_TEXT_ON_SCREEN,
        json!({"x":0,"y":0,"width":5,"height":5,"query":"a"}),
    )
    .await;
    let error = &unsupported["structuredContent"]["error"];
    assert_eq!(error["code"], "unsupported_platform_operation");
    assert_eq!(error["retryable"], false);
    assert!(error.get("reason").is_none());
    harness.finish().await;
}

/// A pointer Windows left off the requested point fails the same way on a repeat.
#[tokio::test]
async fn a_pointer_not_placed_is_reported_and_not_retryable() {
    let backend = ContractBackend::new();
    *backend.click_error.lock().unwrap() = Some(PlatformError::failed(
        controlfreak_core::FailureCause::PointerNotPlaced,
        "click_mouse",
        "Windows left the pointer at (439, 222) instead of the requested (580, 222)",
    ));
    let mut harness = harness(backend).await;
    let result = call(
        &mut harness,
        CLICK_MOUSE,
        json!({"target_ref": "target-00000000-0000-0000-0000-000000000001", "x": 1, "y": 1}),
    )
    .await;
    let error = &result["structuredContent"]["error"];
    assert_eq!(error["code"], "platform_operation_failed", "{result}");
    assert_eq!(error["reason"], "pointer_not_placed");
    assert_eq!(error["retryable"], false);
    assert_eq!(result["structuredContent"]["retry_action"], false);
    harness.finish().await;
}

/// A server Windows does not let run per-monitor DPI aware names the cause on every refused
/// action and in `get_server_status`, instead of failing clicks with `pointer_not_placed`.
#[tokio::test]
async fn a_server_without_per_monitor_dpi_awareness_says_so() {
    let backend = ContractBackend::new();
    let reason = "Windows runs ControlFreak with DPI awareness 'system_aware', not per-monitor";
    *backend.dpi_awareness.lock().unwrap() = Some(controlfreak_core::DpiAwarenessStatus {
        awareness: controlfreak_core::DpiAwareness::SystemAware,
        reason: Some(reason.to_owned()),
    });
    *backend.click_error.lock().unwrap() = Some(PlatformError::failed(
        controlfreak_core::FailureCause::DpiAwarenessUnsupported,
        "SetProcessDpiAwarenessContext",
        reason,
    ));
    let mut harness = harness(backend.clone()).await;
    let result = call(
        &mut harness,
        CLICK_MOUSE,
        json!({"target_ref": "target-00000000-0000-0000-0000-000000000001", "x": 1, "y": 1}),
    )
    .await;
    let error = &result["structuredContent"]["error"];
    assert_eq!(error["code"], "platform_operation_failed", "{result}");
    assert_eq!(error["reason"], "dpi_awareness_unsupported");
    assert_eq!(error["retryable"], false);
    assert!(
        error["message"].as_str().unwrap().contains("system_aware"),
        "{result}"
    );

    let status = call(&mut harness, GET_SERVER_STATUS, json!({})).await;
    let status = &status["structuredContent"];
    assert_eq!(status["status"], "degraded", "{status}");
    assert_eq!(status["dpi_awareness"]["awareness"], "system_aware");
    assert_eq!(status["dpi_awareness"]["reason"], reason);

    *backend.dpi_awareness.lock().unwrap() = Some(controlfreak_core::DpiAwarenessStatus {
        awareness: controlfreak_core::DpiAwareness::PerMonitorV2,
        reason: None,
    });
    let status = call(&mut harness, GET_SERVER_STATUS, json!({})).await;
    let status = &status["structuredContent"];
    assert_eq!(status["status"], "ready", "{status}");
    assert_eq!(
        status["dpi_awareness"],
        json!({"awareness": "per_monitor_v2", "reason": null})
    );
    harness.finish().await;
}

/// F-03, F-08: titles, honest annotations, and the emergency stop at the end.
#[test]
fn every_tool_has_a_title_and_honest_annotations() {
    let all = tools();
    assert_eq!(all.len(), 29);
    assert_eq!(all.last().unwrap().name, STOP_DESKTOP_WORK);
    for tool in &all {
        let title = tool.title.as_deref().unwrap_or_default();
        assert!(!title.is_empty(), "{} needs a title", tool.name);
        let annotations = tool.annotations.as_ref().expect("annotations");
        assert_eq!(annotations.title.as_deref(), Some(title), "{}", tool.name);
        for hint in [
            annotations.read_only_hint,
            annotations.destructive_hint,
            annotations.idempotent_hint,
            annotations.open_world_hint,
        ] {
            assert!(hint.is_some(), "{} states every hint", tool.name);
        }
        if is_mutating_tool(&tool.name) {
            assert_eq!(annotations.read_only_hint, Some(false), "{}", tool.name);
            assert_eq!(annotations.destructive_hint, Some(true), "{}", tool.name);
            assert_eq!(annotations.open_world_hint, Some(true), "{}", tool.name);
        } else if annotations.read_only_hint == Some(true) {
            assert_eq!(annotations.destructive_hint, Some(false), "{}", tool.name);
        }
    }
    let stop = all.last().unwrap();
    assert_eq!(
        stop.annotations.as_ref().unwrap().destructive_hint,
        Some(true)
    );
    let description = stop.description.as_deref().unwrap();
    let first_sentence = description.split('.').next().unwrap();
    assert!(
        first_sentence.contains("end_control_session"),
        "the first sentence must point to the normal way to finish: {description}"
    );
    assert!(description.contains("permanently") || description.contains("closes input"));
}

/// F-54: the published tool list is the catalog, in its order, and every name is unique.
#[test]
fn routes_and_published_tools_agree() {
    let published: Vec<String> = tools().iter().map(|tool| tool.name.to_string()).collect();
    let cataloged: Vec<String> = catalog::CATALOG
        .iter()
        .map(|spec| spec.name.to_owned())
        .collect();
    assert_eq!(published, cataloged);
    let mut unique = cataloged.clone();
    unique.sort();
    unique.dedup();
    assert_eq!(unique.len(), cataloged.len(), "duplicate tool names");
    assert!(catalog::spec("not_a_tool").is_none());
    assert!(!is_mutating_tool(CAPTURE_DISPLAY));
    assert!(is_mutating_tool(CLICK_TEXT));
}

/// Every window-targeted input tool documents owned-dialog addressing consistently so models do
/// not restart the session for a cross-process dialog that the approved window owns.
#[test]
fn input_schemas_document_owned_dialog_addressing() {
    let end = tool_named(END_CONTROL_SESSION);
    let end_desc = end.description.as_deref().unwrap();
    assert!(
        end_desc.contains("dialog the approved window owns"),
        "{end_desc}"
    );
    let press = tool_named(PRESS_KEYS);
    let press_desc = press.description.as_deref().unwrap();
    assert!(press_desc.contains("dialog it owns"), "{press_desc}");
    assert!(
        !press_desc.contains("another process took the foreground"),
        "{press_desc}"
    );
    for name in [
        CLICK_TEXT,
        MOVE_MOUSE,
        CLICK_MOUSE,
        DRAG_MOUSE,
        SCROLL_MOUSE,
        PRESS_KEYS,
        TYPE_TEXT,
        ACT_ON_ELEMENT,
        RUN_ACTIONS,
    ] {
        let tool = tool_named(name);
        let target_desc = tool.input_schema["properties"]["target_ref"]["description"]
            .as_str()
            .unwrap();
        assert!(
            target_desc.contains("dialog it owns"),
            "{name} target_ref description: {target_desc}"
        );
    }
    for name in [BEGIN_CONTROL_SESSION, SWITCH_VIRTUAL_DESKTOP] {
        let tool = tool_named(name);
        let target_desc = tool.input_schema["properties"]["target_ref"]["description"]
            .as_str()
            .unwrap();
        assert!(
            target_desc.starts_with("Approved window,"),
            "{name} target_ref description: {target_desc}"
        );
    }
}

/// #5: `click_text` names its matching option `match_mode`, like the discovery tools, and keeps
/// `exact_match` as an alias that may repeat it but not contradict it. `tolerant` is refused.
#[test]
fn click_text_and_discovery_share_match_mode() {
    let click = &tool_named(CLICK_TEXT).input_schema["properties"];
    for name in [FIND_TEXT_ON_SCREEN, WAIT_FOR_TEXT] {
        let find = &tool_named(name).input_schema["properties"]["match_mode"]["enum"];
        for mode in click["match_mode"]["enum"].as_array().unwrap() {
            assert!(find.as_array().unwrap().contains(mode), "{name}: {mode}");
        }
    }
    assert_eq!(click["match_mode"]["enum"], json!(["exact", "substring"]));
    assert_eq!(click["match_mode"]["default"], "exact");
    assert!(click["exact_match"].get("default").is_none());

    let parse = |extra: Value| {
        let mut arguments = json!({
            "target_ref": "target-00000000-0000-0000-0000-000000000001",
            "x": 0, "y": 0, "width": 10, "height": 10, "query": "Save"
        });
        arguments
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        let Value::Object(arguments) = arguments else {
            unreachable!()
        };
        parse_arguments::<ClickTextInput>(Some(arguments))
            .unwrap()
            .exact_match()
    };
    for (extra, exact) in [
        (json!({}), true),
        (json!({"match_mode": "exact"}), true),
        (json!({"match_mode": "substring"}), false),
        (json!({"exact_match": false}), false),
        (json!({"exact_match": true}), true),
        (
            json!({"match_mode": "substring", "exact_match": false}),
            false,
        ),
        (json!({"match_mode": "exact", "exact_match": true}), true),
    ] {
        assert_eq!(parse(extra.clone()).unwrap(), exact, "{extra}");
    }
    for (extra, argument) in [
        (json!({"match_mode": "tolerant"}), "match_mode"),
        (
            json!({"match_mode": "tolerant", "exact_match": false}),
            "match_mode",
        ),
        (
            json!({"match_mode": "exact", "exact_match": false}),
            "exact_match",
        ),
        (
            json!({"match_mode": "substring", "exact_match": true}),
            "exact_match",
        ),
    ] {
        let error = parse(extra.clone()).unwrap_err();
        assert!(
            matches!(&error, PlatformError::InvalidArgument { argument: named, .. } if named == argument),
            "{extra}: {error:?}"
        );
    }
}

/// F-04: `target_ref` is an alias of `window_id`, and disagreement is refused.
#[tokio::test]
async fn target_ref_is_an_alias_of_window_id() {
    for name in [FOCUS_WINDOW, CAPTURE_WINDOW, WAIT_FOR_WINDOW] {
        let schema = &tool_named(name).input_schema;
        assert!(schema["properties"]["window_id"].is_object(), "{name}");
        assert!(schema["properties"]["target_ref"].is_object(), "{name}");
        assert_eq!(schema["required"], json!([]), "{name}");
    }
    let backend = ContractBackend::new();
    let mut harness = harness(backend.clone()).await;
    // Begin a session on the window so focus_window may act on it.
    let begun = call(
        &mut harness,
        BEGIN_CONTROL_SESSION,
        json!({"target_ref": "target-00000000-0000-0000-0000-000000000001"}),
    )
    .await;
    assert_ne!(begun["isError"], true, "{begun}");
    let by_alias = call(
        &mut harness,
        FOCUS_WINDOW,
        json!({"target_ref": "target-00000000-0000-0000-0000-000000000001"}),
    )
    .await;
    assert_ne!(by_alias["isError"], true, "{by_alias}");
    assert_eq!(
        backend.recorded(|r| r.focused[0].window_id.clone()),
        "target-00000000-0000-0000-0000-000000000001"
    );
    let both = call(
        &mut harness,
        FOCUS_WINDOW,
        json!({"window_id": "target-00000000-0000-0000-0000-000000000001", "target_ref": "target-00000000-0000-0000-0000-000000000001"}),
    )
    .await;
    assert_ne!(both["isError"], true, "{both}");
    for arguments in [
        json!({"window_id": "target-00000000-0000-0000-0000-000000000001", "target_ref": "target-00000000-0000-0000-0000-000000000002"}),
        json!({}),
    ] {
        let refused = call(&mut harness, FOCUS_WINDOW, arguments).await;
        assert_eq!(refused["isError"], true, "{refused}");
        assert_eq!(
            refused["structuredContent"]["error"]["code"],
            "invalid_argument"
        );
        assert_eq!(refused["structuredContent"]["status"], "not_started");
    }
    let capture = call(
        &mut harness,
        CAPTURE_WINDOW,
        json!({"target_ref": "target-00000000-0000-0000-0000-000000000002"}),
    )
    .await;
    assert_ne!(capture["isError"], true, "{capture}");
    assert_eq!(
        capture["structuredContent"]["window"]["id"],
        "target-00000000-0000-0000-0000-000000000002"
    );
    let clash = call(
        &mut harness,
        CAPTURE_WINDOW,
        json!({"window_id": "target-00000000-0000-0000-0000-000000000001", "target_ref": "target-00000000-0000-0000-0000-000000000002"}),
    )
    .await;
    assert_eq!(clash["isError"], true, "{clash}");
    assert!(clash.to_string().contains("alias of window_id"));
    let waited = call(
        &mut harness,
        WAIT_FOR_WINDOW,
        json!({"target_ref": "target-00000000-0000-0000-0000-000000000002"}),
    )
    .await;
    assert_ne!(waited["isError"], true, "{waited}");
    assert_eq!(
        waited["structuredContent"]["window"]["id"],
        "target-00000000-0000-0000-0000-000000000002"
    );
    harness.finish().await;
}

/// F-07: switching desktops needs no target, and it ends the session it ran in.
#[tokio::test]
async fn switch_virtual_desktop_defaults_its_target_and_ends_the_session() {
    let schema = &tool_named(SWITCH_VIRTUAL_DESKTOP).input_schema;
    assert_eq!(schema["required"], json!(["direction"]));
    assert!(schema["properties"]["target_ref"].is_object());
    let backend = ContractBackend::new();
    let mut harness = harness(backend.clone()).await;
    // No session yet: the foreground window is the target.
    let switched = call(
        &mut harness,
        SWITCH_VIRTUAL_DESKTOP,
        json!({"direction": "right"}),
    )
    .await;
    assert_ne!(switched["isError"], true, "{switched}");
    // The shortcut was sent, but a missing reading afterwards confirms nothing.
    let content = &switched["structuredContent"];
    assert!(
        validator_for(SWITCH_VIRTUAL_DESKTOP).is_valid(content),
        "{content}"
    );
    assert_eq!(content["input"]["input_outcome"], "input_sent");
    assert_eq!(content["action"]["transition"], "unknown");
    assert_eq!(content["action"]["before_id"], "desktop-a");
    assert_eq!(content["action"]["after_id"], Value::Null);
    assert_eq!(content["action"]["changed"], true, "kept for compatibility");
    assert_eq!(
        backend.recorded(|r| r.validated.clone()),
        ["target-00000000-0000-0000-0000-000000000001"]
    );
    assert_eq!(backend.recorded(|r| r.switches), 1);
    let status = call(&mut harness, GET_SERVER_STATUS, json!({})).await;
    let session_state = status["structuredContent"]["session"]["state"].clone();
    assert!(
        session_state == "closing" || session_state == "dormant",
        "the switch must end the session: {status}"
    );
    // A session on another window supplies the target, and an explicit one is still validated.
    let begun = call(
        &mut harness,
        BEGIN_CONTROL_SESSION,
        json!({"target_ref": "target-00000000-0000-0000-0000-000000000002"}),
    )
    .await;
    assert_ne!(begun["isError"], true, "{begun}");
    let again = call(
        &mut harness,
        SWITCH_VIRTUAL_DESKTOP,
        json!({"direction": "left"}),
    )
    .await;
    assert_ne!(again["isError"], true, "{again}");
    assert_eq!(
        backend.recorded(|r| r.validated.last().cloned()).as_deref(),
        Some("target-00000000-0000-0000-0000-000000000002")
    );
    let stale = call(
        &mut harness,
        SWITCH_VIRTUAL_DESKTOP,
        json!({"direction": "left", "target_ref": "expired"}),
    )
    .await;
    assert_eq!(stale["isError"], true, "{stale}");
    assert_eq!(stale["structuredContent"]["status"], "not_started");
    assert_eq!(backend.recorded(|r| r.switches), 2);
    harness.finish().await;
}

/// F-23, F-26: `display_id` is optional everywhere and means the primary display.
#[tokio::test]
async fn omitted_display_id_means_the_primary_display() {
    for name in [
        CAPTURE_DISPLAY,
        CAPTURE_REGION,
        WAIT_FOR_VISUAL_CHANGE,
        CAPTURE_VISUAL_BASELINE,
        READ_TEXT_IN_REGION,
        FIND_TEXT_ON_SCREEN,
        WAIT_FOR_TEXT,
        CLICK_TEXT,
        MOVE_MOUSE,
        CLICK_MOUSE,
        SCROLL_MOUSE,
    ] {
        let schema = &tool_named(name).input_schema;
        assert!(
            !schema["required"].to_string().contains("display_id"),
            "{name} must not require display_id"
        );
    }
    let backend = ContractBackend::new();
    let mut harness = harness(backend.clone()).await;
    call(&mut harness, CAPTURE_DISPLAY, json!({})).await;
    call(
        &mut harness,
        CAPTURE_DISPLAY,
        json!({"display_id": "PRIMARY"}),
    )
    .await;
    call(
        &mut harness,
        CAPTURE_DISPLAY,
        json!({"display_id": "second"}),
    )
    .await;
    call(
        &mut harness,
        CAPTURE_REGION,
        json!({"x": 0, "y": 0, "width": 10, "height": 10}),
    )
    .await;
    call(
        &mut harness,
        BEGIN_CONTROL_SESSION,
        json!({"target_ref": "target-00000000-0000-0000-0000-000000000001"}),
    )
    .await;
    let clicked = call(
        &mut harness,
        CLICK_MOUSE,
        json!({"target_ref": "target-00000000-0000-0000-0000-000000000001", "x": 3, "y": 4,
               "observation": {"mode": "screenshot", "region": {"x": 0, "y": 0, "width": 5, "height": 5}}}),
    )
    .await;
    assert_ne!(clicked["isError"], true, "{clicked}");
    let ids = backend.recorded(|r| {
        r.captures
            .iter()
            .map(|request| request.display_id.clone())
            .collect::<Vec<_>>()
    });
    assert_eq!(ids, ["main", "main", "second"]);
    assert_eq!(
        backend.recorded(|r| r.regions[0].display_id.clone()),
        "main"
    );
    let click = backend.recorded(|r| r.clicks[0].clone());
    assert_eq!(click.display_id, "main");
    assert_eq!(click.button, MouseButton::Left);
    assert_eq!(click.observation.region.unwrap().display_id, "main");
    harness.finish().await;
}

/// F-24: explicit captures default to the action-screenshot width, with native as an opt-in.
#[tokio::test]
async fn explicit_captures_default_to_a_model_friendly_width() {
    let backend = ContractBackend::new();
    let mut harness = harness(backend.clone()).await;
    call(&mut harness, CAPTURE_DISPLAY, json!({})).await;
    call(&mut harness, CAPTURE_DISPLAY, json!({"native": true})).await;
    call(&mut harness, CAPTURE_DISPLAY, json!({"max_width": 640})).await;
    let both = call(
        &mut harness,
        CAPTURE_DISPLAY,
        json!({"native": true, "max_width": 640}),
    )
    .await;
    assert_eq!(both["isError"], true, "{both}");
    let widths = backend.recorded(|r| {
        r.captures
            .iter()
            .map(|request| request.max_width)
            .collect::<Vec<_>>()
    });
    assert_eq!(widths, [Some(1280), None, Some(640)]);
    let window = call(
        &mut harness,
        CAPTURE_WINDOW,
        json!({"window_id": "target-00000000-0000-0000-0000-000000000001"}),
    )
    .await;
    assert_eq!(window["structuredContent"]["image_width"], 400);
    assert_eq!(
        controlfreak_core::limits::DEFAULT_CAPTURE_WIDTH,
        1280,
        "the default matches action screenshots"
    );
    harness.finish().await;
}

/// F-56: every wait tool shares one lower bound for `timeout_ms`, and zero is accepted.
#[tokio::test]
async fn every_wait_tool_accepts_the_same_timeout_range() {
    for name in [
        WAIT_FOR_VISUAL_CHANGE,
        WAIT_FOR_CHANGE_SINCE,
        WAIT_FOR_TEXT,
        WAIT_FOR_WINDOW,
    ] {
        let timeout = &tool_named(name).input_schema["properties"]["timeout_ms"];
        assert_eq!(
            timeout["minimum"],
            controlfreak_core::limits::MIN_WAIT_MS,
            "{name}"
        );
        assert_eq!(
            timeout["maximum"],
            controlfreak_core::limits::MAX_WAIT_MS,
            "{name}"
        );
    }
    let backend = ContractBackend::new();
    let mut harness = harness(backend.clone()).await;
    call(
        &mut harness,
        WAIT_FOR_VISUAL_CHANGE,
        json!({"x": 0, "y": 0, "width": 5, "height": 5, "timeout_ms": 0}),
    )
    .await;
    let request = backend.recorded(|r| r.visual_waits[0].clone());
    assert_eq!((request.timeout_ms, request.stable_ms), (1, 0));
    // A short timeout works without also shortening the default stability period.
    call(
        &mut harness,
        WAIT_FOR_VISUAL_CHANGE,
        json!({"x": 0, "y": 0, "width": 5, "height": 5, "timeout_ms": 100}),
    )
    .await;
    let request = backend.recorded(|r| r.visual_waits[1].clone());
    assert_eq!((request.timeout_ms, request.stable_ms), (100, 100));
    assert_eq!(request.display_id, "main");
    let status = call(&mut harness, GET_SERVER_STATUS, json!({})).await;
    let recent = status["structuredContent"]["recent_operations"]
        .as_array()
        .unwrap();
    assert_eq!(recent.last().unwrap()["status"], "timed_out");
    harness.finish().await;
}

#[tokio::test]
async fn scroll_and_read_delivers_bounded_ocr_or_reports_unverified_input() {
    let mut harness = harness(ContractBackend::new()).await;
    let scroll = |x| {
        json!({
            "target_ref":"target-00000000-0000-0000-0000-000000000001","x":1,"y":2,"delta_y":-120,"read_text":true,
            "observation":{"mode":"metadata","region":{"x":x,"y":0,"width":120,"height":50}}
        })
    };
    let success = call(&mut harness, SCROLL_MOUSE, scroll(0)).await;
    let content = &success["structuredContent"];
    assert_eq!(content["status"], "completed", "{content}");
    assert!(output_schema_tests::full_validator(SCROLL_MOUSE).is_valid(content));
    assert_eq!(content["action"]["ocr"]["text"], "Next row");
    assert_eq!(content["action"]["ocr"]["language"], "en-US");
    assert_eq!(content["action"]["ocr"]["source_bounds"]["width"], 120);
    assert_eq!(content["action"]["ocr"]["truncated"], false);
    assert_eq!(content["observation"]["screenshot"], Value::Null);
    let failed = call(&mut harness, SCROLL_MOUSE, scroll(99)).await;
    let content = &failed["structuredContent"];
    assert_eq!(content["status"], "completed_unverified");
    assert_eq!(content["retry_action"], false);
    assert_eq!(content["input"]["sent_events"], 2);
    assert_eq!(content["next_step"], "observe_before_input");
    assert!(content.get("warning_reason").is_none());
    let cancelled = call(&mut harness, SCROLL_MOUSE, scroll(98)).await;
    assert_ne!(cancelled["isError"], true);
    let content = &cancelled["structuredContent"];
    assert!(output_schema_tests::full_validator(SCROLL_MOUSE).is_valid(content));
    assert_eq!(content["warning_reason"], "cancelled");
    assert_eq!(content["next_step"], "stop");
    assert_eq!(content["status"], "completed_unverified");
    assert_eq!(content["retry_action"], false);
    assert_eq!(content["input"]["sent_events"], 2);
    harness.finish().await;
}

/// F-26: `run_actions` has a bounded wait step.
#[tokio::test]
async fn run_actions_waits_are_bounded_and_require_input() {
    let backend = ContractBackend::new();
    let mut harness = harness(backend.clone()).await;
    let run = |steps: Value| json!({"target_ref": "target-00000000-0000-0000-0000-000000000001", "steps": steps});
    let ok = call(
        &mut harness,
        RUN_ACTIONS,
        run(json!([
            {"action": "press_keys", "keys": ["a"]},
            {"action": "wait", "wait_ms": 30},
            {"action": "press_keys", "keys": ["b"]}
        ])),
    )
    .await;
    assert_ne!(ok["isError"], true, "{ok}");
    let steps = ok["structuredContent"]["action"]["steps"]
        .as_array()
        .unwrap()
        .clone();
    let kinds: Vec<_> = steps
        .iter()
        .map(|step| step["action"].as_str().unwrap())
        .collect();
    assert_eq!(kinds, ["press_keys", "wait", "press_keys"]);
    assert!(steps.iter().all(|step| step["status"] == "completed"));
    assert_eq!(backend.recorded(|r| r.key_chords.len()), 2);
    let delayed = call(
        &mut harness,
        RUN_ACTIONS,
        run(json!([
            {"action": "press_keys", "keys": ["a"]},
            {"action": "wait", "wait_ms": 1},
            {"action": "wait", "wait_ms": 1}
        ])),
    )
    .await;
    let evidence = &delayed["structuredContent"];
    assert_eq!(evidence["status"], "completed", "{delayed}");
    assert!(evidence["observation"]["screenshot"].is_object());
    assert_eq!(evidence["action"]["steps"][2]["sent_events"], 0);
    assert_eq!(backend.recorded(|r| r.key_chords.len()), 3);
    for (steps, reason) in [
        (
            json!([{"action": "wait", "wait_ms": 10}]),
            "cannot be a wait",
        ),
        (
            json!([{"action": "wait", "wait_ms": 5001}, {"action": "press_keys", "keys": ["a"]}]),
            "wait_ms must be between",
        ),
        (
            json!([{"action": "wait", "wait_ms": 0}, {"action": "press_keys", "keys": ["a"]}]),
            "wait_ms must be between",
        ),
        (
            json!([
                {"action": "wait", "wait_ms": 5000}, {"action": "wait", "wait_ms": 5000},
                {"action": "wait", "wait_ms": 5000}, {"action": "wait", "wait_ms": 1},
                {"action": "press_keys", "keys": ["a"]}
            ]),
            "may not exceed",
        ),
    ] {
        let before = backend.recorded(|r| r.key_chords.len());
        let refused = call(&mut harness, RUN_ACTIONS, run(steps)).await;
        assert_eq!(refused["isError"], true, "{refused}");
        assert!(refused.to_string().contains(reason), "{refused}");
        assert_eq!(refused["structuredContent"]["status"], "not_started");
        assert_eq!(backend.recorded(|r| r.key_chords.len()), before);
    }
    harness.finish().await;
}

/// F-43: observation tools keep working after a stop, and input stays refused.
#[tokio::test]
async fn observation_tools_stay_available_after_a_stop() {
    let mut harness = harness(Arc::new(ObservationBackend)).await;
    let stopped = call(&mut harness, STOP_DESKTOP_WORK, json!({})).await;
    assert_ne!(stopped["isError"], true, "{stopped}");
    let region = json!({"display_id": "synthetic", "x": 0, "y": 0, "width": 10, "height": 10});
    let mut find = region.clone();
    find["query"] = json!("synthetic");
    let calls = [
        (READ_TEXT_IN_REGION, region.clone()),
        (FIND_TEXT_ON_SCREEN, find.clone()),
        (WAIT_FOR_TEXT, find),
        (WAIT_FOR_WINDOW, json!({"title_contains": "synthetic"})),
        (WAIT_FOR_VISUAL_CHANGE, region),
        (
            WAIT_FOR_CHANGE_SINCE,
            json!({"baseline_id": "vb-00000000000000000000000000000000-0000000000000000"}),
        ),
        (LIST_DISPLAYS, json!({})),
        (CAPTURE_DISPLAY, json!({"display_id": "synthetic"})),
    ];
    for (name, arguments) in calls {
        let result = call(&mut harness, name, arguments).await;
        assert_ne!(
            result["isError"], true,
            "{name} must stay available: {result}"
        );
    }
    let refused = call(
        &mut harness,
        CLICK_MOUSE,
        json!({"target_ref": "target-00000000-0000-0000-0000-000000000004", "x": 0, "y": 0}),
    )
    .await;
    assert_eq!(refused["isError"], true, "{refused}");
    assert_eq!(
        refused["structuredContent"]["error"]["code"],
        "desktop_work_stopped"
    );
    harness.finish().await;
}

/// F-47: an image of one window maps points only while that window is unchanged.
#[tokio::test]
async fn a_window_image_stops_mapping_points_once_its_window_changed() {
    let backend = ContractBackend::new();
    let mut harness = harness(backend.clone()).await;
    call(
        &mut harness,
        BEGIN_CONTROL_SESSION,
        json!({"target_ref": "target-00000000-0000-0000-0000-000000000001"}),
    )
    .await;
    let capture = call(
        &mut harness,
        CAPTURE_WINDOW,
        json!({"window_id": "target-00000000-0000-0000-0000-000000000001"}),
    )
    .await;
    let observation_id = capture["structuredContent"]["observation_id"].clone();
    let click = json!({"target_ref": "target-00000000-0000-0000-0000-000000000001", "observation_id": observation_id, "image_x": 10, "image_y": 10});
    let first = call(&mut harness, CLICK_MOUSE, click.clone()).await;
    assert_ne!(first["isError"], true, "{first}");
    // The display layout changed: the window has another reference, and the old one is gone.
    backend.windows.lock().unwrap()[0].id = "w1-moved".into();
    let stale = call(&mut harness, CLICK_MOUSE, click).await;
    assert_eq!(stale["isError"], true, "{stale}");
    assert!(
        stale.to_string().contains("moved, resized or closed"),
        "{stale}"
    );
    assert_eq!(stale["structuredContent"]["status"], "not_started");
    assert_eq!(backend.recorded(|r| r.clicks.len()), 1);
    harness.finish().await;
}

/// #21: an image point maps only on the display layout the image was captured on. After a
/// display moved, the old virtual rectangle may lie on another display, so the point is refused
/// and nothing is sent; a new capture maps again.
#[tokio::test]
async fn an_image_stops_mapping_points_once_the_display_layout_changed() {
    let backend = ContractBackend::new();
    let mut harness = harness(backend.clone()).await;
    let target = "target-00000000-0000-0000-0000-000000000001";
    call(
        &mut harness,
        BEGIN_CONTROL_SESSION,
        json!({"target_ref": target}),
    )
    .await;
    let display_image = call(&mut harness, CAPTURE_DISPLAY, json!({})).await;
    // The fixture keeps the window's reference across the layout change, so only the layout
    // check can refuse its image.
    let window_image = call(&mut harness, CAPTURE_WINDOW, json!({"window_id": target})).await;
    let click = |capture: &Value| json!({"target_ref": target, "observation_id": capture["structuredContent"]["observation_id"], "image_x": 10, "image_y": 10});
    for capture in [&display_image, &window_image] {
        let same_layout = call(&mut harness, CLICK_MOUSE, click(capture)).await;
        assert_ne!(same_layout["isError"], true, "{same_layout}");
    }
    assert_eq!(backend.recorded(|r| r.clicks.len()), 2);

    // The secondary display moves from the left of the primary one to its right.
    backend.displays.lock().unwrap()[0] = display("second", false, 800);
    for capture in [&display_image, &window_image] {
        let stale = call(&mut harness, CLICK_MOUSE, click(capture)).await;
        assert_eq!(stale["isError"], true, "{stale}");
        assert_eq!(
            stale["structuredContent"]["error"]["code"],
            "invalid_argument"
        );
        assert!(
            stale.to_string().contains("display layout changed"),
            "{stale}"
        );
        assert_eq!(stale["structuredContent"]["status"], "not_started");
    }
    let batch = call(
        &mut harness,
        RUN_ACTIONS,
        json!({"target_ref": target, "steps": [{"action": "click", "observation_id": display_image["structuredContent"]["observation_id"], "image_x": 10, "image_y": 10}]}),
    )
    .await;
    assert_eq!(batch["isError"], true, "{batch}");
    assert!(
        batch.to_string().contains("display layout changed"),
        "{batch}"
    );
    assert_eq!(backend.recorded(|r| r.clicks.len()), 2);

    let fresh = call(&mut harness, CAPTURE_DISPLAY, json!({})).await;
    let mapped = call(&mut harness, CLICK_MOUSE, click(&fresh)).await;
    assert_ne!(mapped["isError"], true, "{mapped}");
    let clicks = backend.recorded(|r| r.clicks.clone());
    assert_eq!(clicks.len(), 3);
    assert_eq!(
        (clicks[2].display_id.as_str(), clicks[2].x, clicks[2].y),
        ("main", 10, 10)
    );
    harness.finish().await;
}

/// The window check does not depend on the capped `list_windows`.
#[tokio::test]
async fn a_window_image_is_checked_without_the_capped_window_list() {
    let backend = ContractBackend::new();
    *backend.list_cap.lock().unwrap() = Some(0);
    let mut harness = harness(backend.clone()).await;
    let target = "target-00000000-0000-0000-0000-000000000001";
    call(
        &mut harness,
        BEGIN_CONTROL_SESSION,
        json!({"target_ref": target}),
    )
    .await;
    let capture = call(&mut harness, CAPTURE_WINDOW, json!({"window_id": target})).await;
    let click = json!({"target_ref": target, "observation_id": capture["structuredContent"]["observation_id"], "image_x": 10, "image_y": 10});
    let result = call(&mut harness, CLICK_MOUSE, click).await;
    assert_ne!(result["isError"], true, "{result}");
    harness.finish().await;
}

/// F-20: an unknown key names the closest key and the valid ones, and every advertised key parses.
#[test]
fn unknown_key_errors_suggest_a_name_and_advertised_keys_parse() {
    let error = parse_arguments::<PressKeysInput>(Some(rmcp::object!({
        "target_ref": "target-00000000-0000-0000-0000-000000000001", "keys": ["ctlr"]
    })))
    .unwrap_err();
    assert!(
        error.message.contains("did you mean 'ctrl'?"),
        "{}",
        error.message
    );
    assert_eq!(
        error.message.matches("unknown key").count(),
        1,
        "{}",
        error.message
    );
    let far = parse_arguments::<PressKeysInput>(Some(rmcp::object!({
        "target_ref": "target-00000000-0000-0000-0000-000000000001", "keys": ["launch_browser"]
    })))
    .unwrap_err();
    assert!(!far.message.contains("did you mean"), "{}", far.message);
    assert!(far.message.contains("valid names:") && far.message.contains("page_down"));
    assert_eq!(
        far.message.matches("unknown key").count(),
        1,
        "{}",
        far.message
    );
    for name in schema::all_key_names() {
        assert!(
            serde_json::from_value::<controlfreak_core::Key>(json!(name)).is_ok(),
            "advertised key {name} must parse"
        );
    }
    let description = tool_named(PRESS_KEYS).input_schema["properties"]["keys"]["description"]
        .as_str()
        .unwrap()
        .to_owned();
    for name in [
        "ctrl",
        "page_up",
        "arrow_left",
        "f1-f12",
        "a-z",
        "comma",
        "numpad_0",
        "volume_up",
        "print_screen",
    ] {
        assert!(description.contains(name), "{description}");
    }
}

/// F-05, F-06, F-13: the instructions and descriptions lead with preconditions and recovery.
#[test]
fn guidance_states_the_foreground_rule_dialogs_and_the_permanent_stop() {
    // Some clients copy the instructions into every tool description, so they stay short and
    // leave per-tool detail to the tool that needs it.
    assert!(
        SERVER_INSTRUCTIONS.len() < 900,
        "{}",
        SERVER_INSTRUCTIONS.len()
    );
    for needed in [
        "foreground",
        "dialog or menu of its application",
        "new session",
        "observation_id",
        "stops changing",
        "retry_action=false",
        "stop_desktop_work is an emergency stop that closes input permanently",
        "user_stop",
        "1280",
        "cannot launch applications or run shell or browser scripts",
    ] {
        assert!(SERVER_INSTRUCTIONS.contains(needed), "missing: {needed}");
    }
    for (name, needed) in [
        (FOCUS_WINDOW, "click the window"),
        (LIST_DISPLAYS, "primary display"),
    ] {
        let description = tool_named(name).description.unwrap();
        assert!(description.contains(needed), "{name}: {description}");
    }
    let begin = tool_named(BEGIN_CONTROL_SESSION);
    let description = begin.description.as_deref().unwrap();
    assert!(description.contains("ONE window") && description.contains("foreground"));
    assert!(description.contains("Dialogs and menus of the same application"));
    let hold = &begin.input_schema["properties"]["expected_seconds"]["description"];
    assert!(hold.as_str().unwrap().contains("45") && hold.as_str().unwrap().contains("120"));
    for name in [PRESS_KEYS, CLICK_MOUSE, TYPE_TEXT, CLICK_TEXT] {
        let description = tool_named(name).description.unwrap();
        assert!(description.contains("foreground"), "{name}: {description}");
    }
}

/// Input actions take `settle_ms` through to the backend; tools that send no input of their own
/// refuse it instead of ignoring it.
#[test]
fn settle_ms_reaches_input_actions_and_is_refused_elsewhere() {
    let typed = parse_arguments::<TypeTextInput>(Some(rmcp::object!({
        "target_ref": "target-00000000-0000-0000-0000-000000000001",
        "text": "a",
        "observation": { "settle_ms": 4_000 }
    })))
    .unwrap();
    let options: controlfreak_core::ObservationOptions = typed.observation.into();
    assert_eq!(options.settle_ms, Some(4_000));
    let focus = parse_arguments::<FocusWindowInput>(Some(rmcp::object!({
        "window_id": "target-00000000-0000-0000-0000-000000000001",
        "observation": { "settle_ms": 100 }
    })))
    .unwrap();
    let error = focus.observation.without_settle().unwrap_err();
    assert!(error.to_string().contains("settle_ms"), "{error}");
    for name in [FOCUS_WINDOW, SWITCH_VIRTUAL_DESKTOP] {
        let schema = &tool_named(name).input_schema;
        assert!(
            schema["properties"]["observation"]["properties"]
                .get("settle_ms")
                .is_none(),
            "{name}"
        );
    }
    for name in [
        CLICK_MOUSE,
        CLICK_TEXT,
        DRAG_MOUSE,
        MOVE_MOUSE,
        PRESS_KEYS,
        RUN_ACTIONS,
        SCROLL_MOUSE,
        TYPE_TEXT,
    ] {
        let settle =
            &tool_named(name).input_schema["properties"]["observation"]["properties"]["settle_ms"];
        assert_eq!(
            settle["maximum"],
            controlfreak_core::limits::MAX_SETTLE_MS,
            "{name}"
        );
    }
}

/// F-56: `click_mouse` defaults to the left button like `click_text` and `run_actions`.
#[test]
fn click_mouse_defaults_to_the_left_button() {
    let input = parse_arguments::<ClickMouseInput>(Some(rmcp::object!({
        "target_ref": "target-00000000-0000-0000-0000-000000000001", "x": 1, "y": 1
    })))
    .unwrap();
    assert_eq!(input.button, MouseButton::Left);
    let schema = &tool_named(CLICK_MOUSE).input_schema;
    assert!(!schema["required"].to_string().contains("button"));
    assert_eq!(schema["properties"]["button"]["default"], "left");
    let drag = &tool_named(DRAG_MOUSE).input_schema;
    assert_eq!(drag["properties"]["button"]["default"], "left");
}

/// F-01: the whole list stays small enough to send on every session.
#[test]
fn tool_list_stays_compact() {
    let list = serde_json::to_string(&tools()).unwrap();
    // Measured: 115,810 bytes before the first compaction, 99,477 after, 104,995 at 0.2.4, and
    // 67,493 once every success branch was published shallow (#158). The limit leaves about 3%
    // of headroom, so a reworded description does not fail this test but a schema that is
    // pasted into every tool does. Main had grown to 69,323 bytes when find_elements (#11) added
    // 1,649 for a 28th tool, so the limit moved from 70,000 to keep that headroom.
    // act_on_element (#11), the 29th tool, added 3,428 (75,478 in all), most of it the shared
    // action observation options, so the limit moved from 72,500. Main was at about 77,600 when
    // owned-window addressing added `owned_window` to the input report of 11 tools (78,001 in
    // all), so the limit moved from 78,000.
    assert!(list.len() < 80_500, "tools/list is {} bytes", list.len());
    for tool in tools() {
        let output = Value::Object((*tool.output_schema.unwrap()).clone()).to_string();
        assert!(
            !output.contains("\"description\""),
            "{} output schema carries prose",
            tool.name
        );
    }
}

/// #158: some clients (Codex does) append the server instructions to every tool description,
/// so the instructions are paid once per tool as well.
#[test]
fn tool_list_with_instructions_in_every_tool_stays_in_budget() {
    let tools = tools();
    let total =
        serde_json::to_string(&tools).unwrap().len() + tools.len() * SERVER_INSTRUCTIONS.len();
    // Measured: 128,944 bytes at 0.2.4, 91,442 after #158, and 95,668 with find_elements (#11),
    // the 28th tool, which also pays the instructions once more, and 101,259 with act_on_element
    // (#11), the 29th.
    assert!(
        total < 104_500,
        "tools/list with instructions is {total} bytes"
    );
}

/// #158: a completed `click_mouse` result carries no constant or legacy fields.
#[test]
fn a_completed_click_result_stays_small() {
    let display = DisplayInfo {
        id: r"\.\DISPLAY2".into(),
        name: r"\.\DISPLAY2".into(),
        bounds: DisplayBounds {
            left: -1920,
            top: 0,
            width: 1920,
            height: 1080,
        },
        is_primary: false,
    };
    let result = PointerActionResult {
        position: controlfreak_core::MousePosition {
            display_id: display.id.clone(),
            local_x: 200,
            local_y: 110,
            virtual_x: -1720,
            virtual_y: 110,
        },
        observation: ActionObservation {
            foreground_window: Some(ForegroundWindow::Listed(window(
                "target-00000000-0000-0000-0000-000000000001",
            ))),
            screenshot: Some(DisplayScreenshot {
                target_ref: Some("target-00000000-0000-0000-0000-000000000001".into()),
                source_bounds: display.bounds,
                display_layout: DisplayLayout::from_displays(std::slice::from_ref(&display)),
                display,
                png: vec![1, 2, 3],
                image_width: 1280,
                image_height: 720,
                cursor_marker: true,
            }),
            settle: Some(controlfreak_core::SettleReport {
                outcome: controlfreak_core::SettleOutcome::Settled,
                elapsed_ms: 180,
            }),
        },
    };
    let action = json!({"kind": "click", "button": "left", "click_count": 1, "modifiers": []});
    let sent = MutationControl::default();
    sent.dispatch_started();
    sent.dispatch_accepted(2);
    sent.input_complete();
    let response = results::with_progress(
        results::pointer_result(results::Encoded::new(result), &action).into(),
        sent.progress(),
    );
    let CallToolResponse::Complete(result) = response else {
        panic!("complete result expected");
    };
    let mut content = structured(&result);
    // Observation IDs carry a process-wide counter, so fix the one varying field.
    content["observation"]["screenshot"]["observation_id"] = json!("obs-0000000000000000-1");
    let content = content.to_string();
    for removed in [
        "downscale_factor",
        "resize_method",
        "effect_verification",
        "retry_action",
    ] {
        assert!(!content.contains(removed), "{removed}: {content}");
    }
    // Measured on this fixture: 1,292 bytes before #158 and 1,184 after. The result is sent
    // twice, as structured content and as its text block, so a completed click saves 216 bytes.
    assert!(
        content.len() <= 1_292 - 108,
        "{} bytes: {content}",
        content.len()
    );
}
