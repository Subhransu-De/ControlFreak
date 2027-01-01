# Control sessions

Input tools run inside a control session. A session reserves the desktop for one approved window
and shows the user that an agent is in control.

## Dialogs of another process

A session keeps its one approved window from begin to end. Some applications show a dialog from another process, for example a browser's file dialog. Input that names the approved window is refused while such a dialog is in front, with `next_step` `switch_target` and the dialog's `target_ref` in `error.details.foreground`. The next action can name that `target_ref` instead, in the same session: no `end_control_session` and no new `begin_control_session`.

- This works only for a window that the approved window owns, directly or through other owners, on the same virtual desktop, whose process runs at the approved process's integrity level without UI Access. Anything else is refused with `not_owned_window` and needs a session of its own.
- It lasts one action. The next action that names the approved window goes to the approved window, and `get_server_status` reports the approved window as `approved_target_ref` throughout.
- Such an action reports `input.owned_window: true`.
- A dialog that closes, also after the last key of an action, never ends the session. Naming it once it closed is refused with `owned_window_closed`. A change of the approved window still ends the session, also during an action that names a dialog.
- See [docs/tools.md](tools.md#owned-windows-of-another-process) for the checks and [SECURITY.md](../SECURITY.md) for the boundary.

## Lifecycle

- The first input tool starts a session on its own. A one-shot action closes it after 8 seconds.
- For a longer task, call `begin_control_session` with the `target_ref` before the first action,
  and `end_control_session` after the last one. `expected_seconds` sets the hold. It defaults to 45 seconds and is capped at 120 seconds, or at `CONTROLFREAK_GLOW_MAX_HOLD_MS` when the operator set it.
- The hold is a backstop. If a client forgets to end the session, it closes when the hold ends. A session that starts on its own and keeps working holds for at least 20 seconds after its second action, and grows with the gaps between actions, within the same cap.
- Only one ControlFreak server can own the desktop. A second server gets `desktop_in_use`.
- An input tool checks its arguments before it takes the desktop. A request with invalid arguments is refused with `status: "not_started"`: it starts no session, arms no hold and shows no indicator. Checks that need the desktop, such as the target window, the display or an `observation_id`, run after the session starts.
- Observation tools never start a session. Tools that read the screen (captures, OCR and `find_elements`) make the tab show "agent is reading the screen" while they run and for at least 1.5 seconds after they start; continuous screen watches (`wait_for_text`, `wait_for_visual_change`, `wait_for_change_since`) show "agent is watching the screen" for their full wait. Outside a session that state owns nothing: no line, no Esc, no Stop button, and it never hides a warning or a user stop. Inside a waiting session, the tab shows the same reading or watching text while keeping the session line and the Stop button. Invalid observation calls never flash the reading state.
- The session tab and its Stop button start on the first screen read or the first session, whichever comes first, and the Esc monitor starts with the first session only. Neither starts with the server. If they cannot start, the server still runs and read-only tools work; the session is refused with `indicator_unavailable` and the reason, and the next session tries again.
- If the tab fails after it started, admission closes for the rest of the server's life. The reason is kept: refused actions include it, `get_server_status` reports it in `safety_indicator.reason` with `status` `degraded`, and it is logged to standard error as `session_tab_failed`.
- If Windows reports no display, or a display with no area, while no session is owned, the tab and the hidden line read the displays again at their next safety check instead of failing. Admission stays open. The start of such a gap is logged once: the tab logs `session_tab_display_gap` to standard error, and the line helper's `desktop_glow_display_gap` goes to the glow log when `CONTROLFREAK_GLOW_ERROR_LOG` is set. While a session is owned the same reading still closes admission, and the line helper refuses to confirm that it is visible, so input is refused while Windows reports no display.

## Indicator

While a session is active, one blue pen line runs around every display, just above the taskbar. A
loop in each side keeps level with the pointer, and a few words in the middle of the top side say
what the agent is doing. The words, the line beside them and the control next to them are the
session tab.

| State | Line | Words | Control |
| --- | --- | --- | --- |
| Working | Blue, with loops | "agent is clicking", "typing", "pressing keys", "scrolling", "dragging", "moving pointer", "finding text", "focusing window", "switching desktop", "using a control", or "working" | "esc to stop" |
| Waiting | Blue, loops pulled into small knots | "an agent is using this PC" for the first 3 seconds before the first action; then "waiting for next action" once no action has run for 1 second, or "agent is reading the screen" / "agent is watching the screen" while an observation runs. Esc goes to the application | "stop" |
| Reading / watching the screen | Off | "agent is reading the screen" (captures, OCR, `find_elements`, at least 1.5 seconds) or "agent is watching the screen" (`wait_for_*`, for the whole wait), when no session is owned | None |
| Stopping | Unchanged, or cut in five places after your own stop | "stopping, releasing input" while an action is draining, or "stopping desktop control" when stopping an idle session | None |
| Cleanup failed | Amber double line, still | "a key or mouse button may be stuck", and a card with steps to release it | None |
| Stopped by you | Off | "you stopped the agent", and a card that says how to allow input again. It stays until you allow it, a client stop replaces it, or the server exits | "allow again" |
| Session ended | Off | "all yours again" for 1 second after `end_control_session` or a hold ending. After a permanent stop (including a client stop after your own stop), "control stopped, restart your agent app" for 4 seconds | None |

- The line grows out of the words when a session starts, with a visible piece from the first frame,
  and runs back into them when it ends. Input waits until the helper confirms that first frame.
- A loop trails the pointer, leans the way it goes and dips in for a click or a key. It keeps clear
  of the words and the corners. On a display without the pointer the line has no loops.
- The helper draws a mark around what the agent touched, for about a second and a half: a ring
  around a click, or around the words that `click_text` found; a "?" beside the ring when the
  watched window did not change; an arrow for a scroll; a dashed line for a drag; and a wavy line
  under typed text, in applications that tell Windows where their text caret is. The server sends the
  helper places on the screen only, never text, keys or window names. An action never waits for its
  mark, and a mark that cannot be drawn is dropped.
- A session that starts within a minute of the last one ending, such as a run of one-shot actions,
  skips the introduction. Every change of words appears at once at full strength; only the tab
  appearing and disappearing fades.
- An elevated server draws the line and the words in red and adds the word "administrator". Both stay while stopping and on the "you stopped the agent" card beside **Allow again**. After a cleanup failure the line is amber and double, and the word stays.
- After a cleanup failure, the tab stays, unchanged, until the server exits. The card says
  "ControlFreak stopped but could not confirm it released everything", then three steps: "Press and
  release any key or mouse button that seems stuck", "If typing or the pointer still misbehaves,
  sign out or restart Windows" and "Restart your agent app to use ControlFreak again". On a display
  too short for all of it, the card drops the first sentence, then the last step, without rewording
  the rest.
- Stopping and a possible held key appear at once at full strength, even mid-fade.
- The tab follows the virtual desktop of the foreground window, like the line.
- Each tab window is named in whole sentences that stay the same while the painted words change with
  every action: "An agent is using this PC. ControlFreak is working. Esc to stop." An elevated
  server's name says "Running as administrator", and after a cleanup failure the name keeps the whole
  warning, even on a short display. A session that introduces itself, stopping, a possible held key,
  your stop, and the handback after a client stop also raise a system alert once the tab is fully on
  screen. Working and waiting, and quick returns within a minute, only rename the window.
- The words follow the Windows text size, and the gap in the line grows with them. If a tab does not
  fit its display, its type steps down until it does, never below 100% for a card. A display too
  narrow for the words and a stretch of line on each side gives its whole top side to the words.
- The line, the marks and the tab are excluded from screen capture, so screenshots never show them.
- All are click-through and never take the focus, except for the control described below. The line is
  a thin window along each edge; nothing covers the middle of the screen.
- While the tab says the agent works or waits, a **Stop agent** button stands beside the words, labelled "esc to stop" or "stop". It is a native button, so a mouse, a finger, a pen and accessibility tools that invoke it through UI Automation can press it. A tool that works by injecting pointer or key input cannot, and an on-screen keyboard sends keys, which the button drops too. It is drawn in the tab's own ink, takes a tint under the pointer and fills with ink while pressed. Its accessible name is always "Stop agent". It never takes focus, follows the display's DPI and the Windows text size, uses the system colors in High Contrast, and is excluded from screen capture. It appears only with a steady tab and never during stopping, a held-key warning, a handback or reading.
- The agent cannot press the button. Only mouse and key messages from input hardware are accepted: injected input (`SendInput` and its relatives), messages posted by another process and messages with an unreadable origin are dropped before the button sees them. A pointer action on the button is refused anyway, with reason `own_indicator`, because the window under the point belongs to ControlFreak, not to the approved target. Pressing it is a user stop, with the same effects as Esc.
- **Allow again** stands beside "you stopped the agent" after your own stop, once the stopped work has finished. It has the Stop button's look and place. It ignores a press that begins within a second of it appearing, so the second click of a double click on Stop cannot allow input again. Only a press with a mouse, finger, pen or touchpad counts: it takes only mouse messages whose origin is input hardware from a pointing device, ignores `BM_CLICK`, `WM_CLOSE` and keys, and is not a standard button, so UI Automation offers no Invoke action for it. Screen-reader, voice-control and switch-access users therefore cannot press it; the card tells them to restart the agent app instead, and the tab's window name and system alert carry that sentence. Its accessible name is "Allow again, with a mouse, touch or pen only". It never takes focus and is excluded from screen capture.
- The control says "esc to stop" only while the keyboard hook is confirmed installed and the agent is working. A session is admitted only after the monitor confirms the hook, waiting at most 2 seconds, so a physical Esc is caught from the first action. If the hook cannot be installed or is not confirmed in time, `begin_control_session` and input tools are refused with that reason, the session is released and the next session tries again.
- With Windows animation effects off, the line is whole at once and holds still without loops, and the
  marks appear finished. Nothing fades.
- With a High Contrast theme on, everything uses the theme's colors, and an elevated server's line is
  thicker instead of red. A cleanup failure is told apart by its double line.
- The tab sits at the top center of each display, where some apps put their own bars, such as the
  Remote Desktop connection bar or a meeting app's sharing bar. Clicks pass through the words to
  them, but the words can hide them while a session holds the PC.

| Setting | Effect |
| --- | --- |
| `CONTROLFREAK_GLOW_HOLD_MS` | Overrides the default session holds. |
| `CONTROLFREAK_GLOW_MAX_HOLD_MS` | Upper bound for every hold. |
| `CONTROLFREAK_GLOW_ERROR_LOG` | Appends indicator errors to this file. Off by default. |

The line follows the virtual desktop of the foreground window. Windows reports no desktop for the taskbar, the desktop and the Start surfaces, which belong to every desktop. The line helper and the tab then stay where they are instead of failing, so a shell window in front never ends the helper or blocks a session.

The indicator is event driven. While the line is shown, its helper looks at the pointer 20 times a second and draws only when something moved. An idle server has no polling loop for it: the tab thread, the Esc monitor and the stop notification sleep until a session, stop, observation or Windows message wakes them, with a safety check that wakes them at least every 2 to 5 seconds. While a session is owned, the session worker looks at the lock state and the input desktop every 50 ms, because ending the session on a lock or desktop switch during a hold is a safety invariant. A helper that cannot be stopped is retried with a growing delay and abandoned after about a minute, with the reason on standard error.

## Stopping

Control stops when:

- the user presses the physical Esc key while the agent is working, that is while the tab says "Esc to stop". Injected Esc is ignored, and the key
  press does not reach the application. While the tab says the agent is waiting for the next action, Esc goes to the application, for example to close a menu, and does not stop; use the Stop button then. An action counts as working from the moment it starts, before the tab repaints, and for the 1 second the tab keeps saying "working" after it, so Esc never passes through while input is being sent. The keyboard hook exists only while a session is owned, on a thread of its own that does nothing else; it is removed when the session ends, and a server that never starts a session never installs one.
- the user presses the **Stop agent** button on the tab with a mouse, touch or pen, or through an accessibility tool. Injected clicks are ignored.
- a client calls `stop_desktop_work`.

After a stop:

- New input is refused with `desktop_work_stopped`. After your own stop, that lasts until you press **Allow again** on the tab. After any other stop it lasts for the rest of the server's life.
  No tool clears it: `begin_control_session`, `end_control_session` and `stop_desktop_work` cannot.
- Observation tools, `get_server_status` and session cleanup still work.
- Input already sent to an application cannot be undone.
- On a user stop, the server sends `notifications/controlfreak/session_stopped` with `event="user_stopped_session"`, `reason="user_stop"` and `retry_action=false`. If work was still finishing, it sends a second one with `event="stop_drained"` when the drain ends. If the recovery step changes later, for example when a client calls `stop_desktop_work` after the user's stop, it sends one with `event="recovery_changed"`. It advertises this as `experimental.controlfreak/user-stop`. `get_server_status` reports `stop_reason="user_stop"`.
- When you press **Allow again**, the server sends `notifications/controlfreak/session_rearmed` with `event="user_allowed_input"`, `stop_state="ready"`, `input_admission="open"` and `recovery=null`. It advertises this as `experimental.controlfreak/user-rearm`.
- `get_server_status` reports `input_admission` (`open` or `closed`) separately from `status`, which describes the server and its indicator. A stopped server can report `status: "ready"` with `input_admission: "closed"`.
- `end_control_session` reports `closed`, `closing` while pending actions finish, or `not_owned` when the stop or the hold already closed the session. A closed session reports `approved_target_ref: null`.

### Getting input back

Only the user can allow input again. No tool can.

- After your own stop with Esc or the Stop button, and once the stopped work has finished, press **Allow again** on the tab with a mouse, touch or pen. Nothing resumes on its own: the tab goes away, and the agent's next action starts a new session with the line, the tab and the Esc check, as any session does. The agent should ask you before it resumes.
- After a client stop (`stop_desktop_work`, even after your own stop), a failure of the tab, or a key or button that may still be held, input stays closed until you restart this server from the MCP client: use the client's server restart control, or fully quit and reopen the client. Then list windows and begin a new session.
- With a screen reader, voice control or switch access, restart the server the same way: Allow again does not accept UI Automation or any other input that does not come from a mouse, touch screen or pen.

Do not end `controlfreak.exe` by hand, for example in Task Manager. Most clients do not start a STDIO server again on their own, so the read-only tools stop working too until the client restarts.

The refusal (`error.details.recovery`), `get_server_status.recovery`, the `end_control_session` result and the stop notification carry the same `recovery` object: `actor`, `action` and a `message` the agent can pass on. It is `null` while input is open.

| `stop_state` | `recovery.action` | `recovery.actor` | Meaning |
| --- | --- | --- | --- |
| `ready` | none | none | Accepting work. |
| `draining` | `wait_for_drain` | `agent` | Stopped. In-flight work is finishing. Wait for `stopped`. |
| `stopped` | `allow_again` | `user` | The user stopped. Nothing is running. The user presses Allow again on the tab with a mouse, touch or pen, or restarts the server from the client. |
| `stopped` | `restart_client` | `user` | A client stop or a failure. Nothing is running. The user restarts the server from the client. |
| `cleanup_failed` | `resolve_held_input` | `user` | Held keys or buttons could not be released for certain. The desktop stays reserved. The user releases any stuck key or button, then restarts the server from the client. |

To cancel a single request without stopping the server, send the MCP `notifications/cancelled` notification. Cancelling a `begin_control_session` that renews a live session leaves that session as it was, with its hold and deadline; cancelling a first begin releases the desktop.

## Elevated mode

ControlFreak runs with the Windows token of the MCP client that starts it and never requests elevation itself. When started by an elevated client, the server starts normally without extra flags, reports elevation and the integrity level in `get_server_status` (`server_elevated: true`, `windows_integrity_level`) and `--print-capabilities` (`security_context.elevated: true`, `security_context.windows_integrity_level`), and marks active sessions with a red line and the word "administrator" on the session tab.

Even when elevated, ControlFreak never acts on the lock screen, the UAC prompt, another input desktop, or a window with a higher integrity level. See [SECURITY.md](../SECURITY.md).
