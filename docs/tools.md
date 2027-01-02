# Tools

ControlFreak exposes 29 MCP tools. Every tool publishes a title, an input schema, an `outputSchema` and annotations. Export the full contract with `controlfreak --print-tools`.

- Tools are listed in the order an agent needs them. `stop_desktop_work` is last.
- Every input tool is annotated `destructiveHint: true` and `openWorldHint: true`. `stop_desktop_work` is also destructive, because it closes input permanently. Use `end_control_session` to finish normally.
- Every `outputSchema` accepts both the success result and the error result of its tool, so clients that validate `structuredContent` (such as the official TypeScript SDK) can read errors. Refused input actions carry their progress fields next to `error`.
- `tools/list` publishes a compact `outputSchema`. Each success branch names its top-level fields with their JSON types (or their fixed values) and allows other fields. The error branch is complete and allows no other fields. `controlfreak --print-tools` prints the same tools with the full result contract, which describes every field and allows no others.

## Tool list

Observation tools read the desktop and never need a control session. Input tools change the
desktop and run inside a [control session](sessions.md).

| Tool | Kind | What it does |
| --- | --- | --- |
| `list_displays` | Observe | Active displays with IDs, primary flag and bounds in physical pixels. |
| `capture_display` | Observe | Screenshot of a display. |
| `capture_region` | Observe | Screenshot of a rectangle, 1280 px wide unless `max_width` or `native` is set. |
| `capture_window` | Observe | Screenshot of a window's visible frame, without focusing it. The window renders itself (`capture_method` `windows_print_window`), so windows covering it do not appear. The render is bounded: a window that Windows flags as hung is not asked, and one that does not answer within 2 seconds is given up on. The screen rectangle is then copied (`windows_gdi`), which shows whatever covers the window, so `capture_method` says which one you got. Menus, popups and dropdowns are separate windows, so they appear only with `include_popups: true`. That adds the visible menus (`#32768`), drop-down lists (`ComboLBox`) and untitled popups owned by the window, at most 8, that belong to its application by the same rule as input (see Targets); a window of another process never appears. Each popup is cut to the window's display, `source_bounds` is the smallest rectangle around the window and those parts, and parts of it outside them are copied from the screen. Those parts, and a window or popup copied from the screen (`windows_gdi`), show whatever covers them, including other applications. `included_windows` lists the popups, topmost last, with `class_name`, `process_id`, `bounds` and their own `capture_method`, never a title. Every window in one call renders within the same 2 seconds. Without `include_popups` the result has no `included_windows` and is unchanged. Only one render runs at a time: a second `capture_window` call made meanwhile waits for it while it is still rendering, within the same 2 seconds, and copies the screen if that time runs out; if that render was already given up on, the screen is copied at once. Every screenshot result reports `capture_method` as one of `windows_print_window` or `windows_gdi`; display and region captures always report `windows_gdi`. |
| `list_windows` | Observe | Visible titled windows, including owned dialogs (with an `owner` field), foreground first. At most 200. |
| `find_elements` | Observe | Controls of one window from UI Automation: role, name, state, patterns and bounds. Read-only, needs no session. See [UI elements](#ui-elements-ui-automation). |
| `wait_for_window` | Observe | Wait for a window that matches title, class or process. Several matches return `match_count` and up to 20 `candidates` and select none. |
| `list_virtual_desktops` | Observe | Windows grouped by virtual desktop, with the current one marked. Includes windows on other desktops, which `list_windows` leaves out. Groups at most 200 windows, those of the current desktop first; `truncated: true` means more exist. |
| `read_text_in_region` | Observe | OCR lines and words with bounds. At most 200 lines, 8000 characters and 128 KiB of lines; see Text (OCR). |
| `find_text_on_screen` | Observe | Find text with OCR. Discovery only. |
| `wait_for_text` | Observe | Repeat OCR until text appears or disappears. |
| `capture_visual_baseline` | Observe | Save how a region looks now, for a later wait. |
| `wait_for_change_since` | Observe | Wait until a region differs from its baseline and settles. |
| `wait_for_visual_change` | Observe | Wait until a region changes from how it looks now and settles. |
| `get_server_status` | Observe | Version and `build` identity, privileges, DPI awareness, session and stop state, input admission and the recovery step after a stop, the tool profile, `capabilities` (OCR and helper readiness, hard limits, forbidden tool families), recent operations. |
| `begin_control_session` | Session | Reserve the desktop for one approved window. |
| `end_control_session` | Session | Release the desktop after pending actions finish. Reports `closed`, `closing` or `not_owned`. |
| `stop_desktop_work` | Session | Emergency stop: cancel all desktop work and close input until the server restarts. |
| `focus_window` | Input | Restore and focus a window, switching to its virtual desktop if needed, then verify it is in the foreground. |
| `move_mouse` | Input | Move the pointer. With `observation.region`, the result carries that region cropped after the move, for example a hover tooltip. |
| `click_mouse` | Input | Click, with optional modifiers. |
| `drag_mouse` | Input | Press, move and release in one call. The pointer travels in several steps over at least 120 ms, holding the button for 20 ms before and after the move. |
| `scroll_mouse` | Input | Scroll vertically or horizontally at a point. |
| `press_keys` | Input | Send a key or key chord. Letters, digits, F1 to F12, punctuation, the numpad, system keys and media keys; see Keys below. |
| `type_text` | Input | Type Unicode text without the clipboard. Line breaks and tabs are pressed as Enter and Tab. |
| `click_text` | Input | Click the unique OCR text that matches, at the matched words. |
| `switch_virtual_desktop` | Input | Switch one or more virtual desktops (`steps`) left or right. |
| `act_on_element` | Input | Invoke, toggle, expand or collapse one `find_elements` element of the approved window, only while that window itself is in front. See [Element actions](#element-actions). |
| `run_actions` | Input | Up to 16 clicks, moves, scrolls, keys, text and wait steps in one call. |

## Tool profiles

The server can start with fewer tools: `--profile observe` serves only the tools of kind Observe above plus `end_control_session` and `stop_desktop_work`, and `--tools a,b,c` serves only the named tools. See [Restrict the tools](install.md#restrict-the-tools) for the flags and client examples.

- `tools/list` lists only the served tools, and `tools/call` accepts exactly those. A hidden tool is refused with the same `invalid_arguments` error as a tool that does not exist (`unknown ControlFreak tool '<name>'`), before any session, lock or indicator.
- `get_server_status`, `end_control_session` and `stop_desktop_work` are served in every profile.
- `scroll_mouse` offers `read_text` only when the profile also serves `read_text_in_region`. A hidden OCR request fails before scrolling or reserving the desktop.
- `run_actions` checks every step before the first one runs: a click step needs `click_mouse`, a move step `move_mouse`, a scroll step `scroll_mouse`, a `type_text` step `type_text` and a `press_keys` step `press_keys`. A step whose tool is hidden refuses the whole batch with `invalid_argument` and `status: "not_started"`. A `wait` step needs no tool.
- `get_server_status` reports `profile`: `name` is `full` or `observe`, and `tool_allowlist` is the `--tools` list in tool-list order, or `null`.
- The server's MCP instructions add one sentence when a profile hides tools.

## Opening an application

ControlFreak cannot launch applications or run shell or browser scripts (see `capabilities.forbidden_families` in [Capabilities](#capabilities)). The host that runs the agent opens the application, and ControlFreak takes over once its window exists:

1. The host starts the application, for example with its own shell or launcher tool.
2. `wait_for_window` with `title_contains`, `class_name` or `process_id` waits for the window, up to `timeout_ms`.
3. `begin_control_session` with the window's `id` as `target_ref` approves it.
4. `focus_window` brings it to the foreground, then the input tools control it.

`wait_for_window` results:

| Result | `matched` | `timed_out` | `window` | `match_count` | `candidates` |
| --- | --- | --- | --- | --- | --- |
| One window matched | `true` | `false` | That window | `1` | `[]` |
| Several windows matched | `false` | `false` | `null` | How many matched | The first 20, in `list_windows` order |
| None before the timeout | `false` | `true` | `null` | `0` | `[]` |

Several matches return at once and approve nothing. Pick a candidate by its `id`, or call again with narrower criteria, such as `process_id` from the host's launch.

## Targets

- Window IDs are opaque and issued by the server. Do not build them from HWNDs or PIDs.
- Get an ID from `list_windows` or a screenshot result, and pass it as `target_ref` to
  `begin_control_session` and to every input tool. `focus_window`, `capture_window` and `wait_for_window`
  take it as `window_id`, and also accept `target_ref` as an alias. Giving both is fine only when they
  are equal.
- `switch_virtual_desktop` takes `target_ref` as an optional field. When it is missing, the session's approved window is used, or the foreground window when no session has one. The switch ends the session, because the approved window is no longer on screen. Begin a new session on a window of the new desktop. With `steps` above 1, the first shortcut is checked like any other input, and later shortcuts are checked only for what still applies once the desktop has changed: cancellation, the unlocked Default input desktop, the approved window still being the same live window with an unchanged display layout and unchanged bounds (a move refuses the shortcut with `target_moved`, as for any input), and the integrity of the window that now holds the foreground and keyboard focus. The approved window is not required to be on the new desktop or in the foreground. A failure or cancellation part-way reports the shortcuts already sent as partial input.
- `list_virtual_desktops` is the only tool that lists windows on other virtual desktops. To work in one, pass its `id` to `begin_control_session`, then call `focus_window`: Windows switches to that desktop. Every other tool that looks for shown windows (`list_windows`, `wait_for_window`, `capture_window`) still covers only the current desktop, and `capture_window` says so when the window is on another one. Windows that Windows hides for another reason, such as a suspended Store app, are not listed.
- `list_virtual_desktops` takes the current desktop from the windows on it. On an empty desktop no window names it, so `current_known` is `false` and no desktop is marked as current. Empty desktops, desktop names and desktop order are never available.
- `switch_virtual_desktop` reports `action.before_id` and `action.after_id`, the desktop of the foreground window before the first shortcut and after the last one, and `action.transition`: `confirmed_changed` or `confirmed_unchanged` when both are known. A desktop is unknown when no window holds the foreground or Windows reports no desktop for it. After a switch to an empty desktop, the shell's own desktop window holds the foreground and names no desktop, so `after_id` is `null`. The server then asks Windows whether the window that was in front before the switch is still on the starting desktop and that desktop is no longer current, and reports `confirmed_changed` only if both are true. Every other case with an unknown desktop is `unknown`, and the input is still reported as sent. This was checked on the CI runner by a switch to an empty desktop, using Explorer's own record of the current desktop (`smoke/switch-to-empty-desktop` in [E2E scenes](scene-e2e.md)). `action.changed` compares the two raw values and is kept for compatibility, so it is `true` for a known desktop followed by an unknown one. Use `transition`.
- One session approves one target. End the session before approving another.
- A screenshot or OCR result includes `target_ref` only when the foreground window stayed the
  same during the capture. A null `target_ref` does not approve input.
- References expire 5 minutes after the last matching observation.
- Before each input, the server checks that the target is the same process and window, is on the current desktop, has the same display layout and the same bounds, and does not run at a higher integrity level, and that the target or a window of its own process is in the foreground.
- The target's own dialogs, popup menus and drop-downs belong to the same process, so they may
  hold the foreground and receive pointer input without a new session. A window of another
  process never does for input that names the target. For `explorer.exe` targets (File Explorer,
  the taskbar, the desktop) only the target's own dialogs and popup menus count, not the rest of
  the shell.
- A window that the target owns from another process, such as the file dialog a browser shows from a helper process, takes input in the same session when an action names it as `target_ref`. See [Owned windows of another process](#owned-windows-of-another-process).
- If the foreground, the keyboard focus or the pointer destination belongs to another process, cannot be identified, or does not exist at that instant, that action is refused and the session keeps its target. The error is `target_invalidated` with a `reason` that tells it from a fatal change (see Errors). Bring the target back with `focus_window` and try again; nothing else needs to be observed.
- If that window runs at a higher integrity level, or its integrity cannot be read, the action is refused with `higher_integrity_target` or `target_integrity_unavailable`, there is no `reason`, `retryable` is false, and the session keeps its target. `focus_window` is refused for such a window too, so it cannot take the foreground back; the user has to close or leave that window first.
- A point under the ControlFreak session tab's **Stop agent** button is refused with reason `own_indicator`. Screenshots do not show the button, which stands beside the words at the top centre of every display (32 device-independent pixels high, at the top edge). Pick another point, or use the keyboard.
- A packaged app's content window belongs to the app, not to the `ApplicationFrameHost.exe` frame that holds it. For a target that is such a frame, a window inside that very frame that belongs to the process of the frame's hosted content window counts as the target for pointer and keyboard destinations. Its integrity is checked like any other window's. Top-level windows of that process, and windows inside any other frame, are not accepted this way.
- `explorer.exe`, `ApplicationFrameHost.exe` (the frame of every packaged app) and any process whose program file cannot be read host unrelated windows, so for those targets only the target's own dialogs and popup menus count as the same application.
- If the target is moved, resized, maximized or restored, it is still the same window and keeps its session. The next action is refused once with reason `target_moved`, sends nothing, and the session's reference takes the window's new bounds. Observe again and act with coordinates from the new screenshot, passing the same `target_ref`; no new session is needed. A window that only moved keeps its reference, so `list_windows` and screenshots still return that `target_ref`. An action that started before the move was found, for example one waiting behind another action, is refused the same way, because it may hold coordinates for the old position. Every later move is refused once in the same way, including one during a long action such as a drag or a long text, which then stops as partial input. Display-local `x` and `y` are not changed by the move: they still name the same point on the display, which may now be a different part of the window, so take them from a screenshot taken after the move. An `observation_id` from before the move stays refused (see Coordinates).
- If the window itself changes (a different window or process, another virtual desktop, destruction), or the display layout changes (a display added, removed, moved or resized), the action is refused and the session target is cleared. A move that comes with such a change is cleared too. Observe again and approve the new target. Do not repeat the input on your own.
- Switching desktops invalidates a target. Capture again and approve the new reference.
- `list_windows` also lists visible owned windows such as dialogs. Their `owner` field is the
  target reference of the window that owns them. `focus_window` and `capture_window` accept them,
  and a dialog can be approved as a target of its own.
- The taskbar, secondary taskbars, the desktop and the Start and Search surfaces can be approved
  too, even though Windows reports no virtual desktop for them: they are treated as present on
  every desktop. They are recognized by window class and by the program that owns them, never by
  class alone. A screenshot taken while one of them is in front returns its `target_ref`.

`focus_window`:

- Call it after `begin_control_session`, and again when a window from another process took the foreground.
- Inside a session it accepts the approved window or a window of the same process, such as one of its dialogs, and a window that the approved one owns from another process (see [Owned windows of another process](#owned-windows-of-another-process)). Anything else needs a new session.
- A refused or timed-out activation (`activation_refused`, `settle_timeout`) leaves the session intact and is retryable, as its `retryable` says. Only a change of the approved window itself ends the session.
- `timeout_ms` defaults to 1000 and accepts 100 to 5000.
- It never sends keyboard or mouse input to get focus.
- For a window on another virtual desktop it makes the same request, and Windows switches to that desktop. The call succeeds only once the window is in front and no longer hidden, then waits 300 ms for the switch animation before the screenshot. The session stays open. The switch may take up to 1 second on top of `timeout_ms`. If a program that runs as administrator is in front on the current desktop, the call is refused with `higher_integrity_target`, as on any desktop.
- Windows lets a process take the foreground only under the conditions in Microsoft's [`SetForegroundWindow` documentation](https://learn.microsoft.com/en-us/windows/win32/api/winuser/nf-winuser-setforegroundwindow). The calling process must be a desktop app, the foreground process must not have locked foreground changes with `LockSetForegroundWindow`, and no menu may be active. In addition, one of these must hold: the foreground-lock timeout has expired, the caller is the foreground process, was started by it or received the last input event, there is no foreground window, or the caller or the foreground process is being debugged. Windows can refuse even then. The server starts before the user types a request in another application, so Windows usually refuses the server's own request, and sometimes grants it. When it refuses, `focus_window` asks once more through a short-lived copy of the server (`controlfreak --activation-helper`), started for this request only, which makes the same `SetForegroundWindow` call for the already validated window and exits. It may use only what is left of `timeout_ms`, at most 1.5 seconds, and a stop or cancellation terminates it at once. `input.activation_helper` reports it: `accepted`, `refused` or `failed` (it could not start, did not answer in time, was stopped, or found the window owned by another process). When its answer was lost after it may have made the call, `input.input_outcome` stays `unknown`. The field is absent when the helper was not needed.
- Errors: `activation_refused`, `settle_timeout`, `target_invalidated`, and the integrity errors.

### Owned windows of another process

Some applications show a dialog from another process: a Chromium-based browser's file dialog, the packaged-app file picker, out-of-process print dialogs. The dialog is owned by the approved window but belongs to a helper process, so input that names the approved window is refused while it is in front, and `focus_window` cannot put it behind. Instead, inside the same session, any input tool (`click_mouse`, `move_mouse`, `drag_mouse`, `scroll_mouse`, `press_keys`, `type_text`, `click_text`, `act_on_element`, `focus_window` and `run_actions`) can name the dialog as its `target_ref`, without `end_control_session` or a new `begin_control_session`:

- The refusal of input that names the approved window says so: `error.details.foreground` names the window in front with its `target_ref`, `owned_by_target: true` and `addressable: true`, and `next_step` is `switch_target`. Send the next action with that `target_ref`.
- The named window is accepted only when the approved window is still valid, as for its own actions; the named window has a live, unexpired reference with an unchanged identity, on the same virtual desktop; the approved window is in its owner chain, followed through any number of owners (sharing an owner with the approved window is not enough); and its process has exactly the approved process's integrity level and no UI Access. These checks run when the action starts and again before every input batch.
- Then the action is checked against the named window as it would be against the approved one: the named window, a window of its process that it owns, or a popup menu of its process must hold the foreground, have the keyboard focus or be under the pointer. Coordinates, settle watching, `target_moved`, screenshots and element references use the named window. `act_on_element` needs the named window itself in front and an `element_ref` that `find_elements` issued for it.
- The result has `input.owned_window: true`. The session's `approved_target_ref` does not change, and the next action that names the approved window needs nothing else. A dialog that closes after its last input, for example on Enter, is a normal completion.
- A named window that closed or changed is refused with reason `owned_window_closed`. One that does not qualify, such as an unrelated window, a sibling, another integrity level or UI Access, is refused with `not_owned_window`; begin a session of its own to use it. Neither ends the session. A change of the approved window itself still ends it, also while a dialog is named.
- A dialog of the approved application's own process that the approved window owns can be named the same way, which `act_on_element` needs to act on it.
- `switch_virtual_desktop` only takes the approved window.
- A packaged app's content window inside its `ApplicationFrameHost.exe` frame is not an owned window and cannot be named this way. Name the frame, as before.

## Coordinates

- Display coordinates are display-local physical pixels. `display_id` is optional everywhere. It defaults to the primary display, and `"primary"` names it explicitly. Call `list_displays` only to reach another display.
- Explicit captures (`capture_display`, `capture_region`, `capture_window`) are 1280 px wide by default, like action screenshots. Pass `max_width` for another width, or `native: true` for full resolution. The two cannot be combined.
- Every screenshot has an `observation_id`. Pointer tools accept `observation_id` with `image_x`
  and `image_y` in that screenshot's pixels. The server maps the point through the crop and
  resize. Give one form per point.
- Observation IDs keep geometry only, expire after 5 minutes, and at most 64 are kept.
- An image of one window (`capture_window`) maps points only while that window is unchanged: the same reference with the same bounds. A window keeps its reference when it moves, so its bounds decide: if it moved, resized or closed, the point is refused with `invalid_argument`. Capture the window again.
- An image taken with `include_popups` maps a point on one of its `included_windows` only while that same popup is still open with the same bounds; after it closed or moved, or another popup took its place, the point is refused with `invalid_argument`. Points elsewhere in the image follow the rule above.
- Every screenshot also records the display layout it was captured on: the ID and bounds of each display. If a display was added, removed or moved since then, an image point is refused with `invalid_argument` and nothing is sent, because the old rectangle may now lie on another display. Capture again. A screenshot taken while the layout changes fails instead of recording a layout its bounds do not belong to.
- An image pixel maps to the source pixel under its centre: `source_bounds.left + floor((2 * image_x + 1) * source_bounds.width / (2 * image_width))`, and the same for `y` with `top` and `height`, each axis on its own. A source pixel taken to the image pixel that shows it and back lands within one source pixel of where it started when the image is downscaled less than 2×. An unresized image maps one to one.
- Screenshots are downscaled by area averaging. An image is resized when `image_width` and `image_height` differ from the size of `source_bounds`.
- For every `max_width` from 1 to 7680 and for `native`, each image pixel maps inside `source_bounds`, onto a source pixel it shows, and a source pixel comes back within half an image pixel's footprint plus one pixel.
- Physical pixels need a per-monitor DPI aware server. `controlfreak.exe` declares per-monitor v2 in its manifest; per-monitor v1 is also accepted. If Windows keeps the server DPI unaware or system aware, for example through a high DPI compatibility override on the executable, it would scale coordinates on a scaled display. The server then refuses captures and input with `dpi_awareness_unsupported`, and `get_server_status` reports `status: "degraded"` and `dpi_awareness` with the awareness in effect (`per_monitor_v2`, `per_monitor`, `system_aware`, `unaware` or `unknown`) and the reason. Remove the override and restart the server.

## Waiting for the window to settle

Every input action (`move_mouse`, `click_mouse`, `click_text`, `scroll_mouse`, `drag_mouse`, `press_keys`, `type_text`, `act_on_element` and each `run_actions` step) watches the approved window after it sends input and reads its evidence once the window has visibly responded and then stayed unchanged for 150 ms. This keeps an action from returning the screen as it was before the application reacted, for example a menu that is still opening or a page that is still loading.

- A window that does not visibly change within 500 ms (150 ms for an action without a screenshot) is taken as not responding, and the action returns.
- `observation.settle_ms` bounds the whole wait: 2000 ms by default, 500 ms for an action without a screenshot (`mode` `none` or `metadata`, and every `run_actions` step before the last), at most 10000. `0` keeps a short fixed wait (75 ms after pointer input, 150 ms after keys) and watches nothing.
- `observation.settle` reports how the wait ended, with `elapsed_ms`: `settled` (the evidence shows the response), `unchanged` (no visible response, so the evidence may predate it), `still_changing` (the limit was reached, for example on a page with animation or video) or `not_watched` (`settle_ms` was 0, or the window is unknown or larger than 2560×1600 physical pixels, so the fixed wait was used). In `run_actions`, each step reports its own `settle`.
- A stop during the wait ends it at once. If all input was sent, the action reports `completed_unverified`. The warning includes `warning_reason` when the backend supplies a typed failure. A cancellation or desktop stop gives `next_step: "stop"` even during the final capture or post-scroll OCR. If the stop skips later input steps, the batch reports `partially_sent` with the cause in `error.reason`. Never replay delivered input.
- Only pixels inside the approved window's rectangle are watched. A menu outside it can leave the result `unchanged`. `focus_window` and `switch_virtual_desktop` have their own waits and refuse `settle_ms` and `region_use`.

Choose `observation.region_use` when unrelated animation keeps an action waiting. The default `crop` crops the screenshot and watches the whole approved window. `settle` watches only the given region and leaves the output uncropped. `both` watches and returns that region. Watching works with or without an image. The rectangle must fit the display and the approved window and cover at most 4,096,000 pixels. Give a positive settle budget or leave it out. The region uses display-local physical pixels on the named display, defaulting to primary. An invalid rectangle fails before input, including at the start of a batch.

For example, to watch a results panel while still receiving a full screenshot, send `"observation":{"region_use":"settle","region":{"x":180,"y":230,"width":520,"height":300}}`. Choose a region that will actually change. The initial response threshold is 48 changed pixels or the whole region if smaller. A failed watch falls back to `not_watched`. Visual stability alone cannot prove an effect. Use a text check for a specific label, or capture a visual baseline **before** the action when a response might finish before the next call.

## Text (OCR)

To read the next visible rows in one call, use `scroll_mouse` with `{"target_ref":"<id>","x":220,"y":340,"delta_y":-120,"read_text":true,"observation":{"mode":"metadata","region_use":"both","region":{"x":180,"y":230,"width":520,"height":300}}}`. The standalone scroll tool runs one fresh recognition after the scroll and settle wait. `action.ocr` has the same fields and truncation limits as `read_text_in_region`, including the actual default Windows OCR language and source bounds. The region is required. For a specific language, use the separate OCR tool. If you also request an image, the two reads can show different instants. If OCR fails after delivery, expect `completed_unverified` and read again without scrolling.

OCR uses the Windows OCR engine on the computer. It needs a Windows OCR language pack. It gives
no confidence scores.

Without `language`, OCR uses the first language in the Windows language list that has an OCR pack. A change to that list applies from the next OCR call. A newly installed or removed OCR language pack can take up to 100 calls, or one minute without OCR, to apply.

| Tool | Matching | Gives input approval |
| --- | --- | --- |
| `click_text` | `match_mode`: `exact` (default) or `substring` | Yes, only for one unique match |
| `find_text_on_screen` | `match_mode`: `substring` (default), `exact`, `tolerant` | No |
| `wait_for_text` | Same as `find_text_on_screen`, until `appears` or `disappears` | No |

`read_text_in_region`:

- Returns whole lines in reading order, up to 200 lines, 8000 characters of line text and 128 KiB of serialized `lines`.
- When a bound is reached, the result stops before the line that would pass it: `truncated` is `true` and `limit` is `lines`, `characters` or `bytes`. `text` then ends with the last returned line, so it agrees with `lines`. Otherwise `truncated` is `false` and `limit` is `null`.
- To read the rest, read again with a region that starts below the last returned line.

`click_text`:

- Matching works on the words inside each OCR line, so a label in the middle of a line can be
  clicked. `exact` needs the query's words to equal consecutive whole words of a line
  (`Edit` matches in `File Edit View`, `Edi` does not). `substring` needs the query to
  occur in the line's words and selects every word it touches. The click lands on the centre of
  the box that covers the matched words, not on the centre of the line. A line without word
  boxes is matched as a whole line.
- `find_text_on_screen` returns the same matched-word box for each match, in display-local pixels.
- `match_mode` `tolerant` is refused with `invalid_argument`, because a click needs a strict match. Use `find_text_on_screen` with `tolerant` to pick the query.
- `exact_match` is the older name: `true` is `exact` and `false` is `substring`. It can repeat `match_mode`, but a value that contradicts it is refused with `invalid_argument`.
- Zero matches return `ocr_no_match`. More than one returns `ocr_ambiguous_match`, including two
  matches inside one line. Neither sends input or falls back to coordinates.
- `error.details` lists up to 20 candidates of up to 256 characters each, with `candidate_count`
  and truncation flags.
- To recover, narrow the region, use the recognized text as the query, or use discovery.

`tolerant` discovery tries these tiers in order and stops at the first tier with results:

1. Trimmed exact match.
2. Normalized match: NFKC, collapsed whitespace, straight quotes, ASCII hyphens.
3. Normalized match across two consecutive lines.
4. With `ocr_confusions=true` only: one `0/O/o` or `1/I/i/l/|` substitution in a 4 to 64
   character label.

Tolerant results never approve a click. Use them to pick a strict query and region.

`wait_for_text`:

- `timeout_ms` defaults to 5000. The maximum is 30000. All wait tools accept 0 as the lowest value, which checks once.
- Returns `satisfied`, `timed_out`, `attempts`, `elapsed_ms` and the last matches.
- Each pass is a full OCR pass, so a smaller region is faster. If every pixel of the region and
  the foreground are unchanged since the previous pass, that pass is reused and OCR is skipped.

OCR text and checkbox glyphs do not prove the state of a control.

## UI elements (UI Automation)

`find_elements` reads the controls of one window through Windows UI Automation. Use it when OCR cannot tell controls apart: duplicate labels such as an `Approve` button on every row, icon-only buttons, disabled controls. It is read-only. It needs no control session and claims none, and it changes nothing in the window: no pattern is invoked and no value is read or set. To act on an element it found, use `act_on_element` (see [Element actions](#element-actions)), a `run_actions` click step with its `element_ref` (see [Action batches](#action-batches)), or click inside its `bounds`.

- `target_ref` (required) names the window, from `list_windows`, a screenshot or the session. Only that window's subtree is read: the walk starts at the window and never reaches its parent or its siblings. Elements of another process inside the window, such as an embedded browser control of another program, are skipped with their subtrees and counted in `counts.skipped_other_process`. For a packaged app's frame (`ApplicationFrameHost.exe`), the app's own content process counts as the window's.
- Filters: `role` (a control type such as `button`, `edit`, `list_item`, `check_box`, `data_item`, `menu_item`, `tab_item`, `tree_item`; an unknown role is refused with the full list) and `name` (a case-insensitive substring of the accessible name, at most 256 characters). The filters choose what is returned, not what is read.
- Limits: `max_depth` (levels below the root, 0 to 64, default 32), `max_elements` (1 to 500, default 100) and `timeout_ms` (100 to 10000, default 3000). The server also stops at 5,000 elements read and at 256 KiB of elements. Names longer than 256 characters are cut and marked `name_truncated: true`.
- Each element has `element_ref`, `role`, `name`, `depth` (0 is the root), `enabled`, `focusable`, `focused` (has keyboard focus), `offscreen`, `patterns` (the UI Automation patterns it supports, such as `invoke`, `toggle`, `value`, `expand_collapse`, `selection_item`) and `bounds`.
- `bounds` is `{display_id, x, y, width, height}` in display-local physical pixels, the space of the pointer tools, on the display that holds the element's centre. `x` and `y` can be negative, or reach past the display, for an element partly outside it. `bounds` is `null` when the element has no on-screen rectangle. To click an element, begin a session and click inside `bounds` with `click_mouse`, or give its `element_ref` to a `run_actions` click step, which reads the current rectangle first: every pointer check applies as for any click. An element with `offscreen: true` is not visible, for example scrolled away; scroll first.
- `status` is `complete` when everything in scope was read, or `partial`. A partial result lists the limits it reached in `limits_reached` (`max_depth`, `max_elements`, `first_match`, `node_limit`, `timeout`, `response_bytes`, and `truncated` is `true`), or counts the subtrees whose provider failed in `counts.provider_errors`. `counts.visited` is the number of elements read, matching or not.
- `first_match:true` stops at the first matching control, even before asking for its next sibling. A hit is always partial and proves only that a match was found. To check uniqueness, omit this option and look for exactly one result in a complete search of the intended scope. An empty partial search cannot establish absence. Narrow to a container with `within`, or increase `max_depth` if the depth limit was reached. Use at most 500 elements.
- `within` takes an `element_ref` from an earlier result for the same `target_ref` and reads only that element's subtree, for example one table row. An element reference is opaque and is kept for 2 minutes. It is refused with `invalid_argument` when it is unknown or expired, belongs to another `target_ref`, the window's process changed, or the element is no longer in the window; nothing falls back to coordinates. `act_on_element` and the `click` and `move` steps of `run_actions` are the only input that accepts it.
- Password fields have `password: true` and an empty `name`, and a `name` filter never matches them. An edit control whose provider does not say whether it is a password field is treated as one. No element's value or text content is read.
- A provider that cannot be asked or does not answer before anything was read is reported as `platform_operation_failed` with reason `accessibility_unavailable`, never as an empty list. A provider that stops answering part-way gives a `partial` result with what was read. A window that closes or changes during the query fails with `target_invalidated`.
- The queries run in a separate helper process (`controlfreak --uia-helper`) that the server starts on first use and keeps for later queries. A provider call that does not return stops the query at `timeout_ms`; the helper then answers with what it read and exits, and the server ends a helper that has not answered 3 seconds after `timeout_ms`. A query that was cut short says nothing about whether the application recovered.
- Custom-drawn applications, games and some canvases expose little or nothing through UI Automation. Use screenshots and OCR for them.

### Element actions

`act_on_element` performs one semantic action on an element that `find_elements` returned: `invoke` (press a button, open a link), `toggle` (a check box), `expand` or `collapse` (a combo box, tree item or menu). It sends no pointer or keyboard input and never falls back to coordinates. It is an input tool: it runs in a control session with the same lease, indicator, Esc and Stop handling, unlocked Default desktop and integrity checks as a click. Setting a value is not offered.

- `target_ref` is the session's approved window, or a window it owns from another process (see [Owned windows of another process](#owned-windows-of-another-process)), and `element_ref` must come from `find_elements` for that same `target_ref`. A reference of another window, including a dialog with its own `target_ref`, is refused.
- The window that `target_ref` names must itself be the foreground window and not minimized. Unlike pointer input, a dialog or menu of the same application in front is not enough: the action is refused with `target_invalidated`, reason `not_foreground`, and the session is kept. Call `focus_window` on the window, or name the dialog as `target_ref` when the approved window owns it.
- Before acting, the server checks the element again: the reference is known and under 2 minutes old, and names the same `target_ref`, window and process instance (process ID and creation time). The helper then finds the element by its UI Automation runtime ID inside the window and requires exactly one such element, of the window's own process, enabled, with the pattern the action needs (`invoke`, `toggle` or `expand_collapse`). Elements of a packaged app's content process, which `find_elements` lists for an `ApplicationFrameHost.exe` frame, are refused: click them instead. Anything else is refused with `invalid_argument` (`element_ref`, or `action` for a missing pattern), `status: "not_started"` and nothing sent. Call `find_elements` again.
- A held Shift, Ctrl, Alt or Win key is refused with `key_held`, as for a click.
- The action runs in the UI Automation helper with a 3-second deadline. Right before the pattern call, the helper checks again that the window is in front, not minimized and on the unlocked Default desktop, because finding the element can take a moment; if not, the action is refused with `not_foreground` (or the desktop error) and nothing is sent. A provider that does not answer before the pattern call reports `accessibility_unavailable` with `status: "not_started"`. A pattern call that fails, for any reason, or does not return reports `accessibility_unavailable` with `status: "unknown"`: the action may or may not have happened, so observe before acting again, and never repeat it (`retry_action: false`). The helper is then retired. A stop or cancellation while the action runs gives `status: "unknown"` too.
- The result has the shape of the other input tools: `status`, `input` (no events are counted, so `sent_events` stays 0), `action` (`{"kind": "element", "action": ...}`) and `observation` with the screenshot, the settle report and `foreground_window`.
- An application can handle a semantic action differently from a click, for example skip a confirmation or ignore it. Check the screenshot.

## Keys

`press_keys` names are case-insensitive, and `-`, `_` and spaces are ignored (`Page-Up` is
`page_up`). Common aliases work: `esc`, `del`, `return`, `up`, `down`, `left`, `right`, `pgup`.

- Punctuation: `comma`, `period`, `slash`, `semicolon`, `quote`, `left_bracket`, `right_bracket`, `backslash`, `minus`, `equals`, `backtick`, or the character itself (`,` `.` `/` `;` `'` `[` `]` `\` `-` `=` and the backtick). `comma`, `period`, `minus` and `equals` are the fixed OEM keys (`VK_OEM_COMMA`, `VK_OEM_PERIOD`, `VK_OEM_MINUS`, `VK_OEM_PLUS`) on every layout. The others name the key that types that character without Shift on the foreground window's keyboard layout. If that layout types the character only with Shift or AltGr, the action is refused before any input with an error that suggests `type_text`; if the layout cannot say, the US key position is used.
- Numpad: `numpad_0` to `numpad_9`, `numpad_add`, `numpad_subtract`, `numpad_multiply`,
  `numpad_divide`, `numpad_decimal`, `num_lock`.
- System: `print_screen`, `caps_lock`, `scroll_lock`, `pause`, `menu` (also `apps`).
- Media: `volume_mute`, `volume_down`, `volume_up`, `media_next`, `media_previous`, `media_stop`,
  `media_play_pause`.

An unknown name is refused with the nearest valid name, or the full list.

Windows adds a modifier the user is holding to every key, click and wheel turn the server sends: Delete becomes Shift+Delete, Tab becomes Alt+Tab, L becomes Win+L, a click becomes a Ctrl-click. So while the user holds Shift, Ctrl, Alt or Win, `press_keys`, `type_text`, `click_mouse`, `click_text`, `drag_mouse`, `scroll_mouse`, `switch_virtual_desktop`, `act_on_element` and the matching `run_actions` steps are refused with reason `key_held` before anything is sent. A modifier named in the request's own `keys` or `modifiers` is refused too, because the server presses it itself. A click, drag or scroll is refused before the pointer moves if the key is already down when it starts. If the key goes down during a timed approach, the action stops before its button or wheel event, as `partially_sent` with no events, because the pointer already moved. If it goes down between the clicks of a double or triple click, the click stops before its next press and releases the button. `move_mouse` is not refused. Release the key and retry. The server's own modifiers never cause a refusal, and releases and cleanup are never held back.

`type_text` sends text as Unicode characters, except that `\n`, `\r\n`, a lone `\r` and `\t` are pressed as Enter and Tab keys, because a control that ignores those characters still reacts to the keys. Each character, Enter and Tab is checked against the target before it is sent, and is refused if Shift, Ctrl, Alt or Win is held at that moment, or, for Enter and Tab, if that key itself is held. A held Alt could turn characters into menu shortcuts. If the user presses a modifier part-way through, typing stops before the next character with `key_held`, and `input.sent_events` shows how much was sent.

`type_text` sends one keystroke at a time and checks the target before every keystroke. Before each keystroke it waits until the window with keyboard focus answers a message, pauses 10 ms, and waits for a second answer. A Unicode keystroke does not carry its character in its window message: Windows keeps the character of the keystroke the application took last, so an application that takes several queued keystrokes before translating them, as a busy one can, would turn them all into the last character. Pacing keeps keystrokes from piling up while the application is busy. It cannot prove the application took or translated a keystroke, so an application that answers messages without taking keyboard input, or handles one keystroke for longer than the pause, can still receive wrong characters, and so can any application when a keyboard hook delays keystrokes for longer than the pause; check the result before relying on it. Typing runs at roughly 70 characters a second, slower while the application is busy, and the 4,000-unit maximum can take about a minute. If the window does not answer for 5 seconds, typing stops with `target_not_responding`, and `input.sent_events` shows how much was sent. Each wait is bounded, but without `timeout_ms` a whole run has no overall limit: a window that answers just under 5 seconds every time keeps typing slowly until it is finished, stopped or cancelled.

`timeout_ms` (1 to 300000, optional) limits how long typing may take. It is higher than the 30000 limit of the wait tools because the longest text takes about a minute, and 0 is refused because it would type nothing. The time counts from when typing starts, after the target is first checked; the settle wait and the screenshot after typing are not included. Typing stops between two keystrokes once the time has passed, also while it waits for a busy window to answer, so it can run over by at most about 100 ms plus one keystroke. The result is `platform_operation_failed` with reason `deadline_reached` and `retryable: false`, `status` is `partially_sent` with the exact `input.sent_events`, or `not_started` when time ran out before the first keystroke. Observe the text before typing the rest: sending the whole text again would type the beginning twice. Without `timeout_ms`, typing behaves as before.

A character outside the Basic Multilingual Plane, such as an emoji, is two UTF-16 units, a surrogate pair, and each half is checked and sent as its own keystroke. If typing stops between the halves, the second half is never sent: a target refusal because it could reach another window, and a held modifier, a reached `timeout_ms`, a user stop or a cancellation because a stop means no more input. The application then holds half a character, and the result says so with `input.split_character: true`; in `run_actions` the failed `type_text` step carries `split_character: true` too. Observe the text and delete the stray half before typing again. The field is absent when no pair was split. If Windows did not confirm whether the second half was sent, `input.input_outcome` is `unknown` and `split_character` is absent.

## Waiting for changes

- `capture_visual_baseline` then `wait_for_change_since`: save a region before an action and wait for its effect afterwards. Up to 16 baselines, each kept for 5 minutes from its capture; using one does not extend it. The 17th capture removes the oldest.
- `capture_visual_baseline` returns `expires_in_ms`, `baseline_count` (baselines held now, this one included) and `bytes` (pixel bytes they hold together). A baseline keeps a downscaled copy of the region, at most 320 pixels wide, at 4 bytes per pixel.
- A `baseline_id` that cannot be used is refused with `error.code` `invalid_argument`, `retryable: false`, and an `error.reason`. Every reason needs a new `capture_visual_baseline`:

| `reason` | Meaning |
| --- | --- |
| `expired` | The baseline is older than 5 minutes. Capture it closer to the wait. |
| `evicted` | 16 newer baselines were captured since, so it was removed before it expired. Capture fewer. |
| `display_changed` | Its display moved, resized or disappeared since the capture, or during the wait. |
| `unknown` | This server did not issue it, or no longer remembers it. A restarted server knows no ID from before. The server remembers the last 64 expired or evicted IDs, with no pixels; an older one is `unknown`. |

- `wait_for_visual_change`: wait for a region to change from how it looks at call time.
- A timeout is a normal result, not an error.
- Both waits look at the region every 100 ms. They end once it has changed from the baseline by at least `difference_threshold` and then stayed still for `stable_ms`. Stillness compares each frame with the one before it, not with the baseline, so a region that changes and changes back also settles.
- The result keeps "changed at some point" apart from "different now":

| Field | Meaning |
| --- | --- |
| `changed_once` | A polled frame differed from the baseline by at least `difference_threshold`, even if the region changed back afterwards. |
| `currently_changed` | The last polled frame still differs from the baseline by at least `difference_threshold`. |
| `settled` | After the first change, the region stayed still for `stable_ms`. Always the opposite of `timed_out`. |
| `difference` | How much the last polled frame differs from the baseline, from 0 to 1. |
| `changed` | Kept for compatibility. Always equal to `changed_once`. |

- A region that goes A, B and back to A, and then stays at A for `stable_ms`, returns `changed_once: true`, `currently_changed: false` and `settled: true`. If the deadline comes first, `settled` is `false`. Read `currently_changed` before you rely on the new state.
- The waits sample the screen. A change that comes and goes between two polls is not seen. A visible change also does not show that the application did what was asked: confirm the result, for example with `read_text_in_region`. The returned screenshot is taken just after the last poll, so it can differ slightly from that poll.

## Action batches

`run_actions` runs up to 16 `click`, `move`, `scroll`, `type_text` and `press_keys` steps on one target:

- All step arguments are checked before the first step. One bad step refuses the whole batch. So does a step whose tool the [tool profile](#tool-profiles) hides.
- Each step gets the same target checks as the single tool.
- A `click` or `move` step takes one point: `x` and `y` (with optional `display_id`), `observation_id` with `image_x` and `image_y`, or `element_ref`. A `scroll` step takes the first two. A `move` step moves the pointer as `move_mouse` does and is not refused for a held modifier key.
- `element_ref` comes from `find_elements` for the batch's `target_ref`. Before the first step, the server checks that the reference is known, under 2 minutes old and of the same `target_ref`, window and process instance; otherwise the whole batch is refused with `invalid_argument` (`steps[i].element_ref`) and nothing is sent. When the step runs, the UI Automation helper finds the element again by its runtime ID, within 3 seconds, and the step points at the centre of the element's current rectangle, not the one `find_elements` returned, through the normal pointer path and checks. `button`, `click_count` and `modifiers` work as for any click. An element of a packaged app's content process can be clicked. If the element is gone, ambiguous, of another process, offscreen, without a rectangle, or its centre is on no display, the step fails with `invalid_argument` (`steps[i].element_ref`) and sends nothing; a provider that fails or does not answer gives `accessibility_unavailable`. Later steps are skipped, and the batch is `not_started` unless an earlier step sent input.
- The batch stops at the first failure. `action.steps` reports each step as `completed`, `failed` or `skipped`, with the `sent_events` of that step and its `cleanup`: what `input.cleanup` says for the single tool, so `not_needed` or `succeeded` on a failed step means it left no key or button held. A `wait` or `skipped` step sent nothing and reports `not_needed`.
- Each completed input step reports `foreground_window` and its own settle outcome. Only the final observation can include a screenshot.
- A `wait` step (`wait_ms` from 1 to 5000, at most 15000 in total) sends no input. It can come last. Include at least one input step, for example `[{"action":"press_keys","keys":["enter"]},{"action":"wait","wait_ms":250}]`. A `move` step counts, so `[{"action":"move","x":640,"y":300},{"action":"wait","wait_ms":400}]` with `observation.region` hovers and returns the cropped tooltip in one call. A batch of waits alone is refused. A stop or cancellation interrupts the wait.
- After a trailing wait, the server takes a fresh foreground observation with the requested crop and image settings. The last input uses the quiet settle budget unless overridden. Its settle report stays on that step. The later observation makes no claim that pixels stayed stable during the delay. A wait that runs out of budget after input yields partial delivery. A failed final read yields `completed_unverified`.
- A `type_text` step takes an optional `timeout_ms` with the same range and meaning as the single tool (see [Keys](#keys)). It limits that step only. A step that runs out of time fails with `deadline_reached`, and the later steps are skipped.
- The batch takes an optional `timeout_ms` (1 to 300000) for all its steps, counted from when the batch starts on the desktop. Each step gets at most the time left: a `type_text` step's own `timeout_ms` is cut to it, and a step that starts with no time left, or a `wait` step that would end at or after the limit, fails at once without input. The step that runs out fails with reason `deadline_reached` (not retryable) and a message that names the batch's limit, later steps are `skipped`, and the batch is `partially_sent` with the exact `input.sent_events` once an earlier step sent input. The time left is measured when each step starts. A `type_text` step's time counts from when its typing starts, as for the single tool, so its preparation (the input lock, the first target check and the settle baseline) can push its keystrokes past the limit by that much. An earlier step's settle wait (at most 500 ms) is cut to the time left when that step starts, not when its input ends, so a step that finishes just before the limit can settle for up to 500 ms past it before the next step fails. The last step's settle wait and screenshot keep their own limits, so the call can also end up to their length after the limit. Without `timeout_ms`, the batch has no overall limit. The 15000 ms total of `wait` steps applies either way.

Use it for a known sequence, such as filling a form. Observe between calls when a later step
depends on what an earlier step shows.

## Action results

| Field | Values |
| --- | --- |
| `status` | `completed`, `completed_unverified` (input sent, screenshot failed), `partially_sent`, `unknown`, `not_started` |
| `input.input_outcome` | `not_started`, `input_sent`, `partially_sent`, `unknown` |
| `input.sent_events` | Count of input events Windows accepted |
| `input.cleanup` | `not_needed`, `succeeded`, `unknown` |
| `input.target_remained_foreground` | `true`, `false` or `null` after the action |
| `observation.foreground_window` | The window in front after the action, in every `observation.mode`. See [Foreground window](#foreground-window) |
| `input.activation_helper` | `focus_window` only, when Windows refused the server: `accepted`, `refused` or `failed` |
| `input.split_character` | `type_text` and `run_actions` only: `true` when typing stopped between the two halves of a surrogate pair, otherwise absent |
| `input.owned_window` | `true` when the action named a window that the approved window owns, instead of the approved window, and was admitted for it; otherwise absent |
| `observation_status` | `succeeded`, `failed`, `not_attempted` |
| `retry_action` | `false` on every status except `completed`, which omits it |

**Stop the input sequence unless the action reports `completed`.** A transport success can carry partial or unknown delivery. Read `input.sent_events` even when zero and check each batch step, cleanup and foreground continuity. Verify the intended effect before continuing. See the [tested client loop](../examples/control-loop.mjs).

Non-completed input actions include a `next_step` hint. A stop notification always takes priority. `stop` means halt and inspect recovery. `wait_for_user` needs user intervention. `observe_before_input` requires inspecting the effect before deciding what remains. `refresh_coordinates` needs fresh geometry. `inspect_foreground` means check the last foreground evidence or list windows. `switch_target` means a window the target owns from another process is in front and this session can address it: send the next action with `target_ref` set to `error.details.foreground.target_ref`, in the same session. `reselect_target` needs a fresh target approval. `avoid_indicator` means choose a different point or use the keyboard. The refusal includes the tab's virtual-desktop bounds when available, with exclusive right and bottom edges. `correct_arguments` and `inspect_error` require reviewing the error. No hint authorizes automatic replay.

Every error also has `error.retryable`. It says whether repeating the same request can succeed after the stated recovery. A result with `retry_action: false` always wins over `retryable`. `platform_operation_failed` adds `error.reason`, a stable sub-code:

| `reason` | Meaning | `retryable` |
| --- | --- | --- |
| `pointer_moved` | The pointer moved away from the requested point before a button or wheel event, for example because the user moved the mouse. For `drag_mouse` this can be found at the end point, after the drag happened: the button was released where the pointer was, so observe before repeating. | Yes |
| `pointer_not_placed` | Windows did not put the pointer on the requested point, usually because another program confines it (`ClipCursor`). Nothing was pressed there; a drag already in progress is released where the pointer stopped. Observe before continuing. | No |
| `key_held` | A requested key or button is already held, or the user holds Shift, Ctrl, Alt or Win (see [Keys](#keys)). Nothing of the refused key, character or click was sent. Release it. | Yes |
| `input_interleaved` | Another input ran during text recognition. Find the text again. | Yes |
| `cancelled` | A stop, client cancellation or closing session cancelled the work. | No |
| `ocr_unavailable` | The OCR helper failed. | No |
| `accessibility_unavailable` | `find_elements` could not ask the window's UI Automation provider, or it did not answer before anything was read. Use screenshots and OCR. For `act_on_element`, the provider failed, refused or did not answer: with `status: "unknown"` the action may have happened, so observe first. | No |
| `input_blocked` | Windows accepted only part of the input, for example for a higher-integrity window. | No |
| `target_not_responding` | The window with keyboard focus stopped answering while text was typed, so typing stopped. Observe it before typing the rest. | No |
| `deadline_reached` | `type_text` or a `run_actions` `type_text` step reached its `timeout_ms` and stopped between two keystrokes, or a `run_actions` step could not finish within the batch's `timeout_ms`. `input.sent_events` shows how much was sent. Observe the text before typing the rest. | No |
| `desktop_work_stopped` | Admission is closed. | No |
| `worker_failed` | A worker failed. Observe before recovery. | No |
| `control_environment_unavailable` | The interactive desktop is locked, disconnected, non-default or unverifiable. Wait for the user to restore it. Session admission can also return this as the error code. | No |
| `dpi_awareness_unsupported` | Windows runs the server DPI unaware or system aware, so it would scale coordinates. The message names the awareness. Remove the high DPI compatibility override from `controlfreak.exe` and restart the server (see [Coordinates](#coordinates)). | No |
| `os_call_failed` | Any other Windows call failure. | No |
| `backend_unavailable` | The platform backend is missing. | No |

`target_invalidated` also has a `reason`, so an agent can tell a recoverable refusal from a fatal change without reading the message:

| `reason` | Meaning | `retryable` |
| --- | --- | --- |
| `not_foreground` | The target (or a window of its process) is not in front, or nothing is. For `act_on_element`, the target window itself is not in front or is minimized. Call `focus_window`. The session is kept. When another window is in front, `error.details.foreground` names it: `target_ref` (when one can be issued), `title`, `process_id`, `owned_by_target` and `addressable`. `owned_by_target` is true for a window the session's approved window owns from another process, such as the file dialog a browser shows from a helper process. `addressable` is true when this session can also send it input (see [Owned windows of another process](#owned-windows-of-another-process)); then `next_step` is `switch_target`: name that `target_ref` in the next action. | Yes |
| `foreground_changed` | The foreground changed while the action was checked. The session is kept. | Yes |
| `observation_stale` | The foreground or the window set changed while `click_text` read the screen, or the window in front cannot be identified, so the text may belong to another window. Call `click_text` again. The session is kept. | Yes |
| `foreign_destination` | The point or the keyboard focus is in a window of another process. The session is kept. | Yes |
| `destination_unidentified` | The window that would get the input cannot be identified. The session is kept. | Yes |
| `own_indicator` | The point is under ControlFreak's own Stop button. Choose another point. The session is kept. | No |
| `target_moved` | The target moved or was resized since the last check. Input stopped before its next event; `status` and `input` say what was already sent, which is nothing for an action that had not started. Observe again and use coordinates from the new screenshot. The session is kept with the window's new bounds, so an action that starts after this refusal is not refused for this move. | Yes |
| `target_changed` | The target changed (window, process, display layout or desktop), or an earlier change ended the approval. End the session and observe again. | No |
| `not_owned_window` | The action named a window other than the approved one that the session cannot address: the approved window does not own it, or it is on another virtual desktop, runs at another integrity level or has UI Access. The session is kept. | No |
| `owned_window_closed` | The action named a window that the approved window owns, and it closed or changed. The session is kept: name the approved window, or observe again. | No |

A refused `baseline_id` is `invalid_argument` with a `reason` too (see [Waiting for changes](#waiting-for-changes)). Other `invalid_argument` errors have none.

`higher_integrity_target` and `target_integrity_unavailable` have no `reason` and are not retryable. When the code is about the foreground window, the keyboard focus or the pointer destination, the session is kept, and retrying cannot help until the user changes which window is in front. When it is about the target window itself, the session ends.

A failed foreground activation (`focus_window`) is retryable and keeps the session. The activation helper has then been refused too, so ask the user to click the window first, because Windows can refuse focus changes from a background process.

The reason for `platform_operation_failed` is set by the code that detects the failure, not read from the message text, so rewording a message never changes it.

- Partial and uncertain delivery are not errors. Read `status`, not only `isError`.
- Accepted input does not prove the application did what was asked. Check the screenshot.
- After partial or unknown delivery, observe before you act again. Do not replay the whole
  action.

### Foreground window

`observation.foreground_window` says which window holds the foreground once the action is done. It is read in every `observation.mode`, also `none` and `metadata`, and in every `run_actions` step except `wait`. Reading it takes no capture. It has one of three forms:

- A window the server can issue a target reference for has the same fields as a `list_windows` entry: `id` (its `target_ref`), `title`, `class_name`, `process_id`, `bounds`, `display_id`, `is_foreground`, `is_minimized`, and `owner` for an owned window such as a dialog. Pass the `id` to `focus_window`, `capture_window` or `begin_control_session` like any other reference.
- A window without a reference has `id: null` and only `class_name`, `process_id` and `same_process_as_target`. These are untitled windows, tool windows and windows the compositor hides (cloaks), for example a popup menu or a drop-down list. Their title is never returned. `same_process_as_target` is `true` when the window belongs to the process of the approved window, `false` when it does not, and `null` when the approved window is no longer known.
- `null` means that no window holds the foreground, or that the window in front closed while it was read.

`input.target_remained_foreground` answers a different question: whether the approved window, or a window of its process that may stand in for it, holds the foreground, so that the next input can be accepted. Use it to decide whether to call `focus_window`. `same_process_as_target` compares process IDs only. For `explorer.exe`, `ApplicationFrameHost.exe` and targets whose program file cannot be read (see [Targets](#targets)), only the target's own dialogs and popup menus count, so a shell menu can have `same_process_as_target: true` while `input.target_remained_foreground` is `false`.

## Argument errors

A request that does not fit the tool's input schema fails with `error.code` `invalid_arguments`: a missing or unknown field, a wrong JSON type, a name that is not in an enum, or a number outside its integer type. A request that parses but breaks a rule, such as a published range or a combination of fields, fails with `invalid_argument`. Both are found before any desktop work, so an input tool reports `status: "not_started"` and takes no session. No argument error repeats a value you sent, so typed text never appears in an error.

A `tools/call` that is malformed above the tool's own fields gets the JSON-RPC error `-32602` (invalid params) instead of a tool result: `arguments` that is not an object (including `null`), or a missing `name`. Leave `arguments` out, or send `{}`, for a tool that takes none. `tools/list` returns every tool in one page and refuses any `cursor` with the same code.

`invalid_arguments` explains the field in `error.details`:

| Field | Meaning |
| --- | --- |
| `path` | The field, such as `text`, `observation.region.x`, `keys[1]` or `steps[2].text`. |
| `problem` | `missing_field`, `unknown_field`, `invalid_type`, `invalid_value`, `unknown_variant` or `invalid_length`. |
| `expected` | What the field takes, when known: `string`, `boolean`, `array`, `object`, a range such as `integer from 0 to 255`, or a list such as `one of: left, right, middle`. |
| `received_kind` | The JSON kind that was sent: `string`, `number`, `boolean`, `null`, `array` or `object`, or `missing`. |
| `valid_fields` | `unknown_field` only: the fields that object takes, at most 32. |
| `reason` | The same explanation as one sentence, also used in `error.message`. |

For example, `type_text` with `{"text": 5}` gives `path: "text"`, `problem: "invalid_type"`, `expected: "string"` and `received_kind: "number"`. An unknown key name in `press_keys` keeps its hint (`did you mean 'ctrl'?`, or the valid names) in `reason`.

## Session errors

When an input tool cannot start a session, `error.code` says why:

| Code | Meaning | Retryable |
| --- | --- | --- |
| `desktop_in_use` | Another ControlFreak server owns the desktop. `details` has `retry_after_ms`. | Yes |
| `session_closing` | The previous session is still closing. | Yes |
| `server_shutting_down` | The server is shutting down. | No |
| `desktop_work_stopped` | The user stopped control, or a client called `stop_desktop_work`. `details.recovery` says what allows input again: `wait_for_drain`, `allow_again`, `restart_client` or `resolve_held_input`. Only the user reopens input: with Allow again on the session tab after their own stop, or by restarting the server from the MCP client. No tool does. See [Getting input back](sessions.md#getting-input-back). | No |
| `control_environment_unavailable` | The desktop cannot be controlled, for example while it is locked. | No |
| `desktop_arbitration_unavailable` | Desktop ownership could not be checked. | No |

After a stop, observation tools keep working: `list_displays`, `list_windows`, `list_virtual_desktops`, the captures, `read_text_in_region`, `find_text_on_screen`, `wait_for_text`, `find_elements`, `wait_for_window`, `wait_for_visual_change`, `wait_for_change_since` and `get_server_status`. A wait that is already running is cancelled by the stop. Input tools stay refused.

## Capabilities

`get_server_status.capabilities` tells a client what works before it acts. Reading it sends no input, captures nothing and claims no session. `controlfreak --print-capabilities` prints the same parts at the top level of its report (schema version 3), with `capabilities` for the list that status calls `features`.

| Field | Meaning |
| --- | --- |
| `features` | What the backend implements: each `capability` with `state` `supported`, `degraded`, `requires_permission` or `unsupported`. |
| `ocr` | OCR readiness, with `languages` (the installed OCR language tags, at most 64) and `default_language` (used without `language`, or `null`). |
| `helpers` | `ocr` (the isolated OCR process), `activation` (the `focus_window` helper), `lamp` (the session's line around the screen) and `ui_automation` (the `find_elements` and `act_on_element` helper). |
| `limits` | The hard request limits, such as `max_wait_ms` and `max_capture_width`. |
| `forbidden_families` | Tool families ControlFreak never offers: `application_launch`, `shell`, `filesystem`, `registry`, `network`, `clipboard`, `browser_dom`. These are a product boundary, not missing features. |
| `hidden_tools` | Tools the [tool profile](#tool-profiles) hides, in tool-list order. |

`ocr` and each helper have a `state`, and every state except `ready` has a stable `reason`:

| `state` | Meaning |
| --- | --- |
| `ready` | Works. |
| `degraded` | Works with a limitation. |
| `unavailable` | Offered, but does not work now. It can recover. |
| `unsupported` | This server build or configuration does not offer it. It does not change while the server runs. |

| `reason` | Meaning |
| --- | --- |
| `no_default_ocr_language` | OCR language packs are installed, but none matches a language in the Windows language list. OCR works only with `language`. |
| `no_ocr_language` | No Windows OCR language pack is installed. |
| `ocr_runtime_failed` | The Windows OCR runtime failed when it was asked for its languages. |
| `helper_failed` | The helper process could not start, exited or answered with something invalid. |
| `probe_timed_out` | The check did not finish within 3 seconds. |
| `indicator_failed` | The session indicator failed, so sessions are refused. |
| `not_configured` | The server was started without this helper. |
| `not_verified` | The helper is configured but has not run yet, so whether it works is not known. |
| `not_implemented` | The backend has no implementation. |

- OCR is checked by asking the OCR helper for its languages, with a 3-second deadline. The helper reads no pixels for it and stays ready for the next OCR call. The server checks once at startup, and a status call checks again when the last check is older than one minute.
- `operations_completed` counts successful MCP replies. The separate `unverified_inputs` counter tracks responses with `partially_sent`, `unknown` or `completed_unverified` since startup. Recent operations also distinguish a `partial` control search and a `timed_out` wait from a normal completion.
- In `recent_operations` and the matching `_meta.controlfreak` reply, `stages_ms.worker_queue` measures the wait to start on a blocking worker. `helper_cold` and `helper_warm` time exchanges with a new or reused helper. Startup has its own stage. Nested timings overlap, so use the operation's `elapsed_ms` for its total.
- `activation` and `lamp` are started only when needed, so `ready` means the server is configured to start them, not that they ran. A failed lamp shows as `unavailable` with `indicator_failed`.
- `ui_automation` is not started for the report either. It is `degraded` with `not_verified` until the first `find_elements` or `act_on_element` call that reaches the helper, then `ready`, or `unavailable` with `helper_failed` if that helper could not answer.
- The report contains no path, user name, host name or environment value. A language tag that is not plain BCP-47 (letters, digits and `-`, at most 35 characters) is left out.

## Build identity

`get_server_status.build`, the `build` object of `controlfreak --print-capabilities` and the lines after the first of `controlfreak --version` report the same build identity, fixed when the executable was compiled:

| Field | Meaning |
| --- | --- |
| `schema_version` | Version of this object, now `1`. |
| `version` | The package version, as in the first `--version` line and `serverInfo.version`. |
| `revision` | The full Git commit hash of the source. |
| `dirty` | `true` if tracked files differed from `revision`, `false` if not. Untracked files do not count. |
| `target` | The Rust target triple, such as `x86_64-pc-windows-msvc`. |

A build from a source archive without `.git` takes `revision` from the `CONTROLFREAK_BUILD_REVISION` environment variable (a full commit hash), or reports `unknown`, and reports `dirty: null`. Two such builds of the same source report the same object. The object never holds a build time, path, user name or host name. Every release build must report its tagged commit with `dirty: false`, or the release fails. `serverInfo` carries only the version, because the MCP `Implementation` object has no field for the rest.

## Limits

- Windows 10 version 2004 or later, or Windows 11, on x86-64.
- UI Automation actions are invoke, toggle, expand and collapse, on the approved window only while it is itself in front. No value is set through UI Automation.
- Protected video and HDR content may not capture correctly.
- No tools for shell commands, launching applications, files, clipboard, registry, network, browser DOM or elevation. `capabilities.forbidden_families` lists them, and [Opening an application](#opening-an-application) shows the hand-off from the host.
