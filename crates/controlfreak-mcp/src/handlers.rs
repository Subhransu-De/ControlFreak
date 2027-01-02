use controlfreak_core::{
    ActionObservation, CleanupStatus, FailureCause, InputOutcome, KeyboardActionResult,
    MutationControl, MutationProgress, ObservationMode, ObservationOptions, PlatformError,
    limits::DEFAULT_QUIET_SETTLE_MS,
};

use super::observations::{resolve_display, resolve_observation};
use super::profile::Profile;
use super::requests::{ActionStep, RunActionsInput, StepPoint};
use std::time::{Duration, Instant};

use super::{
    ActOnElementInput, Arc, CallToolResponse, CallToolResult, CaptureDisplayInput,
    CaptureDisplayRequest, CaptureRegionInput, CaptureRegionRequest, CaptureWindowInput,
    CarriesPng, ClickMouseInput, ClickTextInput, ClickTextRequest, Diagnostics, DragMouseInput,
    Encoded, ErrorData, FindElementsInput, FindTextInput, FocusWindowInput, FocusWindowRequest,
    InputRun, JsonObject, KeyChordRequest, MouseClickRequest, MouseDragRequest, MouseMoveRequest,
    MouseScrollRequest, MoveMouseInput, NoArguments, OcrRegionInput, OcrRegionRequest,
    OperationLease, Ordering, PlatformBackend, PreparedInput, PressKeysInput, SafetyIndicator,
    ScrollMouseInput, SessionRuntime, SwitchVirtualDesktopInput, TextInputRequest, TypeTextInput,
    Value, VirtualDesktopSwitchRequest, VisualBaselineInput, VisualBaselineRequest,
    WaitForChangeSinceInput, WaitForTextInput, WaitForVisualChangeInput,
    WaitForVisualChangeRequest, WaitForWindowInput, click_text_result, element_action_result,
    join_error, json, keyboard_result, parse_arguments, pointer_result, read_text_result,
    screenshot_result, tool_error, tool_execution_error, virtual_desktop_list_result,
    virtual_desktop_switch_result, visual_baseline_result, visual_change_result,
    window_focus_result, window_screenshot_result, window_wait_result,
};

pub(super) async fn run_platform_operation<T, F>(
    operation_lease: Option<OperationLease>,
    operation: F,
) -> Result<Result<T, PlatformError>, ErrorData>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T, PlatformError> + Send + 'static,
{
    run_platform_operation_then(operation_lease, operation, |value| value).await
}

/// Runs an image-producing observation and base64-encodes its PNG on the blocking worker,
/// after the last cancellation check, so a cancelled request never pays for encoding.
pub(super) async fn run_image_operation<T, F>(
    operation_lease: Option<OperationLease>,
    operation: F,
) -> Result<Result<Encoded<T>, PlatformError>, ErrorData>
where
    T: CarriesPng + Send + 'static,
    F: FnOnce() -> Result<T, PlatformError> + Send + 'static,
{
    run_platform_operation_then(operation_lease, operation, Encoded::new).await
}

/// `finish` runs on the blocking worker only when the operation succeeded and the request was
/// not cancelled, and its time is recorded with the operation's stages.
async fn run_platform_operation_then<T, U, F>(
    operation_lease: Option<OperationLease>,
    operation: F,
    finish: impl FnOnce(T) -> U + Send + 'static,
) -> Result<Result<U, PlatformError>, ErrorData>
where
    T: Send + 'static,
    U: Send + 'static,
    F: FnOnce() -> Result<T, PlatformError> + Send + 'static,
{
    let work = super::stop::current();
    let queued = Instant::now();
    tokio::task::spawn_blocking(move || {
        let queue_time = queued.elapsed();
        let _operation_lease = operation_lease;
        let control = work.as_ref().map(|work| &work.control);
        if let Some(control) = control {
            control.check("observation_worker")?;
        }
        let _observation = work.as_ref().and_then(super::stop::Work::begin_observation);
        controlfreak_core::timing::reset();
        controlfreak_core::timing::record("worker_queue", queue_time);
        let result = operation();
        let cancelled = control.map_or(Ok(()), |control| control.check("observation_worker"));
        let result = match cancelled {
            Ok(()) => result.map(finish),
            Err(error) => Err(error),
        };
        let taken = controlfreak_core::timing::take();
        if let Some(work) = &work {
            work.record_stages(taken);
        }
        result
    })
    .await
    .map_err(|error| join_error(&error))
}

/// Runs a mutation whose result may carry a screenshot, encoding it inside the blocking worker.
pub(super) async fn run_encoded_mutation<T, F>(
    operation_lease: Option<OperationLease>,
    target_ref: Option<String>,
    backend: Arc<dyn PlatformBackend>,
    operation: F,
) -> (Result<Encoded<T>, PlatformError>, MutationProgress)
where
    T: CarriesPng + Send + 'static,
    F: FnOnce(&MutationControl) -> Result<T, PlatformError> + Send + 'static,
{
    run_mutation_operation(operation_lease, target_ref, backend, move |control| {
        operation(control).map(Encoded::new)
    })
    .await
}

/// `target_ref` is the window to approve. When it is `None`, the session's approved window is
/// used, or the foreground window when no session has one yet. A `target_ref` other than the
/// session's approved window addresses a window that the approved one owns, for this action
/// only, when the backend admits it.
pub(super) async fn run_mutation_operation<T, F>(
    operation_lease: Option<OperationLease>,
    target_ref: Option<String>,
    backend: Arc<dyn PlatformBackend>,
    operation: F,
) -> (Result<T, PlatformError>, MutationProgress)
where
    T: Send + 'static,
    F: FnOnce(&MutationControl) -> Result<T, PlatformError> + Send + 'static,
{
    let work = super::stop::current();
    let request_control = work
        .as_ref()
        .map_or_else(MutationControl::default, |work| work.control.clone());
    let control = request_control.with_cancellation(
        operation_lease
            .as_ref()
            .map_or_else(MutationControl::default, OperationLease::mutation_control),
    );
    let worker_control = control.clone();
    let queued = Instant::now();
    let result = tokio::task::spawn_blocking(move || {
        let queue_time = queued.elapsed();
        let registered_work = work;
        let _operation_lease = operation_lease;
        let _cleanup = super::stop::CleanupOnDrop(registered_work.clone());
        worker_control.check("mutation_worker")?;
        controlfreak_core::timing::reset();
        controlfreak_core::timing::record("worker_queue", queue_time);
        let result = (|| {
            let target_ref = match target_ref {
                Some(target_ref) => target_ref,
                None => default_target(backend.as_ref(), &worker_control)?,
            };
            match worker_control.approved_target() {
                // Another window than the session's: one the approved window owns, such as a
                // dialog shown from another process, for this action only.
                Some(approved) if approved != target_ref => {
                    backend.validate_owned_target(&target_ref, &worker_control)?;
                    worker_control.address(&target_ref);
                }
                _ => {
                    backend.validate_target_reference(&target_ref)?;
                    worker_control.bind_target(&target_ref)?;
                }
            }
            let result = operation(&worker_control);
            backend.record_target_evidence(&worker_control);
            result
        })();
        if let Some(work) = &registered_work {
            work.record_stages(controlfreak_core::timing::take());
        }
        result
    })
    .await;
    let result = result.unwrap_or_else(|_| {
        // A worker can fail while a native/provider call is in flight. Never replay it.
        if control.progress().input_outcome == InputOutcome::NotStarted {
            control.dispatch_started();
        }
        Err(PlatformError::failed(
            controlfreak_core::FailureCause::WorkerFailed,
            "mutation_worker",
            "mutation worker failed; observe the desktop before recovery",
        ))
    });
    (result, control.progress())
}

/// The window an input tool acts on when the caller names none: the session's approved window,
/// else the foreground window. The usual validation and binding still apply to it.
fn default_target(
    backend: &dyn PlatformBackend,
    control: &MutationControl,
) -> Result<String, PlatformError> {
    if let Some(approved) = control.approved_target() {
        return Ok(approved);
    }
    backend
        .list_windows()?
        .windows
        .into_iter()
        .find(|window| window.is_foreground)
        .map(|window| window.id)
        .ok_or_else(|| PlatformError::InvalidArgument {
            argument: "target_ref".to_owned(),
            reason: "no session window or foreground window is available; pass target_ref"
                .to_owned(),
        })
}

pub(super) fn call_get_server_status(
    backend: &Arc<dyn PlatformBackend>,
    diagnostics: &Diagnostics,
    safety_indicator: &SafetyIndicator,
    session_runtime: Option<&Arc<SessionRuntime>>,
    arguments: Option<JsonObject>,
) -> Result<CallToolResponse, ErrorData> {
    parse_arguments::<NoArguments>(arguments)?;
    let recent_operations: Vec<Value> = diagnostics
        .recent_operations
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .iter()
        .map(|operation| {
            json!({
                "operation_id": operation.operation_id,
                "tool": operation.tool,
                "status": operation.status,
                "elapsed_ms": operation.elapsed_ms,
                "gap_ms": operation.gap_ms,
                "stages_ms": operation.stages_ms,
            })
        })
        .collect();
    let security_context = backend.security_context();
    let dpi_awareness = backend.dpi_awareness();
    // Without per-monitor awareness Windows scales coordinates, so captures and input refuse.
    let dpi_unusable = dpi_awareness
        .as_ref()
        .is_some_and(|status| !status.is_usable());
    Ok(CallToolResult::structured(json!({
        "status": if safety_indicator.is_failed() || dpi_unusable { "degraded" } else { "ready" },
        "safety_indicator": {
            "status": safety_indicator.status(),
            "reason": safety_indicator.failure_reason(),
        },
        "session": session_runtime.map(|runtime| runtime.try_status()),
        "version": env!("CARGO_PKG_VERSION"),
        "instance_id": diagnostics.instance_id,
        "process_id": std::process::id(),
        "server_elevated": security_context.elevated,
        "windows_integrity_level": security_context.windows_integrity_level,
        "dpi_awareness": dpi_awareness,
        "uptime_ms": u64::try_from(diagnostics.started.elapsed().as_millis()).unwrap_or(u64::MAX),
        "operations_started": diagnostics.next_operation_id.load(Ordering::Relaxed).saturating_sub(1),
        "operations_completed": diagnostics.completed.load(Ordering::Relaxed),
        "operations_failed": diagnostics.failed.load(Ordering::Relaxed),
        "unverified_inputs": diagnostics.unverified_inputs.load(Ordering::Relaxed),
        "recent_operations": recent_operations,
        "backend": backend.identity(),
    }))
    .into())
}

pub(super) async fn call_list_displays(
    backend: Arc<dyn PlatformBackend>,
    arguments: Option<JsonObject>,
    operation_lease: Option<OperationLease>,
) -> Result<CallToolResponse, ErrorData> {
    parse_arguments::<NoArguments>(arguments)?;
    let result = run_platform_operation(operation_lease, move || backend.list_displays()).await?;
    match result {
        Ok(displays) => Ok(CallToolResult::structured(json!({
            "count": displays.len(),
            "displays": displays,
        }))
        .into()),
        Err(error) => Ok(tool_error(&error).into()),
    }
}

pub(super) async fn call_capture_display(
    backend: Arc<dyn PlatformBackend>,
    arguments: Option<JsonObject>,
    operation_lease: Option<OperationLease>,
) -> Result<CallToolResponse, ErrorData> {
    let request = match parse_arguments::<CaptureDisplayInput>(arguments)?.into_request() {
        Ok(request) => request,
        Err(error) => return Ok(tool_error(&error).into()),
    };
    let result = run_image_operation(operation_lease, move || {
        let request = CaptureDisplayRequest {
            display_id: resolve_display(backend.as_ref(), &request.display_id)?,
            ..request
        };
        backend.capture_display(&request)
    })
    .await?;
    match result {
        Ok(screenshot) => Ok(screenshot_result(screenshot).into()),
        Err(error) => Ok(tool_error(&error).into()),
    }
}

pub(super) async fn call_capture_region(
    backend: Arc<dyn PlatformBackend>,
    arguments: Option<JsonObject>,
    operation_lease: Option<OperationLease>,
) -> Result<CallToolResponse, ErrorData> {
    let request = match parse_arguments::<CaptureRegionInput>(arguments)?.into_request() {
        Ok(request) => request,
        Err(error) => return Ok(tool_error(&error).into()),
    };
    let result = run_image_operation(operation_lease, move || {
        let request = CaptureRegionRequest {
            display_id: resolve_display(backend.as_ref(), &request.display_id)?,
            ..request
        };
        backend.capture_region(&request)
    })
    .await?;
    match result {
        Ok(screenshot) => Ok(screenshot_result(screenshot).into()),
        Err(error) => Ok(tool_error(&error).into()),
    }
}

pub(super) async fn call_wait_for_visual_change(
    backend: Arc<dyn PlatformBackend>,
    arguments: Option<JsonObject>,
    operation_lease: Option<OperationLease>,
) -> Result<CallToolResponse, ErrorData> {
    let request = match parse_arguments::<WaitForVisualChangeInput>(arguments)?.into_request() {
        Ok(request) => request,
        Err(error) => return Ok(tool_error(&error).into()),
    };
    let control =
        super::stop::current().map_or_else(MutationControl::default, |work| work.control.clone());
    let result = run_image_operation(operation_lease, move || {
        let request = WaitForVisualChangeRequest {
            display_id: resolve_display(backend.as_ref(), &request.display_id)?,
            ..request
        };
        backend.wait_for_visual_change_controlled(&request, &control)
    })
    .await?;
    match result {
        Ok(result) => Ok(visual_change_result(result).into()),
        Err(error) => Ok(tool_error(&error).into()),
    }
}

pub(super) async fn call_capture_visual_baseline(
    backend: Arc<dyn PlatformBackend>,
    arguments: Option<JsonObject>,
    operation_lease: Option<OperationLease>,
) -> Result<CallToolResponse, ErrorData> {
    let request = match parse_arguments::<VisualBaselineInput>(arguments)?.into_request() {
        Ok(request) => request,
        Err(error) => return Ok(tool_error(&error).into()),
    };
    let result = run_platform_operation(operation_lease, move || {
        let request = VisualBaselineRequest {
            display_id: resolve_display(backend.as_ref(), &request.display_id)?,
            ..request
        };
        backend.capture_visual_baseline(&request)
    })
    .await?;
    match result {
        Ok(result) => Ok(visual_baseline_result(&result).into()),
        Err(error) => Ok(tool_error(&error).into()),
    }
}

pub(super) async fn call_wait_for_change_since(
    backend: Arc<dyn PlatformBackend>,
    arguments: Option<JsonObject>,
    operation_lease: Option<OperationLease>,
) -> Result<CallToolResponse, ErrorData> {
    let request = match parse_arguments::<WaitForChangeSinceInput>(arguments)?.into_request() {
        Ok(request) => request,
        Err(error) => return Ok(tool_error(&error).into()),
    };
    let control =
        super::stop::current().map_or_else(MutationControl::default, |work| work.control.clone());
    let result = run_image_operation(operation_lease, move || {
        backend.wait_for_change_since_controlled(&request, &control)
    })
    .await?;
    match result {
        Ok(result) => Ok(visual_change_result(result).into()),
        Err(error) => Ok(tool_error(&error).into()),
    }
}

pub(super) async fn call_read_text_in_region(
    backend: Arc<dyn PlatformBackend>,
    arguments: Option<JsonObject>,
    operation_lease: Option<OperationLease>,
) -> Result<CallToolResponse, ErrorData> {
    let request = match parse_arguments::<OcrRegionInput>(arguments)?.into_request() {
        Ok(request) => request,
        Err(error) => return Ok(tool_error(&error).into()),
    };
    let control =
        super::stop::current().map_or_else(MutationControl::default, |work| work.control.clone());
    let result = run_platform_operation(operation_lease, move || {
        let request = OcrRegionRequest {
            display_id: resolve_display(backend.as_ref(), &request.display_id)?,
            ..request
        };
        backend.read_text_in_region_controlled(&request, &control)
    })
    .await?;
    match result {
        Ok(result) => Ok(read_text_result(result).into()),
        Err(error) => Ok(tool_error(&error).into()),
    }
}

pub(super) async fn call_find_text_on_screen(
    backend: Arc<dyn PlatformBackend>,
    arguments: Option<JsonObject>,
    operation_lease: Option<OperationLease>,
) -> Result<CallToolResponse, ErrorData> {
    let request = match parse_arguments::<FindTextInput>(arguments)?.into_request() {
        Ok(request) => request,
        Err(error) => return Ok(tool_error(&error).into()),
    };
    let control =
        super::stop::current().map_or_else(MutationControl::default, |work| work.control.clone());
    let result = run_platform_operation(operation_lease, move || {
        let mut request = request;
        request.region.display_id = resolve_display(backend.as_ref(), &request.region.display_id)?;
        backend.find_text_on_screen_controlled(&request, &control)
    })
    .await?;
    match result {
        Ok(result) => Ok(CallToolResult::structured(json!({
            "count": result.matches.len(),
            "target_ref": result.target_ref,
            "query": result.query,
            "display": result.display,
            "source_bounds": result.source_bounds,
            "language": result.language,
            "matches": result.matches,
            "match_tier": result.details.match_tier,
            "candidate_count": result.details.candidate_count,
            "candidates_truncated": result.details.candidates_truncated,
            "text_truncated": result.details.text_truncated,
            "recovery": result.details.recovery,
        }))
        .into()),
        Err(error) => Ok(tool_error(&error).into()),
    }
}

pub(super) async fn call_wait_for_text(
    backend: Arc<dyn PlatformBackend>,
    arguments: Option<JsonObject>,
    operation_lease: Option<OperationLease>,
) -> Result<CallToolResponse, ErrorData> {
    let request = match parse_arguments::<WaitForTextInput>(arguments)?.into_request() {
        Ok(request) => request,
        Err(error) => return Ok(tool_error(&error).into()),
    };
    let control =
        super::stop::current().map_or_else(MutationControl::default, |work| work.control.clone());
    let result = run_platform_operation(operation_lease, move || {
        let mut request = request;
        request.find.region.display_id =
            resolve_display(backend.as_ref(), &request.find.region.display_id)?;
        backend.wait_for_text_controlled(&request, &control)
    })
    .await?;
    match result {
        Ok(result) => Ok(CallToolResult::structured(json!({
            "condition": result.condition,
            "satisfied": result.satisfied,
            "timed_out": result.timed_out,
            "elapsed_ms": result.elapsed_ms,
            "attempts": result.attempts,
            "count": result.last.matches.len(),
            "target_ref": result.last.target_ref,
            "query": result.last.query,
            "display": result.last.display,
            "source_bounds": result.last.source_bounds,
            "language": result.last.language,
            "matches": result.last.matches,
            "match_tier": result.last.details.match_tier,
            "candidate_count": result.last.details.candidate_count,
            "candidates_truncated": result.last.details.candidates_truncated,
            "text_truncated": result.last.details.text_truncated,
        }))
        .into()),
        Err(error) => Ok(tool_error(&error).into()),
    }
}

pub(super) fn prepare_click_text(
    arguments: Option<JsonObject>,
    _profile: &Profile,
) -> PreparedInput {
    let input = parse_input::<ClickTextInput>(arguments)?;
    let exact_match = input.exact_match().map_err(|error| refuse(&error))?;
    let action = json!({
        "kind": "click_text",
        "query": input.query,
        "match_mode": if exact_match { "exact" } else { "substring" },
        "exact_match": exact_match,
        "button": input.button,
        "click_count": input.click_count,
        "modifiers": input.modifiers,
    });
    let request = ClickTextRequest {
        region: input.region(),
        query: input.query,
        case_sensitive: input.case_sensitive,
        exact_match,
        button: input.button,
        click_count: input.click_count,
        modifiers: input.modifiers,
        duration_ms: input.duration_ms,
        observation: input
            .observation
            .checked()
            .map_err(|error| refuse(&error))?,
    };
    let target_ref = input.target_ref;
    Ok(run_with_lease(move |backend, operation_lease| async move {
        let (result, progress) = run_encoded_mutation(
            operation_lease,
            Some(target_ref),
            Arc::clone(&backend),
            move |control| {
                let mut request = request;
                request.region.display_id =
                    resolve_display(backend.as_ref(), &request.region.display_id)?;
                resolve_observation(backend.as_ref(), &mut request.observation, control)?;
                backend.click_text_controlled(&request, control)
            },
        )
        .await;
        match result {
            Ok(result) => Ok(click_text_result(result, &action).into()),
            Err(error) => Ok(tool_error(&error).into()),
        }
        .map(|response| super::results::with_progress(response, progress))
    }))
}

pub(super) fn prepare_move_mouse(
    arguments: Option<JsonObject>,
    _profile: &Profile,
) -> PreparedInput {
    let input = parse_input::<MoveMouseInput>(arguments)?;
    let target = input.pointer_target().map_err(|error| refuse(&error))?;
    let duration_ms = input.duration_ms;
    let mut observation = input
        .observation
        .checked()
        .map_err(|error| refuse(&error))?;
    let target_ref = input.target_ref;
    Ok(run_with_lease(move |backend, operation_lease| async move {
        let (result, progress) = run_encoded_mutation(
            operation_lease,
            Some(target_ref),
            Arc::clone(&backend),
            move |control| {
                let (display_id, x, y) = target.resolve(backend.as_ref())?;
                resolve_observation(backend.as_ref(), &mut observation, control)?;
                let request = MouseMoveRequest {
                    display_id,
                    x,
                    y,
                    duration_ms,
                    observation,
                };
                backend.move_mouse_controlled(&request, control)
            },
        )
        .await;
        match result {
            Ok(result) => Ok(pointer_result(result, &json!({ "kind": "move" })).into()),
            Err(error) => Ok(tool_error(&error).into()),
        }
        .map(|response| super::results::with_progress(response, progress))
    }))
}

pub(super) fn prepare_click_mouse(
    arguments: Option<JsonObject>,
    _profile: &Profile,
) -> PreparedInput {
    let input = parse_input::<ClickMouseInput>(arguments)?;
    let target = input.pointer_target().map_err(|error| refuse(&error))?;
    let button = input.button;
    let click_count = input.click_count;
    let action = json!({
        "kind": "click",
        "button": button,
        "click_count": click_count,
        "modifiers": input.modifiers,
    });
    let modifiers = input.modifiers;
    let duration_ms = input.duration_ms;
    let mut observation = input
        .observation
        .checked()
        .map_err(|error| refuse(&error))?;
    let target_ref = input.target_ref;
    Ok(run_with_lease(move |backend, operation_lease| async move {
        let (result, progress) = run_encoded_mutation(
            operation_lease,
            Some(target_ref),
            Arc::clone(&backend),
            move |control| {
                let (display_id, x, y) = target.resolve(backend.as_ref())?;
                resolve_observation(backend.as_ref(), &mut observation, control)?;
                let click_request = MouseClickRequest {
                    display_id,
                    x,
                    y,
                    button,
                    click_count,
                    modifiers,
                    duration_ms,
                    observation,
                };
                backend.click_mouse_controlled(&click_request, control)
            },
        )
        .await;
        match result {
            Ok(result) => Ok(pointer_result(result, &action).into()),
            Err(error) => Ok(tool_error(&error).into()),
        }
        .map(|response| super::results::with_progress(response, progress))
    }))
}

pub(super) fn prepare_drag_mouse(
    arguments: Option<JsonObject>,
    _profile: &Profile,
) -> PreparedInput {
    let input = parse_input::<DragMouseInput>(arguments)?;
    let (start, end) = input.pointer_targets().map_err(|error| refuse(&error))?;
    let action = json!({
        "kind": "drag",
        "button": input.button,
        "modifiers": input.modifiers,
        "start": start.to_json(),
        "end": end.to_json(),
    });
    let button = input.button;
    let modifiers = input.modifiers;
    let duration_ms = input.duration_ms;
    let mut observation = input
        .observation
        .checked()
        .map_err(|error| refuse(&error))?;
    let target_ref = input.target_ref;
    Ok(run_with_lease(move |backend, operation_lease| async move {
        let (result, progress) = run_encoded_mutation(
            operation_lease,
            Some(target_ref),
            Arc::clone(&backend),
            move |control| {
                let (start_display_id, start_x, start_y) = start.resolve(backend.as_ref())?;
                let (end_display_id, end_x, end_y) = end.resolve(backend.as_ref())?;
                resolve_observation(backend.as_ref(), &mut observation, control)?;
                let request = MouseDragRequest {
                    start_display_id,
                    start_x,
                    start_y,
                    end_display_id,
                    end_x,
                    end_y,
                    button,
                    modifiers,
                    duration_ms,
                    observation,
                };
                backend.drag_mouse_controlled(&request, control)
            },
        )
        .await;
        match result {
            Ok(result) => Ok(pointer_result(result, &action).into()),
            Err(error) => Ok(tool_error(&error).into()),
        }
        .map(|response| super::results::with_progress(response, progress))
    }))
}

pub(super) async fn call_list_windows(
    backend: Arc<dyn PlatformBackend>,
    arguments: Option<JsonObject>,
    operation_lease: Option<OperationLease>,
) -> Result<CallToolResponse, ErrorData> {
    parse_arguments::<NoArguments>(arguments)?;
    let result = run_platform_operation(operation_lease, move || backend.list_windows()).await?;
    match result {
        Ok(list) => Ok(CallToolResult::structured(json!({
            "count": list.windows.len(),
            "truncated": list.truncated,
            "windows": list.windows,
        }))
        .into()),
        Err(error) => Ok(tool_error(&error).into()),
    }
}

pub(super) async fn call_list_virtual_desktops(
    backend: Arc<dyn PlatformBackend>,
    arguments: Option<JsonObject>,
    operation_lease: Option<OperationLease>,
) -> Result<CallToolResponse, ErrorData> {
    parse_arguments::<NoArguments>(arguments)?;
    let result =
        run_platform_operation(operation_lease, move || backend.list_virtual_desktops()).await?;
    match result {
        Ok(result) => Ok(virtual_desktop_list_result(&result).into()),
        Err(error) => Ok(tool_error(&error).into()),
    }
}

pub(super) fn prepare_switch_virtual_desktop(
    arguments: Option<JsonObject>,
    _profile: &Profile,
) -> PreparedInput {
    let input = parse_input::<SwitchVirtualDesktopInput>(arguments)?;
    let observation = input
        .observation
        .without_settle()
        .map_err(|error| refuse(&error))?;
    let request = VirtualDesktopSwitchRequest {
        direction: input.direction,
        steps: input.steps,
        observation,
    };
    let target_ref = input.target_ref;
    Ok(run_with_lease(move |backend, operation_lease| async move {
        let (result, progress) = run_encoded_mutation(
            operation_lease,
            target_ref,
            Arc::clone(&backend),
            move |control| {
                let mut request = request;
                resolve_observation(backend.as_ref(), &mut request.observation, control)?;
                backend.switch_virtual_desktop_controlled(&request, control)
            },
        )
        .await;
        match result {
            Ok(result) => Ok(virtual_desktop_switch_result(result).into()),
            Err(error) => Ok(tool_error(&error).into()),
        }
        .map(|response| super::results::with_progress(response, progress))
    }))
}

pub(super) fn prepare_focus_window(
    arguments: Option<JsonObject>,
    _profile: &Profile,
) -> PreparedInput {
    let input = parse_input::<FocusWindowInput>(arguments)?;
    let window_id = input.window_id().map_err(|error| refuse(&error))?;
    let observation = input
        .observation
        .without_settle()
        .map_err(|error| refuse(&error))?;
    let request = FocusWindowRequest {
        timeout_ms: input.timeout_ms,
        window_id,
        observation,
    };
    Ok(run_with_lease(move |backend, operation_lease| async move {
        // Inside a session the approved window stays bound, and the backend decides whether the
        // requested window may be focused: the approved window itself, a dialog of its process,
        // or a window it owns, which this action then addresses.
        let approved = operation_lease
            .as_ref()
            .and_then(|lease| lease.mutation_control().approved_target());
        let (result, progress) = run_encoded_mutation(
            operation_lease,
            Some(approved.unwrap_or_else(|| request.window_id.clone())),
            Arc::clone(&backend),
            move |control| {
                let mut request = request;
                resolve_observation(backend.as_ref(), &mut request.observation, control)?;
                backend.focus_window_controlled(&request, control)
            },
        )
        .await;
        match result {
            Ok(result) => Ok(window_focus_result(result).into()),
            Err(error) => Ok(tool_error(&error).into()),
        }
        .map(|response| super::results::with_progress(response, progress))
    }))
}

pub(super) async fn call_capture_window(
    backend: Arc<dyn PlatformBackend>,
    arguments: Option<JsonObject>,
    operation_lease: Option<OperationLease>,
) -> Result<CallToolResponse, ErrorData> {
    let request = match parse_arguments::<CaptureWindowInput>(arguments)?.into_request() {
        Ok(request) => request,
        Err(error) => return Ok(tool_error(&error).into()),
    };
    let result =
        run_image_operation(operation_lease, move || backend.capture_window(&request)).await?;
    match result {
        Ok(result) => Ok(window_screenshot_result(result).into()),
        Err(error) => Ok(tool_error(&error).into()),
    }
}

pub(super) async fn call_wait_for_window(
    backend: Arc<dyn PlatformBackend>,
    arguments: Option<JsonObject>,
    operation_lease: Option<OperationLease>,
) -> Result<CallToolResponse, ErrorData> {
    let request = match parse_arguments::<WaitForWindowInput>(arguments)?.into_request() {
        Ok(request) => request,
        Err(error) => return Ok(tool_error(&error).into()),
    };
    let control =
        super::stop::current().map_or_else(MutationControl::default, |work| work.control.clone());
    let result = run_platform_operation(operation_lease, move || {
        backend.wait_for_window_controlled(&request, &control)
    })
    .await?;
    match result {
        Ok(result) => Ok(window_wait_result(&result).into()),
        Err(error) => Ok(tool_error(&error).into()),
    }
}

/// Reads the controls of one window through UI Automation. Read-only: it claims no session. The
/// element references it returns scope a later `find_elements` and name `act_on_element`'s element.
pub(super) async fn call_find_elements(
    backend: Arc<dyn PlatformBackend>,
    arguments: Option<JsonObject>,
    operation_lease: Option<OperationLease>,
) -> Result<CallToolResponse, ErrorData> {
    let request = match parse_arguments::<FindElementsInput>(arguments)?.into_request() {
        Ok(request) => request,
        Err(error) => return Ok(tool_error(&error).into()),
    };
    let control =
        super::stop::current().map_or_else(MutationControl::default, |work| work.control.clone());
    let result = run_platform_operation(operation_lease, move || {
        backend.find_elements_controlled(&request, &control)
    })
    .await?;
    match result {
        Ok(result) => Ok(CallToolResult::structured(json!(result)).into()),
        Err(error) => Ok(tool_error(&error).into()),
    }
}

pub(super) fn prepare_press_keys(
    arguments: Option<JsonObject>,
    _profile: &Profile,
) -> PreparedInput {
    let input = parse_input::<PressKeysInput>(arguments)?;
    let action_keys = input.keys.clone();
    let request = KeyChordRequest {
        keys: input.keys,
        observation: input
            .observation
            .checked()
            .map_err(|error| refuse(&error))?,
    };
    let target_ref = input.target_ref;
    Ok(run_with_lease(move |backend, operation_lease| async move {
        let (result, progress) = run_encoded_mutation(
            operation_lease,
            Some(target_ref),
            Arc::clone(&backend),
            move |control| {
                let mut request = request;
                resolve_observation(backend.as_ref(), &mut request.observation, control)?;
                backend.press_keys_controlled(&request, control)
            },
        )
        .await;
        match result {
            Ok(result) => Ok(keyboard_result(
                result,
                &json!({ "kind": "key_chord", "keys": action_keys }),
            )
            .into()),
            Err(error) => Ok(tool_error(&error).into()),
        }
        .map(|response| super::results::with_progress(response, progress))
    }))
}

/// A semantic action on an element that `find_elements` returned for the session's window. It
/// is input: it runs under the operation lease and the same admission, indicator and target
/// checks as the pointer tools.
pub(super) fn prepare_act_on_element(
    arguments: Option<JsonObject>,
    _profile: &Profile,
) -> PreparedInput {
    let request = parse_input::<ActOnElementInput>(arguments)?
        .into_request()
        .map_err(|error| refuse(&error))?;
    let action = json!({ "kind": "element", "action": request.action });
    let target_ref = request.target_ref.clone();
    Ok(run_with_lease(move |backend, operation_lease| async move {
        let (result, progress) = run_encoded_mutation(
            operation_lease,
            Some(target_ref),
            Arc::clone(&backend),
            move |control| {
                let mut request = request;
                resolve_observation(backend.as_ref(), &mut request.observation, control)?;
                backend.act_on_element_controlled(&request, control)
            },
        )
        .await;
        match result {
            Ok(result) => Ok(element_action_result(result, &action).into()),
            Err(error) => Ok(tool_error(&error).into()),
        }
        .map(|response| super::results::with_progress(response, progress))
    }))
}

pub(super) fn prepare_type_text(
    arguments: Option<JsonObject>,
    _profile: &Profile,
) -> PreparedInput {
    let input = parse_input::<TypeTextInput>(arguments)?;
    controlfreak_core::validate_text_timeout(input.timeout_ms).map_err(|error| refuse(&error))?;
    let text_length = input.text.encode_utf16().count();
    let request = TextInputRequest {
        text: input.text,
        timeout_ms: input.timeout_ms,
        observation: input
            .observation
            .checked()
            .map_err(|error| refuse(&error))?,
    };
    let target_ref = input.target_ref;
    Ok(run_with_lease(move |backend, operation_lease| async move {
        let (result, progress) = run_encoded_mutation(
            operation_lease,
            Some(target_ref),
            Arc::clone(&backend),
            move |control| {
                let mut request = request;
                resolve_observation(backend.as_ref(), &mut request.observation, control)?;
                backend.type_text_controlled(&request, control)
            },
        )
        .await;
        match result {
            Ok(result) => Ok(keyboard_result(
                result,
                &json!({ "kind": "text", "requested_utf16_units": text_length }),
            )
            .into()),
            Err(error) => Ok(tool_error(&error).into()),
        }
        .map(|response| super::results::with_progress(response, progress))
    }))
}

pub(super) fn prepare_scroll_mouse(
    arguments: Option<JsonObject>,
    profile: &Profile,
) -> PreparedInput {
    let input = parse_input::<ScrollMouseInput>(arguments)?;
    let read_text = input.read_text;
    if read_text
        && (!profile.serves_tool(super::READ_TEXT_IN_REGION) || input.observation.region.is_none())
    {
        return Err(refuse(&PlatformError::InvalidArgument {
            argument: "read_text".into(),
            reason: "requires observation.region and a profile serving read_text_in_region".into(),
        }));
    }
    let target = input.pointer_target().map_err(|error| refuse(&error))?;
    let delta_x = input.delta_x;
    let delta_y = input.delta_y;
    let duration_ms = input.duration_ms;
    let mut observation = input
        .observation
        .checked()
        .map_err(|error| refuse(&error))?;
    let target_ref = input.target_ref;
    Ok(run_with_lease(move |backend, operation_lease| async move {
        let (result, progress) = run_mutation_operation(
            operation_lease,
            Some(target_ref),
            Arc::clone(&backend),
            move |control| {
                let (display_id, x, y) = target.resolve(backend.as_ref())?;
                resolve_observation(backend.as_ref(), &mut observation, control)?;
                let scroll_request = MouseScrollRequest {
                    display_id,
                    x,
                    y,
                    delta_x,
                    delta_y,
                    duration_ms,
                    observation,
                };
                let result = backend.scroll_mouse_controlled(&scroll_request, control)?;
                let mut action = json!({"kind":"scroll", "delta_x":delta_x, "delta_y":delta_y});
                if read_text && let Some(region) = &scroll_request.observation.region {
                    let request = OcrRegionRequest {
                        display_id: region.display_id.clone(),
                        x: region.x,
                        y: region.y,
                        width: region.width,
                        height: region.height,
                        language: None,
                    };
                    let ocr = control
                        .check("scroll_mouse")
                        .and_then(|()| backend.read_text_in_region_controlled(&request, control))
                        .map_err(|error| error.after_input("scroll_mouse"))?;
                    action["ocr"] = super::results::read_text_metadata(ocr);
                }
                Ok((Encoded::new(result), action))
            },
        )
        .await;
        match result {
            Ok((result, action)) => Ok(pointer_result(result, &action).into()),
            Err(error) => Ok(tool_error(&error).into()),
        }
        .map(|response| super::results::with_progress(response, progress))
    }))
}

/// A tool error for a request rejected before any desktop work, with not-started progress.
fn refuse(error: &PlatformError) -> Box<CallToolResponse> {
    Box::new(super::results::with_progress(
        tool_error(error).into(),
        MutationProgress::default(),
    ))
}

/// Parses an input tool's arguments. A malformed request gets the same `invalid_arguments`
/// result, with not-started progress, that dispatch gives any other argument error.
fn parse_input<T>(arguments: Option<JsonObject>) -> Result<T, Box<CallToolResponse>>
where
    T: for<'de> serde::Deserialize<'de>,
{
    parse_arguments(arguments).map_err(|error| {
        Box::new(super::results::with_progress(
            tool_execution_error(&error).into(),
            MutationProgress::default(),
        ))
    })
}

/// Wraps the part of an input tool that needs the backend and the operation lease.
fn run_with_lease<F, R>(run: F) -> InputRun
where
    F: FnOnce(Arc<dyn PlatformBackend>, Option<OperationLease>) -> R + Send + 'static,
    R: Future<Output = Result<CallToolResponse, ErrorData>> + Send + 'static,
{
    Box::new(move |backend, operation_lease| Box::pin(run(backend, operation_lease)))
}

/// Runs validated steps in order on one target, stopping at the first failure. Each step uses
/// the same backend path, target checks, and cleanup as the matching single-action tool;
/// only the last step captures the requested observation.
pub(super) fn prepare_run_actions(
    arguments: Option<JsonObject>,
    profile: &Profile,
) -> PreparedInput {
    let input = parse_input::<RunActionsInput>(arguments)?;
    // Every step is checked here, before the lease, so a malformed later step neither strands
    // input from earlier steps nor reserves the desktop.
    let steps = input.validated_steps().map_err(|error| refuse(&error))?;
    // A step runs the same input as its single tool, so a batch must not reach a tool the
    // profile hides. The whole batch is refused before any step sends input.
    for (index, step) in steps.iter().enumerate() {
        if let Some(tool) = step.tool()
            && !profile.serves_tool(tool)
        {
            return Err(refuse(&PlatformError::InvalidArgument {
                argument: format!("steps[{index}].action"),
                reason: format!(
                    "a {} step needs the {tool} tool, which this server's tool profile does not serve; no step was run",
                    step.kind()
                ),
            }));
        }
    }
    let final_observation: ObservationOptions = input
        .observation
        .checked()
        .map_err(|error| refuse(&error))?;
    let budget = input
        .timeout_ms
        .map(|timeout_ms| Duration::from_millis(timeout_ms.into()));
    let target_ref = input.target_ref;
    Ok(run_with_lease(move |backend, operation_lease| async move {
        let reports = Arc::new(std::sync::Mutex::new(Vec::<Value>::new()));
        let worker_reports = Arc::clone(&reports);
        let (result, progress) = run_encoded_mutation(
            operation_lease,
            Some(target_ref),
            Arc::clone(&backend),
            move |control| {
                let mut final_observation = final_observation;
                resolve_observation(backend.as_ref(), &mut final_observation, control)?;
                run_steps(
                    backend.as_ref(),
                    &steps,
                    &final_observation,
                    budget,
                    control,
                    &worker_reports,
                )
                .map(|observation| KeyboardActionResult { observation })
            },
        )
        .await;
        let steps = std::mem::take(
            &mut *reports
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        let action = json!({ "kind": "run_actions", "steps": steps });
        match result {
            Ok(result) => Ok(keyboard_result(result, &action).into()),
            Err(error) => {
                let mut response = tool_error(&error);
                if let Some(content) = response.structured_content.as_mut() {
                    if content.get("error").is_some() {
                        content["error"]["details"]["steps"] = action["steps"].clone();
                    } else {
                        // The completed-but-unverified variant carries a warning, not an error.
                        content["details"] = json!({ "steps": action["steps"] });
                    }
                }
                Ok(response.into())
            }
        }
        .map(|response| super::results::with_progress(response, progress))
    }))
}

/// A step point as a display ID and display-local pixels.
type ResolvedPoint = (String, u32, u32);

/// Resolves every point of the batch before the first step sends input, so a bad later point
/// cannot strand input from earlier steps. An element is only checked here: its reference must
/// be live, and the step finds the element again for its rectangle when it runs.
fn resolve_points(
    backend: &dyn PlatformBackend,
    steps: &[ActionStep],
    control: &MutationControl,
) -> Result<Vec<Option<ResolvedPoint>>, PlatformError> {
    // Resolve every image point before the first step sends input.
    let resolved = steps
        .iter()
        .enumerate()
        .map(|(index, step)| match step {
            ActionStep::Click { target, .. } | ActionStep::Move { target } => match target {
                StepPoint::Pointer(target) => target.resolve(backend).map(Some),
                StepPoint::Element(request) => backend
                    .check_element_ref_controlled(request, control)
                    .map(|()| None)
                    .map_err(|error| in_step(index, error)),
            },
            ActionStep::Scroll { target, .. } => target.resolve(backend).map(Some),
            ActionStep::TypeText { .. }
            | ActionStep::PressKeys { .. }
            | ActionStep::Wait { .. } => Ok(None),
        })
        .collect::<Result<Vec<_>, _>>()?;
    // Direct coordinates are only echoed by resolution, so check every point against the
    // current displays now; a bad later point must not strand input from earlier steps.
    let displays = backend.list_displays()?;
    for (index, point) in resolved.iter().enumerate() {
        let Some((display_id, x, y)) = point else {
            continue;
        };
        let display = displays
            .iter()
            .find(|display| display.id.eq_ignore_ascii_case(display_id))
            .ok_or_else(|| PlatformError::InvalidArgument {
                argument: format!("steps[{index}]"),
                reason: format!("display '{display_id}' is not active; call list_displays again"),
            })?;
        if *x >= display.bounds.width || *y >= display.bounds.height {
            return Err(PlatformError::InvalidArgument {
                argument: format!("steps[{index}]"),
                reason: format!(
                    "point ({x}, {y}) lies outside the {}x{} display",
                    display.bounds.width, display.bounds.height
                ),
            });
        }
    }
    Ok(resolved)
}

/// Choose evidence for an input step. A trailing wait defers only the screenshot.
fn step_observation(
    last: bool,
    last_input: bool,
    options: &ObservationOptions,
    remaining_ms: Option<u32>,
) -> ObservationOptions {
    if last {
        return options.clone();
    }
    let mut quiet = if last_input {
        options.clone()
    } else {
        ObservationOptions::default()
    };
    quiet.mode = ObservationMode::None;
    if let Some(left) = remaining_ms {
        quiet.settle_ms = Some(quiet.settle_ms.unwrap_or(DEFAULT_QUIET_SETTLE_MS).min(left));
    }
    quiet
}

fn run_steps(
    backend: &dyn PlatformBackend,
    steps: &[ActionStep],
    final_observation: &ObservationOptions,
    budget: Option<Duration>,
    control: &MutationControl,
    reports: &std::sync::Mutex<Vec<Value>>,
) -> Result<ActionObservation, PlatformError> {
    // The batch's `timeout_ms` counts from here, once the batch holds the desktop.
    let deadline = budget.map(|budget| Instant::now() + budget);
    let report = |value: Value| {
        reports
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(value);
    };
    // A skipped step sent nothing, so it left nothing held.
    let skip_after = |index: usize| {
        for (skipped, step) in steps.iter().enumerate().skip(index + 1) {
            report(
                json!({ "index": skipped, "action": step.kind(), "status": "skipped", "sent_events": 0, "cleanup": CleanupStatus::NotNeeded }),
            );
        }
    };
    let resolved = resolve_points(backend, steps, control)?;
    let last_input = steps
        .iter()
        .rposition(|step| !matches!(step, ActionStep::Wait { .. }));
    let mut observation = None;
    for (index, (step, point)) in steps.iter().zip(resolved).enumerate() {
        // Whole milliseconds left of the batch's budget. Each step gets at most this.
        let remaining_ms = deadline.map(|deadline| {
            let remaining = deadline.saturating_duration_since(Instant::now());
            u32::try_from(remaining.as_millis()).unwrap_or(u32::MAX)
        });
        if let ActionStep::Wait { wait_ms } = step {
            backend.note_batch_wait();
            if let Err(error) = run_wait(*wait_ms, remaining_ms, index, control) {
                report(
                    json!({ "index": index, "action": "wait", "status": "failed", "sent_events": 0, "cleanup": CleanupStatus::NotNeeded, "error": error.to_string() }),
                );
                skip_after(index);
                if index > 0 {
                    control.steps_incomplete();
                }
                return Err(error);
            }
            report(
                json!({ "index": index, "action": "wait", "status": "completed", "sent_events": 0, "cleanup": CleanupStatus::NotNeeded }),
            );
            if index + 1 == steps.len() {
                return backend
                    .observe_after_wait(final_observation, control)
                    .map_err(|error| error.after_input("run_actions"));
            }
            continue;
        }
        let last = index + 1 == steps.len();
        let options = step_observation(
            last,
            Some(index) == last_input,
            final_observation,
            remaining_ms,
        );
        let before = control.progress();
        let outcome =
            run_budgeted_step(backend, step, point, options, remaining_ms, index, control);
        let after = control.progress();
        let sent_events = after.sent_events.saturating_sub(before.sent_events);
        // Typing that stopped between the halves of a surrogate pair says so on its own step,
        // as it does in the batch's `input`.
        let split_character = after.split_character && !before.split_character;
        // What the single tool reports as `input.cleanup`: whether the step's input was released.
        // A step that sends nothing keeps the earlier step's value, which is `not_needed`
        // because the batch only goes on after a completed step.
        let cleanup = after.cleanup;
        match outcome {
            Ok(step_observation) => {
                report(
                    json!({ "index": index, "action": step.kind(), "status": "completed", "sent_events": sent_events, "cleanup": cleanup, "settle": step_observation.settle, "foreground_window": super::results::foreground_window(step_observation.foreground_window.as_ref()) }),
                );
                observation = Some(step_observation);
            }
            Err(error) => {
                let observation_failed =
                    matches!(error, PlatformError::PostActionObservationFailed { .. });
                if observation_failed && last {
                    // Every step's input was sent; only the final evidence is missing.
                    report(
                        json!({ "index": index, "action": step.kind(), "status": "completed", "sent_events": sent_events, "cleanup": cleanup, "error": error.to_string() }),
                    );
                    return Err(error);
                }
                let mut failed = json!({ "index": index, "action": step.kind(), "status": "failed", "sent_events": sent_events, "cleanup": cleanup, "error": error.to_string() });
                if split_character {
                    failed["split_character"] = json!(true);
                }
                report(failed);
                skip_after(index);
                if index > 0 || observation_failed {
                    control.steps_incomplete();
                }
                return Err(incomplete_step_error(index, error));
            }
        }
    }
    observation.ok_or_else(|| PlatformError::InvalidArgument {
        argument: "steps".to_owned(),
        reason: "at least one step is required".to_owned(),
    })
}

/// Failure to observe an intermediate step stops the batch, so only part of it was sent.
fn incomplete_step_error(index: usize, error: PlatformError) -> PlatformError {
    match error {
        PlatformError::PostActionObservationFailed {
            operation,
            reason,
            cause,
        } => {
            let reason = format!(
                "step {index} ({operation}) sent its input but its post-action check failed: {reason}; later steps were skipped"
            );
            match cause {
                Some(cause) => PlatformError::failed(cause, "run_actions", reason),
                None => PlatformError::OperationFailed {
                    operation: "run_actions".to_owned(),
                    reason,
                },
            }
        }
        other => other,
    }
}

/// Pauses for `wait_ms`, in short slices so a stop or cancellation ends the pause promptly.
fn pause(wait_ms: u32, control: &MutationControl) -> Result<(), PlatformError> {
    let deadline = Instant::now() + Duration::from_millis(u64::from(wait_ms));
    loop {
        control.check("run_actions")?;
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Ok(());
        }
        std::thread::sleep(remaining.min(Duration::from_millis(25)));
    }
}

/// Runs wait step `index` within `remaining_ms` of the batch's budget.
fn run_wait(
    wait_ms: u32,
    remaining_ms: Option<u32>,
    index: usize,
    control: &MutationControl,
) -> Result<(), PlatformError> {
    control.check("run_actions")?;
    match remaining_ms {
        // Leave time for the next step or the final observation.
        Some(remaining_ms) if wait_ms >= remaining_ms => Err(batch_deadline_reached(index)),
        _ => pause(wait_ms, control),
    }
}

/// Runs input step `index` within `remaining_ms` of the batch's budget.
fn run_budgeted_step(
    backend: &dyn PlatformBackend,
    step: &ActionStep,
    point: Option<ResolvedPoint>,
    options: ObservationOptions,
    remaining_ms: Option<u32>,
    index: usize,
    control: &MutationControl,
) -> Result<ActionObservation, PlatformError> {
    control.check("run_actions")?;
    if remaining_ms == Some(0) {
        return Err(batch_deadline_reached(index));
    }
    // When the batch's time is shorter than the step's own `timeout_ms`, a deadline the step
    // reaches is the batch's.
    let batch_limits_step = match step {
        ActionStep::TypeText { timeout_ms, .. } => {
            remaining_ms.is_some_and(|remaining| timeout_ms.is_none_or(|own| remaining < own))
        }
        // An element step has no deadline of its own: one it reaches is the batch's.
        ActionStep::Click { target, .. } | ActionStep::Move { target } => {
            matches!(target, StepPoint::Element(_))
        }
        _ => false,
    };
    run_step(backend, step, point, options, remaining_ms, control).map_err(|error| match error {
        PlatformError::Failed {
            cause: FailureCause::DeadlineReached,
            ..
        } if batch_limits_step => batch_deadline_reached(index),
        other => in_step(index, other),
    })
}

/// Names the step whose element reference was refused, as `steps[i].element_ref`.
fn in_step(index: usize, error: PlatformError) -> PlatformError {
    match error {
        PlatformError::InvalidArgument { argument, reason } if argument == "element_ref" => {
            PlatformError::InvalidArgument {
                argument: format!("steps[{index}].element_ref"),
                reason,
            }
        }
        other => other,
    }
}

/// The display-local pixel a click or move step points at: its resolved position, or the centre
/// of its element's current rectangle, read now through the accessibility backend.
fn step_position(
    backend: &dyn PlatformBackend,
    target: &StepPoint,
    point: Option<ResolvedPoint>,
    budget_ms: Option<u32>,
    control: &MutationControl,
) -> Result<ResolvedPoint, PlatformError> {
    if let Some(point) = point {
        return Ok(point);
    }
    let started = Instant::now();
    let StepPoint::Element(request) = target else {
        return Err(PlatformError::InvalidArgument {
            argument: "point".to_owned(),
            reason: "the step's point was not resolved".to_owned(),
        });
    };
    let bounds = backend.locate_element_controlled(request, control)?;
    // Finding the element can take its own bounded time. Input never starts after the batch's
    // `timeout_ms` has run out while it was found.
    if budget_ms.is_some_and(|budget| started.elapsed() >= Duration::from_millis(budget.into())) {
        return Err(PlatformError::failed(
            FailureCause::DeadlineReached,
            "run_actions",
            "the batch's timeout_ms ran out while the element was found, so nothing was sent",
        ));
    }
    let (x, y) = bounds
        .center()
        .ok_or_else(|| PlatformError::InvalidArgument {
            argument: "element_ref".to_owned(),
            reason: "the element's centre is not on its display, so nothing was sent; observe the window again".to_owned(),
        })?;
    Ok((bounds.display_id, x, y))
}

/// Step `index` could not finish within the batch's `timeout_ms`. Earlier steps may have sent
/// input, so repeating the batch is unsafe.
fn batch_deadline_reached(index: usize) -> PlatformError {
    PlatformError::failed(
        FailureCause::DeadlineReached,
        "run_actions",
        format!(
            "step {index} could not finish within the batch's timeout_ms, so it stopped and later \
             steps were skipped; action.steps shows what each step sent, so observe the target \
             before continuing"
        ),
    )
}

/// Runs one input step. `budget_ms` is what is left of the batch's `timeout_ms`; it caps a
/// `type_text` step's own limit, the only step that runs long.
fn run_step(
    backend: &dyn PlatformBackend,
    step: &ActionStep,
    point: Option<(String, u32, u32)>,
    observation: ObservationOptions,
    budget_ms: Option<u32>,
    control: &MutationControl,
) -> Result<ActionObservation, PlatformError> {
    let missing_point = || PlatformError::InvalidArgument {
        argument: "point".to_owned(),
        reason: "the step's point was not resolved".to_owned(),
    };
    match step {
        ActionStep::Click {
            target,
            button,
            click_count,
            modifiers,
        } => {
            let (display_id, x, y) = step_position(backend, target, point, budget_ms, control)?;
            backend
                .click_mouse_controlled(
                    &MouseClickRequest {
                        display_id,
                        x,
                        y,
                        button: *button,
                        click_count: *click_count,
                        modifiers: modifiers.clone(),
                        duration_ms: 0,
                        observation,
                    },
                    control,
                )
                .map(|result| result.observation)
        }
        ActionStep::Move { target } => {
            let (display_id, x, y) = step_position(backend, target, point, budget_ms, control)?;
            backend
                .move_mouse_controlled(
                    &MouseMoveRequest {
                        display_id,
                        x,
                        y,
                        duration_ms: 0,
                        observation,
                    },
                    control,
                )
                .map(|result| result.observation)
        }
        ActionStep::Scroll {
            delta_x, delta_y, ..
        } => {
            let (display_id, x, y) = point.ok_or_else(missing_point)?;
            backend
                .scroll_mouse_controlled(
                    &MouseScrollRequest {
                        display_id,
                        x,
                        y,
                        delta_x: *delta_x,
                        delta_y: *delta_y,
                        duration_ms: 0,
                        observation,
                    },
                    control,
                )
                .map(|result| result.observation)
        }
        ActionStep::TypeText { text, timeout_ms } => backend
            .type_text_controlled(
                &TextInputRequest {
                    text: text.clone(),
                    // A relative limit: the backend starts it when typing starts, after its input
                    // lock, target check and settle baseline, so those can run past the batch's
                    // deadline before the first keystroke.
                    timeout_ms: match (*timeout_ms, budget_ms) {
                        (Some(own), Some(budget)) => Some(own.min(budget)),
                        (own, budget) => own.or(budget),
                    },
                    observation,
                },
                control,
            )
            .map(|result| result.observation),
        ActionStep::PressKeys { keys } => backend
            .press_keys_controlled(
                &KeyChordRequest {
                    keys: keys.clone(),
                    observation,
                },
                control,
            )
            .map(|result| result.observation),
        ActionStep::Wait { .. } => Err(PlatformError::InvalidArgument {
            argument: "steps".to_owned(),
            reason: "a wait step produces no observation".to_owned(),
        }),
    }
}
