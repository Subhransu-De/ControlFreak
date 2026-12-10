//! Isolated OCR helper processes.
//!
//! Windows OCR runs in a child process so a native fault cannot take down the server. Starting a
//! process and loading the `WinRT` OCR runtime costs tens of milliseconds, so one helper is kept
//! warm between requests. A helper serves one request at a time; closing its stdin cancels the
//! request in progress and ends it. A helper is retired after an error, timeout, cancellation, or
//! `MAX_REQUESTS_PER_HELPER` requests, and exits by itself when idle for `HELPER_IDLE_EXIT`.
//!
//! Inside a helper, `EngineCache` keeps the `OcrEngine` for each language between requests; see
//! there for when an engine is replaced.

use super::capture::{
    ocr_languages, recognize_text_with_engine, timed_ocr_engine, user_profile_language_key,
};
use super::initialize_com;
use crate::OcrHelperCommand;
use controlfreak_core::{MutationControl, OcrRegionRequest, OcrResult, PlatformError};
use serde::{Deserialize, Serialize};
use std::{
    collections::VecDeque,
    io::{BufRead, BufReader, Read, Write},
    process::{Child, ChildStdin},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

const OCR_HELPER_TIMEOUT: Duration = Duration::from_secs(30);
const OCR_HELPER_POLL_INTERVAL: Duration = Duration::from_millis(10);
/// An idle helper exits by itself, so a quiet server does not keep the OCR runtime loaded.
const HELPER_IDLE_EXIT: Duration = Duration::from_mins(1);
/// Bounds how long one helper process, and any state it accumulates, is reused.
const MAX_REQUESTS_PER_HELPER: u32 = 100;
// Recognition of a full 8K display stays far below this; a larger reply means a faulty helper.
const MAX_OCR_REPLY_BYTES: u64 = 32 * 1024 * 1024;
const MAX_OCR_REQUEST_BYTES: u64 = 64 * 1024;
const STDERR_TAIL_BYTES: usize = 4 * 1024;
const HELPER_EXIT_GRACE: Duration = Duration::from_secs(1);
const MAX_SKIPPED_LINES: usize = 16;

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
enum OcrHelperResponse {
    Success {
        result: OcrResult,
        /// Fingerprint of the exact frame that was recognized; see `pixel_fingerprint`.
        #[serde(default)]
        frame_fingerprint: Option<u64>,
    },
    Error {
        error: PlatformError,
    },
    /// The answer to a probe.
    Languages {
        languages: Vec<String>,
        default_language: Option<String>,
    },
}

/// One request line sent to a helper: a recognition, or a probe that lists the installed OCR
/// languages and reads no pixels.
#[derive(Debug, Serialize, Deserialize)]
struct OcrHelperRequest {
    id: u64,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    probe: bool,
    #[serde(flatten)]
    request: Option<OcrRegionRequest>,
}

/// One helper reply line: the response plus content-free stage timings measured in the helper.
#[derive(Debug, Serialize, Deserialize)]
struct OcrHelperReply {
    id: u64,
    #[serde(flatten)]
    response: OcrHelperResponse,
    #[serde(default)]
    stages_micros: Vec<(String, u64)>,
}

/// Re-records helper stages under server-side names so they are not confused with in-process work.
fn record_helper_stages(stages: &[(String, u64)]) {
    for (stage, micros) in stages {
        let name = match stage.as_str() {
            "ocr_recognize" => "ocr_helper_recognize",
            "ocr_engine_create" => "ocr_helper_engine_create",
            "capture_gdi" => "ocr_helper_capture",
            _ => continue,
        };
        controlfreak_core::timing::record(name, Duration::from_micros(*micros));
    }
}

fn helper_error(reason: impl Into<String>) -> PlatformError {
    PlatformError::failed(
        controlfreak_core::FailureCause::OcrUnavailable,
        "windows_ocr_helper",
        reason,
    )
}

/// The backend's warm helper and request numbering.
#[derive(Default)]
pub(super) struct OcrHelperPool {
    idle: Mutex<Option<WarmOcrHelper>>,
    next_id: AtomicU64,
}

#[cfg(test)]
fn recognize_text_with_helper(
    command: &OcrHelperCommand,
    pool: &OcrHelperPool,
    request: &OcrRegionRequest,
    control: &MutationControl,
) -> Result<OcrResult, PlatformError> {
    recognize_text_with_helper_fingerprinted(command, pool, request, control)
        .map(|(result, _)| result)
}

/// Recognizes text in a helper and returns the fingerprint of the frame the helper recognized.
pub(super) fn recognize_text_with_helper_fingerprinted(
    command: &OcrHelperCommand,
    pool: &OcrHelperPool,
    request: &OcrRegionRequest,
    control: &MutationControl,
) -> Result<(OcrResult, Option<u64>), PlatformError> {
    match exchange(
        command,
        pool,
        Some(request.clone()),
        control,
        OCR_HELPER_TIMEOUT,
    )? {
        OcrHelperResponse::Success {
            result,
            frame_fingerprint,
        } => Ok((result, frame_fingerprint)),
        OcrHelperResponse::Error { error } => Err(error),
        OcrHelperResponse::Languages { .. } => Err(helper_error(
            "the isolated OCR process answered a recognition with a probe reply",
        )),
    }
}

/// Why an OCR probe did not list languages.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ProbeFailure {
    /// The helper did not answer within the deadline and was terminated.
    TimedOut,
    /// The helper could not start, exited or answered with something invalid.
    Helper,
    /// The helper answered, but the Windows OCR runtime failed.
    Runtime,
}

/// Asks a helper for the installed OCR languages and the default language. The probe reads no
/// pixels and sends no input, and a helper that does not answer within `timeout` is terminated.
/// A helper that answered stays warm for the next recognition.
pub(super) fn probe_languages_with_helper(
    command: &OcrHelperCommand,
    pool: &OcrHelperPool,
    timeout: Duration,
) -> Result<(Vec<String>, Option<String>), ProbeFailure> {
    let started = Instant::now();
    match exchange(command, pool, None, &MutationControl::default(), timeout) {
        Ok(OcrHelperResponse::Languages {
            languages,
            default_language,
        }) => Ok((languages, default_language)),
        Ok(OcrHelperResponse::Error { .. }) => Err(ProbeFailure::Runtime),
        Err(_) if started.elapsed() >= timeout => Err(ProbeFailure::TimedOut),
        // A recognition reply to a probe is as invalid as no reply.
        Ok(OcrHelperResponse::Success { .. }) | Err(_) => Err(ProbeFailure::Helper),
    }
}

/// Sends one request, a recognition when `request` is set and a probe otherwise, to the warm
/// helper or a new one, and returns its reply.
fn exchange(
    command: &OcrHelperCommand,
    pool: &OcrHelperPool,
    request: Option<OcrRegionRequest>,
    control: &MutationControl,
    timeout: Duration,
) -> Result<OcrHelperResponse, PlatformError> {
    control.check("windows_ocr_helper")?;
    let id = pool.next_id.fetch_add(1, Ordering::Relaxed);
    let line = serde_json::to_vec(&OcrHelperRequest {
        id,
        probe: request.is_none(),
        request,
    })
    .map_err(|error| helper_error(format!("could not encode the OCR request: {error}")))?;

    // A concurrent request finds the slot empty and starts its own helper.
    let idle = pool
        .idle
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take();
    let (mut helper, reused) = match idle.and_then(WarmOcrHelper::if_running) {
        Some(helper) => (helper, true),
        None => (WarmOcrHelper::spawn(command, MAX_OCR_REPLY_BYTES)?, false),
    };
    let started = Instant::now();
    let reply = match helper.request(id, &line, control, timeout) {
        Ok(reply) => reply,
        // A reused helper can exit while idle just as a request arrives. OCR only reads the
        // screen, so one retry on a fresh helper cannot repeat a desktop effect. The retry gets
        // only what is left of `timeout`.
        Err(failure) if reused && !failure.started && !control.is_cancelled() => {
            drop(helper);
            helper = WarmOcrHelper::spawn(command, MAX_OCR_REPLY_BYTES)?;
            helper
                .request(
                    id,
                    &line,
                    control,
                    timeout.saturating_sub(started.elapsed()),
                )
                .map_err(|failure| failure.error)?
        }
        Err(failure) => return Err(failure.error),
    };
    helper.served += 1;
    // Only a helper that just succeeded is kept; an error reply may reflect helper-side state.
    let succeeded = !matches!(reply.response, OcrHelperResponse::Error { .. });
    if succeeded && helper.served < MAX_REQUESTS_PER_HELPER {
        let mut slot = pool
            .idle
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if slot.is_none() {
            *slot = Some(helper);
        }
    }
    record_helper_stages(&reply.stages_micros);
    Ok(reply.response)
}

/// A failed request. `started` is false only when the helper produced nothing at all for it, so
/// it is unknown whether recognition began; a retry is then safe for a read-only request.
struct RequestFailure {
    error: PlatformError,
    started: bool,
}

enum ReplyLine {
    Line(Vec<u8>),
    Eof,
    Failed(String),
}

/// A running helper process with readers for its output.
struct WarmOcrHelper {
    child: Child,
    stdin: Option<ChildStdin>,
    replies: mpsc::Receiver<ReplyLine>,
    stderr_tail: Arc<Mutex<VecDeque<u8>>>,
    served: u32,
}

impl WarmOcrHelper {
    fn spawn(command: &OcrHelperCommand, reply_limit: u64) -> Result<Self, PlatformError> {
        use std::{os::windows::process::CommandExt, process::Stdio};

        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let _timer = controlfreak_core::timing::start("ocr_helper_spawn");
        let mut child = std::process::Command::new(command.program())
            .args(command.arguments())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .map_err(|error| {
                helper_error(format!("could not start the isolated OCR process: {error}"))
            })?;
        match Self::attach(&mut child, reply_limit) {
            Ok((stdin, replies, stderr_tail)) => Ok(Self {
                child,
                stdin: Some(stdin),
                replies,
                stderr_tail,
                served: 0,
            }),
            Err(reason) => {
                let cleanup = terminate(&mut child);
                Err(helper_error(format!("{reason}{cleanup}")))
            }
        }
    }

    #[allow(clippy::type_complexity)]
    fn attach(
        child: &mut Child,
        reply_limit: u64,
    ) -> Result<
        (
            ChildStdin,
            mpsc::Receiver<ReplyLine>,
            Arc<Mutex<VecDeque<u8>>>,
        ),
        String,
    > {
        let stdin = child
            .stdin
            .take()
            .ok_or("the isolated OCR process did not expose stdin")?;
        let stdout = child
            .stdout
            .take()
            .ok_or("the isolated OCR process did not expose stdout")?;
        let stderr = child
            .stderr
            .take()
            .ok_or("the isolated OCR process did not expose stderr")?;
        let (sender, replies) = mpsc::channel();
        thread::Builder::new()
            .name("controlfreak-ocr-stdout".to_owned())
            .spawn(move || {
                let mut stdout = BufReader::new(stdout);
                loop {
                    let line = match read_bounded_line(&mut stdout, reply_limit) {
                        Ok(Some(line)) => ReplyLine::Line(line),
                        Ok(None) => ReplyLine::Eof,
                        Err(error) => ReplyLine::Failed(error.to_string()),
                    };
                    let last = !matches!(line, ReplyLine::Line(_));
                    if sender.send(line).is_err() || last {
                        // Keep draining so the helper never blocks on a full pipe.
                        let _ = std::io::copy(&mut stdout, &mut std::io::sink());
                        return;
                    }
                }
            })
            .map_err(|error| format!("could not start the OCR stdout reader: {error}"))?;
        let stderr_tail = Arc::new(Mutex::new(VecDeque::with_capacity(STDERR_TAIL_BYTES)));
        let tail = Arc::clone(&stderr_tail);
        thread::Builder::new()
            .name("controlfreak-ocr-stderr".to_owned())
            .spawn(move || {
                let mut stderr = stderr;
                let mut buffer = [0_u8; 1024];
                while let Ok(read) = stderr.read(&mut buffer) {
                    if read == 0 {
                        return;
                    }
                    let mut tail = tail
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    tail.extend(&buffer[..read]);
                    let excess = tail.len().saturating_sub(STDERR_TAIL_BYTES);
                    tail.drain(..excess);
                }
            })
            .map_err(|error| format!("could not start the OCR stderr reader: {error}"))?;
        Ok((stdin, replies, stderr_tail))
    }

    fn is_running(&mut self) -> bool {
        self.stdin.is_some() && matches!(self.child.try_wait(), Ok(None))
    }

    fn if_running(mut self) -> Option<Self> {
        self.is_running().then_some(self)
    }

    fn request(
        &mut self,
        id: u64,
        line: &[u8],
        control: &MutationControl,
        timeout: Duration,
    ) -> Result<OcrHelperReply, RequestFailure> {
        let fail = |helper: &mut Self, reason: String, started: bool| {
            let cleanup = terminate(&mut helper.child);
            let stderr = helper.stderr_text();
            RequestFailure {
                error: helper_error(format!("{reason}{stderr}{cleanup}")),
                started,
            }
        };
        let sent = self.stdin.as_mut().map_or_else(
            || Err(std::io::Error::other("the OCR helper input is closed")),
            |stdin| {
                stdin
                    .write_all(line)
                    .and_then(|()| stdin.write_all(b"\n"))
                    .and_then(|()| stdin.flush())
            },
        );
        if let Err(error) = sent {
            return Err(fail(
                self,
                format!("could not send the OCR request: {error}"),
                false,
            ));
        }
        let _timer = controlfreak_core::timing::start("ocr_helper_wait");
        let started = Instant::now();
        let mut skipped = 0;
        loop {
            if control.is_cancelled() && self.stdin.is_some() {
                // EOF cancels recognition inside the helper. Keep draining until it replies,
                // exits, or reaches its deadline; a cancelled helper is never reused.
                self.stdin = None;
            }
            match self.replies.recv_timeout(OCR_HELPER_POLL_INTERVAL) {
                // Only JSON objects are replies. A bounded number of other lines, such as a
                // test harness banner, is skipped rather than parsed as a corrupt reply.
                Ok(ReplyLine::Line(bytes))
                    if bytes.trim_ascii_start().first() != Some(&b'{')
                        && skipped < MAX_SKIPPED_LINES =>
                {
                    skipped += 1;
                }
                Ok(ReplyLine::Line(bytes)) => {
                    let reply = serde_json::from_slice::<OcrHelperReply>(&bytes);
                    return match reply {
                        Ok(reply) if reply.id == id => {
                            if let Err(error) = control.check("windows_ocr_helper") {
                                let _ = terminate(&mut self.child);
                                return Err(RequestFailure {
                                    error,
                                    started: true,
                                });
                            }
                            Ok(reply)
                        }
                        Ok(reply) => Err(fail(
                            self,
                            format!(
                                "the isolated OCR process answered request {} instead of {id}",
                                reply.id
                            ),
                            true,
                        )),
                        Err(error) => Err(fail(
                            self,
                            format!("the isolated OCR process returned invalid output: {error}"),
                            true,
                        )),
                    };
                }
                Ok(ReplyLine::Eof) | Err(mpsc::RecvTimeoutError::Disconnected) => {
                    if let Err(error) = control.check("windows_ocr_helper") {
                        let _ = terminate(&mut self.child);
                        return Err(RequestFailure {
                            error,
                            started: true,
                        });
                    }
                    let status = self.wait_for_exit();
                    return Err(fail(self, exited_reason(status), false));
                }
                Ok(ReplyLine::Failed(reason)) => {
                    return Err(fail(
                        self,
                        format!("could not read OCR stdout: {reason}"),
                        true,
                    ));
                }
                Err(mpsc::RecvTimeoutError::Timeout) if started.elapsed() >= timeout => {
                    return Err(fail(
                        self,
                        format!(
                            "the isolated OCR process timed out after {} seconds",
                            timeout.as_secs()
                        ),
                        true,
                    ));
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
            }
        }
    }

    fn wait_for_exit(&mut self) -> Option<std::process::ExitStatus> {
        let deadline = Instant::now() + HELPER_EXIT_GRACE;
        loop {
            match self.child.try_wait() {
                Ok(Some(status)) => return Some(status),
                Ok(None) if Instant::now() < deadline => thread::sleep(OCR_HELPER_POLL_INTERVAL),
                _ => return None,
            }
        }
    }

    fn stderr_text(&self) -> String {
        let tail = self
            .stderr_tail
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (front, back) = tail.as_slices();
        let text = String::from_utf8_lossy(&[front, back].concat())
            .trim()
            .to_owned();
        if text.is_empty() {
            String::new()
        } else {
            format!(": {text}")
        }
    }
}

impl Drop for WarmOcrHelper {
    fn drop(&mut self) {
        // EOF asks an idle helper to exit; force it only if it does not within the grace period.
        self.stdin = None;
        if self.wait_for_exit().is_none() {
            let _ = terminate(&mut self.child);
        }
    }
}

fn exited_reason(status: Option<std::process::ExitStatus>) -> String {
    let status = status.and_then(|status| status.code()).map_or_else(
        || "without reporting an exit code".to_owned(),
        |code| {
            let unsigned = u32::from_ne_bytes(code.to_ne_bytes());
            format!("with exit code 0x{unsigned:08x}")
        },
    );
    format!("the isolated OCR process exited {status} before replying")
}

fn terminate(child: &mut Child) -> String {
    if matches!(child.try_wait(), Ok(Some(_))) {
        return String::new();
    }
    let kill_error = child.kill().err();
    let wait_error = child.wait().err();
    match (kill_error, wait_error) {
        (None, None) => String::new(),
        (Some(kill), None) => format!("; cleanup kill reported: {kill}"),
        (None, Some(wait)) => format!("; cleanup wait failed: {wait}"),
        (Some(kill), Some(wait)) => {
            format!("; cleanup kill reported: {kill}; cleanup wait failed: {wait}")
        }
    }
}

/// Reads one `\n`-terminated line without its terminator, refusing lines longer than `limit`.
/// Returns `None` at end of input.
fn read_bounded_line(input: &mut impl BufRead, limit: u64) -> std::io::Result<Option<Vec<u8>>> {
    let mut line = Vec::new();
    loop {
        let available = input.fill_buf()?;
        if available.is_empty() {
            return Ok((!line.is_empty()).then_some(line));
        }
        let (chunk, found) = available
            .iter()
            .position(|byte| *byte == b'\n')
            .map_or((available.len(), false), |index| (index, true));
        if line.len() as u64 + chunk as u64 > limit {
            return Err(std::io::Error::other(format!(
                "a line exceeded {limit} bytes"
            )));
        }
        line.extend_from_slice(&available[..chunk]);
        input.consume(chunk + usize::from(found));
        if found {
            return Ok(Some(line));
        }
    }
}

/// The default-language engine plus up to three explicitly requested languages.
const MAX_CACHED_ENGINES: usize = 4;

#[derive(Debug, PartialEq, Eq)]
enum EngineKey {
    /// The default engine, for the user-profile language list it was created from.
    Default(String),
    /// An explicitly requested BCP-47 tag, compared case-insensitively.
    Explicit(String),
}

/// The engines one helper keeps between requests, most recently used last.
///
/// A default-language engine is keyed on the user-profile language list, which is read again for
/// every request, so a change in Settings takes effect on the next request that sees the new
/// list. Windows can also change what an engine would choose without changing that list, for
/// example when an OCR language pack is installed; such changes, and any profile list Windows
/// serves stale inside a running process, take effect when the helper retires, after at most
/// `MAX_REQUESTS_PER_HELPER` requests or `HELPER_IDLE_EXIT` idle.
struct EngineCache<E> {
    engines: Vec<(EngineKey, E)>,
}

impl<E> Default for EngineCache<E> {
    fn default() -> Self {
        Self {
            engines: Vec::new(),
        }
    }
}

impl<E: Clone> EngineCache<E> {
    /// Returns the cached engine for `language`, creating it with `create` when there is none.
    /// `profile_languages` reads the current user-profile language list for a default request.
    fn engine(
        &mut self,
        language: Option<&str>,
        profile_languages: impl FnOnce() -> Result<String, PlatformError>,
        create: impl FnOnce(Option<&str>) -> Result<E, PlatformError>,
    ) -> Result<E, PlatformError> {
        let key = match language {
            Some(tag) => EngineKey::Explicit(tag.to_ascii_lowercase()),
            // Without the list there is nothing to validate a cached engine against.
            None => match profile_languages() {
                Ok(list) => EngineKey::Default(list),
                Err(_) => return create(None),
            },
        };
        if let Some(index) = self.engines.iter().position(|(cached, _)| *cached == key) {
            let entry = self.engines.remove(index);
            let engine = entry.1.clone();
            self.engines.push(entry);
            return Ok(engine);
        }
        let engine = create(language)?;
        if matches!(key, EngineKey::Default(_)) {
            // A default engine for an earlier language list is never asked for again.
            self.engines
                .retain(|(cached, _)| !matches!(cached, EngineKey::Default(_)));
        }
        if self.engines.len() >= MAX_CACHED_ENGINES {
            self.engines.remove(0);
        }
        self.engines.push((key, engine.clone()));
        Ok(engine)
    }
}

pub(crate) fn serve_ocr_helper(
    input: impl Read + Send + 'static,
    output: impl Write,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    // The helper stays in the multithreaded apartment for its whole life, so cached engines never
    // outlive the COM initialization they were created under. `engines` is dropped first.
    let _apartment = initialize_com()?;
    let mut engines = EngineCache::default();
    serve_requests(
        input,
        output,
        |request, control| {
            recognize_text_with_engine(request, control, |language| {
                engines.engine(language, user_profile_language_key, timed_ocr_engine)
            })
            .map(|(result, fingerprint)| (result, Some(fingerprint)))
        },
        ocr_languages,
        HELPER_IDLE_EXIT,
    )
}

/// Serves recognitions with `recognize` and answers every probe with fixed languages.
#[cfg(test)]
fn serve_ocr_helper_with(
    input: impl Read + Send + 'static,
    output: impl Write,
    recognize: impl FnMut(
        &OcrRegionRequest,
        &MutationControl,
    ) -> Result<(OcrResult, Option<u64>), PlatformError>,
    idle_exit: Duration,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    serve_requests(
        input,
        output,
        recognize,
        || {
            Ok((
                vec!["en-US".to_owned(), "de-DE".to_owned()],
                Some("en-US".to_owned()),
            ))
        },
        idle_exit,
    )
}

/// Serves request lines until input ends or stays idle for `idle_exit`. Closing input also
/// cancels the request in progress.
fn serve_requests(
    input: impl Read + Send + 'static,
    mut output: impl Write,
    mut recognize: impl FnMut(
        &OcrRegionRequest,
        &MutationControl,
    ) -> Result<(OcrResult, Option<u64>), PlatformError>,
    mut probe: impl FnMut() -> Result<(Vec<String>, Option<String>), PlatformError>,
    idle_exit: Duration,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let current = Arc::new(Mutex::new(None::<MutationControl>));
    let closed = Arc::new(AtomicBool::new(false));
    let (sender, requests) = mpsc::channel();
    {
        let current = Arc::clone(&current);
        let closed = Arc::clone(&closed);
        // This reader owns no desktop data. End of input cancels recognition in progress.
        thread::Builder::new()
            .name("controlfreak-ocr-input".to_owned())
            .spawn(move || {
                let mut input = BufReader::new(input);
                while let Ok(Some(line)) = read_bounded_line(&mut input, MAX_OCR_REQUEST_BYTES) {
                    if sender.send(line).is_err() {
                        return;
                    }
                }
                closed.store(true, Ordering::Release);
                if let Some(control) = current
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .as_ref()
                {
                    control.cancel();
                }
            })?;
    }
    while let Ok(line) = requests.recv_timeout(idle_exit) {
        let request: OcrHelperRequest = serde_json::from_slice(&line)?;
        let control = MutationControl::default();
        *current
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(control.clone());
        if closed.load(Ordering::Acquire) {
            control.cancel();
        }
        controlfreak_core::timing::reset();
        let response = match (request.probe, &request.request) {
            (true, _) => match probe() {
                Ok((languages, default_language)) => OcrHelperResponse::Languages {
                    languages,
                    default_language,
                },
                Err(error) => OcrHelperResponse::Error { error },
            },
            (false, Some(region)) => match recognize(region, &control) {
                Ok((result, frame_fingerprint)) => OcrHelperResponse::Success {
                    result,
                    frame_fingerprint,
                },
                Err(error) => OcrHelperResponse::Error { error },
            },
            (false, None) => OcrHelperResponse::Error {
                error: helper_error("the OCR request names no region"),
            },
        };
        *current
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        let stages_micros = controlfreak_core::timing::take()
            .into_iter()
            .map(|stage| (stage.stage.to_owned(), stage.micros))
            .collect();
        serde_json::to_writer(
            &mut output,
            &OcrHelperReply {
                id: request.id,
                response,
                stages_micros,
            },
        )?;
        output.write_all(b"\n")?;
        output.flush()?;
        if closed.load(Ordering::Acquire) {
            break;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request_line(id: u64) -> Vec<u8> {
        request_line_in(id, None)
    }

    fn request_line_in(id: u64, language: Option<&str>) -> Vec<u8> {
        let mut line = serde_json::to_vec(&OcrHelperRequest {
            id,
            probe: false,
            request: Some(OcrRegionRequest {
                display_id: "fixture".into(),
                x: u32::try_from(id).unwrap_or(0),
                y: 0,
                width: 1,
                height: 1,
                language: language.map(str::to_owned),
            }),
        })
        .unwrap();
        line.push(b'\n');
        line
    }

    fn synthetic_result(language: &str) -> OcrResult {
        serde_json::from_value(serde_json::json!({
            "target_ref": null,
            "display": {"id": "fixture", "name": "fixture",
                        "bounds": {"left": 0, "top": 0, "width": 1, "height": 1},
                        "is_primary": true},
            "source_bounds": {"left": 0, "top": 0, "width": 1, "height": 1},
            "language": language,
            "text": "",
            "lines": [],
        }))
        .unwrap()
    }

    fn replies(output: &[u8]) -> Vec<OcrHelperReply> {
        output
            .split(|byte| *byte == b'\n')
            .filter(|line| !line.is_empty())
            .map(|line| serde_json::from_slice(line).unwrap())
            .collect()
    }

    #[test]
    fn bounded_lines_split_requests_and_refuse_oversized_ones() {
        let mut input = std::io::Cursor::new(b"first\nsecond\nlast".to_vec());
        assert_eq!(read_bounded_line(&mut input, 6).unwrap().unwrap(), b"first");
        assert_eq!(
            read_bounded_line(&mut input, 6).unwrap().unwrap(),
            b"second"
        );
        assert_eq!(read_bounded_line(&mut input, 6).unwrap().unwrap(), b"last");
        assert!(read_bounded_line(&mut input, 6).unwrap().is_none());
        let mut oversized = std::io::Cursor::new(b"seven!!\n".to_vec());
        assert!(read_bounded_line(&mut oversized, 6).is_err());
    }

    #[test]
    fn one_helper_serves_sequential_requests_until_input_ends() {
        let (input, mut requests) = std::io::pipe().unwrap();
        let (replies, output) = std::io::pipe().unwrap();
        let helper = thread::spawn(move || {
            serve_ocr_helper_with(
                input,
                output,
                |_, _| Ok((synthetic_result("en-US"), None)),
                Duration::from_secs(5),
            )
            .unwrap();
        });
        let mut replies = BufReader::new(replies);
        for id in [7, 8] {
            requests.write_all(&request_line(id)).unwrap();
            let line = read_bounded_line(&mut replies, 1 << 20).unwrap().unwrap();
            assert_eq!(
                serde_json::from_slice::<OcrHelperReply>(&line).unwrap().id,
                id
            );
        }
        drop(requests);
        helper.join().unwrap();
        assert!(read_bounded_line(&mut replies, 1 << 20).unwrap().is_none());
    }

    #[test]
    fn one_helper_creates_each_language_engine_once_until_the_profile_languages_change() {
        let (input, mut requests) = std::io::pipe().unwrap();
        let (replies, output) = std::io::pipe().unwrap();
        let helper = thread::spawn(move || {
            let mut engines = EngineCache::default();
            let mut created = Vec::new();
            serve_ocr_helper_with(
                input,
                output,
                |request, _| {
                    // From request 10 on (`x` carries the ID) the profile language list differs.
                    let profile = if request.x >= 10 {
                        "de-DE,en-US"
                    } else {
                        "en-US"
                    };
                    let engine = engines.engine(
                        request.language.as_deref(),
                        || Ok(profile.to_owned()),
                        |language| {
                            created.push(language.map(str::to_owned));
                            Ok(created.len())
                        },
                    )?;
                    Ok((synthetic_result(&format!("engine-{engine}")), None))
                },
                Duration::from_secs(5),
            )
            .unwrap();
            created
        });
        let mut replies = BufReader::new(replies);
        let mut served_by = Vec::new();
        for (id, tag) in [
            (1, None),
            (2, None),
            (3, Some("fr-FR")),
            (4, Some("FR-fr")),
            (5, None),
            (10, None),
            (11, None),
        ] {
            requests.write_all(&request_line_in(id, tag)).unwrap();
            let line = read_bounded_line(&mut replies, 1 << 20).unwrap().unwrap();
            let reply = serde_json::from_slice::<OcrHelperReply>(&line).unwrap();
            assert_eq!(reply.id, id);
            let OcrHelperResponse::Success { result, .. } = reply.response else {
                panic!("the fake recognizer failed");
            };
            served_by.push(language(&result));
        }
        drop(requests);
        let created = helper.join().unwrap();
        assert_eq!(
            served_by,
            [
                "engine-1", "engine-1", "engine-2", "engine-2", "engine-1", "engine-3", "engine-3"
            ]
        );
        assert_eq!(created, [None, Some("fr-FR".to_owned()), None]);
    }

    #[test]
    fn the_engine_cache_stays_bounded_and_never_keeps_a_failure() {
        let mut engines = EngineCache::default();
        let mut created = 0;
        let mut create = |_: Option<&str>| -> Result<u32, PlatformError> {
            created += 1;
            Ok(created)
        };
        let profile = || Ok("en-US".to_owned());
        let failing = |_: Option<&str>| -> Result<u32, PlatformError> {
            Err(PlatformError::Unavailable {
                reason: "OCR language 'xx' is not installed".into(),
            })
        };
        assert!(engines.engine(Some("xx"), profile, failing).is_err());
        assert!(engines.engines.is_empty());
        let default = engines.engine(None, profile, &mut create).unwrap();
        for tag in ["a", "b", "c", "d"] {
            engines.engine(Some(tag), profile, &mut create).unwrap();
        }
        assert_eq!(engines.engines.len(), MAX_CACHED_ENGINES);
        // The least recently used entry, the default engine, made room for "d".
        assert_ne!(engines.engine(None, profile, &mut create).unwrap(), default);
        assert_eq!(engines.engines.len(), MAX_CACHED_ENGINES);
        // Without a profile language list the default engine is created and not kept.
        let unreadable = || {
            Err(PlatformError::Unavailable {
                reason: "no profile".into(),
            })
        };
        let first = engines.engine(None, unreadable, &mut create).unwrap();
        let second = engines.engine(None, unreadable, &mut create).unwrap();
        assert_ne!(first, second);
        assert_eq!(engines.engines.len(), MAX_CACHED_ENGINES);
    }

    #[test]
    fn stdin_closure_cancels_recognition_without_killing_the_helper() {
        let input = std::io::Cursor::new(request_line(1));
        let mut output = Vec::new();
        let started = Instant::now();
        serve_ocr_helper_with(
            input,
            &mut output,
            |_, control| {
                control.wait("synthetic_ocr", Duration::from_secs(30))?;
                panic!("helper ignored stdin cancellation");
            },
            Duration::from_secs(30),
        )
        .unwrap();
        assert!(started.elapsed() < Duration::from_secs(2));
        assert!(matches!(
            replies(&output).remove(0).response,
            OcrHelperResponse::Error { .. }
        ));
    }

    #[test]
    fn idle_helpers_exit_by_themselves() {
        let (reader, _keep_open) = std::io::pipe().unwrap();
        let started = Instant::now();
        serve_ocr_helper_with(
            reader,
            Vec::new(),
            |_, _| Ok((synthetic_result("en-US"), None)),
            Duration::from_millis(50),
        )
        .unwrap();
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    fn test_helper(name: &str) -> OcrHelperCommand {
        OcrHelperCommand::new(std::env::current_exe().unwrap())
            .arg("--ignored")
            .arg("--exact")
            .arg(format!("windows::ocr::tests::{name}"))
            .arg("--nocapture")
            .arg("--quiet")
    }

    /// Serves synthetic results naming its process, so callers can see helper reuse.
    #[test]
    #[ignore = "spawned only by warm helper tests"]
    fn warm_echo_test_helper() {
        serve_ocr_helper_with(
            std::io::stdin(),
            std::io::stdout().lock(),
            |_, _| {
                Ok((
                    synthetic_result(&format!("pid-{}", std::process::id())),
                    None,
                ))
            },
            Duration::from_secs(20),
        )
        .unwrap();
    }

    /// Answers every request with a recognition error.
    #[test]
    #[ignore = "spawned only by warm helper tests"]
    fn warm_error_test_helper() {
        serve_ocr_helper_with(
            std::io::stdin(),
            std::io::stdout().lock(),
            |_, _| {
                Err(PlatformError::Unavailable {
                    reason: "OCR language 'xx' is not installed".into(),
                })
            },
            Duration::from_secs(20),
        )
        .unwrap();
    }

    #[test]
    fn helpers_that_report_an_error_are_not_reused() {
        let pool = OcrHelperPool::default();
        let command = test_helper("warm_error_test_helper");
        let request = serde_json::from_slice::<OcrHelperRequest>(&request_line(0))
            .unwrap()
            .request
            .unwrap();
        let error =
            recognize_text_with_helper(&command, &pool, &request, &MutationControl::default())
                .unwrap_err();
        assert!(error.to_string().contains("not installed"));
        assert!(pool.idle.lock().unwrap().is_none());
    }

    /// Never finishes a request unless cancelled.
    #[test]
    #[ignore = "spawned only by warm helper tests"]
    fn warm_slow_test_helper() {
        serve_ocr_helper_with(
            std::io::stdin(),
            std::io::stdout().lock(),
            |_, control| {
                control.wait("synthetic_ocr", Duration::from_mins(1))?;
                Ok((synthetic_result("late"), None))
            },
            Duration::from_mins(1),
        )
        .unwrap();
    }

    /// Replies with a line larger than the caller's limit.
    #[test]
    #[ignore = "spawned only by warm helper tests"]
    fn warm_oversized_test_helper() {
        serve_ocr_helper_with(
            std::io::stdin(),
            std::io::stdout().lock(),
            |_, _| Ok((synthetic_result(&"x".repeat(256 * 1024)), None)),
            Duration::from_secs(20),
        )
        .unwrap();
    }

    fn language(result: &OcrResult) -> String {
        serde_json::to_value(result).unwrap()["language"]
            .as_str()
            .unwrap()
            .to_owned()
    }

    /// Answers probes only after a minute.
    #[test]
    #[ignore = "spawned only by warm helper tests"]
    fn warm_hung_probe_test_helper() {
        serve_requests(
            std::io::stdin(),
            std::io::stdout().lock(),
            |_, _| Ok((synthetic_result("unused"), None)),
            || {
                thread::sleep(Duration::from_mins(1));
                Ok((Vec::new(), None))
            },
            Duration::from_mins(1),
        )
        .unwrap();
    }

    #[test]
    fn a_probe_lists_languages_and_keeps_the_helper_warm_for_recognition() {
        let pool = OcrHelperPool::default();
        let command = test_helper("warm_echo_test_helper");
        let (languages, default_language) =
            probe_languages_with_helper(&command, &pool, Duration::from_secs(20)).unwrap();
        assert_eq!(languages, ["en-US", "de-DE"]);
        assert_eq!(default_language.as_deref(), Some("en-US"));
        assert!(pool.idle.lock().unwrap().is_some());
        let request = serde_json::from_slice::<OcrHelperRequest>(&request_line(0))
            .unwrap()
            .request
            .unwrap();
        let recognized =
            recognize_text_with_helper(&command, &pool, &request, &MutationControl::default())
                .unwrap();
        assert!(language(&recognized).starts_with("pid-"));
    }

    #[test]
    fn a_probe_past_its_deadline_times_out_and_retires_the_helper() {
        let pool = OcrHelperPool::default();
        let command = test_helper("warm_hung_probe_test_helper");
        let started = Instant::now();
        let failure =
            probe_languages_with_helper(&command, &pool, Duration::from_millis(1_500)).unwrap_err();
        assert_eq!(failure, ProbeFailure::TimedOut);
        assert!(started.elapsed() < Duration::from_secs(10));
        assert!(pool.idle.lock().unwrap().is_none());
    }

    #[test]
    fn a_probe_reply_is_not_mistaken_for_a_recognition() {
        let probe = serde_json::to_value(OcrHelperRequest {
            id: 3,
            probe: true,
            request: None,
        })
        .unwrap();
        assert_eq!(probe, serde_json::json!({"id": 3, "probe": true}));
        let decoded: OcrHelperRequest = serde_json::from_value(probe).unwrap();
        assert!(decoded.probe && decoded.request.is_none());
        let recognition: OcrHelperRequest =
            serde_json::from_slice(request_line(4).trim_ascii_end()).unwrap();
        assert!(!recognition.probe && recognition.request.is_some());
    }

    #[test]
    fn the_pool_reuses_one_helper_process_across_requests() {
        let pool = OcrHelperPool::default();
        let command = test_helper("warm_echo_test_helper");
        let control = MutationControl::default();
        let request = serde_json::from_slice::<OcrHelperRequest>(&request_line(0))
            .unwrap()
            .request
            .unwrap();
        let first = recognize_text_with_helper(&command, &pool, &request, &control).unwrap();
        let second = recognize_text_with_helper(&command, &pool, &request, &control).unwrap();
        assert!(language(&first).starts_with("pid-"));
        assert_eq!(language(&first), language(&second));
        assert!(pool.idle.lock().unwrap().is_some());
    }

    #[test]
    fn a_dead_idle_helper_is_replaced_transparently() {
        let pool = OcrHelperPool::default();
        let command = test_helper("warm_echo_test_helper");
        let control = MutationControl::default();
        let request = serde_json::from_slice::<OcrHelperRequest>(&request_line(0))
            .unwrap()
            .request
            .unwrap();
        let first = recognize_text_with_helper(&command, &pool, &request, &control).unwrap();
        {
            let mut slot = pool.idle.lock().unwrap();
            let helper = slot.as_mut().unwrap();
            helper.child.kill().unwrap();
            helper.child.wait().unwrap();
        }
        let second = recognize_text_with_helper(&command, &pool, &request, &control).unwrap();
        assert_ne!(language(&first), language(&second));
    }

    #[test]
    fn helpers_are_killed_at_their_deadline_and_not_reused() {
        let command = test_helper("warm_slow_test_helper");
        let mut helper = WarmOcrHelper::spawn(&command, MAX_OCR_REPLY_BYTES).unwrap();
        let started = Instant::now();
        let failure = helper
            .request(
                1,
                &request_line(1)[..request_line(1).len() - 1],
                &MutationControl::default(),
                Duration::from_millis(300),
            )
            .err()
            .unwrap();
        assert!(started.elapsed() < Duration::from_secs(5));
        assert!(failure.error.to_string().contains("timed out"));
        assert!(!helper.is_running());
    }

    #[test]
    fn cancelled_requests_drain_without_waiting_for_the_deadline() {
        let command = test_helper("warm_slow_test_helper");
        let mut helper = WarmOcrHelper::spawn(&command, MAX_OCR_REPLY_BYTES).unwrap();
        let control = MutationControl::default();
        control.cancel();
        let started = Instant::now();
        let line = request_line(1);
        let failure = helper
            .request(
                1,
                &line[..line.len() - 1],
                &control,
                Duration::from_secs(30),
            )
            .err()
            .unwrap();
        assert!(started.elapsed() < Duration::from_secs(5));
        assert!(failure.error.to_string().contains("cancelled"));
        assert!(!helper.is_running());
    }

    #[test]
    fn oversized_replies_fail_the_request_and_retire_the_helper() {
        let command = test_helper("warm_oversized_test_helper");
        let mut helper = WarmOcrHelper::spawn(&command, 64 * 1024).unwrap();
        let line = request_line(1);
        let failure = helper
            .request(
                1,
                &line[..line.len() - 1],
                &MutationControl::default(),
                Duration::from_secs(10),
            )
            .err()
            .unwrap();
        assert!(failure.error.to_string().contains("exceeded"));
        assert!(!helper.is_running());
    }
}

#[cfg(test)]
pub(super) mod synthetic_benchmarks {
    #![allow(unsafe_code)]

    use super::super::capture::{ocr_bitmap, recognize_bitmap};
    use super::*;
    use windows::Win32::Graphics::Gdi::{
        ANTIALIASED_QUALITY, BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CLIP_DEFAULT_PRECIS,
        CreateCompatibleDC, CreateDIBSection, CreateFontW, DEFAULT_CHARSET, DEFAULT_PITCH,
        DIB_RGB_COLORS, DeleteDC, DeleteObject, FF_SWISS, FW_NORMAL, GdiFlush, OUT_DEFAULT_PRECIS,
        PatBlt, SelectObject, SetBkMode, SetTextColor, TRANSPARENT, TextOutW, WHITENESS,
    };

    /// Renders lines of black text on white into a memory bitmap and returns RGBA pixels. Nothing
    /// is read from or drawn on the screen.
    #[allow(clippy::cast_possible_wrap)]
    fn synthetic_text_rgba(width: u32, height: u32) -> Vec<u8> {
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: u32::try_from(std::mem::size_of::<BITMAPINFOHEADER>()).unwrap(),
                biWidth: width as i32,
                biHeight: -(height as i32),
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits = std::ptr::null_mut();
        // SAFETY: Every GDI object created here is selected out and deleted before return. `bits`
        // points to `width * height * 4` bytes owned by the DIB section, which is read only after
        // GdiFlush and before the section is deleted.
        let mut pixels = unsafe {
            let dc = CreateCompatibleDC(None);
            assert!(!dc.is_invalid());
            let bitmap = CreateDIBSection(
                Some(dc),
                &raw const info,
                DIB_RGB_COLORS,
                &raw mut bits,
                None,
                0,
            )
            .unwrap();
            let previous_bitmap = SelectObject(dc, bitmap.into());
            PatBlt(dc, 0, 0, width as i32, height as i32, WHITENESS).unwrap();
            let font = CreateFontW(
                -20,
                0,
                0,
                0,
                FW_NORMAL.0.cast_signed(),
                0,
                0,
                0,
                DEFAULT_CHARSET,
                OUT_DEFAULT_PRECIS,
                CLIP_DEFAULT_PRECIS,
                ANTIALIASED_QUALITY,
                u32::from(DEFAULT_PITCH.0 | FF_SWISS.0),
                windows::core::w!("Segoe UI"),
            );
            let previous_font = SelectObject(dc, font.into());
            SetTextColor(dc, windows::Win32::Foundation::COLORREF(0));
            SetBkMode(dc, TRANSPARENT);
            for (row, top) in (10..height.saturating_sub(30)).step_by(32).enumerate() {
                let text: Vec<u16> =
                    format!("Synthetic line {row} the quick brown fox jumps over 42 lazy dogs")
                        .encode_utf16()
                        .collect();
                let _ = TextOutW(dc, 12, top as i32, &text);
            }
            let _ = GdiFlush();
            let pixels =
                std::slice::from_raw_parts(bits.cast::<u8>(), width as usize * height as usize * 4)
                    .to_vec();
            SelectObject(dc, previous_font);
            let _ = DeleteObject(font.into());
            SelectObject(dc, previous_bitmap);
            let _ = DeleteObject(bitmap.into());
            let _ = DeleteDC(dc);
            pixels
        };
        for pixel in pixels.chunks_exact_mut(4) {
            pixel.swap(0, 2);
            pixel[3] = 255;
        }
        pixels
    }

    fn median_ms(mut samples: Vec<Duration>) -> f64 {
        samples.sort();
        samples[samples.len() / 2].as_secs_f64() * 1_000.0
    }

    fn time<T>(run: impl FnOnce() -> T) -> (T, Duration) {
        let started = Instant::now();
        let value = run();
        (value, started.elapsed())
    }

    fn fixture_request() -> OcrRegionRequest {
        OcrRegionRequest {
            display_id: "fixture".into(),
            x: 0,
            y: 0,
            width: 1,
            height: 1,
            language: None,
        }
    }

    fn echo_helper() -> OcrHelperCommand {
        OcrHelperCommand::new(std::env::current_exe().unwrap())
            .arg("--ignored")
            .arg("--exact")
            .arg("windows::ocr::tests::warm_echo_test_helper")
            .arg("--nocapture")
            .arg("--quiet")
    }

    /// Starts a helper `count` times and times each start up to its first reply. The helper is
    /// this test binary's echo helper, which runs no OCR, so the samples are process start and
    /// one request round trip only.
    pub(in crate::windows) fn helper_spawn_samples(count: u64) -> Vec<Duration> {
        (0..count)
            .map(|id| {
                let line = serde_json::to_vec(&OcrHelperRequest {
                    id,
                    probe: false,
                    request: Some(fixture_request()),
                })
                .unwrap();
                let (helper, elapsed) = time(|| {
                    let mut helper =
                        WarmOcrHelper::spawn(&echo_helper(), MAX_OCR_REPLY_BYTES).unwrap();
                    helper
                        .request(id, &line, &MutationControl::default(), OCR_HELPER_TIMEOUT)
                        .map_err(|failure| failure.error)
                        .unwrap();
                    helper
                });
                drop(helper);
                elapsed
            })
            .collect()
    }

    /// Times each OCR stage on synthetic text: helper spawn, engine creation, the profile
    /// language read that validates a cached default engine, and recognition, then compares a
    /// call that creates its engine (before) with one that reuses it (after).
    #[test]
    #[ignore = "runs Windows OCR on synthetic images; needs an installed OCR language"]
    fn synthetic_ocr_stage_latency() {
        const SAMPLES: usize = 25;
        let spawn = helper_spawn_samples(10);
        eprintln!(
            "helper spawn to first reply (test binary, no OCR): median={:.1}ms",
            median_ms(spawn)
        );

        let _apartment = initialize_com().unwrap();
        let (first, first_create) = time(|| timed_ocr_engine(None).unwrap());
        drop(first);
        let creates: Vec<Duration> = (0..SAMPLES)
            .map(|_| time(|| timed_ocr_engine(None).unwrap()).1)
            .collect();
        let explicit: Vec<Duration> = (0..SAMPLES)
            .map(|_| time(|| timed_ocr_engine(Some("en-US")).unwrap()).1)
            .collect();
        let lookups: Vec<Duration> = (0..SAMPLES)
            .map(|_| time(|| user_profile_language_key().unwrap()).1)
            .collect();
        eprintln!(
            "engine create: first={:.1}ms later default={:.2}ms later en-US={:.2}ms; \
             profile language read={:.3}ms",
            first_create.as_secs_f64() * 1_000.0,
            median_ms(creates),
            median_ms(explicit),
            median_ms(lookups)
        );

        let control = MutationControl::default();
        for (width, height) in [(400_u32, 120_u32), (760, 560), (1920, 1080)] {
            let rgba = synthetic_text_rgba(width, height);
            let bitmap = ocr_bitmap(&rgba, width, height).unwrap();
            let mut engines = EngineCache::default();
            let mut cached = || {
                engines
                    .engine(None, user_profile_language_key, timed_ocr_engine)
                    .unwrap()
            };
            let recognized = recognize_bitmap(&cached(), &bitmap, &control).unwrap();
            assert!(
                recognized
                    .Text()
                    .unwrap()
                    .to_string_lossy()
                    .contains("quick"),
                "the synthetic text was not recognized"
            );
            // Interleaved, so drift in machine load affects both variants alike.
            let mut before = Vec::with_capacity(SAMPLES);
            let mut after = Vec::with_capacity(SAMPLES);
            for _ in 0..SAMPLES {
                before.push(
                    time(|| {
                        let engine = timed_ocr_engine(None).unwrap();
                        recognize_bitmap(&engine, &bitmap, &control).unwrap();
                    })
                    .1,
                );
                after.push(time(|| recognize_bitmap(&cached(), &bitmap, &control).unwrap()).1);
            }
            eprintln!(
                "{width}x{height}: per call before={:.1}ms after={:.1}ms",
                median_ms(before),
                median_ms(after)
            );
        }
    }
}
