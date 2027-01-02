//! The native helper that draws the control line: one pen line around every display while a client
//! owns the desktop, and the marks around what the agent touches. The server process writes the
//! words in the middle of its top side; both take their geometry and colour from
//! [`super::indicator`] and [`super::pen`].

use std::{
    io::{self, BufRead, BufWriter, Write},
    sync::{
        OnceLock,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

use super::win32::{set_per_monitor_dpi_awareness, windows_error};
use controlfreak_win32::{
    CallError,
    com::{ComApartment, VirtualDesktops},
    gdi::Surface,
    input::pointer,
    messages,
    own_window::{OwnWindow, Procedure, WindowClass, WindowSpec},
    window,
};
use windows::{
    Win32::{
        Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
        UI::WindowsAndMessaging::{
            HTTRANSPARENT, MA_NOACTIVATE, WM_DISPLAYCHANGE, WM_DPICHANGED, WM_MOUSEACTIVATE,
            WM_NCHITTEST, WM_SETTINGCHANGE, WM_SYSCOLORCHANGE, WM_THEMECHANGED, WS_DISABLED,
            WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT,
            WS_POPUP,
        },
    },
    core::GUID,
};

use super::indicator::{
    FADE_IN, FADE_IN_FROM, Monitor, Palette, PenTone, TopologyGap, animations_enabled, pen_inks,
    read_monitors, session_style, text_scale, usable_monitors, words_gap,
};
use super::mark::Mark;
use super::pen::{
    Canvas, Dab, Inks, Line, LineStyle, Motion, REACH, Sheet, arrow, bumps, circle, dashes,
    question, smooth, wave,
};

const PROTOCOL_PREFIX: &str = "CFP/1";
/// Between frames while something moves, and between looks at the pointer while nothing does.
const FRAME_INTERVAL: Duration = Duration::from_millis(16);
const STILL_INTERVAL: Duration = Duration::from_millis(50);
/// While the line is shown, the shell is polled this often to follow the desktop and keep the
/// line above windows that became topmost after it. Neither has a window message.
const TOPOLOGY_INTERVAL: Duration = Duration::from_millis(500);
/// While the line is hidden nothing needs following; display, DPI and colour changes arrive as
/// window messages, so this is only a safety net.
const HIDDEN_TOPOLOGY_INTERVAL: Duration = Duration::from_secs(2);
/// Set by the window procedure when Windows announces a display, DPI or colour change.
static TOPOLOGY_DIRTY: AtomicBool = AtomicBool::new(false);
const MINIMUM_VISIBLE: Duration = Duration::from_millis(800);
const FADE_OUT: Duration = Duration::from_millis(250);
/// The share of [`FADE_OUT`] the line runs back at full strength before it starts to fade.
const HOLD_INK: f64 = 0.4;
const INITIAL_VISIBLE_OPACITY: f64 = FADE_IN_FROM as f64;
/// The line grows out of the words over this time. It starts with a visible piece, because the
/// first frame of a level authorizes input.
const GROW: Duration = Duration::from_millis(850);
const FIRST_GROWTH: f32 = 0.12;
/// When the loops start to rise out of the grown line, and for how long, in seconds.
const RISE: (f32, f32) = (0.8, 0.4);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct HelperConfig {
    generation: u64,
}

impl HelperConfig {
    pub(crate) fn parse(arguments: &[String]) -> io::Result<Option<Self>> {
        if arguments
            .first()
            .is_none_or(|argument| argument != "--desktop-glow-helper")
        {
            return Ok(None);
        }
        if arguments.len() != 3 || arguments[1] != "--protocol-generation" {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "native desktop glow helper requires its correlated protocol generation",
            ));
        }
        let generation = arguments[2].parse::<u64>().map_err(|error| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("desktop glow generation is invalid: {error}"),
            )
        })?;
        if generation == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "desktop glow generation must be non-zero",
            ));
        }
        Ok(Some(Self { generation }))
    }
}

pub(crate) fn run(config: HelperConfig) -> io::Result<()> {
    ensure_dpi_awareness()?;
    let com =
        ComApartment::single_threaded().map_err(|error| windows_error("CoInitializeEx", &error))?;
    window_class()?;
    let desktops = VirtualDesktops::new(&com)
        .map_err(|error| windows_error("CoCreateInstance(VirtualDesktopManager)", &error))?;
    let mut renderer = Renderer::new(desktops)?;
    let (sender, receiver) = mpsc::channel();
    spawn_command_reader(sender, messages::this_thread())?;
    let stdout = io::stdout();
    let mut output = BufWriter::new(stdout.lock());
    write_state(&mut output, config.generation, 0, "HIDDEN")?;

    let mut visual = VisualState::new();
    let mut next_frame = Instant::now();
    let mut next_topology = Instant::now() + HIDDEN_TOPOLOGY_INTERVAL;
    loop {
        if !messages::answer_waiting() {
            return Ok(());
        }

        while let Ok(event) = receiver.try_recv() {
            match event {
                InputEvent::Line(line) => {
                    let Some(command) = parse_command(&line, config.generation)? else {
                        continue;
                    };
                    if handle_command(
                        command,
                        config.generation,
                        &mut output,
                        &mut visual,
                        &mut renderer,
                    )? {
                        return Ok(());
                    }
                }
                InputEvent::Error(reason) => {
                    return Err(io::Error::new(io::ErrorKind::InvalidData, reason));
                }
                InputEvent::Eof => return Ok(()),
            }
        }

        let now = Instant::now();
        if let Some(completion) = visual.take_completed_hide(now) {
            renderer.set_visible(false)?;
            write_state(
                &mut output,
                config.generation,
                completion.sequence,
                completion.state,
            )?;
            if completion.shutdown {
                return Ok(());
            }
        }

        if now >= next_topology || TOPOLOGY_DIRTY.swap(false, Ordering::AcqRel) {
            renderer.sync_topology(false)?;
            next_topology = now + topology_interval(visual.visible);
        }

        if visual.visible && now >= next_frame {
            let moving = renderer.render(visual.stage(now, renderer.animated), now)?;
            next_frame = now
                + if moving {
                    FRAME_INTERVAL
                } else {
                    STILL_INTERVAL
                };
        }

        // Sleep until the next frame, or while hidden until the safety poll. A command from the
        // server, which waits for its acknowledgement before each input action, or a window
        // message ends the wait at once.
        let until = if visual.visible {
            next_frame.min(next_topology)
        } else {
            next_topology
        };
        wait_for_events(until.saturating_duration_since(Instant::now()))?;
    }
}

/// How often the shell is polled for the line's desktop and z-order.
const fn topology_interval(visible: bool) -> Duration {
    if visible {
        TOPOLOGY_INTERVAL
    } else {
        HIDDEN_TOPOLOGY_INTERVAL
    }
}

/// Blocks until a window message or posted command wake-up arrives, or `timeout` elapses.
/// `MWMO_INPUTAVAILABLE` also returns for messages an earlier peek saw but left in the queue.
fn wait_for_events(timeout: Duration) -> io::Result<()> {
    let milliseconds = u32::try_from(timeout.as_millis()).unwrap_or(u32::MAX);
    messages::wait(milliseconds)
        .map(drop)
        .map_err(|error| windows_error("MsgWaitForMultipleObjectsEx", &error))
}

/// Reads commands on their own thread and wakes the UI thread, which sleeps in its message
/// queue, after each one.
fn spawn_command_reader(sender: mpsc::Sender<InputEvent>, ui_thread: u32) -> io::Result<()> {
    let wake = move || messages::wake(ui_thread);
    thread::Builder::new()
        .name("controlfreak-native-glow-input".to_owned())
        .spawn(move || {
            for line in io::stdin().lock().lines() {
                match line {
                    Ok(line) => {
                        if sender.send(InputEvent::Line(line)).is_err() {
                            return;
                        }
                        wake();
                    }
                    Err(error) => {
                        let _ = sender.send(InputEvent::Error(error.to_string()));
                        wake();
                        return;
                    }
                }
            }
            let _ = sender.send(InputEvent::Eof);
            wake();
        })
        .map(|_| ())
}

enum InputEvent {
    Line(String),
    Error(String),
    Eof,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Level {
    Armed,
    Acting,
    ElevatedArmed,
    ElevatedActing,
}

impl Level {
    fn parse(value: &str) -> Option<Self> {
        match value {
            "ARMED" => Some(Self::Armed),
            "ACTING" => Some(Self::Acting),
            "ELEVATED_ARMED" => Some(Self::ElevatedArmed),
            "ELEVATED_ACTING" => Some(Self::ElevatedActing),
            _ => None,
        }
    }

    const fn state(self) -> &'static str {
        match self {
            Self::Armed => "ARMED",
            Self::Acting => "ACTING",
            Self::ElevatedArmed => "ELEVATED_ARMED",
            Self::ElevatedActing => "ELEVATED_ACTING",
        }
    }

    const fn acting(self) -> bool {
        matches!(self, Self::Acting | Self::ElevatedActing)
    }

    const fn elevated(self) -> bool {
        matches!(self, Self::ElevatedArmed | Self::ElevatedActing)
    }
}

/// The line's message beyond the session itself. `Warning` is sent once the server knows input may
/// still be held, and draws the line double and amber until the helper exits. `Cut` is sent when
/// the user stops the agent and lasts until the next session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Tone {
    Normal,
    Cut,
    Warning,
}

impl Tone {
    fn parse(value: &str) -> Option<Self> {
        match value {
            "NORMAL" => Some(Self::Normal),
            "CUT" => Some(Self::Cut),
            "WARNING" => Some(Self::Warning),
            _ => None,
        }
    }

    const fn state(self) -> &'static str {
        match self {
            Self::Normal => "TONE_NORMAL",
            Self::Cut => "TONE_CUT",
            Self::Warning => "TONE_WARNING",
        }
    }
}

#[derive(Clone, Copy)]
enum ProtocolCommand {
    Level {
        sequence: u64,
        level: Level,
    },
    Tone {
        sequence: u64,
        tone: Tone,
    },
    /// Decoration only, so it is never acknowledged.
    Mark(Mark),
    Ping {
        sequence: u64,
    },
    Hide {
        sequence: u64,
        shutdown: bool,
    },
}

fn parse_command(line: &str, expected_generation: u64) -> io::Result<Option<ProtocolCommand>> {
    let fields: Vec<&str> = line.split_ascii_whitespace().collect();
    if fields.len() < 4 || fields[0] != PROTOCOL_PREFIX {
        return Err(protocol_error(format!(
            "invalid native glow protocol command: {line:?}"
        )));
    }
    let generation = fields[1]
        .parse::<u64>()
        .map_err(|error| protocol_error(format!("invalid glow generation: {error}")))?;
    if generation != expected_generation {
        return Ok(None);
    }
    let sequence = fields[2]
        .parse::<u64>()
        .map_err(|error| protocol_error(format!("invalid glow sequence: {error}")))?;
    let command = match fields[3] {
        "LEVEL" if fields.len() == 5 => ProtocolCommand::Level {
            sequence,
            level: Level::parse(fields[4]).ok_or_else(|| {
                protocol_error("LEVEL requires a supported standard or elevated state")
            })?,
        },
        "TONE" if fields.len() == 5 => ProtocolCommand::Tone {
            sequence,
            tone: Tone::parse(fields[4])
                .ok_or_else(|| protocol_error("TONE requires NORMAL, CUT or WARNING"))?,
        },
        // A mark is decoration, and typing marks hold places another application reports. One that
        // makes no sense is dropped, because an error here ends the helper and cancels the input.
        "MARK" => return Ok(Mark::parse(&fields[4..]).map(ProtocolCommand::Mark)),
        "PING" if fields.len() == 4 => ProtocolCommand::Ping { sequence },
        "HIDE" if fields.len() == 4 => ProtocolCommand::Hide {
            sequence,
            shutdown: false,
        },
        "SHUTDOWN" if fields.len() == 4 => ProtocolCommand::Hide {
            sequence,
            shutdown: true,
        },
        _ => {
            return Err(protocol_error(format!(
                "unknown native glow protocol command: {line:?}"
            )));
        }
    };
    Ok(Some(command))
}

fn protocol_error(reason: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, reason.into())
}

fn handle_command(
    command: ProtocolCommand,
    generation: u64,
    output: &mut impl Write,
    visual: &mut VisualState,
    renderer: &mut Renderer<'_>,
) -> io::Result<bool> {
    match command {
        ProtocolCommand::Level { sequence, level } => {
            let now = Instant::now();
            // A new session starts whole; a warning lasts as long as the helper.
            if !visual.visible && renderer.tone == Tone::Cut {
                renderer.tone = Tone::Normal;
            }
            visual.set_level(level, now);
            renderer.present_level(visual.stage(now, renderer.animated), now)?;
            write_state(output, generation, sequence, level.state())?;
            Ok(false)
        }
        ProtocolCommand::Tone { sequence, tone } => {
            // Nothing replaces the warning that a key may still be held.
            if renderer.tone != Tone::Warning {
                renderer.tone = tone;
            }
            if visual.visible {
                let now = Instant::now();
                renderer.render(visual.stage(now, renderer.animated), now)?;
            }
            write_state(output, generation, sequence, tone.state())?;
            Ok(false)
        }
        ProtocolCommand::Mark(mark) => {
            renderer.mark(mark, Instant::now());
            Ok(false)
        }
        ProtocolCommand::Ping { sequence } => {
            write_state(output, generation, sequence, "PONG")?;
            Ok(false)
        }
        ProtocolCommand::Hide { sequence, shutdown } => {
            if visual.visible {
                visual.begin_hide(sequence, shutdown, Instant::now());
                Ok(false)
            } else {
                write_state(
                    output,
                    generation,
                    sequence,
                    if shutdown { "STOPPED" } else { "HIDDEN" },
                )?;
                Ok(shutdown)
            }
        }
    }
}

fn write_state(
    output: &mut impl Write,
    generation: u64,
    sequence: u64,
    state: &str,
) -> io::Result<()> {
    writeln!(output, "{PROTOCOL_PREFIX} {generation} {sequence} {state}")?;
    output.flush()
}

struct VisualState {
    level: Level,
    visible: bool,
    visible_since: Instant,
    transition: Transition,
    growth: Transition,
    pending_hide: Option<PendingHide>,
}

impl VisualState {
    fn new() -> Self {
        let now = Instant::now();
        Self {
            level: Level::Armed,
            visible: false,
            visible_since: now,
            transition: Transition::constant(0.0, now),
            growth: Transition::constant(0.0, now),
            pending_hide: None,
        }
    }

    fn set_level(&mut self, level: Level, now: Instant) {
        // The line is equally strong while acting and while waiting; only the first level of a
        // session fades it in and lets it grow.
        let current = self.transition.value(now).max(INITIAL_VISIBLE_OPACITY);
        let growth = |from: f32| Transition {
            started: now,
            duration: GROW,
            from: f64::from(from.max(FIRST_GROWTH)),
            to: 1.0,
        };
        if !self.visible {
            self.visible = true;
            self.visible_since = now;
            self.growth = growth(FIRST_GROWTH);
            self.transition = Transition {
                started: now,
                duration: FADE_IN,
                from: current,
                to: 1.0,
            };
        } else if self.pending_hide.is_some() {
            self.growth = growth(self.grown(now, true));
            self.transition = Transition {
                started: now,
                duration: FADE_IN,
                from: self.opacity(now, true).max(INITIAL_VISIBLE_OPACITY),
                to: 1.0,
            };
        }
        self.level = level;
        self.pending_hide = None;
    }

    fn begin_hide(&mut self, sequence: u64, shutdown: bool, now: Instant) {
        let fade_start = now.max(self.visible_since + MINIMUM_VISIBLE);
        let fade_from = self.transition.value(fade_start);
        self.pending_hide = Some(PendingHide {
            sequence,
            state: if shutdown { "STOPPED" } else { "HIDDEN" },
            shutdown,
            fade_start,
            finish: fade_start + FADE_OUT,
            from: fade_from,
        });
    }

    /// How much of the line is drawn, 0 to 1. It runs back into the words while it fades. With
    /// Windows animations off it is always whole.
    #[allow(clippy::cast_possible_truncation)]
    fn grown(&self, now: Instant, animated: bool) -> f32 {
        if !animated {
            return 1.0;
        }
        // Both are shares between 0 and 1.
        let grown = self.growth.value(now) as f32;
        match &self.pending_hide {
            Some(hide) if now >= hide.fade_start => {
                let progress = duration_fraction(now - hide.fade_start, FADE_OUT) as f32;
                grown * (1.0 - smooth(progress))
            }
            _ => grown,
        }
    }

    /// Everything about this moment that the renderer needs.
    fn stage(&self, now: Instant, animated: bool) -> Stage {
        let age = now
            .saturating_duration_since(self.visible_since)
            .as_secs_f32();
        let hiding = self
            .pending_hide
            .as_ref()
            .is_some_and(|hide| now >= hide.fade_start);
        Stage {
            level: self.level,
            opacity: self.opacity(now, animated),
            grown: self.grown(now, animated),
            risen: if hiding {
                0.0
            } else {
                smooth((age - RISE.0) / RISE.1)
            },
        }
    }

    /// Opacity of the line. With Windows animations off, fades are skipped: the line is either
    /// fully on or, once a hide has begun, off.
    fn opacity(&self, now: Instant, animated: bool) -> f64 {
        if let Some(hide) = self.pending_hide.as_ref()
            && now >= hide.fade_start
        {
            if !animated {
                return 0.0;
            }
            // Full ink for the first part, so the line is seen running back into the words before
            // it fades.
            let progress = duration_fraction(now - hide.fade_start, FADE_OUT);
            return hide.from * (1.0 - ease(((progress - HOLD_INK) / (1.0 - HOLD_INK)).max(0.0)));
        }
        if animated {
            self.transition.value(now)
        } else {
            self.transition.to
        }
    }

    fn take_completed_hide(&mut self, now: Instant) -> Option<HideCompletion> {
        let pending = self.pending_hide.as_ref()?;
        if now < pending.finish {
            return None;
        }
        let completion = HideCompletion {
            sequence: pending.sequence,
            state: pending.state,
            shutdown: pending.shutdown,
        };
        self.pending_hide = None;
        self.visible = false;
        self.transition = Transition::constant(0.0, now);
        Some(completion)
    }
}

struct PendingHide {
    sequence: u64,
    state: &'static str,
    shutdown: bool,
    fade_start: Instant,
    finish: Instant,
    from: f64,
}

struct HideCompletion {
    sequence: u64,
    state: &'static str,
    shutdown: bool,
}

struct Transition {
    started: Instant,
    duration: Duration,
    from: f64,
    to: f64,
}

impl Transition {
    fn constant(value: f64, now: Instant) -> Self {
        Self {
            started: now,
            duration: Duration::ZERO,
            from: value,
            to: value,
        }
    }

    fn value(&self, now: Instant) -> f64 {
        if self.duration.is_zero() {
            return self.to;
        }
        let progress =
            duration_fraction(now.saturating_duration_since(self.started), self.duration);
        self.from + (self.to - self.from) * ease(progress)
    }
}

fn duration_fraction(elapsed: Duration, duration: Duration) -> f64 {
    (elapsed.as_secs_f64() / duration.as_secs_f64()).clamp(0.0, 1.0)
}

fn ease(value: f64) -> f64 {
    value * value * (3.0 - 2.0 * value)
}

/// What to do about the desktop the foreground window is on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DesktopFollow {
    /// Leave the line where it is.
    Stay,
    Move(GUID),
}

/// A desktop ID from the shell, or `None` when the shell could not name one. The shell reports
/// `TYPE_E_ELEMENTNOTFOUND` for the taskbar, the desktop and the Start surfaces, which belong to
/// every desktop, and an all-zero ID for windows it does not track.
fn usable_desktop<E>(lookup: Result<GUID, E>) -> Option<GUID> {
    lookup.ok().filter(|desktop| *desktop != GUID::zeroed())
}

fn desktop_follow(current: Option<GUID>, foreground: Option<GUID>) -> DesktopFollow {
    match foreground {
        Some(desktop) if current != Some(desktop) => DesktopFollow::Move(desktop),
        _ => DesktopFollow::Stay,
    }
}

/// What a topology poll does with a monitor reading.
#[derive(Debug, PartialEq, Eq)]
enum Topology {
    Monitors(Vec<Monitor>),
    /// Windows reported no usable display while nothing needs the line: it stays hidden and the
    /// next poll reads again.
    RetryLater(TopologyGap),
}

/// A hidden line tells the server nothing, so a gap in the reading waits for the next poll
/// instead of ending the helper. A shown line, and a LEVEL acknowledgement, which tells the
/// server the line is visible, need a display, so for them a gap is an error.
fn line_topology(reading: Vec<Monitor>, line_needed: bool) -> io::Result<Topology> {
    match usable_monitors(reading) {
        Ok(monitors) => Ok(Topology::Monitors(monitors)),
        Err(gap) if !line_needed => Ok(Topology::RetryLater(gap)),
        Err(gap) => Err(gap.into()),
    }
}

/// How the line looks and how far it has grown, for one frame.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Stage {
    level: Level,
    /// 0 to 1, for the whole line.
    opacity: f64,
    /// 0 to 1, out of the words both ways.
    grown: f32,
    /// How far the loops have risen out of the line, 0 to 1.
    risen: f32,
}

struct Renderer<'com> {
    desktops: VirtualDesktops<'com>,
    desktop_id: Option<GUID>,
    monitors: Vec<Monitor>,
    borders: Vec<Border>,
    marks: Marks,
    pointer: Follower,
    visible: bool,
    /// The last reading was a gap, already logged.
    gap: bool,
    /// Mirrors the Windows "Show animations" setting; re-read on every topology poll.
    animated: bool,
    palette: Palette,
    text_scale: f32,
    tone: Tone,
}

impl<'com> Renderer<'com> {
    fn new(desktops: VirtualDesktops<'com>) -> io::Result<Self> {
        let mut renderer = Self {
            desktops,
            desktop_id: None,
            monitors: Vec::new(),
            borders: Vec::new(),
            marks: Marks::default(),
            pointer: Follower::new(Instant::now()),
            visible: false,
            gap: false,
            animated: animations_enabled(),
            palette: Palette::system(),
            text_scale: text_scale(),
            tone: Tone::Normal,
        };
        renderer.sync_topology(false)?;
        Ok(renderer)
    }

    /// Re-reads displays, colours and animation settings. `line_needed` is set for a LEVEL
    /// acknowledgement; a line already shown needs its displays too.
    fn sync_topology(&mut self, line_needed: bool) -> io::Result<()> {
        self.animated = animations_enabled();
        self.palette = Palette::system();
        self.text_scale = text_scale();
        let monitors = match line_topology(read_monitors()?, line_needed || self.visible)? {
            Topology::Monitors(monitors) => monitors,
            Topology::RetryLater(gap) => {
                // Logged when the gap starts, not at every poll while it lasts.
                if !self.gap {
                    eprintln!(
                        "{}",
                        serde_json::json!({"event": "desktop_glow_display_gap", "reason": gap.to_string()})
                    );
                }
                self.gap = true;
                return Ok(());
            }
        };
        self.gap = false;
        if monitors != self.monitors {
            let mut replacement = Vec::with_capacity(monitors.len());
            for monitor in monitors.iter().copied() {
                replacement.push(Border::create(monitor)?);
            }
            self.borders = replacement;
            self.monitors = monitors;
            self.desktop_id = None;
        }
        self.follow_foreground_desktop();
        // Keep a visible line above windows that became topmost after it.
        if self.visible {
            for window in self.windows() {
                window.position(true)?;
            }
        }
        Ok(())
    }

    fn windows(&self) -> impl Iterator<Item = &InkWindow> {
        self.borders
            .iter()
            .flat_map(|border| border.strips.iter().map(|strip| &strip.window))
    }

    /// Moves the line to the virtual desktop of the foreground window. The shell cannot map every
    /// window to a desktop (the taskbar, the desktop and Start have none), and a window can close
    /// between the two calls; none of that may end the helper, which would cancel the agent's
    /// input. The line then stays where it is, as the session tab does.
    fn follow_foreground_desktop(&mut self) {
        let foreground = window::foreground();
        let found = if foreground.is_invalid() {
            None
        } else {
            usable_desktop(self.desktops.desktop_of(foreground))
        };
        let DesktopFollow::Move(desktop_id) = desktop_follow(self.desktop_id, found) else {
            return;
        };
        let mut moved = true;
        for window in self.windows() {
            moved &= self
                .desktops
                .move_window(window.window.handle(), &desktop_id)
                .is_ok();
            // A line that cannot be repositioned is retried with the next poll.
            let _ = window.position(self.visible);
        }
        // Remember the desktop only once every window is on it, so a failed move is retried.
        if moved {
            self.desktop_id = Some(desktop_id);
        }
    }

    fn set_visible(&mut self, visible: bool) -> io::Result<()> {
        self.visible = visible;
        if !visible {
            self.marks.clear();
        }
        for border in &mut self.borders {
            for strip in &mut border.strips {
                strip.window.show(visible)?;
            }
            if !visible {
                border.drawn = None;
            }
        }
        Ok(())
    }

    fn present_level(&mut self, stage: Stage, now: Instant) -> io::Result<()> {
        // A LEVEL acknowledgement authorizes the parent to mutate input, so first move the line to
        // the foreground desktop where the shell can tell, and give it a visible frame. Without a
        // usable display this refuses the acknowledgement.
        self.sync_topology(true)?;
        if !self.visible {
            self.pointer = Follower::new(now);
        }
        self.render(stage, now)?;
        self.set_visible(true)
    }

    /// Draws a frame. Returns whether anything still moves, so the next frame should come soon.
    fn render(&mut self, stage: Stage, now: Instant) -> io::Result<bool> {
        let (tone, style) = match self.tone {
            Tone::Warning => (PenTone::Warning, LineStyle::Double),
            Tone::Cut | Tone::Normal => {
                let admin = stage.level.elevated();
                let style = if self.tone == Tone::Cut {
                    LineStyle::Cut
                } else {
                    session_style(admin, &self.palette)
                };
                (PenTone::Session { admin }, style)
            }
        };
        let inks = pen_inks(tone, &self.palette);
        // The loops need Windows animations, and a session that is running normally.
        let looping = self.animated && matches!(style, LineStyle::Plain | LineStyle::Bold);
        let mut moving = stage.grown < 1.0 || stage.opacity < 1.0;
        if looping {
            self.pointer.advance(cursor(), stage.level.acting(), now);
            moving |= self.pointer.moving(now);
        }
        let alpha = opacity_byte(stage.opacity);
        for border in &mut self.borders {
            let motion = looping
                .then(|| border.motion(&self.pointer, stage.risen, now))
                .flatten();
            moving |= border.easing();
            border.render(
                Picture {
                    inks,
                    style,
                    grown: stage.grown,
                    motion,
                    gap: words_gap(border.monitor.width(), border.monitor.dpi, self.text_scale),
                },
                alpha,
            )?;
        }
        moving |= self.marks.render(inks, self.animated, now);
        Ok(moving)
    }

    fn mark(&mut self, mark: Mark, now: Instant) {
        if !self.visible {
            return;
        }
        if matches!(mark, Mark::Click { .. } | Mark::Press | Mark::Typed { .. }) {
            self.pointer.push(now);
        }
        self.marks.add(mark, &self.monitors, now);
    }
}

#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
fn opacity_byte(opacity: f64) -> u8 {
    // Clamped to 0..=255 first, so the conversion is exact.
    (opacity.clamp(0.0, 1.0) * 255.0).round() as u8
}

/// The pointer in signed virtual-desktop pixels, or `None` while another desktop has it.
fn cursor() -> Option<(f32, f32)> {
    let point = pointer().ok()?;
    Some((pixels(point.x), pixels(point.y)))
}

#[allow(clippy::cast_precision_loss)]
fn pixels(value: i32) -> f32 {
    // Desktop coordinates are far inside the exactly representable range.
    value as f32
}

/// The loops have a little weight: they trail the pointer on a spring and settle, instead of being
/// glued to it. In virtual-desktop pixels.
struct Follower {
    at: Option<(f32, f32)>,
    speed: (f32, f32),
    target: (f32, f32),
    last: Instant,
    /// When the pointer last moved or an action last ran.
    busy: Instant,
    pushed: Option<Instant>,
}

impl Follower {
    /// Stiffness and damping of the spring, per second.
    const PULL: f32 = 190.0;
    const DRAG: f32 = 19.0;

    fn new(now: Instant) -> Self {
        Self {
            at: None,
            speed: (0.0, 0.0),
            target: (0.0, 0.0),
            last: now,
            busy: now,
            pushed: None,
        }
    }

    fn push(&mut self, now: Instant) {
        self.pushed = Some(now);
        self.busy = now;
    }

    fn advance(&mut self, pointer: Option<(f32, f32)>, acting: bool, now: Instant) {
        if let Some(pointer) = pointer {
            if pointer != self.target {
                self.busy = now;
            }
            self.target = pointer;
        }
        if acting {
            self.busy = now;
        }
        let (mut x, mut y) = *self.at.get_or_insert(self.target);
        // Fixed steps keep the spring stable whatever the frame rate; after a long pause it only
        // needs to have arrived.
        let mut left = (now.saturating_duration_since(self.last).as_secs_f32()).min(0.5);
        self.last = now;
        while left > 0.0 {
            let step = left.min(0.008);
            left -= step;
            let pull = |at: f32, target: f32, speed: f32| {
                speed + ((target - at) * Self::PULL - speed * Self::DRAG) * step
            };
            self.speed = (
                pull(x, self.target.0, self.speed.0),
                pull(y, self.target.1, self.speed.1),
            );
            x += self.speed.0 * step;
            y += self.speed.1 * step;
        }
        let still = (self.target.0 - x).hypot(self.target.1 - y) < 0.3
            && self.speed.0.hypot(self.speed.1) < 4.0;
        if still {
            self.speed = (0.0, 0.0);
            (x, y) = self.target;
        }
        self.at = Some((x, y));
    }

    /// 0 while the agent works, 1 once nothing has happened for a moment.
    fn rest(&self, now: Instant) -> f32 {
        smooth((now.saturating_duration_since(self.busy).as_secs_f32() - 0.6) / 0.9)
    }

    /// 0 to 1: in at once, then easing back out.
    fn pressed(&self, now: Instant) -> f32 {
        self.pushed.map_or(0.0, |pushed| {
            let age = now.saturating_duration_since(pushed).as_secs_f32();
            let push = (age / 0.04).min(1.0) * (-age * 8.0).exp();
            if push < 0.02 && age > 0.1 { 0.0 } else { push }
        })
    }

    fn moving(&self, now: Instant) -> bool {
        let rest = self.rest(now);
        self.at != Some(self.target)
            || (rest > 0.0 && rest < 1.0)
            || self.pushed.is_some_and(|pushed| {
                now.saturating_duration_since(pushed) < Duration::from_secs(1)
            })
    }
}

/// Everything one frame of a border depends on; a strip repaints only where this changes it.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Picture {
    inks: Inks,
    style: LineStyle,
    grown: f32,
    motion: Option<Motion>,
    /// The columns of the top side that belong to the session tab.
    gap: (i32, i32),
}

/// The line around one display: a thin window along each edge, so the middle of the screen has no
/// window of ours over it.
struct Border {
    monitor: Monitor,
    strips: Vec<Strip>,
    /// How much of the loops this display shows, 0 to 1; they leave with the pointer.
    presence: f32,
    last: Option<Instant>,
    drawn: Option<Drawn>,
}

struct Drawn {
    picture: Picture,
    alpha: u8,
    touched: Touched,
}

/// One window of a border and the part of the display it covers, in pixels from the display's own
/// corner.
struct Strip {
    window: InkWindow,
    /// 0 top, 1 right, 2 bottom, 3 left.
    side: usize,
    left: i32,
    top: i32,
}

/// The four strips of a display: left, top, width and height from the display's corner, in the
/// order top, right, bottom, left. The corners belong to the top and the bottom.
fn strip_bounds(monitor: Monitor) -> [(i32, i32, i32, i32); 4] {
    let (width, height) = (monitor.width(), monitor.height());
    #[allow(clippy::cast_possible_truncation)]
    // A small DIP length at a bounded scale.
    let reach = (REACH * monitor.sheet().s).ceil() as i32;
    let top = reach.min((height + 1) / 2);
    let bottom = reach.min(height - top);
    let side = reach.min((width + 1) / 2);
    let between = height - top - bottom;
    [
        (0, 0, width, top),
        (
            width - side.min(width - side),
            top,
            side.min(width - side),
            between,
        ),
        (0, height - bottom, width, bottom),
        (0, top, side, between),
    ]
}

impl Border {
    fn create(monitor: Monitor) -> io::Result<Self> {
        let mut strips = Vec::with_capacity(4);
        for (side, (left, top, width, height)) in strip_bounds(monitor).into_iter().enumerate() {
            // A display smaller than its own border has nothing left between top and bottom.
            if width <= 0 || height <= 0 {
                continue;
            }
            strips.push(Strip {
                window: InkWindow::create(Area {
                    left: monitor.left + left,
                    top: monitor.top + top,
                    width,
                    height,
                })?,
                side,
                left,
                top,
            });
        }
        Ok(Self {
            monitor,
            strips,
            presence: 0.0,
            last: None,
            drawn: None,
        })
    }

    /// What the loops of this display do, or `None` while it shows none.
    fn motion(&mut self, pointer: &Follower, risen: f32, now: Instant) -> Option<Motion> {
        let (x, y) = pointer.at?;
        let (x, y) = (x - pixels(self.monitor.left), y - pixels(self.monitor.top));
        let (width, height) = (pixels(self.monitor.width()), pixels(self.monitor.height()));
        // The taskbar is outside the area but still belongs to this display.
        let here = x >= 0.0 && x < width && y >= 0.0 && y < height + 120.0 * self.monitor.sheet().s;
        let passed = self.last.replace(now).map_or(0.0, |last| {
            now.saturating_duration_since(last).as_secs_f32()
        });
        let step = passed / 0.25;
        self.presence = if here {
            (self.presence + step).min(1.0)
        } else {
            (self.presence - step).max(0.0)
        };
        let up = risen * smooth(self.presence);
        // Steps too small to see are dropped, so a still pointer needs no repaint.
        let quarter = |value: f32| (value * 4.0).round() / 4.0;
        let fine = |value: f32| (value * 100.0).round() / 100.0;
        (up > 0.01).then(|| Motion {
            x: quarter(x.clamp(0.0, width)),
            y: quarter(y.clamp(0.0, height)),
            vx: pointer.speed.0.round(),
            vy: pointer.speed.1.round(),
            up: fine(up),
            rest: fine(pointer.rest(now)),
            push: fine(pointer.pressed(now)),
        })
    }

    fn easing(&self) -> bool {
        self.presence > 0.0 && self.presence < 1.0
    }

    fn render(&mut self, picture: Picture, alpha: u8) -> io::Result<()> {
        if let Some(drawn) = &mut self.drawn
            && drawn.picture == picture
        {
            if drawn.alpha != alpha {
                drawn.alpha = alpha;
                for strip in &self.strips {
                    strip.window.present(alpha, None)?;
                }
            }
            return Ok(());
        }
        let sheet = self.monitor.sheet();
        let gap = pixels(picture.gap.1 - picture.gap.0);
        let loops = picture
            .motion
            .map_or([None; 4], |motion| bumps(sheet, motion));
        let line = Line::new(sheet, gap, loops);
        let strokes = line.strokes(picture.style, gap, picture.grown);
        let touched = line.touched();
        // Only the loops moved: only the stretch each one was on and is on now changes.
        let before = self
            .drawn
            .as_ref()
            .filter(|drawn| {
                drawn.alpha == alpha
                    && Picture {
                        motion: picture.motion,
                        ..drawn.picture
                    } == picture
            })
            .map(|drawn| drawn.touched);
        for strip in &mut self.strips {
            let part = before.map(|before| strip.changed(sheet, before, touched));
            if part != Some(None) {
                strip.draw(&strokes, picture, sheet.s, part.flatten(), alpha)?;
            }
        }
        self.drawn = Some(Drawn {
            picture,
            alpha,
            touched,
        });
        Ok(())
    }
}

/// The stretch of each side that its loop changes, as [`Line::touched`] gives it.
type Touched = [Option<(f32, f32)>; 4];

impl Strip {
    /// The stretch along this strip that differs between two frames whose loops touched these
    /// parts, or `None` when nothing in it changed. The top and the bottom hold the corners, so a
    /// loop near the end of a side reaches into them.
    fn changed(&self, sheet: Sheet, before: Touched, now: Touched) -> Option<(f32, f32)> {
        let Area { width, height, .. } = self.window.area;
        let own = [before[self.side], now[self.side]];
        let reach = REACH * sheet.s;
        let (top, bottom) = (pixels(self.top), pixels(self.top + height));
        let corner = |side: usize, columns: (f32, f32)| {
            [before[side], now[side]]
                .into_iter()
                .flatten()
                .any(|(from, to)| self.side.is_multiple_of(2) && from < bottom && to > top)
                .then_some(columns)
        };
        let ends = [
            corner(3, (0.0, reach)),
            corner(1, (pixels(width) - reach, pixels(width))),
        ];
        own.into_iter()
            .chain(ends)
            .flatten()
            .reduce(|a, b| (a.0.min(b.0), a.1.max(b.1)))
    }

    /// Draws the strip, or only the stretch `part` along its side, and shows it.
    fn draw(
        &mut self,
        strokes: &[Vec<Dab>],
        picture: Picture,
        s: f32,
        part: Option<(f32, f32)>,
        alpha: u8,
    ) -> io::Result<()> {
        let Area { width, height, .. } = self.window.area;
        let mut dirty = (0, 0, width, height);
        if let Some((from, to)) = part {
            #[allow(clippy::cast_possible_truncation)]
            // Places on a display, widened outwards to whole pixels.
            let (from, to) = (from.floor() as i32, to.ceil() as i32);
            if self.side.is_multiple_of(2) {
                dirty.0 = (from - self.left).clamp(0, width);
                dirty.2 = (to - self.left).clamp(0, width);
            } else {
                dirty.1 = (from - self.top).clamp(0, height);
                dirty.3 = (to - self.top).clamp(0, height);
            }
        }
        let size = |from: i32, to: i32| usize::try_from(to - from).unwrap_or(0);
        let (columns, rows) = (size(dirty.0, dirty.2), size(dirty.1, dirty.3));
        if columns == 0 || rows == 0 {
            return Ok(());
        }
        let mut canvas = Canvas::new(self.left + dirty.0, self.top + dirty.1, columns, rows);
        for stroke in strokes {
            canvas.stroke(stroke, s);
        }
        let surface = &mut self.window.surface;
        let stride = surface.width();
        let (x, y) = (size(0, dirty.0), size(0, dirty.1));
        let pixels = surface.pixels();
        for row in 0..rows {
            pixels[(y + row) * stride + x..][..columns].fill(0);
        }
        canvas.blend(picture.inks, pixels, stride, (x, y));
        if self.side == 0 {
            // The session tab draws these columns.
            let from = size(0, picture.gap.0.clamp(0, width));
            let to = size(0, picture.gap.1.clamp(0, width));
            for row in pixels.chunks_exact_mut(stride) {
                row[from..to].fill(0);
            }
        }
        self.window.present(
            alpha,
            part.map(|_| RECT {
                left: dirty.0,
                top: dirty.1,
                right: dirty.2,
                bottom: dirty.3,
            }),
        )
    }
}

// ---------------------------------------------------------------------------------------------
// Marks
// ---------------------------------------------------------------------------------------------

/// The marks on screen, oldest first. They are decoration: one that cannot be drawn is dropped and
/// never ends the helper, which would cancel the agent's input.
#[derive(Default)]
struct Marks {
    shown: Vec<ShownMark>,
}

struct ShownMark {
    mark: Mark,
    born: Instant,
    /// When the server said that the click changed nothing.
    unchanged: Option<Instant>,
    s: f32,
    /// One for each of its areas.
    windows: Vec<InkWindow>,
    /// The ink and opacity the finished picture was last shown with. `None` while there is still
    /// something to draw.
    finished: Option<(Inks, u8)>,
}

/// More marks than this at once would be noise; the oldest makes room.
const MOST_MARKS: usize = 6;
/// A mark that covers more pixels than this is cut into slices, up to so many.
const SLICE_PIXELS: i64 = 512 * 512;
const MOST_SLICES: i64 = 12;

/// The whole-pixel areas that hold `strokes` with `room` for their ink. A long drag crosses much of
/// a display but is only a thin line, so a large mark is cut along its longer side into slices that
/// are only as deep as the ink in them. Slices never overlap, so no ink is laid down twice.
fn areas(strokes: &[Vec<Dab>], room: f32) -> Vec<Area> {
    // Left, top, right and bottom of every straight piece.
    type Bounds = (i32, i32, i32, i32);
    #[allow(clippy::cast_possible_truncation)]
    // Desktop places, which `Mark::parse` bounds.
    let whole = |value: f32| value as i32;
    let pieces: Vec<Bounds> = strokes
        .iter()
        .flat_map(|stroke| {
            stroke
                .iter()
                .zip(stroke.iter().skip(1).chain(stroke.last()))
        })
        .map(|(a, b)| {
            (
                whole((a.x.min(b.x) - room).floor()),
                whole((a.y.min(b.y) - room).floor()),
                whole((a.x.max(b.x) + room).ceil()),
                whole((a.y.max(b.y) + room).ceil()),
            )
        })
        .collect();
    let around = |a: Bounds, b: Bounds| (a.0.min(b.0), a.1.min(b.1), a.2.max(b.2), a.3.max(b.3));
    let Some(all) = pieces.iter().copied().reduce(around) else {
        return Vec::new();
    };
    let (width, height) = (all.2 - all.0, all.3 - all.1);
    let slices = (i64::from(width) * i64::from(height) / SLICE_PIXELS + 1).min(MOST_SLICES);
    let slices = i32::try_from(slices).unwrap_or(1);
    let across = width >= height;
    let step = width.max(height) / slices + 1;
    (0..slices)
        .filter_map(|slice| {
            let from = if across { all.0 } else { all.1 } + slice * step;
            pieces
                .iter()
                .filter_map(|&(left, top, right, bottom)| {
                    let (left, top, right, bottom) = if across {
                        (left.max(from), top, right.min(from + step), bottom)
                    } else {
                        (left, top.max(from), right, bottom.min(from + step))
                    };
                    (left < right && top < bottom).then_some((left, top, right, bottom))
                })
                .reduce(around)
        })
        .map(|(left, top, right, bottom)| Area {
            left,
            top,
            width: right - left,
            height: bottom - top,
        })
        .collect()
}

impl ShownMark {
    /// How long the mark stays, in seconds.
    const fn stay(&self) -> f32 {
        match self.mark {
            Mark::Typed { .. } => 1.0,
            _ => 1.55,
        }
    }

    /// How long the pen takes to draw the mark, in seconds. The picture stays the same after it.
    const fn drawing(&self) -> f32 {
        match self.mark {
            Mark::Click { presses, .. } if presses > 1 => 0.62,
            Mark::Click { .. } | Mark::Drag { .. } => 0.4,
            Mark::Scroll { .. } => 0.5,
            Mark::Typed { .. } | Mark::Unchanged | Mark::Press => 0.0,
        }
    }

    /// The strokes of the mark `age` seconds after it was made. `None` once it is over.
    fn strokes(&self, age: f32, unchanged: Option<f32>, animated: bool) -> Option<Vec<Vec<Dab>>> {
        if age >= self.stay() {
            return None;
        }
        let s = self.s;
        let place = |(x, y): (i32, i32)| (pixels(x), pixels(y));
        // Quick at first and slow at the end, as a hand draws.
        let drawn = if animated && age < self.drawing() {
            1.0 - (-10.0 * age / self.drawing()).exp2()
        } else {
            1.0
        };
        Some(match self.mark {
            Mark::Click { at, half, presses } => {
                // Words have a known box; a bare point gets one standard ring.
                let radii = if half == (0, 0) {
                    (52.0 * s, 27.0 * s)
                } else {
                    (pixels(half.0) + 13.0 * s, pixels(half.1) + 8.0 * s)
                };
                let turns = if presses > 1 { 2.1 } else { 1.12 };
                let centre = place(at);
                let mut strokes = vec![circle(centre, radii, turns, drawn, s)];
                if unchanged.is_some() {
                    let beside = (
                        centre.0 + radii.0 * 0.86 + 8.0 * s,
                        centre.1 - radii.1 * 0.95 - 12.0 * s,
                    );
                    strokes.extend(question(beside, s));
                }
                strokes
            }
            Mark::Typed { left, right, foot } => {
                vec![wave(pixels(left), pixels(right), pixels(foot) + 6.0 * s, s)]
            }
            Mark::Scroll { at, way } => arrow(place(at), place(way), drawn, s).to_vec(),
            Mark::Drag { from, to } => {
                let mut strokes = dashes(place(from), place(to), s);
                strokes.push(circle(place(to), (44.0 * s, 35.0 * s), 1.12, drawn, s));
                strokes
            }
            Mark::Unchanged | Mark::Press => return None,
        })
    }

    /// Where the finished mark is, on the virtual desktop.
    fn areas(&self) -> Vec<Area> {
        self.strokes(0.0, Some(0.0), false)
            .map_or_else(Vec::new, |strokes| areas(&strokes, 6.0 * self.s))
    }

    fn draw(&mut self, inks: Inks, animated: bool, now: Instant) -> io::Result<bool> {
        let since = |then: Instant| now.saturating_duration_since(then).as_secs_f32();
        let age = since(self.born);
        if age >= self.stay() {
            return Ok(false);
        }
        let alpha = opacity_byte(if animated {
            f64::from(((self.stay() - age) / 0.3).min(1.0))
        } else {
            1.0
        });
        // A finished picture is not drawn again.
        if let Some((ink, shown)) = self.finished
            && ink == inks
        {
            if shown != alpha {
                for window in &self.windows {
                    window.present(alpha, None)?;
                }
                self.finished = Some((inks, alpha));
            }
            return Ok(true);
        }
        let Some(strokes) = self.strokes(age, self.unchanged.map(since), animated) else {
            return Ok(false);
        };
        let areas = self.areas();
        self.windows.truncate(areas.len());
        for (index, area) in areas.into_iter().enumerate() {
            if let Some(window) = self.windows.get_mut(index) {
                window.resize(area)?;
            } else {
                self.windows.push(InkWindow::create(area)?);
            }
            let window = &mut self.windows[index];
            let stride = window.surface.width();
            let mut canvas = Canvas::new(area.left, area.top, stride, window.surface.height());
            for stroke in &strokes {
                canvas.stroke(stroke, self.s);
            }
            let pixels = window.surface.pixels();
            pixels.fill(0);
            canvas.blend(inks, pixels, stride, (0, 0));
            window.present(alpha, None)?;
            if !window.visible {
                window.show(true)?;
            }
        }
        self.finished = (!animated || age >= self.drawing()).then_some((inks, alpha));
        Ok(true)
    }
}

impl Marks {
    fn clear(&mut self) {
        self.shown.clear();
    }

    fn add(&mut self, mut mark: Mark, monitors: &[Monitor], now: Instant) {
        let home = |(x, y): (i32, i32)| {
            monitors.iter().find(|monitor| {
                (monitor.left..monitor.right).contains(&x)
                    && (monitor.top..monitor.bottom).contains(&y)
            })
        };
        if let Mark::Typed { left, right, foot } = &mut mark {
            // Another application says where its caret is. Only a line on a display is drawn, and
            // only as far as the display goes.
            let Some(monitor) = home((*left, *foot)) else {
                return;
            };
            *right = (*right).clamp(*left, monitor.right);
        }
        let at = match mark {
            Mark::Press => return,
            Mark::Unchanged => {
                if let Some(click) = self
                    .shown
                    .iter_mut()
                    .rev()
                    .find(|shown| matches!(shown.mark, Mark::Click { .. }))
                {
                    click.unchanged = Some(now);
                    click.finished = None;
                    // The question stays as long as any mark, however late the answer came.
                    click.born = click.born.max(
                        now.checked_sub(Duration::from_millis(450))
                            .unwrap_or(click.born),
                    );
                }
                return;
            }
            Mark::Click { at, .. } | Mark::Scroll { at, .. } | Mark::Drag { from: at, .. } => at,
            Mark::Typed { left, foot, .. } => {
                // More of the same line lengthens it.
                if let Some(typed) = self.shown.last_mut()
                    && matches!(typed.mark, Mark::Typed { left: l, foot: f, .. } if (l, f) == (left, foot))
                {
                    typed.mark = mark;
                    typed.born = now;
                    typed.finished = None;
                    return;
                }
                (left, foot)
            }
        };
        let s = home(at)
            .or(monitors.first())
            .map_or(1.0, |monitor| monitor.sheet().s);
        if self.shown.len() >= MOST_MARKS {
            self.shown.remove(0);
        }
        self.shown.push(ShownMark {
            mark,
            born: now,
            unchanged: None,
            s,
            windows: Vec::new(),
            finished: None,
        });
    }

    /// Draws every mark and drops those that are over. Returns whether any is left.
    fn render(&mut self, inks: Inks, animated: bool, now: Instant) -> bool {
        self.shown.retain_mut(|shown| {
            shown.draw(inks, animated, now).unwrap_or_else(|error| {
                eprintln!(
                    "{}",
                    serde_json::json!({"event": "desktop_mark_failed", "reason": error.to_string()})
                );
                false
            })
        });
        !self.shown.is_empty()
    }
}

// ---------------------------------------------------------------------------------------------
// Windows
// ---------------------------------------------------------------------------------------------

/// Where a window goes, in signed virtual-desktop pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Area {
    left: i32,
    top: i32,
    width: i32,
    height: i32,
}

/// A click-through, capture-excluded layered window that only shows ink.
struct InkWindow {
    window: OwnWindow,
    area: Area,
    surface: Surface,
    visible: bool,
}

impl InkWindow {
    fn create(area: Area) -> io::Result<Self> {
        let surface = Surface::new(area.width, area.height)?;
        let window = OwnWindow::new(
            window_class()?,
            &WindowSpec {
                title: "ControlFreak Desktop Glow",
                // WindowFromPoint deliberately skips disabled windows. Keeping the purely visual
                // overlay disabled ensures point-integrity checks resolve the application beneath
                // it instead of this same-integrity helper process.
                style: WS_POPUP | WS_DISABLED,
                extended: WS_EX_LAYERED
                    | WS_EX_TRANSPARENT
                    | WS_EX_TOOLWINDOW
                    | WS_EX_NOACTIVATE
                    | WS_EX_TOPMOST,
                left: area.left,
                top: area.top,
                width: area.width,
                height: area.height,
                ..Default::default()
            },
        )?;
        window.hide_from_capture()?;
        let window = Self {
            window,
            area,
            surface,
            visible: false,
        };
        window.position(false)?;
        Ok(window)
    }

    /// Gives the window another place. A new size starts with an empty picture.
    fn resize(&mut self, area: Area) -> io::Result<()> {
        if (area.width, area.height) != (self.area.width, self.area.height) {
            self.surface = Surface::new(area.width, area.height)?;
        }
        self.area = area;
        Ok(())
    }

    fn position(&self, show: bool) -> io::Result<()> {
        let Area {
            left,
            top,
            width,
            height,
        } = self.area;
        window::place(self.window.handle(), (left, top, width, height), show)
            .map_err(|error| windows_error("SetWindowPos", &error))
    }

    fn show(&mut self, visible: bool) -> io::Result<()> {
        self.visible = visible;
        if visible {
            self.position(true)?;
        } else {
            window::hide(self.window.handle());
        }
        Ok(())
    }

    /// Shows the picture at `alpha`; `dirty` names the only part that changed.
    fn present(&self, alpha: u8, dirty: Option<RECT>) -> io::Result<()> {
        let origin = POINT {
            x: self.area.left,
            y: self.area.top,
        };
        Ok(self
            .surface
            .present(self.window.handle(), origin, alpha, dirty)?)
    }
}

/// The line is drawn at physical-pixel monitor bounds, so it refuses to start without per-monitor
/// awareness rather than draw in the wrong place.
fn ensure_dpi_awareness() -> io::Result<()> {
    set_per_monitor_dpi_awareness()
        .map(drop)
        .map_err(|error| io::Error::other(error.to_string()))
}

/// What the helper's windows do with messages: nothing takes the pointer or the focus.
struct InkMessages;

impl Procedure for InkMessages {
    fn answer(_: HWND, message: u32, _: WPARAM, _: LPARAM) -> Option<LRESULT> {
        match message {
            WM_NCHITTEST => Some(LRESULT(isize::try_from(HTTRANSPARENT).unwrap_or(-1))),
            WM_MOUSEACTIVATE => Some(LRESULT(isize::try_from(MA_NOACTIVATE).unwrap_or(3))),
            // Displays, DPI and colours are re-read at once instead of at the next safety poll.
            WM_DISPLAYCHANGE | WM_DPICHANGED | WM_SETTINGCHANGE | WM_SYSCOLORCHANGE
            | WM_THEMECHANGED => {
                TOPOLOGY_DIRTY.store(true, Ordering::Release);
                None
            }
            _ => None,
        }
    }
}

/// The class of the helper's windows, registered at the first use and kept.
fn window_class() -> io::Result<&'static WindowClass<InkMessages>> {
    static CLASS: OnceLock<Result<WindowClass<InkMessages>, CallError>> = OnceLock::new();
    CLASS
        .get_or_init(|| WindowClass::register("ControlFreakNativeGlowWindow"))
        .as_ref()
        .map_err(|error| error.clone().into())
}

#[cfg(test)]
mod tests {
    use super::super::indicator::{
        ButtonState, Doing, Painter, ReadingKind, Rgb, TabKind, TabView, enumerate_monitors,
    };
    use super::super::pen::INK_BLUE;
    use super::*;
    use windows::core::Error as WindowsError;

    #[test]
    fn private_helper_arguments_are_correlated() {
        let arguments = [
            "--desktop-glow-helper".to_owned(),
            "--protocol-generation".to_owned(),
            "42".to_owned(),
        ];
        assert_eq!(
            HelperConfig::parse(&arguments).unwrap(),
            Some(HelperConfig { generation: 42 })
        );
        assert_eq!(HelperConfig::parse(&[]).unwrap(), None);
    }

    #[test]
    fn protocol_rejects_uncorrelated_and_unknown_commands() {
        assert!(parse_command("CFP/1 41 1 PING", 42).unwrap().is_none());
        assert!(matches!(
            parse_command("CFP/1 42 1 LEVEL ELEVATED_ACTING", 42).unwrap(),
            Some(ProtocolCommand::Level {
                level: Level::ElevatedActing,
                ..
            })
        ));
        assert!(matches!(
            parse_command("CFP/1 42 2 TONE WARNING", 42).unwrap(),
            Some(ProtocolCommand::Tone {
                tone: Tone::Warning,
                ..
            })
        ));
        assert!(matches!(
            parse_command("CFP/1 42 0 MARK CLICK -20 30 0 0 1", 42).unwrap(),
            Some(ProtocolCommand::Mark(Mark::Click { at: (-20, 30), .. }))
        ));
        for nonsense in ["CLICK", "WINK", "TYPED 1 2147483647 30"] {
            assert!(
                parse_command(&format!("CFP/1 42 0 MARK {nonsense}"), 42)
                    .unwrap()
                    .is_none(),
                "{nonsense} is dropped and never ends the helper"
            );
        }
        assert!(parse_command("CFP/1 42 3 TONE LOUD", 42).is_err());
        assert!(parse_command("CFP/1 42 1 EXPLODE", 42).is_err());
    }

    const INKS: Inks = Inks {
        ink: INK_BLUE,
        halo: Rgb(255, 255, 255),
        halo_alpha: 204,
    };

    #[test]
    fn strips_cover_the_edges_without_overlapping_at_every_size() {
        for (width, height, dpi) in [
            (1920, 1032, 96),
            (3840, 2064, 192),
            (1081, 1873, 120),
            (90, 70, 96),
            (81, 5, 96),
            (1, 1, 96),
        ] {
            let monitor = Monitor {
                left: -1920,
                top: -300,
                right: -1920 + width,
                bottom: -300 + height,
                dpi,
            };
            let bounds = strip_bounds(monitor);
            let mut covered = 0;
            for (index, a) in bounds.iter().enumerate() {
                assert!(a.0 >= 0 && a.1 >= 0 && a.2 >= 0 && a.3 >= 0, "{bounds:?}");
                assert!(a.0 + a.2 <= width && a.1 + a.3 <= height, "{bounds:?}");
                covered += a.2 * a.3;
                for b in &bounds[..index] {
                    let apart = a.0 + a.2 <= b.0
                        || b.0 + b.2 <= a.0
                        || a.1 + a.3 <= b.1
                        || b.1 + b.3 <= a.1;
                    assert!(apart || a.2 * a.3 == 0 || b.2 * b.3 == 0, "{bounds:?}");
                }
            }
            assert!(covered > 0 && covered <= width * height);
            if width > 400 {
                assert!(
                    covered < width * height / 3,
                    "the middle of the screen stays free: {covered}"
                );
            }
        }
    }

    #[test]
    fn a_frame_that_only_moves_the_loops_matches_a_full_repaint() {
        ensure_dpi_awareness().unwrap();
        let monitor = Monitor::synthetic(1400, 900, 96);
        let picture = |x: f32, y: f32| Picture {
            inks: INKS,
            style: LineStyle::Plain,
            grown: 1.0,
            motion: Some(Motion {
                x,
                y,
                vx: 300.0,
                vy: -200.0,
                up: 1.0,
                rest: 0.0,
                push: 0.5,
            }),
            gap: words_gap(1400, 96, 1.0),
        };
        let mut moved = Border::create(monitor).unwrap();
        for (x, y) in [
            (100.0, 100.0),
            (130.0, 420.0),
            (1300.0, 890.0),
            (420.0, 300.0),
        ] {
            moved.render(picture(x, y), 255).unwrap();
        }
        let mut fresh = Border::create(monitor).unwrap();
        fresh.render(picture(420.0, 300.0), 255).unwrap();
        for (a, b) in moved.strips.iter_mut().zip(&mut fresh.strips) {
            assert!(
                a.window.surface.pixels() == b.window.surface.pixels(),
                "side {} kept a trace of an earlier frame",
                a.side
            );
        }
        // The columns of the session tab stay clear.
        let (from, to) = words_gap(1400, 96, 1.0);
        let top = &mut fresh.strips[0].window.surface;
        let (from, to) = (usize::try_from(from).unwrap(), usize::try_from(to).unwrap());
        for row in top.pixels().chunks_exact(1400) {
            assert!(row[from..to].iter().all(|pixel| *pixel == 0));
        }
    }

    #[test]
    fn the_first_frame_of_a_session_is_already_visible_on_every_display_shape() {
        ensure_dpi_awareness().unwrap();
        for (width, height, dpi) in [(1920, 1032, 96), (1080, 1872, 144), (560, 320, 96)] {
            let mut border = Border::create(Monitor::synthetic(width, height, dpi)).unwrap();
            let picture = Picture {
                inks: INKS,
                style: LineStyle::Plain,
                grown: FIRST_GROWTH,
                motion: None,
                gap: words_gap(width, dpi, 1.0),
            };
            border.render(picture, 255).unwrap();
            let ink: usize = border
                .strips
                .iter_mut()
                .map(|strip| {
                    let pixels = strip.window.surface.pixels();
                    pixels.iter().filter(|pixel| *pixel >> 24 == 255).count()
                })
                .sum();
            assert!(ink > 60, "{width}x{height}: {ink} pixels");
        }
    }

    #[test]
    fn the_line_grows_from_a_visible_start_and_runs_back_at_the_end() {
        let mut visual = VisualState::new();
        let started = Instant::now();
        visual.set_level(Level::Acting, started);
        let grown = |visual: &VisualState, millis| {
            visual.grown(started + Duration::from_millis(millis), true)
        };
        assert!((grown(&visual, 0) - FIRST_GROWTH).abs() < 1e-3);
        assert!(grown(&visual, 400) > grown(&visual, 100));
        assert!((grown(&visual, 900) - 1.0).abs() < 1e-6);
        assert!(
            (visual.grown(started, false) - 1.0).abs() < 1e-6,
            "whole at once with animations off"
        );
        visual.set_level(Level::Armed, started + Duration::from_secs(1));
        assert!(
            (grown(&visual, 1_010) - 1.0).abs() < 1e-6,
            "one growth a session"
        );
        visual.begin_hide(1, false, started + Duration::from_secs(2));
        let opacity = |millis| visual.opacity(started + Duration::from_millis(millis), true);
        assert!(
            grown(&visual, 2_090) < 0.8 && opacity(2_090) > 0.99,
            "it is seen running back before it fades"
        );
        assert!(opacity(2_200) < 0.5);
        assert!(grown(&visual, 2_200) < 0.5, "it runs back while it fades");
        // A session that starts before the line is gone grows on from where it is.
        let again = started + Duration::from_millis(2_100);
        let left = visual.grown(again, true);
        visual.set_level(Level::Acting, again);
        assert!((visual.grown(again, true) - left.max(FIRST_GROWTH)).abs() < 1e-3);
    }

    #[test]
    fn loops_trail_the_pointer_settle_and_then_need_no_frames() {
        let start = Instant::now();
        let mut follower = Follower::new(start);
        follower.advance(Some((100.0, 100.0)), true, start);
        assert_eq!(
            follower.at,
            Some((100.0, 100.0)),
            "no flight on the first frame"
        );
        let mut now = start;
        let mut step = |follower: &mut Follower, pointer, acting| {
            now += Duration::from_millis(16);
            follower.advance(Some(pointer), acting, now);
            now
        };
        let at = step(&mut follower, (500.0, 100.0), false);
        let (x, _) = follower.at.unwrap();
        assert!(x > 100.0 && x < 300.0, "it trails: {x}");
        assert!(follower.moving(at));
        let mut at = at;
        for _ in 0..120 {
            at = step(&mut follower, (500.0, 100.0), false);
        }
        assert_eq!(follower.at, Some((500.0, 100.0)));
        assert!(
            (follower.rest(at) - 1.0).abs() < 1e-6,
            "asleep after two seconds"
        );
        assert!(!follower.moving(at), "a still pointer needs no more frames");
        follower.push(at);
        let pushed = at + Duration::from_millis(40);
        assert!(follower.pressed(pushed) > 0.6);
        assert!(follower.pressed(at + Duration::from_secs(1)).abs() < 1e-6);
    }

    #[test]
    fn a_loop_leaves_with_the_pointer_when_it_goes_to_another_display() {
        ensure_dpi_awareness().unwrap();
        let mut border = Border::create(Monitor::synthetic(1400, 900, 96)).unwrap();
        let start = Instant::now();
        let mut follower = Follower::new(start);
        follower.advance(Some((300.0, 300.0)), true, start);
        assert!(
            border.motion(&follower, 1.0, start).is_none(),
            "it rises first"
        );
        let risen = start + Duration::from_millis(300);
        assert!(border.motion(&follower, 1.0, risen).is_some());
        follower.at = Some((1500.0, 300.0));
        let gone = risen + Duration::from_millis(300);
        assert!(border.motion(&follower, 1.0, gone).is_none());
        assert!(!border.easing());
    }

    #[test]
    fn marks_stay_a_moment_and_a_question_joins_the_last_click() {
        let start = Instant::now();
        let after = |millis| start + Duration::from_millis(millis);
        let monitors = [Monitor::synthetic(1920, 1032, 144)];
        let click = |x| Mark::Click {
            at: (x, 400),
            half: (0, 0),
            presses: 1,
        };
        let mut marks = Marks::default();
        marks.add(Mark::Press, &monitors, start);
        marks.add(Mark::Unchanged, &monitors, start);
        assert!(marks.shown.is_empty(), "neither has a place of its own");
        marks.add(click(300), &monitors, start);
        marks.add(Mark::Unchanged, &monitors, after(900));
        let shown = &marks.shown[0];
        assert!(
            (shown.s - 1.5).abs() < f32::EPSILON,
            "at its display's scale"
        );
        assert!(shown.unchanged.is_some());
        let plain = shown.strokes(0.5, None, true).unwrap().len();
        assert_eq!(
            shown.strokes(0.5, Some(0.0), true).unwrap().len(),
            plain + 2
        );
        assert!(shown.strokes(2.0, None, true).is_none(), "then it is over");
        assert!(
            shown.born > start,
            "the question is seen even when the answer took a while"
        );
        for x in 0..10 {
            marks.add(click(x * 10), &monitors, after(1_000));
        }
        assert_eq!(marks.shown.len(), MOST_MARKS);

        // Typing on one line lengthens one mark; another line starts its own.
        let mut marks = Marks::default();
        let typed = |right, foot| Mark::Typed {
            left: 100,
            right,
            foot,
        };
        for (right, foot) in [(110, 50), (180, 50), (240, 50), (120, 80)] {
            marks.add(typed(right, foot), &monitors, start);
        }
        assert_eq!(marks.shown.len(), 2);
        assert_eq!(marks.shown[0].mark, typed(240, 50));
    }

    #[test]
    fn a_caret_another_application_puts_off_the_display_draws_nothing_there() {
        let monitors = [Monitor::synthetic(1920, 1032, 96)];
        let mut marks = Marks::default();
        for (left, right, foot) in [(-32_000, -31_000, 400), (100, 300, 90_000)] {
            marks.add(Mark::Typed { left, right, foot }, &monitors, Instant::now());
        }
        assert!(marks.shown.is_empty());
        marks.add(
            Mark::Typed {
                left: 100,
                right: 1_000_000,
                foot: 400,
            },
            &monitors,
            Instant::now(),
        );
        for area in marks.shown[0].areas() {
            assert!(area.left + area.width < 1_940, "it ends there: {area:?}");
        }
    }

    #[test]
    fn a_finished_mark_is_drawn_once_and_then_only_faded() {
        ensure_dpi_awareness().unwrap();
        let start = Instant::now();
        let after = |millis| start + Duration::from_millis(millis);
        let monitors = [Monitor::synthetic(1920, 1032, 96)];
        let mut marks = Marks::default();
        // Off every display, so running the test shows nothing on the desktop.
        let click = Mark::Click {
            at: (-30_000, 400),
            half: (0, 0),
            presses: 1,
        };
        marks.add(click, &monitors, start);
        assert!(marks.render(INKS, true, after(100)));
        assert_eq!(marks.shown[0].finished, None, "the pen is still moving");
        assert!(marks.render(INKS, true, after(500)));
        assert_eq!(marks.shown[0].finished, Some((INKS, 255)));

        // Wiping the picture shows whether a later frame draws it again.
        let wipe = |marks: &mut Marks| {
            marks.shown[0].windows[0].surface.pixels().fill(0);
        };
        let drawn = |marks: &mut Marks| {
            let surface = &mut marks.shown[0].windows[0].surface;
            surface.pixels().iter().any(|pixel| *pixel != 0)
        };
        assert!(drawn(&mut marks));
        wipe(&mut marks);
        assert!(marks.render(INKS, true, after(1_400)));
        assert!(!drawn(&mut marks), "a fade only changes the opacity");
        assert!(marks.shown[0].finished.unwrap().1 < 255);
        marks.add(Mark::Unchanged, &monitors, after(1_410));
        assert!(marks.render(INKS, true, after(1_420)));
        assert!(drawn(&mut marks), "the question mark is new");
        assert!(!marks.render(INKS, true, after(4_000)), "then it is gone");
    }

    #[test]
    fn a_mark_fits_its_window_with_room_for_the_ink() {
        let monitors = [Monitor::synthetic(1920, 1032, 96)];
        for mark in [
            Mark::Click {
                at: (300, 300),
                half: (90, 12),
                presses: 2,
            },
            Mark::Typed {
                left: 100,
                right: 300,
                foot: 90,
            },
            Mark::Scroll {
                at: (500, 500),
                way: (0, 1),
            },
            Mark::Drag {
                from: (40, 40),
                to: (700, 300),
            },
        ] {
            let mut marks = Marks::default();
            marks.add(mark, &monitors, Instant::now());
            let shown = &marks.shown[0];
            let [area] = shown.areas()[..] else {
                panic!("a small mark is one piece: {mark:?}");
            };
            for age in [0.0, 0.1, 0.3, 0.9] {
                for animated in [true, false] {
                    let Some(strokes) = shown.strokes(age, None, animated) else {
                        continue;
                    };
                    for dab in strokes.iter().flatten() {
                        let ink = dab.half + 2.6;
                        assert!(dab.x - ink >= pixels(area.left), "{mark:?} {dab:?}");
                        assert!(dab.y - ink >= pixels(area.top), "{mark:?} {dab:?}");
                        assert!(dab.x + ink <= pixels(area.left + area.width));
                        assert!(dab.y + ink <= pixels(area.top + area.height));
                    }
                }
            }
        }
    }

    #[test]
    fn a_long_drag_is_cut_into_small_pieces_that_show_the_same_picture() {
        let monitors = [Monitor::synthetic(3840, 2160, 96)];
        for (from, to) in [
            ((100, 100), (3700, 2000)),
            ((3700, 150), (90, 1900)),
            ((400, 60), (1100, 2050)),
            ((60, 700), (3780, 700)),
        ] {
            let mut marks = Marks::default();
            marks.add(Mark::Drag { from, to }, &monitors, Instant::now());
            let shown = &marks.shown[0];
            let strokes = shown.strokes(1.0, None, true).unwrap();
            let areas = shown.areas();
            let covered: i32 = areas.iter().map(|area| area.width * area.height).sum();
            assert!(covered < 1_100_000, "{covered} pixels for {from:?} {to:?}");
            assert!(areas.len() <= 12);

            let paint = |area: Area, scene: &mut [u32]| {
                let size = |length: i32| usize::try_from(length).unwrap();
                let mut canvas =
                    Canvas::new(area.left, area.top, size(area.width), size(area.height));
                for stroke in &strokes {
                    canvas.stroke(stroke, shown.s);
                }
                canvas.blend(INKS, scene, 3840, (size(area.left), size(area.top)));
            };
            let whole = Area {
                left: 0,
                top: 0,
                width: 3840,
                height: 2160,
            };
            let mut expected = vec![0_u32; 3840 * 2160];
            paint(whole, &mut expected);
            let mut pieces = vec![0_u32; 3840 * 2160];
            for area in areas {
                paint(area, &mut pieces);
            }
            assert!(pieces == expected, "the pieces of {from:?} {to:?} differ");
        }
    }

    #[test]
    fn point_targeting_and_capture_skip_the_line_and_the_marks() {
        ensure_dpi_awareness().unwrap();
        let monitor = enumerate_monitors().unwrap().remove(0);
        let mut border = Border::create(monitor).unwrap();
        border
            .render(
                Picture {
                    inks: INKS,
                    style: LineStyle::Plain,
                    grown: 1.0,
                    motion: None,
                    gap: words_gap(monitor.width(), monitor.dpi, 1.0),
                },
                255,
            )
            .unwrap();
        let mut mark = InkWindow::create(Area {
            left: monitor.left + 100,
            top: monitor.top + 100,
            width: 40,
            height: 40,
        })
        .unwrap();
        mark.surface.pixels().fill(0xff00_00ff);
        mark.present(255, None).unwrap();
        let strips = border.strips.iter_mut().map(|strip| &mut strip.window);
        for window in strips.chain([&mut mark]) {
            window.show(true).unwrap();
            let Area {
                left,
                top,
                width,
                height,
            } = window.area;
            for point in [(16, 16), (width / 2, height / 2)] {
                let point = POINT {
                    x: left + point.0,
                    y: top + point.1,
                };
                assert_ne!(window::at_point(point), Some(window.window.handle()));
            }
            assert!(
                controlfreak_win32::testing::is_hidden_from_capture(window.window.handle()),
                "screenshots never show it"
            );
            window.show(false).unwrap();
        }
    }

    /// A dark application on a light desktop, so both grounds are under the line.
    fn synthetic_desktop(width: usize, height: usize) -> Vec<u32> {
        (0..width * height)
            .map(|index| {
                let (x, y) = (index % width, index / width);
                if x > 900 {
                    0xff1e_2026
                } else if y > 500 {
                    0xffe9_ecf2
                } else {
                    0xffc9_cdd9
                }
            })
            .collect()
    }

    /// One of each mark, over the synthetic desktop.
    fn draw_sample_marks(
        scene: &mut [u32],
        width: usize,
        monitor: Monitor,
        inks: super::super::pen::Inks,
    ) {
        let mut canvas = Canvas::new(0, 0, width, scene.len() / width);
        let mut marks = Marks::default();
        for mark in [
            Mark::Click {
                at: (420, 330),
                half: (0, 0),
                presses: 1,
            },
            Mark::Typed {
                left: 200,
                right: 420,
                foot: 480,
            },
            Mark::Scroll {
                at: (1000, 400),
                way: (0, 1),
            },
            Mark::Drag {
                from: (700, 700),
                to: (1200, 620),
            },
        ] {
            marks.add(mark, &[monitor], Instant::now());
        }
        for shown in &marks.shown {
            for stroke in shown.strokes(0.9, Some(0.2), true).unwrap() {
                canvas.stroke(&stroke, monitor.sheet().s);
            }
        }
        canvas.blend(inks, scene, width, (0, 0));
    }

    fn write_png(path: &std::path::Path, scene: &[u32], width: u32, height: u32) {
        let rgb: Vec<u8> = scene
            .iter()
            .flat_map(|pixel| {
                let [blue, green, red, _] = pixel.to_le_bytes();
                [red, green, blue]
            })
            .collect();
        let file = std::fs::File::create(path).unwrap();
        let mut encoder = png::Encoder::new(std::io::BufWriter::new(file), width, height);
        encoder.set_color(png::ColorType::Rgb);
        encoder.set_depth(png::BitDepth::Eight);
        encoder
            .write_header()
            .unwrap()
            .write_image_data(&rgb)
            .unwrap();
    }

    struct ReviewScene {
        name: &'static str,
        kind: TabKind,
        doing: Doing,
        admin: bool,
        expanded: bool,
        style: Option<LineStyle>,
        dpi: u32,
    }

    const REVIEW_SCENES: [ReviewScene; 23] = [
        ReviewScene {
            name: "in-control",
            kind: TabKind::Waiting { reading: None },
            doing: Doing::Working,
            admin: false,
            expanded: false,
            style: Some(LineStyle::Plain),
            dpi: 96,
        },
        ReviewScene {
            name: "working-clicking",
            kind: TabKind::Working,
            doing: Doing::Clicking,
            admin: false,
            expanded: false,
            style: Some(LineStyle::Plain),
            dpi: 96,
        },
        ReviewScene {
            name: "working-typing",
            kind: TabKind::Working,
            doing: Doing::Typing,
            admin: false,
            expanded: false,
            style: Some(LineStyle::Plain),
            dpi: 96,
        },
        ReviewScene {
            name: "working-pressing-keys",
            kind: TabKind::Working,
            doing: Doing::PressingKeys,
            admin: false,
            expanded: false,
            style: Some(LineStyle::Plain),
            dpi: 96,
        },
        ReviewScene {
            name: "working-scrolling",
            kind: TabKind::Working,
            doing: Doing::Scrolling,
            admin: false,
            expanded: false,
            style: Some(LineStyle::Plain),
            dpi: 96,
        },
        ReviewScene {
            name: "working-dragging",
            kind: TabKind::Working,
            doing: Doing::Dragging,
            admin: false,
            expanded: false,
            style: Some(LineStyle::Plain),
            dpi: 96,
        },
        ReviewScene {
            name: "working-moving-mouse",
            kind: TabKind::Working,
            doing: Doing::Pointing,
            admin: false,
            expanded: false,
            style: Some(LineStyle::Plain),
            dpi: 96,
        },
        ReviewScene {
            name: "working-finding-text",
            kind: TabKind::Working,
            doing: Doing::FindingText,
            admin: false,
            expanded: false,
            style: Some(LineStyle::Plain),
            dpi: 96,
        },
        ReviewScene {
            name: "working-switching-windows",
            kind: TabKind::Working,
            doing: Doing::FocusingWindow,
            admin: false,
            expanded: false,
            style: Some(LineStyle::Plain),
            dpi: 96,
        },
        ReviewScene {
            name: "working-switching-desktops",
            kind: TabKind::Working,
            doing: Doing::SwitchingDesktop,
            admin: false,
            expanded: false,
            style: Some(LineStyle::Plain),
            dpi: 96,
        },
        ReviewScene {
            name: "working-using-app",
            kind: TabKind::Working,
            doing: Doing::UsingControl,
            admin: false,
            expanded: false,
            style: Some(LineStyle::Plain),
            dpi: 96,
        },
        ReviewScene {
            name: "working-generic",
            kind: TabKind::Working,
            doing: Doing::Working,
            admin: false,
            expanded: false,
            style: Some(LineStyle::Plain),
            dpi: 96,
        },
        ReviewScene {
            name: "waiting-reading",
            kind: TabKind::Waiting {
                reading: Some(ReadingKind::Reading),
            },
            doing: Doing::Working,
            admin: false,
            expanded: false,
            style: Some(LineStyle::Plain),
            dpi: 96,
        },
        ReviewScene {
            name: "waiting-watching",
            kind: TabKind::Waiting {
                reading: Some(ReadingKind::Watching),
            },
            doing: Doing::Working,
            admin: false,
            expanded: false,
            style: Some(LineStyle::Plain),
            dpi: 96,
        },
        ReviewScene {
            name: "reading",
            kind: TabKind::Reading { watching: false },
            doing: Doing::Working,
            admin: false,
            expanded: false,
            style: None,
            dpi: 96,
        },
        ReviewScene {
            name: "watching",
            kind: TabKind::Reading { watching: true },
            doing: Doing::Working,
            admin: false,
            expanded: false,
            style: None,
            dpi: 96,
        },
        ReviewScene {
            name: "stopping",
            kind: TabKind::Stopping { releasing: true },
            doing: Doing::Working,
            admin: false,
            expanded: true,
            style: Some(LineStyle::Cut),
            dpi: 96,
        },
        ReviewScene {
            name: "stopped-user",
            kind: TabKind::Stopped,
            doing: Doing::Working,
            admin: false,
            expanded: true,
            style: None,
            dpi: 96,
        },
        ReviewScene {
            name: "stopped-admin",
            kind: TabKind::Stopped,
            doing: Doing::Working,
            admin: true,
            expanded: true,
            style: None,
            dpi: 96,
        },
        ReviewScene {
            name: "admin-working",
            kind: TabKind::Working,
            doing: Doing::Clicking,
            admin: true,
            expanded: false,
            style: Some(LineStyle::Plain),
            dpi: 96,
        },
        ReviewScene {
            name: "held",
            kind: TabKind::InputHeld,
            doing: Doing::Working,
            admin: false,
            expanded: true,
            style: Some(LineStyle::Double),
            dpi: 96,
        },
        ReviewScene {
            name: "handed-back",
            kind: TabKind::HandedBack { after_stop: false },
            doing: Doing::Working,
            admin: false,
            expanded: false,
            style: None,
            dpi: 96,
        },
        ReviewScene {
            name: "handed-back-stopped",
            kind: TabKind::HandedBack { after_stop: true },
            doing: Doing::Working,
            admin: false,
            expanded: false,
            style: None,
            dpi: 96,
        },
    ];

    fn render_review_scene(painter: &Painter, folder: &std::path::Path, spec: &ReviewScene) {
        painter.set_doing(spec.doing);
        let (width, height) = (1600, 900);
        let monitor = Monitor::synthetic(width, height, spec.dpi);
        let (w, h) = (1600_usize, 900_usize);
        let mut scene = synthetic_desktop(w, h);
        let tone = if spec.kind == TabKind::InputHeld {
            PenTone::Warning
        } else {
            PenTone::Session { admin: spec.admin }
        };
        let inks = pen_inks(tone, &Palette::STANDARD);
        let mut lay = |surface: &mut Surface, left: i32, top: i32| {
            let stride = surface.width();
            for (row, line) in surface.pixels().chunks_exact(stride).enumerate() {
                for (x, pixel) in line.iter().enumerate() {
                    let x = usize::try_from(left).unwrap() + x;
                    let y = usize::try_from(top).unwrap() + row;
                    if x < w && y < h {
                        blend(&mut scene[y * w + x], *pixel);
                    }
                }
            }
        };
        if let Some(style) = spec.style {
            let mut border = Border::create(monitor).unwrap();
            border
                .render(
                    Picture {
                        inks,
                        style,
                        grown: 1.0,
                        motion: matches!(style, LineStyle::Plain).then_some(Motion {
                            x: 420.0,
                            y: 330.0,
                            vx: 0.0,
                            vy: 0.0,
                            up: 1.0,
                            rest: if matches!(spec.kind, TabKind::Waiting { .. }) {
                                1.0
                            } else {
                                0.0
                            },
                            push: 0.0,
                        }),
                        gap: words_gap(width, spec.dpi, 1.0),
                    },
                    255,
                )
                .unwrap();
            for strip in &mut border.strips {
                let (left, top) = (strip.left, strip.top);
                lay(&mut strip.window.surface, left, top);
            }
        }
        let view = TabView {
            kind: spec.kind,
            admin: spec.admin,
            expanded: spec.expanded,
        };
        let mut tab = painter
            .paint(view, &Palette::STANDARD, monitor, 1.0)
            .unwrap();
        let left = (width - tab.width) / 2;
        lay(&mut tab.surface, left, 0);
        if let Some(control) = tab.control {
            let mut face = painter
                .paint_button(control.look, ButtonState::Rest, &Palette::STANDARD)
                .unwrap();
            lay(&mut face, left + control.left, control.top);
        }
        if spec.kind == TabKind::Working && spec.doing == Doing::Clicking {
            draw_sample_marks(&mut scene, w, monitor, inks);
        }
        let file = folder.join(format!("composite-{}-{}.png", spec.name, spec.dpi));
        write_png(&file, &scene, 1600, 900);
    }

    /// Composites the helper's line and the server's words over a synthetic desktop, the way they
    /// meet on screen. Set `CONTROLFREAK_INDICATOR_RENDERS` to a folder.
    #[test]
    #[ignore = "writes PNG composites for design review"]
    fn render_review_composites() {
        let Some(folder) = std::env::var_os("CONTROLFREAK_INDICATOR_RENDERS") else {
            return;
        };
        let folder = std::path::PathBuf::from(folder);
        std::fs::create_dir_all(&folder).unwrap();
        ensure_dpi_awareness().unwrap();
        let painter = Painter::new().unwrap();
        for spec in &REVIEW_SCENES {
            render_review_scene(&painter, &folder, spec);
        }
    }

    /// `TYPE_E_ELEMENTNOTFOUND`, which the shell returns for the taskbar, the desktop and Start.
    const SHELL_WINDOW_HAS_NO_DESKTOP: i32 = 0x8002_802B_u32.cast_signed();

    #[test]
    fn shell_windows_without_a_desktop_id_leave_the_line_where_it_is() {
        let shell: Result<GUID, WindowsError> = Err(WindowsError::from_hresult(
            windows::core::HRESULT(SHELL_WINDOW_HAS_NO_DESKTOP),
        ));
        let current = GUID::from_u128(7);
        assert_eq!(usable_desktop(shell), None, "a failed lookup is tolerated");
        assert_eq!(usable_desktop::<()>(Ok(GUID::zeroed())), None);
        assert_eq!(
            desktop_follow(Some(current), None),
            DesktopFollow::Stay,
            "the line stays on its desktop"
        );
        assert_eq!(desktop_follow(None, None), DesktopFollow::Stay);
    }

    #[test]
    fn the_line_follows_a_real_desktop_change_once() {
        let first = GUID::from_u128(1);
        let second = GUID::from_u128(2);
        assert_eq!(
            desktop_follow(None, Some(first)),
            DesktopFollow::Move(first)
        );
        assert_eq!(
            desktop_follow(Some(first), Some(first)),
            DesktopFollow::Stay
        );
        assert_eq!(
            desktop_follow(Some(first), Some(second)),
            DesktopFollow::Move(second)
        );
        assert_eq!(usable_desktop::<()>(Ok(second)), Some(second));
    }

    #[test]
    fn a_hidden_line_waits_out_a_display_gap_but_level_still_needs_a_display() {
        let display = Monitor {
            left: -1920,
            top: -200,
            right: 0,
            bottom: 880,
            dpi: 120,
        };
        assert_eq!(
            line_topology(Vec::new(), false).unwrap(),
            Topology::RetryLater(TopologyGap::NoMonitors),
            "a hidden line keeps the helper running"
        );
        let flat = Monitor {
            right: display.left,
            ..display
        };
        assert_eq!(
            line_topology(vec![display, flat], false).unwrap(),
            Topology::RetryLater(TopologyGap::InvalidBounds)
        );
        assert_eq!(
            line_topology(vec![display], false).unwrap(),
            Topology::Monitors(vec![display]),
            "the next poll recovers"
        );
        let refused = line_topology(Vec::new(), true).unwrap_err();
        assert_eq!(refused.kind(), io::ErrorKind::NotFound);
        assert!(
            refused.to_string().contains("no active monitors"),
            "{refused}"
        );
        assert!(
            line_topology(vec![flat], true).is_err(),
            "LEVEL and a shown line refuse invalid bounds as well"
        );
    }

    #[test]
    fn the_idle_helper_sleeps_long_and_a_shown_line_polls_the_shell() {
        assert!(topology_interval(false) >= Duration::from_secs(1));
        assert_eq!(topology_interval(true), TOPOLOGY_INTERVAL);
    }

    #[test]
    fn the_helper_wait_returns_for_a_posted_command_wake_up() {
        messages::answer_waiting();
        let started = Instant::now();
        wait_for_events(Duration::from_millis(40)).unwrap();
        assert!(started.elapsed() >= Duration::from_millis(30), "times out");
        messages::wake(messages::this_thread());
        let started = Instant::now();
        wait_for_events(Duration::from_secs(5)).unwrap();
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "woken, not polled"
        );
        // Remove the test message so the queue is left empty.
        messages::answer_waiting();
    }

    #[test]
    fn the_line_is_equally_strong_while_acting_and_waiting() {
        let mut visual = VisualState::new();
        let started = Instant::now();
        visual.set_level(Level::Acting, started);
        let settled = started + FADE_IN;
        assert!((visual.opacity(settled, true) - 1.0).abs() < 1e-12);
        visual.set_level(Level::Armed, settled);
        assert!((visual.opacity(settled + Duration::from_millis(50), true) - 1.0).abs() < 1e-12);
    }

    #[test]
    fn disabled_animation_skips_fades_but_keeps_the_minimum_visible_time() {
        let mut visual = VisualState::new();
        let started = Instant::now();
        visual.set_level(Level::Acting, started);
        assert!(
            (visual.opacity(started, false) - 1.0).abs() < 1e-12,
            "no fade in"
        );
        visual.begin_hide(1, false, started);
        assert!(
            (visual.opacity(started + MINIMUM_VISIBLE / 2, false) - 1.0).abs() < 1e-12,
            "a short session still shows for the minimum time"
        );
        assert!(visual.opacity(started + MINIMUM_VISIBLE, false).abs() < 1e-12);
        assert!(
            visual
                .take_completed_hide(started + MINIMUM_VISIBLE)
                .is_none()
        );
        assert!(
            visual
                .take_completed_hide(started + MINIMUM_VISIBLE + FADE_OUT)
                .is_some()
        );
    }

    #[test]
    fn acknowledged_levels_start_with_a_visible_opacity() {
        let mut visual = VisualState::new();
        let started = Instant::now();
        visual.set_level(Level::Acting, started);
        assert!(visual.opacity(started, true) >= INITIAL_VISIBLE_OPACITY);

        visual.begin_hide(1, false, started);
        let nearly_hidden = started + MINIMUM_VISIBLE + FADE_OUT;
        visual.set_level(Level::ElevatedActing, nearly_hidden);
        assert!(visual.opacity(nearly_hidden, true) >= INITIAL_VISIBLE_OPACITY);
        assert!(visual.pending_hide.is_none());
    }

    /// Premultiplied source-over onto an opaque pixel.
    fn blend(destination: &mut u32, source: u32) {
        let alpha = source >> 24;
        let inverse = 255 - alpha;
        let channel = |shift: u32| {
            let over = (source >> shift) & 0xff;
            let under = (*destination >> shift) & 0xff;
            (over + under * inverse / 255).min(255) << shift
        };
        *destination = channel(16) | channel(8) | channel(0);
    }
}
