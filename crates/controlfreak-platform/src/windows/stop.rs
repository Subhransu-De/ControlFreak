#![allow(unsafe_code)]

//! The session tab, its Stop and Allow again controls and the physical-Esc monitor. The tab is the
//! words in the middle of the control line's top side, with the piece of line beside them.
//!
//! Two threads, so a slow paint can never delay a keystroke. The tab thread paints the tab and
//! its controls and owns every window. The Esc thread owns the low-level keyboard hook, and only
//! while a session is owned; it does nothing else.

use controlfreak_core::StopController;
use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    io,
    sync::{
        Arc, Mutex, PoisonError, Weak,
        atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};
use windows::{
    Win32::{
        Foundation::{
            HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WAIT_FAILED, WAIT_TIMEOUT, WPARAM,
        },
        System::{LibraryLoader::GetModuleHandleW, Threading::GetCurrentThreadId},
        UI::{
            Accessibility::NotifyWinEvent,
            Input::{
                GetCurrentInputMessageSource, IMDT_MOUSE, IMDT_PEN, IMDT_TOUCH, IMDT_TOUCHPAD,
                IMO_HARDWARE, INPUT_MESSAGE_ORIGIN_ID, INPUT_MESSAGE_SOURCE,
                KeyboardAndMouse::{
                    GetAsyncKeyState, GetCapture, ReleaseCapture, SetCapture, TME_LEAVE,
                    TRACKMOUSEEVENT, TrackMouseEvent, VK_ESCAPE,
                },
            },
            Shell::{
                DefSubclassProc, IVirtualDesktopManager, RemoveWindowSubclass, SetWindowSubclass,
            },
            WindowsAndMessaging::{
                BM_CLICK, BS_OWNERDRAW, CHILDID_SELF, CallNextHookEx, CreateWindowExW,
                DefWindowProcW, DestroyWindow, DispatchMessageW, EVENT_OBJECT_NAMECHANGE,
                EVENT_SYSTEM_ALERT, GetClientRect, GetForegroundWindow, HHOOK, HTTRANSPARENT,
                HWND_TOPMOST, IDC_ARROW, KBDLLHOOKSTRUCT, LLKHF_INJECTED, LoadCursorW,
                MA_NOACTIVATE, MSG, MWMO_INPUTAVAILABLE, MsgWaitForMultipleObjectsEx, OBJID_WINDOW,
                PM_REMOVE, PeekMessageW, PostThreadMessageW, QS_ALLINPUT, RegisterClassW, SW_HIDE,
                SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_SHOWWINDOW, SetWindowDisplayAffinity,
                SetWindowPos, SetWindowTextW, SetWindowsHookExW, ShowWindow, UnhookWindowsHookEx,
                UnregisterClassW, WDA_EXCLUDEFROMCAPTURE, WH_KEYBOARD_LL, WINDOW_STYLE, WM_APP,
                WM_CAPTURECHANGED, WM_CHAR, WM_CLOSE, WM_DISPLAYCHANGE, WM_DPICHANGED, WM_KEYDOWN,
                WM_KEYUP, WM_LBUTTONDBLCLK, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MBUTTONDOWN,
                WM_MBUTTONUP, WM_MOUSEACTIVATE, WM_MOUSEMOVE, WM_NCDESTROY, WM_NCHITTEST,
                WM_RBUTTONDOWN, WM_RBUTTONUP, WM_SETTINGCHANGE, WM_SYSCOLORCHANGE, WM_SYSKEYDOWN,
                WM_SYSKEYUP, WM_THEMECHANGED, WNDCLASSW, WS_DISABLED, WS_EX_LAYERED,
                WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
            },
        },
    },
    core::{GUID, PCWSTR, w},
};

use super::desktop::virtual_desktop_manager;
use super::indicator::{
    Activity, ButtonState, ControlLook, DibSurface, Doing, FADE_IN, FADE_IN_FROM, Monitor,
    PaintedTab, Painter, Palette, READING, StopStatus, TabInputs, TabKind, TabModel, TabView,
    animations_enabled, enumerate_monitors, read_monitors, spoken, text_scale, usable_monitors,
};
use super::mark::Mark;
use super::win32::{ComApartment, windows_error};

const CLASS_NAME: windows::core::PCWSTR = w!("ControlFreakUserStop");
/// Longest the UI thread blocks while a tab is shown or about to change. Window messages, hook
/// callbacks and every session, stop or observation change wake the wait immediately, so this
/// only paces the tab's own timers (the waiting delay, the handback and the reading state).
const POLL_INTERVAL_MS: u32 = 100;
/// Frame interval while a tab fades in or out.
const FADE_FRAME_MS: u32 = 16;
/// The tab fades in with the line, and fades out over the same short time.
const TAB_FADE: Duration = FADE_IN;
/// While a tab is shown, display, contrast, text-size and animation settings and the foreground
/// desktop are re-read at least this often, and at once when Windows announces a change.
const SETTINGS_INTERVAL: Duration = Duration::from_millis(500);
/// With nothing shown the tab thread has nothing to follow: Windows announces display and
/// setting changes as messages, and a session wakes the thread. This is only a safety net.
const IDLE_SETTINGS_INTERVAL: Duration = Duration::from_secs(2);
/// The accessible name of the Stop button. It stays the same while the painted label says whether
/// Esc stops the agent too.
const STOP_BUTTON_NAME: &str = "Stop agent";
/// The window class of the Allow again control. Deliberately not `BUTTON`: see [`ButtonRole`].
const ALLOW_AGAIN_CLASS: windows::core::PCWSTR = w!("ControlFreakAllowAgain");
/// The accessible name of the Allow again control, which says that assistive technology cannot press it.
const ALLOW_AGAIN_NAME: &str = "Allow again, with a mouse, touch or pen only";
/// Identifies this module's subclass on the Stop button.
const BUTTON_SUBCLASS_ID: usize = 0x5354_4f50;
/// Sent to a window when the pointer leaves it, after `TrackMouseEvent` asked for it.
const WM_MOUSELEAVE: u32 = 0x02A3;

#[derive(Clone, Copy, PartialEq, Eq)]
enum EscapeState {
    Released,
    PassedThrough,
    Consumed,
}

thread_local! {
    static CONTROLLER: RefCell<Option<StopController>> = const { RefCell::new(None) };
    /// On the Esc thread: what the tab shows, which decides whether Esc stops.
    static SIGNALS: RefCell<Option<Arc<SessionSignals>>> = const { RefCell::new(None) };
    static ESC_STATE: Cell<EscapeState> = const { Cell::new(EscapeState::Released) };
    static SETTINGS_CHANGED: Cell<bool> = const { Cell::new(false) };
    /// The look of every Stop button on this thread, by window handle. The tab loop paints the
    /// faces; the button's own messages (the pointer arriving, a press) pick which one shows.
    static BUTTON_LOOKS: RefCell<HashMap<isize, ButtonLook>> = RefCell::new(HashMap::new());
    /// When each control on this thread appeared, by window handle (see [`ALLOW_AGAIN_ARMING`]).
    static SHOWN_AT: RefCell<HashMap<isize, Instant>> = RefCell::new(HashMap::new());
}

/// Allow again appears where Stop was, so the second click of a double click on Stop would land on
/// it. It ignores a press that begins this soon after it appears.
const ALLOW_AGAIN_ARMING: Duration = Duration::from_secs(1);

/// What one Stop button shows and where: its painted faces, in [`ButtonState::ALL`] order, and
/// whether the pointer is over it or pressing it.
struct ButtonLook {
    faces: [DibSurface; 3],
    origin: POINT,
    hot: bool,
    pressed: bool,
}

impl ButtonLook {
    const fn state(&self) -> ButtonState {
        if self.pressed {
            ButtonState::Pressed
        } else if self.hot {
            ButtonState::Hot
        } else {
            ButtonState::Rest
        }
    }
}

fn button_key(button: HWND) -> isize {
    button.0 as isize
}

/// Puts the face for the button's current state on screen. A button that has not been painted
/// yet has nothing to show.
fn present_button(button: HWND) -> io::Result<()> {
    BUTTON_LOOKS.with(|looks| {
        let looks = looks.borrow();
        let Some(look) = looks.get(&button_key(button)) else {
            return Ok(());
        };
        let face = &look.faces[look.state() as usize];
        face.present(button, look.origin, 255)
    })
}

/// Changes a button's look from one of its own messages and shows the new face. Returns whether
/// anything changed. A window procedure has nowhere to report a failed presentation: the button
/// keeps its last face and still takes clicks.
fn change_button(button: HWND, change: impl FnOnce(&mut ButtonLook)) -> bool {
    let changed = BUTTON_LOOKS.with(|looks| {
        // Never re-entered in practice; a message that did arrive mid-update is skipped rather
        // than allowed to panic inside a window procedure.
        let Ok(mut looks) = looks.try_borrow_mut() else {
            return false;
        };
        looks.get_mut(&button_key(button)).is_some_and(|look| {
            let before = look.state();
            change(look);
            look.state() != before
        })
    });
    if changed {
        let _ = present_button(button);
    }
    changed
}

/// What the desktop glow controller last had acknowledged, so the session tab can say whether
/// the agent is acting right now. Written by the server's glow controller; read by the tab.
pub struct SessionSignals {
    activity: AtomicU8,
    /// Counts acknowledged actions, so an action that starts and ends between two polls of the
    /// tab still shows as working.
    actions: AtomicU64,
    /// The tab's UI thread, woken on every change so it does not wait for its next poll.
    ui_thread: AtomicU32,
    /// The tab about to start was started by a screen read, which it should show.
    announce_read: AtomicBool,
    /// The tab shows "Esc to stop". Written by the tab thread, read by the Esc hook.
    esc_hint: AtomicBool,
    /// What the running action does, a [`Doing`]. Only words: nothing is decided by it.
    doing: AtomicU8,
    /// Draws a mark around what an action touched, while a glow helper runs.
    marks: Mutex<Option<MarkSink>>,
    elevated: bool,
}

type MarkSink = Box<dyn Fn(Mark) + Send>;

impl SessionSignals {
    pub fn new(elevated: bool) -> Self {
        Self {
            activity: AtomicU8::new(0),
            actions: AtomicU64::new(0),
            ui_thread: AtomicU32::new(0),
            announce_read: AtomicBool::new(false),
            esc_hint: AtomicBool::new(false),
            doing: AtomicU8::new(0),
            marks: Mutex::new(None),
            elevated,
        }
    }

    /// Asks the next tab to start with the screen read that caused it still to be shown, instead
    /// of treating every read so far as already seen. Used when a read starts the tab.
    pub fn announce_latest_read(&self) {
        self.announce_read.store(true, Ordering::Release);
    }

    /// Records an acknowledged indicator level: `true` while an input action runs.
    pub fn set_acting(&self, acting: bool) {
        if acting {
            self.actions.fetch_add(1, Ordering::AcqRel);
        }
        // Sequentially consistent with the Esc hint, which the hook reads before it (see
        // `escape_stops`).
        self.activity
            .store(if acting { 2 } else { 1 }, Ordering::SeqCst);
        self.wake();
    }

    /// Sends every later mark to `sink`, which must return at once: it is called between the steps
    /// of an action. It replaces the sink of an earlier helper.
    pub fn draw_marks_with(&self, sink: impl Fn(Mark) + Send + 'static) {
        *self.marks.lock().unwrap_or_else(PoisonError::into_inner) = Some(Box::new(sink));
    }

    /// Records what the action that now runs does, for the words on the line.
    pub(super) fn begin(&self, doing: Doing) {
        if self.doing.swap(doing as u8, Ordering::AcqRel) != doing as u8 {
            self.wake();
        }
    }

    /// Draws a mark around what an action touched. A mark is decoration: nothing waits for it and
    /// nothing fails without it.
    pub(super) fn mark(&self, mark: Mark) {
        if let Some(sink) = self
            .marks
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
        {
            sink(mark);
        }
    }

    fn doing(&self) -> Doing {
        Doing::from_code(self.doing.load(Ordering::Acquire))
    }

    /// Records that the indicator was hidden at the end of a session.
    pub fn clear(&self) {
        self.activity.store(0, Ordering::Release);
        self.wake();
    }

    fn activity(&self) -> Activity {
        match self.activity.load(Ordering::Acquire) {
            2 => Activity::Working,
            1 => Activity::Waiting,
            _ => Activity::Idle,
        }
    }

    fn actions(&self) -> u64 {
        self.actions.load(Ordering::Acquire)
    }

    /// Records whether the tab now shows "Esc to stop".
    fn show_esc_hint(&self, shown: bool) {
        self.esc_hint.store(shown, Ordering::SeqCst);
    }

    /// Whether a physical Esc stops the session now: while an action runs, and for as long as the
    /// tab still says "Esc to stop". While the tab says the agent is waiting, Esc belongs to the
    /// application. Both are atomics, so the hook answers without waiting for anything. An action
    /// counts from the moment its level is acknowledged, before the tab repaints, so Esc never
    /// passes through while input is being sent.
    ///
    /// The hint is read first, and all four accesses are sequentially consistent. A hint already
    /// cleared means the tab said "waiting" by then, and an action acknowledged before the second
    /// read is still seen; a tab thread that clears a stale hint while an action starts can then
    /// never hide both from the hook.
    fn escape_stops(&self) -> bool {
        self.esc_hint.load(Ordering::SeqCst) || self.activity.load(Ordering::SeqCst) == 2
    }

    fn wake(&self) {
        let thread = self.ui_thread.load(Ordering::SeqCst);
        if thread != 0 {
            // SAFETY: Posts a value-only message to a thread ID; a thread that has exited only
            // makes the call fail, which is harmless because its next poll picks up the change.
            let _ = unsafe { PostThreadMessageW(thread, WM_APP, WPARAM(0), LPARAM(0)) };
        }
    }
}

/// Independent native session tab, Stop button and (for sessions) physical Esc monitor. Never calls a provider.
pub struct UserStop {
    shutdown: Arc<AtomicBool>,
    signals: Arc<SessionSignals>,
    worker: Option<thread::JoinHandle<()>>,
    /// Owns the keyboard hook, which exists only while a session is owned.
    escape: Option<EscapeMonitor>,
}

impl UserStop {
    /// Starts the tab and its Stop button, without the Esc monitor, so it can show the brief
    /// "reading the screen" state for observation tools. It claims no session and installs no
    /// keyboard hook; [`UserStop::attach_session_monitor`] adds the Esc monitor for sessions.
    ///
    /// A failure to start is returned and stops nothing: the server keeps running and the caller
    /// tolerates it (observation) or refuses the session with the reason. After a successful
    /// start, a failure of the tab thread closes admission with its reason (see
    /// [`StopController::stop_with_failure`]) and calls `report` with the same text.
    pub fn start_tab(
        controller: &StopController,
        signals: Arc<SessionSignals>,
        report: impl Fn(String) + Send + 'static,
    ) -> Result<Self, String> {
        super::ensure_dpi_awareness().map_err(|error| error.to_string())?;
        let shutdown = Arc::new(AtomicBool::new(false));
        let exiting = Arc::clone(&shutdown);
        let thread_signals = Arc::clone(&signals);
        let (sender, receiver) = mpsc::sync_channel(1);
        let thread_controller = controller.clone();
        let worker = thread::Builder::new()
            .name("controlfreak-user-stop".to_owned())
            .spawn(move || {
                let controller = thread_controller;
                CONTROLLER.with(|slot| *slot.borrow_mut() = Some(controller.clone()));
                let started = Cell::new(false);
                if let Err(error) = run(&controller, &thread_signals, &exiting, &sender, &started) {
                    if started.get() {
                        record_tab_failure(&controller, &report, &error);
                    } else {
                        let _ = sender.send(Err(error.to_string()));
                    }
                }
                CONTROLLER.with(|slot| *slot.borrow_mut() = None);
            })
            .map_err(|error| error.to_string())?;
        let guard = Self {
            shutdown,
            signals,
            worker: Some(worker),
            escape: None,
        };
        receiver.recv().map_err(|error| error.to_string())??;
        // Every session, stop and observation change wakes the tab thread at once. The listener
        // is added only now, so a start that failed leaves nothing behind for a retry to pile on.
        let waker: Weak<SessionSignals> = Arc::downgrade(&guard.signals);
        controller.subscribe(move || {
            waker.upgrade().is_some_and(|signals| {
                signals.wake();
                true
            })
        });
        Ok(guard)
    }

    /// Starts the Esc monitor if it is not running. Its keyboard hook belongs to a thread of its
    /// own and exists only while a session is owned. Calling it again changes nothing.
    pub fn attach_session_monitor(&mut self, controller: &StopController) -> Result<(), String> {
        if self.escape.is_none() {
            self.escape = Some(
                EscapeMonitor::start(controller, Arc::clone(&self.signals), || {
                    Box::new(SystemHook::default())
                })
                .map_err(|error| format!("the Esc monitor could not start: {error}"))?,
            );
        }
        Ok(())
    }
}

impl Drop for UserStop {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::SeqCst);
        self.signals.wake();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
        self.escape.take();
    }
}

/// The tab and its Stop button are gone after a successful start, so fail closed and keep the
/// reason where the agent (refusals), `get_server_status` (through `report`) and the log see it.
fn record_tab_failure(controller: &StopController, report: &impl Fn(String), error: &io::Error) {
    let reason = format!("the session tab stopped working: {error}");
    eprintln!(
        "{}",
        serde_json::json!({"event": "session_tab_failed", "reason": reason})
    );
    controller.stop_with_failure(reason.clone());
    report(reason);
}

/// Reads the displays for the tab at each settings poll. Windows may report no usable display
/// for a moment (see [`super::indicator::TopologyGap`]). While no session is owned the tab has
/// nothing it must show, so it keeps its windows as they are and the next poll reads again;
/// admission stays open. While a session is owned the tab must be on screen, so the same reading
/// fails closed.
struct DisplayWatch<R> {
    read: R,
    /// The last reading was a gap, so the tab windows may not match the displays.
    gap: bool,
}

impl<R: FnMut() -> io::Result<Vec<Monitor>>> DisplayWatch<R> {
    const fn new(read: R) -> Self {
        Self { read, gap: false }
    }

    /// The displays to put tabs on, or `None` during a gap. The windows are kept through a gap,
    /// so displays that come back as they were need no new windows.
    fn poll(&mut self, session_owned: bool) -> io::Result<Option<Vec<Monitor>>> {
        match usable_monitors((self.read)()?) {
            Ok(monitors) => {
                self.gap = false;
                Ok(Some(monitors))
            }
            Err(gap) if !session_owned => {
                // Logged when the gap starts, not at every poll while it lasts.
                if !self.gap {
                    eprintln!(
                        "{}",
                        serde_json::json!({"event": "session_tab_display_gap", "reason": gap.to_string()})
                    );
                }
                self.gap = true;
                Ok(None)
            }
            Err(gap) => Err(gap.into()),
        }
    }

    /// A session that starts during a gap reads the displays at once instead of waiting for the
    /// next poll.
    const fn must_read_now(&self, session_owned: bool) -> bool {
        self.gap && session_owned
    }
}

/// Installs and removes the low-level keyboard hook on the thread that calls it. A trait so that
/// tests can count installs without hooking the developer's keyboard.
trait KeyboardHook {
    fn install(&mut self) -> io::Result<()>;
    fn uninstall(&mut self);
}

/// The real hook. Both calls must run on the Esc monitor thread, which pumps its messages.
#[derive(Default)]
struct SystemHook {
    hook: Option<HHOOK>,
}

impl KeyboardHook for SystemHook {
    fn install(&mut self) -> io::Result<()> {
        if self.hook.is_some() {
            return Ok(());
        }
        // SAFETY: The module handle call takes no pointers; the hook callback is a plain function
        // and the calling thread pumps messages, as a low-level hook requires.
        unsafe {
            let instance: HINSTANCE = GetModuleHandleW(None)
                .map_err(|error| windows_error("GetModuleHandleW", &error))?
                .into();
            // A key already held before monitoring must retain its matching release.
            ESC_STATE.with(|state| {
                state.set(if GetAsyncKeyState(i32::from(VK_ESCAPE.0)) < 0 {
                    EscapeState::PassedThrough
                } else {
                    EscapeState::Released
                });
            });
            self.hook = Some(
                SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard_proc), Some(instance), 0)
                    .map_err(|error| windows_error("SetWindowsHookExW", &error))?,
            );
        }
        Ok(())
    }

    fn uninstall(&mut self) {
        if let Some(hook) = self.hook.take() {
            // SAFETY: The handle was returned by SetWindowsHookExW on this thread and is released
            // exactly once.
            let _ = unsafe { UnhookWindowsHookEx(hook) };
        }
        ESC_STATE.with(|state| state.set(EscapeState::Released));
    }
}

impl Drop for SystemHook {
    fn drop(&mut self) {
        self.uninstall();
    }
}

/// Watches for session ownership and keeps the keyboard hook installed exactly while a session is
/// owned. The thread does only that, so the hook is never starved by painting or shell calls.
struct EscapeMonitor {
    exiting: Arc<AtomicBool>,
    thread_id: Arc<AtomicU32>,
    worker: Option<thread::JoinHandle<()>>,
    controller: StopController,
}

impl EscapeMonitor {
    fn start(
        controller: &StopController,
        signals: Arc<SessionSignals>,
        make_hook: impl FnOnce() -> Box<dyn KeyboardHook> + Send + 'static,
    ) -> io::Result<Self> {
        let exiting = Arc::new(AtomicBool::new(false));
        let thread_id = Arc::new(AtomicU32::new(0));
        let wake_id = Arc::clone(&thread_id);
        let wake_exiting = Arc::clone(&exiting);
        let wake_exiting_on_failure = Arc::clone(&exiting);
        controller.subscribe(move || {
            post_wake(wake_id.load(Ordering::Acquire));
            !wake_exiting.load(Ordering::Acquire)
        });
        let worker = {
            let controller = controller.clone();
            let thread_id = Arc::clone(&thread_id);
            let exiting = Arc::clone(&exiting);
            thread::Builder::new()
                .name("controlfreak-escape-hook".to_owned())
                .spawn(move || {
                    SIGNALS.with(|slot| *slot.borrow_mut() = Some(signals));
                    escape_loop(&controller, make_hook(), &thread_id, &exiting);
                    SIGNALS.with(|slot| *slot.borrow_mut() = None);
                })
                // The listener above is already subscribed; mark it finished so it removes
                // itself on the next notification instead of lingering.
                .inspect_err(|_| wake_exiting_on_failure.store(true, Ordering::Release))?
        };
        controller.set_esc_monitor_attached(true);
        Ok(Self {
            exiting,
            thread_id,
            worker: Some(worker),
            controller: controller.clone(),
        })
    }
}

impl Drop for EscapeMonitor {
    fn drop(&mut self) {
        // SeqCst pairs this store and the thread ID load with the monitor's mirror-image
        // store of its thread ID and load of this flag, so one of them always sees the other.
        self.exiting.store(true, Ordering::SeqCst);
        post_wake(self.thread_id.load(Ordering::SeqCst));
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
        self.controller.set_esc_monitor_attached(false);
    }
}

/// Wakes a thread that sleeps in its message queue.
fn post_wake(thread: u32) {
    if thread != 0 {
        // SAFETY: Posts a value-only message to a thread ID; a thread that has exited only makes
        // the call fail, which is harmless because it re-reads the state before it sleeps again.
        let _ = unsafe { PostThreadMessageW(thread, WM_APP, WPARAM(0), LPARAM(0)) };
    }
}

fn escape_loop(
    controller: &StopController,
    hook: Box<dyn KeyboardHook>,
    thread_id: &AtomicU32,
    exiting: &AtomicBool,
) {
    CONTROLLER.with(|slot| *slot.borrow_mut() = Some(controller.clone()));
    // Create this thread's message queue before announcing it, so a wake-up is never lost.
    drain_messages();
    // SAFETY: Takes no arguments and returns this thread's ID.
    thread_id.store(unsafe { GetCurrentThreadId() }, Ordering::SeqCst);
    escape_loop_with(controller, hook, exiting, drain_messages, || {
        wait_for_input(ESCAPE_SAFETY_MS).map(|_| ())
    });
    CONTROLLER.with(|slot| *slot.borrow_mut() = None);
}

/// The longest the Esc monitor sleeps without a wake-up. Posted wake-ups end the wait at once;
/// this only bounds the damage if one is ever consumed unseen, so shutdown cannot hang.
const ESCAPE_SAFETY_MS: u32 = 2_000;

fn escape_loop_with(
    controller: &StopController,
    mut hook: Box<dyn KeyboardHook>,
    exiting: &AtomicBool,
    mut drain: impl FnMut(),
    mut wait: impl FnMut() -> windows::core::Result<()>,
) {
    let mut installed = false;
    loop {
        // Drain first and read the flag after it: a shutdown wake-up that the drain consumes is
        // then still seen through the flag it follows, instead of being lost before the wait.
        drain();
        if exiting.load(Ordering::SeqCst) {
            break;
        }
        // One failed install per session is reported; the controller forgets the failure when the
        // next session starts, so retrying on every wake-up would only spam.
        let failed = controller.esc_install_failed();
        let (session_owned, generation) = controller.session_snapshot();
        match hook_action(session_owned, installed, failed) {
            HookAction::Install => match hook.install() {
                Ok(()) => {
                    installed = true;
                    controller.confirm_esc_hook(generation);
                }
                Err(error) => {
                    controller.set_esc_install_failed(error.to_string());
                    eprintln!(
                        "{}",
                        serde_json::json!({
                            "event": "esc_monitor_unavailable",
                            "reason": error.to_string(),
                        })
                    );
                }
            },
            HookAction::Uninstall => {
                controller.set_esc_stop_available(false);
                hook.uninstall();
                installed = false;
            }
            HookAction::Wait => {
                // A hook kept from the previous session is confirmed again for this one.
                if installed && session_owned {
                    controller.confirm_esc_hook(generation);
                }
            }
        }
        // The wait dispatches nothing itself. It returns when any message is queued for this
        // thread, including a pending hook call, and `drain_messages` at the top of the loop
        // answers it. A session change, or shutdown, posts a message that ends the wait too.
        if wait().is_err() {
            break;
        }
    }
    if installed {
        controller.set_esc_stop_available(false);
        hook.uninstall();
    }
}

/// What the Esc monitor does next.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HookAction {
    Install,
    Uninstall,
    Wait,
}

fn hook_action(session_owned: bool, installed: bool, failed: bool) -> HookAction {
    match (session_owned, installed, failed) {
        (true, false, false) => HookAction::Install,
        (false, true, _) => HookAction::Uninstall,
        _ => HookAction::Wait,
    }
}

/// Dispatches every queued message so hook callbacks and window messages are answered.
fn drain_messages() {
    let mut message = MSG::default();
    // SAFETY: `message` is writable for each synchronous dequeue on this thread's own queue.
    while unsafe { PeekMessageW(&raw mut message, None, 0, 0, PM_REMOVE) }.as_bool() {
        // SAFETY: The message was just retrieved for a window owned by this thread, or has none.
        unsafe { DispatchMessageW(&raw const message) };
    }
}

// Owned by the UI thread, including partially initialized failure paths.
struct NativeStop {
    instance: HINSTANCE,
    tabs: Vec<TabWindow>,
}

impl NativeStop {
    fn create() -> io::Result<Self> {
        // SAFETY: This UI thread owns the class. The guard releases every successfully created
        // resource if a later call fails.
        unsafe {
            let instance: HINSTANCE = GetModuleHandleW(None)
                .map_err(|error| windows_error("GetModuleHandleW", &error))?
                .into();
            let descriptor = WNDCLASSW {
                lpfnWndProc: Some(window_proc),
                hInstance: instance,
                lpszClassName: CLASS_NAME,
                ..Default::default()
            };
            if RegisterClassW(&raw const descriptor) == 0 {
                return Err(windows_error(
                    "RegisterClassW",
                    &windows::core::Error::from_thread(),
                ));
            }
            // The arrow is a shared system cursor, never destroyed; without a class cursor the
            // pointer would keep whatever shape it had where it came from.
            let allow_again = WNDCLASSW {
                lpfnWndProc: Some(allow_again_proc),
                hInstance: instance,
                hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
                lpszClassName: ALLOW_AGAIN_CLASS,
                ..Default::default()
            };
            if RegisterClassW(&raw const allow_again) == 0 {
                let error = windows::core::Error::from_thread();
                let _ = UnregisterClassW(CLASS_NAME, Some(instance));
                return Err(windows_error("RegisterClassW", &error));
            }
            Ok(Self {
                instance,
                tabs: Vec::new(),
            })
        }
    }

    /// Keeps one tab window per display, rebuilding them when displays or their DPI change.
    fn sync_monitors(&mut self, monitors: &[Monitor]) -> io::Result<bool> {
        let current: Vec<Monitor> = self.tabs.iter().map(|tab| tab.monitor).collect();
        if current == monitors {
            return Ok(false);
        }
        self.tabs.clear();
        for monitor in monitors.iter().copied() {
            self.tabs.push(TabWindow::create(self.instance, monitor)?);
        }
        Ok(true)
    }
}

impl Drop for NativeStop {
    fn drop(&mut self) {
        // Destroy the windows before their class.
        self.tabs.clear();
        // SAFETY: Both classes were registered on this thread and are released once.
        unsafe {
            let _ = UnregisterClassW(CLASS_NAME, Some(self.instance));
            let _ = UnregisterClassW(ALLOW_AGAIN_CLASS, Some(self.instance));
        }
    }
}

/// The tab on one display: a click-through, capture-excluded layered window centred on the
/// display's top edge, in the gap the glow helper leaves in its line there. Its control is the one
/// part that takes clicks.
struct TabWindow {
    hwnd: HWND,
    monitor: Monitor,
    tab: Option<PaintedTab>,
    origin: POINT,
    visible: bool,
    /// The accessible name last given to the window.
    name: String,
    button: TabButton,
    allow_again: TabButton,
}

/// Where a control painted at `(left, top)` of its tab goes: beside the words, kept inside the
/// display. `None` when the display is too small to show it.
fn control_origin(
    monitor: Monitor,
    tab: POINT,
    (left, top): (i32, i32),
    look: ControlLook,
) -> Option<POINT> {
    let y = tab.y + top;
    if y + look.height > monitor.bottom || look.width > monitor.width() {
        return None;
    }
    Some(POINT {
        x: (tab.x + left).clamp(monitor.left, monitor.right - look.width),
        y,
    })
}

/// Whether a mouse or key message that reached the Stop button came from input hardware (mouse,
/// touch, pen or keyboard), as an allow-list: only an origin of `IMO_HARDWARE` counts. The
/// agent's own input tools are injected, and a posted message from another process reports no
/// origin (`IMO_UNAVAILABLE`), so neither can press the button. `IMO_SYSTEM` is refused too: no
/// supported way to press the button produces it. An unreadable origin is refused. Assistive
/// technology that invokes the Stop button through UI Automation does not need an origin: it
/// sends `BM_CLICK`, which is handled before this check. The Allow again control has no such
/// path, so this check is the only way to press it.
fn input_is_from_a_person(source: windows::core::Result<INPUT_MESSAGE_SOURCE>) -> bool {
    source.is_ok_and(|source| is_hardware(source.originId))
}

fn is_hardware(origin: INPUT_MESSAGE_ORIGIN_ID) -> bool {
    origin == IMO_HARDWARE
}

/// The stricter rule of the Allow again control: a hardware origin, and a pointing device as
/// the device. Windows also reports `IMO_HARDWARE` for input that an application with the
/// `UIAccess` manifest attribute injects, so the device type is a second check: a keyboard, and a
/// device Windows cannot name (as for sent messages and, possibly, such injection), are refused.
fn pointer_is_from_a_person(source: windows::core::Result<INPUT_MESSAGE_SOURCE>) -> bool {
    let pointing = IMDT_MOUSE.0 | IMDT_TOUCH.0 | IMDT_PEN.0 | IMDT_TOUCHPAD.0;
    source.is_ok_and(|source| {
        is_hardware(source.originId)
            && source.deviceType.0 != 0
            && source.deviceType.0 & !pointing == 0
    })
}

fn current_input_source() -> windows::core::Result<INPUT_MESSAGE_SOURCE> {
    let mut source = INPUT_MESSAGE_SOURCE::default();
    // SAFETY: `source` is writable for the synchronous call, which reads the calling thread's
    // current message.
    unsafe { GetCurrentInputMessageSource(&raw mut source) }.map(|()| source)
}

/// The current message's source. `BM_CLICK` and the other messages that do not come from the
/// input queue report no origin; they are not input and are handled before this is asked.
fn current_input_is_from_a_person() -> bool {
    input_is_from_a_person(current_input_source())
}

/// Which control a [`TabButton`] is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ButtonRole {
    /// Stops the session. A standard `BUTTON`, so UI Automation can invoke it: anyone may stop.
    Stop,
    /// Reopens input after the user's own stop. It is not a `BUTTON`, so UI Automation offers no
    /// Invoke pattern for it, and it ignores `BM_CLICK`, which any process on the desktop can
    /// send, including one the agent drives. Only a press whose origin is input hardware counts.
    AllowAgain,
}

impl ButtonRole {
    const fn accessible_name(self) -> &'static str {
        match self {
            Self::Stop => STOP_BUTTON_NAME,
            Self::AllowAgain => ALLOW_AGAIN_NAME,
        }
    }
}

/// A control on its own small window, owned by the tab: the Stop button or the Allow again
/// control. It is enabled and not transparent, so hit-testing resolves to it, and its process is
/// not the target's, which the pointer checks refuse; it also drops input whose origin is not
/// input hardware, so the agent's injected input cannot press it. It never takes focus.
///
/// The Stop button is a real, native `BUTTON`: it exposes the Invoke pattern to UI Automation,
/// so voice control and switch access can press it, as can a mouse, finger or pen; an on-screen
/// keyboard sends keys, which the button drops. The Allow again control is a window of this
/// module's own class instead, so only a mouse, finger or pen can press it (see [`ButtonRole`]).
///
/// The window text is the accessible name; the picture and the press are handled here. Both are
/// layered and show faces the tab's painter made, so they have the tab's ink, hand and paper. The press is tracked here (see [`pointer_message`]), because a top-level
/// button reports its click to the desktop window, where nothing of ours hears it.
struct TabButton {
    role: ButtonRole,
    hwnd: HWND,
    /// The look and palette the faces were painted for.
    fitted: Option<(ControlLook, Palette)>,
    shown: Option<(i32, i32, i32, i32)>,
}

impl TabButton {
    fn create(instance: HINSTANCE, owner: HWND, role: ButtonRole) -> io::Result<Self> {
        // The window text is the control's accessible name.
        let name: Vec<u16> = role
            .accessible_name()
            .encode_utf16()
            .chain(Some(0))
            .collect();
        let (class, style) = match role {
            ButtonRole::Stop => (
                w!("BUTTON"),
                WS_POPUP | WINDOW_STYLE(BS_OWNERDRAW.cast_unsigned()),
            ),
            ButtonRole::AllowAgain => (ALLOW_AGAIN_CLASS, WS_POPUP),
        };
        // SAFETY: The class is a system class or one this thread registered, the owner is a live
        // window of this thread, `name` is NUL-terminated and copied by the call, and the
        // returned HWND is owned by this value until Drop destroys it.
        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_LAYERED,
                class,
                PCWSTR(name.as_ptr()),
                style,
                0,
                0,
                1,
                1,
                Some(owner),
                None,
                Some(instance),
                None,
            )
        }
        .map_err(|error| windows_error("CreateWindowExW(tab control)", &error))?;
        // SAFETY: This thread owns `hwnd`; capture affinity stores no Rust pointers.
        if let Err(error) = unsafe { SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE) } {
            // SAFETY: Window creation succeeded and ownership has not escaped this function.
            let _ = unsafe { DestroyWindow(hwnd) };
            return Err(windows_error("SetWindowDisplayAffinity", &error));
        }
        // The Allow again class has its own window procedure; only the system button needs the
        // subclass.
        let subclassed = role != ButtonRole::Stop
            // SAFETY: `hwnd` belongs to this thread; the callback is a plain function and keeps no
            // reference data.
            || unsafe { SetWindowSubclass(hwnd, Some(button_subclass), BUTTON_SUBCLASS_ID, 0) }
                .as_bool();
        if !subclassed {
            // SAFETY: Window creation succeeded and ownership has not escaped this function.
            let _ = unsafe { DestroyWindow(hwnd) };
            return Err(windows_error(
                "SetWindowSubclass",
                &windows::core::Error::from_thread(),
            ));
        }
        Ok(Self {
            role,
            hwnd,
            fitted: None,
            shown: None,
        })
    }

    /// Paints the button's faces for its label, size and the palette. Returns whether they were
    /// painted anew.
    fn fit(&mut self, painter: &Painter, palette: &Palette, look: ControlLook) -> io::Result<bool> {
        let key = (look, *palette);
        if self.fitted == Some(key) {
            return Ok(false);
        }
        let paint = |state| painter.paint_button(look, state, palette);
        let [rest, hot, pressed] = ButtonState::ALL;
        let faces = [paint(rest)?, paint(hot)?, paint(pressed)?];
        BUTTON_LOOKS.with(|looks| {
            let mut looks = looks.borrow_mut();
            match looks.get_mut(&button_key(self.hwnd)) {
                Some(look) => look.faces = faces,
                None => {
                    looks.insert(
                        button_key(self.hwnd),
                        ButtonLook {
                            faces,
                            origin: POINT::default(),
                            hot: false,
                            pressed: false,
                        },
                    );
                }
            }
        });
        self.fitted = Some(key);
        Ok(true)
    }

    /// Shows the button at `rect` (left, top, width, height) above everything. `repainted` shows
    /// freshly painted faces on a button that has not moved.
    fn place(&mut self, rect: (i32, i32, i32, i32), repainted: bool) -> io::Result<()> {
        if self.shown == Some(rect) && !repainted {
            return Ok(());
        }
        let (x, y, width, height) = rect;
        BUTTON_LOOKS.with(|looks| {
            if let Some(look) = looks.borrow_mut().get_mut(&button_key(self.hwnd)) {
                look.origin = POINT { x, y };
            }
        });
        // A layered window shows what it was last given, so the face goes first.
        present_button(self.hwnd)?;
        // SAFETY: This thread owns the HWND; the call only moves, sizes and shows it above other
        // topmost windows, without activating it.
        let _ = unsafe {
            SetWindowPos(
                self.hwnd,
                Some(HWND_TOPMOST),
                x,
                y,
                width,
                height,
                SWP_NOACTIVATE | SWP_SHOWWINDOW,
            )
        };
        if self.shown.is_none() {
            SHOWN_AT.with(|shown| {
                shown
                    .borrow_mut()
                    .insert(button_key(self.hwnd), Instant::now())
            });
        }
        self.shown = Some(rect);
        Ok(())
    }

    /// Hides the button. It comes back at rest: a pointer that was over it is not told it left.
    fn hide(&mut self) {
        if self.shown.take().is_none() {
            return;
        }
        // SAFETY: Hiding a window owned by this thread retains no pointers.
        let _ = unsafe { ShowWindow(self.hwnd, SW_HIDE) };
        SHOWN_AT.with(|shown| shown.borrow_mut().remove(&button_key(self.hwnd)));
        BUTTON_LOOKS.with(|looks| {
            if let Some(look) = looks.borrow_mut().get_mut(&button_key(self.hwnd)) {
                look.hot = false;
                look.pressed = false;
            }
        });
    }

    /// Keeps a shown button above windows that became topmost after it.
    fn raise(&self) {
        if self.shown.is_some() {
            // SAFETY: This thread owns the HWND; the call changes only z-order.
            let _ = unsafe {
                SetWindowPos(
                    self.hwnd,
                    Some(HWND_TOPMOST),
                    0,
                    0,
                    0,
                    0,
                    SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE,
                )
            };
        }
    }
}

impl Drop for TabButton {
    fn drop(&mut self) {
        // The faces go with the button; a thread that is already ending has dropped them.
        let _ = BUTTON_LOOKS.try_with(|looks| looks.borrow_mut().remove(&button_key(self.hwnd)));
        // SAFETY: The window is owned by this value and released once. Destroying the owner
        // earlier would already have destroyed the window, which only makes this fail.
        unsafe {
            if self.role == ButtonRole::Stop {
                let _ = RemoveWindowSubclass(self.hwnd, Some(button_subclass), BUTTON_SUBCLASS_ID);
            }
            let _ = DestroyWindow(self.hwnd);
        }
    }
}

/// Stops the control session as the user's stop, if one is owned.
fn invoke_stop() -> bool {
    CONTROLLER.with(|slot| {
        slot.borrow()
            .as_ref()
            .is_some_and(StopController::stop_by_user)
    })
}

/// Reopens input after the user's own stop, when the stop allows it (see
/// [`StopController::rearm_by_user`]).
fn invoke_rearm() -> bool {
    CONTROLLER.with(|slot| {
        slot.borrow()
            .as_ref()
            .is_some_and(|controller| controller.rearm_by_user().is_ok())
    })
}

/// Whether a message is mouse or key input, which both controls ignore when injected.
fn is_person_only_message(message: u32) -> bool {
    matches!(
        message,
        WM_LBUTTONDOWN
            | WM_LBUTTONUP
            | WM_LBUTTONDBLCLK
            | WM_RBUTTONDOWN
            | WM_RBUTTONUP
            | WM_MBUTTONDOWN
            | WM_MBUTTONUP
            | WM_KEYDOWN
            | WM_KEYUP
            | WM_SYSKEYDOWN
            | WM_SYSKEYUP
            | WM_CHAR
    )
}

/// Whether the point a mouse message carries in `lparam` (client coordinates) is on `window`.
fn pointer_is_on(window: HWND, lparam: LPARAM) -> bool {
    // The low and high words are signed 16-bit coordinates; the casts keep exactly those bits.
    #[allow(clippy::cast_possible_truncation)]
    let (x, y) = (
        i32::from(lparam.0 as i16),
        i32::from((lparam.0 >> 16) as i16),
    );
    let mut client = RECT::default();
    // SAFETY: `client` is writable for this synchronous call; a failure leaves it empty, so no
    // point is on the window.
    let _ = unsafe { GetClientRect(window, &raw mut client) };
    (client.left..client.right).contains(&x) && (client.top..client.bottom).contains(&y)
}

/// Handles the pointer on a tab control: the look under the pointer, the press, and the click
/// that calls `press`. `Some` is the message's result; `None` leaves it to the window class.
///
/// The class cannot be left to track the press. As a top-level window it ignores the first click
/// (it arms only once it holds the focus) and reports a click to its parent, which for a
/// top-level window is the desktop and not the tab that owns it, so nothing here would hear it.
/// The press is the usual one: it starts on the button, shows while the pointer is on it, and
/// counts when the pointer is released there. The caller has already dropped presses and
/// releases that did not come from input hardware, and nothing here asks for the focus.
fn pointer_message(
    window: HWND,
    message: u32,
    lparam: LPARAM,
    press: fn() -> bool,
) -> Option<LRESULT> {
    // SAFETY: Reads which window of this thread holds the mouse capture; no pointers.
    let pressing = || unsafe { GetCapture() } == window;
    match message {
        WM_LBUTTONDOWN | WM_LBUTTONDBLCLK => {
            // SAFETY: `window` belongs to this thread; capture keeps the release coming here
            // even if the pointer has left the button by then.
            unsafe { SetCapture(window) };
            change_button(window, |look| look.pressed = true);
            Some(LRESULT(0))
        }
        WM_MOUSEMOVE => {
            let on_button = pointer_is_on(window, lparam);
            let pressed = on_button && pressing();
            let was_hot = BUTTON_LOOKS.with(|looks| {
                looks
                    .borrow()
                    .get(&button_key(window))
                    .is_some_and(|look| look.hot)
            });
            change_button(window, |look| {
                look.hot = on_button;
                look.pressed = pressed;
            });
            if on_button && !was_hot {
                let mut track = TRACKMOUSEEVENT {
                    cbSize: u32::try_from(size_of::<TRACKMOUSEEVENT>()).unwrap_or(0),
                    dwFlags: TME_LEAVE,
                    hwndTrack: window,
                    dwHoverTime: 0,
                };
                // SAFETY: `track` is a fully initialized local for this synchronous call. If it
                // fails the button stays lit until it is next hidden, and still works.
                let _ = unsafe { TrackMouseEvent(&raw mut track) };
            }
            None
        }
        WM_LBUTTONUP => {
            if pressing() {
                let clicked = pointer_is_on(window, lparam);
                // SAFETY: Releases the capture this thread took on the press.
                let _ = unsafe { ReleaseCapture() };
                change_button(window, |look| look.pressed = false);
                if clicked {
                    press();
                }
            }
            Some(LRESULT(0))
        }
        WM_CAPTURECHANGED => {
            change_button(window, |look| look.pressed = false);
            None
        }
        WM_MOUSELEAVE => {
            change_button(window, |look| look.hot = false);
            None
        }
        _ => None,
    }
}

unsafe extern "system" fn button_subclass(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _id: usize,
    _data: usize,
) -> LRESULT {
    match message {
        // A click never activates the button's window, so it never takes focus from the user.
        WM_MOUSEACTIVATE => return LRESULT(isize::try_from(MA_NOACTIVATE).unwrap_or(3)),
        // Only the tab removes its controls; another process cannot close it.
        WM_CLOSE => return LRESULT(0),
        // UI Automation's Invoke pattern, and therefore assistive technology, clicks this way.
        // It is not input, so it needs no origin.
        BM_CLICK => {
            invoke_stop();
            return LRESULT(0);
        }
        message if is_person_only_message(message) && !current_input_is_from_a_person() => {
            return LRESULT(0);
        }
        WM_LBUTTONDOWN | WM_LBUTTONDBLCLK | WM_LBUTTONUP | WM_MOUSEMOVE | WM_CAPTURECHANGED
        | WM_MOUSELEAVE => {
            if let Some(result) = pointer_message(window, message, lparam, invoke_stop) {
                return result;
            }
        }
        WM_NCDESTROY => {
            // SAFETY: The window is being destroyed; this removes the subclass that is running.
            let _ =
                unsafe { RemoveWindowSubclass(window, Some(button_subclass), BUTTON_SUBCLASS_ID) };
        }
        _ => {}
    }
    // SAFETY: Forward unchanged callback arguments to the next procedure in the chain.
    unsafe { DefSubclassProc(window, message, wparam, lparam) }
}

/// What the Allow again control does with a message, or `None` to leave it to the default
/// procedure. `from_a_person` reads the current message's origin; it is asked only for mouse and
/// key input.
///
/// Nothing that another process can send presses it. `BM_CLICK` is ignored: that is how UI
/// Automation would invoke a button, and any process on the desktop can send it, including one
/// the agent drives. Keys are ignored too: the control never has the focus. `WM_CLOSE` is
/// ignored, so no other process can remove it. A mouse message counts only when its origin is
/// input hardware and its device a pointing device (see [`pointer_is_from_a_person`]), which a
/// mouse, touch screen or pen gives and injected input, a posted message and a sent one do not.
/// A press that begins before the control has been on screen for [`ALLOW_AGAIN_ARMING`] does not
/// count either.
fn allow_again_message(
    window: HWND,
    message: u32,
    lparam: LPARAM,
    from_a_person: impl FnOnce() -> bool,
) -> Option<LRESULT> {
    match message {
        WM_MOUSEACTIVATE => Some(LRESULT(isize::try_from(MA_NOACTIVATE).unwrap_or(3))),
        BM_CLICK | WM_CLOSE | WM_KEYDOWN | WM_KEYUP | WM_SYSKEYDOWN | WM_SYSKEYUP | WM_CHAR => {
            Some(LRESULT(0))
        }
        message if is_person_only_message(message) && !from_a_person() => Some(LRESULT(0)),
        WM_LBUTTONDOWN | WM_LBUTTONDBLCLK if !shown_long_enough(window, Instant::now()) => {
            Some(LRESULT(0))
        }
        WM_LBUTTONDOWN | WM_LBUTTONDBLCLK | WM_LBUTTONUP | WM_MOUSEMOVE | WM_CAPTURECHANGED
        | WM_MOUSELEAVE => pointer_message(window, message, lparam, invoke_rearm),
        _ => None,
    }
}

/// Whether the control has been on screen for at least [`ALLOW_AGAIN_ARMING`].
fn shown_long_enough(window: HWND, now: Instant) -> bool {
    SHOWN_AT.with(|shown| {
        shown
            .borrow()
            .get(&button_key(window))
            .is_some_and(|at| now.saturating_duration_since(*at) >= ALLOW_AGAIN_ARMING)
    })
}

unsafe extern "system" fn allow_again_proc(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if let Some(result) = allow_again_message(window, message, lparam, || {
        pointer_is_from_a_person(current_input_source())
    }) {
        return result;
    }
    // SAFETY: Forward unchanged Win32 callback arguments to the default procedure.
    unsafe { DefWindowProcW(window, message, wparam, lparam) }
}

impl TabWindow {
    fn create(instance: HINSTANCE, monitor: Monitor) -> io::Result<Self> {
        // SAFETY: The registered class, module and constant strings remain valid; Windows owns the
        // returned HWND until Drop destroys it.
        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_TOPMOST
                    | WS_EX_TOOLWINDOW
                    | WS_EX_NOACTIVATE
                    | WS_EX_LAYERED
                    | WS_EX_TRANSPARENT,
                CLASS_NAME,
                w!("ControlFreak session"),
                // The tab is purely informational. WindowFromPoint skips disabled windows, so
                // point-integrity checks resolve the application beneath the tab instead of this
                // process, and physical clicks pass through the transparent layered window.
                WS_POPUP | WS_DISABLED,
                monitor.left,
                monitor.top,
                1,
                1,
                None,
                None,
                Some(instance),
                None,
            )
        }
        .map_err(|error| windows_error("CreateWindowExW", &error))?;
        // SAFETY: This thread owns `hwnd`; capture affinity stores no Rust pointers.
        if let Err(error) = unsafe { SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE) } {
            // SAFETY: Window creation succeeded and ownership has not escaped this function.
            let _ = unsafe { DestroyWindow(hwnd) };
            return Err(windows_error("SetWindowDisplayAffinity", &error));
        }
        let controls = TabButton::create(instance, hwnd, ButtonRole::Stop).and_then(|button| {
            TabButton::create(instance, hwnd, ButtonRole::AllowAgain)
                .map(|allow_again| (button, allow_again))
        });
        let (button, allow_again) = match controls {
            Ok(controls) => controls,
            Err(error) => {
                // SAFETY: Window creation succeeded and ownership has not escaped this function.
                let _ = unsafe { DestroyWindow(hwnd) };
                return Err(error);
            }
        };
        Ok(Self {
            hwnd,
            monitor,
            tab: None,
            origin: POINT {
                x: monitor.left,
                y: monitor.top,
            },
            visible: false,
            name: String::new(),
            button,
            allow_again,
        })
    }

    /// Shows or hides the Stop button and the Allow again control beside the words, in the same
    /// place; `(stop, allow_again)` says which is offered, and at most one is. Each is shown
    /// only while it is offered, the tab is fully shown and the display has room for it.
    fn place_controls(
        &mut self,
        (stop, allow_again): (bool, bool),
        painter: &Painter,
        palette: &Palette,
    ) -> io::Result<()> {
        let placed = self
            .tab
            .as_ref()
            .filter(|_| self.visible)
            .and_then(|tab| tab.control)
            .and_then(|control| {
                let place = (control.left, control.top);
                control_origin(self.monitor, self.origin, place, control.look)
                    .map(|origin| (origin, control.look))
            });
        // Hide first, so the two never stand in the same place at once.
        for (control, offered) in [
            (&mut self.button, stop),
            (&mut self.allow_again, allow_again),
        ] {
            if !offered || placed.is_none() {
                control.hide();
            }
        }
        for (control, offered) in [
            (&mut self.button, stop),
            (&mut self.allow_again, allow_again),
        ] {
            if let Some((origin, look)) = placed.filter(|_| offered) {
                let repainted = control.fit(painter, palette, look)?;
                control.place((origin.x, origin.y, look.width, look.height), repainted)?;
            }
        }
        Ok(())
    }

    /// Paints `view` for this display and names the window with its words, so a window rebuilt
    /// after a display change is named as soon as it has something to show.
    fn paint(&mut self, painter: &Painter, view: TabView, settings: &Settings) -> io::Result<()> {
        let tab = painter.paint(view, &settings.palette, self.monitor, settings.text_scale)?;
        // Name the window with the words actually painted, which a narrow display or a large
        // text size can change. A possibly held key keeps every recovery step in its name.
        let name = if view.kind == TabKind::InputHeld {
            spoken(view)
        } else {
            tab.spoken.clone()
        };
        self.origin = tab_origin(self.monitor, tab.width);
        self.tab = Some(tab);
        self.set_name(&name);
        Ok(())
    }

    /// Names the window with the tab's message, so screen readers that read windows through UI
    /// Automation or MSAA get the words the tab shows, and tells them when the name changes.
    fn set_name(&mut self, text: &str) {
        if self.name == text {
            return;
        }
        text.clone_into(&mut self.name);
        let wide: Vec<u16> = text.encode_utf16().chain(Some(0)).collect();
        // SAFETY: `wide` is a NUL-terminated buffer that outlives this synchronous call, and this
        // thread owns the window.
        let _ = unsafe { SetWindowTextW(self.hwnd, PCWSTR(wide.as_ptr())) };
        // SAFETY: Value-only notification about a window this thread owns.
        unsafe {
            NotifyWinEvent(
                EVENT_OBJECT_NAMECHANGE,
                self.hwnd,
                OBJID_WINDOW.0,
                i32::try_from(CHILDID_SELF).unwrap_or(0),
            );
        }
    }

    /// Raises a system alert for the window, which screen readers announce without the window
    /// taking focus.
    fn alert(&self) {
        // SAFETY: Value-only notification about a window this thread owns.
        unsafe {
            NotifyWinEvent(
                EVENT_SYSTEM_ALERT,
                self.hwnd,
                OBJID_WINDOW.0,
                i32::try_from(CHILDID_SELF).unwrap_or(0),
            );
        }
    }

    /// Keeps a visible tab above windows that became topmost after it.
    fn raise(&self) {
        self.button.raise();
        self.allow_again.raise();
        if self.visible {
            // SAFETY: This thread owns the HWND; the call changes only z-order, without
            // activating the window or changing its size or position.
            let _ = unsafe {
                SetWindowPos(
                    self.hwnd,
                    Some(HWND_TOPMOST),
                    0,
                    0,
                    0,
                    0,
                    SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE,
                )
            };
        }
    }

    fn present(&mut self, alpha: u8) -> io::Result<()> {
        let Some(tab) = self.tab.as_ref() else {
            return Ok(());
        };
        tab.surface.present(self.hwnd, self.origin, alpha)?;
        if !self.visible {
            // SAFETY: This thread owns the HWND; the call shows it above other topmost windows
            // without activating it and keeps the size and position UpdateLayeredWindow set.
            unsafe {
                SetWindowPos(
                    self.hwnd,
                    Some(HWND_TOPMOST),
                    0,
                    0,
                    0,
                    0,
                    SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE | SWP_SHOWWINDOW,
                )
            }
            .map_err(|error| windows_error("SetWindowPos", &error))?;
            self.visible = true;
        }
        Ok(())
    }

    fn hide(&mut self) {
        self.button.hide();
        self.allow_again.hide();
        if self.visible {
            // SAFETY: Hiding a window owned by this thread retains no pointers.
            let _ = unsafe { ShowWindow(self.hwnd, SW_HIDE) };
            self.visible = false;
        }
    }
}

impl Drop for TabWindow {
    fn drop(&mut self) {
        // Destroying the owner destroys the controls' windows with it; they then only release
        // their faces.
        // SAFETY: `hwnd` is owned by this value and is destroyed exactly once.
        let _ = unsafe { DestroyWindow(self.hwnd) };
    }
}

/// Centred on the display's top edge, in signed virtual-desktop pixels.
fn tab_origin(monitor: Monitor, width: i32) -> POINT {
    POINT {
        x: monitor.left + (monitor.width() - width) / 2,
        y: monitor.top,
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct Settings {
    palette: Palette,
    text_scale: f32,
    animated: bool,
}

impl Settings {
    fn read() -> Self {
        Self {
            palette: Palette::system(),
            text_scale: text_scale(),
            animated: animations_enabled(),
        }
    }
}

/// A whole-window fade, answered to a session starting or ending.
#[derive(Clone, Copy)]
struct Fade {
    started: Instant,
    from: f32,
    to: f32,
    duration: Duration,
}

impl Fade {
    fn alpha(self, now: Instant, animated: bool) -> f32 {
        let progress = (now.saturating_duration_since(self.started).as_secs_f32()
            / self.duration.as_secs_f32())
        .clamp(0.0, 1.0);
        // A finished fade lands exactly on its target, which the alert waits for.
        if !animated || progress >= 1.0 {
            return self.to;
        }
        // The same smoothstep easing the helper uses for the line.
        let eased = progress * progress * (3.0 - 2.0 * progress);
        self.from + (self.to - self.from) * eased
    }

    fn done(self, now: Instant, animated: bool) -> bool {
        !animated || now.saturating_duration_since(self.started) >= self.duration
    }
}

#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
fn alpha_byte(alpha: f32) -> u8 {
    // Clamped to 0..=255 first, so the conversion is exact.
    (alpha.clamp(0.0, 1.0) * 255.0).round() as u8
}

/// What the tab windows are doing between two views.
#[derive(Clone, Copy)]
enum Phase {
    Steady,
    FadingIn(Fade),
    FadingOut(Fade),
}

/// Paints and presents the tab on every display. Every change of message is painted at once at full
/// strength. Only appearing and disappearing fade, over [`TAB_FADE`], and only with Windows
/// animations on. The tab and the helper never draw the same column of the line, so a fade never
/// doubles it.
struct Presenter {
    painter: Painter,
    shown: Option<TabView>,
    requested: Option<TabView>,
    phase: Phase,
    alpha: f32,
    /// A screen-reader alert waiting until the tab is fully on screen.
    alert_pending: bool,
    #[cfg(test)]
    alerts: usize,
}

impl Presenter {
    fn new(painter: Painter) -> Self {
        Self {
            painter,
            shown: None,
            requested: None,
            phase: Phase::Steady,
            alpha: 0.0,
            alert_pending: false,
            #[cfg(test)]
            alerts: 0,
        }
    }

    fn fading(&self) -> bool {
        !matches!(self.phase, Phase::Steady)
    }

    /// Whether the Stop button is shown: only with a steady tab that says an agent owns the PC.
    /// Stopping, a possibly held key, a handback and reading the screen never offer it, because
    /// there is nothing left to stop or no session to stop.
    fn stop_button_offered(&self) -> bool {
        !self.fading() && self.shown.is_some_and(|view| stop_button_for(view.kind))
    }

    /// Whether the steady tab is the user's stop, which Allow again may go with. The caller
    /// also asks the latch whether a re-arm would succeed now.
    fn allow_again_offered(&self) -> bool {
        !self.fading() && self.shown.is_some_and(|view| view.kind == TabKind::Stopped)
    }

    /// Whether the tab says "Esc to stop": a working tab painted while the hook is confirmed,
    /// including while it fades in. The Esc hook reads this, so Esc never passes through while
    /// the tab says it stops.
    fn shows_esc_hint(&self) -> bool {
        self.painter.esc_hint_offered()
            && self.shown.is_some_and(|view| view.kind == TabKind::Working)
            && !matches!(self.phase, Phase::FadingOut(_))
    }

    fn paint(&self, tabs: &mut [TabWindow], view: TabView, settings: &Settings) -> io::Result<()> {
        for tab in tabs {
            tab.paint(&self.painter, view, settings)?;
        }
        Ok(())
    }

    fn present(&self, tabs: &mut [TabWindow]) -> io::Result<()> {
        for tab in tabs {
            tab.present(alpha_byte(self.alpha))?;
        }
        Ok(())
    }

    fn update(
        &mut self,
        tabs: &mut [TabWindow],
        view: Option<TabView>,
        settings: &Settings,
        repaint: bool,
        now: Instant,
    ) -> io::Result<()> {
        let animated = settings.animated;
        if view != self.requested {
            self.alert_pending |= view.is_some_and(|next| announces(self.requested, next));
            self.requested = view;
            let fade = |from, to| Fade {
                started: now,
                from,
                to,
                duration: TAB_FADE,
            };
            match view {
                None => {
                    self.alert_pending = false;
                    if self.shown.is_some() {
                        self.phase = Phase::FadingOut(fade(self.alpha, 0.0));
                    }
                }
                // Stopping and a possibly held key show at once at full strength, cancelling any
                // fade in progress; with animations off, everything does.
                Some(next) if urgent(next) || !animated => {
                    self.paint(tabs, next, settings)?;
                    self.shown = Some(next);
                    self.alpha = 1.0;
                    self.phase = Phase::Steady;
                }
                Some(next) if self.shown.is_none() || matches!(self.phase, Phase::FadingOut(_)) => {
                    self.paint(tabs, next, settings)?;
                    self.shown = Some(next);
                    // The first frame presented is already at the line's starting opacity.
                    self.alpha = self.alpha.max(FADE_IN_FROM);
                    self.phase = Phase::FadingIn(fade(self.alpha, 1.0));
                }
                // A new message replaces the old one at once, at the current strength.
                Some(next) => {
                    self.paint(tabs, next, settings)?;
                    self.shown = Some(next);
                }
            }
            self.present(tabs)?;
        } else if repaint && let Some(shown) = self.shown {
            self.paint(tabs, shown, settings)?;
            self.present(tabs)?;
        }
        match self.phase {
            Phase::Steady => {}
            Phase::FadingIn(fade) => {
                self.alpha = fade.alpha(now, animated);
                if fade.done(now, animated) {
                    self.phase = Phase::Steady;
                }
                self.present(tabs)?;
            }
            Phase::FadingOut(fade) => {
                self.alpha = fade.alpha(now, animated);
                self.present(tabs)?;
                if fade.done(now, animated) {
                    self.shown = None;
                    self.phase = Phase::Steady;
                    tabs.iter_mut().for_each(TabWindow::hide);
                }
            }
        }
        // Announce only once the tab is fully on screen, carrying its new name.
        if self.alert_pending
            && self.shown.is_some()
            && matches!(self.phase, Phase::Steady)
            && self.alpha >= 1.0
        {
            self.alert_pending = false;
            if let Some(first) = tabs.first() {
                first.alert();
                #[cfg(test)]
                {
                    self.alerts += 1;
                }
            }
        }
        Ok(())
    }
}

/// The tab messages that go with a Stop button.
const fn stop_button_for(kind: TabKind) -> bool {
    matches!(kind, TabKind::Working | TabKind::Waiting)
}

/// Stopping and a possibly held key never wait behind a fade.
fn urgent(view: TabView) -> bool {
    matches!(view.kind, TabKind::Stopping | TabKind::InputHeld)
}

/// Whether a change of view is worth a screen-reader announcement: a session starting, stopping,
/// a possible held key, or control handed back. Working and waiting, and the switch between two
/// lines and one row, change only the window name.
fn announces(previous: Option<TabView>, next: TabView) -> bool {
    let previous = previous.map(|view| view.kind);
    match next.kind {
        // A session announces itself only when it also introduces itself on screen, so a run of
        // one-shot actions within a minute of each other is not announced again and again.
        TabKind::Working | TabKind::Waiting => {
            next.expanded
                && matches!(
                    previous,
                    None | Some(TabKind::HandedBack { .. } | TabKind::Reading)
                )
        }
        TabKind::Stopping => previous != Some(TabKind::Stopping),
        TabKind::InputHeld => previous != Some(TabKind::InputHeld),
        // The user's stop is announced, so a screen-reader user hears how to get input back.
        TabKind::Stopped => previous != Some(TabKind::Stopped),
        // Reading the screen is a quiet rename: it claims nothing and takes nothing.
        TabKind::Reading => false,
        // A normal end is a quiet rename; the handback after a stop is announced.
        TabKind::HandedBack { after_stop } => {
            after_stop && !matches!(previous, Some(TabKind::HandedBack { .. }))
        }
    }
}

/// Moves the tab windows to the virtual desktop of the foreground window, as the glow helper does
/// for the line, so a desktop switch never leaves the line without its stop instruction.
fn follow_foreground_desktop(
    manager: &IVirtualDesktopManager,
    current: &mut Option<GUID>,
    tabs: &[TabWindow],
) {
    // SAFETY: Takes no pointers and returns a Windows-owned handle or null.
    let foreground = unsafe { GetForegroundWindow() };
    if foreground.is_invalid() {
        return;
    }
    // SAFETY: COM is initialized on this thread and `foreground` is a Windows-owned handle; a
    // window that closed in between only makes the call fail.
    let Ok(desktop) = (unsafe { manager.GetWindowDesktopId(foreground) }) else {
        return;
    };
    if *current == Some(desktop) || desktop == GUID::zeroed() {
        return;
    }
    let mut moved = true;
    for tab in tabs {
        // SAFETY: The manager is live and `tab.hwnd` is owned by this thread and process.
        moved &= unsafe { manager.MoveWindowToDesktop(tab.hwnd, &raw const desktop) }.is_ok();
    }
    // Remember the desktop only once every tab is on it, so a failed move is retried.
    if moved {
        *current = Some(desktop);
    }
}

fn run(
    controller: &StopController,
    signals: &SessionSignals,
    exiting: &AtomicBool,
    ready: &mpsc::SyncSender<Result<(), String>>,
    started: &Cell<bool>,
) -> io::Result<()> {
    let _com =
        ComApartment::multithreaded().map_err(|error| windows_error("CoInitializeEx", &error))?;
    // Without the shell's manager the tab still works; it just cannot follow desktop switches.
    let desktops = virtual_desktop_manager().ok();
    let presenter = Presenter::new(Painter::new()?);
    let mut native = NativeStop::create()?;
    native.sync_monitors(&enumerate_monitors()?)?;
    // Indicator changes post to this thread so the tab answers them at once, not at its next poll.
    // SAFETY: Takes no arguments and returns this thread's ID.
    signals
        .ui_thread
        .store(unsafe { GetCurrentThreadId() }, Ordering::SeqCst);
    started.set(true);
    let _ = ready.send(Ok(()));
    let result = tab_loop(
        controller,
        signals,
        exiting,
        native,
        presenter,
        desktops.as_ref(),
    );
    signals.ui_thread.store(0, Ordering::SeqCst);
    result
}

fn tab_loop(
    controller: &StopController,
    signals: &SessionSignals,
    exiting: &AtomicBool,
    mut native: NativeStop,
    mut presenter: Presenter,
    desktops: Option<&IVirtualDesktopManager>,
) -> io::Result<()> {
    let mut desktop = None;
    let mut model = TabModel::default();
    let mut settings = Settings::read();
    let mut next_settings = Instant::now() + IDLE_SETTINGS_INTERVAL;
    let mut was_shown = false;
    // A tab started by a screen read shows that read; any other start ignores older reads.
    let mut seen_observations = controller.observation_count().saturating_sub(u64::from(
        signals.announce_read.swap(false, Ordering::AcqRel),
    ));
    let mut reading_until: Option<Instant> = None;
    let mut displays = DisplayWatch::new(read_monitors);
    loop {
        // Drain first and read the flag after it, so a shutdown wake-up consumed by the drain is
        // still seen. The wait below is bounded as well.
        drain_messages();
        if exiting.load(Ordering::SeqCst) {
            break;
        }
        let now = Instant::now();
        let mut repaint = false;
        let observations = controller.observation_count();
        if observations != seen_observations {
            seen_observations = observations;
            reading_until = Some(now + READING);
        }
        let reading = reading_until.is_some_and(|until| now < until);
        let session_owned = controller.session_active();
        // The Esc hint is offered only while the hook is confirmed installed.
        repaint |= presenter
            .painter
            .set_esc_hint(controller.esc_stop_available());
        repaint |= presenter.painter.set_doing(signals.doing());
        if now >= next_settings
            || SETTINGS_CHANGED.with(|flag| flag.replace(false))
            || displays.must_read_now(session_owned)
        {
            let fresh = Settings::read();
            repaint |= fresh != settings;
            settings = fresh;
            // Ownership is read again here, so a session that ended a moment ago is not held to
            // the owned rule.
            if let Some(monitors) = displays.poll(controller.session_active())?
                && native.sync_monitors(&monitors)?
            {
                repaint = true;
                desktop = None;
            }
            if let Some(manager) = desktops {
                follow_foreground_desktop(manager, &mut desktop, &native.tabs);
            }
            native.tabs.iter().for_each(TabWindow::raise);
            next_settings = now + settings_interval(was_shown);
        }
        let view = model.view(
            now,
            TabInputs {
                session_active: session_owned,
                // A stop the user can reverse shows its own card, with Allow again.
                stop: if controller.user_may_rearm() {
                    StopStatus::ByUser
                } else {
                    StopStatus::parse(controller.status())
                },
                activity: signals.activity(),
                actions: signals.actions(),
                elevated: signals.elevated,
                reading,
            },
        );
        // A tab about to appear first moves to the desktop the user is looking at, and from then
        // on the shell is followed at the shown interval.
        if view.is_some() && !was_shown {
            next_settings = next_settings.min(now + SETTINGS_INTERVAL);
            if let Some(manager) = desktops {
                follow_foreground_desktop(manager, &mut desktop, &native.tabs);
            }
        }
        was_shown = view.is_some();
        presenter.update(&mut native.tabs, view, &settings, repaint, now)?;
        signals.show_esc_hint(presenter.shows_esc_hint());
        // The Stop button is offered with a tab that says an agent owns the PC, once it is fully
        // on screen, and never with any other message. Allow again stands beside the user's stop
        // once its work has drained, when a press can succeed.
        let offered = (
            presenter.stop_button_offered(),
            presenter.allow_again_offered() && controller.can_rearm(),
        );
        for tab in &mut native.tabs {
            tab.place_controls(offered, &presenter.painter, &settings.palette)?;
        }
        // The user's stop can stay for hours and changes only on a stop, session or Windows
        // message, so it waits for those and the settings check, not for the tab's timers.
        let timed = was_shown && view.is_none_or(|view| view.kind != TabKind::Stopped);
        let timeout = wait_timeout_ms(
            presenter.fading(),
            timed,
            next_settings.saturating_duration_since(now),
        );
        wait_for_input(timeout)
            .map_err(|error| windows_error("MsgWaitForMultipleObjectsEx", &error))?;
    }
    Ok(())
}

/// How often settings and the foreground desktop are re-read.
const fn settings_interval(shown: bool) -> Duration {
    if shown {
        SETTINGS_INTERVAL
    } else {
        IDLE_SETTINGS_INTERVAL
    }
}

/// How long the tab thread sleeps before it must look again. While a tab is fading, or shown and
/// about to change on a timer (`timed`: the waiting delay, the handback, the reading state), it
/// paces those timers. With nothing shown, or a tab with no timer, the thread sleeps until the
/// next settings check, and a session, stop, observation or Windows message wakes it earlier.
fn wait_timeout_ms(fading: bool, timed: bool, until_settings: Duration) -> u32 {
    if fading {
        FADE_FRAME_MS
    } else if timed {
        POLL_INTERVAL_MS
    } else {
        u32::try_from(until_settings.as_millis())
            .unwrap_or(u32::MAX)
            .max(1)
    }
}

/// What ended a [`wait_for_input`] call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WaitOutcome {
    /// Input, a posted message or a sent message (such as a hook callback) needs this thread.
    Input,
    /// The poll interval elapsed with nothing to dispatch.
    TimedOut,
}

/// Blocks until this thread has queue input or `timeout_ms` elapses. Low-level keyboard hook
/// calls are delivered to this thread as sent messages, so the wait returns when one is pending
/// and `drain_messages` answers it at once instead of after a sleep. `MWMO_INPUTAVAILABLE` also returns for messages that an earlier
/// peek already saw but did not remove, which a plain wait would sleep through. The timeout is
/// only for session, state and fade polling, so an idle thread wakes `1000 / timeout_ms` times
/// per second.
fn wait_for_input(timeout_ms: u32) -> windows::core::Result<WaitOutcome> {
    // SAFETY: No handles are passed; the call only waits on this thread's message queue.
    let result =
        unsafe { MsgWaitForMultipleObjectsEx(None, timeout_ms, QS_ALLINPUT, MWMO_INPUTAVAILABLE) };
    if result == WAIT_TIMEOUT {
        Ok(WaitOutcome::TimedOut)
    } else if result == WAIT_FAILED {
        Err(windows::core::Error::from_thread())
    } else {
        Ok(WaitOutcome::Input)
    }
}

/// Decides one key event: `true` swallows it. A physical Esc press stops the owned session and
/// is swallowed with its release only when `stops`, that is while the agent acts or the tab says
/// "Esc to stop" (see [`SessionSignals::escape_stops`]). While the agent waits, the press and its
/// release reach the application and nothing latches. Injected Esc and every other key always
/// pass through.
fn consume_escape(
    controller: &StopController,
    key: u32,
    injected: bool,
    (down, up): (bool, bool),
    stops: bool,
    state: &Cell<EscapeState>,
) -> bool {
    if key != u32::from(VK_ESCAPE.0) || injected {
        return false;
    }
    if down {
        if state.get() == EscapeState::Released {
            state.set(if stops && controller.stop_by_user() {
                EscapeState::Consumed
            } else {
                EscapeState::PassedThrough
            });
        }
        return state.get() == EscapeState::Consumed;
    }
    if up {
        return state.replace(EscapeState::Released) == EscapeState::Consumed;
    }
    false
}

unsafe extern "system" fn keyboard_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == 0 {
        // SAFETY: HC_ACTION for WH_KEYBOARD_LL supplies a valid KBDLLHOOKSTRUCT
        // for this callback only. Read key/flags without retaining keyboard data.
        let key = unsafe { &*(lparam.0 as *const KBDLLHOOKSTRUCT) };
        // Without the tab's signals the hook keeps the stricter rule: Esc stops.
        let stops = SIGNALS.with(|slot| {
            slot.borrow()
                .as_ref()
                .is_none_or(|signals| signals.escape_stops())
        });
        let handled = CONTROLLER.with(|slot| {
            slot.borrow().as_ref().is_some_and(|controller| {
                ESC_STATE.with(|state| {
                    consume_escape(
                        controller,
                        key.vkCode,
                        key.flags.contains(LLKHF_INJECTED),
                        (
                            wparam.0 == WM_KEYDOWN as usize || wparam.0 == WM_SYSKEYDOWN as usize,
                            wparam.0 == WM_KEYUP as usize || wparam.0 == WM_SYSKEYUP as usize,
                        ),
                        stops,
                        state,
                    )
                })
            })
        });
        if handled {
            return LRESULT(1);
        }
    }
    // SAFETY: Forward unchanged callback arguments for unhandled/injected keys.
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

unsafe extern "system" fn window_proc(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match message {
        WM_CLOSE => return LRESULT(0),
        // Colours, text size and displays are read on the UI loop; ask it to re-read them now.
        WM_SETTINGCHANGE | WM_SYSCOLORCHANGE | WM_THEMECHANGED | WM_DISPLAYCHANGE
        | WM_DPICHANGED => SETTINGS_CHANGED.with(|flag| flag.set(true)),
        WM_NCHITTEST => return LRESULT(isize::try_from(HTTRANSPARENT).unwrap_or(-1)),
        WM_MOUSEACTIVATE => return LRESULT(isize::try_from(MA_NOACTIVATE).unwrap_or(3)),
        _ => {}
    }
    // SAFETY: Forward unchanged Win32 callback arguments to the default procedure.
    unsafe { DefWindowProcW(window, message, wparam, lparam) }
}

#[cfg(test)]
mod tests {
    use super::super::indicator::{TabKind, TabView};
    use super::*;
    use controlfreak_core::EscHook;
    use windows::Win32::{
        System::Threading::GetCurrentThreadId,
        UI::WindowsAndMessaging::{
            GetWindowDisplayAffinity, GetWindowRect, PM_NOREMOVE, PostThreadMessageW, SendMessageW,
            WM_APP, WindowFromPoint,
        },
    };

    /// Tests that create the tab windows register their window class, which a process can hold
    /// only once at a time; the server never creates two.
    fn window_class_lock() -> std::sync::MutexGuard<'static, ()> {
        static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        LOCK.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    #[test]
    fn marks_and_words_reach_their_listeners_and_need_none() {
        let signals = SessionSignals::new(false);
        signals.mark(Mark::Press);
        signals.begin(Doing::Typing);
        assert_eq!(signals.doing(), Doing::Typing);
        let (sender, marks) = mpsc::channel();
        signals.draw_marks_with(move |mark| {
            let _ = sender.send(mark);
        });
        signals.mark(Mark::Unchanged);
        assert_eq!(marks.try_recv(), Ok(Mark::Unchanged));
        assert!(marks.try_recv().is_err(), "nothing is kept for later");
        signals.clear();
        assert_eq!(signals.activity(), Activity::Idle);
    }

    #[test]
    fn tab_is_centred_on_each_display_even_at_negative_origins() {
        for (left, right) in [(-1920, 0), (0, 2560), (-3840, -1920)] {
            let monitor = Monitor {
                left,
                top: -1080,
                right,
                bottom: 0,
                dpi: 144,
            };
            let origin = tab_origin(monitor, 600);
            assert_eq!(origin.x * 2 + 600, monitor.left + monitor.right);
            assert_eq!(origin.y, monitor.top, "the tab hangs from the top edge");
        }
    }

    #[test]
    fn session_signals_report_the_last_acknowledged_level() {
        let signals = SessionSignals::new(true);
        assert_eq!(signals.activity(), Activity::Idle);
        signals.set_acting(true);
        assert_eq!(signals.activity(), Activity::Working);
        signals.set_acting(false);
        assert_eq!(signals.activity(), Activity::Waiting);
        signals.clear();
        assert_eq!(signals.activity(), Activity::Idle);
        assert!(signals.elevated);
    }

    #[test]
    fn screen_readers_hear_starts_stops_and_warnings_but_not_every_action() {
        let view = |kind, expanded| TabView {
            kind,
            admin: false,
            expanded,
        };
        let working = view(TabKind::Working, true);
        let waiting = view(TabKind::Waiting, false);
        assert!(announces(None, working), "a session starting");
        assert!(!announces(Some(working), waiting), "working and waiting");
        assert!(!announces(Some(waiting), view(TabKind::Working, false)));
        assert!(
            !announces(Some(working), view(TabKind::Working, false)),
            "one row"
        );
        assert!(announces(Some(waiting), view(TabKind::Stopping, true)));
        assert!(!announces(
            Some(view(TabKind::Stopping, true)),
            view(TabKind::Stopping, true)
        ));
        assert!(announces(
            Some(view(TabKind::Stopping, true)),
            view(TabKind::InputHeld, true)
        ));
        assert!(!announces(
            Some(view(TabKind::InputHeld, true)),
            view(TabKind::InputHeld, false)
        ));
        let back = view(TabKind::HandedBack { after_stop: false }, false);
        assert!(
            !announces(Some(waiting), back),
            "a normal end is a quiet rename"
        );
        let stopped_back = view(TabKind::HandedBack { after_stop: true }, true);
        assert!(announces(Some(view(TabKind::Stopping, true)), stopped_back));
        assert!(
            !announces(Some(back), view(TabKind::Working, false)),
            "a one-shot run within a minute is not announced again"
        );
        assert!(
            announces(Some(back), working),
            "a new session after a handback"
        );
    }

    #[test]
    fn messages_change_in_place_and_safety_messages_show_at_once_at_full_strength() {
        let _windows = window_class_lock();
        super::super::ensure_dpi_awareness().unwrap();
        let mut native = NativeStop::create().unwrap();
        native
            .sync_monitors(&[enumerate_monitors().unwrap().remove(0)])
            .unwrap();
        let mut presenter = Presenter::new(Painter::new().unwrap());
        let settings = Settings {
            palette: Palette::STANDARD,
            text_scale: 1.0,
            animated: true,
        };
        let view = |kind, expanded| TabView {
            kind,
            admin: false,
            expanded,
        };
        let start = Instant::now();
        let mut update = |presenter: &mut Presenter, view, at| {
            presenter
                .update(&mut native.tabs, Some(view), &settings, false, at)
                .unwrap();
        };
        update(&mut presenter, view(TabKind::Working, true), start);
        assert!(presenter.fading(), "a new tab fades in");
        assert!(
            (presenter.alpha - FADE_IN_FROM).abs() < f32::EPSILON,
            "from the line's starting opacity, so they arrive together"
        );
        assert!(
            presenter.alert_pending,
            "and is announced only once fully shown"
        );

        let midway = start + TAB_FADE / 2;
        update(&mut presenter, view(TabKind::Working, false), midway);
        assert!(
            matches!(presenter.phase, Phase::FadingIn(_)),
            "one row replaces two lines in place, without a dip"
        );

        update(&mut presenter, view(TabKind::Stopping, true), midway);
        assert!(!presenter.fading(), "stopping cancels the fade");
        assert!(
            (presenter.alpha - 1.0).abs() < f32::EPSILON,
            "at full strength"
        );
        assert!(
            !presenter.alert_pending,
            "announced as soon as it is fully shown"
        );
        assert!(native.tabs[0].name.starts_with("Stopping desktop control"));
        assert!(urgent(view(TabKind::InputHeld, false)));
        assert!(!urgent(view(TabKind::Waiting, false)));
    }

    #[test]
    fn a_new_session_fades_in_fully_and_is_announced_exactly_once() {
        let _windows = window_class_lock();
        super::super::ensure_dpi_awareness().unwrap();
        let mut native = NativeStop::create().unwrap();
        native
            .sync_monitors(&[enumerate_monitors().unwrap().remove(0)])
            .unwrap();
        let mut presenter = Presenter::new(Painter::new().unwrap());
        let settings = Settings {
            palette: Palette::STANDARD,
            text_scale: 1.0,
            animated: true,
        };
        let view = |kind, expanded| TabView {
            kind,
            admin: false,
            expanded,
        };
        let start = Instant::now();
        let mut update = |presenter: &mut Presenter, view, millis| {
            presenter
                .update(
                    &mut native.tabs,
                    Some(view),
                    &settings,
                    false,
                    start + Duration::from_millis(millis),
                )
                .unwrap();
        };
        let introduced = view(TabKind::Working, true);
        update(&mut presenter, introduced, 0);
        update(&mut presenter, introduced, 75);
        assert!(presenter.fading());
        assert_eq!(presenter.alerts, 0, "not announced while fading in");
        update(&mut presenter, introduced, 150);
        assert!(!presenter.fading(), "the fade ends on time");
        assert!((presenter.alpha - 1.0).abs() < f32::EPSILON);
        assert_eq!(presenter.alerts, 1, "announced once fully shown");
        update(&mut presenter, view(TabKind::Working, false), 3_000);
        update(&mut presenter, view(TabKind::Waiting, false), 4_000);
        update(&mut presenter, view(TabKind::Working, false), 4_100);
        assert_eq!(
            presenter.alerts, 1,
            "settling into one row and working or waiting only rename the window"
        );
        assert!(presenter.alpha >= 1.0, "and never fade the tab");
    }

    #[test]
    fn short_actions_and_session_changes_wake_the_tab_thread() {
        let signals = SessionSignals::new(false);
        // SAFETY: Takes no arguments and returns this thread's ID.
        signals
            .ui_thread
            .store(unsafe { GetCurrentThreadId() }, Ordering::Release);
        let mut message = MSG::default();
        // SAFETY: `message` is writable and this test thread owns its queue.
        while unsafe { PeekMessageW(&raw mut message, None, 0, 0, PM_REMOVE) }.as_bool() {}
        signals.set_acting(true);
        signals.set_acting(false);
        assert_eq!(
            signals.actions(),
            1,
            "the action is counted even though it ended"
        );
        assert_eq!(signals.activity(), Activity::Waiting);
        let started = Instant::now();
        assert_eq!(wait_for_input(5_000).unwrap(), WaitOutcome::Input);
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "woken, not polled"
        );
        // SAFETY: Remove the wake-up messages so the queue is left empty.
        while unsafe { PeekMessageW(&raw mut message, None, 0, 0, PM_REMOVE) }.as_bool() {}
        signals.ui_thread.store(0, Ordering::SeqCst);
    }

    #[test]
    fn fades_finish_at_once_when_animations_are_off() {
        let started = Instant::now();
        let fade = Fade {
            started,
            from: 0.0,
            to: 1.0,
            duration: TAB_FADE,
        };
        assert!((fade.alpha(started, false) - 1.0).abs() < f32::EPSILON);
        assert!(fade.done(started, false));
        assert!(fade.alpha(started, true) < 0.01);
        assert!(!fade.done(started, true));
        assert!((fade.alpha(started + TAB_FADE, true) - 1.0).abs() < f32::EPSILON);
        assert_eq!(alpha_byte(2.0), 255);
        assert_eq!(alpha_byte(-1.0), 0);
    }

    #[test]
    fn input_wait_blocks_for_the_interval_then_wakes_for_pending_messages() {
        // Create this thread's queue and make sure nothing is pending.
        let mut message = MSG::default();
        // SAFETY: `message` is writable and this test thread owns its queue.
        while unsafe { PeekMessageW(&raw mut message, None, 0, 0, PM_REMOVE) }.as_bool() {}

        let started = std::time::Instant::now();
        assert_eq!(wait_for_input(60).unwrap(), WaitOutcome::TimedOut);
        assert!(started.elapsed() >= std::time::Duration::from_millis(40));

        // SAFETY: Posting a plain-value message to this thread's own queue.
        unsafe { PostThreadMessageW(GetCurrentThreadId(), WM_APP, WPARAM(0), LPARAM(0)) }.unwrap();
        // A peek without removal marks the message as seen. A plain wait would sleep through
        // it; MWMO_INPUTAVAILABLE must still return at once.
        // SAFETY: Same writable message and owned queue; PM_NOREMOVE leaves it queued.
        assert!(unsafe { PeekMessageW(&raw mut message, None, 0, 0, PM_NOREMOVE) }.as_bool());
        let started = std::time::Instant::now();
        assert_eq!(wait_for_input(5_000).unwrap(), WaitOutcome::Input);
        assert!(started.elapsed() < std::time::Duration::from_secs(1));
        // SAFETY: Remove the test message so the queue is left empty.
        while unsafe { PeekMessageW(&raw mut message, None, 0, 0, PM_REMOVE) }.as_bool() {}
    }

    #[test]
    fn point_targeting_skips_the_disabled_session_tab() {
        let _windows = window_class_lock();
        super::super::ensure_dpi_awareness().unwrap();
        let mut native = NativeStop::create().unwrap();
        let monitor = enumerate_monitors().unwrap().remove(0);
        native.sync_monitors(&[monitor]).unwrap();
        let painter = Painter::new().unwrap();
        let tab = &mut native.tabs[0];
        tab.paint(
            &painter,
            TabView {
                kind: TabKind::Working,
                admin: false,
                expanded: true,
            },
            &Settings {
                palette: Palette::STANDARD,
                text_scale: 1.0,
                animated: false,
            },
        )
        .unwrap();
        tab.present(255).unwrap();
        let mut rect = windows::Win32::Foundation::RECT::default();
        // SAFETY: `rect` is writable for the synchronous call and the window is live.
        unsafe { GetWindowRect(tab.hwnd, &raw mut rect) }.unwrap();
        assert_eq!(
            rect.top, monitor.top,
            "the tab starts at the display's top edge"
        );
        let mut affinity = 0_u32;
        // SAFETY: `affinity` is writable for the synchronous call and the window is live.
        unsafe { GetWindowDisplayAffinity(tab.hwnd, &raw mut affinity) }.unwrap();
        assert_eq!(
            affinity, WDA_EXCLUDEFROMCAPTURE.0,
            "screenshots never show the tab"
        );
        for point in [
            POINT {
                x: i32::midpoint(rect.left, rect.right),
                y: rect.top + 1,
            },
            POINT {
                x: i32::midpoint(rect.left, rect.right),
                y: i32::midpoint(rect.top, rect.bottom),
            },
        ] {
            // SAFETY: `point` is a plain value and the returned HWND is only compared.
            let target = unsafe { WindowFromPoint(point) };
            assert_ne!(target, tab.hwnd);
            // SAFETY: Same value-only hit test; the tab must also answer as transparent.
            let hit = unsafe {
                SendMessageW(
                    tab.hwnd,
                    WM_NCHITTEST,
                    Some(WPARAM(0)),
                    Some(LPARAM(
                        (isize::try_from(point.y).unwrap() << 16)
                            | isize::try_from(point.x).unwrap(),
                    )),
                )
            };
            assert_eq!(hit.0, isize::try_from(HTTRANSPARENT).unwrap());
        }
        // SAFETY: Same live window; MA_NOACTIVATE keeps a physical click from focusing the tab.
        let activate =
            unsafe { SendMessageW(tab.hwnd, WM_MOUSEACTIVATE, Some(WPARAM(0)), Some(LPARAM(0))) };
        assert_eq!(activate.0, isize::try_from(MA_NOACTIVATE).unwrap());
    }

    const DOWN: (bool, bool) = (true, false);
    const UP: (bool, bool) = (false, true);

    #[test]
    fn only_physical_escape_in_an_owned_session_stops_and_consumes_key_pair() {
        let stop = StopController::default();
        let consumed = Cell::new(EscapeState::Released);
        let esc = u32::from(VK_ESCAPE.0);
        assert!(!consume_escape(&stop, esc, false, DOWN, true, &consumed));
        stop.set_session_active(true);
        // Repeats from a press before ownership, and its release, pass through.
        assert!(!consume_escape(&stop, esc, false, DOWN, true, &consumed));
        assert!(!consume_escape(&stop, esc, false, UP, true, &consumed));
        assert!(!consume_escape(&stop, esc, true, DOWN, true, &consumed));
        assert!(!consume_escape(&stop, 65, false, DOWN, true, &consumed));
        assert!(!stop.is_stopped());
        assert!(consume_escape(&stop, esc, false, DOWN, true, &consumed));
        assert!(stop.user_stopped());
        stop.set_session_active(false);
        assert!(consume_escape(&stop, esc, false, DOWN, true, &consumed));
        assert!(consume_escape(&stop, esc, false, UP, true, &consumed));
        assert!(!consume_escape(&stop, esc, false, UP, true, &consumed));
    }

    #[test]
    fn escape_reaches_the_application_while_the_agent_waits_and_stops_while_it_acts() {
        let stop = StopController::default();
        stop.set_session_active(true);
        let state = Cell::new(EscapeState::Released);
        let esc = u32::from(VK_ESCAPE.0);
        let signals = SessionSignals::new(false);
        // Waiting: the press and its release pass through, and nothing latches.
        signals.set_acting(false);
        assert!(!signals.escape_stops(), "the tab says waiting");
        let waiting = signals.escape_stops();
        assert!(!consume_escape(&stop, esc, false, DOWN, waiting, &state));
        assert!(
            !consume_escape(&stop, esc, false, DOWN, waiting, &state),
            "repeat"
        );
        assert!(!consume_escape(&stop, esc, false, UP, waiting, &state));
        assert!(!stop.is_stopped(), "Esc while waiting is not a stop");

        // A press that began while waiting stays the application's, even if an action starts
        // before it is released.
        assert!(!consume_escape(&stop, esc, false, DOWN, false, &state));
        assert!(!consume_escape(&stop, esc, false, DOWN, true, &state));
        assert!(!consume_escape(&stop, esc, false, UP, true, &state));
        assert!(!stop.is_stopped());

        // Acting: consumed with its release, and latched as the user's stop.
        signals.set_acting(true);
        let acting = signals.escape_stops();
        assert!(acting);
        assert!(consume_escape(&stop, esc, false, DOWN, acting, &state));
        assert!(stop.user_stopped());
        assert!(consume_escape(&stop, esc, false, UP, acting, &state));
    }

    #[test]
    fn esc_stops_while_an_action_runs_and_while_the_tab_says_so() {
        let signals = SessionSignals::new(false);
        assert!(!signals.escape_stops(), "no level acknowledged yet");
        signals.set_acting(true);
        assert!(
            signals.escape_stops(),
            "an action counts before the tab repaints"
        );
        signals.show_esc_hint(true);
        signals.set_acting(false);
        assert!(
            signals.escape_stops(),
            "the tab still says working, and Esc to stop"
        );
        signals.show_esc_hint(false);
        assert!(!signals.escape_stops(), "the tab now says waiting");
        // A stale "waiting" repaint that clears the hint while the next action starts still
        // leaves that action visible to the hook.
        signals.show_esc_hint(true);
        signals.set_acting(true);
        signals.show_esc_hint(false);
        assert!(signals.escape_stops());
        signals.clear();
        assert!(!signals.escape_stops());
    }

    #[test]
    fn the_tab_reports_the_esc_hint_only_for_a_working_tab_with_a_confirmed_hook() {
        let mut presenter = Presenter::new(Painter::new().unwrap());
        let settings = Settings {
            palette: Palette::STANDARD,
            text_scale: 1.0,
            animated: false,
        };
        let show = |presenter: &mut Presenter, kind: Option<TabKind>| {
            let view = kind.map(|kind| TabView {
                kind,
                admin: false,
                expanded: false,
            });
            presenter
                .update(&mut [], view, &settings, false, Instant::now())
                .unwrap();
            presenter.shows_esc_hint()
        };
        assert!(!show(&mut presenter, None));
        assert!(show(&mut presenter, Some(TabKind::Working)));
        assert!(!show(&mut presenter, Some(TabKind::Waiting)));
        assert!(!show(&mut presenter, Some(TabKind::Stopping)));
        assert!(!show(&mut presenter, Some(TabKind::Stopped)));
        presenter.painter.set_esc_hint(false);
        assert!(
            !show(&mut presenter, Some(TabKind::Working)),
            "no hook, no hint"
        );
    }

    #[derive(Clone, Default)]
    struct HookCounts {
        attempts: Arc<AtomicU32>,
        installs: Arc<AtomicU32>,
        removals: Arc<AtomicU32>,
        fail: Arc<AtomicBool>,
    }

    struct FakeHook(HookCounts);

    impl KeyboardHook for FakeHook {
        fn install(&mut self) -> io::Result<()> {
            self.0.attempts.fetch_add(1, Ordering::SeqCst);
            if self.0.fail.load(Ordering::SeqCst) {
                return Err(io::Error::other("hook refused"));
            }
            self.0.installs.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }

        fn uninstall(&mut self) {
            self.0.removals.fetch_add(1, Ordering::SeqCst);
        }
    }

    fn eventually(what: &str, condition: impl Fn() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !condition() {
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn a_shutdown_whose_wake_up_the_drain_consumed_still_ends_the_monitor() {
        let controller = StopController::default();
        let exiting = AtomicBool::new(false);
        let waits = Cell::new(0_u32);
        // The shutdown arrives while the queue is drained, which swallows its only wake-up.
        escape_loop_with(
            &controller,
            Box::new(FakeHook(HookCounts::default())),
            &exiting,
            || exiting.store(true, Ordering::SeqCst),
            || {
                waits.set(waits.get() + 1);
                Ok(())
            },
        );
        assert_eq!(
            waits.get(),
            0,
            "the loop must not sleep after the flag was set"
        );
    }

    #[test]
    fn the_keyboard_hook_exists_only_while_a_session_is_owned() {
        let controller = StopController::default();
        let counts = HookCounts::default();
        let monitor = EscapeMonitor::start(&controller, Arc::new(SessionSignals::new(false)), {
            let counts = counts.clone();
            move || Box::new(FakeHook(counts))
        })
        .unwrap();
        // No session: nothing is hooked, however long the server has been running.
        thread::sleep(Duration::from_millis(150));
        assert_eq!(counts.attempts.load(Ordering::SeqCst), 0);
        assert!(!controller.esc_stop_available());

        controller.set_session_active(true);
        eventually("the hook to be installed", || {
            controller.esc_stop_available()
        });
        assert_eq!(counts.installs.load(Ordering::SeqCst), 1);

        controller.set_session_active(false);
        // The monitor announces that Esc is unavailable before it removes the hook, so wait for
        // the removal itself.
        eventually("the hook to be removed", || {
            counts.removals.load(Ordering::SeqCst) == 1
        });
        assert!(!controller.esc_stop_available());

        controller.set_session_active(true);
        eventually("the hook to be installed again", || {
            controller.esc_stop_available()
        });
        assert_eq!(counts.installs.load(Ordering::SeqCst), 2);
        // Shutting down with a session still owned removes the hook too.
        drop(monitor);
        assert_eq!(counts.removals.load(Ordering::SeqCst), 2);
        assert!(!controller.esc_stop_available());
    }

    #[test]
    fn a_hook_that_cannot_be_installed_is_reported_once_and_retried_next_session() {
        let controller = StopController::default();
        let counts = HookCounts::default();
        counts.fail.store(true, Ordering::SeqCst);
        let monitor = EscapeMonitor::start(&controller, Arc::new(SessionSignals::new(false)), {
            let counts = counts.clone();
            move || Box::new(FakeHook(counts))
        })
        .unwrap();
        controller.set_session_active(true);
        eventually("the first attempt", || {
            counts.attempts.load(Ordering::SeqCst) == 1
        });
        // Other changes during the session do not retry in a loop.
        controller.note_observation();
        controller.note_observation();
        thread::sleep(Duration::from_millis(150));
        assert_eq!(counts.attempts.load(Ordering::SeqCst), 1);
        assert!(
            !controller.esc_stop_available(),
            "the tab is told Esc is not available"
        );

        controller.set_session_active(false);
        counts.fail.store(false, Ordering::SeqCst);
        // Give the monitor time to see the session end before the next one begins.
        thread::sleep(Duration::from_millis(150));
        controller.set_session_active(true);
        eventually("the retry", || controller.esc_stop_available());
        assert_eq!(counts.installs.load(Ordering::SeqCst), 1);
        drop(monitor);
    }

    #[test]
    fn admission_can_wait_for_the_monitor_to_confirm_the_hook() {
        let controller = StopController::default();
        let counts = HookCounts::default();
        let monitor = EscapeMonitor::start(&controller, Arc::new(SessionSignals::new(false)), {
            let counts = counts.clone();
            move || Box::new(FakeHook(counts))
        })
        .unwrap();
        controller.set_session_active(true);
        let wait = Duration::from_secs(5);
        assert_eq!(controller.wait_for_esc_hook(wait), EscHook::Installed);
        assert_eq!(counts.installs.load(Ordering::SeqCst), 1);

        // A refused install is a verdict for the session, not a timeout.
        controller.set_session_active(false);
        eventually("the hook to be removed", || {
            !controller.esc_stop_available()
        });
        counts.fail.store(true, Ordering::SeqCst);
        controller.set_session_active(true);
        assert_eq!(
            controller.wait_for_esc_hook(wait),
            EscHook::Failed("hook refused".into())
        );
        drop(monitor);
        assert_eq!(
            controller.wait_for_esc_hook(wait),
            EscHook::NotMonitored,
            "a stopped monitor leaves nothing to wait for"
        );
    }

    #[test]
    fn the_hook_decision_covers_every_state() {
        use HookAction::{Install, Uninstall, Wait};
        for (owned, installed, failed, expected) in [
            (true, false, false, Install),
            (true, true, false, Wait),
            (true, false, true, Wait),
            (false, true, false, Uninstall),
            (false, false, true, Wait),
            (false, false, false, Wait),
        ] {
            assert_eq!(
                hook_action(owned, installed, failed),
                expected,
                "owned {owned}, installed {installed}, failed {failed}"
            );
        }
    }

    #[test]
    fn an_idle_tab_thread_sleeps_until_its_safety_check_not_in_short_polls() {
        let long = Duration::from_secs(2);
        assert_eq!(wait_timeout_ms(false, false, long), 2_000);
        assert_eq!(wait_timeout_ms(false, false, Duration::ZERO), 1);
        assert_eq!(wait_timeout_ms(false, true, long), POLL_INTERVAL_MS);
        assert_eq!(wait_timeout_ms(true, false, long), FADE_FRAME_MS);
        assert_eq!(settings_interval(false), IDLE_SETTINGS_INTERVAL);
        assert_eq!(settings_interval(true), SETTINGS_INTERVAL);
    }

    #[test]
    fn the_stop_button_fits_the_display_and_text_size_and_stays_on_the_display() {
        let painter = Painter::new().unwrap();
        let control = |dpi, scale| {
            let monitor = Monitor::synthetic(3840, 2064, dpi);
            let view = TabView {
                kind: TabKind::Waiting,
                admin: false,
                expanded: false,
            };
            let tab = painter.paint(view, &Palette::STANDARD, monitor, scale);
            tab.unwrap().control.unwrap().look
        };
        let at_100 = control(96, 1.0);
        assert_eq!(at_100.height, 32);
        assert!(at_100.width >= 48, "wide enough to hit: {}", at_100.width);
        for grown in [control(192, 1.0), control(96, 2.0)] {
            assert_eq!(grown.height, 64);
            assert!(grown.width > at_100.width * 3 / 2);
        }
        assert_eq!(control(96, 9.0), control(96, 2.25));

        let monitor = Monitor {
            left: -1920,
            top: -300,
            right: 0,
            bottom: 780,
            dpi: 96,
        };
        let tab = |x| POINT { x, y: monitor.top };
        let origin = control_origin(monitor, tab(-1260), (400, 2), at_100).unwrap();
        assert_eq!((origin.x, origin.y), (-860, monitor.top + 2), "in the tab");
        let edge = control_origin(monitor, tab(-40), (400, 2), at_100).unwrap();
        assert_eq!(
            edge.x,
            monitor.right - at_100.width,
            "never off the display"
        );
        let short = Monitor {
            bottom: monitor.top + 20,
            ..monitor
        };
        assert!(control_origin(short, tab(-1260), (400, 2), at_100).is_none());
    }

    #[test]
    fn only_a_person_can_press_the_stop_button() {
        use windows::Win32::UI::Input::{IMO_INJECTED, IMO_SYSTEM, IMO_UNAVAILABLE};
        let from = |origin| {
            input_is_from_a_person(Ok(INPUT_MESSAGE_SOURCE {
                originId: origin,
                ..Default::default()
            }))
        };
        assert!(from(IMO_HARDWARE), "mouse, touch and pen hardware");
        assert!(
            !from(IMO_SYSTEM),
            "nothing that presses the button reports the system"
        );
        assert!(
            !from(IMO_UNAVAILABLE),
            "a posted message from another process reports no origin"
        );
        assert!(!from(IMO_INJECTED), "SendInput and injected touch");
        assert!(
            !input_is_from_a_person(Err(windows::core::Error::from_hresult(
                windows::core::HRESULT(-1)
            ))),
            "an unreadable origin is refused"
        );
        for message in [WM_LBUTTONDOWN, WM_LBUTTONUP, WM_KEYDOWN, WM_CHAR] {
            assert!(is_person_only_message(message));
        }
        assert!(!is_person_only_message(BM_CLICK));
        assert!(!is_person_only_message(WM_MOUSEACTIVATE));
    }

    #[test]
    fn the_stop_button_is_offered_only_with_a_steady_session_tab() {
        let mut presenter = Presenter::new(Painter::new().unwrap());
        let settings = Settings {
            palette: Palette::STANDARD,
            text_scale: 1.0,
            animated: false,
        };
        let view = |kind| TabView {
            kind,
            admin: false,
            expanded: false,
        };
        let show = |presenter: &mut Presenter, kind| {
            presenter
                .update(&mut [], Some(view(kind)), &settings, false, Instant::now())
                .unwrap();
            presenter.stop_button_offered()
        };
        assert!(!presenter.stop_button_offered(), "nothing shown");
        assert!(show(&mut presenter, TabKind::Working));
        assert!(!presenter.allow_again_offered());
        assert!(show(&mut presenter, TabKind::Waiting));
        assert!(!show(&mut presenter, TabKind::Stopping));
        assert!(!show(&mut presenter, TabKind::InputHeld));
        assert!(!show(
            &mut presenter,
            TabKind::HandedBack { after_stop: false }
        ));
        assert!(
            !show(&mut presenter, TabKind::Stopped),
            "the user already stopped"
        );
        assert!(presenter.allow_again_offered(), "Allow again goes there");
        assert!(
            !show(&mut presenter, TabKind::Reading),
            "reading the screen owns nothing to stop"
        );
        presenter
            .update(&mut [], None, &settings, false, Instant::now())
            .unwrap();
        assert!(!presenter.stop_button_offered());
    }

    #[test]
    fn the_esc_hint_is_painted_only_while_the_hook_is_confirmed() {
        let painter = Painter::new().unwrap();
        let view = TabView {
            kind: TabKind::Working,
            admin: false,
            expanded: true,
        };
        let paint = |painter: &Painter| {
            painter
                .paint(
                    view,
                    &Palette::STANDARD,
                    Monitor::synthetic(1920, 1032, 96),
                    1.0,
                )
                .unwrap()
        };
        assert!(
            paint(&painter).spoken.contains("Esc to stop"),
            "offered by default"
        );
        assert!(painter.set_esc_hint(false), "a change is reported");
        assert!(!painter.set_esc_hint(false), "no change, no repaint");
        let without = paint(&painter);
        assert!(!without.spoken.contains("Esc"), "{}", without.spoken);
        assert_eq!(without.control.unwrap().look.label, "stop");
        assert!(painter.set_esc_hint(true));
        assert!(paint(&painter).spoken.contains("Esc to stop"));
    }

    #[test]
    fn the_stop_button_is_a_real_enabled_button_that_stops_only_an_owned_session() {
        use windows::Win32::UI::{
            Input::KeyboardAndMouse::IsWindowEnabled,
            WindowsAndMessaging::{GWL_EXSTYLE, GetParent, GetWindowLongPtrW},
        };
        let _windows = window_class_lock();
        super::super::ensure_dpi_awareness().unwrap();
        let mut native = NativeStop::create().unwrap();
        let monitor = enumerate_monitors().unwrap().remove(0);
        native.sync_monitors(&[monitor]).unwrap();
        let tab = &native.tabs[0];
        let button = tab.button.hwnd;

        // Enabled and not transparent, unlike the tab, so hit-testing resolves to this process.
        // SAFETY: Both windows are live and owned by this thread.
        unsafe {
            assert!(IsWindowEnabled(button).as_bool());
            assert!(!IsWindowEnabled(tab.hwnd).as_bool());
            let style = u32::try_from(GetWindowLongPtrW(button, GWL_EXSTYLE)).unwrap();
            assert_eq!(style & WS_EX_TRANSPARENT.0, 0);
            assert_ne!(style & WS_EX_NOACTIVATE.0, 0, "never takes focus");
            assert_eq!(GetParent(button).unwrap(), tab.hwnd, "owned by its tab");
        }
        let mut affinity = 0_u32;
        // SAFETY: `affinity` is writable for the synchronous call and the window is live.
        unsafe { GetWindowDisplayAffinity(button, &raw mut affinity) }.unwrap();
        assert_eq!(affinity, WDA_EXCLUDEFROMCAPTURE.0, "never in screenshots");

        // UI Automation's Invoke pattern clicks with BM_CLICK.
        let controller = StopController::default();
        CONTROLLER.with(|slot| *slot.borrow_mut() = Some(controller.clone()));
        // SAFETY: Same live window; BM_CLICK carries no pointers.
        unsafe { SendMessageW(button, BM_CLICK, Some(WPARAM(0)), Some(LPARAM(0))) };
        assert!(!controller.is_stopped(), "no session, nothing to stop");
        controller.set_session_active(true);
        // SAFETY: Same live window; BM_CLICK carries no pointers.
        unsafe { SendMessageW(button, BM_CLICK, Some(WPARAM(0)), Some(LPARAM(0))) };
        assert!(controller.user_stopped(), "invoked, so stopped by the user");

        // A press sent as a message has no hardware origin, so the button drops it: only a
        // person's mouse, finger or pen gets as far as `pointer_message`.
        let again = StopController::default();
        again.set_session_active(true);
        CONTROLLER.with(|slot| *slot.borrow_mut() = Some(again.clone()));
        for message in [WM_LBUTTONDOWN, WM_LBUTTONUP] {
            // SAFETY: Same live window; the message carries a point, no pointers.
            unsafe { SendMessageW(button, message, Some(WPARAM(1)), Some(LPARAM(0))) };
        }
        assert!(!again.is_stopped(), "a sent click is not a person's click");
        CONTROLLER.with(|slot| *slot.borrow_mut() = None);
    }

    /// The face a Stop button currently shows, or `None` before it has been painted.
    fn look_of(button: HWND) -> Option<ButtonState> {
        BUTTON_LOOKS.with(|looks| {
            looks
                .borrow()
                .get(&button_key(button))
                .map(ButtonLook::state)
        })
    }

    /// How a control looks on `monitor`, with the size the tab gives it.
    fn control_look(monitor: Monitor, label: &'static str) -> ControlLook {
        let dpi = i32::try_from(monitor.dpi).unwrap();
        ControlLook {
            label,
            admin: false,
            dpi: monitor.dpi,
            text_scale: 1.0,
            width: 120 * dpi / 96,
            height: 32 * dpi / 96,
        }
    }

    /// Paints the first display's Stop button and shows it near the top of the display.
    fn show_stop_button(native: &mut NativeStop) -> (HWND, ControlLook, POINT) {
        let painter = Painter::new().unwrap();
        let monitor = enumerate_monitors().unwrap().remove(0);
        native.sync_monitors(&[monitor]).unwrap();
        let button = &mut native.tabs[0].button;
        let look = control_look(monitor, "esc to stop");
        let fit = |button: &mut TabButton| button.fit(&painter, &Palette::STANDARD, look).unwrap();
        assert_eq!(look_of(button.hwnd), None, "not painted until offered");
        assert!(fit(button));
        assert!(!fit(button), "painted once per label, size and palette");
        let origin = POINT {
            x: monitor.left + (monitor.width() - look.width) / 2,
            y: monitor.top + 40,
        };
        button
            .place((origin.x, origin.y, look.width, look.height), true)
            .unwrap();
        (button.hwnd, look, origin)
    }

    #[test]
    fn the_stop_button_is_the_system_button_wearing_the_tabs_look() {
        use windows::Win32::UI::WindowsAndMessaging::{GWL_EXSTYLE, GWL_STYLE, GetWindowLongPtrW};
        let _windows = window_class_lock();
        super::super::ensure_dpi_awareness().unwrap();
        let mut native = NativeStop::create().unwrap();
        let (button, metrics, origin) = show_stop_button(&mut native);

        // Still the system button class; its picture is a layered face of ours.
        // SAFETY: The window is live and owned by this thread.
        let (style, ex_style) = unsafe {
            (
                u32::try_from(GetWindowLongPtrW(button, GWL_STYLE) & 0xffff_ffff).unwrap(),
                u32::try_from(GetWindowLongPtrW(button, GWL_EXSTYLE)).unwrap(),
            )
        };
        assert_eq!(style & 0xf, BS_OWNERDRAW.cast_unsigned());
        assert_ne!(ex_style & WS_EX_LAYERED.0, 0);
        assert_eq!(look_of(button), Some(ButtonState::Rest));

        let mut rect = RECT::default();
        // SAFETY: `rect` is writable for the synchronous call and the window is live.
        unsafe { GetWindowRect(button, &raw mut rect) }.unwrap();
        assert_eq!(
            (rect.left, rect.top, rect.right, rect.bottom),
            (
                origin.x,
                origin.y,
                origin.x + metrics.width,
                origin.y + metrics.height
            ),
            "the window is exactly the painted face"
        );

        assert!(pointer_message(button, WM_MOUSEMOVE, LPARAM(0), invoke_stop).is_none());
        native.tabs[0].button.hide();
        assert_eq!(
            look_of(button),
            Some(ButtonState::Rest),
            "a hidden button comes back at rest"
        );
        drop(native);
        assert_eq!(look_of(button), None, "the faces go with the button");
    }

    #[test]
    fn a_press_on_the_stop_button_stops_when_it_is_released_on_the_button() {
        let _windows = window_class_lock();
        super::super::ensure_dpi_awareness().unwrap();
        let mut native = NativeStop::create().unwrap();
        let (button, metrics, _) = show_stop_button(&mut native);
        let controller = StopController::default();
        controller.set_session_active(true);
        CONTROLLER.with(|slot| *slot.borrow_mut() = Some(controller.clone()));

        // What a person's pointer does, from the point where the hardware check has passed.
        let at = |x: i32, y: i32| {
            LPARAM((isize::try_from(y).unwrap() << 16) | isize::try_from(x).unwrap())
        };
        let (on, off) = (at(4, 4), at(metrics.width + 40, 4));
        let mouse = |message, point| pointer_message(button, message, point, invoke_stop);
        // SAFETY: Reads this thread's capture; no pointers.
        let captured = || unsafe { GetCapture() } == button;

        mouse(WM_MOUSEMOVE, on);
        assert_eq!(
            look_of(button),
            Some(ButtonState::Hot),
            "lit under the pointer"
        );
        mouse(WM_MOUSELEAVE, on);
        assert_eq!(look_of(button), Some(ButtonState::Rest));

        // A press that slides off the button and is released there is not a click.
        assert!(
            mouse(WM_LBUTTONDOWN, on).is_some(),
            "the class never sees it"
        );
        assert_eq!(look_of(button), Some(ButtonState::Pressed));
        assert!(captured(), "the release comes here wherever the pointer is");
        mouse(WM_MOUSEMOVE, off);
        assert_eq!(
            look_of(button),
            Some(ButtonState::Rest),
            "not pressed off it"
        );
        mouse(WM_MOUSEMOVE, on);
        assert_eq!(
            look_of(button),
            Some(ButtonState::Pressed),
            "pressed when back"
        );
        mouse(WM_MOUSEMOVE, off);
        mouse(WM_LBUTTONUP, off);
        assert!(!captured());
        assert!(!controller.is_stopped(), "released off the button");

        // A release without a press on the button is not a click either.
        mouse(WM_LBUTTONUP, on);
        assert!(!controller.is_stopped());

        // Losing the capture ends a press without a click.
        mouse(WM_MOUSEMOVE, on);
        mouse(WM_LBUTTONDOWN, on);
        // SAFETY: Releases the capture the press above took on this thread.
        let _ = unsafe { ReleaseCapture() };
        assert_eq!(
            look_of(button),
            Some(ButtonState::Hot),
            "the lost press is let go"
        );
        mouse(WM_LBUTTONUP, on);
        assert!(!controller.is_stopped());

        // Pressed and released on the button: the user's stop, at the first click.
        mouse(WM_LBUTTONDOWN, on);
        mouse(WM_LBUTTONUP, on);
        assert!(controller.user_stopped(), "a click stops the session");
        assert!(!captured());
        assert_eq!(
            look_of(button),
            Some(ButtonState::Hot),
            "still under the pointer"
        );
        CONTROLLER.with(|slot| *slot.borrow_mut() = None);
    }

    #[test]
    fn the_stop_button_takes_clicks_where_the_tab_lets_them_through() {
        use windows::Win32::UI::WindowsAndMessaging::HTCLIENT;
        let _windows = window_class_lock();
        super::super::ensure_dpi_awareness().unwrap();
        let mut native = NativeStop::create().unwrap();
        let monitor = enumerate_monitors().unwrap().remove(0);
        native.sync_monitors(&[monitor]).unwrap();
        let tab = &native.tabs[0];
        // A point inside the (still tiny, hidden) button window, in screen coordinates.
        let mut rect = windows::Win32::Foundation::RECT::default();
        // SAFETY: `rect` is writable for the synchronous call and the window is live.
        unsafe { GetWindowRect(tab.button.hwnd, &raw mut rect) }.unwrap();
        let centre = LPARAM(
            (isize::try_from(rect.top).unwrap() << 16)
                | (isize::try_from(rect.left).unwrap() & 0xffff),
        );
        let hit_test = |window| {
            // SAFETY: Value-only hit test sent to a live window of this thread.
            unsafe { SendMessageW(window, WM_NCHITTEST, Some(WPARAM(0)), Some(centre)) }.0
        };
        assert_eq!(
            hit_test(tab.hwnd),
            isize::try_from(HTTRANSPARENT).unwrap(),
            "the tab is click-through"
        );
        assert_eq!(
            hit_test(tab.button.hwnd),
            isize::try_from(HTCLIENT).unwrap(),
            "the button is not: a click on it belongs to this process, which the target \
             checks refuse"
        );
    }

    /// A latch closed by the user's own stop that has drained, so a re-arm would succeed.
    fn drained_user_stop() -> StopController {
        let stop = StopController::default();
        stop.set_session_active(true);
        assert!(stop.stop_by_user());
        stop.set_session_active(false);
        assert!(stop.can_rearm());
        stop
    }

    #[test]
    fn the_allow_again_control_is_its_own_window_class_owned_by_the_tab() {
        use windows::Win32::UI::{
            Input::KeyboardAndMouse::IsWindowEnabled,
            WindowsAndMessaging::{
                GWL_EXSTYLE, GetClassNameW, GetParent, GetWindowLongPtrW, GetWindowTextW, HTCLIENT,
            },
        };
        let _windows = window_class_lock();
        super::super::ensure_dpi_awareness().unwrap();
        let mut native = NativeStop::create().unwrap();
        let monitor = enumerate_monitors().unwrap().remove(0);
        native.sync_monitors(&[monitor]).unwrap();
        let tab = &native.tabs[0];
        let control = tab.allow_again.hwnd;
        let mut class = [0_u16; 64];
        let mut name = [0_u16; 128];
        // SAFETY: Both windows are live and owned by this thread; the buffers are writable for
        // these synchronous calls.
        unsafe {
            let length = usize::try_from(GetClassNameW(control, &mut class)).unwrap();
            assert_eq!(
                String::from_utf16_lossy(&class[..length]),
                "ControlFreakAllowAgain",
                "not a BUTTON, so nothing offers it an Invoke pattern"
            );
            let length = usize::try_from(GetWindowTextW(control, &mut name)).unwrap();
            assert_eq!(
                String::from_utf16_lossy(&name[..length]),
                ALLOW_AGAIN_NAME,
                "its accessible name says who can press it"
            );
            assert!(IsWindowEnabled(control).as_bool());
            let style = u32::try_from(GetWindowLongPtrW(control, GWL_EXSTYLE)).unwrap();
            assert_eq!(style & WS_EX_TRANSPARENT.0, 0);
            assert_ne!(style & WS_EX_NOACTIVATE.0, 0, "never takes focus");
            assert_eq!(GetParent(control).unwrap(), tab.hwnd, "owned by its tab");
            let hit = SendMessageW(control, WM_NCHITTEST, Some(WPARAM(0)), Some(LPARAM(0)));
            assert_eq!(hit.0, isize::try_from(HTCLIENT).unwrap(), "takes clicks");
            let activate =
                SendMessageW(control, WM_MOUSEACTIVATE, Some(WPARAM(0)), Some(LPARAM(0)));
            assert_eq!(activate.0, isize::try_from(MA_NOACTIVATE).unwrap());
        }
        let mut affinity = 0_u32;
        // SAFETY: `affinity` is writable for the synchronous call and the window is live.
        unsafe { GetWindowDisplayAffinity(control, &raw mut affinity) }.unwrap();
        assert_eq!(affinity, WDA_EXCLUDEFROMCAPTURE.0, "never in screenshots");
    }

    #[test]
    fn only_a_hardware_press_allows_input_again() {
        use windows::Win32::UI::WindowsAndMessaging::PostMessageW;
        let _windows = window_class_lock();
        super::super::ensure_dpi_awareness().unwrap();
        let mut native = NativeStop::create().unwrap();
        let monitor = enumerate_monitors().unwrap().remove(0);
        native.sync_monitors(&[monitor]).unwrap();
        let control = native.tabs[0].allow_again.hwnd;
        let controller = drained_user_stop();
        CONTROLLER.with(|slot| *slot.borrow_mut() = Some(controller.clone()));
        // A point on the (still 1 by 1 pixel) control.
        let on = LPARAM(0);
        let press = |from_a_person: bool| {
            for message in [WM_LBUTTONDOWN, WM_LBUTTONUP] {
                assert!(allow_again_message(control, message, on, || from_a_person).is_some());
            }
        };
        let shown_at = |at: Instant| {
            SHOWN_AT.with(|shown| shown.borrow_mut().insert(button_key(control), at));
        };
        let armed = Instant::now().checked_sub(ALLOW_AGAIN_ARMING).unwrap();
        shown_at(armed);

        // BM_CLICK is how UI Automation invokes a button, and any process can send it: never a
        // press, whatever the origin. Keys never press it either, and nothing can close it.
        for message in [BM_CLICK, WM_CLOSE, WM_KEYDOWN, WM_KEYUP, WM_CHAR] {
            assert_eq!(
                allow_again_message(control, message, on, || true),
                Some(LRESULT(0)),
                "message {message:#x}"
            );
        }
        // Injected input and posted or sent messages report no hardware origin.
        press(false);
        assert!(controller.is_stopped(), "only a person allows input again");

        // The same through the window itself: sent, posted, and BM_CLICK.
        // SAFETY: Value-only messages to a live window of this thread; the posted ones are
        // dispatched below on this thread.
        unsafe {
            SendMessageW(control, BM_CLICK, Some(WPARAM(0)), Some(LPARAM(0)));
            for message in [WM_LBUTTONDOWN, WM_LBUTTONUP] {
                SendMessageW(control, message, Some(WPARAM(1)), Some(on));
            }
            for message in [WM_LBUTTONDOWN, WM_LBUTTONUP] {
                PostMessageW(Some(control), message, WPARAM(1), on).unwrap();
            }
        }
        drain_messages();
        assert!(
            controller.is_stopped(),
            "a sent or posted press does nothing"
        );
        assert_eq!(controller.stop_epoch(), 0);

        // Allow again stands where Stop was: the second click of a double click on Stop finds it
        // just shown, and does nothing.
        shown_at(Instant::now());
        press(true);
        assert!(
            controller.is_stopped(),
            "a press as it appears is the end of a double click"
        );

        // A press from input hardware, released on the control: input is allowed again.
        shown_at(armed);
        press(true);
        assert!(!controller.is_stopped(), "a person's press re-arms");
        assert_eq!(controller.stop_epoch(), 1);
        assert_eq!(controller.status(), "ready");

        // A stop the user cannot reverse is not reopened by a person's press either.
        let permanent = StopController::default();
        permanent.stop();
        CONTROLLER.with(|slot| *slot.borrow_mut() = Some(permanent.clone()));
        press(true);
        assert!(permanent.is_stopped(), "a client stop stays");
        CONTROLLER.with(|slot| *slot.borrow_mut() = None);
    }

    #[test]
    fn allow_again_takes_a_hardware_origin_from_a_pointing_device_only() {
        use windows::Win32::UI::Input::{
            IMDT_KEYBOARD, IMDT_UNAVAILABLE, IMO_INJECTED, IMO_SYSTEM, IMO_UNAVAILABLE,
            INPUT_MESSAGE_DEVICE_TYPE,
        };
        let from = |origin, device| {
            pointer_is_from_a_person(Ok(INPUT_MESSAGE_SOURCE {
                deviceType: device,
                originId: origin,
            }))
        };
        for device in [IMDT_MOUSE, IMDT_TOUCH, IMDT_PEN, IMDT_TOUCHPAD] {
            assert!(from(IMO_HARDWARE, device), "{device:?}");
            for origin in [IMO_INJECTED, IMO_SYSTEM, IMO_UNAVAILABLE] {
                assert!(!from(origin, device), "{origin:?} {device:?}");
            }
        }
        // A hardware origin without a pointing device: a keyboard, or no device Windows can
        // name, as for a sent message or input another application injected.
        for device in [
            IMDT_KEYBOARD,
            IMDT_UNAVAILABLE,
            INPUT_MESSAGE_DEVICE_TYPE(IMDT_MOUSE.0 | IMDT_KEYBOARD.0),
            INPUT_MESSAGE_DEVICE_TYPE(64),
        ] {
            assert!(!from(IMO_HARDWARE, device), "{device:?}");
        }
        assert!(!pointer_is_from_a_person(Err(
            windows::core::Error::from_hresult(windows::core::HRESULT(-1))
        )));
    }

    #[test]
    fn no_other_process_can_close_a_tab_control() {
        use windows::Win32::UI::WindowsAndMessaging::IsWindow;
        let _windows = window_class_lock();
        super::super::ensure_dpi_awareness().unwrap();
        let mut native = NativeStop::create().unwrap();
        let monitor = enumerate_monitors().unwrap().remove(0);
        native.sync_monitors(&[monitor]).unwrap();
        let tab = &native.tabs[0];
        for control in [tab.button.hwnd, tab.allow_again.hwnd] {
            // SAFETY: A value-only message to a live window of this thread.
            unsafe { SendMessageW(control, WM_CLOSE, Some(WPARAM(0)), Some(LPARAM(0))) };
            // SAFETY: Only asks whether the handle still names a window.
            assert!(unsafe { IsWindow(Some(control)) }.as_bool());
        }
    }

    /// UI Automation, as a screen reader or voice control uses it, from outside the tab thread.
    /// The Stop button can be invoked that way; Allow again cannot, not even through the
    /// accessibility default action.
    #[test]
    fn ui_automation_can_press_stop_but_not_allow_again() {
        use windows::Win32::{
            System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance},
            UI::Accessibility::{
                CUIAutomation, IUIAutomation, IUIAutomationInvokePattern,
                IUIAutomationLegacyIAccessiblePattern, UIA_InvokePatternId,
                UIA_LegacyIAccessiblePatternId,
            },
        };
        use windows::core::Interface;
        let _windows = window_class_lock();
        let controller = StopController::default();
        controller.set_session_active(true);
        let exiting = Arc::new(AtomicBool::new(false));
        let (sender, windows) = mpsc::channel();
        // The tab thread, pumping its messages as the real one does.
        let ui = {
            let controller = controller.clone();
            let exiting = Arc::clone(&exiting);
            thread::spawn(move || {
                super::super::ensure_dpi_awareness().unwrap();
                CONTROLLER.with(|slot| *slot.borrow_mut() = Some(controller));
                let mut native = NativeStop::create().unwrap();
                let (stop, _, origin) = show_stop_button(&mut native);
                let painter = Painter::new().unwrap();
                let monitor = native.tabs[0].monitor;
                let metrics = control_look(monitor, "allow again");
                let allow = &mut native.tabs[0].allow_again;
                allow.fit(&painter, &Palette::STANDARD, metrics).unwrap();
                allow
                    .place(
                        (
                            origin.x,
                            origin.y + metrics.height + 8,
                            metrics.width,
                            metrics.height,
                        ),
                        true,
                    )
                    .unwrap();
                sender
                    .send((stop.0 as isize, allow.hwnd.0 as isize))
                    .unwrap();
                while !exiting.load(Ordering::SeqCst) {
                    drain_messages();
                    let _ = wait_for_input(20);
                }
                CONTROLLER.with(|slot| *slot.borrow_mut() = None);
            })
        };
        let (stop, allow) = windows.recv_timeout(Duration::from_secs(10)).unwrap();
        let (done, outcome) = mpsc::channel();
        let checked = controller.clone();
        // UI Automation runs on a thread of its own, so a hang fails the test instead of
        // stalling it.
        thread::spawn(move || {
            let _com = ComApartment::multithreaded().unwrap();
            // SAFETY: COM is initialized on this thread; the class ID is the system's.
            let automation: IUIAutomation =
                unsafe { CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER) }.unwrap();
            let element = |hwnd: isize| {
                // SAFETY: The handle names a live window of this process.
                unsafe { automation.ElementFromHandle(HWND(hwnd as *mut _)) }.unwrap()
            };
            let stop = element(stop);
            // SAFETY: Calls on live UI Automation elements of this process.
            unsafe {
                stop.GetCurrentPattern(UIA_InvokePatternId)
                    .and_then(|pattern| pattern.cast::<IUIAutomationInvokePattern>())
                    .expect("the Stop button offers Invoke")
                    .Invoke()
                    .unwrap();
            }
            eventually("the invoked Stop button to stop", || checked.user_stopped());
            checked.set_session_active(false);
            assert!(checked.can_rearm());

            let allow = element(allow);
            // SAFETY: Calls on a live UI Automation element of this process.
            unsafe {
                assert_eq!(
                    allow.CurrentName().unwrap().display().to_string(),
                    ALLOW_AGAIN_NAME
                );
                assert!(
                    allow.GetCurrentPattern(UIA_InvokePatternId).is_err(),
                    "Allow again offers no Invoke pattern"
                );
                if let Ok(legacy) = allow
                    .GetCurrentPattern(UIA_LegacyIAccessiblePatternId)
                    .and_then(|pattern| pattern.cast::<IUIAutomationLegacyIAccessiblePattern>())
                {
                    let _ = legacy.DoDefaultAction();
                }
            }
            thread::sleep(Duration::from_millis(300));
            done.send(checked.is_stopped()).unwrap();
        });
        let still_stopped = outcome.recv_timeout(Duration::from_secs(30));
        exiting.store(true, Ordering::SeqCst);
        ui.join().unwrap();
        assert_eq!(
            still_stopped,
            Ok(true),
            "UI Automation must not allow input again"
        );
    }

    /// A display somewhere left of the primary one, at a negative origin.
    const DISPLAY: Monitor = Monitor {
        left: -1920,
        top: 0,
        right: 0,
        bottom: 1080,
        dpi: 144,
    };

    /// A monitor source that returns `readings` in order.
    fn readings(
        readings: Vec<Vec<Monitor>>,
    ) -> DisplayWatch<impl FnMut() -> io::Result<Vec<Monitor>>> {
        let mut readings = readings.into_iter();
        DisplayWatch::new(move || Ok(readings.next().expect("one reading per poll")))
    }

    #[test]
    fn a_display_gap_while_idle_keeps_the_tab_running_and_the_next_poll_recovers() {
        let controller = StopController::default();
        let mut displays = readings(vec![Vec::new(), vec![DISPLAY]]);
        assert_eq!(
            displays.poll(controller.session_active()).unwrap(),
            None,
            "the tab thread keeps running and waits for the next poll"
        );
        assert!(!controller.is_stopped(), "admission stays open");
        assert_eq!(controller.failure_reason(), None);
        assert!(
            !displays.must_read_now(controller.session_active()),
            "an idle tab waits for its next poll"
        );
        assert_eq!(
            displays.poll(controller.session_active()).unwrap(),
            Some(vec![DISPLAY]),
            "the next poll recovers"
        );
        assert!(!displays.must_read_now(true), "the gap is over");
    }

    #[test]
    fn a_display_gap_during_an_owned_session_still_fails_closed_with_its_reason() {
        let controller = StopController::default();
        controller.set_session_active(true);
        let flat = Monitor {
            bottom: DISPLAY.top,
            ..DISPLAY
        };
        let error = readings(vec![vec![flat]])
            .poll(controller.session_active())
            .unwrap_err();
        record_tab_failure(&controller, &|_| {}, &error);
        assert!(controller.is_stopped());
        let reason = controller.failure_reason().unwrap();
        assert!(reason.contains("invalid monitor bounds"), "{reason}");
    }

    #[test]
    fn a_session_that_starts_during_a_display_gap_reads_at_once_and_fails_closed() {
        let controller = StopController::default();
        let mut displays = readings(vec![Vec::new(), Vec::new()]);
        displays.poll(controller.session_active()).unwrap();
        controller.set_session_active(true);
        assert!(
            displays.must_read_now(controller.session_active()),
            "the session does not wait for the next poll"
        );
        let error = displays.poll(controller.session_active()).unwrap_err();
        record_tab_failure(&controller, &|_| {}, &error);
        assert!(controller.is_stopped());
        let refusal = controller.refusal_message().unwrap();
        assert!(refusal.contains("no active monitors"), "{refusal}");
    }

    #[test]
    fn a_tab_failure_after_start_up_fails_closed_and_keeps_its_reason() {
        let controller = StopController::default();
        let reported = std::sync::Mutex::new(Vec::new());
        record_tab_failure(
            &controller,
            &|reason| reported.lock().unwrap().push(reason),
            &io::Error::other("no active monitors"),
        );
        assert!(controller.is_stopped());
        assert!(!controller.user_stopped(), "this is not a user stop");
        let refusal = controller.refusal_message().unwrap();
        assert!(refusal.contains("session tab stopped working"), "{refusal}");
        assert!(refusal.contains("no active monitors"), "{refusal}");
        assert_eq!(
            controller.failure_reason(),
            reported.lock().unwrap().first().cloned(),
            "the status report and the refusal give the same reason"
        );
    }
}
