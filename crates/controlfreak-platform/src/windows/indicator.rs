//! Shared look of the control indicator: the pen line the glow helper draws around every display,
//! and the words the server writes on it. Both processes take geometry and colour from this module
//! and [`super::pen`], so the piece of line painted by one meets the line painted by the other.

#![allow(unsafe_code)]

use std::{
    cell::{Cell, RefCell},
    ffi::c_void,
    io,
    mem::size_of,
    ptr::NonNull,
    time::{Duration, Instant},
};

use super::pen::{self, Canvas, Dab, Inks, LineStyle, Sheet};
use super::win32::{visit_monitors, windows_error};
use windows::{
    Foundation::Numerics::Vector2,
    Win32::{
        Foundation::{COLORREF, D2DERR_RECREATE_TARGET, HWND, POINT, RECT, SIZE},
        Graphics::{
            Direct2D::{
                Common::{
                    D2D_RECT_F, D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_COLOR_F,
                    D2D1_FIGURE_BEGIN_FILLED, D2D1_FIGURE_END_CLOSED, D2D1_PIXEL_FORMAT,
                },
                D2D1_DRAW_TEXT_OPTIONS_NONE, D2D1_FACTORY_TYPE_SINGLE_THREADED,
                D2D1_FEATURE_LEVEL_DEFAULT, D2D1_RENDER_TARGET_PROPERTIES, D2D1_RENDER_TARGET_TYPE,
                D2D1_RENDER_TARGET_TYPE_DEFAULT, D2D1_RENDER_TARGET_TYPE_SOFTWARE,
                D2D1_RENDER_TARGET_USAGE_NONE, D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE,
                D2D1CreateFactory, ID2D1Brush, ID2D1DCRenderTarget, ID2D1Factory,
                ID2D1PathGeometry, ID2D1SolidColorBrush,
            },
            DirectWrite::{
                DWRITE_FACTORY_TYPE_SHARED, DWRITE_FONT_STRETCH_NORMAL, DWRITE_FONT_STYLE_NORMAL,
                DWRITE_FONT_WEIGHT, DWRITE_LINE_METRICS, DWRITE_LINE_SPACING_METHOD_UNIFORM,
                DWRITE_TEXT_METRICS, DWRITE_WORD_WRAPPING_NO_WRAP, DWRITE_WORD_WRAPPING_WRAP,
                DWriteCreateFactory, IDWriteFactory, IDWriteFactory5, IDWriteFontCollection,
                IDWriteTextLayout,
            },
            Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM,
            Gdi::{
                AC_SRC_ALPHA, AC_SRC_OVER, BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BLENDFUNCTION,
                COLOR_HIGHLIGHT, COLOR_HIGHLIGHTTEXT, COLOR_WINDOW, COLOR_WINDOWTEXT,
                CreateCompatibleDC, CreateDIBSection, DIB_RGB_COLORS, DeleteDC, DeleteObject,
                GetMonitorInfoW, GetSysColor, HBITMAP, HDC, HGDIOBJ, HMONITOR, MONITORINFO,
                SelectObject,
            },
        },
        System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_DWORD, RegGetValueW},
        UI::{
            Accessibility::{HCF_HIGHCONTRASTON, HIGHCONTRASTW},
            HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI},
            WindowsAndMessaging::{
                SPI_GETCLIENTAREAANIMATION, SPI_GETHIGHCONTRAST,
                SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, SystemParametersInfoW, ULW_ALPHA,
                UPDATELAYEREDWINDOWINFO, UpdateLayeredWindowIndirect,
            },
        },
    },
    core::{BOOL, Error as WindowsError, IUnknown, Interface, w},
};

/// Rounds a DIP length to whole physical pixels, never below one pixel.
fn scale_px(dip: f32, dpi: u32) -> i32 {
    to_px(dip * scale(dpi)).max(1)
}

#[allow(clippy::cast_precision_loss)]
fn scale(dpi: u32) -> f32 {
    // Monitor DPI values are small (96..=960), so the conversion is exact.
    dpi.max(96) as f32 / 96.0
}

#[allow(clippy::cast_possible_truncation)]
fn to_px(value: f32) -> i32 {
    // Indicator lengths are bounded by monitor sizes, far inside the i32 range.
    value.round() as i32
}

#[allow(clippy::cast_precision_loss)]
fn to_f(value: i32) -> f32 {
    // Pixel coordinates within a monitor are exactly representable.
    value as f32
}

#[allow(clippy::cast_precision_loss)]
fn count_f(value: u32) -> f32 {
    // Line counts are tiny.
    value as f32
}

/// One monitor without its taskbar, in signed virtual-desktop pixels, with its effective DPI. The
/// line runs around what is left of the display, so it never lies over the taskbar.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Monitor {
    pub(crate) left: i32,
    pub(crate) top: i32,
    pub(crate) right: i32,
    pub(crate) bottom: i32,
    pub(crate) dpi: u32,
}

impl Monitor {
    pub(crate) const fn width(self) -> i32 {
        self.right - self.left
    }

    pub(crate) const fn height(self) -> i32 {
        self.bottom - self.top
    }

    /// The same area for the pen, counted from its own corner.
    pub(crate) fn sheet(self) -> Sheet {
        Sheet {
            width: to_f(self.width()),
            height: to_f(self.height()),
            s: scale(self.dpi),
        }
    }

    /// The width and height a tab may take on this display, keeping clear of each edge.
    fn tab_space(self) -> (i32, i32) {
        let clearance = scale_px(TAB_CLEARANCE_DIP, self.dpi);
        (
            (self.width() - 2 * clearance).max(1),
            (self.height() - 2 * clearance).max(1),
        )
    }
}

/// Space kept clear on each side of a tab, in DIPs.
const TAB_CLEARANCE_DIP: f32 = 16.0;

/// Windows reported no display the indicator can be drawn on. Unplugging or waking a display, or
/// a remote session reconnecting, may cause this for a moment, so a hidden indicator reads again
/// at its next poll; a shown one must fail.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TopologyGap {
    NoMonitors,
    InvalidBounds,
}

impl std::fmt::Display for TopologyGap {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::NoMonitors => "Windows reported no active monitors for the indicator",
            Self::InvalidBounds => "Windows reported invalid monitor bounds for the indicator",
        })
    }
}

impl std::error::Error for TopologyGap {}

impl From<TopologyGap> for io::Error {
    fn from(gap: TopologyGap) -> Self {
        let kind = match gap {
            TopologyGap::NoMonitors => io::ErrorKind::NotFound,
            TopologyGap::InvalidBounds => io::ErrorKind::InvalidData,
        };
        Self::new(kind, gap)
    }
}

/// Active monitors sorted by position, so an unchanged layout compares equal between polls.
pub(crate) fn enumerate_monitors() -> io::Result<Vec<Monitor>> {
    Ok(usable_monitors(read_monitors()?)?)
}

/// Every active monitor as Windows reports it, possibly none. Only a failing Windows call is an
/// error here; [`usable_monitors`] judges the reading.
pub(crate) fn read_monitors() -> io::Result<Vec<Monitor>> {
    let mut monitors = Vec::new();
    visit_monitors(|monitor| {
        monitors.push(monitor_info(monitor).map_err(|error| error.to_string())?);
        Ok(())
    })
    .map_err(io::Error::other)?;
    Ok(monitors)
}

/// The monitors sorted by position, or the gap when the indicator has nowhere to draw.
pub(crate) fn usable_monitors(mut monitors: Vec<Monitor>) -> Result<Vec<Monitor>, TopologyGap> {
    if monitors.is_empty() {
        return Err(TopologyGap::NoMonitors);
    }
    if monitors
        .iter()
        .any(|monitor| monitor.width() <= 0 || monitor.height() <= 0)
    {
        return Err(TopologyGap::InvalidBounds);
    }
    monitors.sort_by_key(|monitor| (monitor.left, monitor.top, monitor.right, monitor.bottom));
    Ok(monitors)
}

fn monitor_info(monitor: HMONITOR) -> io::Result<Monitor> {
    let mut info = MONITORINFO {
        cbSize: u32::try_from(size_of::<MONITORINFO>()).unwrap_or(u32::MAX),
        ..Default::default()
    };
    // SAFETY: `info` is correctly sized writable storage and `monitor` came from enumeration.
    if !unsafe { GetMonitorInfoW(monitor, &raw mut info) }.as_bool() {
        return Err(windows_error(
            "GetMonitorInfoW",
            &WindowsError::from_thread(),
        ));
    }
    let (mut dpi_x, mut dpi_y) = (96_u32, 96_u32);
    // SAFETY: Both outputs are writable locals that outlive this synchronous call. A failure keeps
    // the 96 DPI default, which changes only the indicator's size, never its position.
    let _ = unsafe { GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &raw mut dpi_x, &raw mut dpi_y) };
    // The taskbar's strip belongs to the taskbar. A work area Windows cannot name leaves the whole
    // display, which is still the right place.
    let work = info.rcWork;
    let area = if work.right > work.left && work.bottom > work.top {
        work
    } else {
        info.rcMonitor
    };
    Ok(Monitor {
        left: area.left,
        top: area.top,
        right: area.right,
        bottom: area.bottom,
        dpi: dpi_x.max(96),
    })
}

// ---------------------------------------------------------------------------------------------
// Colour and system settings
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Rgb(pub(crate) u8, pub(crate) u8, pub(crate) u8);

impl Rgb {
    fn from_colorref(color: COLORREF) -> Self {
        let [red, green, blue, _] = color.0.to_le_bytes();
        Self(red, green, blue)
    }

    fn d2d(self) -> D2D1_COLOR_F {
        D2D1_COLOR_F {
            r: f32::from(self.0) / 255.0,
            g: f32::from(self.1) / 255.0,
            b: f32::from(self.2) / 255.0,
            a: 1.0,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Palette {
    high_contrast: bool,
    /// The paper inside boxes and around the words.
    paper: Rgb,
    /// The instructions on a card, and the less important ones.
    ink: Rgb,
    quiet: Rgb,
    highlight: Rgb,
    highlight_text: Rgb,
}

impl Palette {
    pub(crate) const STANDARD: Self = Self {
        high_contrast: false,
        paper: Rgb(0xff, 0xff, 0xff),
        ink: Rgb(0x1d, 0x20, 0x33),
        quiet: Rgb(0x4b, 0x50, 0x66),
        highlight: pen::INK_BLUE,
        highlight_text: Rgb(0xff, 0xff, 0xff),
    };

    /// High Contrast uses only the theme's window, window text, highlight and highlight text
    /// colours.
    const fn high_contrast(
        window: Rgb,
        window_text: Rgb,
        highlight: Rgb,
        highlight_text: Rgb,
    ) -> Self {
        Self {
            high_contrast: true,
            paper: window,
            ink: window_text,
            quiet: window_text,
            highlight,
            highlight_text,
        }
    }

    /// The palette for the current Windows contrast setting.
    pub(crate) fn system() -> Self {
        if !high_contrast_enabled() {
            return Self::STANDARD;
        }
        let color = |index| {
            // SAFETY: GetSysColor takes a constant index and returns a value; no pointers.
            Rgb::from_colorref(COLORREF(unsafe { GetSysColor(index) }))
        };
        Self::high_contrast(
            color(COLOR_WINDOW),
            color(COLOR_WINDOWTEXT),
            color(COLOR_HIGHLIGHT),
            color(COLOR_HIGHLIGHTTEXT),
        )
    }
}

/// What the line signals. The helper picks it from its protocol level and tone; the tab picks it
/// from its own state, through the same mapping.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PenTone {
    Session { admin: bool },
    Warning,
}

/// The colours of the pen line and its marks.
pub(crate) fn pen_inks(tone: PenTone, palette: &Palette) -> Inks {
    let ink = if palette.high_contrast {
        palette.highlight
    } else {
        match tone {
            PenTone::Session { admin: false } => pen::INK_BLUE,
            PenTone::Session { admin: true } => pen::INK_RED,
            PenTone::Warning => pen::INK_AMBER,
        }
    };
    Inks {
        ink,
        halo: palette.paper,
        halo_alpha: if palette.high_contrast {
            255
        } else {
            HALO_ALPHA
        },
    }
}

/// The colour of the words on the line. Amber letters need a deeper ink than an amber line to stay
/// readable on their pale edge.
fn word_color(tone: PenTone, palette: &Palette) -> Rgb {
    if palette.high_contrast {
        return palette.ink;
    }
    match tone {
        PenTone::Warning => Rgb(0x8f, 0x4c, 0x00),
        session @ PenTone::Session { .. } => pen_inks(session, palette).ink,
    }
}

fn high_contrast_enabled() -> bool {
    let mut contrast = HIGHCONTRASTW {
        cbSize: u32::try_from(size_of::<HIGHCONTRASTW>()).unwrap_or(0),
        ..Default::default()
    };
    // SAFETY: For SPI_GETHIGHCONTRAST, pvParam is a writable HIGHCONTRASTW whose cbSize matches
    // uiParam; it outlives this synchronous call and is not retained.
    let result = unsafe {
        SystemParametersInfoW(
            SPI_GETHIGHCONTRAST,
            contrast.cbSize,
            Some((&raw mut contrast).cast()),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
    };
    result.is_ok() && contrast.dwFlags.contains(HCF_HIGHCONTRASTON)
}

/// Reads the per-user "Show animations in Windows" setting. Keeps the animated default if the
/// query fails, so an unreadable setting never changes the indicator unexpectedly.
pub(crate) fn animations_enabled() -> bool {
    let mut enabled = BOOL(1);
    // SAFETY: For SPI_GETCLIENTAREAANIMATION, pvParam must point to a writable BOOL that outlives
    // this synchronous call; `enabled` is such a local and is not retained.
    let result = unsafe {
        SystemParametersInfoW(
            SPI_GETCLIENTAREAANIMATION,
            0,
            Some((&raw mut enabled).cast::<c_void>()),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
    };
    result.is_err() || enabled.as_bool()
}

/// The Windows "Text size" accessibility setting, 1.0 to 2.25. It enlarges the words, not the
/// line.
pub(crate) fn text_scale() -> f32 {
    let mut value = 100_u32;
    let mut size = u32::try_from(size_of::<u32>()).unwrap_or(4);
    // SAFETY: The key, value name and type filter are constants; `value` and `size` are writable
    // locals sized for a REG_DWORD and outlive this synchronous call.
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            w!("Software\\Microsoft\\Accessibility"),
            w!("TextScaleFactor"),
            RRF_RT_REG_DWORD,
            None,
            Some((&raw mut value).cast()),
            Some(&raw mut size),
        )
    };
    if status.is_err() {
        return 1.0;
    }
    f32::from(u16::try_from(value.clamp(100, 225)).unwrap_or(100)) / 100.0
}

/// How a control looks: at rest, under the pointer, and while pressed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ButtonState {
    Rest,
    Hot,
    Pressed,
}

impl ButtonState {
    pub(crate) const ALL: [Self; 3] = [Self::Rest, Self::Hot, Self::Pressed];
}

/// Fill and label colours of a control. Paper and ink at rest, a tint of the ink under the
/// pointer, and the two swapped while pressed. High Contrast has two looks, the window colours and
/// the highlight colours.
fn button_tones(state: ButtonState, tone: PenTone, palette: &Palette) -> (Rgb, Rgb) {
    if palette.high_contrast {
        return match state {
            ButtonState::Rest => (palette.paper, palette.ink),
            ButtonState::Hot | ButtonState::Pressed => (palette.highlight, palette.highlight_text),
        };
    }
    let ink = word_color(tone, palette);
    let tint = match tone {
        PenTone::Session { admin: false } => Rgb(0xdd, 0xe1, 0xff),
        PenTone::Session { admin: true } => Rgb(0xff, 0xdd, 0xe1),
        PenTone::Warning => Rgb(0xff, 0xe9, 0xcf),
    };
    match state {
        ButtonState::Rest => (palette.paper, ink),
        ButtonState::Hot => (tint, ink),
        ButtonState::Pressed => (ink, palette.paper),
    }
}

/// The line and the words fade in over the same time, from the same opacity, on the same smoothstep
/// curve, so they arrive together.
pub(crate) const FADE_IN: Duration = Duration::from_millis(150);
/// The opacity a fade-in starts from, so its first frame is already visible.
pub(crate) const FADE_IN_FROM: f32 = 0.18;

// ---------------------------------------------------------------------------------------------
// What the tab says
// ---------------------------------------------------------------------------------------------

/// How long the tab introduces a new session before it says what the agent is doing.
const INTRO: Duration = Duration::from_secs(3);
/// Waiting shows only after this long without an action, so quick actions never flicker.
const WAITING_DELAY: Duration = Duration::from_secs(1);
/// How long "This PC is yours again" stays, with or without animations.
const HANDBACK_AFTER_STOP: Duration = Duration::from_millis(2_500);
/// A normal end of a session hands the PC back quietly and quickly, so the tab is dormant again
/// soon after `end_control_session`.
const HANDBACK: Duration = Duration::from_secs(1);
/// How long "reading the screen" stays after the last observation, so a quick capture is still
/// seen.
pub(crate) const READING: Duration = Duration::from_millis(1_500);
/// A session that starts this soon after the last one ended skips the introduction, so
/// an agent working through one-shot actions does not keep re-announcing itself.
const RETURN_GRACE: Duration = Duration::from_mins(1);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Activity {
    /// No indicator level has been acknowledged yet in this session.
    Idle,
    Waiting,
    Working,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StopStatus {
    Ready,
    Draining,
    Stopped,
    /// The user's own stop, draining or drained, which the user may reverse (see
    /// `StopController::user_may_rearm`).
    ByUser,
    CleanupFailed,
}

impl StopStatus {
    pub(crate) fn parse(status: &str) -> Self {
        match status {
            "draining" => Self::Draining,
            "stopped" => Self::Stopped,
            "cleanup_failed" => Self::CleanupFailed,
            _ => Self::Ready,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TabKind {
    Working,
    Waiting,
    Stopping,
    InputHeld,
    HandedBack {
        after_stop: bool,
    },
    /// The user stopped the agent and can let it use the PC again with the Allow again button.
    /// It stays until the user does, or until the server exits.
    Stopped,
    /// An observation tool is reading the screen. No session is owned and no input is sent.
    Reading,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct TabView {
    pub(crate) kind: TabKind,
    pub(crate) admin: bool,
    pub(crate) expanded: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct TabInputs {
    pub(crate) session_active: bool,
    pub(crate) stop: StopStatus,
    pub(crate) activity: Activity,
    /// How many actions have been acknowledged so far; a change means an action ran, even one
    /// that started and finished between two polls.
    pub(crate) actions: u64,
    pub(crate) elevated: bool,
    /// An observation tool read the screen within [`READING`].
    pub(crate) reading: bool,
}

/// Decides what the tab shows. Precedence, highest first: input may be held (until the server
/// exits); stopping (at once on Esc or a client stop); working (at once when an action starts);
/// waiting (only after [`WAITING_DELAY`] without an action); stopped by the user (after the
/// session ends, until the user allows input again); handed back (after a session ends, for
/// [`HANDBACK`], cleared at once by a new session); reading the screen (an observation with no
/// session, for [`READING`]).
#[derive(Debug, Default)]
pub(crate) struct TabModel {
    session_started: Option<Instant>,
    introduce: bool,
    last_working: Option<Instant>,
    last_session_end: Option<Instant>,
    handback: Option<(Instant, bool)>,
    seen_actions: u64,
    was_active: bool,
}

impl TabModel {
    pub(crate) fn view(&mut self, now: Instant, input: TabInputs) -> Option<TabView> {
        let admin = input.elevated;
        // The warning never changes its words while someone may be reading them; only a display
        // too short for the full card shortens it (see `Painter::layout`).
        if input.stop == StopStatus::CleanupFailed {
            self.handback = None;
            self.was_active = input.session_active;
            return Some(TabView {
                kind: TabKind::InputHeld,
                admin,
                expanded: true,
            });
        }
        if input.session_active {
            if !self.was_active {
                self.session_started = Some(now);
                self.last_working = None;
                self.introduce = self
                    .last_session_end
                    .is_none_or(|end| now.saturating_duration_since(end) >= RETURN_GRACE);
            }
            self.was_active = true;
            self.handback = None;
            if matches!(
                input.stop,
                StopStatus::Draining | StopStatus::Stopped | StopStatus::ByUser
            ) {
                return Some(TabView {
                    kind: TabKind::Stopping,
                    admin,
                    expanded: true,
                });
            }
            if input.activity == Activity::Working || input.actions != self.seen_actions {
                self.last_working = Some(now);
            }
            self.seen_actions = input.actions;
            let working = self
                .last_working
                .is_some_and(|at| now.saturating_duration_since(at) < WAITING_DELAY);
            let expanded = self.introduce
                && self
                    .session_started
                    .is_some_and(|at| now.saturating_duration_since(at) < INTRO);
            return Some(TabView {
                kind: if working {
                    TabKind::Working
                } else {
                    TabKind::Waiting
                },
                admin,
                expanded,
            });
        }
        if input.stop == StopStatus::ByUser {
            // The user's stop stays on screen with its Allow again button, instead of a handback
            // that would disappear and leave no way back but a restart.
            if self.was_active {
                self.was_active = false;
                self.last_session_end = Some(now);
            }
            self.handback = None;
            return Some(TabView {
                kind: TabKind::Stopped,
                admin: false,
                expanded: true,
            });
        }
        if self.was_active {
            self.was_active = false;
            self.last_session_end = Some(now);
            let after_stop = input.stop != StopStatus::Ready;
            let hold = if after_stop {
                HANDBACK_AFTER_STOP
            } else {
                HANDBACK
            };
            self.handback = Some((now + hold, after_stop));
        }
        match self.handback {
            // A normal end is one quiet row; after a stop, the second line explains that
            // ControlFreak stays stopped.
            Some((until, after_stop)) if now < until => Some(TabView {
                kind: TabKind::HandedBack { after_stop },
                admin: false,
                expanded: after_stop,
            }),
            _ => {
                self.handback = None;
                input.reading.then_some(TabView {
                    kind: TabKind::Reading,
                    admin: false,
                    expanded: false,
                })
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Content {
    title: &'static str,
    status: &'static str,
    /// Recovery steps, each its own short paragraph under the status.
    steps: &'static [&'static str],
    esc: bool,
}

/// The remedy, its escalation, then how to use the server again. Shorter cards drop steps from
/// the end, so the remedy and the escalation are the last to go.
const RECOVERY_STEPS: [&str; 3] = [
    "Press and release any key or mouse button that seems stuck.",
    "If typing or the pointer still misbehaves, sign out or restart Windows.",
    "Restart your agent app to use ControlFreak again.",
];

/// The tab's message as sentences, for screen readers. They hear whole sentences and the same words
/// throughout a session, where the line shows a few that change with every action. The window name
/// normally follows what was painted (see `PaintedTab::spoken`); this is the name for the
/// input-held warning, which always keeps the full card, even where a short display shows less.
pub(crate) fn spoken(view: TabView) -> String {
    say(&content(view), view.admin, !view.expanded)
}

/// Joins a message into sentences: title, what the administrator word means, status, steps, then
/// the stop instruction, in full while a session introduces itself.
fn say(words: &Content, admin: bool, short_esc: bool) -> String {
    let mut sentences = vec![words.title.to_owned()];
    if admin {
        // A bare "Administrator" read aloud does not say what it is about.
        sentences.push("Running as administrator".to_owned());
    }
    if !words.status.is_empty() {
        sentences.push(words.status.trim_end_matches('.').to_owned());
    }
    sentences.extend(
        words
            .steps
            .iter()
            .map(|step| step.trim_end_matches('.').to_owned()),
    );
    if words.esc {
        sentences.push(
            if short_esc {
                "Esc to stop"
            } else {
                "Press Esc to stop"
            }
            .to_owned(),
        );
    }
    sentences.join(". ") + "."
}

const TITLE_ACTIVE: &str = "An agent is using this PC";
const WORKING_STATUS: &str = "ControlFreak is working";
const WAITING_STATUS: &str = "ControlFreak is waiting for the next action";
const READING_TITLE: &str = "ControlFreak is reading the screen";
const READING_STATUS: &str = "It is not using the keyboard or mouse";
const HELD_TITLE: &str = "A key or mouse button may still be held";
const STOPPED_TITLE: &str = "You stopped the agent";
/// The Allow again button takes only a mouse, touch or pen. Screen-reader and voice-control users
/// hear this card (the window name and a system alert) and restart the agent app instead.
const STOPPED_STEPS: [&str; 2] = [
    // A no-break space keeps the button's name on one line.
    "Press Allow\u{a0}again with a mouse, touch or pen to let ControlFreak act.",
    "Using a screen reader or voice control? Restart your agent app instead.",
];
const ADMIN_WORD: &str = "administrator";

fn content(view: TabView) -> Content {
    let plain = |title, status, esc| Content {
        title,
        status,
        steps: &[],
        esc,
    };
    match view.kind {
        TabKind::Working => plain(TITLE_ACTIVE, WORKING_STATUS, true),
        // While the agent waits, Esc belongs to the application: the hook passes it through, so
        // the tab does not offer it. The Stop button still works.
        TabKind::Waiting => plain(TITLE_ACTIVE, WAITING_STATUS, false),
        TabKind::Stopping => plain(
            "Stopping desktop control",
            "ControlFreak is releasing held keys and mouse buttons",
            false,
        ),
        // Shorter forms for short displays are cut from this card in `Painter::layout`.
        TabKind::InputHeld => Content {
            title: HELD_TITLE,
            status: "ControlFreak stopped but could not confirm it released everything.",
            steps: &RECOVERY_STEPS,
            esc: false,
        },
        TabKind::HandedBack { after_stop: false } => plain(
            "This PC is yours again",
            "ControlFreak released the keyboard and mouse",
            false,
        ),
        TabKind::HandedBack { after_stop: true } => plain(
            "This PC is yours again",
            "Restart your agent app to use ControlFreak",
            false,
        ),
        TabKind::Stopped => Content {
            title: STOPPED_TITLE,
            status: "",
            steps: &STOPPED_STEPS,
            esc: false,
        },
        // No session, so no Esc: reading never swallows a key.
        TabKind::Reading => plain(READING_TITLE, READING_STATUS, false),
    }
}

/// What the agent is doing, as far as the backend says, for the words on the line.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum Doing {
    #[default]
    Working,
    Clicking,
    Typing,
    Scrolling,
    Dragging,
    Pointing,
}

impl Doing {
    const ALL: [Self; 6] = [
        Self::Working,
        Self::Clicking,
        Self::Typing,
        Self::Scrolling,
        Self::Dragging,
        Self::Pointing,
    ];

    pub(crate) fn from_code(code: u8) -> Self {
        Self::ALL
            .get(usize::from(code))
            .copied()
            .unwrap_or_default()
    }

    const fn words(self) -> &'static str {
        match self {
            Self::Working => "agent is working",
            Self::Clicking => "agent is clicking",
            Self::Typing => "agent is typing",
            Self::Scrolling => "agent is scrolling",
            Self::Dragging => "agent is dragging",
            Self::Pointing => "agent is pointing",
        }
    }
}

const INTRO_WORDS: &str = "an agent is using this PC";
const WAITING_WORDS: &str = "agent is waiting";
const ESC_LABEL: &str = "esc to stop";

/// The few words written on the line. The whole message is in [`content`], for the window name.
const fn line_words(view: TabView, doing: Doing) -> &'static str {
    match view.kind {
        // A session usually begins waiting for the agent's first action, so the introduction
        // covers both.
        TabKind::Working | TabKind::Waiting if view.expanded => INTRO_WORDS,
        TabKind::Working => doing.words(),
        TabKind::Waiting => WAITING_WORDS,
        TabKind::Stopping => "stopping, letting go of every key",
        TabKind::InputHeld => "a key or mouse button may be stuck",
        TabKind::HandedBack { after_stop: false } => "all yours again",
        TabKind::HandedBack { after_stop: true } => "agent stopped, restart your agent app",
        TabKind::Stopped => "you stopped the agent",
        TabKind::Reading => "agent is reading the screen",
    }
}

/// What the control beside the words says. `esc` is whether Esc stops the agent right now.
const fn control_label(kind: TabKind, esc: bool) -> Option<&'static str> {
    match kind {
        TabKind::Working if esc => Some(ESC_LABEL),
        TabKind::Working | TabKind::Waiting => Some("stop"),
        TabKind::Stopped => Some("allow again"),
        _ => None,
    }
}

const fn pen_tone(view: TabView) -> PenTone {
    match view.kind {
        TabKind::InputHeld => PenTone::Warning,
        _ => PenTone::Session { admin: view.admin },
    }
}

/// How the line beside the words is drawn, or `None` for a message without a line: nothing owns
/// the PC any more, or something only reads the screen.
const fn line_style(view: TabView, palette: &Palette) -> Option<LineStyle> {
    match view.kind {
        TabKind::Working | TabKind::Waiting | TabKind::Stopping => {
            Some(session_style(view.admin, palette))
        }
        TabKind::InputHeld => Some(LineStyle::Double),
        TabKind::HandedBack { .. } | TabKind::Stopped | TabKind::Reading => None,
    }
}

/// How the line of a session is drawn. The glow helper asks the same question.
pub(crate) const fn session_style(admin: bool, palette: &Palette) -> LineStyle {
    if admin && palette.high_contrast {
        LineStyle::Bold
    } else {
        LineStyle::Plain
    }
}

// ---------------------------------------------------------------------------------------------
// Layered-window surface
// ---------------------------------------------------------------------------------------------

/// A premultiplied BGRA DIB selected into a memory DC, presented with `UpdateLayeredWindow`.
pub(crate) struct DibSurface {
    dc: HDC,
    bitmap: HBITMAP,
    previous: HGDIOBJ,
    bits: NonNull<u32>,
    pub(crate) width: usize,
    pub(crate) height: usize,
}

impl DibSurface {
    pub(crate) fn create(width: i32, height: i32) -> io::Result<Self> {
        if width <= 0 || height <= 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "indicator surface dimensions must be positive",
            ));
        }
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: u32::try_from(size_of::<BITMAPINFOHEADER>()).unwrap_or(u32::MAX),
                biWidth: width,
                biHeight: -height,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut raw_bits = std::ptr::null_mut::<c_void>();
        // SAFETY: `info` and the writable pixel-pointer output remain valid for this synchronous
        // call. The returned bitmap and its storage are owned by this surface.
        let bitmap = unsafe {
            CreateDIBSection(
                None,
                &raw const info,
                DIB_RGB_COLORS,
                &raw mut raw_bits,
                None,
                0,
            )
        }
        .map_err(|error| windows_error("CreateDIBSection", &error))?;
        let bits = NonNull::new(raw_bits.cast::<u32>()).ok_or_else(|| {
            // SAFETY: CreateDIBSection returned this owned bitmap, but no pixel storage, so it has
            // not been selected and can be released immediately.
            let _ = unsafe { DeleteObject(bitmap.into()) };
            io::Error::new(
                io::ErrorKind::OutOfMemory,
                "CreateDIBSection returned no pixel storage",
            )
        })?;
        // SAFETY: A null compatible DC creates a process-owned memory DC.
        let dc = unsafe { CreateCompatibleDC(None) };
        if dc.is_invalid() {
            // SAFETY: `bitmap` is owned here and was never selected into a DC.
            let _ = unsafe { DeleteObject(bitmap.into()) };
            return Err(windows_error(
                "CreateCompatibleDC",
                &WindowsError::from_thread(),
            ));
        }
        // SAFETY: Both the memory DC and compatible bitmap are live and owned here.
        let previous = unsafe { SelectObject(dc, bitmap.into()) };
        if previous.is_invalid() {
            // SAFETY: Selection failed, so both independently owned GDI resources can be deleted.
            unsafe {
                let _ = DeleteDC(dc);
                let _ = DeleteObject(bitmap.into());
            }
            return Err(windows_error("SelectObject", &WindowsError::from_thread()));
        }
        Ok(Self {
            dc,
            bitmap,
            previous,
            bits,
            width: usize::try_from(width).unwrap_or(0),
            height: usize::try_from(height).unwrap_or(0),
        })
    }

    pub(crate) fn pixels(&mut self) -> &mut [u32] {
        let len = self.width.saturating_mul(self.height);
        // SAFETY: CreateDIBSection allocated exactly width*height 32-bit pixels. The mutable borrow
        // of the surface guarantees exclusive access for the returned slice lifetime.
        unsafe { std::slice::from_raw_parts_mut(self.bits.as_ptr(), len) }
    }

    /// Presents the surface at `origin`, with `alpha` applied to the whole window for fades.
    pub(crate) fn present(&self, hwnd: HWND, origin: POINT, alpha: u8) -> io::Result<()> {
        self.present_part(hwnd, origin, alpha, None)
    }

    /// Presents the surface, of which only `dirty` changed since the last time.
    pub(crate) fn present_part(
        &self,
        hwnd: HWND,
        origin: POINT,
        alpha: u8,
        dirty: Option<RECT>,
    ) -> io::Result<()> {
        let size = SIZE {
            cx: i32::try_from(self.width).unwrap_or(i32::MAX),
            cy: i32::try_from(self.height).unwrap_or(i32::MAX),
        };
        let source = POINT::default();
        let blend = BLENDFUNCTION {
            BlendOp: u8::try_from(AC_SRC_OVER).unwrap_or(0),
            BlendFlags: 0,
            SourceConstantAlpha: alpha,
            AlphaFormat: u8::try_from(AC_SRC_ALPHA).unwrap_or(1),
        };
        let update = UPDATELAYEREDWINDOWINFO {
            cbSize: u32::try_from(size_of::<UPDATELAYEREDWINDOWINFO>()).unwrap_or(0),
            pptDst: &raw const origin,
            psize: &raw const size,
            hdcSrc: self.dc,
            pptSrc: &raw const source,
            pblend: &raw const blend,
            dwFlags: ULW_ALPHA,
            prcDirty: dirty.as_ref().map_or(std::ptr::null(), std::ptr::from_ref),
            ..Default::default()
        };
        // SAFETY: The caller owns `hwnd`; this surface owns the memory DC and selected DIB, and all
        // parameter structures are locals. The synchronous call retains none of their pointers.
        unsafe { UpdateLayeredWindowIndirect(hwnd, &raw const update) }
            .ok()
            .map_err(|error| windows_error("UpdateLayeredWindowIndirect", &error))
    }

    /// Straight-alpha RGBA rows, for synthetic renders saved as PNG.
    #[cfg(test)]
    fn rgba_rows(&mut self) -> Vec<u8> {
        let mut rgba = Vec::with_capacity(self.width * self.height * 4);
        for pixel in self.pixels().iter().copied() {
            let [blue, green, red, alpha] = pixel.to_le_bytes();
            let straight = |channel: u8| {
                if alpha == 0 {
                    0
                } else {
                    u8::try_from(u32::from(channel) * 255 / u32::from(alpha)).unwrap_or(255)
                }
            };
            rgba.extend_from_slice(&[straight(red), straight(green), straight(blue), alpha]);
        }
        rgba
    }
}

impl Drop for DibSurface {
    fn drop(&mut self) {
        // SAFETY: These resources are owned by this surface. Restoring the previous selection
        // makes the bitmap deletable before the memory DC is released, each exactly once.
        unsafe {
            SelectObject(self.dc, self.previous);
            let _ = DeleteObject(self.bitmap.into());
            let _ = DeleteDC(self.dc);
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Painter
// ---------------------------------------------------------------------------------------------

// Inter 4.1 and Shantell Sans 1.011 (both SIL Open Font License 1.1, see THIRD-PARTY-NOTICES.md),
// subset to Latin-1 and common punctuation so copy edits do not need a new subset.
static INTER_REGULAR: &[u8] = include_bytes!("../../assets/fonts/Inter-Regular.ttf");
static INTER_MEDIUM: &[u8] = include_bytes!("../../assets/fonts/Inter-Medium.ttf");
static SHANTELL_BOLD: &[u8] = include_bytes!("../../assets/fonts/ShantellSans-Bold.ttf");

/// The words on the line, in DIPs.
const HAND_SIZE: f32 = 15.0;
const BODY_SIZE: f32 = 14.0;
/// The recovery steps wrap at this width, in DIPs: wide enough that each step is one line at
/// normal text size, narrow enough to read as a short list.
const DETAIL_WIDTH: f32 = 480.0;
/// Height of a control and of the box drawn inside it. The rest is room for the box's edge.
const CONTROL_HEIGHT: f32 = 32.0;
const CONTROL_INSET: f32 = 3.0;
/// The words keep this far from the line on each side, and the line's thin end this much more.
const WORDS_CLEAR: f32 = 13.0;
const PEN_LIFT: f32 = 20.0;
/// The part of the top side the words get. It fits the longest ones, so the line does not have to
/// move when they change.
const GAP: f32 = 600.0;
/// How opaque the paper of a box is, so a control still shows that it lies over the desktop.
const PAPER_ALPHA: f32 = 0.95;
const HALO_ALPHA: u8 = 204;

/// The typefaces of the tab.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Face {
    /// The hand that writes on the line.
    Hand,
    Regular,
    Medium,
}

/// Draws tabs with Direct2D and DirectWrite on the thread that created it.
pub(crate) struct Painter {
    d2d: ID2D1Factory,
    dwrite: IDWriteFactory,
    fonts: IDWriteFontCollection,
    /// Whether the bundled fonts loaded; otherwise Segoe UI stands in for both.
    bundled: bool,
    /// Replaced when Direct2D loses it, as after a display driver reset (see `Painter::draw`).
    target: RefCell<ID2D1DCRenderTarget>,
    /// Whether tabs may say "esc to stop". Cleared while no keyboard hook is confirmed
    /// installed, so the tab never promises a stop key nothing is listening for.
    esc_hint: Cell<bool>,
    /// What the agent is doing right now, which a working tab says.
    doing: Cell<Doing>,
}

/// A painted tab: the words on the line, the line beside them, and a card with instructions when
/// the message has any. In physical pixels.
pub(crate) struct PaintedTab {
    pub(crate) surface: DibSurface,
    pub(crate) width: i32,
    /// The place kept free for the control that goes with the message, and how it looks.
    pub(crate) control: Option<Control>,
    /// The painted words as sentences, for the window name.
    pub(crate) spoken: String,
}

/// A control beside the words: Stop, or Allow again.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Control {
    /// Its corner in the painted tab.
    pub(crate) left: i32,
    pub(crate) top: i32,
    pub(crate) look: ControlLook,
}

/// Everything the faces of a control depend on, apart from the palette and the pointer.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct ControlLook {
    pub(crate) label: &'static str,
    pub(crate) admin: bool,
    pub(crate) dpi: u32,
    pub(crate) text_scale: f32,
    pub(crate) width: i32,
    pub(crate) height: i32,
}

/// The columns of a display's top side, from its left edge, that the tab draws: the words and the
/// line beside them. The glow helper leaves them clear. A display too narrow for the words and
/// a stretch of line on each side gives the tab all of it.
pub(crate) fn words_gap(width: i32, dpi: u32, text_scale: f32) -> (i32, i32) {
    let s = scale(dpi);
    let gap = to_px(GAP * s * text_scale.clamp(1.0, 2.25));
    if width - gap < to_px(2.0 * (pen::REACH + 40.0) * s) {
        return (0, width);
    }
    let left = (width - gap) / 2;
    (left, left + gap)
}

struct Text {
    layout: IDWriteTextLayout,
    width: f32,
    natural_line: f32,
    baseline: f32,
    lines: u32,
}

impl Text {
    /// Gives every line exactly `line` pixels with the baseline placed the way the design's line
    /// boxes centre text, and returns the baseline offset from the top of the first line.
    fn set_line(&self, line: f32) -> io::Result<f32> {
        let baseline = self.baseline + (line - self.natural_line) / 2.0;
        // SAFETY: The layout is live and owned by this value.
        unsafe {
            self.layout
                .SetLineSpacing(DWRITE_LINE_SPACING_METHOD_UNIFORM, line, baseline)
        }
        .map_err(|error| windows_error("SetLineSpacing", &error))?;
        Ok(baseline)
    }
}

/// A rectangle in physical pixels: left, top, right, bottom.
type Rect = (f32, f32, f32, f32);

/// A text and where it goes: `y` is the top of its first line box.
struct Placed {
    text: Text,
    x: f32,
    y: f32,
    color: Rgb,
}

/// Everything measured before drawing, in physical pixels of the painted bitmap.
struct Layout {
    palette: Palette,
    pen: PenTone,
    /// The painted words as sentences, the window name screen readers read.
    spoken: String,
    width: i32,
    height: i32,
    s: f32,
    /// Left and right end of everything on the line, control included.
    row: (f32, f32),
    row_bottom: f32,
    /// How the line beside the words is drawn, while there is one.
    line: Option<LineStyle>,
    words: Vec<Placed>,
    /// The line under "administrator": its ends and its height.
    underline: Option<(f32, f32, f32)>,
    control: Option<Control>,
    card: Option<Rect>,
    texts: Vec<Placed>,
}

impl Painter {
    pub(crate) fn new() -> io::Result<Self> {
        // SAFETY: Creates a factory owned by the returned interface; no borrowed pointers.
        let d2d: ID2D1Factory =
            unsafe { D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None) }
                .map_err(|error| windows_error("D2D1CreateFactory", &error))?;
        // SAFETY: Creates a shared DirectWrite factory owned by the returned interface.
        let dwrite5: IDWriteFactory5 =
            unsafe { DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED) }
                .map_err(|error| windows_error("DWriteCreateFactory", &error))?;
        let dwrite: IDWriteFactory = dwrite5
            .cast()
            .map_err(|error| windows_error("IDWriteFactory", &error))?;
        let (fonts, bundled) = match load_fonts(&dwrite5) {
            Ok(fonts) => (fonts, true),
            Err(_) => (system_fonts(&dwrite)?, false),
        };
        let target = RefCell::new(create_target(&d2d)?);
        Ok(Self {
            d2d,
            dwrite,
            fonts,
            bundled,
            target,
            esc_hint: Cell::new(true),
            doing: Cell::new(Doing::Working),
        })
    }

    /// Sets whether tabs may offer Esc; returns `true` when that changes what they say.
    pub(crate) fn set_esc_hint(&self, offered: bool) -> bool {
        self.esc_hint.replace(offered) != offered
    }

    /// Whether tabs may offer Esc now.
    pub(crate) fn esc_hint_offered(&self) -> bool {
        self.esc_hint.get()
    }

    /// Sets what a working tab says the agent is doing; returns `true` when that changes.
    pub(crate) fn set_doing(&self, doing: Doing) -> bool {
        self.doing.replace(doing) != doing
    }

    /// Paints `view` for the display `monitor`.
    pub(crate) fn paint(
        &self,
        view: TabView,
        palette: &Palette,
        monitor: Monitor,
        text_scale: f32,
    ) -> io::Result<PaintedTab> {
        let layout = self.layout(view, palette, monitor, text_scale)?;
        let mut surface = DibSurface::create(layout.width, layout.height)?;
        self.draw(&mut surface, &|| self.draw_tab(&layout))?;
        Self::draw_pen(&mut surface, &layout, monitor, text_scale);
        Ok(PaintedTab {
            surface,
            width: layout.width,
            control: layout.control,
            spoken: layout.spoken,
        })
    }

    /// Paints one face of a control: a box drawn with the pen, with its label centred in it.
    pub(crate) fn paint_button(
        &self,
        look: ControlLook,
        state: ButtonState,
        palette: &Palette,
    ) -> io::Result<DibSurface> {
        let s = scale(look.dpi);
        let tone = PenTone::Session { admin: look.admin };
        let size = HAND_SIZE * s * look.text_scale;
        let text = self.text(look.label, Face::Hand, size, None)?;
        let (fill, ink) = button_tones(state, tone, palette);
        let inset = CONTROL_INSET * s;
        let (width, height) = (to_f(look.width), to_f(look.height));
        let outline = pen::box_outline((inset, inset, width - inset, height - inset), s);
        let x = ((width - text.width) / 2.0).round();
        let y = hand_baseline(height / 2.0, size) - text.baseline;
        let mut surface = DibSurface::create(look.width, look.height)?;
        self.draw(&mut surface, &|| {
            self.fill_outline(&outline, fill, palette)?;
            self.draw_at(&text, x, y, ink)
        })?;
        let mut canvas = Canvas::new(0, 0, surface.width, surface.height);
        canvas.stroke(&box_edge(&outline, s), s);
        let stride = surface.width;
        canvas.blend(pen_inks(tone, palette), surface.pixels(), stride, (0, 0));
        Ok(surface)
    }

    /// Wraps `text` within `wrap` and then evens out its lines, so no paragraph ends with a single
    /// word on its own line.
    fn balanced(&self, text: &str, face: Face, size: f32, wrap: f32) -> io::Result<Text> {
        let wrapped = self.text(text, face, size, Some(wrap))?;
        if wrapped.lines < 2 {
            return Ok(wrapped);
        }
        let natural = self.text(text, face, size, None)?.width;
        // Start from an even split and widen by about a word until no extra line appears.
        let mut width = (natural / count_f(wrapped.lines)).ceil();
        while width < wrap {
            let attempt = self.text(text, face, size, Some(width))?;
            if attempt.lines <= wrapped.lines {
                return Ok(attempt);
            }
            width += size * 2.0;
        }
        Ok(wrapped)
    }

    fn text(&self, text: &str, face: Face, size: f32, wrap_width: Option<f32>) -> io::Result<Text> {
        let family = match (self.bundled, face) {
            (false, _) => w!("Segoe UI"),
            (true, Face::Hand) => w!("Shantell Sans"),
            (true, Face::Regular | Face::Medium) => w!("Inter"),
        };
        let weight = DWRITE_FONT_WEIGHT(match face {
            Face::Hand => 700,
            Face::Regular => 400,
            Face::Medium => 500,
        });
        // SAFETY: The family name and locale are static NUL-terminated strings and the font
        // collection is a live COM object; DirectWrite copies what it keeps.
        let format = unsafe {
            self.dwrite.CreateTextFormat(
                family,
                &self.fonts,
                weight,
                DWRITE_FONT_STYLE_NORMAL,
                DWRITE_FONT_STRETCH_NORMAL,
                size,
                w!("en-us"),
            )
        }
        .map_err(|error| windows_error("CreateTextFormat", &error))?;
        let wrapping = if wrap_width.is_some() {
            DWRITE_WORD_WRAPPING_WRAP
        } else {
            DWRITE_WORD_WRAPPING_NO_WRAP
        };
        // SAFETY: `format` is live and owned here.
        unsafe { format.SetWordWrapping(wrapping) }
            .map_err(|error| windows_error("SetWordWrapping", &error))?;
        let wide: Vec<u16> = text.encode_utf16().collect();
        // A pixel of slack keeps a line that exactly fits its measured width from wrapping.
        let max_width = wrap_width.map_or(100_000.0, |width| width + 1.0);
        // SAFETY: `wide` and `format` outlive this synchronous call; DirectWrite copies the text.
        let layout = unsafe {
            self.dwrite
                .CreateTextLayout(&wide, &format, max_width, 100_000.0)
        }
        .map_err(|error| windows_error("CreateTextLayout", &error))?;
        let mut metrics = DWRITE_TEXT_METRICS::default();
        // SAFETY: `metrics` is a writable local for this synchronous call.
        unsafe { layout.GetMetrics(&raw mut metrics) }
            .map_err(|error| windows_error("GetMetrics", &error))?;
        let mut lines = vec![
            DWRITE_LINE_METRICS::default();
            usize::try_from(metrics.lineCount.max(1)).unwrap_or(1)
        ];
        let mut count = 0_u32;
        // SAFETY: `lines` has room for every line the metrics reported, and `count` is writable.
        unsafe { layout.GetLineMetrics(Some(&mut lines), &raw mut count) }
            .map_err(|error| windows_error("GetLineMetrics", &error))?;
        Ok(Text {
            layout,
            width: metrics.width,
            natural_line: lines[0].height,
            baseline: lines[0].baseline,
            lines: count.max(1),
        })
    }

    /// Lays out `view`, making it smaller only as far as the display needs. The input-held warning
    /// first gives up its explanation, then its last step, keeping the remedy and its escalation;
    /// only then does the type step down from the Windows text size, never below 100%.
    fn layout(
        &self,
        view: TabView,
        palette: &Palette,
        monitor: Monitor,
        text_scale: f32,
    ) -> io::Result<Layout> {
        let mut full = content(view);
        full.esc &= self.esc_hint.get();
        let short = Content { status: "", ..full };
        let forms: &[Content] = if view.kind == TabKind::InputHeld {
            &[
                full,
                short,
                Content {
                    steps: &RECOVERY_STEPS[..2],
                    ..short
                },
            ]
        } else {
            &[full]
        };
        let (_, max_height) = monitor.tab_space();
        let gap = words_gap(monitor.width(), monitor.dpi, text_scale);
        let place = |words, scale| self.layout_words(view, words, palette, monitor, gap, scale);
        let mut scale = text_scale.clamp(1.0, 2.25);
        loop {
            for words in forms {
                let layout = place(*words, scale)?;
                if layout.height <= max_height {
                    return Ok(layout);
                }
            }
            if scale <= 1.0 {
                let last = if view.kind == TabKind::InputHeld {
                    Content {
                        steps: &RECOVERY_STEPS[..1],
                        ..short
                    }
                } else {
                    full
                };
                return place(last, scale);
            }
            scale = (scale - 0.25).max(1.0);
        }
    }

    /// Measures everything on the line with letters `t` pixels per design unit.
    fn row(&self, view: TabView, esc: bool, dpi: u32, t: f32) -> io::Result<Row> {
        let s = scale(dpi);
        let hand = |words| self.text(words, Face::Hand, HAND_SIZE * t, None);
        let control_width = |text: &Text| (text.width + 20.0 * t + 2.0 * CONTROL_INSET * s).ceil();
        let title = hand(line_words(view, self.doing.get()))?;
        let admin = if view.admin {
            Some(hand(ADMIN_WORD)?)
        } else {
            None
        };
        let session = matches!(view.kind, TabKind::Working | TabKind::Waiting);
        let control = match control_label(view.kind, esc) {
            Some(label) => Some(ControlLook {
                label,
                admin: view.admin,
                dpi,
                text_scale: t / s,
                // One width for both labels of the Stop button.
                width: to_px(control_width(&hand(if session {
                    ESC_LABEL
                } else {
                    label
                })?)),
                height: to_px(CONTROL_HEIGHT * t),
            }),
            None => None,
        };
        let space = 14.0 * t;
        let between = admin.as_ref().map_or(0.0, |text| space + text.width);
        let after = |width: f32| between + space + width;
        let width = title.width
            + control
                .as_ref()
                .map_or(between, |control| after(to_f(control.width)));
        // The Stop button keeps its size and place while the words of a session change, so it never
        // moves away from a pointer on its way to it: "agent is working" is centred with it, and
        // other words reach further or less far to the left. Every message of the session claims
        // the room of the longest one, so a narrow display makes all of them equally small.
        let (title_end, reach) = if session {
            let usual = hand(Doing::Working.words())?.width;
            let whole = usual + after(width - title.width - between - space);
            let mut longest = usual;
            for words in Doing::ALL
                .map(Doing::words)
                .into_iter()
                .chain([INTRO_WORDS, WAITING_WORDS])
            {
                longest = longest.max(hand(words)?.width);
            }
            let title_end = usual - whole / 2.0;
            (title_end, (longest - title_end).max(whole / 2.0))
        } else {
            (title.width - width / 2.0, width / 2.0)
        };
        Ok(Row {
            title,
            admin,
            control,
            space,
            width,
            title_end,
            reach,
            t,
        })
    }

    /// The instructions of a message that has any, wrapped to `wrap` pixels.
    fn paragraphs(
        &self,
        words: Content,
        palette: &Palette,
        t: f32,
        wrap: f32,
    ) -> io::Result<Vec<(Text, Rgb)>> {
        if words.steps.is_empty() {
            return Ok(Vec::new());
        }
        Some(words.status)
            .filter(|status| !status.is_empty())
            .into_iter()
            .map(|status| (status, Face::Regular, palette.ink))
            .chain(words.steps.iter().enumerate().map(|(index, step)| {
                // The first step is the action, so it is the one set heavier.
                if index == 0 {
                    (*step, Face::Medium, palette.ink)
                } else {
                    (*step, Face::Regular, palette.quiet)
                }
            }))
            .map(|(text, face, color)| {
                self.balanced(text, face, BODY_SIZE * t, wrap)
                    .map(|text| (text, color))
            })
            .collect()
    }

    fn layout_words(
        &self,
        view: TabView,
        words: Content,
        palette: &Palette,
        monitor: Monitor,
        (gap_left, gap_right): (i32, i32),
        text_scale: f32,
    ) -> io::Result<Layout> {
        let s = scale(monitor.dpi);
        let t = s * text_scale;
        let tone = pen_tone(view);
        let margin = 4.0 * s;
        let (max_width, _) = monitor.tab_space();
        let line = line_style(view, palette);
        let gap = if line.is_some() {
            gap_right - gap_left
        } else {
            0
        };
        // The words leave the line room to run up to them. A display that gives its whole top side
        // to the tab has no line there.
        let room = if line.is_some() && gap < monitor.width() {
            to_f(gap) - 2.0 * (WORDS_CLEAR + PEN_LIFT) * s
        } else {
            to_f(max_width) - 2.0 * margin
        };
        let mut row = self.row(view, words.esc, monitor.dpi, t)?;
        if row.reach * 2.0 > room {
            // Shorter words would say less, so the same words are written smaller.
            let smaller = t * room / (row.reach * 2.0) * 0.96;
            row = self.row(view, words.esc, monitor.dpi, smaller)?;
        }

        let pad = 16.0 * s;
        let wrap = (DETAIL_WIDTH * t).min(to_f(max_width) - 2.0 * (pad + margin));
        let paragraphs = self.paragraphs(words, palette, t, wrap)?;
        let card_width = paragraphs
            .iter()
            .map(|(text, _)| text.width)
            .fold(0.0, f32::max)
            + 2.0 * pad;

        // The bitmap: at least the columns the glow helper leaves clear, and even with them, so
        // both are centred on the same pixel.
        let needed = to_px((2.0 * row.reach).max(card_width) + 2.0 * margin);
        let width = needed.max(gap);
        let width = width + (monitor.width() - width).rem_euclid(2);
        let centre = to_f(width) / 2.0;
        // The words sit on the line. Larger type needs more room above it than the line has.
        let middle = (pen::EDGE * s).max(CONTROL_HEIGHT / 2.0 * row.t).round();
        let row_bottom = 2.0 * middle;
        let mut layout = Layout {
            palette: *palette,
            pen: tone,
            spoken: say(&words, view.admin, !view.expanded),
            width,
            height: to_px(row_bottom + margin),
            s,
            row: (0.0, 0.0),
            row_bottom,
            line,
            words: Vec::new(),
            underline: None,
            control: None,
            card: None,
            texts: Vec::new(),
        };
        layout.place_row(row, centre, middle, word_color(tone, palette));
        layout.place_card(paragraphs, centre, card_width, (t, pad, margin))?;
        Ok(layout)
    }
}

/// Everything on the line, measured but not yet placed, in physical pixels.
struct Row {
    title: Text,
    admin: Option<Text>,
    control: Option<ControlLook>,
    /// Between two of them.
    space: f32,
    width: f32,
    /// Where the title ends and the rest follows, from the middle of the display.
    title_end: f32,
    /// How far from the middle the row needs room, on its longer side.
    reach: f32,
    /// Pixels per design unit of its letters.
    t: f32,
}

impl Layout {
    /// Puts the words and the control side by side on the line.
    fn place_row(&mut self, row: Row, centre: f32, middle: f32, color: Rgb) {
        let baseline = hand_baseline(middle, HAND_SIZE * row.t);
        // Counted from the end of the title and rounded only where something is placed, so the
        // control does not shift by a pixel with the width of the words.
        let mut x = centre + row.title_end;
        let from = x - row.title.width;
        self.row = (from, from + row.width);
        let place = |text: Text, x: f32| Placed {
            x: x.round(),
            y: baseline - text.baseline,
            text,
            color,
        };
        self.words.push(place(row.title, from));
        if let Some(text) = row.admin {
            let from = x + row.space;
            x = from + text.width;
            self.underline = Some((from, x, baseline + 4.0 * row.t));
            self.words.push(place(text, from));
        }
        self.control = row.control.map(|look| Control {
            left: to_px(x + row.space),
            top: to_px(middle) - look.height / 2,
            look,
        });
    }

    /// Puts the paragraphs under one another on a card below the row, each baseline on a whole
    /// pixel.
    fn place_card(
        &mut self,
        paragraphs: Vec<(Text, Rgb)>,
        centre: f32,
        width: f32,
        (t, pad, margin): (f32, f32, f32),
    ) -> io::Result<()> {
        if paragraphs.is_empty() {
            return Ok(());
        }
        let left = (centre - width / 2.0).round();
        let top = (self.row_bottom + 8.0 * self.s).round();
        let line = (20.0 * t).round();
        let mut y = top + 11.0 * self.s;
        for (index, (text, color)) in paragraphs.into_iter().enumerate() {
            if index > 0 {
                y += (6.0 * t).round();
            }
            let baseline = text.set_line(line)?;
            let rows = count_f(text.lines);
            self.texts.push(Placed {
                text,
                x: (left + pad).round(),
                y: (y + baseline).round() - baseline,
                color,
            });
            y += line * rows;
        }
        let bottom = (y + 12.0 * self.s).round();
        self.card = Some((left, top, (left + width).round(), bottom));
        self.height = to_px(bottom + margin);
        Ok(())
    }
}

/// Where the baseline of the hand goes so its small letters are centred on `middle`.
fn hand_baseline(middle: f32, size: f32) -> f32 {
    (middle + 0.30 * size).round()
}

fn box_edge(outline: &[(f32, f32)], s: f32) -> Vec<Dab> {
    outline
        .iter()
        .map(|&(x, y)| Dab {
            x,
            y,
            half: 1.1 * s,
        })
        .collect()
}

fn load_fonts(factory: &IDWriteFactory5) -> io::Result<IDWriteFontCollection> {
    // SAFETY: Each call takes live COM objects created here. The in-memory loader copies the font
    // bytes because no owner object is supplied, so nothing borrows the statics afterwards.
    unsafe {
        let loader = factory
            .CreateInMemoryFontFileLoader()
            .map_err(|error| windows_error("CreateInMemoryFontFileLoader", &error))?;
        factory
            .RegisterFontFileLoader(&loader)
            .map_err(|error| windows_error("RegisterFontFileLoader", &error))?;
        let builder = factory
            .CreateFontSetBuilder()
            .map_err(|error| windows_error("CreateFontSetBuilder", &error))?;
        for data in [INTER_REGULAR, INTER_MEDIUM, SHANTELL_BOLD] {
            let file = loader
                .CreateInMemoryFontFileReference(
                    factory,
                    data.as_ptr().cast(),
                    u32::try_from(data.len()).unwrap_or(0),
                    None::<&IUnknown>,
                )
                .map_err(|error| windows_error("CreateInMemoryFontFileReference", &error))?;
            builder
                .AddFontFile(&file)
                .map_err(|error| windows_error("AddFontFile", &error))?;
        }
        let set = builder
            .CreateFontSet()
            .map_err(|error| windows_error("CreateFontSet", &error))?;
        factory
            .CreateFontCollectionFromFontSet(&set)
            .and_then(|collection| collection.cast())
            .map_err(|error| windows_error("CreateFontCollectionFromFontSet", &error))
    }
}

fn system_fonts(factory: &IDWriteFactory) -> io::Result<IDWriteFontCollection> {
    let mut collection = None;
    // SAFETY: `collection` is a writable local that receives an owned COM reference.
    unsafe { factory.GetSystemFontCollection(&raw mut collection, false) }
        .map_err(|error| windows_error("GetSystemFontCollection", &error))?;
    collection.ok_or_else(|| io::Error::other("Windows returned no system font collection"))
}

/// Unit tests draw on the CPU. Many painters are created and dropped on parallel test threads,
/// and some GPU user-mode drivers crash when their devices are torn down concurrently. The tests
/// compare text and geometry, which the rasterizer does not change; the server uses the default.
const RENDER_TARGET_TYPE: D2D1_RENDER_TARGET_TYPE = if cfg!(test) {
    D2D1_RENDER_TARGET_TYPE_SOFTWARE
} else {
    D2D1_RENDER_TARGET_TYPE_DEFAULT
};

fn create_target(d2d: &ID2D1Factory) -> io::Result<ID2D1DCRenderTarget> {
    let properties = D2D1_RENDER_TARGET_PROPERTIES {
        r#type: RENDER_TARGET_TYPE,
        pixelFormat: D2D1_PIXEL_FORMAT {
            format: DXGI_FORMAT_B8G8R8A8_UNORM,
            alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
        },
        // One drawing unit is one physical pixel; the painter scales every DIP itself so
        // straight edges land on whole pixels.
        dpiX: 96.0,
        dpiY: 96.0,
        usage: D2D1_RENDER_TARGET_USAGE_NONE,
        minLevel: D2D1_FEATURE_LEVEL_DEFAULT,
    };
    // SAFETY: `properties` is a fully initialized local that outlives this synchronous call.
    unsafe { d2d.CreateDCRenderTarget(&raw const properties) }
        .map_err(|error| windows_error("CreateDCRenderTarget", &error))
}

/// Whether Direct2D has lost the drawing target, as after a display driver reset, so it must be
/// rebuilt before the next draw.
fn target_lost(ended: &windows::core::Result<()>) -> bool {
    ended
        .as_ref()
        .is_err_and(|error| error.code() == D2DERR_RECREATE_TARGET)
}

impl Painter {
    /// Draws into `surface` with `paint`. A lost target is rebuilt and the picture drawn again
    /// once, so a graphics reset does not take the tab, and with it desktop work, down; any other
    /// failure, or losing the new target too, is returned.
    fn draw(&self, surface: &mut DibSurface, paint: &dyn Fn() -> io::Result<()>) -> io::Result<()> {
        if self.draw_once(surface, paint)? {
            return Ok(());
        }
        self.target.replace(create_target(&self.d2d)?);
        if self.draw_once(surface, paint)? {
            Ok(())
        } else {
            Err(io::Error::other(
                "Direct2D lost the tab's drawing target twice in a row",
            ))
        }
    }

    /// Draws once; `Ok(false)` means Direct2D lost the target and nothing usable was drawn.
    fn draw_once(
        &self,
        surface: &mut DibSurface,
        paint: &dyn Fn() -> io::Result<()>,
    ) -> io::Result<bool> {
        let rect = RECT {
            left: 0,
            top: 0,
            right: i32::try_from(surface.width).unwrap_or(i32::MAX),
            bottom: i32::try_from(surface.height).unwrap_or(i32::MAX),
        };
        let target = self.target.borrow();
        let clear = D2D1_COLOR_F::default();
        // SAFETY: The surface's memory DC and DIB are live for the whole draw, `rect` matches the
        // DIB, and every Direct2D object `paint` uses is created from this factory and target.
        unsafe {
            target
                .BindDC(surface.dc, &raw const rect)
                .map_err(|error| windows_error("BindDC", &error))?;
            target.BeginDraw();
            target.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
            target.Clear(Some(&raw const clear));
        }
        let drawn = paint();
        // SAFETY: Ends the draw begun above on the same target, even if a step failed.
        let ended = unsafe { target.EndDraw(None, None) };
        if target_lost(&ended) {
            return Ok(false);
        }
        drawn?;
        ended
            .map(|()| true)
            .map_err(|error| windows_error("EndDraw", &error))
    }

    /// The parts Direct2D draws: the paper of the card, and every word.
    fn draw_tab(&self, layout: &Layout) -> io::Result<()> {
        let palette = &layout.palette;
        if let Some(card) = layout.card {
            self.fill_outline(&pen::box_outline(card, layout.s), palette.paper, palette)?;
        }
        if palette.high_contrast {
            // The theme's own window colour under the words, instead of a pale edge around them.
            let (left, right) = layout.row;
            let plate = D2D_RECT_F {
                left: (left - 6.0 * layout.s).round(),
                top: 0.0,
                right: (right + 6.0 * layout.s).round(),
                bottom: layout.row_bottom,
            };
            let brush = self.brush(palette.paper)?;
            // SAFETY: The rectangle is a local and the brush is live.
            unsafe { self.target.borrow().FillRectangle(&raw const plate, &brush) };
        }
        for word in &layout.words {
            if !palette.high_contrast {
                self.draw_halo(word, layout.s)?;
            }
            self.draw_text(word)?;
        }
        for text in &layout.texts {
            self.draw_text(text)?;
        }
        Ok(())
    }

    /// The parts the pen draws, over what Direct2D drew: the line beside the words, the line under
    /// "administrator" and the edge of the card.
    fn draw_pen(surface: &mut DibSurface, layout: &Layout, monitor: Monitor, text_scale: f32) {
        let s = layout.s;
        let inks = pen_inks(layout.pen, &layout.palette);
        let stride = surface.width;
        let (left, right) = words_gap(monitor.width(), monitor.dpi, text_scale);
        // Words that take the whole top side have no line beside them.
        if let Some(style) = layout.line.filter(|_| left > 0) {
            let offset = (monitor.width() - layout.width) / 2;
            let sheet = monitor.sheet();
            let clear = WORDS_CLEAR * s;
            let strokes = pen::Line::new(sheet, to_f(right - left), [None; 4]).beside_words(
                style,
                to_f(right - left),
                to_f(offset) + layout.row.0 - clear,
                to_f(offset) + layout.row.1 + clear,
            );
            // Only the columns the helper leaves clear, so the two pieces never overlap.
            let from = left.max(offset);
            let to = right.min(offset + layout.width);
            if let (Ok(width), Ok(x)) = (usize::try_from(to - from), usize::try_from(from - offset))
            {
                let height = surface
                    .height
                    .min(usize::try_from(to_px(pen::REACH * s)).unwrap_or(1));
                let mut canvas = Canvas::new(from, 0, width, height);
                for stroke in &strokes {
                    canvas.stroke(stroke, s);
                }
                canvas.blend(inks, surface.pixels(), stride, (x, 0));
            }
        }
        let mut canvas = Canvas::new(0, 0, surface.width, surface.height);
        if let Some((left, right, y)) = layout.underline {
            let dab = |x: f32, y: f32| Dab { x, y, half: s };
            canvas.stroke(
                &[
                    dab(left, y),
                    dab(f32::midpoint(left, right), y + 0.8 * s),
                    dab(right, y - 0.3 * s),
                ],
                s,
            );
        }
        if let Some(card) = layout.card {
            canvas.stroke(&box_edge(&pen::box_outline(card, s), s), s);
        }
        canvas.blend(inks, surface.pixels(), stride, (0, 0));
    }

    /// Fills the inside of a box drawn by hand.
    fn fill_outline(&self, outline: &[(f32, f32)], fill: Rgb, palette: &Palette) -> io::Result<()> {
        let path = self.polygon(outline)?;
        let brush = self.brush(fill)?;
        // SAFETY: The geometry and the brush are live objects of this factory and target.
        unsafe {
            if !palette.high_contrast {
                brush.SetOpacity(PAPER_ALPHA);
            }
            self.target
                .borrow()
                .FillGeometry(&path, &brush, None::<&ID2D1Brush>);
        }
        Ok(())
    }

    /// The pale edge around words that stand on the desktop itself: the words in the paper
    /// colour, set around where the ink goes.
    fn draw_halo(&self, word: &Placed, s: f32) -> io::Result<()> {
        for (radius, steps) in [(2.3_f32, 14_u8), (1.2, 8)] {
            for step in 0..steps {
                let angle = f32::from(step) / f32::from(steps) * std::f32::consts::TAU;
                let (dx, dy) = (angle.cos() * radius * s, angle.sin() * radius * s);
                self.draw_at(
                    &word.text,
                    word.x + dx,
                    word.y + dy,
                    Palette::STANDARD.paper,
                )?;
            }
        }
        Ok(())
    }

    fn draw_text(&self, placed: &Placed) -> io::Result<()> {
        self.draw_at(&placed.text, placed.x, placed.y, placed.color)
    }

    fn draw_at(&self, text: &Text, x: f32, y: f32, color: Rgb) -> io::Result<()> {
        let brush = self.brush(color)?;
        // SAFETY: The layout and brush are live objects; the origin is a value.
        unsafe {
            self.target.borrow().DrawTextLayout(
                Vector2::new(x, y),
                &text.layout,
                &brush,
                D2D1_DRAW_TEXT_OPTIONS_NONE,
            );
        }
        Ok(())
    }

    fn brush(&self, color: Rgb) -> io::Result<ID2D1SolidColorBrush> {
        let color = color.d2d();
        // SAFETY: `color` is a local that outlives this synchronous call.
        unsafe {
            self.target
                .borrow()
                .CreateSolidColorBrush(&raw const color, None)
        }
        .map_err(|error| windows_error("CreateSolidColorBrush", &error))
    }

    /// A closed, filled path through `points`.
    fn polygon(&self, points: &[(f32, f32)]) -> io::Result<ID2D1PathGeometry> {
        let point = |&(x, y): &(f32, f32)| Vector2::new(x, y);
        // SAFETY: The geometry and sink are created and closed here from value arguments.
        unsafe {
            let path = self
                .d2d
                .CreatePathGeometry()
                .map_err(|error| windows_error("CreatePathGeometry", &error))?;
            let sink = path
                .Open()
                .map_err(|error| windows_error("ID2D1PathGeometry::Open", &error))?;
            sink.BeginFigure(point(&points[0]), D2D1_FIGURE_BEGIN_FILLED);
            for next in &points[1..] {
                sink.AddLine(point(next));
            }
            sink.EndFigure(D2D1_FIGURE_END_CLOSED);
            sink.Close()
                .map_err(|error| windows_error("ID2D1GeometrySink::Close", &error))?;
            Ok(path)
        }
    }
}

#[cfg(test)]
impl Monitor {
    /// A synthetic display of this size, in physical pixels.
    pub(crate) const fn synthetic(width: i32, height: i32, dpi: u32) -> Self {
        Self {
            left: 0,
            top: 0,
            right: width,
            bottom: height,
            dpi,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(start: Instant, millis: u64) -> Instant {
        start + Duration::from_millis(millis)
    }

    fn input(session_active: bool, stop: StopStatus, activity: Activity) -> TabInputs {
        TabInputs {
            session_active,
            stop,
            activity,
            actions: 0,
            elevated: false,
            reading: false,
        }
    }

    const ALL_KINDS: [TabKind; 8] = [
        TabKind::Working,
        TabKind::Waiting,
        TabKind::Stopping,
        TabKind::InputHeld,
        TabKind::HandedBack { after_stop: false },
        TabKind::HandedBack { after_stop: true },
        TabKind::Stopped,
        TabKind::Reading,
    ];

    const SCALES: [u32; 5] = [96, 120, 144, 168, 192];

    /// A Full HD display at 100%, scaled up with the DPI.
    fn display(dpi: u32) -> Monitor {
        Monitor::synthetic(scale_px(1920.0, dpi), scale_px(1032.0, dpi), dpi)
    }

    fn view(kind: TabKind, admin: bool, expanded: bool) -> TabView {
        TabView {
            kind,
            admin,
            expanded,
        }
    }

    #[test]
    fn the_ink_follows_the_session_and_the_contrast_theme() {
        let standard = Palette::STANDARD;
        let ink = |tone, palette: &Palette| pen_inks(tone, palette).ink;
        assert_eq!(
            ink(PenTone::Session { admin: false }, &standard),
            pen::INK_BLUE
        );
        assert_eq!(
            ink(PenTone::Session { admin: true }, &standard),
            pen::INK_RED
        );
        assert_eq!(ink(PenTone::Warning, &standard), pen::INK_AMBER);
        let contrast =
            Palette::high_contrast(Rgb(0, 0, 0), Rgb(255, 255, 255), Rgb(1, 2, 3), Rgb(4, 5, 6));
        for tone in [PenTone::Session { admin: true }, PenTone::Warning] {
            assert_eq!(ink(tone, &contrast), Rgb(1, 2, 3));
            assert_eq!(pen_inks(tone, &contrast).halo, Rgb(0, 0, 0));
        }
        // Every ink is the highlight there, so shape tells the three apart.
        let style = |kind, admin| line_style(view(kind, admin, false), &contrast);
        assert_eq!(style(TabKind::Working, false), Some(LineStyle::Plain));
        assert_eq!(style(TabKind::Working, true), Some(LineStyle::Bold));
        assert_eq!(style(TabKind::InputHeld, false), Some(LineStyle::Double));
        assert_eq!(
            Rgb::from_colorref(COLORREF(0x0012_3456)),
            Rgb(0x56, 0x34, 0x12)
        );
    }

    #[test]
    fn a_session_opens_expanded_then_settles_into_one_row() {
        let start = Instant::now();
        let mut model = TabModel::default();
        let working = model
            .view(start, input(true, StopStatus::Ready, Activity::Working))
            .unwrap();
        assert_eq!(working.kind, TabKind::Working);
        assert!(working.expanded);
        let later = model
            .view(
                at(start, 3_100),
                input(true, StopStatus::Ready, Activity::Working),
            )
            .unwrap();
        assert!(!later.expanded);
    }

    #[test]
    fn a_session_that_begins_waiting_still_introduces_itself() {
        // begin_control_session arms a session before the agent's first action.
        let start = Instant::now();
        let mut model = TabModel::default();
        let first = model
            .view(start, input(true, StopStatus::Ready, Activity::Waiting))
            .unwrap();
        assert_eq!(first.kind, TabKind::Waiting);
        assert!(first.expanded);
        assert_eq!(line_words(first, Doing::Working), INTRO_WORDS);
        let later = model
            .view(
                at(start, 3_100),
                input(true, StopStatus::Ready, Activity::Waiting),
            )
            .unwrap();
        assert_eq!(line_words(later, Doing::Working), WAITING_WORDS);
    }

    #[test]
    fn waiting_appears_only_after_a_second_without_an_action() {
        let start = Instant::now();
        let mut model = TabModel::default();
        model.view(start, input(true, StopStatus::Ready, Activity::Working));
        let quick = model
            .view(
                at(start, 400),
                input(true, StopStatus::Ready, Activity::Waiting),
            )
            .unwrap();
        assert_eq!(
            quick.kind,
            TabKind::Working,
            "short gaps never flicker to waiting"
        );
        let idle = model
            .view(
                at(start, 1_050),
                input(true, StopStatus::Ready, Activity::Waiting),
            )
            .unwrap();
        assert_eq!(idle.kind, TabKind::Waiting);
        let again = model
            .view(
                at(start, 1_060),
                input(true, StopStatus::Ready, Activity::Working),
            )
            .unwrap();
        assert_eq!(
            again.kind,
            TabKind::Working,
            "working interrupts waiting at once"
        );
    }

    #[test]
    fn stopping_and_held_input_take_over_immediately() {
        let start = Instant::now();
        let mut model = TabModel::default();
        model.view(start, input(true, StopStatus::Ready, Activity::Working));
        let stopping = model
            .view(
                at(start, 10),
                input(true, StopStatus::Draining, Activity::Working),
            )
            .unwrap();
        assert_eq!(stopping.kind, TabKind::Stopping);
        assert!(stopping.expanded);
        let held = model
            .view(
                at(start, 20),
                input(true, StopStatus::CleanupFailed, Activity::Working),
            )
            .unwrap();
        assert_eq!(held.kind, TabKind::InputHeld);
        let after = model
            .view(
                at(start, 60_000),
                input(false, StopStatus::CleanupFailed, Activity::Idle),
            )
            .unwrap();
        assert_eq!(
            after.kind,
            TabKind::InputHeld,
            "the warning stays until the server exits"
        );
    }

    #[test]
    fn handback_lasts_its_full_time_and_yields_to_a_new_session() {
        let start = Instant::now();
        let mut model = TabModel::default();
        model.view(start, input(true, StopStatus::Ready, Activity::Working));
        let back = model
            .view(
                at(start, 100),
                input(false, StopStatus::Ready, Activity::Idle),
            )
            .unwrap();
        assert_eq!(back.kind, TabKind::HandedBack { after_stop: false });
        assert!(!back.admin);
        assert!(
            model
                .view(
                    at(start, 1_000),
                    input(false, StopStatus::Ready, Activity::Idle)
                )
                .is_some()
        );
        assert!(
            model
                .view(
                    at(start, 1_200),
                    input(false, StopStatus::Ready, Activity::Idle)
                )
                .is_none(),
            "a normal end returns to dormant promptly"
        );

        model.view(
            at(start, 3_000),
            input(true, StopStatus::Ready, Activity::Working),
        );
        model.view(
            at(start, 3_100),
            input(false, StopStatus::Ready, Activity::Idle),
        );
        let next = model
            .view(
                at(start, 3_200),
                input(true, StopStatus::Ready, Activity::Working),
            )
            .unwrap();
        assert_eq!(
            next.kind,
            TabKind::Working,
            "a new session replaces the handback at once"
        );
        assert!(
            !next.expanded,
            "a return within a minute skips the introduction"
        );
    }

    #[test]
    fn one_shot_sessions_introduce_themselves_once_a_minute() {
        let start = Instant::now();
        let mut model = TabModel::default();
        let active = |model: &mut TabModel, millis| {
            model
                .view(
                    at(start, millis),
                    input(true, StopStatus::Ready, Activity::Working),
                )
                .unwrap()
        };
        let idle = |model: &mut TabModel, millis| {
            model.view(
                at(start, millis),
                input(false, StopStatus::Ready, Activity::Idle),
            )
        };
        assert!(
            active(&mut model, 0).expanded,
            "the first session introduces itself"
        );
        let back = idle(&mut model, 8_000).unwrap();
        assert_eq!(back.kind, TabKind::HandedBack { after_stop: false });
        assert!(!back.expanded, "a normal end is one quiet row");
        // A one-shot action every 12 seconds: each 8 s hold ends, then the next begins.
        for cycle in 1..5 {
            let begin = cycle * 12_000;
            assert!(!active(&mut model, begin).expanded, "cycle {cycle}");
            assert!(!active(&mut model, begin + 1_000).expanded);
            idle(&mut model, begin + 8_000);
        }
        assert!(
            active(&mut model, 48_000 + 8_000 + 61_000).expanded,
            "after a quiet minute the next session introduces itself again"
        );
    }

    #[test]
    fn an_action_shorter_than_a_poll_still_shows_as_working() {
        let start = Instant::now();
        let mut model = TabModel::default();
        let poll = |model: &mut TabModel, millis, actions| {
            model
                .view(
                    at(start, millis),
                    TabInputs {
                        actions,
                        ..input(true, StopStatus::Ready, Activity::Waiting)
                    },
                )
                .unwrap()
                .kind
        };
        assert_eq!(poll(&mut model, 0, 0), TabKind::Waiting);
        assert_eq!(poll(&mut model, 1_500, 0), TabKind::Waiting);
        // Between these polls an action started and finished; only the counter shows it.
        assert_eq!(poll(&mut model, 1_600, 1), TabKind::Working);
        assert_eq!(poll(&mut model, 2_500, 1), TabKind::Working);
        assert_eq!(poll(&mut model, 2_700, 1), TabKind::Waiting);
    }

    #[test]
    fn recovery_steps_are_separate_and_spoken_text_matches_the_tab() {
        let view = TabView {
            kind: TabKind::InputHeld,
            admin: true,
            expanded: true,
        };
        assert_eq!(content(view).steps.len(), 3);
        let text = spoken(view);
        assert!(text.starts_with(
            "A key or mouse button may still be held. Running as administrator. ControlFreak \
             stopped"
        ));
        assert!(text.contains("sign out or restart Windows."));
        assert!(text.ends_with("Restart your agent app to use ControlFreak again."));
        let working = spoken(TabView {
            kind: TabKind::Working,
            admin: false,
            expanded: false,
        });
        assert_eq!(
            working,
            "An agent is using this PC. ControlFreak is working. Esc to stop."
        );
    }

    #[test]
    fn narrow_displays_with_large_text_keep_everything_on_the_display() {
        let painter = Painter::new().unwrap();
        for kind in ALL_KINDS {
            for (width, scale) in [
                (320, 2.0),
                (320, 2.25),
                (420, 2.25),
                (360, 1.5),
                (640, 2.25),
            ] {
                let monitor = Monitor::synthetic(width, 640, 96);
                let layout = painter
                    .layout(view(kind, true, false), &Palette::STANDARD, monitor, scale)
                    .unwrap();
                let edge = to_f(layout.width - width) / 2.0;
                let (left, right) = layout.row;
                assert!(
                    layout.width <= width && left >= edge && right <= to_f(layout.width) - edge,
                    "{kind:?} at {width} DIP and {scale}x text takes {left} to {right} of {}",
                    layout.width
                );
                if let Some(control) = layout.control {
                    assert!(control.left + control.look.width <= layout.width);
                    assert!(control.left >= 0 && control.top >= 0);
                }
            }
        }
    }

    #[test]
    fn the_words_fit_the_gap_the_helper_leaves_at_every_scale() {
        let painter = Painter::new().unwrap();
        for dpi in SCALES {
            for scale in [1.0, 1.5, 2.25] {
                let monitor = display(dpi);
                let (left, right) = words_gap(monitor.width(), dpi, scale);
                assert!(left > 0 && right < monitor.width(), "{dpi} DPI, {scale}x");
                for kind in ALL_KINDS {
                    for doing in Doing::ALL {
                        painter.set_doing(doing);
                        for expanded in [false, true] {
                            let view = view(kind, true, expanded);
                            let layout = painter
                                .layout(view, &Palette::STANDARD, monitor, scale)
                                .unwrap();
                            if let Some(control) = layout.control {
                                assert!(
                                    (control.look.text_scale - scale).abs() < 1e-3,
                                    "nothing has to shrink: {view:?} {doing:?}"
                                );
                            }
                            let offset = (monitor.width() - layout.width) / 2;
                            if layout.line.is_some() {
                                assert!(offset <= left, "covers the gap: {view:?}");
                                assert!(offset + layout.width >= right);
                                assert!(to_f(offset) + layout.row.0 > to_f(left));
                                assert!(to_f(offset) + layout.row.1 < to_f(right));
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn the_stop_button_keeps_its_size_and_place_while_the_words_change() {
        let painter = Painter::new().unwrap();
        // Wide displays with a line beside the words, and narrow ones that need smaller words.
        for (width, dpi, text_scale) in [
            (1920, 96, 1.0),
            (1921, 144, 2.25),
            (1024, 96, 2.25),
            (600, 96, 1.0),
            (420, 96, 1.0),
            (333, 96, 1.5),
            (320, 144, 1.0),
        ] {
            let monitor = Monitor::synthetic(width, 1040, dpi);
            for admin in [false, true] {
                let place = |kind, expanded| {
                    let layout = painter
                        .layout(
                            view(kind, admin, expanded),
                            &Palette::STANDARD,
                            monitor,
                            text_scale,
                        )
                        .unwrap();
                    let Control { left, top, look } = layout.control.unwrap();
                    let left = (monitor.width() - layout.width) / 2 + left;
                    assert!(left >= 0 && left + look.width <= width, "{width} wide");
                    (left, top, look.width, look.height)
                };
                let first = place(TabKind::Working, true);
                let case = format!("{width} wide, admin {admin}");
                assert_eq!(place(TabKind::Waiting, true), first, "{case}");
                assert_eq!(place(TabKind::Waiting, false), first, "{case}");
                for doing in Doing::ALL {
                    painter.set_doing(doing);
                    assert_eq!(place(TabKind::Working, false), first, "{case} {doing:?}");
                }
                painter.set_esc_hint(false);
                assert_eq!(place(TabKind::Working, false), first, "{case}, no key");
                painter.set_esc_hint(true);
            }
        }
    }

    #[test]
    fn a_display_too_narrow_for_line_and_words_gives_the_top_to_the_words() {
        assert_eq!(words_gap(600, 96, 1.0), (0, 600));
        assert_eq!(words_gap(1920, 96, 1.0), (660, 1260));
        let (left, right) = words_gap(1921, 96, 1.0);
        assert_eq!(right - left, 600, "an odd display keeps the same gap");
    }

    #[test]
    fn short_displays_drop_the_explanation_then_the_last_step_but_never_reword() {
        let painter = Painter::new().unwrap();
        let held = view(TabKind::InputHeld, false, true);
        let within = |height: i32| {
            // The space a tab gets is the display without a margin of 16 on each edge.
            let monitor = Monitor::synthetic(1920, height + 32, 96);
            painter
                .layout(held, &Palette::STANDARD, monitor, 1.0)
                .unwrap()
        };
        let step = |index: usize| RECOVERY_STEPS[index].trim_end_matches('.');
        let full = within(1080);
        assert!(full.spoken.contains("could not confirm"));
        assert_eq!(full.texts.len(), 4, "the explanation and three steps");

        let short = within(full.height - 1);
        assert!(short.height < full.height);
        assert!(
            !short.spoken.contains("could not confirm"),
            "explanation gone"
        );
        assert_eq!(
            short
                .texts
                .iter()
                .map(|placed| placed.text.lines)
                .collect::<Vec<_>>(),
            [1, 1, 1],
            "the three steps word for word, a line each"
        );
        for index in 0..3 {
            assert!(short.spoken.contains(step(index)), "{}", short.spoken);
        }

        let shorter = within(short.height - 1);
        assert!(shorter.spoken.contains(step(0)) && shorter.spoken.contains(step(1)));
        assert!(!shorter.spoken.contains(step(2)), "the restart goes first");

        assert!(
            spoken(held).contains("could not confirm") && spoken(held).contains(step(2)),
            "the window name always keeps the full card"
        );
    }

    #[test]
    fn recovery_fits_short_displays_at_large_text_sizes() {
        let painter = Painter::new().unwrap();
        let full = view(TabKind::InputHeld, true, true);
        for (width, height) in [(320, 640), (640, 360), (1280, 720)] {
            for dpi in [96, 144] {
                let monitor = Monitor::synthetic(
                    scale_px(to_f(width), dpi),
                    scale_px(to_f(height), dpi),
                    dpi,
                );
                let (_, room) = monitor.tab_space();
                for scale in [1.0, 2.0, 2.25] {
                    let layout = painter
                        .layout(full, &Palette::STANDARD, monitor, scale)
                        .unwrap();
                    assert!(
                        layout.width <= monitor.width() && layout.height <= room,
                        "{width}x{height} DIP at {dpi} DPI and {scale}x text is {}x{}",
                        layout.width,
                        layout.height
                    );
                    for step in &RECOVERY_STEPS[..2] {
                        assert!(
                            layout.spoken.contains(step.trim_end_matches('.')),
                            "{width}x{height} at {scale}x text keeps the remedy and its \
                             escalation: {}",
                            layout.spoken
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn held_input_warning_keeps_its_words_until_the_server_exits() {
        let start = Instant::now();
        let mut model = TabModel::default();
        let held = |model: &mut TabModel, millis| {
            model
                .view(
                    at(start, millis),
                    input(false, StopStatus::CleanupFailed, Activity::Idle),
                )
                .unwrap()
        };
        let first = held(&mut model, 0);
        assert_eq!(first.kind, TabKind::InputHeld);
        assert!(first.expanded);
        for millis in [15_000, 60_000, 3_600_000] {
            assert_eq!(
                held(&mut model, millis),
                first,
                "nothing is reworded or hidden while it may be read"
            );
        }
    }

    #[test]
    fn a_stopped_session_hands_back_with_the_restart_note() {
        let start = Instant::now();
        let mut model = TabModel::default();
        model.view(start, input(true, StopStatus::Ready, Activity::Working));
        model.view(
            at(start, 10),
            input(true, StopStatus::Draining, Activity::Working),
        );
        let back = model
            .view(
                at(start, 20),
                input(false, StopStatus::Stopped, Activity::Idle),
            )
            .unwrap();
        assert_eq!(back.kind, TabKind::HandedBack { after_stop: true });
        assert!(back.expanded, "the restart note needs the second line");
    }

    #[test]
    fn a_stop_keeps_its_handback_longer_than_a_normal_end() {
        let start = Instant::now();
        let mut model = TabModel::default();
        model.view(start, input(true, StopStatus::Ready, Activity::Working));
        let stopped = input(false, StopStatus::Stopped, Activity::Idle);
        model.view(
            at(start, 100),
            input(true, StopStatus::Draining, Activity::Idle),
        );
        let back = model.view(at(start, 200), stopped).unwrap();
        assert_eq!(back.kind, TabKind::HandedBack { after_stop: true });
        assert!(model.view(at(start, 2_500), stopped).is_some());
        assert!(model.view(at(start, 2_800), stopped).is_none());
    }

    #[test]
    fn the_users_stop_stays_on_screen_until_they_allow_input_again() {
        let start = Instant::now();
        let mut model = TabModel::default();
        model.view(start, input(true, StopStatus::Ready, Activity::Working));
        let stopping = model
            .view(
                at(start, 100),
                input(true, StopStatus::ByUser, Activity::Idle),
            )
            .unwrap();
        assert_eq!(stopping.kind, TabKind::Stopping, "while the session drains");
        let stopped = input(false, StopStatus::ByUser, Activity::Idle);
        for after in [200, 2_800, 600_000] {
            let view = model.view(at(start, after), stopped).unwrap();
            assert_eq!(view.kind, TabKind::Stopped, "still there after {after} ms");
            assert!(view.expanded && !view.admin);
        }
        // A screen read does not hide it.
        let read = TabInputs {
            reading: true,
            ..stopped
        };
        assert_eq!(
            model.view(at(start, 600_100), read).unwrap().kind,
            TabKind::Stopped
        );
        // Allowed again: the tab goes dormant at once, with no handback.
        assert_eq!(
            model.view(
                at(start, 600_200),
                input(false, StopStatus::Ready, Activity::Idle)
            ),
            None
        );
        // The next session starts as any session does.
        let next = model
            .view(
                at(start, 600_300),
                input(true, StopStatus::Ready, Activity::Working),
            )
            .unwrap();
        assert_eq!(next.kind, TabKind::Working);
        // A release that could not be confirmed outranks it.
        let held = input(false, StopStatus::CleanupFailed, Activity::Idle);
        assert_eq!(
            model.view(at(start, 600_400), held).unwrap().kind,
            TabKind::InputHeld
        );
    }

    #[test]
    fn the_stopped_card_says_how_to_allow_input_and_who_cannot() {
        let stopped = view(TabKind::Stopped, false, true);
        let words = spoken(stopped);
        assert!(words.starts_with("You stopped the agent."), "{words}");
        assert!(words.contains("Press Allow\u{a0}again with a mouse, touch or pen"));
        assert!(words.contains("screen reader or voice control"));
        assert!(words.contains("Restart your agent app"));
        assert!(!words.contains("Esc"), "nothing to stop: {words}");
        let painter = Painter::new().unwrap();
        let layout = painter
            .layout(stopped, &Palette::STANDARD, display(96), 1.0)
            .unwrap();
        assert_eq!(layout.spoken, words, "the window name is the message");
        assert_eq!(layout.texts.len(), 2, "both ways back are on the card");
        assert_eq!(layout.control.unwrap().look.label, "allow again");
    }

    #[test]
    fn reading_the_screen_shows_briefly_without_a_session_and_yields_to_everything() {
        let start = Instant::now();
        let mut model = TabModel::default();
        let reading = |active| TabInputs {
            reading: true,
            ..input(active, StopStatus::Ready, Activity::Idle)
        };
        let view = model.view(start, reading(false)).unwrap();
        assert_eq!(view.kind, TabKind::Reading);
        assert!(!view.admin);
        assert!(!view.expanded, "one quiet row");
        assert!(
            model
                .view(
                    at(start, 10),
                    input(false, StopStatus::Ready, Activity::Idle)
                )
                .is_none()
        );

        // An owned session outranks it, so reading never hides ownership or the Stop button.
        let owned = model.view(at(start, 20), reading(true)).unwrap();
        assert_eq!(owned.kind, TabKind::Waiting);
        // A handback shows first, then reading resumes if the agent is still looking.
        let back = model.view(at(start, 30), reading(false)).unwrap();
        assert_eq!(back.kind, TabKind::HandedBack { after_stop: false });
        let after = model.view(at(start, 1_100), reading(false)).unwrap();
        assert_eq!(after.kind, TabKind::Reading);
        // Input that may still be held outranks reading.
        let held = model
            .view(
                at(start, 1_200),
                TabInputs {
                    reading: true,
                    ..input(false, StopStatus::CleanupFailed, Activity::Idle)
                },
            )
            .unwrap();
        assert_eq!(held.kind, TabKind::InputHeld);
    }

    #[test]
    fn reading_never_offers_esc_and_says_it_is_not_using_input() {
        let words = content(TabView {
            kind: TabKind::Reading,
            admin: false,
            expanded: false,
        });
        assert!(!words.esc);
        assert!(words.title.contains("reading the screen"));
        assert!(words.status.contains("not using the keyboard or mouse"));
    }

    #[test]
    fn the_waiting_tab_says_what_it_waits_for() {
        let waiting = content(TabView {
            kind: TabKind::Waiting,
            admin: false,
            expanded: false,
        });
        assert!(waiting.status.contains("waiting for the next action"));
    }

    #[test]
    fn administrator_status_is_kept_while_the_session_holds_the_pc() {
        let start = Instant::now();
        let mut model = TabModel::default();
        let elevated = |stop| TabInputs {
            session_active: true,
            stop,
            activity: Activity::Working,
            actions: 0,
            elevated: true,
            reading: false,
        };
        for (stop, kind) in [
            (StopStatus::Ready, TabKind::Working),
            (StopStatus::Draining, TabKind::Stopping),
            (StopStatus::CleanupFailed, TabKind::InputHeld),
        ] {
            let view = model.view(start, elevated(stop)).unwrap();
            assert_eq!(view.kind, kind);
            assert!(view.admin);
        }
    }

    #[test]
    fn every_state_names_controlfreak_and_only_live_states_offer_esc() {
        for kind in ALL_KINDS {
            let words = content(TabView {
                kind,
                admin: false,
                expanded: true,
            });
            let all = format!("{} {} {:?}", words.title, words.status, words.steps);
            assert!(all.contains("ControlFreak"), "{kind:?}");
            // Esc stops only while the agent acts; while it waits, Esc is the application's.
            assert_eq!(words.esc, kind == TabKind::Working, "{kind:?}");
        }
    }

    #[test]
    fn the_line_says_what_the_agent_does_and_who_owns_the_pc() {
        let working = view(TabKind::Working, false, false);
        let mut said = Vec::new();
        for (code, doing) in (0_u8..).zip(Doing::ALL) {
            assert_eq!(Doing::from_code(code), doing);
            said.push(line_words(working, doing));
        }
        assert_eq!(Doing::from_code(200), Doing::Working);
        said.push(line_words(
            view(TabKind::Working, false, true),
            Doing::Typing,
        ));
        said.push(line_words(
            view(TabKind::Waiting, false, false),
            Doing::Typing,
        ));
        for (index, words) in said.iter().enumerate() {
            assert!(words.contains("agent is"), "{words}");
            assert!(!said[..index].contains(words), "{words} says one thing");
        }
        // The introduction names what happens to the PC before it names single actions.
        assert_eq!(said[6], "an agent is using this PC");
    }

    #[test]
    fn only_working_offers_the_stop_key_and_only_a_session_the_stop_control() {
        let painter = Painter::new().unwrap();
        let label = |kind| {
            painter
                .layout(
                    view(kind, false, false),
                    &Palette::STANDARD,
                    display(120),
                    1.0,
                )
                .unwrap()
                .control
                .map(|control| control.look.label)
        };
        for kind in ALL_KINDS {
            let expected = match kind {
                TabKind::Working => Some("esc to stop"),
                TabKind::Waiting => Some("stop"),
                TabKind::Stopped => Some("allow again"),
                _ => None,
            };
            assert_eq!(label(kind), expected, "{kind:?}");
        }
        painter.set_esc_hint(false);
        assert_eq!(
            label(TabKind::Working),
            Some("stop"),
            "no hook, no promise of a key"
        );
    }

    /// WCAG relative luminance contrast of two colours, 1 to 21.
    fn contrast(a: Rgb, b: Rgb) -> f32 {
        let luminance = |color: Rgb| {
            let linear = |channel: u8| {
                let value = f32::from(channel) / 255.0;
                if value <= 0.040_45 {
                    value / 12.92
                } else {
                    ((value + 0.055) / 1.055).powf(2.4)
                }
            };
            0.2126 * linear(color.0) + 0.7152 * linear(color.1) + 0.0722 * linear(color.2)
        };
        let (a, b) = (luminance(a), luminance(b));
        (a.max(b) + 0.05) / (a.min(b) + 0.05)
    }

    #[test]
    fn words_stay_readable_on_their_pale_edge_and_on_every_face() {
        let palette = Palette::STANDARD;
        for tone in [
            PenTone::Session { admin: false },
            PenTone::Session { admin: true },
            PenTone::Warning,
        ] {
            let words = contrast(word_color(tone, &palette), palette.paper);
            assert!(words >= 4.5, "{tone:?} words are {words}:1");
            let line = contrast(pen_inks(tone, &palette).ink, palette.paper);
            assert!(line >= 3.0, "{tone:?} line is {line}:1");
            for state in ButtonState::ALL {
                let (fill, ink) = button_tones(state, tone, &palette);
                let label = contrast(ink, fill);
                assert!(label >= 3.9, "{tone:?} {state:?} label is {label}:1");
            }
        }
        assert!(contrast(palette.quiet, palette.paper) >= 4.5);
    }

    fn look(label: &'static str, dpi: u32) -> ControlLook {
        ControlLook {
            label,
            admin: false,
            dpi,
            text_scale: 1.0,
            width: scale_px(120.0, dpi),
            height: scale_px(32.0, dpi),
        }
    }

    #[test]
    fn a_control_is_a_filled_box_with_three_faces() {
        let painter = Painter::new().unwrap();
        for dpi in SCALES {
            let look = look("esc to stop", dpi);
            let mut fills = Vec::new();
            for state in ButtonState::ALL {
                let mut face = painter
                    .paint_button(look, state, &Palette::STANDARD)
                    .unwrap();
                let width = face.width;
                let (fill, _) =
                    button_tones(state, PenTone::Session { admin: false }, &Palette::STANDARD);
                let inside = usize::try_from(scale_px(8.0, dpi)).unwrap();
                let middle = face.height / 2 * width + inside;
                let pixels = face.pixels();
                assert_eq!(pixels[0], 0, "{dpi} DPI: nothing outside the box");
                // Layered windows let clicks through wherever nothing is painted, so the box has
                // to be filled.
                let [blue, green, red, alpha] = pixels[middle].to_le_bytes();
                assert!(alpha >= 240, "{dpi} DPI {state:?}: {alpha}");
                for (drawn, wanted) in [(red, fill.0), (green, fill.1), (blue, fill.2)] {
                    let expected = f32::from(wanted) * f32::from(alpha) / 255.0;
                    assert!((f32::from(drawn) - expected).abs() <= 3.0);
                }
                fills.push(pixels[middle]);
            }
            assert!(
                fills[0] != fills[1] && fills[0] != fills[2] && fills[1] != fills[2],
                "rest, hot and pressed are three different faces"
            );
        }
        let theme =
            Palette::high_contrast(Rgb(0, 0, 0), Rgb(255, 255, 255), Rgb(1, 2, 3), Rgb(4, 5, 6));
        let tones = |state| button_tones(state, PenTone::Session { admin: true }, &theme);
        assert_eq!(tones(ButtonState::Rest), (Rgb(0, 0, 0), Rgb(255, 255, 255)));
        assert_eq!(
            tones(ButtonState::Hot),
            (Rgb(1, 2, 3), Rgb(4, 5, 6)),
            "High Contrast uses only the theme's own colours"
        );
    }

    #[test]
    fn a_lost_drawing_target_is_rebuilt_instead_of_failing_the_tab() {
        assert!(target_lost(&Err(D2DERR_RECREATE_TARGET.into())));
        assert!(
            !target_lost(&Err(windows::Win32::Foundation::E_FAIL.into())),
            "other drawing failures still fail closed"
        );
        assert!(!target_lost(&Ok(())));

        let painter = Painter::new().unwrap();
        let paint = || {
            painter
                .paint(
                    view(TabKind::Working, false, true),
                    &Palette::STANDARD,
                    display(96),
                    1.0,
                )
                .unwrap()
        };
        let mut before = paint();
        painter.target.replace(create_target(&painter.d2d).unwrap());
        let mut after = paint();
        assert!(
            before.surface.rgba_rows() == after.surface.rgba_rows(),
            "a rebuilt target draws the same tab"
        );
    }

    #[test]
    fn painter_draws_every_state_with_the_bundled_fonts() {
        let painter = Painter::new().unwrap();
        assert!(painter.bundled, "the bundled fonts load");
        for dpi in [96, 144] {
            for kind in ALL_KINDS {
                for admin in [false, true] {
                    let monitor = display(dpi);
                    let view = view(kind, admin, true);
                    let mut tab = painter
                        .paint(view, &Palette::STANDARD, monitor, 1.0)
                        .unwrap();
                    let width = tab.surface.width;
                    let pixels = tab.surface.pixels();
                    let ink = pixels.iter().filter(|pixel| *pixel >> 24 == 255).count();
                    assert!(ink > 200, "{view:?} at {dpi} DPI painted {ink} pixels");
                    // The line runs up to the words from both ends of the tab, or not at all.
                    let row = |x: usize| {
                        (0..usize::try_from(scale_px(30.0, dpi)).unwrap())
                            .any(|y| pixels[y * width + x] >> 24 == 255)
                    };
                    let line = line_style(view, &Palette::STANDARD).is_some();
                    assert_eq!(row(1), line, "{view:?}: left end");
                    assert_eq!(row(width - 2), line, "{view:?}: right end");
                }
            }
        }
    }

    /// Writes synthetic renders for design review. Set `CONTROLFREAK_INDICATOR_RENDERS` to a
    /// folder.
    #[test]
    #[ignore = "writes PNG renders for design review"]
    fn render_review_pngs() {
        let Some(folder) = std::env::var_os("CONTROLFREAK_INDICATOR_RENDERS") else {
            return;
        };
        let folder = std::path::PathBuf::from(folder);
        std::fs::create_dir_all(&folder).unwrap();
        let painter = Painter::new().unwrap();
        let night = Palette::high_contrast(
            Rgb(0, 0, 0),
            Rgb(255, 255, 255),
            Rgb(0xd6, 0xb4, 0xfd),
            Rgb(0x2b, 0x2b, 0x2b),
        );
        let names = [
            ("working", TabKind::Working),
            ("waiting", TabKind::Waiting),
            ("stopping", TabKind::Stopping),
            ("held", TabKind::InputHeld),
            ("back", TabKind::HandedBack { after_stop: false }),
            ("back-stopped", TabKind::HandedBack { after_stop: true }),
            ("stopped", TabKind::Stopped),
            ("reading", TabKind::Reading),
        ];
        let mut surfaces: Vec<(String, DibSurface)> = Vec::new();
        painter.set_doing(Doing::Typing);
        for (palette_name, palette) in [("", Palette::STANDARD), ("hc-", night)] {
            for (name, kind) in names {
                for (dpi, admin, width, scale) in [
                    (96, false, 1920, 1.0),
                    (144, true, 2880, 1.0),
                    (96, true, 420, 1.0),
                    (96, false, 1920, 2.0),
                ] {
                    let monitor = Monitor::synthetic(width, 1032, dpi);
                    let mut tab = painter
                        .paint(view(kind, admin, false), &palette, monitor, scale)
                        .unwrap();
                    // The control is a window of its own; put it where it goes.
                    if let Some(control) = tab.control {
                        let mut face = painter
                            .paint_button(control.look, ButtonState::Rest, &palette)
                            .unwrap();
                        let (stride, from) = (tab.surface.width, face.width);
                        let left = usize::try_from(control.left).unwrap();
                        let top = usize::try_from(control.top).unwrap();
                        let pixels = tab.surface.pixels();
                        for (row, line) in face.pixels().chunks_exact(from).enumerate() {
                            for (x, pixel) in line.iter().enumerate() {
                                if pixel >> 24 > 0 {
                                    pixels[(top + row) * stride + left + x] = *pixel;
                                }
                            }
                        }
                    }
                    surfaces.push((
                        format!("{palette_name}{name}-{dpi}-{width}-{scale}"),
                        tab.surface,
                    ));
                }
            }
        }
        for (name, mut surface) in surfaces {
            let rgba = surface.rgba_rows();
            let file = std::fs::File::create(folder.join(format!("{name}.png"))).unwrap();
            let mut encoder = png::Encoder::new(
                std::io::BufWriter::new(file),
                u32::try_from(surface.width).unwrap(),
                u32::try_from(surface.height).unwrap(),
            );
            encoder.set_color(png::ColorType::Rgba);
            encoder.set_depth(png::BitDepth::Eight);
            encoder
                .write_header()
                .unwrap()
                .write_image_data(&rgba)
                .unwrap();
        }
    }
}
