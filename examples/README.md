# Agent recipes

[recipes.json](recipes.json) contains executable sequences of MCP `tools/call` parameters.
Each `call` is sent unchanged to the server. Each `expect` maps a JSON Pointer in
`structuredContent` to its expected value. These expectations describe the synthetic fixture,
not values to assume on a real desktop.

Run every recipe, including input-schema validation and available output-schema validation:

```powershell
cargo test -p controlfreak-mcp --locked published_recipes_validate_and_run_on_a_synthetic_desktop
```

The runner uses an in-memory MCP transport, a synthetic Windows backend, and a fake indicator.
It never captures the real desktop or injects input. It checks state changes, partial delivery,
session release, and that observation-only calls leave control dormant. The fixture has one
secondary display at virtual origin `-1920, -200`, a crop, a button, and a text field.
[fixture.png](fixture.png) is a generated 200 by 100 pixel image with a blue target centered
at image pixel `50, 25`. Synthetic OCR and input simulate the application's state; these tests
do not validate native capture, OCR accuracy, timing, DPI awareness, or input delivery.

## Stop safely between actions

[control-loop.mjs](control-loop.mjs) is a client-side example for a dedicated connection with no existing control session. Pass the MCP client's bound `callTool`, a freshly chosen `target`, an abort signal wired to client cancellation and stop notifications, and an array of steps with `name`, `arguments` and an effect-specific `verify(reply)`. Check that the profile lists the needed tools first. The example sequences approval and focus and halts on uncertain delivery or lost foreground.

If the opening reply is lost, the server may already own the desktop. The example attempts `end_control_session({})` once after a confirmed or uncertain acquisition, even on cancellation. It never retries the opening call. A refusal or cancellation before the first call needs no release. Inspect `release` for a draining session. If the connection failed, verify session state and the desktop before making a new decision. Keep the returned history private because it contains desktop evidence.

Run `node --test examples/control-loop.test.mjs` for synthetic delivery, interruption and cleanup cases. No real input is sent.

## Observe, act, verify

The first recipe observes `Ready`, captures the target, begins a bounded control session,
captures a visual baseline, clicks, waits for a change, and reads `Saved` before ending control.
On a real desktop, discover display and window IDs first and choose targets from current
observations. Replace the fixture IDs, coordinates, baseline ID, and expected text with the
values observed during that run. Replace `fixture-target` with the returned `target_ref` and
use that same approved reference throughout the session. End the session before changing targets. Reuse action screenshots when they answer the next question.

A completed action reports accepted input, not that the application did what was asked.
A visual change also does not prove success. The final observation must establish the intended
application state. If any step fails, stop the sequence, inspect the result, and end the control
session after pending actions finish. An agent should use its equivalent of `finally` for cleanup.

## Map a resized crop

The simplest way is to let the server map it. Every returned screenshot carries an
`observation_id`. Pass it with `image_x` and `image_y` in that image's own pixels to
`click_mouse`, `move_mouse`, or `scroll_mouse`, or with `start_image_x`/`start_image_y` and
`end_image_x`/`end_image_y` to `drag_mouse`, instead of `display_id` with `x` and `y`. The server
applies the arithmetic below. Observation IDs expire after five minutes or 64 newer screenshots.

To map manually: input coordinates use display-local physical pixels. Screenshot `source_bounds` use signed
virtual-desktop coordinates. For an image point `image_x, image_y`, map each axis independently:

```text
local_x = source_bounds.left - display.bounds.left
          + floor((2 * image_x + 1) * source_bounds.width / (2 * image_width))
local_y = source_bounds.top - display.bounds.top
          + floor((2 * image_y + 1) * source_bounds.height / (2 * image_height))
```

This is the source pixel under the centre of the image pixel. An unresized image maps one to one.

Use actual image dimensions because resizing can round either axis. Validate that the image
point lies inside the image and the mapped point lies inside the display. Do not multiply
by Windows DPI scaling or use the resized image coordinates directly as input coordinates.

The fixture crop starts at display-local `100, 60` and covers 400 by 200 physical pixels.
Its returned image is 200 by 100 pixels. Image point `50, 25` maps to display-local `201, 111`,
or virtual point `-1719, -89`. The first recipe asserts both capture metadata and input position.

## Bounded waits

Capture a baseline before the action, then pass its returned ID to `wait_for_change_since`.
The first recipe covers a changed result. The second covers `changed=false, timed_out=true`
without acquiring control. A timeout is an observation outcome, not permission to replay input.
Baseline IDs belong to the running server and expire; capture a new baseline after expiration.
`wait_for_visual_change` starts its comparison when called, so it can miss a change that already
happened before the call.

## Partial-input recovery

The third recipe attempts to type `ab`. The fixture accepts the first character and fails,
returning `status=partially_sent`, two accepted events, and `retry_action=false`.
The next call reads the field and sees `a`. The recipe stops and releases control without replaying
the action. On a real desktop, inspect the observed field and choose a new, deliberate correction.
Accepted events are not character counts, particularly for Unicode input. Also inspect
`input.cleanup` when recovering from failed input.

The action-result transport tests separately cover `not_started`, `unknown`, and
`completed_unverified`, including observation failure and worker failure. All require reading
the structured result instead of relying only on `isError`.

## Drag lifecycle and target limits

The fourth recipe uses the shipped atomic `drag_mouse`, then verifies the fixture's `Dropped`
state and ends control. The drag performs its press, motion, and release within one call and
attempts release cleanup on failure. `begin_control_session` reserves control; it does not hold
a mouse button down.

Managed drags across calls are not shipped, and no recipe assumes them. Every input action is
checked against the session's `target_ref` before it is sent: if another window has taken the
foreground or lies under the point, the action is refused instead of delivered. These checks do
not prove what the application did with the input, so observe again before the next step.
Add recipes for future contracts with their implementations.

## Export the tool contract

```powershell
cargo run -p controlfreak-server --locked -- --print-tools
```

This standalone command prints a JSON array containing the same descriptions, input schemas,
output schemas where declared, and annotations as MCP `tools/list`. It does not open the MCP
transport or start desktop helpers. Generate the contract from the version being used instead
of maintaining a second schema copy. The recipe test compares the export with `tools/list`.

ControlFreak's implemented desktop backend is Windows only. Platform-neutral domain types,
synthetic fixtures, and tool wording do not imply a Linux or macOS desktop backend. Application
launch remains outside the tool contract; open the intended application through the user or a
separately authorized launcher before discovering its window.

## Tolerant OCR discovery

The tolerant discovery recipe first tries exact text, then recovers a nonbreaking-space label
using `match_mode=tolerant`. It checks the matching tier and full candidate count without
acquiring a control session. Discovery does not authorize input. Inspect the returned text and
bounds before choosing a fresh strict click query, and stop if the full count is ambiguous.
