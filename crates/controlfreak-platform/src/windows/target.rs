use super::{desktop, environment::ensure_interactive_input_desktop, privilege, shell};
use controlfreak_core::{
    DisplayInfo, ForegroundHolder, MutationControl, PlatformError, RefusalCause,
};
use controlfreak_win32::{
    events::{EventHook, receive_events},
    process::{Process, windows_directory as read_windows_directory},
    window,
};
use std::{
    cell::RefCell,
    collections::VecDeque,
    sync::{
        Mutex, OnceLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};
use windows::{
    Win32::{
        Foundation::HWND,
        UI::{
            Accessibility::HWINEVENTHOOK,
            WindowsAndMessaging::{
                EVENT_OBJECT_DESTROY, EVENT_SYSTEM_DESKTOPSWITCH, EVENT_SYSTEM_FOREGROUND,
                OBJID_WINDOW,
            },
        },
    },
    core::GUID,
};

const MAX_REFERENCES: usize = 512;
const REFERENCE_TTL: Duration = Duration::from_mins(5);

#[derive(Clone, PartialEq, Eq)]
struct Identity {
    hwnd: usize,
    pid: u32,
    thread: u32,
    created: u64,
    owner: usize,
    class: String,
    /// The virtual desktop, or `shell::ALL_DESKTOPS` for a verified shell surface.
    desktop: String,
    /// The owning process hosts unrelated applications (see `shell::is_shared_host_image`), or
    /// its image cannot be read, so "same process" does not mean "same application".
    shell_host: bool,
    /// The owning process is `ApplicationFrameHost.exe`, so this window is the frame of a
    /// packaged app whose content window belongs to the app's own process.
    app_frame_host: bool,
}

#[derive(Clone)]
struct Reference {
    id: String,
    identity: Identity,
    /// The window's bounds when the reference was issued, or when input validation last
    /// adopted a move. Observations never change them.
    bounds: [i32; 4],
    displays: Vec<DisplayInfo>,
    /// When input validation last adopted new bounds. An operation that began before then may
    /// hold coordinates for the old bounds, so it is refused like the one that found the move.
    adopted: Option<Instant>,
    issued: Instant,
    armed: bool,
}

/// What the same-process rule needs to know about one window.
#[derive(Clone, Debug, PartialEq, Eq)]
struct WindowFacts {
    hwnd: usize,
    pid: u32,
    class: String,
    /// The window at the top of the owner chain; the window itself if it is unowned.
    root_owner: usize,
}

/// Class of the popup menus that Windows creates in the process that opens them.
const POPUP_MENU_CLASS: &str = "#32768";

/// Whether `window` may receive the session's input in place of the approved `target`.
///
/// The target itself always may. A window of the same process may too: the dialogs, popup menus
/// and drop-downs an approved application opens are part of that application, and refusing them
/// would make menus unreachable by pointer and every dialog end the session. Another process
/// never may, whatever its window looks like. The checks on the actual window (integrity, and
/// for pointer input the destination point) run separately and are unchanged.
///
/// Some processes are an exception to "same process is the same application": `explorer.exe`
/// owns the taskbar, the desktop and every File Explorer window, and `ApplicationFrameHost.exe`
/// owns the frame of every packaged app. For a target in such a shared host, and for a target
/// whose process image cannot be read, only windows in the target's owner chain and popup menus
/// count as part of it, so approving one File Explorer window does not approve the taskbar or
/// another folder window, and approving one packaged app does not approve another's frame.
fn accepts_same_process(target: &WindowFacts, shell_host: bool, window: &WindowFacts) -> bool {
    if window.hwnd == target.hwnd {
        return true;
    }
    if window.pid != target.pid {
        return false;
    }
    if !shell_host {
        return true;
    }
    window.root_owner == target.root_owner || window.class == POPUP_MENU_CLASS
}

/// Whether `window` may receive input that an action addresses to `owned`, a window that the
/// session's approved window owns. This is the narrow form of `accepts_same_process` for a
/// process that is not the approved application: `owned` itself, a window of its process that
/// `owned` owns (`owned_by_owned`, such as a confirmation the file dialog opens), or a popup menu
/// of its process. Its siblings, other windows of its process and the approved window are not.
fn accepts_owned(owned: &WindowFacts, window: &WindowFacts, owned_by_owned: bool) -> bool {
    window.hwnd == owned.hwnd
        || (window.pid == owned.pid && (owned_by_owned || window.class == POPUP_MENU_CLASS))
}

/// Most owners an owner walk follows. Real owner chains are a few windows long.
const MAX_OWNERS: usize = 32;

/// Whether `ancestor` is in the chain of owners above `window`. `owner_of` reads one window's
/// owner: `None` for a window without one or one that cannot be read. The walk stops after
/// `MAX_OWNERS` owners and at a window it saw before, since owners can change while it runs, and
/// either way the chain does not reach `ancestor`.
fn owner_chain_reaches(
    window: usize,
    ancestor: usize,
    mut owner_of: impl FnMut(usize) -> Option<usize>,
) -> bool {
    let mut seen = vec![window];
    let mut current = window;
    for _ in 0..MAX_OWNERS {
        let Some(owner) = owner_of(current).filter(|owner| *owner != 0) else {
            return false;
        };
        if owner == ancestor {
            return true;
        }
        if seen.contains(&owner) {
            return false;
        }
        seen.push(owner);
        current = owner;
    }
    false
}

/// Whether `ancestor` is in the live owner chain of `window` (`GW_OWNER`). An owner that cannot be
/// read ends the walk without reaching it.
fn owned_by(window: HWND, ancestor: HWND) -> bool {
    owner_chain_reaches(window.0 as usize, ancestor.0 as usize, |hwnd| {
        window::owner(HWND(hwnd as *mut std::ffi::c_void))
            .ok()
            .flatten()
            .map(|owner| owner.0 as usize)
    })
}

/// A refused validation. Only a failure that cannot heal poisons the session's target; a
/// foreground or destination that is wrong right now only refuses this action.
#[derive(Debug)]
enum Failure {
    /// The target changed identity, desktop or display layout, or its own integrity cannot be
    /// verified, or the input desktop is not usable.
    Fatal(PlatformError),
    /// The foreground window, the keyboard focus or the pointer destination is wrong. The target
    /// is unchanged and the next action checks again, so a window that comes back is usable
    /// without a new session. The error keeps its own code (a higher-integrity foreground is
    /// still `higher_integrity_target`); it just does not end the session.
    Recoverable(PlatformError),
    /// The target is the same window on the same display layout, and only its bounds differ:
    /// it moved, was resized, maximized or restored. The reference adopts `to` unless another
    /// validation already replaced `from`, and this one action is refused, so the agent observes
    /// again before it acts.
    Moved { from: [i32; 4], to: [i32; 4] },
}

impl From<PlatformError> for Failure {
    fn from(error: PlatformError) -> Self {
        Self::Fatal(error)
    }
}

/// Marks a failure about a window other than the target as one that only refuses this action.
fn recoverable<T>(result: Result<T, PlatformError>) -> Result<T, Failure> {
    result.map_err(Failure::Recoverable)
}

/// The window that would receive a pointer event: the root of the window under the point, and
/// the process of the window itself (a child can belong to another process than its root).
struct Hit {
    root: WindowFacts,
    window_pid: u32,
    /// For a packaged-app frame target: the process of the content window hosted inside the
    /// target's own frame, read when the check runs. `None` for every other target.
    hosted_pid: Option<u32>,
}

impl Hit {
    /// Whether the window that would get the input belongs to the target's application. Its
    /// process is the target's, or it is the content window of the packaged app that the
    /// target's `ApplicationFrameHost.exe` frame displays: the frame and the content are one
    /// application even though they run in two processes. Only a window inside that very frame
    /// qualifies, and the integrity of the window actually hit is checked separately.
    fn belongs_to(&self, target: &Identity, target_window: &WindowFacts) -> bool {
        self.window_pid == target.pid
            || (target.app_frame_host
                && self.hosted_pid == Some(self.window_pid)
                && self.root.hwnd == target_window.hwnd)
    }
}

impl Reference {
    /// The checks that do not depend on which window is in front or on which desktop is current:
    /// the same live window, the same display layout, and the same window bounds. A change of
    /// identity or display layout is permanent. A change of bounds alone is not: the window is
    /// still the approved one, so it only refuses this action (see `Failure::Moved`). Identity
    /// and layout are checked first, so a move that comes with either change stays fatal.
    /// `started` is when the operation began (see `validate_window_bounds`).
    fn validate_unchanged(
        &self,
        current: &Identity,
        bounds: [i32; 4],
        displays: &[DisplayInfo],
        started: Instant,
    ) -> Result<(), Failure> {
        self.validate_identity(current)?;
        self.validate_display_layout(displays)?;
        self.validate_window_bounds(bounds, started)
    }

    fn validate_identity(&self, current: &Identity) -> Result<(), Failure> {
        if &self.identity == current {
            return Ok(());
        }
        Err(Failure::Fatal(invalid(
            "window, process lifetime, owner, or desktop changed",
        )))
    }

    /// Displays added, removed, moved or rescaled since the observation. Which of those may keep
    /// a target is not decided, so every one of them ends the approval.
    fn validate_display_layout(&self, displays: &[DisplayInfo]) -> Result<(), Failure> {
        if self.displays == displays {
            return Ok(());
        }
        Err(Failure::Fatal(invalid(
            "display layout changed; end the session and observe again",
        )))
    }

    /// The window is where this reference last saw it, and no move was adopted after the
    /// operation began. An operation queued behind the one that found a move, or one that mapped
    /// an image point just before another adopted the move, is refused too: the refusal is once
    /// per operation that may hold old coordinates, not once per move.
    fn validate_window_bounds(&self, bounds: [i32; 4], started: Instant) -> Result<(), Failure> {
        if self.bounds != bounds {
            return Err(Failure::Moved {
                from: self.bounds,
                to: bounds,
            });
        }
        if self.adopted.is_some_and(|adopted| started <= adopted) {
            return Err(Failure::Recoverable(moved()));
        }
        Ok(())
    }

    /// The foreground and destination checks, after `validate_unchanged` passed: the target or a
    /// window of its own process holds the foreground and would receive the input.
    fn validate_destinations(
        current: &Identity,
        target: &WindowFacts,
        foreground: &WindowFacts,
        hit: Option<&Hit>,
    ) -> Result<(), Failure> {
        let shell_host = current.shell_host;
        if !accepts_same_process(target, shell_host, foreground) {
            // `describe_foreground` completes it from live reads.
            return Err(Failure::Recoverable(foreground_refusal(
                foreground.pid,
                false,
                false,
            )));
        }
        if let Some(hit) = hit
            && (!hit.belongs_to(current, target)
                || !accepts_same_process(target, shell_host, &hit.root))
        {
            return Err(Failure::Recoverable(destination_refusal(hit)));
        }
        Ok(())
    }
}

/// The refusal for a foreground window of process `process_id` that may not take this action's
/// input. It names that window, so the agent need not list windows to learn what is in front. A
/// window the session's approved window owns from another process, such as the file dialog a
/// browser shows from a helper process, cannot be put behind with `focus_window`; when the
/// session may address it (`addressable`), the message says to name it in the next action.
fn foreground_refusal(process_id: u32, owned_by_target: bool, addressable: bool) -> PlatformError {
    let reason = if addressable {
        "the window this action addresses is not in the foreground: a window that the approved window owns, in another process, holds it; send the next action with target_ref set to error.details.foreground.target_ref in this same session, without ending it, and name the approved window again once that window closes"
    } else if owned_by_target {
        "the window this action addresses is not in the foreground: a window that the approved window owns holds it, but its process is on another virtual desktop, runs at another integrity level or has UI Access, so this session cannot send it input (see error.details.foreground)"
    } else {
        "the window this action addresses is not in the foreground: another window holds it (see error.details.foreground); call focus_window to bring it back"
    };
    PlatformError::TargetRefused {
        cause: RefusalCause::NotForeground,
        reason: reason.into(),
        foreground: Some(ForegroundHolder {
            target_ref: None,
            title: None,
            process_id,
            owned_by_target,
            addressable,
        }),
    }
}

/// Completes a refusal from [`foreground_refusal`] with what needs live calls: the window's title,
/// a reference to it, whether the session's `approved` window owns it, and whether this session
/// could address it (rules of `check_owned`). A reference that cannot be issued is left out, and
/// then the window is not addressable: the refusal stands either way.
fn describe_foreground(
    error: PlatformError,
    foreground: HWND,
    approved: &Reference,
    operation: &str,
) -> PlatformError {
    let PlatformError::TargetRefused {
        cause: RefusalCause::NotForeground,
        foreground: Some(holder),
        ..
    } = error
    else {
        return error;
    };
    let approved_hwnd = HWND(approved.identity.hwnd as *mut std::ffi::c_void);
    let owned_by_target =
        holder.process_id != approved.identity.pid && owned_by(foreground, approved_hwnd);
    let target_ref = issue(foreground).ok();
    let addressable = owned_by_target
        && target_ref.is_some()
        && identity(foreground)
            .is_ok_and(|owned| on_owner_desktop(&owned.desktop, &approved.identity.desktop))
        && check_standing(operation, approved.identity.pid, holder.process_id).is_ok()
        && privilege::ensure_window_integrity(operation, foreground).is_ok();
    match foreground_refusal(holder.process_id, owned_by_target, addressable) {
        PlatformError::TargetRefused {
            cause,
            reason,
            foreground: Some(mut holder),
        } => {
            holder.title =
                window::title(foreground, MAX_FOREGROUND_TITLE).filter(|t| !t.is_empty());
            holder.target_ref = target_ref;
            PlatformError::TargetRefused {
                cause,
                reason,
                foreground: Some(holder),
            }
        }
        other => other,
    }
}

/// UTF-16 units of the foreground window's title that a refusal reports.
const MAX_FOREGROUND_TITLE: usize = 256;

static REFERENCES: Mutex<VecDeque<Reference>> = Mutex::new(VecDeque::new());
static WATCHING: AtomicBool = AtomicBool::new(false);
static OBSERVATION_GENERATION: AtomicU64 = AtomicU64::new(0);

pub(super) fn invalid(reason: &str) -> PlatformError {
    PlatformError::TargetInvalidated {
        reason: reason.into(),
    }
}

fn refused(cause: RefusalCause, reason: &str) -> PlatformError {
    PlatformError::refused(cause, reason)
}

/// Why a pointer or keyboard destination in another process is refused. A window of this very
/// process is the server's own indicator, which screenshots never show, so the message says
/// so instead of blaming an unnamed other process.
fn destination_refusal(hit: &Hit) -> PlatformError {
    if hit.window_pid == std::process::id() {
        // Only report our own overlay. Recheck ownership after reading its rectangle in
        // case the handle was destroyed and reused between the hit test and this refusal.
        let hwnd = HWND(hit.root.hwnd as *mut std::ffi::c_void);
        let footprint = (hit.root.pid == std::process::id())
            .then(|| bounds(hwnd).ok())
            .flatten()
            .filter(|_| window_facts(hwnd).is_ok_and(|facts| facts.pid == std::process::id()))
            .map(|[left, top, right, bottom]| {
                format!(" Avoid virtual-desktop pixels x=[{left},{right}), y=[{top},{bottom}).")
            })
            .unwrap_or_default();
        return refused(
            RefusalCause::OwnIndicator,
            &format!(
                "this point is under ControlFreak's own indicator tab or Stop button, which screenshots do not show; choose another point or use the keyboard.{footprint}"
            ),
        );
    }
    refused(
        RefusalCause::ForeignDestination,
        "input destination belongs to a window of a different process; only target_ref and windows of its own process (its dialogs and popups) receive input, or name an owned dialog's target_ref in the same session",
    )
}

fn unavailable(reason: impl std::fmt::Display) -> PlatformError {
    PlatformError::Unavailable {
        reason: format!("target references unavailable: {reason}"),
    }
}

fn identity(hwnd: HWND) -> Result<Identity, PlatformError> {
    let _timer = controlfreak_core::timing::start("identity");
    let (thread, pid) = window::thread_and_process(hwnd);
    if thread == 0 || pid == 0 {
        return Err(invalid("window identity is unavailable"));
    }
    let process = Process::open(pid).map_err(|_| invalid("process lifetime cannot be verified"))?;
    let times = process
        .times()
        .map_err(|_| invalid("process lifetime cannot be verified"))?;
    let (created, exited) = (times.created, times.exited);
    if exited.dwLowDateTime != 0 || exited.dwHighDateTime != 0 {
        return Err(invalid("approved process exited"));
    }
    let class =
        window::class_name(hwnd).ok_or_else(|| invalid("window class cannot be verified"))?;
    let owner = window_owner(hwnd)?;
    let image = process.image_path();
    let windows_directory = windows_directory();
    // Failing to read the image must narrow the same-process rule, never widen it.
    let shell_host = is_shared_host(image.as_deref(), windows_directory.as_deref());
    let app_frame_host = matches!(
        (&image, &windows_directory),
        (Some(image), Some(directory)) if shell::is_app_frame_host_image(image, directory)
    );
    let desktop = controlfreak_core::timing::time("identity_desktop", || {
        desktop::with_virtual_desktops(|desktops| desktops.desktop_of(hwnd))
    })
    .map_err(unavailable)?;
    let desktop = match desktop {
        Ok(desktop) => format!("{desktop:?}"),
        // The shell's own windows have no desktop identity because they are on every desktop.
        // That exemption needs the class and the owning image together; a failure for any other
        // window still means its desktop cannot be verified.
        Err(_)
            if matches!(
                (&image, &windows_directory),
                (Some(image), Some(directory)) if shell::is_shell_surface(&class, image, directory)
            ) =>
        {
            shell::ALL_DESKTOPS.to_owned()
        }
        Err(_) => return Err(invalid("window desktop cannot be verified")),
    };
    Ok(Identity {
        hwnd: hwnd.0 as usize,
        pid,
        thread,
        created: (u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime),
        owner: owner.0 as usize,
        class,
        desktop,
        shell_host,
        app_frame_host,
    })
}

/// Whether the target's process hosts unrelated applications. A process whose image or whose
/// Windows directory cannot be read counts as one: failing to know narrows the same-process
/// rule to the owner chain instead of widening it to everything the process owns.
fn is_shared_host(image: Option<&str>, windows_directory: Option<&str>) -> bool {
    match (image, windows_directory) {
        (Some(image), Some(directory)) => shell::is_shared_host_image(image, directory),
        _ => true,
    }
}

/// The Windows directory, read once.
fn windows_directory() -> Option<String> {
    static DIRECTORY: OnceLock<Option<String>> = OnceLock::new();
    DIRECTORY.get_or_init(read_windows_directory).clone()
}

fn window_facts(hwnd: HWND) -> Result<WindowFacts, PlatformError> {
    let (thread, pid) = window::thread_and_process(hwnd);
    if thread == 0 || pid == 0 {
        return Err(invalid("window identity is unavailable"));
    }
    Ok(WindowFacts {
        hwnd: hwnd.0 as usize,
        pid,
        class: window::class_name(hwnd).unwrap_or_default(),
        root_owner: window::root_owner(hwnd).unwrap_or(hwnd).0 as usize,
    })
}

/// The owner of a window, or a null handle for a top-level window without one.
fn window_owner(hwnd: HWND) -> Result<HWND, PlatformError> {
    window::owner(hwnd)
        .map(Option::unwrap_or_default)
        .map_err(|_| invalid("window ownership cannot be verified"))
}

fn bounds(hwnd: HWND) -> Result<[i32; 4], PlatformError> {
    let rect = window::rect(hwnd).map_err(|_| invalid("window bounds are unavailable"))?;
    Ok([rect.left, rect.top, rect.right, rect.bottom])
}

// Out-of-context WinEvents require a message pump on the installing thread.
// Destroy events retire references even if Windows reuses a handle within the same process.
extern "system" fn destroyed(
    _hook: HWINEVENTHOOK,
    event: u32,
    hwnd: HWND,
    object: i32,
    child: i32,
    _thread: u32,
    _time: u32,
) {
    if event == EVENT_SYSTEM_FOREGROUND || event == EVENT_SYSTEM_DESKTOPSWITCH {
        OBSERVATION_GENERATION.fetch_add(1, Ordering::AcqRel);
    }
    if event == EVENT_SYSTEM_DESKTOPSWITCH {
        REFERENCES
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
    // A foreground change only advances the observation generation above. It deliberately keeps
    // every reference: the session's target is re-checked against the live foreground window at
    // each action, so a window that took the foreground briefly cannot widen what input may reach,
    // and a window that gives it back does not cost the session its approval.
    } else if event == EVENT_OBJECT_DESTROY && object == OBJID_WINDOW.0 && child == 0 {
        OBSERVATION_GENERATION.fetch_add(1, Ordering::AcqRel);
        retire_window(
            &mut REFERENCES
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            hwnd.0 as usize,
        );
    }
}

fn retire_window(references: &mut VecDeque<Reference>, hwnd: usize) {
    if hwnd != 0 {
        references.retain(|reference| {
            reference.identity.hwnd != hwnd && reference.identity.owner != hwnd
        });
    }
}

pub(super) fn ensure_available() -> Result<(), PlatformError> {
    static WATCHER: OnceLock<Result<(), String>> = OnceLock::new();
    WATCHER
        .get_or_init(|| {
            let (sender, receiver) = mpsc::sync_channel(1);
            std::thread::Builder::new()
                .name("window-lifetimes".into())
                .spawn(move || {
                    let Some(hook) =
                        EventHook::new(EVENT_OBJECT_DESTROY, EVENT_OBJECT_DESTROY, destroyed)
                    else {
                        let _ = sender.send(Err("window lifetime watcher unavailable".into()));
                        return;
                    };
                    let focus_hook = EventHook::new(
                        EVENT_SYSTEM_FOREGROUND,
                        EVENT_SYSTEM_DESKTOPSWITCH,
                        destroyed,
                    );
                    WATCHING.store(focus_hook.is_some(), Ordering::Release);
                    let ready = if focus_hook.is_some() {
                        Ok(())
                    } else {
                        Err("desktop watcher unavailable".into())
                    };
                    if sender.send(ready).is_ok() && WATCHING.load(Ordering::Acquire) {
                        receive_events();
                    }
                    drop((hook, focus_hook));
                    WATCHING.store(false, Ordering::Release);
                    REFERENCES
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .clear();
                })
                .map_err(|error| error.to_string())?;
            receiver
                .recv_timeout(Duration::from_secs(2))
                .map_err(|error| error.to_string())?
        })
        .clone()
        .map_err(unavailable)?;
    if WATCHING.load(Ordering::Acquire) {
        Ok(())
    } else {
        Err(unavailable("window lifetime watcher stopped"))
    }
}

pub(super) fn issue(hwnd: HWND) -> Result<String, PlatformError> {
    let _timer = controlfreak_core::timing::start("issue_reference");
    ensure_available()?;
    let generation = OBSERVATION_GENERATION.load(Ordering::Acquire);
    let identity = identity(hwnd)?;
    let bounds = bounds(hwnd)?;
    let displays = desktop::enumerate_displays().map_err(unavailable)?;
    let mut references = REFERENCES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if !WATCHING.load(Ordering::Acquire) {
        return Err(unavailable("window lifetime watcher stopped"));
    }
    if OBSERVATION_GENERATION.load(Ordering::Acquire) != generation {
        return Err(invalid("window state changed during observation"));
    }
    references.retain(|reference| reference.issued.elapsed() < REFERENCE_TTL);
    if let Some(id) = refresh_reference(&mut references, &identity, &displays, Instant::now()) {
        return Ok(id);
    }
    let guid = GUID::new().map_err(unavailable)?;
    let id = format!("target-{guid:?}");
    evict_for_capacity(&mut references);
    references.push_back(Reference {
        id: id.clone(),
        identity,
        bounds,
        displays,
        adopted: None,
        issued: Instant::now(),
        armed: false,
    });
    Ok(id)
}

// Observation churn must not evict a reference that an active session has armed.
fn evict_for_capacity(references: &mut VecDeque<Reference>) {
    while references.len() >= MAX_REFERENCES {
        let index = references
            .iter()
            .position(|reference| !reference.armed)
            .unwrap_or(0);
        references.remove(index);
    }
}

/// Renews the reference of the same window on the same display layout. A reference names a
/// window, not a position: a window that only moved or was resized keeps its reference, so a
/// session's `target_ref` stays valid. Its stored bounds are left as they are, because only input
/// validation adopts new bounds, after refusing the one action that a move affects. Images of a
/// window are checked against the bounds they were captured with, not against the reference.
fn refresh_reference(
    references: &mut VecDeque<Reference>,
    identity: &Identity,
    displays: &[DisplayInfo],
    now: Instant,
) -> Option<String> {
    let index = references
        .iter()
        .position(|reference| &reference.identity == identity && reference.displays == displays)?;
    let mut reference = references.remove(index)?;
    reference.issued = now;
    let id = reference.id.clone();
    references.push_back(reference);
    Some(id)
}

fn lookup(id: &str) -> Result<Reference, PlatformError> {
    if !WATCHING.load(Ordering::Acquire) {
        return Err(invalid("window lifetime watcher is unavailable"));
    }
    REFERENCES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .iter()
        .find(|reference| reference.id == id && reference.issued.elapsed() < REFERENCE_TTL)
        .cloned()
        .ok_or_else(|| invalid("unknown, expired, or destroyed target reference; observe again"))
}

pub(super) fn resolve(id: &str) -> Result<(HWND, u32), PlatformError> {
    let reference = lookup(id)?;
    let hwnd = HWND(reference.identity.hwnd as *mut std::ffi::c_void);
    if !window::exists(hwnd) || identity(hwnd)? != reference.identity {
        REFERENCES
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .retain(|entry| entry.id != id);
        return Err(invalid(
            "window, process lifetime, owner, or desktop changed",
        ));
    }
    Ok((hwnd, reference.identity.pid))
}

/// What a read-only accessibility query of reference `id` may read: the live window, the
/// process instance that owns it, and the processes whose elements count as part of it. Those
/// are the target's own process and, for a packaged app's `ApplicationFrameHost.exe` frame, the
/// process of the content window hosted inside that frame, by the same rule as pointer input.
pub(super) fn observation_scope(id: &str) -> Result<super::uia::Scope, PlatformError> {
    let (hwnd, pid) = resolve(id)?;
    let reference = lookup(id)?;
    let mut allowed_pids = vec![pid];
    if reference.identity.app_frame_host
        && let Some(hosted) = hosted_content_pid(hwnd)
        && hosted != pid
    {
        allowed_pids.push(hosted);
    }
    Ok(super::uia::Scope {
        hwnd: reference.identity.hwnd,
        pid,
        created: reference.identity.created,
        allowed_pids,
    })
}

/// Marks the reference as in use by a session when the target, or a window of its own process,
/// holds the foreground. An armed reference is the last to be evicted. Not holding the
/// foreground neither arms nor retires it; each action decides again from the live foreground.
pub(super) fn arm_if_foreground(id: &str) -> Result<(), PlatformError> {
    let snapshot = REFERENCES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .iter()
        .find(|reference| reference.id == id)
        .cloned()
        .ok_or_else(|| invalid("approved target reference was retired"))?;
    if foreground_serves(&snapshot.identity, false) {
        arm(id);
    }
    Ok(())
}

/// Whether `window` is the window of reference `id` or one that may stand in for it, by the
/// same rule as the foreground and pointer checks: for the session's approved window (`owned`
/// false) a window of its own process (an owned dialog, a popup), and for a window it owns that
/// an action addresses (`owned` true) the narrow rule of `accepts_owned`. An unreadable window
/// or reference is not.
pub(super) fn window_serves_target(id: &str, owned: bool, window: HWND) -> bool {
    lookup(id).is_ok_and(|reference| serves(&reference.identity, owned, window))
}

fn serves(identity: &Identity, owned: bool, window: HWND) -> bool {
    let target = HWND(identity.hwnd as *mut std::ffi::c_void);
    let (Ok(target_facts), Ok(window_facts)) = (window_facts(target), window_facts(window)) else {
        return false;
    };
    if owned {
        accepts_owned(&target_facts, &window_facts, owned_by(window, target))
    } else {
        accepts_same_process(&target_facts, identity.shell_host, &window_facts)
    }
}

/// Whether the live foreground window is the target or a window that may stand in for it (see
/// `window_serves_target`). An unreadable foreground or target is not.
fn foreground_serves(identity: &Identity, owned: bool) -> bool {
    let foreground = desktop::foreground_window_handle();
    !foreground.is_invalid() && serves(identity, owned, foreground)
}

pub(super) fn display(
    control: &MutationControl,
    display_id: &str,
) -> Result<DisplayInfo, PlatformError> {
    let id = control
        .input_target()
        .ok_or_else(|| invalid("an approved target reference is required"))?;
    lookup(&id)?
        .displays
        .into_iter()
        .find(|display| display.id.eq_ignore_ascii_case(display_id))
        .ok_or_else(|| PlatformError::InvalidArgument {
            argument: "display_id".into(),
            reason: "display is not part of the approved observation".into(),
        })
}

pub(super) fn validate(
    control: &MutationControl,
    operation: &str,
    point: Option<windows::Win32::Foundation::POINT>,
) -> Result<(), PlatformError> {
    let _timer = controlfreak_core::timing::start("validate_target");
    control.check(operation)?;
    control.check_target()?;
    let id = control
        .approved_target()
        .ok_or_else(|| invalid("an approved target reference is required"))?;
    if let Some(owned) = control.addressed_target() {
        return conclude_owned(
            control,
            &id,
            &owned,
            validate_owned_reference(&id, &owned, operation, point, control.started()),
        );
    }
    conclude(
        control,
        &id,
        validate_reference(&id, operation, point, control.started()),
    )
}

/// Admits `owned` for one action of the session in `control`, before the action starts: the
/// checks of `check_owned`. A failure of the approved window ends the session's approval, as it
/// does for any action; a failure of `owned` only refuses this action.
///
/// `switching` is only for `focus_window` while it takes the user to the desktop both windows are
/// on: the approved window then need not be on the current desktop. Every input batch is checked
/// again without it.
pub(super) fn admit_owned(
    control: &MutationControl,
    owned: &str,
    switching: bool,
) -> Result<(), PlatformError> {
    let _timer = controlfreak_core::timing::start("approve_owned_target");
    control.check_target()?;
    let id = control
        .approved_target()
        .ok_or_else(|| invalid("an approved target reference is required"))?;
    conclude_owned(
        control,
        &id,
        owned,
        check_owned(&id, owned, "approve_target", switching).map(|_| ()),
    )
}

/// A refused validation of an action addressed to a window that the approved window owns, and
/// which of the two windows it is about.
#[derive(Debug)]
enum OwnedFailure {
    /// About the approved window: handled as for an action addressed to it.
    Approved(Failure),
    /// About the addressed window. Never ends the session's approval.
    Owned(Failure),
}

/// `conclude` for an action addressed to `owned`. A change of the approved window ends the
/// session's approval. Nothing about the addressed window does: a move is refused once, as for the
/// approved window, and every other failure, also a closed window, only refuses this action.
fn conclude_owned(
    control: &MutationControl,
    approved: &str,
    owned: &str,
    result: Result<(), OwnedFailure>,
) -> Result<(), PlatformError> {
    match result {
        Ok(()) => Ok(()),
        Err(OwnedFailure::Approved(failure)) => conclude(control, approved, Err(failure)),
        Err(OwnedFailure::Owned(Failure::Moved { from, to })) => {
            adopt_bounds(
                &mut REFERENCES
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner),
                owned,
                from,
                to,
                Instant::now(),
            );
            Err(moved())
        }
        Err(OwnedFailure::Owned(Failure::Fatal(error) | Failure::Recoverable(error))) => Err(error),
    }
}

/// A lookup failure of `named`, a window other than the session's approved one: it closed or
/// changed, which costs this action but never the session's approval.
pub(super) fn for_named_window(approved: &str, named: &str, error: PlatformError) -> PlatformError {
    match error {
        PlatformError::TargetInvalidated { .. } if named != approved => owned_window_closed(),
        other => other,
    }
}

fn owned_window_closed() -> PlatformError {
    refused(
        RefusalCause::OwnedWindowClosed,
        "the window this action names closed or changed since it was observed; the session keeps its approved window, so observe again and name that window or the approved one",
    )
}

fn not_owned(reason: &str) -> PlatformError {
    refused(
        RefusalCause::NotOwnedWindow,
        &format!(
            "{reason}; a session sends input only to its approved window and to windows that the approved window owns, so end this session and begin one on this window to use it"
        ),
    )
}

/// `privilege::ensure_same_standing` for the processes `approved` and `owned`, remembered per pair
/// within a scope. Only a pass is remembered.
fn check_standing(operation: &str, approved: u32, owned: u32) -> Result<(), PlatformError> {
    let now = Instant::now();
    if SCOPE.with(|scope| {
        scope
            .borrow()
            .as_ref()
            .is_some_and(|cache| cache.standing_verified(approved, owned, now))
    }) {
        return Ok(());
    }
    privilege::ensure_same_standing(
        operation,
        privilege::process_standing(approved),
        privilege::process_standing(owned),
    )?;
    SCOPE.with(|scope| {
        if let Some(cache) = scope.borrow_mut().as_mut() {
            cache.remember_standing(approved, owned, now);
        }
    });
    Ok(())
}

/// The checks of an action addressed to `owned_id` that do not depend on the foreground or on
/// where the addressed window is:
///
/// 1. The approved window is unchanged, as for its own actions: identity and process lifetime,
///    integrity, current virtual desktop (unless `switching`, see `admit_owned`) and display
///    layout. Its bounds and the foreground are not checked, since the input does not go to it.
/// 2. The addressed window has a live server-issued reference with an unchanged identity, on the
///    approved window's virtual desktop.
/// 3. The approved window is in the addressed window's live owner chain. Sharing an owner is not
///    enough: a sibling of the approved window is refused.
/// 4. The two processes run at the same integrity level, the addressed one without UI Access,
///    and the addressed window passes the server's own integrity check.
///
/// How an identity records `GUID_NULL`, the desktop the shell reports for a window it does not
/// track on its own.
const UNTRACKED_DESKTOP: &str = "00000000-0000-0000-0000-000000000000";

/// Whether an owned window is on its owner's virtual desktop. The shell keeps an owned window
/// with its owner and may report `GUID_NULL` for it instead of a desktop of its own, so only a
/// window that names another desktop is elsewhere.
fn on_owner_desktop(window_desktop: &str, owner_desktop: &str) -> bool {
    window_desktop == owner_desktop || window_desktop == UNTRACKED_DESKTOP
}

/// Ownership alone proves nothing: any process on the desktop can create a window owned by
/// another process's window. What makes the window acceptable is that the agent named it, with
/// these checks, which run again before every input batch.
fn check_owned(
    approved_id: &str,
    owned_id: &str,
    operation: &str,
    switching: bool,
) -> Result<(Reference, Reference), OwnedFailure> {
    use OwnedFailure::{Approved, Owned};
    let approved_fatal = |error: PlatformError| Approved(Failure::Fatal(error));
    ensure_interactive_input_desktop(operation).map_err(approved_fatal)?;
    let approved = lookup(approved_id).map_err(approved_fatal)?;
    let approved_hwnd = HWND(approved.identity.hwnd as *mut std::ffi::c_void);
    let current = cached_identity(approved_hwnd).map_err(approved_fatal)?;
    if !window::exists(approved_hwnd) || current != approved.identity {
        retire_reference(approved_id);
        return Err(approved_fatal(invalid(
            "window, process lifetime, owner, or desktop changed",
        )));
    }
    cached_integrity(operation, approved_hwnd).map_err(approved_fatal)?;
    if !switching && approved.identity.desktop != shell::ALL_DESKTOPS {
        let on_current =
            desktop::with_virtual_desktops(|desktops| desktops.is_on_current(approved_hwnd))
                .map_err(approved_fatal)?
                .unwrap_or(false);
        if !on_current {
            return Err(approved_fatal(invalid(
                "approved target left the current desktop",
            )));
        }
    }
    let displays = desktop::enumerate_displays().map_err(approved_fatal)?;
    approved
        .validate_display_layout(&displays)
        .map_err(Approved)?;

    let owned_fatal = |error: PlatformError| Owned(Failure::Fatal(error));
    let owned = lookup(owned_id).map_err(|_| owned_fatal(owned_window_closed()))?;
    let owned_hwnd = HWND(owned.identity.hwnd as *mut std::ffi::c_void);
    let changed = cached_identity(owned_hwnd).map_or(true, |current| current != owned.identity);
    if !window::exists(owned_hwnd) || changed {
        retire_reference(owned_id);
        return Err(owned_fatal(owned_window_closed()));
    }
    if !on_owner_desktop(&owned.identity.desktop, &approved.identity.desktop) {
        return Err(owned_fatal(not_owned(
            "the named window is not on the approved window's virtual desktop",
        )));
    }
    if owned.displays != displays {
        return Err(owned_fatal(owned_window_closed()));
    }
    if !owned_by(owned_hwnd, approved_hwnd) {
        return Err(owned_fatal(not_owned(
            "the session's approved window is not in the named window's owner chain",
        )));
    }
    check_standing(operation, approved.identity.pid, owned.identity.pid).map_err(owned_fatal)?;
    cached_integrity(operation, owned_hwnd).map_err(owned_fatal)?;
    Ok((approved, owned))
}

/// Every check of an action addressed to `owned_id`, a window the approved window owns:
/// `check_owned`, then what the approved window gets for its own actions, run against the
/// addressed window: its bounds (a move refuses once), the foreground window, the keyboard focus
/// or the window under the point, each with its integrity, by the narrow rule of
/// `accepts_owned`, and a final foreground read.
fn validate_owned_reference(
    approved_id: &str,
    owned_id: &str,
    operation: &str,
    point: Option<windows::Win32::Foundation::POINT>,
    started: Instant,
) -> Result<(), OwnedFailure> {
    let (approved, owned) = check_owned(approved_id, owned_id, operation, false)?;
    let refuse = |failure: Failure| OwnedFailure::Owned(failure);
    let owned_hwnd = HWND(owned.identity.hwnd as *mut std::ffi::c_void);
    let owned_bounds =
        bounds(owned_hwnd).map_err(|_| refuse(Failure::Fatal(owned_window_closed())))?;
    owned
        .validate_window_bounds(owned_bounds, started)
        .map_err(refuse)?;
    let owned_facts =
        window_facts(owned_hwnd).map_err(|_| refuse(Failure::Fatal(owned_window_closed())))?;
    let foreground = desktop::foreground_window_handle();
    if foreground.is_invalid() {
        return Err(refuse(Failure::Recoverable(refused(
            RefusalCause::NotForeground,
            "no window holds the foreground right now; call focus_window with this target_ref to bring the window back",
        ))));
    }
    recoverable(cached_integrity(operation, foreground)).map_err(refuse)?;
    let foreground_facts = window_facts(foreground).map_err(|_| {
        refuse(Failure::Recoverable(refused(
            RefusalCause::NotForeground,
            "the foreground window cannot be identified; call focus_window to bring the window back",
        )))
    })?;
    if !accepts_owned(
        &owned_facts,
        &foreground_facts,
        owned_by(foreground, owned_hwnd),
    ) {
        return Err(refuse(Failure::Recoverable(describe_foreground(
            foreground_refusal(foreground_facts.pid, false, false),
            foreground,
            &approved,
            operation,
        ))));
    }
    if let Some(hit) = destination_hit(operation, point).map_err(refuse)?
        && !(hit.window_pid == owned_facts.pid
            && accepts_owned(
                &owned_facts,
                &hit.root,
                owned_by(HWND(hit.root.hwnd as *mut std::ffi::c_void), owned_hwnd),
            ))
    {
        return Err(refuse(Failure::Recoverable(destination_refusal(&hit))));
    }
    let after = desktop::foreground_window_handle();
    if after != foreground {
        let changed = || {
            refuse(Failure::Recoverable(refused(
                RefusalCause::ForegroundChanged,
                "foreground changed during target validation",
            )))
        };
        recoverable(cached_integrity(operation, after)).map_err(refuse)?;
        let after_facts = window_facts(after).map_err(|_| changed())?;
        if !accepts_owned(&owned_facts, &after_facts, owned_by(after, owned_hwnd)) {
            return Err(changed());
        }
    }
    arm(owned_id);
    Ok(())
}

/// Marks reference `id` as in use by a session, so capacity eviction keeps it.
fn arm(id: &str) {
    if let Some(reference) = REFERENCES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .iter_mut()
        .find(|reference| reference.id == id)
    {
        reference.armed = true;
    }
}

fn retire_reference(id: &str) {
    REFERENCES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .retain(|entry| entry.id != id);
}

/// Turns a validation result into the action's result. A fatal failure ends the session's
/// approval. A moved target keeps it: its reference adopts the new bounds, so the refusal
/// happens once, and the next action is checked against where the window is now.
fn conclude(
    control: &MutationControl,
    id: &str,
    result: Result<(), Failure>,
) -> Result<(), PlatformError> {
    match result {
        Ok(()) => Ok(()),
        Err(Failure::Recoverable(error)) => Err(error),
        Err(Failure::Moved { from, to }) => {
            adopt_bounds(
                &mut REFERENCES
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner),
                id,
                from,
                to,
                Instant::now(),
            );
            Err(moved())
        }
        Err(Failure::Fatal(error)) => {
            control.invalidate_target();
            Err(error)
        }
    }
}

/// Stores the bounds the approved window has now in its reference, and when, if the reference
/// still has the bounds this validation compared. A slower validation that read an older move
/// never replaces a newer one. Only the bounds change: the same validation found the identity
/// and the display layout unchanged.
fn adopt_bounds(
    references: &mut VecDeque<Reference>,
    id: &str,
    from: [i32; 4],
    to: [i32; 4],
    now: Instant,
) {
    if let Some(reference) = references
        .iter_mut()
        .find(|reference| reference.id == id && reference.bounds == from)
    {
        reference.bounds = to;
        reference.adopted = Some(now);
    }
}

fn moved() -> PlatformError {
    refused(
        RefusalCause::TargetMoved,
        "the target window moved or was resized since the last check, so input stopped before this event; observe it again and act with coordinates from the new screenshot",
    )
}

/// Validation for the second and later hops of `switch_virtual_desktop`. The first hop has
/// already passed `validate`, so the approved window was foreground and on the current desktop.
/// After a hop the approved window is on another desktop and a window of some other application
/// holds the foreground, so the current-desktop and same-process rules cannot apply again. Every
/// other check stays: cancellation and the session's target state, the unlocked Default input
/// desktop, the approved window being the same live window with unchanged display layout and
/// bounds (a move refuses the hop as it refuses any action), its integrity, and the integrity of
/// whatever window holds the foreground and keyboard focus, since the shortcut goes to it.
/// Anything unreadable refuses, so this fails closed.
pub(super) fn validate_after_switch(control: &MutationControl) -> Result<(), PlatformError> {
    let operation = super::input::DESKTOP_SWITCH_OPERATION;
    control.check(operation)?;
    control.check_target()?;
    let id = control
        .approved_target()
        .ok_or_else(|| invalid("an approved target reference is required"))?;
    conclude(
        control,
        &id,
        validate_switch_hop(&id, operation, control.started()),
    )
}

fn validate_switch_hop(id: &str, operation: &str, started: Instant) -> Result<(), Failure> {
    ensure_interactive_input_desktop(operation)?;
    let reference = lookup(id)?;
    let hwnd = HWND(reference.identity.hwnd as *mut std::ffi::c_void);
    let identity = cached_identity(hwnd)?;
    let current_bounds = bounds(hwnd)?;
    let displays = desktop::enumerate_displays()?;
    // Integrity before bounds: a target whose integrity cannot be verified ends the approval
    // even when it also moved, as in `validate_reference`.
    reference.validate_identity(&identity)?;
    reference.validate_display_layout(&displays)?;
    cached_integrity(operation, hwnd).map_err(Failure::Fatal)?;
    reference.validate_window_bounds(current_bounds, started)?;
    check_switch_foreground(
        desktop::foreground_window_handle,
        |window| privilege::ensure_window_integrity(operation, window),
        || {
            let gui = window::foreground_gui().map_err(|_| {
                refused(
                    RefusalCause::DestinationUnidentified,
                    "keyboard focus cannot be verified; observe again",
                )
            })?;
            Ok(gui.hwndFocus)
        },
    )
}

/// The decision about the window that receives a later switch shortcut. With no foreground
/// window the shortcut goes to the shell, which has nothing to check, and nothing else is read.
/// Otherwise the foreground window and the keyboard-focus window must have a readable, acceptable
/// integrity level, and a foreground that changed during the check is checked again.
fn check_switch_foreground(
    mut foreground: impl FnMut() -> HWND,
    mut integrity: impl FnMut(HWND) -> Result<(), PlatformError>,
    focus: impl FnOnce() -> Result<HWND, PlatformError>,
) -> Result<(), Failure> {
    let first = foreground();
    if first.is_invalid() {
        return Ok(());
    }
    recoverable(integrity(first))?;
    let focused = recoverable(focus())?;
    if !focused.is_invalid() {
        recoverable(integrity(focused))?;
    }
    let after = foreground();
    if after != first && !after.is_invalid() {
        recoverable(integrity(after))?;
    }
    Ok(())
}

fn validate_reference(
    id: &str,
    operation: &str,
    point: Option<windows::Win32::Foundation::POINT>,
    started: Instant,
) -> Result<(), Failure> {
    controlfreak_core::timing::time("check_input_desktop", || {
        ensure_interactive_input_desktop(operation)
    })?;
    let hwnd = HWND(lookup(id)?.identity.hwnd as *mut std::ffi::c_void);
    let current_identity = cached_identity(hwnd)?;
    let reference = lookup(id)?;
    if !window::exists(hwnd) || current_identity != reference.identity {
        retire_reference(id);
        return Err(Failure::Fatal(invalid(
            "window, process lifetime, owner, or desktop changed",
        )));
    }
    let foreground = desktop::foreground_window_handle();
    // Integrity is checked on the actual windows involved: the foreground window, which may be
    // a dialog or popup of the target's process rather than the target, and the target itself.
    // A problem with the foreground window only refuses this action (the target is unchanged and
    // the foreground can come back); a problem with the target itself ends the session.
    if foreground.is_invalid() {
        return Err(Failure::Recoverable(refused(
            RefusalCause::NotForeground,
            "no window holds the foreground right now; call focus_window to bring the target back",
        )));
    }
    controlfreak_core::timing::time("check_integrity", || {
        recoverable(cached_integrity(operation, foreground))?;
        cached_integrity(operation, hwnd).map_err(Failure::Fatal)
    })?;
    // A shell surface is on every virtual desktop and has no desktop query result to compare.
    if reference.identity.desktop != shell::ALL_DESKTOPS {
        let on_current = controlfreak_core::timing::time("check_virtual_desktop", || {
            desktop::with_virtual_desktops(|desktops| desktops.is_on_current(hwnd))
        })?
        .unwrap_or(false);
        if !on_current {
            return Err(Failure::Fatal(invalid(
                "approved target left the current desktop",
            )));
        }
    }
    let current_bounds = bounds(hwnd)?;
    let displays =
        controlfreak_core::timing::time("enumerate_displays", desktop::enumerate_displays)?;
    let target = window_facts(hwnd)?;
    let foreground_facts = recoverable(window_facts(foreground).map_err(|_| {
        refused(
            RefusalCause::NotForeground,
            "the foreground window cannot be identified; call focus_window to bring the target back",
        )
    }))?;
    let mut hit = destination_hit(operation, point)?;
    if let Some(hit) = &mut hit
        && reference.identity.app_frame_host
    {
        hit.hosted_pid = hosted_content_pid(hwnd);
    }
    reference.validate_unchanged(&current_identity, current_bounds, &displays, started)?;
    Reference::validate_destinations(&current_identity, &target, &foreground_facts, hit.as_ref())
        .map_err(|failure| match failure {
        Failure::Recoverable(error) => Failure::Recoverable(describe_foreground(
            error, foreground, &reference, operation,
        )),
        other => other,
    })?;
    // A final foreground read follows the slower process, COM, and display queries. If a window
    // appeared in between, it must pass the same integrity and process checks as the first.
    let after = desktop::foreground_window_handle();
    if after != foreground {
        recoverable(cached_integrity(operation, after))?;
        let after_facts = recoverable(window_facts(after).map_err(|_| {
            refused(
                RefusalCause::ForegroundChanged,
                "foreground changed during target validation",
            )
        }))?;
        if !accepts_same_process(&target, reference.identity.shell_host, &after_facts) {
            return Err(Failure::Recoverable(refused(
                RefusalCause::ForegroundChanged,
                "foreground changed during target validation",
            )));
        }
    }
    Ok(arm_if_foreground(id)?)
}

/// The window that would receive this action's input: the one under the pointer, or the one
/// with keyboard focus for keyboard operations, after its integrity check. `None` for operations
/// that deliver no input to a destination.
fn destination_hit(
    operation: &str,
    point: Option<windows::Win32::Foundation::POINT>,
) -> Result<Option<Hit>, Failure> {
    Ok(if let Some(point) = point {
        let hit = window::at_point(point).unwrap_or_default();
        recoverable(privilege::ensure_point_integrity(operation, point))?;
        Some(hit_facts(hit)?)
    } else if matches!(
        operation,
        "press_keys" | "type_text" | "switch_virtual_desktop"
    ) {
        let gui = window::foreground_gui().map_err(|_| {
            Failure::Recoverable(refused(
                RefusalCause::DestinationUnidentified,
                "keyboard focus cannot be verified; observe again",
            ))
        })?;
        recoverable(privilege::ensure_window_integrity(operation, gui.hwndFocus))?;
        Some(hit_facts(gui.hwndFocus)?)
    } else {
        None
    })
}

/// The window an input event would reach, as the root window and the process of the window itself.
/// A window that cannot be read is treated as belonging to a different process.
fn hit_facts(hit: HWND) -> Result<Hit, Failure> {
    let unreadable = || {
        Failure::Recoverable(refused(
            RefusalCause::DestinationUnidentified,
            "the input destination window cannot be identified; observe again",
        ))
    };
    if hit.is_invalid() {
        return Err(unreadable());
    }
    let root = window::root(hit).unwrap_or(hit);
    let hit = window_facts(hit).map_err(|_| unreadable())?;
    let root = window_facts(root).map_err(|_| unreadable())?;
    Ok(Hit {
        root,
        window_pid: hit.pid,
        hosted_pid: None,
    })
}

/// The process of the content window a packaged app hosts inside `frame`, if it has one.
fn hosted_content_pid(frame: HWND) -> Option<u32> {
    let content = window::child_of_class(frame, shell::CORE_WINDOW_CLASS)?;
    let (_, pid) = window::thread_and_process(content);
    (pid != 0).then_some(pid)
}

/// Identity and integrity facts that cannot change within one input lock's scope in a way the
/// per-frame checks would not catch. Validation runs for every frame of a timed move and every
/// batch of typed text, and each identity query opens the process and asks the shell's virtual
/// desktop manager, so those two results are reused for a short time inside one input lock.
/// Foreground, hit-window, desktop-membership, bounds and display checks are never cached.
const SCOPE_TTL: Duration = Duration::from_millis(250);

#[derive(Default)]
struct ScopeCache {
    /// An action addressed to an owned window checks two windows, so this keeps more than one.
    identities: Vec<(usize, Identity, Instant)>,
    integrity: Vec<(usize, u32, Instant)>,
    /// Pairs of approved and addressed processes whose standing passed.
    standing: Vec<(u32, u32, Instant)>,
}

impl ScopeCache {
    fn fresh(at: Instant, now: Instant) -> bool {
        now.saturating_duration_since(at) < SCOPE_TTL
    }

    fn identity(&self, hwnd: usize, now: Instant) -> Option<Identity> {
        self.identities
            .iter()
            .find(|(cached, _, at)| *cached == hwnd && Self::fresh(*at, now))
            .map(|(_, identity, _)| identity.clone())
    }

    fn remember_identity(&mut self, hwnd: usize, identity: Identity, now: Instant) {
        self.identities
            .retain(|(cached, _, at)| *cached != hwnd && Self::fresh(*at, now));
        self.identities.push((hwnd, identity, now));
    }

    fn standing_verified(&self, approved: u32, owned: u32, now: Instant) -> bool {
        self.standing
            .iter()
            .any(|(a, b, at)| *a == approved && *b == owned && Self::fresh(*at, now))
    }

    fn remember_standing(&mut self, approved: u32, owned: u32, now: Instant) {
        self.standing.retain(|(_, _, at)| Self::fresh(*at, now));
        self.standing.push((approved, owned, now));
    }

    fn integrity_verified(&self, hwnd: usize, pid: u32, now: Instant) -> bool {
        self.integrity
            .iter()
            .any(|(cached, owner, at)| *cached == hwnd && *owner == pid && Self::fresh(*at, now))
    }

    fn remember_integrity(&mut self, hwnd: usize, pid: u32, now: Instant) {
        self.integrity.retain(|(_, _, at)| Self::fresh(*at, now));
        self.integrity.push((hwnd, pid, now));
    }
}

thread_local! {
    static SCOPE: RefCell<Option<ScopeCache>> = const { RefCell::new(None) };
}

/// Enables the validation cache on this thread until dropped. Held by the input lock, so the
/// cache never outlives one action's exclusive use of the desktop and is never shared by threads.
pub(super) struct ValidationScope;

impl ValidationScope {
    pub(super) fn enter() -> Self {
        SCOPE.with(|scope| *scope.borrow_mut() = Some(ScopeCache::default()));
        Self
    }
}

impl Drop for ValidationScope {
    fn drop(&mut self) {
        SCOPE.with(|scope| *scope.borrow_mut() = None);
    }
}

fn cached_identity(hwnd: HWND) -> Result<Identity, PlatformError> {
    let now = Instant::now();
    let key = hwnd.0 as usize;
    if let Some(identity) = SCOPE.with(|scope| {
        scope
            .borrow()
            .as_ref()
            .and_then(|cache| cache.identity(key, now))
    }) {
        return Ok(identity);
    }
    let identity = identity(hwnd)?;
    SCOPE.with(|scope| {
        if let Some(cache) = scope.borrow_mut().as_mut() {
            cache.remember_identity(key, identity.clone(), now);
        }
    });
    Ok(identity)
}

/// `privilege::ensure_window_integrity`, remembered per window and process within a scope.
/// Only a pass is remembered; a refusal is always recomputed.
fn cached_integrity(operation: &str, hwnd: HWND) -> Result<(), PlatformError> {
    let now = Instant::now();
    let key = hwnd.0 as usize;
    let (_, pid) = window::thread_and_process(hwnd);
    if pid != 0
        && SCOPE.with(|scope| {
            scope
                .borrow()
                .as_ref()
                .is_some_and(|cache| cache.integrity_verified(key, pid, now))
        })
    {
        return Ok(());
    }
    privilege::ensure_window_integrity(operation, hwnd)?;
    if pid != 0 {
        SCOPE.with(|scope| {
            if let Some(cache) = scope.borrow_mut().as_mut() {
                cache.remember_integrity(key, pid, now);
            }
        });
    }
    Ok(())
}

/// The foreground rule of semantic actions, after `validate`: the window the action addresses
/// (the approved one, or a window it owns) itself holds the foreground and is not minimized. A
/// dialog or popup of its process in front, which pointer input accepts, is refused: a semantic
/// action has no hit test to confirm what the user sees, so it acts only on the window that is
/// in front. The session is kept.
pub(super) fn ensure_target_in_front(control: &MutationControl) -> Result<(), PlatformError> {
    let id = control
        .input_target()
        .ok_or_else(|| invalid("an approved target reference is required"))?;
    let hwnd = HWND(lookup(&id)?.identity.hwnd as *mut std::ffi::c_void);
    // A stale handle reads as not minimized and is then refused by the foreground comparison or
    // the identity checks.
    if window::is_minimized(hwnd) || desktop::foreground_window_handle() != hwnd {
        return Err(refused(
            RefusalCause::NotForeground,
            "a semantic action needs the window it names itself in the foreground and not minimized; call focus_window on it",
        ));
    }
    Ok(())
}

/// Screen bounds of the window this action's input goes to (see `MutationControl::input_target`),
/// as observed when its reference was issued or last validated.
pub(super) fn target_window_bounds(
    control: &MutationControl,
) -> Option<controlfreak_core::DisplayBounds> {
    let reference = lookup(&control.input_target()?).ok()?;
    let [left, top, right, bottom] = reference.bounds;
    Some(controlfreak_core::DisplayBounds {
        left,
        top,
        width: u32::try_from(right.checked_sub(left)?).ok()?,
        height: u32::try_from(bottom.checked_sub(top)?).ok()?,
    })
}

/// Process ID of the window this action's input goes to, from its reference; `None` without one
/// or once its reference is gone.
pub(super) fn target_process_id(control: &MutationControl) -> Option<u32> {
    lookup(&control.input_target()?)
        .ok()
        .map(|reference| reference.identity.pid)
}

/// Window handle of the window this action's input goes to, from its reference; `None` without
/// one or once its reference is gone. The handle is not revalidated, so use it only to locate
/// the window, never to send it input.
pub(super) fn target_window_handle(control: &MutationControl) -> Option<HWND> {
    lookup(&control.input_target()?)
        .ok()
        .map(|reference| HWND(reference.identity.hwnd as *mut std::ffi::c_void))
}

/// Records after an action whether the window it addressed, or a window that may stand in for
/// it, still holds the foreground. An approved target that is gone or changed identity ends the
/// session's approval; a target that merely lost the foreground to another process does not,
/// because the next action checks the live foreground again. An addressed owned window that is
/// gone, for example a dialog that the last key closed, only means it did not remain in front.
pub(super) fn evidence(control: &MutationControl) {
    let approved = control.approved_target();
    let intact = approved.as_deref().is_some_and(|id| resolve(id).is_ok());
    let remained = intact
        && match control.addressed_target() {
            Some(owned) => {
                resolve(&owned).is_ok()
                    && lookup(&owned)
                        .is_ok_and(|reference| foreground_serves(&reference.identity, true))
            }
            None => approved
                .as_deref()
                .and_then(|id| lookup(id).ok())
                .is_some_and(|reference| foreground_serves(&reference.identity, false)),
        };
    control.target_foreground(remained);
    if !intact {
        control.invalidate_target();
    }
}

/// The `click_text` check on the screen read: an observation that does not belong to the target
/// generation is a retryable refusal, not a change of the target. The foreground or the window
/// set moved while the screen was read, or the window in front cannot be identified; the session
/// stays valid. `target` is the window the click addresses, `owned` whether it is a window the
/// approved one owns.
pub(super) fn ensure_observation_matches(
    target: Option<&str>,
    owned: bool,
    observed: Option<&str>,
) -> Result<(), PlatformError> {
    if target.is_some_and(|target| observation_matches_target(target, owned, observed)) {
        return Ok(());
    }
    Err(refused(
        RefusalCause::ObservationStale,
        "the foreground or the window set changed while the screen was read, or the window in front cannot be identified, so the text may belong to another window; call click_text again",
    ))
}

/// Whether an observation's `target_ref` names the target or a window that may stand in for it
/// (see `window_serves_target`) that was in front during the observation.
fn observation_matches_target(target: &str, owned: bool, observed: Option<&str>) -> bool {
    let Some(observed) = observed else {
        return false;
    };
    if observed == target {
        return true;
    }
    lookup(observed).is_ok_and(|observed| {
        window_serves_target(
            target,
            owned,
            HWND(observed.identity.hwnd as *mut std::ffi::c_void),
        )
    })
}

/// Counts foreground changes, window destruction and desktop switches. Equal values at two
/// moments mean none of those happened between them.
pub(super) fn observation_generation() -> u64 {
    OBSERVATION_GENERATION.load(Ordering::Acquire)
}

pub(super) fn observe() -> Option<(String, u64)> {
    let generation = OBSERVATION_GENERATION.load(Ordering::Acquire);
    Some((issue(desktop::foreground_window_handle()).ok()?, generation))
}

pub(super) fn finish_observation(before: Option<(String, u64)>) -> Option<String> {
    let before = before?;
    let after = observe()?;
    (before == after).then_some(before.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_owner_queries_accept_unowned_and_owned_fixture_windows() {
        use controlfreak_win32::testing::HiddenWindow;
        let create = |owner| HiddenWindow::new("ControlFreak target fixture", owner);
        let parent = create(None);
        assert!(window_owner(parent.0).unwrap().is_invalid());
        let owned = create(Some(parent.0));
        assert_eq!(window_owner(owned.0).unwrap(), parent.0);
    }

    #[test]
    fn hosted_content_pid_finds_only_a_direct_child_of_the_content_class_in_fixture_windows() {
        use controlfreak_win32::testing::{HiddenWindow, PlainClass};
        let core = PlainClass::register(shell::CORE_WINDOW_CLASS);
        let top = || HiddenWindow::new("ControlFreak hosted-content fixture", None);
        let frame = top();
        assert_eq!(hosted_content_pid(frame.0), None);
        // A window of the content class that is not inside the frame is not found.
        let other_frame = top();
        let elsewhere = HiddenWindow::child_of_class(&core, other_frame.0);
        assert_eq!(hosted_content_pid(frame.0), None);
        // Only a direct child counts, not a deeper descendant.
        let wrapper = HiddenWindow::child(frame.0);
        let nested = HiddenWindow::child_of_class(&core, wrapper.0);
        assert_eq!(hosted_content_pid(frame.0), None);
        let content = HiddenWindow::child_of_class(&core, frame.0);
        assert_eq!(hosted_content_pid(frame.0), Some(std::process::id()));
        assert_eq!(hosted_content_pid(other_frame.0), Some(std::process::id()));
        // The class goes last, once it has no windows.
        drop((content, nested, wrapper, elsewhere, other_frame, frame));
    }

    fn reference() -> Reference {
        Reference {
            id: "synthetic-reference".into(),
            identity: Identity {
                hwnd: 1,
                pid: 2,
                thread: 3,
                created: 4,
                owner: 0,
                class: "fixture".into(),
                desktop: "desktop-a".into(),
                shell_host: false,
                app_frame_host: false,
            },
            bounds: [-1920, -200, -920, 800],
            displays: vec![],
            adopted: None,
            issued: Instant::now(),
            armed: false,
        }
    }

    fn added_display() -> DisplayInfo {
        DisplayInfo {
            id: "new".into(),
            name: "synthetic".into(),
            bounds: controlfreak_core::DisplayBounds {
                left: 0,
                top: 0,
                width: 100,
                height: 100,
            },
            is_primary: true,
        }
    }

    #[test]
    fn refuses_restarts_reused_handles_ownership_desktop_and_display_changes() {
        let expected = reference();
        for change in 0..8 {
            for also_moved in [false, true] {
                let mut current = expected.clone();
                match change {
                    0 => current.identity.hwnd += 1,
                    1 => current.identity.pid += 1,
                    2 => current.identity.created += 1,
                    3 => current.identity.thread += 1,
                    4 => current.identity.owner += 1,
                    5 => current.identity.class = "replacement".into(),
                    6 => current.identity.desktop = "desktop-b".into(),
                    _ => current.displays.push(added_display()),
                }
                if also_moved {
                    current.bounds[2] += 40;
                }
                // Every one of these is permanent, and a move at the same time does not soften
                // it: the session's target is gone, or the display layout changed.
                assert!(
                    matches!(
                        expected.validate_unchanged(
                            &current.identity,
                            current.bounds,
                            &current.displays,
                            Instant::now()
                        ),
                        Err(Failure::Fatal(_))
                    ),
                    "change {change}, moved {also_moved}"
                );
            }
        }
    }

    #[test]
    fn a_moved_or_resized_target_is_refused_once_and_keeps_its_reference() {
        let approved = reference();
        for change in 0..4 {
            let mut bounds = approved.bounds;
            bounds[change] += 25;
            assert!(
                matches!(
                    approved.validate_unchanged(
                        &approved.identity,
                        bounds,
                        &approved.displays,
                        Instant::now()
                    ),
                    Err(Failure::Moved { from, to }) if from == approved.bounds && to == bounds
                ),
                "edge {change}"
            );
        }

        // An observation after the move renews the same reference and leaves its bounds alone,
        // so the session's `target_ref` stays valid and the move is still refused once.
        let mut new_bounds = approved.bounds;
        new_bounds[0] -= 300;
        new_bounds[2] += 200;
        let mut references = VecDeque::from([approved.clone()]);
        assert_eq!(
            refresh_reference(
                &mut references,
                &approved.identity,
                &approved.displays,
                Instant::now()
            ),
            Some(approved.id.clone())
        );
        assert_eq!(
            references.len(),
            1,
            "no second reference for the new bounds"
        );
        assert_eq!(references[0].bounds, approved.bounds);
        let adopted_at = Instant::now();
        let queued = adopted_at.checked_sub(Duration::from_millis(5)).unwrap();
        let next = adopted_at + Duration::from_millis(5);
        let check = |reference: &Reference, started: Instant| {
            reference.validate_unchanged(
                &approved.identity,
                new_bounds,
                &approved.displays,
                started,
            )
        };
        assert!(matches!(
            check(&references[0], queued),
            Err(Failure::Moved { from, to }) if from == approved.bounds && to == new_bounds
        ));
        adopt_bounds(
            &mut references,
            &approved.id,
            approved.bounds,
            new_bounds,
            adopted_at,
        );
        adopt_bounds(&mut references, "unknown", approved.bounds, [0; 4], next);
        // A slower validation that read an older move does not replace this one.
        adopt_bounds(&mut references, &approved.id, approved.bounds, [0; 4], next);
        let adopted = &references[0];
        assert!(
            adopted.identity == approved.identity,
            "identity is never adopted"
        );
        assert_eq!(adopted.displays, approved.displays);
        assert_eq!(adopted.bounds, new_bounds);
        assert_eq!(adopted.adopted, Some(adopted_at));
        // An operation that began before the adoption, queued behind the one that found the
        // move, may hold old coordinates: it is refused too, and the session is kept.
        match check(adopted, queued) {
            Err(Failure::Recoverable(error)) => {
                assert_eq!(error.reason_code(), Some("target_moved"));
            }
            other => panic!("a queued operation must be refused as moved: {other:?}"),
        }
        // The next operation at the new bounds passes: the refusal happened once.
        assert!(check(adopted, next).is_ok());

        let error = moved();
        assert_eq!(error.reason_code(), Some("target_moved"));
        assert!(error.retryable());
    }

    #[test]
    fn a_later_switch_hop_refuses_a_move_and_still_ends_on_identity_or_display_layout() {
        let expected = reference();
        assert!(
            expected
                .validate_unchanged(
                    &expected.identity,
                    expected.bounds,
                    &expected.displays,
                    Instant::now()
                )
                .is_ok()
        );
        let mut moved = expected.bounds;
        moved[0] += 1;
        let mut other = expected.identity.clone();
        other.created += 1;
        let layout = [added_display()];
        assert!(matches!(
            expected.validate_unchanged(&expected.identity, moved, &expected.displays, Instant::now()),
            Err(Failure::Moved { to, .. }) if to == moved
        ));
        for result in [
            expected.validate_unchanged(
                &other,
                expected.bounds,
                &expected.displays,
                Instant::now(),
            ),
            expected.validate_unchanged(&other, moved, &expected.displays, Instant::now()),
            expected.validate_unchanged(
                &expected.identity,
                expected.bounds,
                &layout,
                Instant::now(),
            ),
            expected.validate_unchanged(&expected.identity, moved, &layout, Instant::now()),
        ] {
            assert!(matches!(result, Err(Failure::Fatal(_))));
        }
    }

    fn window(value: isize) -> HWND {
        HWND(value as *mut std::ffi::c_void)
    }

    fn denied() -> PlatformError {
        refused(RefusalCause::DestinationUnidentified, "synthetic")
    }

    #[test]
    fn a_later_switch_hop_checks_the_foreground_focus_and_a_foreground_that_changed() {
        let none = window(0);
        let accept = |_: HWND| Ok(());
        let sequence = |values: Vec<HWND>| {
            let mut values = values.into_iter();
            move || values.next().unwrap_or(none)
        };

        // A foreign foreground of acceptable integrity is allowed, with or without focus.
        assert!(
            check_switch_foreground(sequence(vec![window(9), window(9)]), accept, || Ok(window(
                10
            )))
            .is_ok()
        );
        assert!(
            check_switch_foreground(sequence(vec![window(9), window(9)]), accept, || Ok(none))
                .is_ok()
        );
        // No foreground window: the shortcut goes to the shell and nothing else is queried.
        assert!(
            check_switch_foreground(sequence(vec![none]), accept, || panic!("no focus query"))
                .is_ok()
        );
        // Higher or unreadable integrity of any window involved refuses without ending approval.
        for bad in [9, 10, 11] {
            let result = check_switch_foreground(
                sequence(vec![window(9), window(11)]),
                |handle| {
                    if handle == window(bad) {
                        Err(denied())
                    } else {
                        Ok(())
                    }
                },
                || Ok(window(10)),
            );
            assert!(matches!(result, Err(Failure::Recoverable(_))), "{bad}");
        }
        // A focus query that fails refuses.
        assert!(matches!(
            check_switch_foreground(sequence(vec![window(9)]), accept, || Err(denied())),
            Err(Failure::Recoverable(_))
        ));
        // A foreground that changed to a window gone by the final read is not a refusal.
        assert!(
            check_switch_foreground(sequence(vec![window(9), none]), accept, || Ok(none)).is_ok()
        );
    }

    #[test]
    fn fresh_observations_renew_and_promote_only_compatible_references() {
        let observed = reference();
        let fresh = (observed.issued + REFERENCE_TTL)
            .checked_sub(Duration::from_millis(1))
            .unwrap();
        let mut cached = VecDeque::from([observed.clone()]);
        for index in 1..MAX_REFERENCES {
            let mut other = reference();
            other.id = format!("other-{index}");
            other.identity.hwnd = index + 1;
            cached.push_back(other);
        }
        assert_eq!(
            refresh_reference(&mut cached, &observed.identity, &[], fresh),
            Some(observed.id.clone())
        );
        // The next capacity eviction must discard an older observation, not the renewed one.
        cached.pop_front();
        assert_eq!(cached.back().unwrap().id, observed.id);
        assert_eq!(cached.back().unwrap().issued, fresh);
        // Another display layout is not compatible; nothing is renewed.
        assert!(
            refresh_reference(
                &mut cached,
                &observed.identity,
                &[added_display()],
                fresh + Duration::from_secs(1)
            )
            .is_none()
        );
        assert_eq!(cached.back().unwrap().issued, fresh);
    }

    #[test]
    fn capacity_eviction_keeps_armed_references() {
        let mut approved = reference();
        approved.armed = true;
        let mut cached = VecDeque::from([approved]);
        for index in 1..MAX_REFERENCES {
            let mut other = reference();
            other.id = format!("other-{index}");
            cached.push_back(other);
        }
        evict_for_capacity(&mut cached);
        assert_eq!(cached.len(), MAX_REFERENCES - 1);
        assert_eq!(cached[0].id, "synthetic-reference");
        assert_eq!(cached[1].id, "other-2");

        // Only a cache made entirely of armed references falls back to the oldest entry.
        cached.push_back(reference());
        for reference in &mut cached {
            reference.armed = true;
        }
        evict_for_capacity(&mut cached);
        assert_eq!(cached[0].id, "other-2");
    }

    /// Window `hwnd` of process `pid`, unowned unless `root_owner` says otherwise.
    fn facts(hwnd: usize, pid: u32, class: &str, root_owner: usize) -> WindowFacts {
        WindowFacts {
            hwnd,
            pid,
            class: class.into(),
            root_owner,
        }
    }

    /// The approved target of `reference()`: window 1 of process 2, unowned.
    fn target_facts() -> WindowFacts {
        facts(1, 2, "fixture", 1)
    }

    fn hit(root: WindowFacts, window_pid: u32) -> Hit {
        Hit {
            root,
            window_pid,
            hosted_pid: None,
        }
    }

    fn check(foreground: &WindowFacts, point: Option<&Hit>) -> Result<(), Failure> {
        let expected = reference();
        Reference::validate_destinations(&expected.identity, &target_facts(), foreground, point)
    }

    fn assert_recoverable(result: Result<(), Failure>, expect: &str) {
        match result {
            Err(Failure::Recoverable(error)) => {
                assert!(error.to_string().contains(expect), "{error}");
            }
            Err(Failure::Fatal(error)) => {
                panic!("expected a recoverable refusal, got fatal: {error}")
            }
            Err(Failure::Moved { to, .. }) => {
                panic!("expected a recoverable refusal, got a move to {to:?}")
            }
            Ok(()) => panic!("expected a refusal"),
        }
    }

    #[test]
    fn the_target_and_its_own_process_may_hold_the_foreground() {
        let target = target_facts();
        check(&target, None).unwrap();
        // An owned dialog, a popup menu and a drop-down of the same process.
        for window in [
            facts(10, 2, "#32770", 1),
            facts(11, 2, POPUP_MENU_CLASS, 11),
            facts(12, 2, "ComboLBox", 12),
        ] {
            check(&window, None).unwrap();
        }
    }

    #[test]
    fn another_process_never_holds_the_foreground_whatever_it_looks_like() {
        for window in [
            facts(99, 3, "fixture", 99),
            // Same class and an owner chain that reaches the target: still another process.
            facts(98, 3, "fixture", 1),
            facts(97, 3, POPUP_MENU_CLASS, 1),
        ] {
            assert_recoverable(check(&window, None), "not in the foreground");
        }
    }

    #[test]
    fn a_named_window_that_closed_costs_the_action_not_the_session() {
        let closed = || invalid("unknown, expired, or destroyed target reference");
        let named = for_named_window("target-a", "target-b", closed());
        assert_eq!(
            named.reason_code(),
            Some("owned_window_closed"),
            "{named:?}"
        );
        let approved = for_named_window("target-a", "target-a", closed());
        assert_eq!(
            approved.reason_code(),
            Some("target_changed"),
            "{approved:?}"
        );
    }

    #[test]
    fn an_owned_window_without_a_desktop_of_its_own_is_on_its_owners() {
        // An identity records a desktop as the GUID's debug form.
        assert_eq!(format!("{:?}", GUID::zeroed()), UNTRACKED_DESKTOP);
        let owner = "6F2B1C3A-0000-0000-0000-000000000001";
        assert!(on_owner_desktop(owner, owner));
        assert!(on_owner_desktop(UNTRACKED_DESKTOP, owner));
        assert!(!on_owner_desktop(
            "6F2B1C3A-0000-0000-0000-000000000002",
            owner
        ));
    }

    #[test]
    fn a_foreign_foreground_refusal_says_whether_the_session_can_address_it() {
        let refusal = |owned, addressable| match foreground_refusal(98, owned, addressable) {
            PlatformError::TargetRefused {
                cause: RefusalCause::NotForeground,
                foreground: Some(holder),
                reason,
            } => {
                assert_eq!(holder.process_id, 98);
                assert_eq!(
                    (holder.owned_by_target, holder.addressable),
                    (owned, addressable)
                );
                reason
            }
            other => panic!("unexpected refusal {other:?}"),
        };
        // A file dialog the target opened from a helper process: name it in the same session.
        let reason = refusal(true, true);
        assert!(
            reason.contains("error.details.foreground.target_ref"),
            "{reason}"
        );
        assert!(reason.contains("same session"), "{reason}");
        // Owned, but at another integrity level, with UI Access or on another desktop.
        let reason = refusal(true, false);
        assert!(reason.contains("cannot send it input"), "{reason}");
        // An unrelated window: focus_window brings the target back.
        let reason = refusal(false, false);
        assert!(reason.contains("focus_window"), "{reason}");
    }

    #[test]
    fn only_a_failure_of_the_approved_window_ends_the_session_of_an_owned_action() {
        let refusals = || {
            [
                Failure::Fatal(owned_window_closed()),
                Failure::Fatal(not_owned("synthetic")),
                Failure::Recoverable(refused(RefusalCause::NotForeground, "synthetic")),
                Failure::Moved {
                    from: [0; 4],
                    to: [1; 4],
                },
            ]
        };
        for failure in refusals() {
            let control = MutationControl::default();
            let result = conclude_owned(
                &control,
                "unknown-approved",
                "unknown-owned",
                Err(OwnedFailure::Owned(failure)),
            );
            assert!(result.is_err());
            control
                .check_target()
                .expect("a failure of the named window keeps the session");
        }
        let control = MutationControl::default();
        let result = conclude_owned(
            &control,
            "unknown-approved",
            "unknown-owned",
            Err(OwnedFailure::Approved(Failure::Fatal(invalid("synthetic")))),
        );
        assert!(result.is_err());
        assert!(
            control.check_target().is_err(),
            "the approved window changed"
        );
        assert!(conclude_owned(&control, "a", "b", Ok(())).is_ok());
        assert_eq!(
            owned_window_closed().reason_code(),
            Some("owned_window_closed")
        );
        assert_eq!(not_owned("x").reason_code(), Some("not_owned_window"));
    }

    /// An owner table for `owner_chain_reaches`: `(window, owner)` pairs, with no entry for a window
    /// without an owner.
    fn walk(owners: &[(usize, usize)], window: usize, ancestor: usize) -> bool {
        owner_chain_reaches(window, ancestor, |hwnd| {
            owners
                .iter()
                .find(|(window, _)| *window == hwnd)
                .map(|(_, owner)| *owner)
        })
    }

    #[test]
    fn the_owner_walk_finds_direct_and_distant_owners_and_never_siblings() {
        // 1 is the approved window. 2 is its dialog, 3 a dialog of that dialog, and 4 shares 2's
        // owner without being owned by 2. 5 is unowned.
        let owners = [(2, 1), (3, 2), (4, 1)];
        assert!(walk(&owners, 2, 1), "a direct owner");
        assert!(walk(&owners, 3, 1), "through two owners");
        assert!(walk(&owners, 3, 2));
        assert!(!walk(&owners, 4, 2), "a sibling is not owned");
        assert!(!walk(&owners, 2, 4));
        assert!(!walk(&owners, 5, 1), "an unowned window");
        assert!(!walk(&owners, 1, 1), "a window does not own itself");
        assert!(!walk(&owners, 1, 2), "the owner is not owned by its dialog");
    }

    #[test]
    fn the_owner_walk_is_bounded_and_survives_cycles() {
        // Owners can change while the walk runs, so a chain can loop.
        let cycle = [(2, 3), (3, 4), (4, 2)];
        assert!(!walk(&cycle, 2, 1));
        assert!(
            walk(&cycle, 2, 4),
            "an owner before the loop closes is found"
        );
        let back_to_start = [(2, 2)];
        assert!(!walk(&back_to_start, 2, 1));
        // A chain longer than the bound does not reach its top.
        let long: Vec<_> = (2..=MAX_OWNERS + 3)
            .map(|window| (window, window + 1))
            .collect();
        assert!(
            walk(&long, 2, MAX_OWNERS + 1),
            "the last owner within the bound"
        );
        assert!(!walk(&long, 2, MAX_OWNERS + 4), "past the bound");
        // Calls stop at the bound, too.
        let mut calls = 0;
        assert!(!owner_chain_reaches(2, 1, |hwnd| {
            calls += 1;
            Some(hwnd + 1)
        }));
        assert_eq!(calls, MAX_OWNERS);
    }

    #[test]
    fn an_addressed_owned_window_accepts_only_itself_its_own_dialogs_and_its_menus() {
        // The addressed dialog is window 20 of process 9, owned by the approved window 1.
        let owned = facts(20, 9, "#32770", 1);
        assert!(accepts_owned(&owned, &owned, false));
        // A confirmation that the dialog opens, in its process.
        assert!(accepts_owned(&owned, &facts(21, 9, "#32770", 1), true));
        // A popup menu of its process.
        assert!(accepts_owned(
            &owned,
            &facts(22, 9, POPUP_MENU_CLASS, 22),
            false
        ));
        // A sibling: the same process and root owner, not owned by the dialog.
        assert!(!accepts_owned(&owned, &facts(23, 9, "#32770", 1), false));
        // The approved window and its process, and another process the dialog owns.
        assert!(!accepts_owned(&owned, &target_facts(), false));
        assert!(!accepts_owned(&owned, &facts(24, 2, "#32770", 1), true));
        assert!(!accepts_owned(&owned, &facts(25, 7, "#32770", 1), true));
    }

    #[test]
    fn pointer_destinations_in_the_target_process_are_accepted_and_others_refused() {
        let target = target_facts();
        // The target itself, its dialog, and a popup menu opened by the target.
        for root in [
            facts(1, 2, "fixture", 1),
            facts(10, 2, "#32770", 1),
            facts(11, 2, POPUP_MENU_CLASS, 11),
        ] {
            check(&target, Some(&hit(root, 2))).unwrap();
        }
        // A foreign root window, even with the target in front.
        assert_recoverable(
            check(&target, Some(&hit(facts(99, 3, "fixture", 99), 3))),
            "different process",
        );
        // A foreign child embedded in a window of the target's process.
        assert_recoverable(
            check(&target, Some(&hit(facts(1, 2, "fixture", 1), 3))),
            "different process",
        );
        // A same-process dialog is no use if the foreground belongs to another process.
        assert_recoverable(
            check(
                &facts(99, 3, "fixture", 99),
                Some(&hit(facts(10, 2, "#32770", 1), 2)),
            ),
            "not in the foreground",
        );
    }

    fn assert_refused_with(result: Result<(), Failure>, expected: RefusalCause) {
        match result {
            Err(Failure::Recoverable(PlatformError::TargetRefused { cause, .. })) => {
                assert_eq!(cause, expected);
                assert_eq!(
                    PlatformError::refused(cause, "").retryable(),
                    expected != RefusalCause::OwnIndicator
                );
            }
            other => panic!("expected a typed refusal, got {other:?}"),
        }
    }

    #[test]
    fn recoverable_refusals_say_why_as_data() {
        let target = target_facts();
        assert_refused_with(
            check(&facts(99, 3, "fixture", 99), None),
            RefusalCause::NotForeground,
        );
        assert_refused_with(
            check(&target, Some(&hit(facts(99, 3, "fixture", 99), 3))),
            RefusalCause::ForeignDestination,
        );
        // A point under ControlFreak's own Stop button is named as such.
        let own = std::process::id();
        assert_refused_with(
            check(&target, Some(&hit(facts(77, own, "Stop", 77), own))),
            RefusalCause::OwnIndicator,
        );
    }

    #[test]
    fn an_unreadable_image_is_treated_as_a_shared_host() {
        let windows = Some(r"C:\Windows");
        assert!(is_shared_host(None, windows));
        assert!(is_shared_host(Some(r"C:\Windows\explorer.exe"), None));
        assert!(is_shared_host(
            Some(r"C:\Windows\System32\ApplicationFrameHost.exe"),
            windows
        ));
        assert!(!is_shared_host(Some(r"C:\Tools\app.exe"), windows));
    }

    #[test]
    fn a_shared_host_target_does_not_accept_another_window_of_the_host_process() {
        // Two packaged-app frames of one host process: only the owner chain is the same app.
        let target = target_facts();
        assert!(accepts_same_process(
            &target,
            false,
            &facts(5, 2, "Frame", 5)
        ));
        assert!(!accepts_same_process(
            &target,
            true,
            &facts(5, 2, "Frame", 5)
        ));
        assert!(accepts_same_process(
            &target,
            true,
            &facts(6, 2, "#32770", 1)
        ));
    }

    #[test]
    fn losing_the_foreground_is_recoverable_and_a_changed_window_is_not() {
        let expected = reference();
        let foreign = facts(99, 3, "other", 99);
        assert_recoverable(check(&foreign, None), "focus_window");
        // The same reference passes again once the target is back in front.
        check(&target_facts(), None).unwrap();
        // A change of the window itself stays fatal even with the target in front.
        let mut other = expected.identity.clone();
        other.pid += 1;
        assert!(matches!(
            expected.validate_unchanged(&other, expected.bounds, &[], Instant::now()),
            Err(Failure::Fatal(_))
        ));
    }

    #[test]
    fn a_packaged_app_frame_accepts_its_own_hosted_content_window_and_nothing_else() {
        // Frame window 1 runs in ApplicationFrameHost (process 2); its content window belongs to
        // the app (process 9). Another app's content (process 8) sits in another frame.
        let mut frame = reference();
        frame.identity.shell_host = true;
        frame.identity.app_frame_host = true;
        let target = facts(1, 2, "ApplicationFrameWindow", 1);
        let run = |frame_host: bool, point: Hit| {
            let mut frame = frame.clone();
            frame.identity.app_frame_host = frame_host;
            Reference::validate_destinations(&frame.identity, &target, &target, Some(&point))
        };
        let content = |window_pid: u32, root: &WindowFacts, hosted: Option<u32>| Hit {
            root: root.clone(),
            window_pid,
            hosted_pid: hosted,
        };
        // The frame's own content window, and the frame itself, receive input.
        run(true, content(9, &target, Some(9))).unwrap();
        run(true, content(2, &target, Some(9))).unwrap();
        // A process that is not the hosted app's is refused, as is a hosted pid for a window in
        // another frame, and a frame whose hosted content cannot be found.
        let other_frame = facts(60, 2, "ApplicationFrameWindow", 60);
        assert_recoverable(run(true, content(8, &target, Some(9))), "different process");
        assert_recoverable(
            run(true, content(9, &other_frame, Some(9))),
            "different process",
        );
        assert_recoverable(run(true, content(9, &target, None)), "different process");
        // Without the frame-host identity the same facts are refused: a hosted pid alone never
        // widens the rule for an ordinary target.
        assert_recoverable(
            run(false, content(9, &target, Some(9))),
            "different process",
        );
    }

    #[test]
    fn a_shell_hosted_target_does_not_approve_the_rest_of_the_shell() {
        // File Explorer window 1 and the taskbar share explorer.exe (process 2).
        let mut explorer = reference();
        explorer.identity.shell_host = true;
        let target = facts(1, 2, "CabinetWClass", 1);
        let taskbar = facts(50, 2, "Shell_TrayWnd", 50);
        let other_folder = facts(51, 2, "CabinetWClass", 51);
        let desktop = facts(52, 2, "WorkerW", 52);
        let dialog = facts(53, 2, "#32770", 1);
        let menu = facts(54, 2, POPUP_MENU_CLASS, 54);
        let run = |foreground: &WindowFacts, point: Option<&Hit>| {
            Reference::validate_destinations(&explorer.identity, &target, foreground, point)
        };
        run(&target, None).unwrap();
        run(&dialog, None).unwrap();
        run(&menu, None).unwrap();
        run(&target, Some(&hit(menu.clone(), 2))).unwrap();
        for foreign in [&taskbar, &other_folder, &desktop] {
            assert_recoverable(run(foreign, None), "not in the foreground");
            assert_recoverable(
                run(&target, Some(&hit(foreign.clone(), 2))),
                "different process",
            );
        }
        // A taskbar target accepts the taskbar's own menus but not File Explorer windows.
        let tray_target = facts(50, 2, "Shell_TrayWnd", 50);
        let accepts = |window: &WindowFacts| accepts_same_process(&tray_target, true, window);
        assert!(accepts(&tray_target) && accepts(&menu));
        assert!(!accepts(&target) && !accepts(&other_folder));
    }

    #[test]
    fn same_process_acceptance_is_a_pure_function_of_process_owner_and_menu_class() {
        let target = target_facts();
        assert!(accepts_same_process(&target, false, &facts(7, 2, "any", 7)));
        assert!(!accepts_same_process(
            &target,
            false,
            &facts(7, 3, "any", 1)
        ));
        assert!(accepts_same_process(&target, true, &target));
        assert!(!accepts_same_process(&target, true, &facts(7, 2, "any", 7)));
        assert!(accepts_same_process(&target, true, &facts(7, 2, "any", 1)));
        assert!(!accepts_same_process(
            &target,
            true,
            &facts(7, 3, POPUP_MENU_CLASS, 1)
        ));
    }

    /// `capture_window` with `include_popups` shows a popup only when this rule accepts it.
    #[test]
    fn popups_shown_with_a_window_capture_follow_the_same_process_rule() {
        let target = target_facts();
        for class in [POPUP_MENU_CLASS, "ComboLBox", ""] {
            // Another process's menu, list or popup is never part of the target, whoever owns it.
            for shell_host in [false, true] {
                assert!(!accepts_same_process(
                    &target,
                    shell_host,
                    &facts(7, 3, class, 1)
                ));
            }
            // An ordinary application's popups of every kind are.
            assert!(accepts_same_process(&target, false, &facts(7, 2, class, 7)));
        }
        // A shell host keeps its narrow rule: its menus, and its other popups only in the
        // target's owner chain, so a File Explorer capture never shows the taskbar's lists.
        assert!(accepts_same_process(
            &target,
            true,
            &facts(7, 2, POPUP_MENU_CLASS, 7)
        ));
        assert!(!accepts_same_process(
            &target,
            true,
            &facts(7, 2, "ComboLBox", 7)
        ));
        assert!(accepts_same_process(
            &target,
            true,
            &facts(7, 2, "ComboLBox", 1)
        ));
    }

    #[test]
    fn foreground_changes_keep_references_and_desktop_switches_do_not() {
        // The WinEvent callback no longer touches references on a foreground change; this
        // pins the retained behaviour of the other two retirement paths.
        let approved = reference();
        let mut references = VecDeque::from([approved.clone()]);
        retire_window(&mut references, 12345);
        assert_eq!(
            references.len(),
            1,
            "an unrelated window destruction keeps it"
        );
        retire_window(&mut references, approved.identity.hwnd);
        assert!(references.is_empty(), "the target's destruction retires it");
        let mut owned = reference();
        owned.identity.hwnd = 77;
        owned.identity.owner = 5;
        let mut references = VecDeque::from([owned]);
        retire_window(&mut references, 5);
        assert!(
            references.is_empty(),
            "an owner's destruction retires its dialogs"
        );
    }

    #[test]
    fn scope_cache_reuses_results_only_briefly_and_only_for_the_same_window() {
        let start = Instant::now();
        let mut cache = ScopeCache::default();
        let fixture = reference().identity;
        assert!(cache.identity(1, start).is_none());
        cache.remember_identity(1, fixture.clone(), start);
        assert!(cache.identity(1, start + SCOPE_TTL / 2).is_some());
        assert!(
            cache.identity(2, start + SCOPE_TTL / 2).is_none(),
            "another window"
        );
        // A second window, as an action addressed to an owned window checks, keeps the first.
        cache.remember_identity(2, fixture.clone(), start);
        assert!(cache.identity(1, start + SCOPE_TTL / 2).is_some());
        assert!(cache.identity(2, start + SCOPE_TTL / 2).is_some());
        assert!(cache.identity(1, start + SCOPE_TTL).is_none(), "expired");

        assert!(!cache.standing_verified(3, 4, start));
        cache.remember_standing(3, 4, start);
        assert!(cache.standing_verified(3, 4, start + SCOPE_TTL / 2));
        assert!(!cache.standing_verified(4, 3, start), "the pair is ordered");
        assert!(!cache.standing_verified(3, 4, start + SCOPE_TTL), "expired");

        assert!(!cache.integrity_verified(1, 2, start));
        cache.remember_integrity(1, 2, start);
        assert!(cache.integrity_verified(1, 2, start + SCOPE_TTL / 2));
        assert!(
            !cache.integrity_verified(1, 3, start),
            "a different process"
        );
        assert!(!cache.integrity_verified(9, 2, start), "a different window");
        assert!(
            !cache.integrity_verified(1, 2, start + SCOPE_TTL),
            "expired"
        );
        // Expired entries are dropped when new ones are added.
        cache.remember_integrity(4, 5, start + SCOPE_TTL * 2);
        assert_eq!(cache.integrity.len(), 1);
    }

    #[test]
    fn validation_scopes_are_per_thread_and_cleared_on_drop() {
        let scope = ValidationScope::enter();
        assert!(SCOPE.with(|cell| cell.borrow().is_some()));
        std::thread::spawn(|| assert!(SCOPE.with(|cell| cell.borrow().is_none())))
            .join()
            .unwrap();
        drop(scope);
        assert!(SCOPE.with(|cell| cell.borrow().is_none()));
    }

    #[test]
    fn raw_handles_and_pids_are_not_target_references() {
        for id in ["0X10:20", "1", "target-not-issued", ""] {
            assert!(resolve(id).is_err());
        }
    }

    #[test]
    fn destruction_retires_all_generations_before_handle_reuse() {
        let first = reference();
        let mut second = first.clone();
        second.id = "later-observation".into();
        let mut unrelated = first.clone();
        unrelated.id = "unrelated".into();
        unrelated.identity.hwnd = 99;
        let mut references = VecDeque::from([first.clone(), second, unrelated]);
        retire_window(&mut references, first.identity.hwnd);
        assert_eq!(references.len(), 1);
        assert_eq!(references[0].id, "unrelated");
        let mut reused = first;
        reused.id = "replacement-window".into();
        references.push_back(reused);
        assert!(
            references
                .iter()
                .all(|entry| entry.id != "synthetic-reference" && entry.id != "later-observation")
        );
    }

    #[test]
    fn a_stale_text_observation_is_a_retryable_refusal_that_keeps_the_session() {
        for (approved, observed) in [(Some("approved"), None), (None, Some("approved"))] {
            for owned in [false, true] {
                let error = ensure_observation_matches(approved, owned, observed).unwrap_err();
                assert_eq!(error.reason_code(), Some("observation_stale"));
                assert!(error.retryable());
            }
        }
        assert!(ensure_observation_matches(Some("approved"), false, Some("approved")).is_ok());
        assert!(ensure_observation_matches(Some("owned"), true, Some("owned")).is_ok());
    }
}
