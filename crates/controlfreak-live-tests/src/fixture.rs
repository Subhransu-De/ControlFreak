#![forbid(unsafe_code)]

//! A disposable Win32 window for the live `ControlFreak` tests.
//!
//! Never run it on a desktop in use. It is a test double for "an application": a titled window
//! with an edit-like surface, a button, an optional owned dialog and an event log. Every key,
//! character and click that reaches it is appended to the file named by `--log`, one event per
//! line, so a test can prove what the real server delivered instead of trusting the server.
//!
//! ```text
//! controlfreak-fixture --title TEXT --log FILE [--color RRGGBB] [--pos X,Y] [--topmost]
//!                      [--with-dialog] [--lifetime-secs N] [--busy-drain-ms N] [--clip-cursor]
//!                      [--popup-on-ping] [--reveal-on-ping-ms N | --enable-on-ping-ms N]
//!                      [--owner-title TITLE]
//! controlfreak-fixture --stop-button-rect     # print the screen rectangle of the Stop agent button
//! controlfreak-fixture --invoke-stop-button   # send BM_CLICK to it, as UI Automation's Invoke does
//! controlfreak-fixture --allow-again-rect     # print the screen rectangle of the Allow again control
//! controlfreak-fixture --message-allow-again  # send BM_CLICK and sent and posted clicks to it
//! controlfreak-fixture --activate-taskbar     # try to bring the shell taskbar to the foreground
//! controlfreak-fixture --inject-click X,Y     # SendInput a left click at a screen point
//! controlfreak-fixture --release-clip         # free the pointer from any ClipCursor rectangle
//! controlfreak-fixture --clip-rect            # print the rectangle the pointer is confined to
//! controlfreak-fixture --move-window TITLE DX,DY  # move the top-level window titled TITLE
//! controlfreak-fixture --close-window TITLE  # ask the top-level window titled TITLE to close
//! controlfreak-fixture --minimize-window TITLE  # minimize the top-level window titled TITLE
//! controlfreak-fixture --join-desktop TITLE  # bring that fixture window to the current virtual desktop
//! controlfreak-fixture --virtual-desktops     # print the shell's current and listed desktops
//! controlfreak-fixture --desktop-shortcut new|left|right|close  # SendInput Ctrl+Win+D/←/→/F4
//! ```
//!
//! `--virtual-desktops` reads what Explorer records in the registry, independently of any window:
//! `current GUID` (or `current none`) and `ids GUID,GUID,…` in desktop order (or `ids` alone).
//!
//! With `--clip-cursor` the window confines the pointer to the left part of its client area with
//! `ClipCursor` whenever it is activated, as games and remote viewers do, and frees it when it is
//! deactivated.
//!
//! With `--popup-on-ping` a press of the button also opens an untitled popup owned by the window
//! and brings it to the foreground, as a popup menu does. It logs `main popup open`.
//!
//! With `--reveal-on-ping-ms N` the first press of the button adds a second button, `Done`, N
//! milliseconds later, as a page does when a slow operation finishes. It logs `main done shown`
//! when the button appears and `main button done` when it is pressed. With `--enable-on-ping-ms N`
//! the `Done` button is there from the start but disabled, and the first press of `Ping` enables
//! it N milliseconds later, as a form does with a button that waits for a check. It logs
//! `main done enabled` then.
//!
//! With `--owner-title TITLE` the window is owned by the top-level window titled TITLE, which may
//! belong to another process, as a browser's file dialog shown from a helper process is.
//!
//! Log lines, screen coordinates in physical pixels:
//!
//! ```text
//! ready client=L,T,R,B label=L,T,R,B edit=L,T,R,B button=L,T,R,B [dialog=L,T,R,B] [clip=L,T,R,B]
//! main keydown 0x0D | main keyup 0x0D | main char U+0041 | main activate 1
//! main mouse left_down X Y | dialog mouse left_down X Y | main button ping | main clip on
//! main joined desktop
//! ```
//!
//! A `char` line is one UTF-16 unit of a `WM_CHAR`, so a character outside the Basic Multilingual
//! Plane is two lines, `main char U+D83E` then `main char U+DD80` for U+1F980. The harness pairs
//! them per window and reports a half without its partner as unpaired.

#[cfg(not(windows))]
fn main() {
    eprintln!("the ControlFreak fixture window needs Windows");
    std::process::exit(2);
}

#[cfg(windows)]
fn main() {
    std::process::exit(win::run());
}

#[cfg(windows)]
mod win {
    use controlfreak_win32::{
        com::{ComApartment, VirtualDesktops},
        input::{self, Input},
        messages::Message,
        monitor,
        own_window::{OwnWindow, Procedure, WindowClass, WindowSpec},
        settings, testing, window,
    };
    use std::{
        fs::OpenOptions,
        io::Write,
        path::PathBuf,
        sync::{
            Mutex, OnceLock,
            atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering},
        },
        thread,
        time::Duration,
    };
    use windows::{
        Win32::{
            Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
            UI::{
                Input::KeyboardAndMouse::{
                    KEYBD_EVENT_FLAGS, KEYBDINPUT, KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP,
                    KEYEVENTF_UNICODE, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEINPUT,
                    VIRTUAL_KEY, VK_CONTROL, VK_F4, VK_LEFT, VK_LWIN, VK_RIGHT,
                },
                WindowsAndMessaging::{
                    BM_CLICK, BN_CLICKED, BS_PUSHBUTTON, SC_MINIMIZE, WINDOW_EX_STYLE,
                    WINDOW_STYLE, WM_ACTIVATE, WM_APP, WM_CHAR, WM_CLOSE, WM_COMMAND, WM_CREATE,
                    WM_DESTROY, WM_KEYDOWN, WM_KEYUP, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_PAINT,
                    WM_PRINTCLIENT, WM_RBUTTONDOWN, WM_RBUTTONUP, WM_SYSCHAR, WM_SYSCOMMAND,
                    WM_SYSKEYDOWN, WM_SYSKEYUP, WM_TIMER, WS_CAPTION, WS_CHILD, WS_DISABLED,
                    WS_EX_TOPMOST, WS_MINIMIZEBOX, WS_POPUP, WS_SYSMENU, WS_VISIBLE,
                },
            },
        },
        core::GUID,
    };

    const CLIENT_WIDTH: i32 = 360;
    const CLIENT_HEIGHT: i32 = 260;
    const CLIENT: RECT = RECT {
        left: 0,
        top: 0,
        right: CLIENT_WIDTH,
        bottom: CLIENT_HEIGHT,
    };
    const LABEL: RECT = RECT {
        left: 0,
        top: 0,
        right: CLIENT_WIDTH,
        bottom: 64,
    };
    const EDIT: RECT = RECT {
        left: 16,
        top: 76,
        right: 344,
        bottom: 156,
    };
    const BUTTON: RECT = RECT {
        left: 16,
        top: 176,
        right: 136,
        bottom: 216,
    };
    const DIALOG_WIDTH: i32 = 200;
    const DIALOG_HEIGHT: i32 = 90;
    const DIALOG_AREA: RECT = RECT {
        left: 0,
        top: 0,
        right: DIALOG_WIDTH,
        bottom: DIALOG_HEIGHT,
    };
    /// Where `--clip-cursor` confines the pointer: the left half of the client area. It holds
    /// the button and the left part of the edit surface, so a test can click inside it and ask
    /// for a point on the edit surface outside it.
    const CLIP_AREA: RECT = RECT {
        left: 0,
        top: 0,
        right: 180,
        bottom: CLIENT_HEIGHT,
    };
    /// Where `--reveal-on-ping-ms` adds the `Done` button: right of the `Ping` button.
    const DONE_BUTTON: RECT = RECT {
        left: 156,
        top: 176,
        right: 276,
        bottom: 216,
    };
    const BUTTON_ID: usize = 100;
    const DONE_BUTTON_ID: usize = 101;
    const LIFETIME_TIMER: usize = 1;
    const REVEAL_TIMER: usize = 2;
    const LABEL_TEXT: &str = "Banana";

    static LOG: OnceLock<PathBuf> = OnceLock::new();
    static TYPED: Mutex<String> = Mutex::new(String::new());
    /// The high surrogate the main window (0) and the dialog (1) each wait to pair, for painting.
    static PENDING_HIGH: Mutex<[Option<u16>; 2]> = Mutex::new([None; 2]);
    /// COLORREF (0x00BBGGRR) of the window background.
    static BACKGROUND: AtomicU32 = AtomicU32::new(0x00D0_D0D0);
    /// Set by `--clip-cursor` before any window exists.
    static CLIP_CURSOR: AtomicBool = AtomicBool::new(false);
    /// Set by `--popup-on-ping` before any window exists.
    static POPUP_ON_PING: AtomicBool = AtomicBool::new(false);
    /// Set by `--reveal-on-ping-ms` before any window exists; 0 means off.
    static REVEAL_ON_PING_MS: AtomicU32 = AtomicU32::new(0);
    /// Whether a press of `Ping` already started the reveal, which happens once.
    static REVEAL_STARTED: AtomicBool = AtomicBool::new(false);
    /// Whether the `Done` button was added.
    static DONE_SHOWN: AtomicBool = AtomicBool::new(false);
    /// Set by `--enable-on-ping-ms`: the `Done` button starts disabled instead of absent.
    static DONE_STARTS_DISABLED: AtomicBool = AtomicBool::new(false);
    /// The disabled `Done` button, replaced by an enabled one when the delay ends.
    static DISABLED_DONE: AtomicUsize = AtomicUsize::new(0);

    struct Options {
        title: String,
        log: Option<PathBuf>,
        position: (i32, i32),
        topmost: bool,
        dialog: bool,
        /// Self-destruct bound so a crashed test run cannot leave a window behind.
        lifetime_secs: u32,
        /// Nonzero: behave like a busy UI framework (see `busy_draining_loop`).
        busy_drain_ms: u32,
        /// The title of the window that owns this one, from `--owner-title`.
        owner_title: Option<String>,
    }

    impl Default for Options {
        fn default() -> Self {
            Self {
                title: String::new(),
                log: None,
                position: (10, 10),
                topmost: false,
                dialog: false,
                lifetime_secs: 300,
                busy_drain_ms: 0,
                owner_title: None,
            }
        }
    }

    pub fn run() -> i32 {
        let _ = monitor::set_per_monitor_v2();
        let mut options = Options::default();
        let mut args = std::env::args().skip(1);
        while let Some(arg) = args.next() {
            match arg.as_str() {
                "--stop-button-rect" => return print_rect(&STOP_BUTTON),
                "--invoke-stop-button" => return invoke_stop_button(),
                "--allow-again-rect" => return print_rect(&ALLOW_AGAIN),
                "--message-allow-again" => return message_allow_again(),
                "--activate-taskbar" => return activate_taskbar(),
                "--inject-click" => return inject_click(&args.next().unwrap_or_default()),
                "--hold-key" => return inject_key(&args.next().unwrap_or_default(), false),
                "--release-key" => return inject_key(&args.next().unwrap_or_default(), true),
                "--inject-unicode" => return inject_unicode(&args.next().unwrap_or_default()),
                "--release-clip" => return release_clip(),
                "--clip-rect" => return print_clip_rect(),
                "--virtual-desktops" => return print_virtual_desktops(),
                "--desktop-shortcut" => {
                    return desktop_shortcut(&args.next().unwrap_or_default());
                }
                "--move-window" => {
                    let title = args.next().unwrap_or_default();
                    return move_window(&title, &args.next().unwrap_or_default());
                }
                "--close-window" => return close_window(&args.next().unwrap_or_default()),
                "--minimize-window" => {
                    let title = args.next().unwrap_or_default();
                    return post_to(&title, WM_SYSCOMMAND, SC_MINIMIZE as usize);
                }
                "--join-desktop" => {
                    return post_to(&args.next().unwrap_or_default(), JOIN_DESKTOP, 0);
                }
                "--title" => options.title = args.next().unwrap_or_default(),
                "--log" => options.log = args.next().map(PathBuf::from),
                "--color" => {
                    if let Some(color) = args.next().and_then(|c| u32::from_str_radix(&c, 16).ok())
                    {
                        let (r, g, b) = ((color >> 16) & 0xFF, (color >> 8) & 0xFF, color & 0xFF);
                        BACKGROUND.store((b << 16) | (g << 8) | r, Ordering::Relaxed);
                    }
                }
                "--pos" => {
                    let value = args.next().unwrap_or_default();
                    if let Some((x, y)) = value.split_once(',') {
                        options.position = (x.parse().unwrap_or(10), y.parse().unwrap_or(10));
                    }
                }
                "--topmost" => options.topmost = true,
                "--with-dialog" => options.dialog = true,
                "--lifetime-secs" => {
                    options.lifetime_secs = args.next().and_then(|v| v.parse().ok()).unwrap_or(300);
                }
                "--busy-drain-ms" => {
                    options.busy_drain_ms = args.next().and_then(|v| v.parse().ok()).unwrap_or(0);
                }
                "--owner-title" => options.owner_title = args.next(),
                "--clip-cursor" => CLIP_CURSOR.store(true, Ordering::Relaxed),
                "--popup-on-ping" => POPUP_ON_PING.store(true, Ordering::Relaxed),
                "--reveal-on-ping-ms" => {
                    let ms = args.next().and_then(|v| v.parse().ok()).unwrap_or(0);
                    REVEAL_ON_PING_MS.store(ms, Ordering::Relaxed);
                }
                "--enable-on-ping-ms" => {
                    let ms = args.next().and_then(|v| v.parse().ok()).unwrap_or(0);
                    REVEAL_ON_PING_MS.store(ms, Ordering::Relaxed);
                    DONE_STARTS_DISABLED.store(true, Ordering::Relaxed);
                }
                other => {
                    eprintln!("unknown argument {other}");
                    return 2;
                }
            }
        }
        let Some(log) = options.log.clone().filter(|_| !options.title.is_empty()) else {
            eprintln!("--title and --log are required");
            return 2;
        };
        let _ = LOG.set(log);
        match create_windows(&options) {
            Ok(()) if options.busy_drain_ms > 0 => busy_draining_loop(options.busy_drain_ms),
            Ok(()) => message_loop(),
            Err(error) => {
                eprintln!("fixture window failed: {error}");
                1
            }
        }
    }

    fn log(line: &str) {
        if let Some(path) = LOG.get()
            && let Ok(mut file) = OpenOptions::new().create(true).append(true).open(path)
        {
            let _ = writeln!(file, "{line}");
        }
    }

    /// The classes of the fixture's windows, registered at the first use and kept.
    static MAIN: OnceLock<WindowClass<MainMessages>> = OnceLock::new();
    static DIALOG: OnceLock<WindowClass<DialogMessages>> = OnceLock::new();
    static POPUP: OnceLock<WindowClass<PopupMessages>> = OnceLock::new();

    fn class<P: Procedure>(
        slot: &'static OnceLock<WindowClass<P>>,
        name: &str,
    ) -> Result<&'static WindowClass<P>, String> {
        if slot.get().is_none() {
            let class = WindowClass::register(name).map_err(|e| e.to_string())?;
            let _ = slot.set(class);
        }
        slot.get()
            .ok_or_else(|| format!("{name} is not registered"))
    }

    fn screen_rect(hwnd: HWND, rect: RECT) -> RECT {
        let top_left = testing::on_screen(hwnd, rect.left, rect.top);
        let bottom_right = testing::on_screen(hwnd, rect.right, rect.bottom);
        RECT {
            left: top_left.x,
            top: top_left.y,
            right: bottom_right.x,
            bottom: bottom_right.y,
        }
    }

    fn format_rect(name: &str, rect: RECT) -> String {
        format!(
            "{name}={},{},{},{}",
            rect.left, rect.top, rect.right, rect.bottom
        )
    }

    fn create_windows(options: &Options) -> Result<(), String> {
        let main = class(&MAIN, "ControlFreakFixture")?;
        let dialog = class(&DIALOG, "ControlFreakFixtureDialog")?;
        class(&POPUP, "ControlFreakFixturePopup")?;
        let style = WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX;
        let ex_style = if options.topmost {
            WS_EX_TOPMOST
        } else {
            WINDOW_EX_STYLE(0)
        };
        let outer = testing::outer_rect(CLIENT, style, ex_style).map_err(|e| e.to_string())?;
        let owner = match &options.owner_title {
            Some(title) => Some(
                testing::find_window(None, Some(title))
                    .ok_or_else(|| format!("no window titled {title}"))?,
            ),
            None => None,
        };
        // It lives until it is closed, which ends the program.
        let hwnd = OwnWindow::new(
            main,
            &WindowSpec {
                title: &options.title,
                style,
                extended: ex_style,
                left: options.position.0,
                top: options.position.1,
                width: outer.right - outer.left,
                height: outer.bottom - outer.top,
                owner,
                ..Default::default()
            },
        )
        .map_err(|e| e.to_string())?
        .leave();
        testing::show(hwnd);
        testing::set_timer(
            hwnd,
            LIFETIME_TIMER,
            options.lifetime_secs.saturating_mul(1000),
        );
        let mut ready = format!(
            "ready {} {} {} {}",
            format_rect("client", screen_rect(hwnd, CLIENT)),
            format_rect("label", screen_rect(hwnd, LABEL)),
            format_rect("edit", screen_rect(hwnd, EDIT)),
            format_rect("button", screen_rect(hwnd, BUTTON)),
        );
        if options.dialog {
            let origin = screen_rect(hwnd, CLIENT);
            let dialog_style = WS_POPUP | WS_CAPTION | WS_SYSMENU | WS_VISIBLE;
            let frame = testing::outer_rect(DIALOG_AREA, dialog_style, WINDOW_EX_STYLE(0))
                .map_err(|e| e.to_string())?;
            let dialog = OwnWindow::new(
                dialog,
                &WindowSpec {
                    // Not derived from the main title, so a title search finds only the main
                    // window.
                    title: "Fixture owned dialog",
                    style: dialog_style,
                    left: origin.left + 80,
                    top: origin.top + 90,
                    width: frame.right - frame.left,
                    height: frame.bottom - frame.top,
                    owner: Some(hwnd),
                    ..Default::default()
                },
            )
            .map_err(|e| e.to_string())?
            .leave();
            ready.push(' ');
            ready.push_str(&format_rect("dialog", screen_rect(dialog, DIALOG_AREA)));
        }
        if CLIP_CURSOR.load(Ordering::Relaxed) {
            ready.push(' ');
            ready.push_str(&format_rect("clip", screen_rect(hwnd, CLIP_AREA)));
        }
        log(&ready);
        Ok(())
    }

    fn message_loop() -> i32 {
        testing::run_messages();
        0
    }

    /// Behaves like a UI framework that is busy when input arrives, as Notepad was when typed
    /// text came out as copies of its last character. It waits for a message, stays busy for
    /// `busy_ms` without retrieving any, then takes every queued keystroke before translating
    /// one. Windows gives `TranslateMessage` the character of the Unicode packet taken last, so
    /// keystrokes that reach this loop in one burst all arrive as the burst's last character.
    fn busy_draining_loop(busy_ms: u32) -> i32 {
        loop {
            if !testing::wait_for_message() {
                return 1;
            }
            thread::sleep(Duration::from_millis(u64::from(busy_ms)));
            // This thread's key-down and key-up messages, and a request to quit, which comes
            // whatever the numbers.
            let mut keystrokes = Vec::new();
            while let Some(message) = testing::message_from(WM_KEYDOWN, WM_KEYUP) {
                if message.is_quit() {
                    return 0;
                }
                keystrokes.push(message);
            }
            for keystroke in &keystrokes {
                keystroke.translate();
                keystroke.dispatch();
            }
            // Every remaining message, including the characters just posted.
            while let Some(message) = Message::waiting() {
                if message.is_quit() {
                    return 0;
                }
                message.translate();
                message.dispatch();
            }
        }
    }

    fn lparam_to_screen(hwnd: HWND, lparam: LPARAM) -> (i32, i32) {
        // GET_X_LPARAM and GET_Y_LPARAM: signed 16-bit words, negative on a left or upper display.
        let signed_word = |shift: u32| {
            let word = u16::try_from((lparam.0 >> shift) & 0xFFFF).unwrap_or(0);
            i32::from(i16::from_ne_bytes(word.to_ne_bytes()))
        };
        let (x, y) = (signed_word(0), signed_word(16));
        let point = testing::on_screen(hwnd, x, y);
        (point.x, point.y)
    }

    /// Logs and handles what both windows share. `None` means the message is not shared.
    fn shared(
        role: &str,
        hwnd: HWND,
        message: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> Option<LRESULT> {
        let mouse = |name: &str| {
            let (x, y) = lparam_to_screen(hwnd, lparam);
            log(&format!("{role} mouse {name} {x} {y}"));
        };
        match message {
            WM_LBUTTONDOWN => mouse("left_down"),
            WM_LBUTTONUP => mouse("left_up"),
            WM_RBUTTONDOWN => mouse("right_down"),
            WM_RBUTTONUP => mouse("right_up"),
            WM_KEYDOWN | WM_SYSKEYDOWN => {
                log(&format!("{role} keydown 0x{:02X}", wparam.0));
                if message == WM_SYSKEYDOWN {
                    return None;
                }
            }
            WM_KEYUP | WM_SYSKEYUP => {
                log(&format!("{role} keyup 0x{:02X}", wparam.0));
                if message == WM_SYSKEYUP {
                    return None;
                }
            }
            WM_CHAR => {
                let unit = u32::try_from(wparam.0).unwrap_or(0);
                log(&format!("{role} char U+{unit:04X}"));
                if let (Ok(mut typed), Ok(mut pending), Ok(unit)) =
                    (TYPED.lock(), PENDING_HIGH.lock(), u16::try_from(unit))
                {
                    let pending = &mut pending[usize::from(role == "dialog")];
                    for c in join_surrogates(pending, unit) {
                        match c {
                            '\u{8}' => {
                                typed.pop();
                            }
                            c if !c.is_control() => typed.push(c),
                            _ => {}
                        }
                    }
                }
                testing::repaint(hwnd);
            }
            WM_SYSCHAR => {
                // A character typed under Alt: a menu mnemonic, left to the default handling.
                let unit = u32::try_from(wparam.0).unwrap_or(0);
                log(&format!("{role} syschar U+{unit:04X}"));
                return None;
            }
            WM_ACTIVATE => {
                let state = wparam.0 & 0xFFFF;
                log(&format!("{role} activate {state}"));
                if role == "main" && CLIP_CURSOR.load(Ordering::Relaxed) {
                    clip_pointer(hwnd, state != 0);
                }
            }
            _ => return None,
        }
        Some(LRESULT(0))
    }

    /// The characters one `WM_CHAR` unit completes, for painting. Windows sends a character
    /// outside the Basic Multilingual Plane as two messages, one per UTF-16 surrogate, so a high
    /// surrogate waits in `pending` for its low half. A half without its partner is painted as
    /// U+FFFD, so a split pair shows on screen. The log keeps the raw units either way, and the
    /// harness pairs them the same way.
    fn join_surrogates(pending: &mut Option<u16>, unit: u16) -> Vec<char> {
        let mut units: Vec<u16> = pending.take().into_iter().collect();
        if (0xD800..=0xDBFF).contains(&unit) {
            *pending = Some(unit);
        } else {
            units.push(unit);
        }
        char::decode_utf16(units)
            .map(|c| c.unwrap_or(char::REPLACEMENT_CHARACTER))
            .collect()
    }

    /// Confines the pointer to `CLIP_AREA` while the main window is active, and frees it when
    /// the window is deactivated. Logs `main clip on` once `ClipCursor` accepted the rectangle.
    fn clip_pointer(hwnd: HWND, active: bool) {
        if active {
            let clip = screen_rect(hwnd, CLIP_AREA);
            if testing::clip_pointer(Some(clip)) {
                log("main clip on");
            }
        } else {
            testing::clip_pointer(None);
        }
    }

    /// Frees the pointer from any `ClipCursor` rectangle. The harness kills fixtures, so a
    /// clipping fixture never sees its own deactivation and its clip may outlive it; the harness
    /// runs this after it kills one.
    fn release_clip() -> i32 {
        i32::from(!testing::clip_pointer(None))
    }

    /// Prints `left top right bottom` of the rectangle the pointer is confined to now.
    fn print_clip_rect() -> i32 {
        let Some(clip) = testing::pointer_clip() else {
            return 1;
        };
        println!("{} {} {} {}", clip.left, clip.top, clip.right, clip.bottom);
        0
    }

    /// Moves the top-level window with exactly this title by DX,DY physical pixels, from
    /// another process, as a user dragging its title bar would. Its size, Z order and the
    /// foreground stay as they are. Exit code 0 only if the window was found and moved.
    fn move_window(title: &str, offset: &str) -> i32 {
        let Some((dx, dy)) = offset
            .split_once(',')
            .and_then(|(x, y)| Some((x.parse::<i32>().ok()?, y.parse::<i32>().ok()?)))
        else {
            eprintln!("--move-window needs a title and DX,DY");
            return 2;
        };
        let Some(found) = testing::find_window(None, Some(title)) else {
            return 1;
        };
        let Ok(rect) = window::rect(found) else {
            return 1;
        };
        i32::from(!testing::move_window(found, rect.left + dx, rect.top + dy))
    }

    /// Posts `WM_CLOSE` to the top-level window titled `title`, as its close button does. A
    /// fixture window closes and its program ends.
    fn close_window(title: &str) -> i32 {
        post_to(title, WM_CLOSE, 0)
    }

    /// Posts a message to the top-level window titled `title`. Exit code 0 only if the window was
    /// found and the message was posted.
    fn post_to(title: &str, message: u32, wparam: usize) -> i32 {
        let Some(found) = testing::find_window(None, Some(title)) else {
            return 1;
        };
        i32::from(!testing::post(found, message, wparam, 0))
    }

    /// Asks a fixture window to move itself to the current virtual desktop. The shell lets only
    /// the program that owns a window move it to another desktop.
    const JOIN_DESKTOP: u32 = WM_APP;

    fn join_current_desktop(hwnd: HWND) -> Result<(), String> {
        let current = desktop_guids("CurrentVirtualDesktop")?
            .and_then(|ids| ids.first().copied())
            .ok_or("the shell records no current desktop")?;
        let apartment = ComApartment::multithreaded().map_err(|error| error.to_string())?;
        VirtualDesktops::new(&apartment)
            .and_then(|desktops| desktops.move_window(hwnd, &current))
            .map_err(|error| error.to_string())
    }

    fn destroy(hwnd: HWND) -> LRESULT {
        testing::destroy(hwnd);
        LRESULT(0)
    }

    /// What the main window does with a message.
    struct MainMessages;

    impl Procedure for MainMessages {
        fn answer(hwnd: HWND, message: u32, wparam: WPARAM, lparam: LPARAM) -> Option<LRESULT> {
            if let Some(handled) = shared("main", hwnd, message, wparam, lparam) {
                return Some(handled);
            }
            match message {
                WM_CREATE => {
                    // The window takes its button with it.
                    let button = OwnWindow::button(&WindowSpec {
                        title: "Ping",
                        style: WS_CHILD | WS_VISIBLE | WINDOW_STYLE(BS_PUSHBUTTON.cast_unsigned()),
                        left: BUTTON.left,
                        top: BUTTON.top,
                        width: BUTTON.right - BUTTON.left,
                        height: BUTTON.bottom - BUTTON.top,
                        owner: Some(hwnd),
                        id: BUTTON_ID,
                        ..Default::default()
                    });
                    let _ = button.map(OwnWindow::leave);
                    if DONE_STARTS_DISABLED.load(Ordering::Relaxed)
                        && let Some(done) = done_button(hwnd, false)
                    {
                        DISABLED_DONE.store(done.0 as usize, Ordering::Relaxed);
                    }
                    Some(LRESULT(0))
                }
                WM_COMMAND => {
                    let id = wparam.0 & 0xFFFF;
                    let code = u32::try_from((wparam.0 >> 16) & 0xFFFF).unwrap_or(0);
                    if id == BUTTON_ID && code == BN_CLICKED {
                        log("main button ping");
                        // The click gave the button the focus; keys belong to the surface.
                        testing::focus(hwnd);
                        if POPUP_ON_PING.load(Ordering::Relaxed) {
                            open_popup(hwnd);
                        }
                        let reveal_ms = REVEAL_ON_PING_MS.load(Ordering::Relaxed);
                        if reveal_ms > 0 && !REVEAL_STARTED.swap(true, Ordering::Relaxed) {
                            testing::set_timer(hwnd, REVEAL_TIMER, reveal_ms);
                        }
                    } else if id == DONE_BUTTON_ID && code == BN_CLICKED {
                        log("main button done");
                        testing::focus(hwnd);
                    }
                    Some(LRESULT(0))
                }
                WM_PAINT | WM_PRINTCLIENT => {
                    testing::paint(hwnd, wparam, |paint| {
                        paint.fill(CLIENT, BACKGROUND.load(Ordering::Relaxed));
                        paint.fill(LABEL, 0x00FF_FFFF);
                        paint.text(16, 8, 44, LABEL_TEXT);
                        paint.fill(EDIT, 0x00FF_FFFF);
                        let typed = TYPED.lock().map(|typed| typed.clone()).unwrap_or_default();
                        paint.text(EDIT.left + 6, EDIT.top + 6, 24, &typed);
                    });
                    Some(LRESULT(0))
                }
                JOIN_DESKTOP => {
                    match join_current_desktop(hwnd) {
                        Ok(()) => log("main joined desktop"),
                        Err(error) => eprintln!("cannot join the current desktop: {error}"),
                    }
                    Some(LRESULT(0))
                }
                WM_TIMER if wparam.0 == LIFETIME_TIMER => Some(destroy(hwnd)),
                WM_TIMER if wparam.0 == REVEAL_TIMER => {
                    // The timer repeats; only its first tick adds the button.
                    if !DONE_SHOWN.swap(true, Ordering::Relaxed) {
                        show_done_button(hwnd);
                    }
                    Some(LRESULT(0))
                }
                WM_CLOSE => Some(destroy(hwnd)),
                WM_DESTROY => {
                    testing::quit();
                    Some(LRESULT(0))
                }
                _ => None,
            }
        }
    }

    /// Adds the `Done` button that `--reveal-on-ping-ms` promises, or replaces the disabled one
    /// of `--enable-on-ping-ms` with an enabled one.
    fn show_done_button(hwnd: HWND) {
        let disabled = DISABLED_DONE.swap(0, Ordering::Relaxed);
        if disabled != 0 {
            testing::destroy(HWND(disabled as *mut std::ffi::c_void));
        }
        if done_button(hwnd, true).is_some() {
            let event = if disabled == 0 { "shown" } else { "enabled" };
            log(&format!(
                "main done {event} {}",
                format_rect("button", screen_rect(hwnd, DONE_BUTTON))
            ));
        }
    }

    fn done_button(hwnd: HWND, enabled: bool) -> Option<HWND> {
        let mut style = WS_CHILD | WS_VISIBLE | WINDOW_STYLE(BS_PUSHBUTTON.cast_unsigned());
        if !enabled {
            style |= WS_DISABLED;
        }
        OwnWindow::button(&WindowSpec {
            title: "Done",
            style,
            left: DONE_BUTTON.left,
            top: DONE_BUTTON.top,
            width: DONE_BUTTON.right - DONE_BUTTON.left,
            height: DONE_BUTTON.bottom - DONE_BUTTON.top,
            owner: Some(hwnd),
            id: DONE_BUTTON_ID,
            ..Default::default()
        })
        .ok()
        .map(OwnWindow::leave)
    }

    /// Opens an untitled popup owned by `owner` over its client area and gives it the foreground,
    /// which this process may do because it holds the foreground while it handles the click.
    fn open_popup(owner: HWND) {
        let Ok(class) = class(&POPUP, "ControlFreakFixturePopup") else {
            return;
        };
        let origin = screen_rect(owner, CLIENT);
        // Without a title. Windows destroys it with its owner.
        let popup = OwnWindow::new(
            class,
            &WindowSpec {
                style: WS_POPUP | WS_VISIBLE,
                left: origin.left + 200,
                top: origin.top + 170,
                width: 120,
                height: 60,
                owner: Some(owner),
                ..Default::default()
            },
        );
        if let Ok(popup) = popup.map(OwnWindow::leave) {
            window::activate(popup);
            log("main popup open");
        }
    }

    /// What the popup does with a message.
    struct PopupMessages;

    impl Procedure for PopupMessages {
        fn answer(hwnd: HWND, message: u32, wparam: WPARAM, _: LPARAM) -> Option<LRESULT> {
            match message {
                WM_PAINT | WM_PRINTCLIENT => {
                    testing::paint(hwnd, wparam, |paint| {
                        paint.fill(
                            RECT {
                                left: 0,
                                top: 0,
                                right: 120,
                                bottom: 60,
                            },
                            0x00FF_FFFF,
                        );
                    });
                    Some(LRESULT(0))
                }
                WM_CLOSE => Some(destroy(hwnd)),
                _ => None,
            }
        }
    }

    /// What the dialog does with a message.
    struct DialogMessages;

    impl Procedure for DialogMessages {
        fn answer(hwnd: HWND, message: u32, wparam: WPARAM, lparam: LPARAM) -> Option<LRESULT> {
            if let Some(handled) = shared("dialog", hwnd, message, wparam, lparam) {
                return Some(handled);
            }
            match message {
                WM_PAINT | WM_PRINTCLIENT => {
                    testing::paint(hwnd, wparam, |paint| {
                        paint.fill(DIALOG_AREA, 0x0080_F0FF);
                        paint.text(12, 24, 22, "Fixture dialog");
                    });
                    Some(LRESULT(0))
                }
                WM_CLOSE => Some(destroy(hwnd)),
                _ => None,
            }
        }
    }

    /// A window of the server's session tab, found by its class and accessible name.
    struct Control {
        class: &'static str,
        title: &'static str,
    }

    const STOP_BUTTON: Control = Control {
        class: "Button",
        title: "Stop agent",
    };
    const ALLOW_AGAIN: Control = Control {
        class: "ControlFreakAllowAgain",
        title: "Allow again, with a mouse, touch or pen only",
    };

    /// The visible window of `control` and its screen rectangle.
    fn find(control: &Control) -> Option<(HWND, RECT)> {
        let mut found = None;
        // Ending the walk early counts as an error, which is expected here.
        let _ = window::enumerate(|hwnd| {
            let class = window::class_name(hwnd).unwrap_or_default();
            if window::is_visible(hwnd)
                && class.eq_ignore_ascii_case(control.class)
                && window::title(hwnd, 64).as_deref() == Some(control.title)
            {
                found = window::rect(hwnd).ok().map(|rect| (hwnd, rect));
            }
            found.is_none()
        });
        found
    }

    /// Prints `left top right bottom` of the visible control, or exits with 1.
    fn print_rect(control: &'static Control) -> i32 {
        match find(control) {
            Some((_, rect)) => {
                println!("{} {} {} {}", rect.left, rect.top, rect.right, rect.bottom);
                0
            }
            None => 1,
        }
    }

    /// Presses the Stop button the way UI Automation's Invoke pattern does, with `BM_CLICK` from
    /// another process. The server accepts that as the user's stop, which is how the live test
    /// reaches the stopped tab without a person. Exit code 0 once the message was handled.
    fn invoke_stop_button() -> i32 {
        let Some((button, _)) = find(&STOP_BUTTON) else {
            return 1;
        };
        testing::send(button, BM_CLICK, 0, 0);
        0
    }

    /// Tries every way another process can press the Allow again control without input
    /// hardware: `BM_CLICK` (what UI Automation would send), and a left click as sent and as
    /// posted window messages at its centre. Exit code 0 once all were delivered.
    fn message_allow_again() -> i32 {
        let Some((control, rect)) = find(&ALLOW_AGAIN) else {
            return 1;
        };
        let (width, height) = (rect.right - rect.left, rect.bottom - rect.top);
        let centre = testing::place_in(width / 2, height / 2);
        testing::send(control, BM_CLICK, 0, 0);
        for message in [WM_LBUTTONDOWN, WM_LBUTTONUP] {
            testing::send(control, message, 1, centre);
        }
        let posted = [WM_LBUTTONDOWN, WM_LBUTTONUP]
            .into_iter()
            .all(|message| testing::post(control, message, 1, centre));
        i32::from(!posted)
    }

    /// Sends one real `SendInput` left click at a screen point (physical pixels), the way any
    /// automation tool would. The live Stop-button test uses it to check that injected input
    /// cannot press the button. Exit code 0 only if Windows accepted every event.
    fn inject_click(point: &str) -> i32 {
        let Some((x, y)) = point
            .split_once(',')
            .and_then(|(x, y)| Some((x.parse::<i32>().ok()?, y.parse::<i32>().ok()?)))
        else {
            eprintln!("--inject-click needs X,Y");
            return 2;
        };
        let sent = |flags| {
            let event = Input::Mouse(MOUSEINPUT {
                dwFlags: flags,
                ..Default::default()
            });
            input::send(&[event]) == 1
        };
        if input::set_pointer(POINT { x, y }).is_err() {
            return 1;
        }
        thread::sleep(Duration::from_millis(50));
        if !sent(MOUSEEVENTF_LEFTDOWN) {
            return 1;
        }
        thread::sleep(Duration::from_millis(40));
        i32::from(!sent(MOUSEEVENTF_LEFTUP))
    }

    /// Sends one real `SendInput` key-down or key-up for a virtual key written as `0x10`. Windows
    /// keeps the key in that state after this process exits, as it would for a person holding
    /// it, so the live held-modifier test holds Shift with `--hold-key 0x10` and lets go with
    /// `--release-key 0x10`. Exit code 0 only if Windows accepted the event.
    fn inject_key(key: &str, key_up: bool) -> i32 {
        let Some(key) = key
            .strip_prefix("0x")
            .and_then(|hex| u16::from_str_radix(hex, 16).ok())
        else {
            eprintln!("--hold-key and --release-key need a virtual key such as 0x10");
            return 2;
        };
        let flags = if key_up {
            KEYEVENTF_KEYUP
        } else {
            KEYBD_EVENT_FLAGS::default()
        };
        send_keys(&[key_event(VIRTUAL_KEY(key), 0, flags)])
    }

    /// Types one UTF-16 unit written as `U+0061` as a Unicode packet, as `type_text` does.
    fn inject_unicode(unit: &str) -> i32 {
        let Some(unit) = unit
            .strip_prefix("U+")
            .and_then(|hex| u16::from_str_radix(hex, 16).ok())
        else {
            eprintln!("--inject-unicode needs a UTF-16 unit such as U+0061");
            return 2;
        };
        send_keys(&[
            key_event(VIRTUAL_KEY(0), unit, KEYEVENTF_UNICODE),
            key_event(VIRTUAL_KEY(0), unit, KEYEVENTF_UNICODE | KEYEVENTF_KEYUP),
        ])
    }

    fn key_event(key: VIRTUAL_KEY, unit: u16, flags: KEYBD_EVENT_FLAGS) -> Input {
        Input::Key(KEYBDINPUT {
            wVk: key,
            wScan: unit,
            dwFlags: flags,
            ..Default::default()
        })
    }

    fn send_keys(events: &[Input]) -> i32 {
        i32::from(input::send(events) != events.len())
    }

    /// Asks Windows to put the taskbar in the foreground. Exit code 0 only if it got there.
    fn activate_taskbar() -> i32 {
        let Some(tray) = testing::find_window(Some("Shell_TrayWnd"), None) else {
            return 1;
        };
        window::activate(tray);
        thread::sleep(Duration::from_millis(300));
        i32::from(window::foreground() != tray)
    }

    /// Where Explorer records the virtual desktops of the signed-in user on Windows 11 and
    /// Windows Server 2025. Undocumented, so this is test evidence only, never server behavior.
    const VIRTUAL_DESKTOPS_KEY: &str =
        "Software\\Microsoft\\Windows\\CurrentVersion\\Explorer\\VirtualDesktops";
    /// More desktops than a test runner ever has; a longer list is reported as an error.
    const MAX_LISTED_DESKTOPS: usize = 64;

    /// Prints `current GUID` and `ids GUID,…` from the registry, in the server's GUID format. A
    /// missing value prints `current none` or an empty `ids`, as on a profile that never had a
    /// second desktop. Exit code 0 when both values were read or are missing.
    fn print_virtual_desktops() -> i32 {
        let current = match desktop_guids("CurrentVirtualDesktop") {
            Ok(Some(ids)) if ids.len() == 1 => Some(ids[0]),
            Ok(None) => None,
            Ok(Some(ids)) => {
                eprintln!("CurrentVirtualDesktop holds {} GUIDs", ids.len());
                return 1;
            }
            Err(error) => {
                eprintln!("CurrentVirtualDesktop: {error}");
                return 1;
            }
        };
        let ids = match desktop_guids("VirtualDesktopIDs") {
            Ok(ids) => ids.unwrap_or_default(),
            Err(error) => {
                eprintln!("VirtualDesktopIDs: {error}");
                return 1;
            }
        };
        let format = |id: &GUID| format!("{id:?}");
        println!(
            "current {}",
            current.as_ref().map_or_else(|| "none".to_owned(), format)
        );
        println!(
            "ids {}",
            ids.iter().map(format).collect::<Vec<_>>().join(",")
        );
        0
    }

    /// The GUIDs a binary value under `VIRTUAL_DESKTOPS_KEY` holds, `None` when it is missing.
    fn desktop_guids(value: &str) -> Result<Option<Vec<GUID>>, String> {
        let data = settings::user_bytes(VIRTUAL_DESKTOPS_KEY, value, 16 * MAX_LISTED_DESKTOPS)
            .map_err(|error| format!("RegGetValueW failed with {}", error.0))?;
        let Some(data) = data else {
            return Ok(None);
        };
        if data.len() % 16 != 0 {
            return Err(format!("{} bytes is not a list of GUIDs", data.len()));
        }
        Ok(Some(data.chunks_exact(16).map(guid_from_bytes).collect()))
    }

    /// A GUID stored in memory order: three little-endian fields, then eight bytes.
    fn guid_from_bytes(bytes: &[u8]) -> GUID {
        let mut tail = [0_u8; 8];
        tail.copy_from_slice(&bytes[8..16]);
        GUID::from_values(
            u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]),
            u16::from_le_bytes([bytes[4], bytes[5]]),
            u16::from_le_bytes([bytes[6], bytes[7]]),
            tail,
        )
    }

    /// Sends the shell's virtual-desktop shortcut Ctrl+Win plus D (new desktop, which the shell
    /// also switches to), Left, Right or F4 (close the current desktop). Exit code 0 only if
    /// Windows accepted every event.
    fn desktop_shortcut(which: &str) -> i32 {
        let (key, extended) = match which {
            "new" => (VIRTUAL_KEY(u16::from(b'D')), false),
            "left" => (VK_LEFT, true),
            "right" => (VK_RIGHT, true),
            "close" => (VK_F4, false),
            _ => {
                eprintln!("--desktop-shortcut needs new, left, right or close");
                return 2;
            }
        };
        let flags = |extended: bool, up: bool| {
            let mut flags = KEYBD_EVENT_FLAGS::default();
            if extended {
                flags |= KEYEVENTF_EXTENDEDKEY;
            }
            if up {
                flags |= KEYEVENTF_KEYUP;
            }
            flags
        };
        send_keys(&[
            key_event(VK_CONTROL, 0, flags(false, false)),
            key_event(VK_LWIN, 0, flags(true, false)),
            key_event(key, 0, flags(extended, false)),
            key_event(key, 0, flags(extended, true)),
            key_event(VK_LWIN, 0, flags(true, true)),
            key_event(VK_CONTROL, 0, flags(false, true)),
        ])
    }

    #[cfg(test)]
    mod tests {
        use super::{GUID, guid_from_bytes, join_surrogates};

        #[test]
        fn a_registry_guid_reads_in_memory_order() {
            let bytes: Vec<u8> = (0..16).collect();
            assert_eq!(
                guid_from_bytes(&bytes),
                GUID::from_u128(0x0302_0100_0504_0706_0809_0A0B_0C0D_0E0F)
            );
        }

        fn paint(units: &[u16]) -> String {
            let mut pending = None;
            let mut text: String = units
                .iter()
                .flat_map(|unit| join_surrogates(&mut pending, *unit))
                .collect();
            text.extend(pending.map(|_| char::REPLACEMENT_CHARACTER));
            text
        }

        #[test]
        fn a_surrogate_pair_paints_one_character() {
            let units: Vec<u16> = "A\u{1F980}B".encode_utf16().collect();
            assert_eq!(paint(&units), "A\u{1F980}B");
        }

        #[test]
        fn a_lone_half_paints_a_replacement_character() {
            assert_eq!(paint(&[0xD83E, 0x42]), "\u{FFFD}B");
            assert_eq!(paint(&[0xDD80, 0x42]), "\u{FFFD}B");
            assert_eq!(paint(&[0xD83E, 0xD83E, 0xDD80]), "\u{FFFD}\u{1F980}");
            let mut pending = None;
            assert!(join_surrogates(&mut pending, 0xD83E).is_empty());
            assert_eq!(pending, Some(0xD83E), "the high half waits for its partner");
        }
    }
}
