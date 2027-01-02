# Changelog

All notable changes to ControlFreak are documented in this file.

The project follows [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

Changes are collected under Unreleased. The release workflow moves them into a dated,
versioned section and uses that section for the corresponding GitHub Release notes.

## Unreleased

### Added

- `run_actions` `click` steps accept `element_ref` from `find_elements` instead of a point. The server finds the element again when the step runs and clicks the centre of its current rectangle, with every pointer check. A stale or foreign reference refuses the batch before any input.
- `run_actions` has a `move` step that takes the same points as `click`. A batch of moves and waits is allowed, so hovering and capturing `observation.region` reads a tooltip in one call. A batch of waits alone is still refused.

### Changed

- A session can send input to a window that its approved window owns from another process, such as a browser's file dialog, by naming that window's `target_ref` in the action, with no end and begin around each dialog. It needs the same virtual desktop, the same integrity level and no UI Access, checked before every input batch. A `not_foreground` refusal names the window in front in `error.details.foreground` (`target_ref`, `owned_by_target`, `addressable`), and `next_step` is the new `switch_target` when the session can address it. The result says `input.owned_window: true`, the approved window does not change, and the dialog closing never ends the session. Other windows are refused with `not_owned_window`, a closed one with `owned_window_closed`.
- An unknown key name that comes from splitting a chord such as `ctrl++` on `+` gets advice on the key to send instead of the list of every key name.
- A failed `act_on_element` pattern call says that some applications offer a pattern they do not carry out, and to click inside the element's bounds if it did not change. Chromium's tab group headers offer expand but ignore it.
- Shortened every top session tab status message to 1–3 words with specific live verbs (`clicking`, `typing`, `pressing keys`, `scrolling`, `dragging`, `moving mouse`, `finding text`, `switching windows`, `switching desktops`, `using app`, `working`), clearer resting and observation copy (`agent in control`, `reading screen`, `watching changes`), and concise stop/handback labels (`stopping…`, `control stopped`, `key/mouse stuck?`, `all yours`, `restart agent app`).

### Fixed

- `list_virtual_desktops` lists windows on other virtual desktops. Before, it only ever showed the current desktop, so an agent could not know that a window was open elsewhere. The new field `current_known` is `false` when no window shows which desktop is current, as on an empty one. `list_windows` is unchanged.
- `focus_window` reaches a window on another virtual desktop: take its `id` from `list_virtual_desktops`, begin a session on it and focus it, and Windows switches to that desktop. Before, it answered that the window was not found.
- The top session tab no longer carries a previous action's verb into `click_text` OCR, `run_actions` waits, or later sessions; keeps `reading screen` / `watching changes` visible for the full duration of long waits without flashing on invalid calls; waits for full drain before showing **Allow again**; shows `restart agent app` when a client stop revokes a user stop; avoids flashing `all yours` on a refused session start; and keeps elevated red + `administrator` styling on the **Allow again** card.

## [0.4.0] - 2026-12-24

### Added

- Releases include `ControlFreak-<version>-portable.exe`, the MCP server as a single file. Save it anywhere and point your MCP client at it, with nothing to install. The installer and the ZIP are unchanged. `controlfreak --licenses` prints the license and third-party notices.
- Input actions can watch a small region for changes. `run_actions` accepts a final wait before capture, `scroll_mouse` can read text after scrolling, and `find_elements` can stop at the first match.
- Interrupted input reports `next_step`. A stop during verification still tells the client to stop, with the cause in `warning_reason` when all input was sent. Desktop availability, worker queue time and helper reuse are easier to diagnose.

### Changed

- A session now draws one hand-drawn blue line around every display instead of a turquoise strip along the top. A loop in each side follows the pointer, and the words at the top say what the agent is doing, with the stop control beside them. Clicks, scrolls, drags and typing get a brief mark. Elevated sessions are red and say "administrator". A key that may be stuck shows an amber double line. Allow again ignores presses in its first second, so a double click on Stop no longer allows input again. Nothing changed in the tools, and screenshots still show none of it.
- Screenshots resize faster at exact 2× and 3× reductions. Waiting for a window to settle needs one fewer full-size frame buffer.
- `controlfreak.exe` now starts normally when launched by an elevated MCP client instead of refusing startup with `elevated_operation_requires_opt_in`. Removed the `--allow-elevated` server flag and `elevated_operation_allowed` from `get_server_status` and `--print-capabilities` (`security_context`); remove `--allow-elevated` from any client config that passed it. Elevated sessions still show the red line and the word "administrator" on the tab, report elevation and integrity level, and enforce lock-screen, UAC, and target-integrity boundaries.
- `prompts/list`, `resources/list`, `resources/templates/list` and `completion/complete` now return JSON-RPC error `-32601` (method not found) instead of an empty result. ControlFreak advertises only tools, and rmcp 3.11.0 rejects methods for capabilities a server does not advertise.
- A `tools/call` whose `arguments` is `null` or not an object now gets JSON-RPC error `-32602` (invalid params) (rmcp 3.13.0). Before, `null` counted as no arguments. Leave `arguments` out or send `{}` instead. The error does not repeat what was sent.
- `tools/list` now refuses a `cursor` with JSON-RPC error `-32602` instead of ignoring it. ControlFreak returns all tools in one page and never issues a cursor.

### Fixed

- A request larger than 16 MiB now gets a JSON-RPC `-32600` (Invalid Request) error instead of no reply, when its id can be read from the start of the message (rmcp 3.12.1).
- Results sent to clients on protocol `2026-07-28` now include `resultType: "complete"` as that version requires (rmcp 3.15.0).
- The server now frees the stdio buffer after a large message such as a screenshot, instead of holding memory about twice the size of its largest message until it exits (rmcp 3.15.0).

## [0.3.1] - 2026-11-23

### Changed

- The Windows installer now registers MCP clients optionally through the official `claude mcp add` and `codex mcp add` commands instead of editing third-party configuration files or writing `.bak` backups directly. Each client shows its own PowerShell command preview and Copy button so you can run it yourself or let setup run it.
- Installer client registration now supports Claude Code and Codex only (`/CLIENTS=claude-code,codex`). Use the manual instructions in `docs/install.md` for Claude Desktop, OpenCode and Pi. Entries and `*.controlfreak-backup-*.bak` files created by v0.3.0 or earlier are left untouched on upgrade and uninstall and must be removed manually.
- When an upgrade or uninstall is blocked by a running ControlFreak process, setup now displays a parent-child process tree distinguishing parent apps from exact `holds file` PIDs instead of a flat PID list.
- Added the ControlFreak mascot icon to the installer window, header and finish sidebar, and simplified the finish screen layout.

## [0.3.0] - 2026-11-21

### Fixed

- After a user stop, agents are told how to get input back: the user restarts ControlFreak from the MCP client. The refusal says so, and the refusal, `get_server_status`, `end_control_session` and the stop notification carry the same `recovery` step (`wait_for_drain`, `restart_client` or `resolve_held_input`). The stop latch is unchanged: no tool reopens input.
- `get_server_status` no longer reports a stopped server as plain `ready`: the new `input_admission` field says `closed`.
- `end_control_session` reports what happened (`closed`, `closing` or `not_owned`) instead of always `closing`.
- `approved_target_ref` is `null` once a session closes, after an end, an expired hold or a stop.
- While you hold Shift, Ctrl, Alt or Win, key presses, typing, clicks, drags, scrolls and desktop switches are now refused with `key_held` before anything is sent. Before, Windows combined your key with the agent's input, so Delete could arrive as Shift+Delete or a click as a Ctrl-click. Release the key and the agent can retry.
- A visual baseline, which holds screen pixels, is now removed from memory 5 minutes after `capture_visual_baseline`, as PRIVACY.md says. Before, an idle server kept the last baseline until the next baseline call. Expired IDs are refused as before.
- Cancelling a `begin_control_session` that renews a live session no longer ends that session. It keeps its hold and deadline. A cancelled first begin still releases the desktop.
- ControlFreak no longer treats a server that Windows keeps DPI unaware or system aware as per-monitor aware. On a scaled display that made Windows scale coordinates, and since 0.2.3 every click failed with `pointer_not_placed`. `controlfreak.exe` now declares per-monitor v2 awareness in its manifest. If a compatibility override still changes it, captures and input fail with `dpi_awareness_unsupported`, and `get_server_status` reports `degraded` with the awareness in effect. Checked on Windows with a DPI-unaware compatibility layer, but not on a scaled display.
- An input tool called with invalid arguments no longer reserves the desktop. It is refused with `invalid_arguments` or `invalid_argument` and `status: "not_started"` before it starts a session, so it arms no hold, shows no indicator and no longer blocks another server with `desktop_in_use` for 8 seconds. `run_actions` checks every step first.
- If Windows reports no display for a moment while no session is owned, the session tab and the lamp now check again at their next poll, and sessions can start once a display is back. Before, input stayed closed until the server restarted. During a session this still closes input with the reason. Not yet observed on Windows: whether hot-plug, monitor sleep or a remote session disconnect gives such a reading.
- Argument errors no longer repeat the value you sent. Before, a value of the wrong type, such as text where a number goes, or an unknown key name was quoted in `error.message` and `error.details.reason`, so typed text could reach the transcript.
- An `observation_id` point is refused with `invalid_argument` and nothing is sent once a display was added, removed or moved after the screenshot. Before, the point was mapped onto whatever display now covered the old position. Capture again.
- The screenshot after `press_keys`, `type_text` or `switch_virtual_desktop` now shows the display of the window in front even when that window has no target reference, such as a popup menu or drop-down on a secondary display. Before, it showed the primary display. With no window in front it shows the session target's display, and the primary display only without a session. Not yet checked on a real multi-display machine.

### Added

- `act_on_element` invokes, toggles, expands or collapses one control that `find_elements` returned, through UI Automation instead of the pointer. It is an input tool: it runs in a control session with the same lease, indicator, Esc and Stop, desktop and integrity checks as a click, and `--profile observe` hides it. It acts only while the approved window itself is in front and not minimized; a dialog of the same app in front is refused with `not_foreground`. The element is checked again first (same `target_ref`, window and process, exactly one enabled element with that runtime ID and pattern), so a stale, ambiguous, foreign or disabled element is refused with nothing sent, never clicked by coordinates. A provider that fails or hangs during the call reports `status: "unknown"` with `retry_action: false`. Setting a value is not offered. Checked on a real Win32 button; browsers, WebView2 and custom providers are not.
- `capture_window` takes `include_popups: true` to also show the open menus, drop-down lists and untitled popups of the window's own application, also where they extend past the window. `source_bounds` then covers them, `included_windows` lists each one (class, process, bounds, `capture_method`, no title), and an `observation_id` point on a popup is refused once that popup closed. Another process's window is never included. Without the flag the result is unchanged.
- A refused `wait_for_change_since` now says why in `error.reason`: `expired`, `evicted`, `unknown` (not issued by this server instance, for example before a restart) or `display_changed`. `error.code` stays `invalid_argument`. `capture_visual_baseline` also reports `baseline_count` and `bytes`, what the server holds. Lifetime (5 minutes) and capacity (16) are unchanged.
- `run_actions` takes an optional `timeout_ms` (1 to 300000) for the whole batch. Each step gets at most the time left, and a `type_text` step's own `timeout_ms` is cut to it. The step that runs out fails with `deadline_reached`, later steps are skipped, and input already sent is `partially_sent` with exact counts. Each step report also has `cleanup`, so a failed step shows whether it left a key or button held.
- `get_server_status.capabilities` says what works before an agent acts: OCR readiness with the installed OCR language tags and the default language, whether the OCR, `focus_window` activation, lamp and UI Automation helpers can be used, the hard request limits, the tools the profile hides, and `forbidden_families` (`application_launch`, `shell`, `filesystem`, `registry`, `network`, `clipboard`, `browser_dom`). Each part is `ready`, `degraded`, `unavailable` or `unsupported`, with a stable `reason`. OCR is checked through the OCR helper with a 3-second deadline, at startup and again when the last check is over a minute old. The check sends no input and reads no pixels. `--print-capabilities` reports the same, now as schema version 3. See [Capabilities](docs/tools.md#capabilities).
- `wait_for_visual_change` and `wait_for_change_since` report `changed_once`, `currently_changed` and `settled`. A region that changed and then changed back now reads `changed_once: true` and `currently_changed: false`. Before, `changed: true` could not tell the two apart. `changed` keeps its meaning and equals `changed_once`.
- After you stop the agent with Esc or the Stop button, the session tab stays with an **Allow again** control. Press it with a mouse, touch or pen to let the agent act again without restarting the MCP client; its next action starts a new session. Allow again ignores injected input, UI Automation and window messages, so the agent cannot press it, and screen-reader or voice-control users still restart the client. Clients receive `notifications/controlfreak/session_rearmed`, and the recovery step after your stop is `allow_again`. A client stop (`stop_desktop_work`), a failure or a key that may still be held still needs a restart. No tool reopens input.
- Build identity: `get_server_status.build`, `--print-capabilities` and `controlfreak --version` report the version, Git `revision`, `dirty` marker, `target` triple and a `schema_version`, so you can tell exactly which source a running server was built from. A source archive without `.git` reports `unknown` (or `CONTROLFREAK_BUILD_REVISION`) and `dirty: null`. No build time, path, user or host name is included. `--version` keeps its first line. A release now fails if its package reports a dirty tree or a commit other than the tag.
- Tool profiles. Start the server with `--profile observe` to serve only tools that read the desktop, or with `--tools a,b,c` to serve only the named tools. A hidden tool is refused like an unknown tool, and `run_actions` refuses a batch whose step needs a hidden tool. A malformed flag stops the server at startup. `get_server_status` reports the active `profile`. Without a flag, every tool is served as before. See [Restrict the tools](docs/install.md#restrict-the-tools).
- `find_elements` reads the controls of one window through UI Automation: role, name, enabled and focus state, patterns, and bounds in display-local physical pixels that `click_mouse` accepts. Filter by `role` and `name`, or pass an earlier `element_ref` as `within` to read one subtree, such as a table row. It is read-only and needs no session. Results say `partial` and which limit (`max_depth`, `max_elements`, `timeout`, ...) cut them; an application that does not answer fails with `accessibility_unavailable` instead of an empty list. Password fields have no name, and values are never read. Queries run in a helper process with a deadline. Not yet checked on real hardware: browsers, custom-drawn apps and virtualized lists.
- `switch_virtual_desktop` reports `before_id`, `after_id` and `transition` (`confirmed_changed`, `confirmed_unchanged` or `unknown`) in `action`. Two known desktops confirm a result. After a switch to an empty desktop, where no window names a desktop, `confirmed_changed` needs the window left in front on the starting desktop to show that desktop is no longer current; any other missing reading gives `unknown`. `changed` keeps its old meaning for compatibility, so it can read `true` for a switch that was not confirmed: use `transition`. The desktop before the switch is now read while the server holds its input lock.
- A second `notifications/controlfreak/session_stopped` event, `stop_drained`, when work that was running at a user stop has finished.
- `input.split_character: true` when `type_text` or a `run_actions` `type_text` step stops between the two halves of an emoji or other non-BMP character. The application then holds half a character, so delete it before typing again. A stop, cancel or refusal still never sends the second half.
- `type_text` and the `run_actions` `type_text` step take an optional `timeout_ms` (1 to 300000) that limits how long typing may take. At the limit, typing stops between two keystrokes with reason `deadline_reached` (not retryable), `status: "partially_sent"` and the exact `input.sent_events`. Observe the text before typing the rest. Without `timeout_ms` nothing changes.
- `invalid_arguments` errors say which field is wrong: `error.details` has `path` (such as `steps[2].text`), `problem`, `expected`, `received_kind` and, for an unknown field, up to 32 `valid_fields`. `error.code` is unchanged.
- `click_text` accepts `match_mode` (`exact`, the default, or `substring`), the same name `find_text_on_screen` and `wait_for_text` use. `tolerant` is refused with `invalid_argument`, because a click needs a strict match. `exact_match` still works as an alias and no longer publishes a default; a value that contradicts `match_mode` is refused with `invalid_argument`.
- `list_virtual_desktops` reports `truncated: true` when more than 200 windows exist, like `list_windows`. Before, it dropped the extra windows without saying so.
- `read_text_in_region` returns at most 200 lines, 8000 characters and 128 KiB of lines, cut at a whole line. A cut result has `truncated: true` and `limit` (`lines`, `characters` or `bytes`), and its `text` ends with the last returned line. Read the rest with a region below that line.
- `observation.foreground_window` now describes a window in front that has no target reference, such as a popup menu, untitled dialog, tool window or cloaked window, as `{"id": null, "class_name", "process_id", "same_process_as_target"}`, never with its title. Before, it was `null`, the same as no foreground. `null` now means only that no window is in front. It is also reported with `observation.mode: none` and for every `run_actions` step except `wait`. A window with a reference keeps its `list_windows` shape. See `docs/tools.md`.

### Changed

- `wait_for_window` no longer picks the first of several matching windows. When more than one matches, it returns at once with `matched: false`, `window: null`, `match_count` and up to 20 `candidates`, and approves none: pick one by its `id` or narrow the criteria. One match works as before, and every result now has `match_count` and `candidates`.
- The server instructions now say that ControlFreak cannot launch applications or run shell or browser scripts. [Opening an application](docs/tools.md#opening-an-application) shows the hand-off: the host opens the app, then `wait_for_window`, `begin_control_session` and `focus_window`.
- Esc stops the agent only while it is working. While the tab says it is waiting for the next action, Esc reaches your application, for example to close a menu, and the tab no longer shows "Esc to stop". The Stop button works in both states.
- A session now survives a move or resize of its window, including maximize and restore. The next action is refused once with `target_invalidated`, reason `target_moved` and `retryable: true`, and sends nothing. Observe again and act with the new coordinates in the same session. The window keeps its `target_ref`. A different window, process or desktop, or a changed display layout, still ends the session. An `observation_id` of the window from before the move is still refused.
- `tools/list` is 67,493 bytes instead of 104,995 (128,944 to 91,442 for a client that appends the server instructions to every tool). Every tool's `outputSchema` success branch now lists only its top-level fields with their types and allows other fields. Error branches are unchanged and still closed. `controlfreak --print-tools` prints the full contract with every field, and `docs/tools.md` describes it. Tool names, descriptions and input schemas are unchanged.
- Removed result fields: `downscale_factor` and `resize_method` from every screenshot (compare `image_width` and `image_height` with `source_bounds`), `effect_verification` (always `unverified`) from input results, `retry_action` from `completed` input results (every other status still sends `retry_action: false`), and `owner_instance_id` (always `null`) from `desktop_in_use` details. A completed `click_mouse` result is 108 bytes smaller, and it is sent twice: as structured content and as text.
- The OCR helper keeps one Windows OCR engine per language between calls (the default language and up to three others) instead of creating one per call. On synthetic text this saves about 0.4 ms per call: Windows already keeps its OCR runtime loaded in the helper, so only the first engine (3 to 11 ms) was slow, and that cost stays. A change to the Windows language list applies from the next call. A newly installed OCR language pack applies within 100 calls or one idle minute.
- `wait_for_visual_change` and `wait_for_change_since` use less CPU and memory per poll. A wait now keeps one screen reader and one comparison buffer instead of a new full-size frame every 100 ms. On synthetic frames, the work after each screen read drops from about 10 to 2 ms at 1080p and from about 35 to 7.5 ms at 4K. Comparison frames, fingerprints and thresholds are unchanged, so existing baselines stay valid.
- An `observation_id` point in a resized screenshot now maps to the source pixel under the centre of the image pixel instead of its top-left corner, so the click lands where the pixel shows. It can move by up to half an image pixel; unresized images are unchanged. The manual recipe in `examples/README.md` uses the same arithmetic.

## [0.2.3] - 2026-11-18

### Fixed

- Clicks, scrolls and drags no longer land on a different control of the approved window when another program confines the pointer (`ClipCursor`) or the user moves it during the action. The pointer is now checked against the requested point and the action refused before anything is pressed. A drag that ends off its end point still releases the button and reports `pointer_moved`, so observe before repeating it.

### Added

- `error.reason` `pointer_not_placed` (not retryable): Windows did not put the pointer on the requested point, usually because another program confines it. `pointer_moved` now means the pointer moved away from the requested point.

## [0.2.2] - 2026-11-17

### Changed

- Every input action waits for the approved window to respond and settle before it takes its screenshot. Clicks, scrolls, drags and moves used to wait a fixed 75 ms and keys at most 150 ms, so a menu that was still opening or a page that was still loading came back as the screen before the action, and agents captured the screen again to see the result. An action now returns once the window has changed and then stayed unchanged for 150 ms, after 500 ms if it never visibly changes, and after 2 seconds at most. Actions without a screenshot, including every `run_actions` step before the last, wait at most 500 ms. Fast windows still return in a few hundred milliseconds; animated pages take the full limit.
- The server instructions are about half as long (874 characters instead of 1,470). Some clients copy them into every tool description, so their tool list is smaller. Guidance that one tool needs stays in that tool's description.
- The `capture_window` description says that menus and popups are separate windows and do not appear in its screenshot.

### Added

- `observation.settle_ms` (0 to 10000) on input actions sets the longest wait for the window to settle. `0` keeps the previous short fixed wait.
- `observation.settle` in every input action result, and `settle` in each `run_actions` step, report how the wait ended: `settled`, `unchanged`, `still_changing` or `not_watched`, with `elapsed_ms`. An agent can tell a screenshot that shows the response from one that may be stale without capturing again.

## [0.2.1] - 2026-11-16

### Fixed

- A mouse, touch or pen click on the **Stop agent** button now stops the session. The button is a top-level window, and Windows sent its click notification to the desktop instead of to ControlFreak, so only accessibility tools (UI Automation Invoke) and Esc worked. The press is now handled by the button itself, after the same check that drops injected input.
- The pointer in the session tab's badge sits in the middle of its square. It was about 1 pixel left of center at 100% and 2 pixels at 200%.
- The **Stop agent** button matches the tab: the same dark surface, type and rounded corners instead of the gray system button, and it lightens under the pointer and darkens while pressed.
- The tab has the same outline in every state. Its shoulders now flare out under the lamp while an agent works, as they already did for "reading the screen" and "This PC is yours again".
- The tab's rim, the "Administrator" chip and the rule before the stop key are sharp at every display scale, including 125% and 150%.
- The Esc keycap in the one-row tab has the same space above and below it.
- The badge of "ControlFreak is reading the screen" is visible. It was drawn at a contrast of 1.5:1.
- The tab's shadow fades out at the shoulders instead of ending in a straight edge.
- `focus_window` can bring a background window to the front after the user has typed or clicked in another window, for example in the agent's chat. Windows lets a process take the foreground only while no user input has arrived since it started, and the server always starts before the user types the request, so the call failed with `activation_refused` until the user clicked the window themselves, and retrying could not help. When Windows refuses the server, it now asks once more through a short-lived helper copy of itself, which Windows allows. The helper sends no input, stays within the request's `timeout_ms` and ends at once on a stop. `input.activation_helper` reports when it was used.
- `type_text` is much less likely to garble text in busy applications. It used to send up to 50 characters in one burst, and an application that takes several queued keystrokes before translating them (Windows 11 Notepad while busy) received every one of them as the burst's last character: a typed greeting arrived as "Hello,!!!!!!!!!!!" while the tool reported `completed`. Each keystroke now goes alone, after the window with keyboard focus has answered a message twice with a 10 ms pause between, and the target is checked before every keystroke. Typing is slower as a result, roughly 70 characters a second.

### Added

- `platform_operation_failed` has a new `reason`, `target_not_responding`: the window with keyboard focus stopped answering for 5 seconds while text was typed, so typing stopped. `input.sent_events` shows how much was sent.

## [0.2.0] - 2026-11-14

### Added

- Every tool has a `title`, and annotations are consistent: every input tool is `destructiveHint: true` and `openWorldHint: true`. `stop_desktop_work` is now annotated destructive, because it closes input permanently, and is listed last. Its description tells the model to use `end_control_session` to finish normally.
- `focus_window`, `capture_window` and `wait_for_window` accept `target_ref` as an alias of `window_id`. Giving both is refused unless they are equal.
- `switch_virtual_desktop` takes `target_ref` as an optional field. Without it the session's approved window, or the foreground window, is used. The switch still runs the input-desktop and foreground checks and ends the session.
- `display_id` is optional wherever a tool took it, defaults to the primary display, and accepts `"primary"`. Explicit captures accept `native: true` to keep full resolution.
- `run_actions` accepts a `wait` step (`wait_ms` from 1 to 5000, at most 15000 per call, never the last step).
- Every error has `error.retryable`, and `platform_operation_failed` has a stable `error.reason` (`pointer_moved`, `key_held`, `input_interleaved`, `cancelled`, `ocr_unavailable`, `input_blocked`, `desktop_work_stopped`, `worker_failed`, `os_call_failed`, `backend_unavailable`). `target_invalidated` also has a `reason` (`not_foreground`, `foreground_changed`, `observation_stale`, `foreign_destination`, `destination_unidentified`, `own_indicator`, `target_changed`) and a truthful `retryable`, so a recoverable refusal can be told from a fatal change without reading the message. Reasons come from typed causes set where the failure happens, not from message text. Error codes are unchanged.
- `press_keys` accepts punctuation (`comma`, `period`, `slash`, `semicolon`, `quote`, `left_bracket`, `right_bracket`, `backslash`, `minus`, `equals`, `backtick`, or the character itself), numpad keys, `print_screen`, `caps_lock`, `scroll_lock`, `num_lock`, `pause`, `menu`, volume and media keys, and the aliases `up`, `down`, `left`, `right`. An unknown key is refused with the nearest valid name.
- `list_windows` lists visible owned windows such as dialogs, with an `owner` field holding the owner's target reference. `focus_window` and `capture_window` accept them.
- The taskbar, secondary taskbars, the desktop and the Start and Search surfaces can be approved as targets. They are recognized by window class and by the verified program that owns them, and treated as present on every virtual desktop. There is still no tool that launches applications.
- `capture_window` reports `capture_method` `windows_print_window` when the window rendered itself and `windows_gdi` when its screen rectangle was copied.
- The session tab gets a **Stop agent** button that works with a mouse, touch, pen and accessibility tools (UI Automation Invoke). Injected input, which is all the agent can send, cannot press it. Physical Esc still stops a session.

### Changed

- Every `outputSchema` accepts the error result as well as the success result, so clients that validate `structuredContent` can read errors. A test validates a real error for every tool against its published schema.
- `tools/list` is 14.1% smaller, with the same accepted and returned shapes: 115,810 bytes before, 99,477 bytes after (`--print-tools`, compact JSON; output schemas 75,205 to 61,965 bytes). The guard test allows 102,400 bytes. Descriptions lead with preconditions and recovery, and the server instructions are shorter. They now state the foreground rule, that dialogs of the approved application are accepted, that `stop_desktop_work` is permanent and that display IDs default to the primary display.
- Explicit captures (`capture_display`, `capture_region`, `capture_window`) are 1280 px wide by default, like action screenshots, instead of native resolution. Pass `native: true` for full resolution. `max_width` and `native` cannot be combined.
- All wait tools accept `timeout_ms` from 0.
- The six read-only observation tools (`read_text_in_region`, `find_text_on_screen`, `wait_for_text`, `wait_for_window`, `wait_for_visual_change`, `wait_for_change_since`) stay available after a stop. A stop cancels a wait that is already running.
- An `observation_id` from a window capture maps points only while that window is unchanged. If the window moved, resized or closed, the point is refused with `invalid_argument`.
- A failed foreground activation tells the agent that the user may need to click the window first.
- Installer configuration parse errors give the line and column, never the content.
- A control session is admitted only after the Esc keyboard hook is confirmed installed (bounded wait of 2 seconds). If the hook cannot be installed the session is refused with the reason, instead of running without a working Esc stop.
- A window of the approved target's own process (its dialogs, popup menus and drop-downs) may hold the foreground and receive pointer input, with the integrity check applied to that window. A window of another process is still refused. For `explorer.exe` targets only the target's own dialogs and popup menus count.
- A wrong foreground window, keyboard-focus window or pointer destination (another process, a higher-integrity window, an unreadable window, or no foreground at that instant) now refuses only that action. The reference and the session target are kept, and the next action checks the live foreground again. Changes to the target itself still end the session's approval.
- A failed `focus_window` (refused or timed out) no longer ends the session, so the retry its error asks for works. Inside a session `focus_window` accepts a window of the approved application's process, such as a dialog, and a dialog taking the foreground during activation is no longer treated as a change of owner.
- A point under the Stop agent button is refused with reason `own_indicator` and a message that names the button, instead of the generic other-process message. The Stop button accepts only input from hardware, so posted messages and unreadable origins no longer press it.
- Targets in `ApplicationFrameHost.exe`, and targets whose program file cannot be read, use the same owner-chain rule as `explorer.exe` targets.
- `press_keys` refuses a named punctuation key that the active keyboard layout types only with Shift or AltGr, with an error that suggests `type_text`, instead of sending the US key.
- Double and triple clicks validate the target again before every press, not only before the first.
- `capture_window` renders on a watchdog thread with a 2-second deadline, skips windows that are flagged as hung and falls back to the screen copy (`windows_gdi`), so a hung window cannot block a capture.
- `list_windows` says in its description that owned dialogs are listed.
- `press_keys` and `type_text` handle held keys the same way: an Enter or Tab segment of `type_text` is refused with `key_held` if the person already holds that key, before anything of that segment is sent. Text sent earlier stays sent and is reported.
- `wait_for_text` reuses the previous pass only when a fresh read of the region matches a fingerprint of the exact frame that recognition read, and the foreground, window set and desktop are unchanged. Recognition reports that fingerprint, so a transient frame can no longer leave a stale answer in place until the timeout, and an unreadable comparison always recognizes again.
- `focus_window` no longer reports a fatal-looking `target_changed` when the window in front cannot be given a target reference (for example a shell surface or no foreground at that instant). It keeps the raw handle of that window and carries on.
- The `focus_window` description says it accepts the approved window or, inside a session, a dialog of the same application. `docs/tools.md` now separates the retryable foreground refusals (`target_invalidated` with a `reason`, recover with `focus_window`) from the higher-integrity ones (`higher_integrity_target`, `target_integrity_unavailable`, no `reason`, `focus_window` cannot recover them).
- A click batch that only releases the button and modifiers is no longer validated, so a pointer nudge or foreground change during the 20 ms hold cannot turn a completed press into an error. Every batch that presses is still validated.
- A packaged (UWP) app target, whose frame belongs to `ApplicationFrameHost.exe` and whose content window belongs to the app, now accepts input to the content window hosted inside its own frame. The integrity check still runs on the window that is actually hit or focused, and a hosted pid never widens the rule for another kind of target.
- A render that panics no longer leaves the single `capture_window` render slot taken, which would have made every later window capture copy the screen. The chord form of the layout refusal tells the agent to name the layout's own key combination, and the first-read listener removes itself once the tab is up.
- `type_text` presses Enter for `\n`, `\r\n` and `\r` and Tab for `\t`, instead of sending them as Unicode characters.
- `click_text` matches words inside OCR lines and clicks the centre of the matched words instead of the centre of the whole line. `find_text_on_screen` reports the matched-word box. Two matches in one line are ambiguous.
- `capture_window` renders the window itself, so a covered window is captured as itself, and falls back to a screen copy.
- Mouse clicks hold the button for 20 ms. `drag_mouse` always travels in several steps over at least 120 ms.
- Target validation reuses identity and integrity results for 250 ms within one input lock, the settle watcher and `wait_for_text` reuse their GDI objects and pixel buffers, screenshots are encoded without a second full-frame RGB copy, and `wait_for_text` skips OCR while the region and foreground are unchanged.
- The low-level keyboard hook for Esc is installed only while a session is owned, on a dedicated thread, and removed when the session ends. The tab says "Press Esc to stop" only after the hook is confirmed installed.
- The session tab and Stop button start with the first screen read or the first session, and the Esc monitor with the first session. If they cannot start, the server still runs, read-only tools work, and sessions are refused with the reason. A tab failure after start-up still fails closed, and the reason is now kept in refusals, `get_server_status` and standard error.
- Captures and OCR show a brief "ControlFreak is reading the screen" state on the tab without claiming a session or installing a keyboard hook, even before any session has run. A tab that cannot start never breaks a read. The waiting tab says "ControlFreak is waiting for the next action", and the tab returns to dormant 1 second after a normal session end.
- The indicator no longer polls while idle: the tab thread, the lamp helper and the stop notification wait for events (with a safety wake-up every 2 to 5 seconds), the session worker polls only while a session is owned, and an idle lamp-helper actor polls twice a second. Lock and desktop-switch detection during a hold is unchanged.
- Failed helper shutdowns are retried with a growing delay and abandoned after about a minute, with the reason on standard error.
- Apps & Features and `winget list` now show the app as `ControlFreak` instead of `ControlFreak version <version>`. The version stays in its own column.
- The control indicator is redesigned. The 230-pixel blue glow around every display and the navy bar are replaced by a steady 4-pixel turquoise lamp along the top of every display, and a tab hanging from it on every display that reads "An agent is using this PC", names ControlFreak and shows "Press Esc to stop". The tab says whether the agent is working or waiting, keeps an "Administrator" label for elevated servers, says when keys are being released, and confirms "This PC is yours again" when a session ends. After a cleanup failure the lamp turns into a double amber line, which High Contrast and colour-blind users can tell apart by shape, and the tab explains how to release a held key or mouse button. Unlike the old bar, the tab follows virtual desktop switches, and screen readers can read its message from the window name, with system alerts when a session starts, stops or ends. The tab uses the Inter typeface, embedded in the executable; its license is in THIRD-PARTY-NOTICES.md, which is now installed with ControlFreak. The glow helper protocol gains a `TONE` command for the amber lamp.

### Fixed

- `switch_virtual_desktop` with `steps` above 1 now completes: only the first shortcut requires the approved window to be on the current desktop and in front. Later shortcuts check cancellation, the unlocked Default input desktop, that the approved window is still the same live window with unchanged bounds and display layout, and the integrity of the window that now has the foreground and focus. A failure part-way reports the shortcuts already sent as partial input.
- `click_text` refuses with the retryable reason `observation_stale` (the session is kept) when the foreground or window set changed while the screen was read, or the window in front cannot be identified, instead of the fatal `target_changed`.
- `type_text` refuses an Enter or Tab if Ctrl, Alt, Shift or Win is held at that moment.
- A second `capture_window` made while one is rendering waits for it, within the same 2 seconds, instead of copying the screen. If that render was already given up on, later captures copy the screen at once instead of waiting.
- The `wait_for_text` result cache is dropped if recognition read another rectangle than the pixel watch, and the watch is rebuilt, with the cache cleared, when the region's rectangle changes mid-wait.
- Clients that validate `structuredContent` against `outputSchema`, such as the official TypeScript SDK, no longer throw on an error result.
- The lamp helper no longer exits when the foreground window has no virtual desktop, such as the taskbar, the desktop or Start. It stays on its current desktop, so shell windows in front no longer cancel input or block new sessions.
- GitHub release notes no longer break each changelog entry mid-sentence. Wrapped entries are joined into single lines when the notes are generated.
- A session can no longer be admitted on an Esc hook that belongs to the previous session and is about to be removed. The hook is confirmed per session.
- An `observation_id` for a window image is checked against that window directly, so a window missing from the 200-entry `list_windows` cap is no longer treated as closed.

### Known limitations

- The Windows executables are not code signed, because that needs a certificate.
- The lamp helper and the session tab still run as separate processes.
- There is no human approval step before a session starts. Run ControlFreak only for MCP clients you trust.
- Same-process binding is by process, not by window: any window of the approved application's process counts while a session lasts.
- Shared host processes other than `explorer.exe` and `ApplicationFrameHost.exe` are not narrowed.
- Input to packaged (UWP) apps relies on the frame's hosted `Windows.UI.Core.CoreWindow` content window. It is covered by synthetic facts only and has not been tried against a real packaged app.
- `PrintWindow` cannot be cancelled once started. After a timeout one abandoned render stays parked until the program answers, and window captures copy the screen meanwhile.
- The new input, capture, key mapping and Stop button behavior is covered by fakes and synthetic fixtures. It is not yet verified on a real desktop with several displays, mixed DPI, non-US keyboard layouts or physical touch and pen input.

## [0.1.0] - 2026-10-18

### Added

- Release files have GitHub build provenance attestations. `gh attestation verify <file> --repo
  Subhransu-De/ControlFreak` confirms that a download, or the `controlfreak.exe` inside the ZIP,
  was built by this repository's release workflow. The recorded source commit is the `main`
  commit the release started from, not the release commit that adds the version number.
- PRIVACY.md describes what the server reads, returns to the MCP client and keeps in memory, and
  what the setup program changes. It is installed with ControlFreak.
- Every tool now publishes an `outputSchema`. The 14 tools that lacked one (`stop_desktop_work`,
  `get_server_status`, `begin_control_session`, `end_control_session`, `capture_display`,
  `capture_region`, `capture_window`, `wait_for_visual_change`, `wait_for_change_since`,
  `capture_visual_baseline`, `read_text_in_region`, `find_text_on_screen`, `wait_for_text`, and
  `wait_for_window`) describe their `structuredContent`. Screenshot and wait results share one
  image-metadata definition. Error results keep the common `error` envelope and are not covered by
  these schemas.

### Changed

- The README is now a short overview. Tool behavior, control sessions and full setup details
  moved to the `docs/` folder.
- The Esc monitor thread now blocks on a message-aware wait (100 ms poll) instead of waking
  about 100 times per second, while still answering keyboard hook callbacks immediately.
- The desktop glow holds a steady opacity instead of breathing when Windows animation effects are
  off; level changes still fade, and the setting is re-read during a session. The session control
  bar paints with the system highlight colors when High Contrast is on.
- Session admission failures now carry their own top-level `error.code` with `error.retryable` and
  `error.details`, instead of `tool_execution_failed` with the raw JSON repeated in a reason. A
  busy desktop is `desktop_in_use` (details: `owner_instance_id`, `retry_after_ms`,
  `session_state`, `remedy`). A shutting-down server is `server_shutting_down`, and a session
  that is still closing is `session_closing`. After Esc or `stop_desktop_work`, every request
  that needs admission returns `desktop_work_stopped` instead of `platform_operation_failed`. An
  unusable control environment is `control_environment_unavailable`, and a broken arbitration
  mechanism is `desktop_arbitration_unavailable`. Indicator failures keep `tool_execution_failed`
  with `details.code` `indicator_unavailable`.

### Fixed

- The manual Pi setup path is `%USERPROFILE%\.pi\agent\mcp.json`. The README previously gave
  `%USERPROFILE%\.config\mcp\mcp.json`, which Pi does not read.
- The session control bar no longer blocks input. Pointer actions aimed at the strip it covers
  now reach the window beneath instead of being refused as a different window, physical clicks
  pass through it, and it never takes focus. It stays excluded from screen capture.
- Base64 encoding of screenshot data now runs on the blocking worker, after the last cancellation
  check, instead of on a Tokio worker. A cancelled request is no longer encoded. The cost appears
  as the `encode_base64` stage in `stages_ms`. PNG output is unchanged: 8-bit RGB.

## [0.1.0-alpha.2] - 2026-10-16

### Added

- `run_actions` runs up to 16 click, scroll, `type_text`, and `press_keys` steps on one approved
  target with one final observation. All step arguments are validated before the first step, the
  batch stops at the first failure, and each step reports `completed`, `failed`, or `skipped`.
- `wait_for_text` repeats OCR discovery in a region until text appears or disappears, bounded to
  30 seconds, and returns the final pass.
- Every screenshot carries an `observation_id`. `click_mouse`, `move_mouse`, `scroll_mouse`, and
  `drag_mouse` accept it with `image_x`/`image_y` as an alternative to display coordinates, and
  the server maps the point through the screenshot's crop and resize.
- Per-stage timings (`stages_ms`) in the `tool_completed` stderr event, `get_server_status`
  recent operations, and response `_meta`, plus a synthetic capture benchmark.

### Changed

- Key and text actions return once the approved window has visibly responded and then stayed
  unchanged for 60 ms, instead of always waiting 150 ms. Windows that never visibly respond keep
  the previous wait. Pointer actions keep their fixed 75 ms wait, which a safe stillness window
  could not shorten.
- One OCR helper process is kept warm between requests and recycled after errors, timeouts,
  cancellation, 100 requests, or a minute idle. `read_text_in_region` takes about half as long.
- Target checks share one virtual-desktop manager instead of activating one per check, and glow
  indicator commands are delivered without poll delays. A click without a screenshot takes about
  a third of its previous time on a live test window.
- Screenshots are downscaled by exact area averaging, which keeps thin text strokes, and encoded
  as RGB PNG at a faster compression level. `resize_method` reports `area_average`.
- `list_windows` returns `truncated` when more than 200 windows exist and issues references only
  for returned windows. `wait_for_window` searches every eligible window.
- A broken desktop-arbitration mutex is reported as `desktop_arbitration_unavailable` without a
  retry hint, instead of as a busy desktop.

### Fixed

- The stop-key hook no longer delays every keystroke on the system by up to 10 ms while a server
  runs.
- `click_text` refuses if another input action ran while its OCR was in progress, and clicks and
  scrolls refuse if the cursor moved after validation.
- An armed session target is no longer evicted from the reference cache by observation churn.
- `wait_for_change_since` refuses a baseline after its display moved, resized, or disappeared.
- `type_text` never ends an input batch on half of a surrogate pair.
- OCR helper output is read with a size limit.

## [0.1.0-alpha.1] - 2026-10-16

### Changed

- MCP discovery probes preserve subsequent classic initialization. Modern inline clients receive
  conservative tool-list cache hints through rmcp 3.5.1.

- Input actions and control sessions now require an opaque `target_ref`; `focus_window` uses
  `window_id`. Sessions refuse target changes, stale window/process identities, incompatible
  observation geometry, desktop changes, focus theft, and pointer hits on other windows.
- Foreground activation now retries within a configurable 100 to 5000 ms budget, reports attempts
  and elapsed time, and distinguishes refusal, settle timeout, invalidation, and integrity errors.

### Added

- Add a navy bar centered near the top of the primary display with white control-session text and physical Esc to stop. Notify the MCP client when the user stops control. Keep the client stop tool, request cancellation and ownership through cleanup; require a user restart to re-arm.
- Cancel queued input and visual waits, track OCR draining, and release only acknowledged held inputs after partial dispatch.

- Structured OCR no-match and ambiguity errors with bounded candidate metadata and recovery
  guidance. Successful text clicks report the matching tier and selected bounds.
- Opt-in tolerant OCR discovery with Unicode, whitespace and punctuation normalization,
  bounded adjacent-line joining, and optional single-character OCR-confusion matching.
  Strict click authorization remains separate from discovery.

- Fixture-tested agent recipes for observation, crop mapping, verification, visual waits,
  partial-input recovery, and atomic dragging. Export published tool descriptions and schemas
  with `--print-tools`.

### Fixed

- Preserve JSONC line comments and line endings during setup and cleanup,
  including lone carriage returns, with jsonc-parser 0.34.0. Keep JSON5
  extensions disabled.
- Report held keys and buttons as input refusals with release guidance, without implying Windows blocked a dispatch.
- Check text-click uniqueness across all recognized lines before clicking, so search result
  limits cannot hide duplicate or unique exact matches. Apply case and surrounding-whitespace
  handling consistently when selecting click targets.
- Preserve cumulative input delivery and release-cleanup status across action failures,
  cancellation, and worker failure. Report post-action observation failures separately and
  prevent automatic replay of partial or uncertain input.
- Make normal, partial, and unverified action results conform to published MCP output schemas,
  with client-side schema validation over a synthetic MCP transport.

### Changed

- Replace the desktop-edge particles with a continuous, inward-fading glow spanning 230 physical
  pixels, with a soft bright core and a 4.7-second breathing cycle. Between-action sessions retain
  the glow at 48% strength; elevated sessions retain red styling.
- Upgrade the MCP SDK to 3.4.0 for lifecycle-aware cancellation and first-request
  dispatch fixes, and migrate server configuration to its supported API name.

## [0.1.0-alpha] - 2026-09-16

### Added

- Optional uninstall configuration cleanup handles each client independently and never blocks
  application removal. Unchanged files are retained when preparation fails; failed writes attempt
  rollback, with explicit recovery warnings if rollback fails. Ownership is invalidated before
  cleanup so leftover receipts cannot claim recreated manual entries. Unfinished profiles retain receipts.
- Configuration backups refuse EFS-encrypted source files rather than exposing plaintext.
- Configuration ownership is preserved across client profile path changes and committed only
  after a successful write. Malformed configurations and damaged receipts remain untouched.

- Manual release workflow that prepares version files and dated changelog entries, verifies
  Windows packages, and creates the release commit, Git tag, and GitHub Release.

- Unsigned per-user Windows x64 setup executable with location selection, optional MCP configuration
  for Codex, Claude Code, Claude Desktop, Pi, and OpenCode, and per-client installation results.
- Configuration backups, automatic updates for selected clients, upgrade/downgrade checks, silent setup,
  and conditional removal of installer-created MCP entries during uninstall.
- Installer and portable release verification before publication, including checksums, executable
  version identity, piped MCP startup, synthetic client profiles, and installation lifecycle checks.
- Statically linked MSVC runtime for Windows packages, avoiding a separate VC runtime installation.
- Rust `cargo xtask` commands for compiler setup, packaging, verification, and release publication.
- Blocking process names and PIDs in separate bullet points, clear file-in-use instructions,
  and a Try Again button that repeats installation checks. Diagnostics use read-only Windows
  Restart Manager queries.

- Native Windows STDIO MCP server with twenty-four computer-use tools.
- Multi-display discovery, proportional screenshots, bounded region and window capture, and cursor
  markers.
- Mouse movement across displays, left/right/middle clicking, dragging, and horizontal or vertical
  scrolling.
- Unicode text input and case-insensitive keyboard chords without clipboard access.
- Window discovery, focus, capture, waits, and window-backed virtual desktop discovery and
  switching.
- Local Windows OCR, text search, and fail-closed unique text clicking. The OCR engine runs in an
  isolated child process with a bounded lifetime.
- Visual baselines and server-side visual-change waits for reliable post-action verification.
- Cropped, metadata-only, or disabled post-action observations to control image overhead.
- Explicit control sessions through `begin_control_session` and `end_control_session`, with an
  optional `expected_seconds` hint and an inactivity timeout as the backstop when a client forgets
  to end the session.
- Click-through animated desktop-edge glow that shows when a client owns the desktop. It stays at a
  dim `ARMED` level between tool calls and a bright `ACTING` level during a mutation, so model
  thinking time no longer makes it blink. The glow is excluded from captures.
- Glow hold tuning through `CONTROLFREAK_GLOW_HOLD_MS` and `CONTROLFREAK_GLOW_MAX_HOLD_MS`, and an
  opt-in indicator troubleshooting log through `CONTROLFREAK_GLOW_ERROR_LOG`.
- Desktop arbitration across clients, displays, and virtual desktops. A second ControlFreak server
  is refused while the first owns the desktop.
- The indicator runs as a native helper mode of the same executable. It does not launch PowerShell
  and does not write executable scripts to disk. A per-helper Windows job object contains it when
  one can be created; if that fails the helper still starts, with cooperative cleanup only, and
  `get_server_status` reports whether containment is active.
- Opt-in elevated operation. The server refuses an inherited elevated token unless it is started
  with `--allow-elevated`, and an elevated session renders the glow in red instead of blue.
- Process and operation diagnostics with payload-free lifecycle events, per-call `gap_ms`, and
  consistent structured errors.
- `--print-capabilities` and `--version` command-line options, and a `get_server_status` tool that
  reports session state, hold, indicator health, helper restart count, and security context.
- Install-from-source instructions and MCP client setup for Codex, Claude Code, Pi, and OpenCode.
- MIT `LICENSE` file, a `license` field on every workspace crate, and the license text in the
  packaged release archive.
- Daily Dependabot checks for Cargo and GitHub Actions.
- Automatic assignment of every opened, reopened, or review-ready pull request to the repository
  owner.

### Security

- No application-launch, shell, filesystem, clipboard, registry, network, or elevation tool. This is
  a tool-surface boundary, not a sandbox: keyboard input can still reach anything an already-running
  application exposes.
- Every state-changing action revalidates the unlocked interactive `Default` input desktop and the
  target process integrity immediately before injection. A target above the server's integrity is
  refused with `higher_integrity_target`, and an unverifiable target with
  `target_integrity_unavailable`.
- The UAC secure desktop, the lock screen, disconnected sessions, and non-default input desktops
  stay blocked even when `--allow-elevated` is present.
- Input tools fail closed when the indicator cannot be shown: the operation is refused admission
  rather than run dark. Indicator failure part-way through an operation is delivered as an
  asynchronous cancellation, so a timed pointer move can still complete the frame already in
  flight.
- Atomic click and drag sequences always attempt to release held inputs.
- Missing or ambiguous OCR targets fail before input is injected.
- Diagnostic events exclude screenshots, typed text, OCR contents, tool arguments, and window
  titles. Nothing is written to disk by default. Setting `CONTROLFREAK_GLOW_ERROR_LOG` opts into an
  append-only log at the given path that records indicator helper lifecycle, helper stderr, and
  error text; it still carries no desktop content.

### Known limitations

- Windows x86-64 is the only supported platform.
- Input is not yet bound to an approved window. The guards check the input desktop and the target
  process integrity immediately before injection, but not target identity, so a focus change between
  observation and mutation can send input to the wrong window.
- There is no emergency stop.
- Operation diagnostics are held in memory and there is no sanitized export. The only disk output is
  the opt-in `CONTROLFREAK_GLOW_ERROR_LOG` indicator log.
- UI Automation accessibility-tree inspection is not implemented; OCR and coordinates are used.
- GDI capture may not reproduce protected video or HDR content accurately.
- The supported Windows virtual desktop API cannot enumerate empty desktops or expose desktop names
  and ordering.
