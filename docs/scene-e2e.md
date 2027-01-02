# E2E scenes

The live end-to-end suites in `crates/controlfreak-e2e` run the real `controlfreak` server against disposable `controlfreak-fixture` windows. A scene is a TOML file in `crates/controlfreak-e2e/scenes/` that says which fixture windows a task needs, where they sit and how they look. The harness opens the scene's windows before the task starts and closes them when it ends. Each task also gets a fresh server process.

The suites inject real input and change the foreground window. Run them only on a disposable desktop, such as the CI runner or a test VM:

```powershell
$env:CONTROLFREAK_LIVE_DESKTOP = "1"
cargo xtask e2e --strict
```

`cargo run -p controlfreak-e2e -- list` prints every task with its scene and required capabilities, and touches nothing.

## The fixture window

Every scene window is one `controlfreak-fixture` process. It is a 360 × 260 pixel client area with a label reading `Banana` at the top, an edit surface in the middle that paints the text typed into it, and a `Ping` button below it. With `dialog = true` it also opens a small owned dialog of the same process next to it.

The fixture writes every key, character, click and activation it receives to its own event log, and the tasks check that log, not the server's reply. A character outside the Basic Multilingual Plane arrives as two `WM_CHAR` messages, one per UTF-16 surrogate. The fixture logs both, and the harness pairs them per window. A half without its partner becomes an `unpaired` event and shows as U+FFFD in the typed text, so a split or dropped half fails the typing tasks. Its first line, `ready`, reports the screen rectangles of the label, edit surface, button and dialog. Tasks use those rectangles to know where to click. A fixture closes itself after `lifetime_secs` (240 seconds by default), so a crashed run never leaves a window behind.

## Scene fields

| Field | Default | Meaning |
| --- | --- | --- |
| `description` | required | One line about the scene. |
| `window.key` | required | The name tasks use for the window. Lowercase letters, digits and dashes, unique in the scene. It also starts the window title. |
| `window.color` | `2E8B57` | Background color as `RRGGBB`. |
| `window.position` | `[10, 140]` | Top-left corner on the primary display, in physical pixels. The default keeps the window below the session indicator. |
| `window.topmost` | `false` | Keeps the window above all non-topmost windows. |
| `window.dialog` | `false` | Opens an owned dialog of the same process. |
| `window.lifetime_secs` | `240` | Seconds until the fixture closes itself, from 10 to 600. |
| `window.busy_drain_ms` | `0` | When above 0, at most 1000: the fixture stays busy this many milliseconds whenever a message arrives, then takes every queued keystroke before translating any, like a busy UI framework. |
| `window.clip_cursor` | `false` | While the window is active, the fixture confines the pointer to the left half of its client area with `ClipCursor`, as games and remote viewers do, and reports that rectangle as `clip` in its ready line. |
| `window.popup_on_ping` | `false` | A press of the fixture's button also opens an untitled popup owned by the window, of class `ControlFreakFixturePopup`, and brings it to the foreground, as a popup menu does. |
| `window.owner` | none | The key of an earlier window of the scene. The fixture's window is then owned by that window, from its own process, as a browser's file dialog shown from a helper process is. |

Scenes are compiled into the harness, so a run does not depend on the working directory. Unknown fields, duplicate keys and invalid colors are refused when the scene loads.

## single

One green window, `app`, at `[10, 140]`.

This is the plain "one application" desk. Every input task here starts a control session on `app`, focuses it, does one thing and checks the result in the fixture's log.

| Task | What happens |
| --- | --- |
| `smoke/focus-window` | Focuses the window with `observation.mode` `none` and checks the result still reports it as `observation.foreground_window`. Waits for its activation event, and checks that `list_windows` reports it in the foreground. |
| `smoke/click-pixel-and-button` | Clicks the center of the edit surface and checks the click landed within one pixel. Then clicks the button and waits for its press event. |
| `smoke/type-unicode-enter-tab` | Types `Hi, é日🦀` followed by CRLF, Tab and `z`. Checks the window received exactly those characters, with CRLF as one Enter and 🦀 (U+1F980, outside the Basic Multilingual Plane) as one character from its two UTF-16 halves. |
| `smoke/press-punctuation-keys` | Presses nine punctuation keys by name, then Enter and Tab. Checks each arrived as the right virtual key and typed the US-layout character. |
| `smoke/click-text-by-ocr` | Needs OCR. Clicks the word `Banana` by OCR and checks the click landed inside the label. |
| `smoke/injected-stop-click-ignored` | Finds the session's Stop button. Checks the server refuses a click on it with `own_indicator`. Then sends a real injected click straight to the button through the fixture and checks control did not stop. |
| `smoke/injected-allow-again-ignored` | Stops the session the way UI Automation does, with `BM_CLICK` on the Stop button, and waits for `stop_state` `stopped` with recovery `allow_again`. Then sends a real injected click on the tab's Allow again control, and `BM_CLICK` and a left click sent and posted as window messages. Checks input stays closed with the same recovery and a new session is refused with `desktop_work_stopped`. |
| `smoke/held-modifier-refused` | Holds Shift through the fixture with a real key-down, as a person would. Checks `press_keys`, `type_text`, `click_mouse` and `scroll_mouse` are refused with `key_held`, `not_started` and no events, and the window received no input. Releases Shift, checks Delete then arrives, and records in a note how a Unicode character typed under a held Alt reached the window. |
| `smoke/moved-window-keeps-session` | Captures the window, then moves it 60 by 40 pixels from another process through the fixture, as a user dragging it would. Checks a click through the old capture's `observation_id` is refused as stale. Captures the window again and checks it kept its `target_ref`. Checks a click at the button through the new capture is refused with `target_moved`, `retryable` and `not_started`, then that the same click succeeds in the same session and the button was pressed once. |
| `smoke/baseline-refusal-reasons` | Sends no input. Captures 17 visual baselines of a 4 by 4 region and checks each result's `baseline_count` and `bytes` (16 at most, 64 bytes each). Checks `wait_for_change_since` refuses the first ID with `invalid_argument` and reason `evicted`, and an ID the server never issued with `unknown`, and accepts the newest ID. |
| `smoke/find-elements-of-the-window` | Without a session, reads the window's controls with `find_elements` and checks that the `Ping` button is reported with role `button`, its name, `invoke` and the rectangle the fixture reports, on the primary display. Finds it again with a query scoped to the window's element (`within`). Then clicks the centre of the reported rectangle in a session and checks the button was pressed. |

## busy-app

One green window, `app`, with `busy_drain_ms = 30`.

This is the "application that is busy when input arrives" desk. Windows hands a Unicode keystroke's character to the application from the keystroke it took last, so an application that takes several queued keystrokes before translating them receives them all as one character. Windows 11 Notepad did this while busy, and `type_text` used to send text in bursts of 50 characters.

| Task | What happens |
| --- | --- |
| `smoke/type-into-busy-app` | Types `Hello, world! é日🦀 0123456789`, Tab and `z`. Checks the window received exactly those characters, with both halves of 🦀 paired. Before keystrokes were paced, it received most of them as copies of one character. |

## clipped

One green window, `app`, with `clip_cursor = true`.

This is the "application that confines the pointer" desk. Windows keeps the pointer inside a `ClipCursor` rectangle and still reports success to `SetCursorPos`, so a click aimed outside the rectangle would land on whatever is at its edge.

| Task | What happens |
| --- | --- |
| `smoke/click-outside-pointer-clip` | Checks through the fixture that Windows has the clip in force before each click. Clicks the button, inside the clip, and waits for its press. Then clicks the right part of the edit surface, outside it. Checks the result is `partially_sent` (only the pointer moved) with error `platform_operation_failed` and reason `pointer_not_placed`, is not retryable and sent no events, and that the fixture logged no click. The harness frees the pointer after it closes the fixture, whatever the outcome, because killing the fixture may not. |

## with-dialog

One window, `owner`, that also owns a dialog of the same process.

This is the "application with a modal-style dialog" desk. It shows that a session approved for an application also covers the dialogs that application opens.

| Task | What happens |
| --- | --- |
| `smoke/owned-dialog-accepted` | Checks `list_windows` lists the dialog with `owner` set to the main window and the same process ID. Clicks inside the dialog, then clicks the main window's button. Both clicks must be accepted and both must reach the fixture. |

## with-popup

One green window, `app`, with `popup_on_ping = true`.

This is the "application that opens a popup menu" desk. A popup menu has no title, so the server issues no target reference for it, and the result must still say that a window of the target's process is in front.

| Task | What happens |
| --- | --- |
| `smoke/untitled-popup-described` | Clicks the button with `observation.mode` `none` and waits for the popup. Checks `observation.foreground_window` is `{"id": null, "class_name": "ControlFreakFixturePopup", "process_id": <fixture pid>, "same_process_as_target": true}`, with no title, and that `input.target_remained_foreground` is `true`. |

## owned-by-another-process

Two windows of two processes: `owner` (green) at `[10, 140]`, and `owned` (blue) at `[120, 220]`, which `owner` owns.

This is the "browser and its file dialog" desk. The dialog belongs to another process than the window that owns it, so a session on `owner` refuses input that names `owner` while `owned` is in front, and takes input that names `owned`.

| Task | What happens |
| --- | --- |
| `smoke/owned-window-addressed` | Begins a session on `owner` and focuses `owned` by its `target_ref` in that session. Checks that typing into `owner` is refused with `not_foreground`, `not_started` and `next_step` `switch_target`, naming `owned` with `owned_by_target` and `addressable`. Types `B2` into `owned` by its `target_ref` and checks its log and `input.owned_window`. Closes `owned` through the fixture (`--close-window`), waits until it is no longer listed, focuses `owner` and types `A1` without a new session. Checks `owner` received exactly `A1` and the session still reports `owner` as `approved_target_ref`. |
| `smoke/focus-owned-window-on-another-desktop` | Needs `virtual-desktops`. Adds a desktop, which leaves both windows on the starting one. In a session on `owner`, checks that typing into `owned` is refused before any input. In a new session on `owner`, focuses `owned`, checks the shell left the added desktop, types `D4` into `owned` and checks it received exactly that. Removes the added desktop, whatever the outcome. |

## covered

Two windows of two processes at the same position. `target` is green. `cover` is magenta and topmost, so it hides `target` completely.

This is the "window behind another window" desk. It checks that a window capture shows the window's own pixels, not whatever covers it.

| Task | What happens |
| --- | --- |
| `smoke/capture-occluded-window` | Captures `target` with `capture_window` without a cursor marker. Checks the result used `windows_print_window`, contains the target's green and no magenta from the cover. |

## two-processes

Two windows of two different processes side by side: `ledger` (green) at `[10, 140]` and `journal` (blue) at `[410, 140]`.

This is the "copy something from one application into another" desk. A control session owns one application, so moving to the other window always ends one session and begins the next.

| Task | What happens |
| --- | --- |
| `smoke/focus-after-user-input` | Injects a click into `journal` after the server has started, as a user typing in another app does, then focuses `ledger`. Checks that `ledger` came to the front by either path: Windows granted the server's own request (`input.activation_helper` absent), or refused it and accepted the activation helper's (`accepted`). Any other helper answer fails. Then checks that `ledger` logged an activation and is in front, and that a click on it is accepted. A direct grant means the foreground lock was not reproduced, and the task records that in a note. |
| `smoke/act-on-element-in-front` | Finds `ledger`'s `Ping` button with `find_elements`, begins a session and focuses `ledger`, then presses the button with `act_on_element` (`invoke`) and checks the press event. Injects a click into `journal` so it comes to the front, then checks the same action is refused with `target_invalidated`, reason `not_foreground` and `not_started`, and that `ledger`'s button was not pressed again. |
| `smoke/focus-window-on-another-desktop` | Needs `virtual-desktops`. Adds a desktop and moves `journal` to it, so each desktop has a window in front. Finds `ledger` in `list_virtual_desktops` under a desktop that is not current, and checks that `list_windows` leaves it out and `capture_window` is refused. Begins a session on it, calls `focus_window`, and checks the shell's own record of the current desktop, the foreground window and an Enter key that `ledger` logs. Then minimizes `journal` and goes back to it the same way. Removes the added desktop, whatever the outcome. |
| `smoke/foreign-window-refused` | With a session on `ledger`, clicks at the center of `journal`. Checks the refusal is `target_invalidated` with reason `foreign_destination`, is retryable and sent no input. Then checks the session still works on `ledger` and `journal` received nothing. |
| `handoff/sessions-hand-over-cleanly` | Types `A1` into `ledger`, `B2` into `journal` and `C3` into `ledger`, each in its own session. Checks `ledger` received exactly `A1C3` and `journal` exactly `B2`. |
| `handoff/other-window-refused-in-session` | With a session on `ledger`, tries to type into `journal`. Checks the call is refused, `journal` received no input, and typing into `ledger` still works afterwards. |
| `handoff/carry-value-read-by-ocr` | Needs OCR. Types `INV 4471 1280` into `ledger`, reads it back from the screen with `read_text_in_region`, ends the session, and types what it read into `journal`. Checks `journal` received the value and `ledger` received nothing after its session ended. |
| `handoff/ten-round-trips` | Ten handovers in a row, alternating between the windows. Checks every window's text after each round, and that no round takes longer than 3 seconds. |

## empty-desktop

One green window, `app`, with an owned dialog, on the desktop the runner starts on.

This is the "switch to an empty virtual desktop" desk. The task adds the empty desktop itself with the shell's Ctrl+Win+D, which appends it on the right, and removes it again with Ctrl+Win+F4. It reads the shell's own record of the current desktop through the fixture (`--virtual-desktops`, from Explorer's registry values), independently of the server and of the foreground window.

| Task | What happens |
| --- | --- |
| `smoke/switch-to-empty-desktop` | Needs `virtual-desktops`. Adds a desktop, returns to the start with Ctrl+Win+Left, and switches right with `switch_virtual_desktop` from a session on `app`. Records `before_id`, `after_id`, `transition`, `changed` and the foreground window next to the shell's current desktop and `list_virtual_desktops` in an `evidence` note. Checks the shell reports the added desktop as current, `list_virtual_desktops` lists the fixture's desktop as not current, with the dialog on it, and reports `current_known` `false`, `before_id` is the starting desktop and `transition` is `confirmed_changed`, although the shell's desktop window in front names no desktop. Waits a second after each shell shortcut, because a Ctrl+Win+Left sent right after Ctrl+Win+D did not switch on the runner. Then removes the added desktop, whatever the outcome, and checks the shell is back on the starting desktop. |

## No scene

`smoke/taskbar-target-ref` opens no fixture window. It needs the `taskbar-foreground` capability: the probe brings the shell taskbar to the foreground. The task then checks that a display capture reports the taskbar's target reference and that a session can begin on it.

## Capabilities and BLOCKED

A task that needs a capability the runner lacks is reported as BLOCKED, not skipped. With `--strict`, which CI uses, BLOCKED fails the run.

| Capability | How it is probed |
| --- | --- |
| `ocr` | `find_text_on_screen` on a small region. Only an `ocr_unavailable` error counts as missing. |
| `taskbar-foreground` | The fixture's `--activate-taskbar` helper must succeed. |
| `virtual-desktops` | The shell must record its desktops, and Ctrl+Win+D must add one that Ctrl+Win+F4 then removes. The reason it is missing is written as a note. |

## Adding a scene

1. Add a TOML file to `crates/controlfreak-e2e/scenes/`.
2. Add it to the `BUILTIN` list in `crates/controlfreak-e2e/src/scene.rs`.
3. Name it from a task with `.scene("name")`.
4. Describe it in this file.

`cargo test -p controlfreak-e2e` checks that every built-in scene loads and that every scene a task names exists.
