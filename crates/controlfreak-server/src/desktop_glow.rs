use std::{
    collections::HashMap,
    ffi::OsString,
    fs::{File, OpenOptions},
    io::{self, BufRead, BufReader, Write},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
        mpsc,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use controlfreak_core::{MutationControl, StopController};
use controlfreak_mcp::{ActivityIndicator, IndicatorHealth, IndicatorLevel};
use controlfreak_platform::{ManagedChild, Mark, SessionSignals};

const TEST_DISABLE_ENV: &str = "CONTROLFREAK_DISABLE_DESKTOP_GLOW_FOR_TESTS";
const STARTUP_TIMEOUT: Duration = Duration::from_secs(20);
const COMMAND_TIMEOUT: Duration = Duration::from_secs(15);
const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(2);
const HEARTBEAT_TIMEOUT: Duration = Duration::from_secs(5);
const PROCESS_EXIT_TIMEOUT: Duration = Duration::from_secs(3);
/// How often the actor looks at the helper while a lamp is shown or a command is in flight.
const ACTOR_POLL: Duration = Duration::from_millis(50);
/// While the lamp is hidden and nothing is pending the actor only waits for a request; this is
/// how soon it notices that an idle helper died.
const ACTOR_IDLE_POLL: Duration = Duration::from_millis(500);
static NEXT_GENERATION: AtomicU64 = AtomicU64::new(1);

/// Whether debug builds under test run without the desktop indicator.
pub(crate) fn disabled_for_tests() -> bool {
    cfg!(debug_assertions) && std::env::var_os(TEST_DISABLE_ENV).is_some()
}

/// How long the actor waits for the helper before it looks again.
fn actor_poll(lamp_visible: bool, pending: bool, shutting_down: bool) -> Duration {
    if lamp_visible || pending || shutting_down {
        ACTOR_POLL
    } else {
        ACTOR_IDLE_POLL
    }
}

/// Whether a level change must wait for the helper's acknowledgement. Moving to `Acting` always
/// does: the acknowledgement authorizes input. The first level of a session does too, so the
/// lamp is on screen when the session starts. Settling back to `Armed` while the lamp is already
/// shown is only a visual change, so it is sent without a second round trip.
fn level_needs_acknowledgement(level: IndicatorLevel, lamp_shown: bool) -> bool {
    !(matches!(level, IndicatorLevel::Armed) && lamp_shown)
}

/// Owns one hidden, reusable desktop-glow actor for an MCP server.
pub(crate) struct DesktopGlow {
    /// Whether the lamp was on screen at the last acknowledged level.
    lamp_shown: bool,
    actor: Option<GlowActor>,
    /// Acknowledged levels, read by the session tab to say whether the agent is acting.
    signals: Arc<SessionSignals>,
    health: Arc<Mutex<IndicatorHealth>>,
    cancellation: MutationControl,
    containment: (&'static str, Option<String>),
    draining: Option<JoinHandle<()>>,
    // Terminal actor panic only; helper termination errors are retried by the actor.
    shutdown_failure: Option<String>,
}

struct GlowActor {
    sender: mpsc::SyncSender<ActorRequest>,
    thread: Option<JoinHandle<()>>,
}

enum ActorRequest {
    Command {
        command: GlowCommand,
        reply: mpsc::SyncSender<Result<(), String>>,
    },
    Shutdown {
        reply: mpsc::SyncSender<Result<(), String>>,
    },
    /// Decoration around what an action touched. Nobody waits for it.
    Mark(Mark),
}

enum GlowCommand {
    Level(IndicatorLevel),
    Hide,
}

enum ProcessEvent {
    Line(io::Result<String>),
    StdoutClosed,
}

struct PendingCommand {
    expected: &'static str,
    deadline: Instant,
    reply: Option<mpsc::SyncSender<Result<(), String>>>,
    shutdown: bool,
}

struct ActorProcess {
    child: ManagedChild,
    stdin: File,
    events: mpsc::Receiver<ProcessEvent>,
    stderr_lines: Arc<Mutex<Vec<String>>>,
    stdout_reader: Option<JoinHandle<()>>,
    stderr_reader: Option<JoinHandle<()>>,
}

impl DesktopGlow {
    pub(crate) fn start(
        elevated: bool,
        stop: StopController,
        signals: Arc<SessionSignals>,
    ) -> Result<Self, String> {
        let health = Arc::new(Mutex::new(IndicatorHealth::Healthy));
        let cancellation = MutationControl::default();
        if disabled_for_tests() {
            return Ok(Self {
                lamp_shown: false,
                actor: None,
                signals,
                draining: None,
                shutdown_failure: None,
                health,
                cancellation,
                containment: (
                    "unavailable",
                    Some("desktop glow is disabled for tests".to_owned()),
                ),
            });
        }

        let generation = next_generation();
        let process = spawn_glow_process(generation).map_err(|error| {
            record_glow_error(&error);
            error.to_string()
        })?;
        let process = await_startup(process, generation).map_err(|error| {
            record_glow_error(&error);
            error.to_string()
        })?;
        let containment = process.child.containment();
        let (sender, receiver) = mpsc::sync_channel(16);
        let health_for_actor = Arc::clone(&health);
        let cancellation_for_actor = cancellation.clone();
        let actor = thread::Builder::new()
            .name("controlfreak-glow-actor".to_owned())
            .spawn(move || {
                actor_loop(
                    process,
                    generation,
                    &receiver,
                    &health_for_actor,
                    &cancellation_for_actor,
                    elevated,
                    &stop,
                );
            })
            .map_err(|error| format!("desktop glow actor could not start: {error}"))?;
        // A full queue or a stopped actor drops the mark: an action never waits for its picture.
        let marks = sender.clone();
        signals.draw_marks_with(move |mark| {
            let _ = marks.try_send(ActorRequest::Mark(mark));
        });
        Ok(Self {
            lamp_shown: false,
            draining: None,
            shutdown_failure: None,
            signals,
            actor: Some(GlowActor {
                sender,
                thread: Some(actor),
            }),
            health,
            cancellation,
            containment,
        })
    }

    fn finish_shutdown(&mut self, result: Result<(), String>) -> Result<(), String> {
        let result = finish_actor_shutdown(&mut self.draining, result);
        if self.draining.is_none() {
            self.shutdown_failure = result.as_ref().err().cloned();
        }
        result
    }

    /// Sends `command` to the helper. With `wait`, returns once the helper acknowledged it;
    /// without, once it is queued: the helper handles commands in order, and a failure marks it
    /// unhealthy, which the next level change or hide reports.
    fn command(&self, command: GlowCommand, wait: bool) -> Result<(), String> {
        if self.draining.is_some() || self.shutdown_failure.is_some() {
            return Err("desktop glow actor is still draining".to_owned());
        }
        let Some(actor) = self.actor.as_ref() else {
            return Ok(());
        };
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        actor
            .sender
            .send(ActorRequest::Command {
                command,
                reply: reply_tx,
            })
            .map_err(|error| format!("desktop glow actor stopped: {error}"))?;
        if !wait {
            return Ok(());
        }
        reply_rx
            .recv_timeout(COMMAND_TIMEOUT + Duration::from_secs(1))
            .map_err(|error| format!("desktop glow command reply timed out: {error}"))?
    }
}

impl ActivityIndicator for DesktopGlow {
    fn set_level(&mut self, level: IndicatorLevel) -> Result<(), String> {
        let wait = level_needs_acknowledgement(level, self.lamp_shown);
        self.command(GlowCommand::Level(level), wait)?;
        self.lamp_shown = true;
        self.signals
            .set_acting(matches!(level, IndicatorLevel::Acting));
        Ok(())
    }

    fn hide(&mut self) -> Result<(), String> {
        self.signals.clear();
        self.lamp_shown = false;
        self.command(GlowCommand::Hide, true)
    }

    fn shutdown(&mut self) -> Result<(), String> {
        if let Some(reason) = &self.shutdown_failure {
            return Err(reason.clone());
        }
        if self.draining.is_some() {
            return self.finish_shutdown(Ok(()));
        }
        let Some(mut actor) = self.actor.take() else {
            return Ok(());
        };
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        let send = actor
            .sender
            .send(ActorRequest::Shutdown { reply: reply_tx })
            .map_err(|error| format!("desktop glow actor stopped before shutdown: {error}"));
        let result = send.and_then(|()| {
            reply_rx
                .recv_timeout(COMMAND_TIMEOUT + PROCESS_EXIT_TIMEOUT)
                .map_err(|error| format!("desktop glow shutdown timed out: {error}"))?
        });
        self.draining = actor.thread.take();
        self.finish_shutdown(result)
    }

    fn health(&self) -> IndicatorHealth {
        self.health
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    fn mutation_control(&self) -> MutationControl {
        self.cancellation.clone()
    }

    fn containment(&self) -> (&'static str, Option<String>) {
        self.containment.clone()
    }
}

impl Drop for DesktopGlow {
    fn drop(&mut self) {
        let _ = self.shutdown();
    }
}

fn finish_actor_shutdown(
    thread: &mut Option<JoinHandle<()>>,
    result: Result<(), String>,
) -> Result<(), String> {
    let Some(handle) = thread.as_ref() else {
        return result;
    };
    if result.is_err() && !handle.is_finished() {
        return result;
    }
    let deadline = Instant::now() + PROCESS_EXIT_TIMEOUT;
    while !handle.is_finished() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(20));
    }
    if handle.is_finished() {
        thread
            .take()
            .expect("actor handle is present")
            .join()
            .map_err(|_| "desktop glow actor panicked before confirming helper exit".to_owned())
    } else {
        Err("desktop glow actor is still draining after bounded shutdown".to_owned())
    }
}

#[allow(clippy::too_many_lines)]
fn actor_loop(
    mut process: ActorProcess,
    generation: u64,
    requests: &mpsc::Receiver<ActorRequest>,
    health: &Mutex<IndicatorHealth>,
    cancellation: &MutationControl,
    elevated: bool,
    stop: &StopController,
) {
    let mut sequence = 1_u64;
    let mut pending = HashMap::<u64, PendingCommand>::new();
    let mut visible = false;
    let mut next_heartbeat = Instant::now() + HEARTBEAT_INTERVAL;
    let mut shutdown_requested = false;
    let mut shutdown_acknowledged = false;
    let mut warning_sent = false;
    let mut cut_sent = false;
    let mut deferred = None;

    loop {
        while let Some(request) = deferred.take().or_else(|| requests.try_recv().ok()) {
            match request {
                ActorRequest::Command { command, reply } => {
                    if !matches!(current_health(health), IndicatorHealth::Healthy) {
                        let _ = reply.send(Err("desktop glow helper is unhealthy".to_owned()));
                        continue;
                    }
                    let (wire_command, expected) = match (command, elevated) {
                        (GlowCommand::Level(IndicatorLevel::Armed), false) => {
                            ("LEVEL ARMED", "ARMED")
                        }
                        (GlowCommand::Level(IndicatorLevel::Acting), false) => {
                            ("LEVEL ACTING", "ACTING")
                        }
                        (GlowCommand::Level(IndicatorLevel::Armed), true) => {
                            ("LEVEL ELEVATED_ARMED", "ELEVATED_ARMED")
                        }
                        (GlowCommand::Level(IndicatorLevel::Acting), true) => {
                            ("LEVEL ELEVATED_ACTING", "ELEVATED_ACTING")
                        }
                        (GlowCommand::Hide, _) => ("HIDE", "HIDDEN"),
                    };
                    if let Err(error) =
                        send_command(&mut process.stdin, generation, sequence, wire_command)
                    {
                        let reason = format!("desktop glow command write failed: {error}");
                        mark_unhealthy(health, cancellation, reason.clone());
                        let _ = reply.send(Err(reason));
                    } else {
                        pending.insert(
                            sequence,
                            PendingCommand {
                                expected,
                                deadline: Instant::now() + COMMAND_TIMEOUT,
                                reply: Some(reply),
                                shutdown: false,
                            },
                        );
                        sequence = sequence.wrapping_add(1);
                    }
                }
                ActorRequest::Mark(mark) => {
                    // The helper does not answer a mark, so it takes no sequence number.
                    if visible
                        && matches!(current_health(health), IndicatorHealth::Healthy)
                        && let Err(error) =
                            send_command(&mut process.stdin, generation, 0, &format!("MARK {mark}"))
                    {
                        mark_unhealthy(
                            health,
                            cancellation,
                            format!("desktop glow mark write failed: {error}"),
                        );
                    }
                }
                ActorRequest::Shutdown { reply } => {
                    shutdown_requested = true;
                    if matches!(current_health(health), IndicatorHealth::Healthy) {
                        if let Err(error) =
                            send_command(&mut process.stdin, generation, sequence, "SHUTDOWN")
                        {
                            let _ = reply
                                .send(Err(format!("desktop glow shutdown write failed: {error}")));
                        } else {
                            pending.insert(
                                sequence,
                                PendingCommand {
                                    expected: "STOPPED",
                                    deadline: Instant::now() + COMMAND_TIMEOUT,
                                    reply: Some(reply),
                                    shutdown: true,
                                },
                            );
                            sequence = sequence.wrapping_add(1);
                        }
                    } else {
                        let result = stop_process_bounded(&mut process);
                        let failed = result.is_err();
                        let _ = reply.send(result);
                        if failed {
                            drain_until_stopped(|| stop_process_bounded(&mut process));
                        }
                        return;
                    }
                }
            }
        }

        let poll = actor_poll(visible, !pending.is_empty(), shutdown_requested);
        match next_process_event(&process, requests, pending.is_empty(), poll, &mut deferred) {
            Ok(ProcessEvent::Line(Ok(line))) => match parse_marker(&line) {
                Ok(marker) if marker.generation != generation => {}
                Ok(marker) => {
                    if let Some(command) = pending.remove(&marker.sequence) {
                        if marker.state == command.expected {
                            if let Some(shown) = lamp_shown_after(&marker.state) {
                                visible = shown;
                            }
                            next_heartbeat = Instant::now() + HEARTBEAT_INTERVAL;
                            shutdown_acknowledged |= command.shutdown;
                            if let Some(reply) = command.reply {
                                let _ = reply.send(Ok(()));
                            }
                        } else {
                            let reason = format!(
                                "desktop glow returned '{}' while waiting for '{}'",
                                marker.state, command.expected
                            );
                            mark_unhealthy(health, cancellation, reason.clone());
                            if let Some(reply) = command.reply {
                                let _ = reply.send(Err(reason));
                            }
                        }
                    }
                }
                Err(reason) => mark_unhealthy(health, cancellation, reason),
            },
            Ok(ProcessEvent::Line(Err(error))) => mark_unhealthy(
                health,
                cancellation,
                format!("desktop glow stdout read failed: {error}"),
            ),
            Ok(ProcessEvent::StdoutClosed) => mark_unhealthy(
                health,
                cancellation,
                "desktop glow stdout closed before child exit".to_owned(),
            ),
            Err(mpsc::RecvTimeoutError::Disconnected) => mark_unhealthy(
                health,
                cancellation,
                "desktop glow output observers stopped".to_owned(),
            ),
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }

        if let Ok(Some(status)) = process.child.try_wait() {
            mark_dead(
                health,
                cancellation,
                format!("desktop glow helper exited with {status}"),
            );
            fail_pending(&mut pending, "desktop glow helper exited");
            join_readers(&mut process);
            return;
        }

        let now = Instant::now();
        let expired: Vec<u64> = pending
            .iter()
            .filter_map(|(sequence, command)| (now >= command.deadline).then_some(*sequence))
            .collect();
        for sequence in expired {
            if let Some(command) = pending.remove(&sequence) {
                let reason = format!(
                    "desktop glow did not acknowledge '{}' before its deadline; {}",
                    command.expected,
                    failure_context(&mut process)
                );
                mark_unhealthy(health, cancellation, reason.clone());
                if let Some(reply) = command.reply {
                    let _ = reply.send(Err(reason));
                }
            }
        }

        // The user's stop cuts the line that is still on screen; the next session draws a new one.
        cut_sent &= visible;
        if visible
            && !cut_sent
            && !shutdown_requested
            && stop.user_may_rearm()
            && matches!(current_health(health), IndicatorHealth::Healthy)
        {
            cut_sent = true;
            if let Err(error) = watch_command(
                &mut process.stdin,
                generation,
                (&mut sequence, &mut pending),
                ("TONE CUT", "TONE_CUT"),
                now + COMMAND_TIMEOUT,
            ) {
                mark_unhealthy(
                    health,
                    cancellation,
                    format!("desktop glow tone write failed: {error}"),
                );
            }
        }

        // Once input may still be held, the line turns amber until the helper exits. The stop
        // latch never clears, so one acknowledged tone per helper is enough.
        if !warning_sent
            && !shutdown_requested
            && stop.status() == "cleanup_failed"
            && matches!(current_health(health), IndicatorHealth::Healthy)
        {
            warning_sent = true;
            if let Err(error) = watch_command(
                &mut process.stdin,
                generation,
                (&mut sequence, &mut pending),
                ("TONE WARNING", "TONE_WARNING"),
                now + COMMAND_TIMEOUT,
            ) {
                mark_unhealthy(
                    health,
                    cancellation,
                    format!("desktop glow tone write failed: {error}"),
                );
            }
        }

        if visible
            && pending.is_empty()
            && now >= next_heartbeat
            && matches!(current_health(health), IndicatorHealth::Healthy)
            && let Err(error) = watch_command(
                &mut process.stdin,
                generation,
                (&mut sequence, &mut pending),
                ("PING", "PONG"),
                now + HEARTBEAT_TIMEOUT,
            )
        {
            mark_unhealthy(
                health,
                cancellation,
                format!("desktop glow heartbeat write failed: {error}"),
            );
        }

        if shutdown_requested
            && (shutdown_acknowledged
                || !matches!(current_health(health), IndicatorHealth::Healthy))
        {
            drain_until_stopped(|| stop_process_bounded(&mut process));
            return;
        }
    }
}

/// Whether the lamp is on after the helper acknowledges `state`, or `None` when that
/// acknowledgement leaves it as it was. Heartbeats and tone changes must not stop the heartbeat
/// that watches a visible lamp.
fn lamp_shown_after(state: &str) -> Option<bool> {
    match state {
        "ARMED" | "ACTING" | "ELEVATED_ARMED" | "ELEVATED_ACTING" => Some(true),
        "HIDDEN" | "STOPPED" => Some(false),
        _ => None,
    }
}

/// Waits for the next helper event. While no acknowledgement is pending, the wait is on new
/// requests instead, so a command is written to the helper as soon as it arrives rather than
/// after the current poll interval. A request that ends the wait is returned through `deferred`.
fn next_process_event(
    process: &ActorProcess,
    requests: &mpsc::Receiver<ActorRequest>,
    idle: bool,
    poll: Duration,
    deferred: &mut Option<ActorRequest>,
) -> Result<ProcessEvent, mpsc::RecvTimeoutError> {
    if idle {
        match requests.recv_timeout(poll) {
            Ok(request) => *deferred = Some(request),
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            // Without a requester, keep observing the helper at the normal interval.
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                return process.events.recv_timeout(poll);
            }
        }
        return process.events.try_recv().map_err(|error| match error {
            mpsc::TryRecvError::Empty => mpsc::RecvTimeoutError::Timeout,
            mpsc::TryRecvError::Disconnected => mpsc::RecvTimeoutError::Disconnected,
        });
    }
    process.events.recv_timeout(poll)
}

fn await_startup(mut process: ActorProcess, generation: u64) -> io::Result<ActorProcess> {
    let deadline = Instant::now() + STARTUP_TIMEOUT;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        match process.events.recv_timeout(remaining) {
            Ok(ProcessEvent::Line(Ok(line))) => {
                let marker = parse_marker(&line)
                    .map_err(|reason| io::Error::new(io::ErrorKind::InvalidData, reason))?;
                if marker.generation == generation
                    && marker.sequence == 0
                    && marker.state == "HIDDEN"
                {
                    return Ok(process);
                }
            }
            Ok(ProcessEvent::Line(Err(error))) => {
                let context = stop_and_describe_startup_failure(&mut process);
                return Err(io::Error::new(
                    error.kind(),
                    format!("desktop glow stdout read failed: {error}; {context}"),
                ));
            }
            Ok(ProcessEvent::StdoutClosed) | Err(mpsc::RecvTimeoutError::Disconnected) => {
                let context = stop_and_describe_startup_failure(&mut process);
                return Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    format!("desktop glow output closed during startup; {context}"),
                ));
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                let context = stop_and_describe_startup_failure(&mut process);
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!("desktop glow did not report correlated HIDDEN startup: {context}"),
                ));
            }
        }
    }
}

fn stop_and_describe_startup_failure(process: &mut ActorProcess) -> String {
    let stop_error = stop_process_bounded(process).err();
    let context = failure_context(process);
    stop_error.map_or(context.clone(), |error| {
        format!("{context}; cleanup error: {error}")
    })
}

struct Marker {
    generation: u64,
    sequence: u64,
    state: String,
}

fn parse_marker(line: &str) -> Result<Marker, String> {
    let fields: Vec<&str> = line.split_ascii_whitespace().collect();
    if fields.len() != 4 || fields[0] != "CFP/1" {
        return Err(format!(
            "desktop glow returned malformed protocol line {line:?}"
        ));
    }
    let generation = fields[1]
        .parse::<u64>()
        .map_err(|error| format!("desktop glow generation was invalid: {error}"))?;
    let sequence = fields[2]
        .parse::<u64>()
        .map_err(|error| format!("desktop glow sequence was invalid: {error}"))?;
    Ok(Marker {
        generation,
        sequence,
        state: fields[3].to_owned(),
    })
}

fn send_command(
    stdin: &mut impl Write,
    generation: u64,
    sequence: u64,
    command: &str,
) -> io::Result<()> {
    writeln!(stdin, "CFP/1 {generation} {sequence} {command}")?;
    stdin.flush()
}

/// Sends a command the actor issues on its own, such as a heartbeat or a tone change, and waits
/// for `expected` until `deadline`. A failed write leaves nothing pending and is returned, so the
/// caller can report the helper as lost instead of retrying silently.
fn watch_command(
    stdin: &mut impl Write,
    generation: u64,
    (sequence, pending): (&mut u64, &mut HashMap<u64, PendingCommand>),
    (command, expected): (&str, &'static str),
    deadline: Instant,
) -> io::Result<()> {
    send_command(stdin, generation, *sequence, command)?;
    pending.insert(
        *sequence,
        PendingCommand {
            expected,
            deadline,
            reply: None,
            shutdown: false,
        },
    );
    *sequence = sequence.wrapping_add(1);
    Ok(())
}

fn mark_unhealthy(health: &Mutex<IndicatorHealth>, cancellation: &MutationControl, reason: String) {
    let mut current = health
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if matches!(*current, IndicatorHealth::Healthy) {
        *current = IndicatorHealth::Unhealthy(reason);
        cancellation.cancel();
    }
}

fn mark_dead(health: &Mutex<IndicatorHealth>, cancellation: &MutationControl, reason: String) {
    *health
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = IndicatorHealth::Dead(reason);
    cancellation.cancel();
}

fn current_health(health: &Mutex<IndicatorHealth>) -> IndicatorHealth {
    health
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
}

fn fail_pending(pending: &mut HashMap<u64, PendingCommand>, reason: &str) {
    for (_, command) in pending.drain() {
        if let Some(reply) = command.reply {
            let _ = reply.send(Err(reason.to_owned()));
        }
    }
}

// Keep the process and pipe handles in the actor until exit is confirmed.
// Callers wait only for the bounded shutdown attempt and can retry later. The retries back off
// and give up after a bound, so a helper that cannot be stopped does not keep a thread spinning
// for the life of the server; the failure is logged to stderr.
fn drain_until_stopped(stop: impl FnMut() -> Result<(), String>) {
    drain_with(controlfreak_core::Backoff::TEARDOWN, stop, thread::sleep);
}

fn drain_with(
    backoff: controlfreak_core::Backoff,
    stop: impl FnMut() -> Result<(), String>,
    sleep: impl FnMut(Duration),
) {
    if let Err(reason) = controlfreak_core::retry_with_backoff(backoff, stop, sleep) {
        record_glow_event(&format!("shutdown gave up: {reason}"));
        eprintln!(
            "{}",
            serde_json::json!({"event": "desktop_glow_shutdown_gave_up", "reason": reason})
        );
    }
}

fn stop_process_bounded(process: &mut ActorProcess) -> Result<(), String> {
    if process.child.try_wait().ok().flatten().is_none() {
        process
            .child
            .terminate()
            .map_err(|error| format!("desktop glow helper could not be terminated: {error}"))?;
    }
    let deadline = Instant::now() + PROCESS_EXIT_TIMEOUT;
    loop {
        match process.child.try_wait() {
            Ok(Some(_)) => {
                join_readers(process);
                return Ok(());
            }
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(20)),
            Ok(None) => {
                return Err("desktop glow helper did not exit after bounded termination".to_owned());
            }
            Err(error) => {
                return Err(format!(
                    "desktop glow exit status could not be confirmed: {error}"
                ));
            }
        }
    }
}

fn join_readers(process: &mut ActorProcess) {
    if let Some(reader) = process.stdout_reader.take() {
        let _ = reader.join();
    }
    if let Some(reader) = process.stderr_reader.take() {
        let _ = reader.join();
    }
}

fn failure_context(process: &mut ActorProcess) -> String {
    let status = process.child.try_wait().ok().flatten().map_or_else(
        || "exit status unavailable".to_owned(),
        |status| status.to_string(),
    );
    let stderr = process
        .stderr_lines
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .join(" | ");
    if stderr.is_empty() {
        format!("native helper {status}, stderr was empty")
    } else {
        format!("native helper {status}, stderr: {stderr}")
    }
}

fn spawn_glow_process(generation: u64) -> io::Result<ActorProcess> {
    let arguments = vec![
        OsString::from("--desktop-glow-helper"),
        OsString::from("--protocol-generation"),
        OsString::from(generation.to_string()),
    ];
    let executable = std::env::current_exe()?;
    let mut child = controlfreak_platform::spawn_helper_process(&executable, &arguments)?;
    record_glow_event(&format!(
        "native desktop glow spawned as {} generation {generation}",
        child.id()
    ));
    let stdin = take_pipe(child.take_stdin(), "stdin")?;
    let stdout = take_pipe(child.take_stdout(), "stdout")?;
    let stderr = take_pipe(child.take_stderr(), "stderr")?;
    let (event_tx, event_rx) = mpsc::channel();
    let stdout_reader = spawn_stdout_reader(stdout, event_tx)?;
    let stderr_lines = Arc::new(Mutex::new(Vec::new()));
    let stderr_reader = spawn_stderr_reader(stderr, Arc::clone(&stderr_lines))?;
    Ok(ActorProcess {
        child,
        stdin,
        events: event_rx,
        stderr_lines,
        stdout_reader: Some(stdout_reader),
        stderr_reader: Some(stderr_reader),
    })
}

fn take_pipe<T>(pipe: Option<T>, name: &str) -> io::Result<T> {
    pipe.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::BrokenPipe,
            format!("desktop glow {name} was unavailable"),
        )
    })
}

fn spawn_stdout_reader(
    stdout: File,
    sender: mpsc::Sender<ProcessEvent>,
) -> io::Result<JoinHandle<()>> {
    thread::Builder::new()
        .name("controlfreak-glow-output".to_owned())
        .spawn(move || {
            for line in BufReader::new(stdout).lines() {
                if sender.send(ProcessEvent::Line(line)).is_err() {
                    return;
                }
            }
            let _ = sender.send(ProcessEvent::StdoutClosed);
        })
}

fn spawn_stderr_reader(stderr: File, lines: Arc<Mutex<Vec<String>>>) -> io::Result<JoinHandle<()>> {
    thread::Builder::new()
        .name("controlfreak-glow-errors".to_owned())
        .spawn(move || {
            for line in BufReader::new(stderr).lines() {
                let line = line.unwrap_or_else(|error| format!("stderr read error: {error}"));
                record_glow_event(&format!("desktop glow stderr: {line}"));
                lines
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push(line);
            }
        })
}

fn next_generation() -> u64 {
    let counter = NEXT_GENERATION.fetch_add(1, Ordering::Relaxed);
    let time = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| {
            u64::try_from(duration.as_nanos()).unwrap_or(u64::MAX)
        });
    time ^ (u64::from(std::process::id()) << 32) ^ counter
}

fn record_glow_error(error: &dyn std::fmt::Display) {
    record_glow_event(&format!("error={error}"));
}

fn record_glow_event(message: &str) {
    let Some(path) = std::env::var_os("CONTROLFREAK_GLOW_ERROR_LOG") else {
        return;
    };
    if let Ok(mut log) = OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(log, "process_id={} {message}", std::process::id());
    }
}

#[cfg(test)]
mod tests {
    use super::{
        DesktopGlow, finish_actor_shutdown, lamp_shown_after, parse_marker, watch_command,
    };
    use controlfreak_mcp::{ActivityIndicator, IndicatorHealth};

    #[test]
    fn failed_actor_shutdown_does_not_join_a_wedged_thread() {
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let actor = std::thread::spawn(move || {
            let _ = release_rx.recv();
        });
        let started = std::time::Instant::now();

        let mut actor = Some(actor);
        let error =
            finish_actor_shutdown(&mut actor, Err("shutdown timed out".to_owned())).unwrap_err();

        assert_eq!(error, "shutdown timed out");
        assert!(started.elapsed() < std::time::Duration::from_millis(100));
        assert!(actor.is_some());
        let _ = release_tx.send(());
        finish_actor_shutdown(&mut actor, Ok(())).unwrap();
        assert!(actor.is_none());
    }

    #[test]
    fn failed_helper_termination_is_retried_before_actor_exit() {
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
            mpsc,
        };
        let stopped = Arc::new(AtomicBool::new(false));
        let actor_stopped = Arc::clone(&stopped);
        let (attempted, receiver) = mpsc::channel();
        let actor = std::thread::spawn(move || {
            super::drain_until_stopped(|| {
                if actor_stopped.load(Ordering::Acquire) {
                    Ok(())
                } else {
                    let _ = attempted.send(());
                    Err("helper termination failed".to_owned())
                }
            });
        });
        let mut glow = DesktopGlow {
            lamp_shown: false,
            actor: None,
            signals: Arc::new(controlfreak_platform::SessionSignals::new(false)),
            health: Arc::new(std::sync::Mutex::new(IndicatorHealth::Healthy)),
            cancellation: controlfreak_core::MutationControl::default(),
            containment: ("unavailable", None),
            draining: Some(actor),
            shutdown_failure: None,
        };
        receiver
            .recv_timeout(std::time::Duration::from_secs(2))
            .unwrap();
        let failed = glow.finish_shutdown(Err("helper termination failed".to_owned()));
        let still_draining = glow.draining.is_some();
        let hidden = glow.hide();
        stopped.store(true, Ordering::Release);
        assert!(failed.is_err());
        assert!(still_draining);
        assert!(hidden.is_err());
        glow.shutdown().unwrap();
        glow.shutdown().unwrap();
        assert!(glow.draining.is_none());
    }

    #[test]
    fn a_helper_that_cannot_be_stopped_is_retried_with_backoff_then_given_up() {
        use controlfreak_core::Backoff;
        use std::time::Duration;
        let backoff = Backoff {
            first: Duration::from_millis(10),
            cap: Duration::from_millis(40),
            attempts: 6,
        };
        let mut attempts = 0;
        let mut pauses = Vec::new();
        super::drain_with(
            backoff,
            || {
                attempts += 1;
                Err("helper did not exit".to_owned())
            },
            |pause| pauses.push(pause.as_millis()),
        );
        assert_eq!(attempts, 6, "bounded, not forever");
        assert_eq!(pauses, [10, 20, 40, 40, 40], "doubling up to the cap");

        let mut attempts = 0;
        super::drain_with(
            backoff,
            || {
                attempts += 1;
                if attempts == 2 {
                    Ok(())
                } else {
                    Err("not yet".to_owned())
                }
            },
            |_| {},
        );
        assert_eq!(attempts, 2, "stops as soon as the helper is gone");
    }

    #[test]
    fn only_the_acknowledgement_that_authorizes_input_is_always_waited_for() {
        use controlfreak_mcp::IndicatorLevel::{Acting, Armed};
        assert!(super::level_needs_acknowledgement(Acting, false));
        assert!(
            super::level_needs_acknowledgement(Acting, true),
            "input always waits for the helper"
        );
        assert!(
            super::level_needs_acknowledgement(Armed, false),
            "the first level of a session is on screen before the session starts"
        );
        assert!(
            !super::level_needs_acknowledgement(Armed, true),
            "settling back after an action is a second round trip nothing waits for"
        );
    }

    #[test]
    fn an_idle_actor_waits_for_requests_instead_of_polling_the_helper() {
        use std::time::Duration;
        assert_eq!(
            super::actor_poll(false, false, false),
            Duration::from_millis(500)
        );
        for (visible, pending, shutting_down) in [
            (true, false, false),
            (false, true, false),
            (false, false, true),
        ] {
            assert_eq!(
                super::actor_poll(visible, pending, shutting_down),
                Duration::from_millis(50),
                "a shown lamp, a command in flight or a shutdown is watched closely"
            );
        }
    }

    #[test]
    fn settling_back_to_armed_does_not_wait_for_the_helper() {
        use controlfreak_mcp::IndicatorLevel::{Acting, Armed};
        // No actor: commands are accepted without a helper, so only the lamp bookkeeping and
        // the signals are observable here.
        let signals = std::sync::Arc::new(controlfreak_platform::SessionSignals::new(false));
        let mut glow = DesktopGlow {
            lamp_shown: false,
            actor: None,
            signals,
            health: std::sync::Arc::new(std::sync::Mutex::new(IndicatorHealth::Healthy)),
            cancellation: controlfreak_core::MutationControl::default(),
            containment: ("unavailable", None),
            draining: None,
            shutdown_failure: None,
        };
        glow.set_level(Armed).unwrap();
        assert!(glow.lamp_shown, "the first level shows the lamp");
        glow.set_level(Acting).unwrap();
        glow.set_level(Armed).unwrap();
        glow.hide().unwrap();
        assert!(!glow.lamp_shown, "hiding resets the first-level rule");
    }

    #[test]
    fn correlated_marker_parser_rejects_uncorrelated_output() {
        let marker = parse_marker("CFP/1 42 7 ACTING").unwrap();
        assert_eq!(marker.generation, 42);
        assert_eq!(marker.sequence, 7);
        assert_eq!(marker.state, "ACTING");
        assert_eq!(
            parse_marker("CFP/1 42 8 ELEVATED_ACTING").unwrap().state,
            "ELEVATED_ACTING"
        );
        assert!(parse_marker("CONTROLFREAK_GLOW_VISIBLE").is_err());
    }

    #[test]
    fn heartbeats_and_tone_changes_keep_watching_a_visible_lamp() {
        for level in ["ARMED", "ACTING", "ELEVATED_ARMED", "ELEVATED_ACTING"] {
            assert_eq!(lamp_shown_after(level), Some(true), "{level}");
        }
        for gone in ["HIDDEN", "STOPPED"] {
            assert_eq!(lamp_shown_after(gone), Some(false), "{gone}");
        }
        for unchanged in ["PONG", "TONE_WARNING", "TONE_NORMAL", "TONE_CUT"] {
            assert_eq!(lamp_shown_after(unchanged), None, "{unchanged}");
        }
    }

    #[test]
    fn a_heartbeat_that_cannot_be_written_is_reported_not_left_waiting() {
        struct BrokenPipe;
        impl std::io::Write for BrokenPipe {
            fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
                Err(std::io::ErrorKind::BrokenPipe.into())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let deadline = std::time::Instant::now();
        let mut sequence = 3;
        let mut pending = std::collections::HashMap::new();
        let failed = watch_command(
            &mut BrokenPipe,
            7,
            (&mut sequence, &mut pending),
            ("PING", "PONG"),
            deadline,
        );
        assert_eq!(
            failed.unwrap_err().kind(),
            std::io::ErrorKind::BrokenPipe,
            "returned for the actor to mark the helper unhealthy"
        );
        assert!(pending.is_empty(), "nothing waits for a reply never asked");
        assert_eq!(sequence, 3);

        let mut written = Vec::new();
        watch_command(
            &mut written,
            7,
            (&mut sequence, &mut pending),
            ("PING", "PONG"),
            deadline,
        )
        .unwrap();
        assert_eq!(written, b"CFP/1 7 3 PING\n");
        assert_eq!(pending[&3].expected, "PONG");
        assert_eq!(sequence, 4);
    }

    #[test]
    #[ignore = "starts the real hidden Windows helper for release qualification"]
    fn live_hidden_helper_starts_healthy_and_stops() {
        let mut glow = DesktopGlow::start(
            false,
            controlfreak_core::StopController::default(),
            std::sync::Arc::new(controlfreak_platform::SessionSignals::new(false)),
        )
        .expect("desktop glow helper should start");
        assert_eq!(glow.health(), IndicatorHealth::Healthy);
        glow.shutdown().expect("desktop glow helper should stop");
    }
}
