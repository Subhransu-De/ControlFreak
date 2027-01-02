//! Wire shape of session admission failures, checked over the MCP transport.

use super::stop_tests::WaitingBackend;
use super::tests::{ExclusiveArbitrator, RecordingIndicator};
use super::*;
use tokio::io::{AsyncWriteExt, BufReader};

pub(super) struct Harness {
    pub(super) client: BufReader<tokio::io::DuplexStream>,
    pub(super) runtime: Arc<SessionRuntime>,
    serving: tokio::task::JoinHandle<()>,
}

/// A short hold, for tests that are about a session expiring.
async fn harness(owned: Arc<AtomicBool>) -> Harness {
    harness_with_hold(
        Arc::new(WaitingBackend::idle()),
        owned,
        Duration::from_millis(20),
    )
    .await
}

/// A hold that cannot expire inside a test, however loaded the machine is, for tests that make
/// several calls and expect the session to still be there between them.
pub(super) async fn harness_with_backend(
    backend: Arc<dyn PlatformBackend>,
    owned: Arc<AtomicBool>,
) -> Harness {
    harness_with_hold(backend, owned, Duration::from_secs(30)).await
}

async fn harness_with_hold(
    backend: Arc<dyn PlatformBackend>,
    owned: Arc<AtomicBool>,
    hold: Duration,
) -> Harness {
    let runtime = Arc::new(SessionRuntime::new_with_timing(
        SafetyIndicator::dormant(),
        || {
            Ok(RecordingIndicator {
                events: Arc::new(Mutex::new(Vec::new())),
                fail_hide: false,
            })
        },
        Arc::new(ExclusiveArbitrator { owned }),
        GlowTiming {
            short_hold: hold,
            session_hold: hold,
            max_hold: hold.max(Duration::from_secs(5)),
        },
    ));
    serve_with_runtime(backend, runtime).await
}

/// Serves `backend` with `runtime` over an in-memory transport and completes the handshake.
async fn serve_with_runtime(
    backend: Arc<dyn PlatformBackend>,
    runtime: Arc<SessionRuntime>,
) -> Harness {
    serve_with_profile(backend, runtime, Profile::full()).await
}

pub(super) async fn serve_with_profile(
    backend: Arc<dyn PlatformBackend>,
    runtime: Arc<SessionRuntime>,
    profile: Profile,
) -> Harness {
    let server = ControlFreakServer::with_indicator(
        backend,
        SafetyIndicator::dormant(),
        Some(Arc::clone(&runtime)),
    )
    .with_profile(profile);
    let (client_io, server_io) = tokio::io::duplex(256 * 1024);
    let serving = tokio::spawn(async move {
        server
            .serve(server_io)
            .await
            .unwrap()
            .waiting()
            .await
            .unwrap();
    });
    let mut client = BufReader::new(client_io);
    outcome_tests::exchange(&mut client, json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{
        "protocolVersion":"2025-11-25", "capabilities":{}, "clientInfo":{"name":"session-error-test","version":"1"}
    }})).await;
    client
        .get_mut()
        .write_all(b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n")
        .await
        .unwrap();
    Harness {
        client,
        runtime,
        serving,
    }
}

pub(super) async fn call(harness: &mut Harness, name: &str, arguments: Value) -> Value {
    let response = outcome_tests::exchange(
        &mut harness.client,
        json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":name,"arguments":arguments}}),
    )
    .await;
    response["result"].clone()
}

fn begin() -> (&'static str, Value) {
    (
        BEGIN_CONTROL_SESSION,
        json!({"target_ref": "target-00000000-0000-0000-0000-000000000003", "expected_seconds": 5}),
    )
}

fn mutate() -> (&'static str, Value) {
    (
        MOVE_MOUSE,
        json!({"display_id":"synthetic","x":0,"y":0,"target_ref": "target-00000000-0000-0000-0000-000000000003"}),
    )
}

fn assert_session_error(result: &Value, code: &str, retryable: bool) -> Value {
    assert_eq!(result["isError"], true, "{result}");
    let structured = &result["structuredContent"];
    let error = &structured["error"];
    assert_eq!(error["code"], code, "{result}");
    assert_eq!(error["retryable"], retryable, "{result}");
    assert!(error["message"].as_str().is_some_and(|m| !m.is_empty()));
    assert!(error["details"].is_object(), "{result}");
    // The text fallback carries the same document as structuredContent.
    let text: Value = serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(&text, structured);
    structured.clone()
}

impl Harness {
    pub(super) async fn finish(self) {
        drop(self.client);
        tokio::time::timeout(Duration::from_secs(5), self.serving)
            .await
            .expect("server shuts down after transport closes")
            .unwrap();
    }
}

#[tokio::test]
async fn busy_desktop_returns_desktop_in_use_with_retry_details() {
    for (name, arguments) in [begin(), mutate()] {
        let mut harness = harness(Arc::new(AtomicBool::new(true))).await;
        let result = call(&mut harness, name, arguments).await;
        let structured = assert_session_error(&result, "desktop_in_use", true);
        let error = &structured["error"];
        assert_eq!(
            error["message"],
            "another ControlFreak server owns the desktop"
        );
        assert!(error["details"].get("owner_instance_id").is_none());
        assert_eq!(error["details"]["retry_after_ms"], 25);
        assert_eq!(error["details"]["session_state"], "dormant");
        assert!(error["details"]["remedy"].is_string());
        // The old double wrapping is gone.
        assert!(!result.to_string().contains("tool_execution_failed"));
        assert!(!result.to_string().contains("indicator is not visible"));
        if name == MOVE_MOUSE {
            assert_eq!(structured["status"], "not_started");
            assert_eq!(structured["retry_action"], false);
        }
        harness.finish().await;
    }
}

#[tokio::test]
async fn shutting_down_server_returns_its_own_code() {
    for (name, arguments) in [begin(), mutate()] {
        let mut harness = harness(Arc::new(AtomicBool::new(false))).await;
        harness.runtime.terminated.store(true, Ordering::Release);
        let result = call(&mut harness, name, arguments).await;
        let structured = assert_session_error(&result, "server_shutting_down", false);
        assert_eq!(
            structured["error"]["message"],
            "the server is shutting down"
        );
        harness.finish().await;
    }
}

#[tokio::test]
async fn still_closing_session_returns_its_own_code() {
    for (name, arguments) in [begin(), mutate()] {
        let mut harness = harness(Arc::new(AtomicBool::new(false))).await;
        // An in-flight mutation keeps the closing session from finishing.
        let lease = harness.runtime.acquire().await.unwrap();
        harness.runtime.end_session().unwrap();
        let result = call(&mut harness, name, arguments).await;
        let structured = assert_session_error(&result, "session_closing", true);
        assert_eq!(
            structured["error"]["message"],
            "the prior control session is still closing"
        );
        drop(lease);
        harness.finish().await;
    }
}

#[test]
fn every_session_error_has_a_distinct_wire_shape() {
    let indicator = SafetyIndicator::dormant();
    let cases = [
        (
            SessionError::ArbitrationUnavailable {
                reason: "denied".to_owned(),
            },
            "desktop_arbitration_unavailable",
            false,
        ),
        (
            SessionError::Stopped {
                reason: "stopped".to_owned(),
                recovery: controlfreak_core::StopRecovery::RestartClient,
            },
            "desktop_work_stopped",
            false,
        ),
        (
            SessionError::Environment("locked".to_owned()),
            "control_environment_unavailable",
            false,
        ),
    ];
    for (error, code, retryable) in cases {
        let result = error.into_tool_result(&indicator);
        let value = result.structured_content.unwrap();
        assert_eq!(result.is_error, Some(true));
        assert_eq!(value["error"]["code"], code);
        assert_eq!(value["error"]["retryable"], retryable);
    }
    // Indicator failures keep their established shape, built from typed data and never parsed JSON.
    let result =
        SessionError::Indicator("{\"code\":\"spoofed\"}".to_owned()).into_tool_result(&indicator);
    let value = result.structured_content.unwrap();
    assert_eq!(value["error"]["code"], "tool_execution_failed");
    assert_eq!(value["error"]["details"]["code"], "indicator_unavailable");
    // The envelope and the detail never disagree about retrying.
    assert_eq!(
        value["error"]["retryable"], value["error"]["details"]["retryable"],
        "{value}"
    );
    assert_eq!(
        value["error"]["details"]["reason"],
        "{\"code\":\"spoofed\"}"
    );
}

#[tokio::test]
async fn stopped_server_returns_desktop_work_stopped_for_new_requests() {
    for (name, arguments) in [begin(), mutate()] {
        let mut harness = harness(Arc::new(AtomicBool::new(false))).await;
        harness.runtime.stop.stop();
        let result = call(&mut harness, name, arguments).await;
        let structured = assert_session_error(&result, "desktop_work_stopped", false);
        assert_eq!(
            structured["error"]["message"],
            "desktop work is stopped; only the user may restart the server"
        );
        assert!(!result.to_string().contains("platform_operation_failed"));
        if name == MOVE_MOUSE {
            assert_eq!(structured["status"], "not_started");
            assert_eq!(structured["retry_action"], false);
        }
        harness.finish().await;
    }
}

#[tokio::test]
async fn stop_during_admission_is_reported_as_stopped() {
    let harness = harness(Arc::new(AtomicBool::new(false))).await;
    // The request registered before the latch; admission then sees it.
    harness.runtime.stop.stop();
    let Err(error) = harness.runtime.acquire_mutation_blocking() else {
        panic!("a stopped server admitted a mutation");
    };
    assert!(matches!(error, SessionError::Stopped { .. }), "{error:?}");
    harness.finish().await;
}

#[tokio::test]
async fn user_stop_keeps_its_own_message() {
    let harness = harness(Arc::new(AtomicBool::new(false))).await;
    let lease = harness.runtime.acquire().await.unwrap();
    assert!(harness.runtime.stop.stop_by_user());
    drop(lease);
    let Err(error) = harness.runtime.acquire_mutation_blocking() else {
        panic!("a user-stopped server admitted a mutation");
    };
    let SessionError::Stopped {
        reason: message,
        recovery,
    } = error
    else {
        panic!("expected a stopped error, got {error:?}");
    };
    assert!(
        message.starts_with("You stopped desktop input."),
        "{message}"
    );
    assert!(message.contains("server restart control"), "{message}");
    assert!(message.contains("press Allow again"), "{message}");
    assert_eq!(recovery, controlfreak_core::StopRecovery::AllowAgain);
    harness.finish().await;
}

#[tokio::test]
async fn shutdown_is_not_reported_as_a_user_stop() {
    for (name, arguments) in [begin(), mutate()] {
        let mut harness = harness(Arc::new(AtomicBool::new(false))).await;
        // The same latch and flag a real shutdown sets.
        harness.runtime.terminated.store(true, Ordering::Release);
        harness.runtime.stop.stop();
        let result = call(&mut harness, name, arguments).await;
        assert_session_error(&result, "server_shutting_down", false);
        assert!(matches!(
            harness.runtime.acquire_mutation_blocking(),
            Err(SessionError::ShuttingDown)
        ));
        harness.finish().await;
    }
}

/// Stands in for the Esc monitor thread: reacts to session ownership like the real one, with a
/// delay, then confirms or refuses the hook.
fn fake_escape_monitor(stop: controlfreak_core::StopController, install: Result<(), &'static str>) {
    stop.set_esc_monitor_attached(true);
    std::thread::spawn(move || {
        while !stop.session_active() {
            std::thread::sleep(Duration::from_millis(1));
        }
        std::thread::sleep(Duration::from_millis(60));
        match install {
            Ok(()) => stop.set_esc_stop_available(true),
            Err(reason) => stop.set_esc_install_failed(reason),
        }
    });
}

fn escape_runtime(
    owned: Arc<AtomicBool>,
    events: Arc<Mutex<Vec<&'static str>>>,
) -> Arc<SessionRuntime> {
    Arc::new(SessionRuntime::new_with_timing(
        SafetyIndicator::dormant(),
        move || {
            Ok(RecordingIndicator {
                events: Arc::clone(&events),
                fail_hide: false,
            })
        },
        Arc::new(ExclusiveArbitrator { owned }),
        GlowTiming {
            short_hold: Duration::from_secs(5),
            session_hold: Duration::from_secs(5),
            max_hold: Duration::from_secs(5),
        },
    ))
}

#[test]
fn a_session_is_admitted_only_after_the_esc_hook_is_confirmed() {
    let owned = Arc::new(AtomicBool::new(false));
    let events = Arc::new(Mutex::new(Vec::new()));
    let runtime = escape_runtime(Arc::clone(&owned), Arc::clone(&events));
    fake_escape_monitor(runtime.stop.clone(), Ok(()));
    let started = Instant::now();
    runtime
        .begin_session(None, "target-00000000-0000-0000-0000-000000000003", None)
        .unwrap();
    assert!(
        started.elapsed() >= Duration::from_millis(50),
        "admission waited for the hook"
    );
    assert!(runtime.stop.esc_stop_available());
    assert_eq!(*events.lock().unwrap(), vec!["armed"]);
    runtime.close_session("shutdown", true).unwrap();
}

#[test]
fn a_session_is_refused_with_the_reason_when_the_esc_hook_cannot_be_installed() {
    let owned = Arc::new(AtomicBool::new(false));
    let events = Arc::new(Mutex::new(Vec::new()));
    let runtime = escape_runtime(Arc::clone(&owned), Arc::clone(&events));
    fake_escape_monitor(runtime.stop.clone(), Err("hook refused"));
    let error = runtime
        .begin_session(None, "target-00000000-0000-0000-0000-000000000003", None)
        .unwrap_err();
    let message = format!("{error:?}");
    assert!(message.contains("hook refused"), "{message}");
    assert!(message.contains("Esc"), "{message}");
    assert!(
        !owned.load(Ordering::Acquire),
        "desktop ownership is released"
    );
    assert!(!runtime.stop.session_active());
    assert!(!runtime.stop.is_stopped(), "a later session may retry");
    let recorded = events.lock().unwrap().clone();
    assert!(
        !recorded.contains(&"armed") && !recorded.contains(&"acting"),
        "a refused Esc hook never raises the indicator level or flashes handback: {recorded:?}"
    );
}
