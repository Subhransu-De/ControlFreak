use crate::{
    Capability, Ctx, Failure, Suite, desktops,
    events::{self, Event},
    workflow::{ensure, task},
};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde_json::json;
use std::{
    io::Cursor,
    thread,
    time::{Duration, Instant},
};

const GREEN: (u8, u8, u8) = (0x2E, 0x8B, 0x57);
const MAGENTA: (u8, u8, u8) = (0xFF, 0x00, 0xFF);

pub(crate) fn suite() -> Suite {
    Suite {
        name: "smoke",
        about: "One tool behavior per task on one disposable window",
        tasks: vec![
            task("focus-window", focus_window).scene("single"),
            task("click-pixel-and-button", click_pixel_and_button).scene("single"),
            task("observe-after-last-wait", observe_after_last_wait).scene("single"),
            task("read-after-scroll", read_after_scroll)
                .scene("single")
                .requires(&[Capability::Ocr]),
            task("click-outside-pointer-clip", click_outside_pointer_clip).scene("clipped"),
            task("type-unicode-enter-tab", type_unicode).scene("single"),
            task("type-into-busy-app", type_into_busy_app).scene("busy-app"),
            task("press-punctuation-keys", press_punctuation).scene("single"),
            task("capture-occluded-window", capture_occluded).scene("covered"),
            task("click-text-by-ocr", click_text_by_ocr)
                .scene("single")
                .requires(&[Capability::Ocr]),
            task("owned-dialog-accepted", owned_dialog).scene("with-dialog"),
            task("owned-window-addressed", owned_window_addressed)
                .scene("owned-by-another-process"),
            task("untitled-popup-described", untitled_popup_described).scene("with-popup"),
            task("foreign-window-refused", foreign_refused).scene("two-processes"),
            task("focus-after-user-input", focus_after_user_input).scene("two-processes"),
            task("act-on-element-in-front", act_on_element_in_front).scene("two-processes"),
            task("taskbar-target-ref", taskbar_target).requires(&[Capability::TaskbarForeground]),
            task("injected-stop-click-ignored", injected_stop_click)
                .scene("single")
                .budget_secs(40),
            task("injected-allow-again-ignored", injected_allow_again)
                .scene("single")
                .budget_secs(40),
            task("held-modifier-refused", held_modifier_refused).scene("single"),
            task("moved-window-keeps-session", moved_window_keeps_session).scene("single"),
            task("baseline-refusal-reasons", baseline_refusal_reasons).scene("single"),
            task("find-elements-of-the-window", find_elements_of_the_window).scene("single"),
            task("switch-to-empty-desktop", switch_to_empty_desktop)
                .scene("empty-desktop")
                .requires(&[Capability::VirtualDesktops])
                .budget_secs(45),
            task(
                "focus-window-on-another-desktop",
                focus_window_on_another_desktop,
            )
            .scene("two-processes")
            .requires(&[Capability::VirtualDesktops])
            .budget_secs(60),
            task(
                "focus-owned-window-on-another-desktop",
                focus_owned_window_on_another_desktop,
            )
            .scene("owned-by-another-process")
            .requires(&[Capability::VirtualDesktops])
            .budget_secs(45),
        ],
    }
}

/// `act_on_element` presses `ledger`'s `Ping` button through UI Automation while `ledger` is in
/// front. Once a real click has brought `journal` to the front, the same action is refused with
/// `not_foreground`, sends nothing, and `ledger`'s button is not pressed again.
fn act_on_element_in_front(cx: &mut Ctx<'_>) -> Result<(), Failure> {
    let id = cx.target("ledger")?;
    let found = cx.ok(
        "find_elements",
        json!({"target_ref": id, "role": "button", "name": "ping"}),
    )?;
    let element = found["elements"]
        .as_array()
        .filter(|elements| elements.len() == 1)
        .and_then(|elements| elements[0]["element_ref"].as_str())
        .ok_or_else(|| Failure::assertion(format!("expected one Ping button: {found}")))?
        .to_owned();
    let invoke = json!({"target_ref": id, "element_ref": element, "action": "invoke",
                        "observation": {"mode": "none"}});
    cx.begin(&id)?;
    cx.focus(&id)?;
    let acted = cx.ok("act_on_element", invoke.clone())?;
    ensure!(acted["status"] == "completed", "{acted}");
    cx.expect("ledger", "the invoked button press", |e| {
        events::button_pressed(e, "ping")
    })?;
    let presses = |cx: &Ctx<'_>| -> Result<usize, Failure> {
        Ok(cx
            .window("ledger")?
            .events()
            .iter()
            .filter(|event| matches!(event, Event::Button { name, .. } if name == "ping"))
            .count())
    };
    let before = presses(cx)?;

    let journal = cx.center("journal", "edit")?;
    let output = cx.helper(&["--inject-click", &format!("{},{}", journal.0, journal.1)])?;
    ensure!(
        output.status.success(),
        "the fixture could not inject the click"
    );
    cx.expect("journal", "the injected click", |e| {
        !events::left_downs(e, "main").is_empty()
    })?;
    let refused = cx.refused("act_on_element", invoke)?;
    ensure!(
        refused.error_code() == Some("target_invalidated")
            && refused.error_reason() == Some("not_foreground")
            && refused.structured["input"]["input_outcome"] == "not_started",
        "wrong refusal: {}",
        refused.structured
    );
    thread::sleep(Duration::from_millis(300));
    ensure!(
        presses(cx)? == before,
        "the button was pressed while ledger was not in front"
    );
    cx.end()
}

fn control(cx: &mut Ctx<'_>, key: &str) -> Result<String, Failure> {
    let id = cx.target(key)?;
    cx.begin(&id)?;
    cx.focus(&id)?;
    Ok(id)
}

fn focus_window(cx: &mut Ctx<'_>) -> Result<(), Failure> {
    let id = cx.target("app")?;
    cx.begin(&id)?;
    let focused = cx.ok(
        "focus_window",
        json!({"window_id": id, "observation": {"mode": "none"}}),
    )?;
    // The window in front is reported without a screenshot too, as `list_windows` lists it.
    let front = &focused["observation"]["foreground_window"];
    ensure!(
        front["id"] == id.as_str() && front["is_foreground"] == true,
        "foreground_window is not the focused window: {focused}"
    );
    cx.expect("app", "an activation", events::activated)?;
    let windows = cx.ok("list_windows", json!({}))?;
    let listed = windows["windows"]
        .as_array()
        .and_then(|all| all.iter().find(|window| window["id"] == id.as_str()))
        .ok_or_else(|| Failure::assertion(format!("the fixture is not listed: {windows}")))?;
    ensure!(listed["is_foreground"] == true, "not foreground: {listed}");
    cx.end()
}

/// The batch sends text once, watches the edit surface, then reads a fresh crop after the wait.
fn observe_after_last_wait(cx: &mut Ctx<'_>) -> Result<(), Failure> {
    let id = control(cx, "app")?;
    let [left, top, right, bottom] = cx
        .window("app")?
        .regions
        .get("edit")
        .ok_or_else(|| Failure::host("no edit region"))?;
    let region = json!({"x":left,"y":top,"width":right-left,"height":bottom-top});
    let result = cx.ok(
        "run_actions",
        json!({
            "target_ref":id,
            "steps":[{"action":"type_text","text":"Evidence"},{"action":"wait","wait_ms":50}],
            "observation":{"region_use":"both","region":region}
        }),
    )?;
    let before_wait = &result["action"]["steps"][0]["settle"]["outcome"];
    ensure!(
        before_wait.is_string() && before_wait != "not_watched",
        "missing region watch: {result}"
    );
    ensure!(
        result["action"]["steps"][1]["status"] == "completed",
        "{result}"
    );
    let crop = &result["observation"]["screenshot"]["source_bounds"];
    ensure!(
        crop["left"] == left
            && crop["top"] == top
            && crop["width"] == right - left
            && crop["height"] == bottom - top,
        "wrong crop: {result}"
    );
    let delivered = cx.expect("app", "the batch text", |e| events::typed(e) == "Evidence")?;
    ensure_typed(&delivered, "Evidence")?;
    cx.end()
}

/// A wheel event over the fixture leaves its stationary label readable without sending a PNG.
fn read_after_scroll(cx: &mut Ctx<'_>) -> Result<(), Failure> {
    let id = control(cx, "app")?;
    let [left, top, right, bottom] = cx
        .window("app")?
        .regions
        .get("label")
        .ok_or_else(|| Failure::host("no label region"))?;
    let edit = cx.center("app", "edit")?;
    let result = cx.ok(
        "scroll_mouse",
        json!({
            "target_ref":id,"x":edit.0,"y":edit.1,"delta_y":-120,"read_text":true,
            "observation":{"mode":"metadata","region_use":"settle",
                "region":{"x":left,"y":top,"width":right-left,"height":bottom-top}}
        }),
    )?;
    ensure!(
        result["action"]["ocr"]["text"]
            .as_str()
            .is_some_and(|text| text.contains("Banana")),
        "did not receive the fixture label: {result}"
    );
    ensure!(
        result["observation"]["screenshot"].is_null(),
        "unexpected screenshot: {result}"
    );
    cx.end()
}

fn click_pixel_and_button(cx: &mut Ctx<'_>) -> Result<(), Failure> {
    let id = control(cx, "app")?;
    let edit = cx.center("app", "edit")?;
    let result = cx.click(&id, edit)?;
    ensure!(
        !result.is_error && result.structured["status"] == "completed",
        "{}",
        result.structured
    );
    let events = cx.expect("app", "the click on the edit surface", |e| {
        !events::left_downs(e, "main").is_empty()
    })?;
    let down = events::left_downs(&events, "main")[0];
    ensure!(
        events::near(down, edit),
        "clicked {edit:?} but the fixture saw {down:?}"
    );
    let button = cx.center("app", "button")?;
    let result = cx.click(&id, button)?;
    ensure!(!result.is_error, "{}", result.structured);
    cx.expect("app", "the button press", |e| {
        events::button_pressed(e, "ping")
    })?;
    cx.end()
}

/// UI Automation finds the fixture's own `Ping` button without a session, with the role, name and
/// rectangle the fixture itself reports. A second query scoped to the window's element finds it
/// again, and a click at the centre of the reported bounds, through the normal pointer path inside
/// a session, presses it.
fn find_elements_of_the_window(cx: &mut Ctx<'_>) -> Result<(), Failure> {
    let id = cx.target("app")?;
    let [left, top, right, bottom] = cx
        .window("app")?
        .regions
        .get("button")
        .ok_or_else(|| Failure::host("no button region"))?;
    let all = cx.ok(
        "find_elements",
        json!({"target_ref": id, "max_elements": 50}),
    )?;
    ensure!(all["status"] == "complete", "{all}");
    let first = cx.ok(
        "find_elements",
        json!({"target_ref":id, "first_match":true}),
    )?;
    ensure!(
        first["status"] == "partial"
            && first["limits_reached"] == json!(["first_match"])
            && first["counts"]["visited"] == 1
            && first["elements"][0]["depth"] == 0,
        "{first}"
    );
    let elements = all["elements"]
        .as_array()
        .ok_or_else(|| Failure::assertion(format!("no elements: {all}")))?;
    let root = elements
        .iter()
        .find(|element| element["depth"] == 0)
        .ok_or_else(|| Failure::assertion(format!("no root element: {all}")))?;
    let status = cx.ok("get_server_status", json!({}))?;
    ensure!(
        status["session"]["approved_target_ref"].is_null(),
        "find_elements claimed a session: {status}"
    );

    let found = cx.ok(
        "find_elements",
        json!({"target_ref": id, "within": root["element_ref"], "role": "button", "name": "ping"}),
    )?;
    let buttons = found["elements"]
        .as_array()
        .ok_or_else(|| Failure::assertion(format!("no elements: {found}")))?;
    ensure!(buttons.len() == 1, "expected one Ping button: {found}");
    let button = &buttons[0];
    ensure!(
        button["role"] == "button" && button["name"] == "Ping" && button["enabled"] == true,
        "{button}"
    );
    ensure!(
        button["patterns"]
            .as_array()
            .is_some_and(|patterns| patterns.iter().any(|pattern| pattern == "invoke")),
        "the button cannot be invoked: {button}"
    );
    let displays = cx.ok("list_displays", json!({}))?;
    let primary = displays["displays"]
        .as_array()
        .and_then(|all| all.iter().find(|display| display["is_primary"] == true))
        .ok_or_else(|| Failure::assertion(format!("no primary display: {displays}")))?;
    let bounds = &button["bounds"];
    ensure!(
        bounds["display_id"] == primary["id"],
        "the button is on {} instead of the primary display: {bounds}",
        bounds["display_id"]
    );
    // The fixture sits on the primary display, whose display-local pixels are screen pixels.
    let reported = [
        bounds["x"].as_i64(),
        bounds["y"].as_i64(),
        bounds["width"].as_i64(),
        bounds["height"].as_i64(),
    ];
    let expected = [left, top, right - left, bottom - top].map(|value| Some(i64::from(value)));
    ensure!(
        reported
            .iter()
            .zip(&expected)
            .all(|(reported, expected)| match (reported, expected) {
                (Some(reported), Some(expected)) => (reported - expected).abs() <= 1,
                _ => false,
            }),
        "UI Automation reported {bounds} but the fixture's button is {:?}",
        [left, top, right, bottom]
    );

    cx.begin(&id)?;
    cx.focus(&id)?;
    let center = (
        i32::try_from(reported[0].unwrap_or(0) + reported[2].unwrap_or(0) / 2).unwrap_or(0),
        i32::try_from(reported[1].unwrap_or(0) + reported[3].unwrap_or(0) / 2).unwrap_or(0),
    );
    let result = cx.click(&id, center)?;
    ensure!(!result.is_error, "{}", result.structured);
    cx.expect("app", "the button press", |e| {
        events::button_pressed(e, "ping")
    })?;
    cx.end()
}

/// A window moved by someone else is still the approved window, and keeps its `target_ref`. An
/// image of it from before the move no longer maps points. A capture after the move does, but the
/// first action is refused once with `target_moved` and sends nothing; the same click again then
/// reaches the button at its new position in the same session.
fn moved_window_keeps_session(cx: &mut Ctx<'_>) -> Result<(), Failure> {
    const OFFSET: (i32, i32) = (60, 40);
    let id = control(cx, "app")?;
    let (x, y) = cx.center("app", "button")?;
    let before = cx.ok("capture_window", json!({"window_id": id}))?;
    let title = cx.window("app")?.title.clone();
    let offset = format!("{},{}", OFFSET.0, OFFSET.1);
    let moved = cx.helper(&["--move-window", &title, &offset])?;
    ensure!(
        moved.status.success(),
        "the fixture could not move the window: {}",
        String::from_utf8_lossy(&moved.stderr)
    );
    let button = (x + OFFSET.0, y + OFFSET.1);
    let stale = cx.refused("click_mouse", image_click(&id, &before, button)?)?;
    ensure!(
        stale.error_code() == Some("invalid_argument"),
        "an image from before the move was not refused as stale: {}",
        stale.structured
    );
    let after = cx.ok("capture_window", json!({"window_id": id}))?;
    ensure!(
        after["window"]["id"] == id.as_str(),
        "the moved window got another reference: {after}"
    );
    let click = image_click(&id, &after, button)?;
    let refused = cx.refused("click_mouse", click.clone())?;
    ensure!(
        refused.error_code() == Some("target_invalidated")
            && refused.error_reason() == Some("target_moved")
            && refused.structured["error"]["retryable"] == true
            && refused.structured["input"]["input_outcome"] == "not_started",
        "wrong refusal: {}",
        refused.structured
    );
    let result = cx.call("click_mouse", click)?;
    ensure!(
        !result.is_error && result.structured["status"] == "completed",
        "the click after the refusal failed: {}",
        result.structured
    );
    let events = cx.expect("app", "the button press at the new position", |e| {
        events::button_pressed(e, "ping")
    })?;
    let presses = events
        .iter()
        .filter(|event| matches!(event, Event::Button { .. }))
        .count();
    ensure!(presses == 1, "the button was pressed {presses} times");
    cx.end()
}

/// A `click_mouse` request at screen point `point`, given as a point in a `capture_window` image.
fn image_click(
    id: &str,
    capture: &serde_json::Value,
    point: (i32, i32),
) -> Result<serde_json::Value, Failure> {
    let field = |value: &serde_json::Value| {
        value
            .as_i64()
            .ok_or_else(|| Failure::assertion(format!("capture without geometry: {capture}")))
    };
    let source = &capture["source_bounds"];
    let (left, top) = (field(&source["left"])?, field(&source["top"])?);
    let (width, height) = (field(&source["width"])?, field(&source["height"])?);
    let (image_width, image_height) = (
        field(&capture["image_width"])?,
        field(&capture["image_height"])?,
    );
    ensure!(width > 0 && height > 0, "empty capture: {capture}");
    Ok(json!({
        "target_ref": id,
        "observation_id": capture["observation_id"],
        "image_x": (i64::from(point.0) - left) * image_width / width,
        "image_y": (i64::from(point.1) - top) * image_height / height,
        "observation": {"mode": "none"},
    }))
}

/// A program that confines the pointer with `ClipCursor` makes `SetCursorPos` succeed but leave
/// the pointer on the clip's edge. A click asked for outside the clip must be refused instead of
/// landing on whatever is at the edge, and a click inside it must still land. The harness frees
/// the pointer when it closes the fixture, whatever happens here.
fn click_outside_pointer_clip(cx: &mut Ctx<'_>) -> Result<(), Failure> {
    let id = control(cx, "app")?;
    cx.expect("app", "the pointer clip", |e| {
        e.iter()
            .any(|event| matches!(event, Event::Other(line) if line == "main clip on"))
    })?;
    let regions = cx.window("app")?.regions.clone();
    let clip = regions
        .get("clip")
        .ok_or_else(|| Failure::host("the fixture reported no clip region"))?;

    let button = cx.center("app", "button")?;
    ensure!(button.0 < clip[2], "the button is outside the clip");
    ensure_clip_in_force(cx, clip)?;
    let inside = cx.click(&id, button)?;
    ensure!(
        !inside.is_error,
        "a click inside the clip was refused: {}",
        inside.structured
    );
    cx.expect("app", "the button press", |e| {
        events::button_pressed(e, "ping")
    })?;

    let [_, edit_top, edit_right, edit_bottom] = regions
        .get("edit")
        .ok_or_else(|| Failure::host("the fixture reported no edit region"))?;
    let outside = (edit_right - 20, edit_top.midpoint(edit_bottom));
    ensure!(outside.0 >= clip[2], "the edit point is inside the clip");
    ensure_clip_in_force(cx, clip)?;
    let downs_before = events::left_downs(&cx.window("app")?.events(), "main").len();
    // Only the pointer moved, so the result is `partially_sent` with the error beside it, not
    // an MCP error: a result whose input began never sets `isError`.
    let refused = cx.call(
        "click_mouse",
        json!({"target_ref": id, "x": outside.0, "y": outside.1, "observation": {"mode": "none"}}),
    )?;
    ensure!(
        refused.structured["status"] == "partially_sent"
            && refused.structured["next_step"] == "observe_before_input"
            && refused.structured["retry_action"] == false
            && refused.error_code() == Some("platform_operation_failed")
            && refused.error_reason() == Some("pointer_not_placed")
            && refused.structured["error"]["retryable"] == false
            && refused.structured["input"]["sent_events"] == 0,
        "wrong refusal: {}",
        refused.structured
    );
    thread::sleep(Duration::from_millis(300));
    let downs_after = events::left_downs(&cx.window("app")?.events(), "main").len();
    ensure!(
        downs_after == downs_before,
        "the refused click reached the fixture at the clip edge"
    );
    cx.end()
}

/// Reads the pointer's clip back from Windows. A clip lost since the fixture set it would let
/// the clicks pass or fail for the wrong reason, so that is a harness failure, not a finding.
fn ensure_clip_in_force(cx: &mut Ctx<'_>, clip: [i32; 4]) -> Result<(), Failure> {
    let output = cx.helper(&["--clip-rect"])?;
    let current: Vec<i32> = String::from_utf8_lossy(&output.stdout)
        .split_whitespace()
        .filter_map(|n| n.parse().ok())
        .collect();
    if current != clip {
        return Err(Failure::host(format!(
            "the pointer clip {clip:?} is not in force: Windows reports {current:?}"
        )));
    }
    Ok(())
}

fn type_unicode(cx: &mut Ctx<'_>) -> Result<(), Failure> {
    let id = control(cx, "app")?;
    // U+1F980 is outside the Basic Multilingual Plane: it arrives as two UTF-16 halves.
    cx.type_text(&id, "Hi, \u{e9}\u{65e5}\u{1f980}\r\n\tz")?;
    let wanted = "Hi, \u{e9}\u{65e5}\u{1f980}\u{23CE}\u{21E5}z";
    let events = cx.expect("app", "all typed text", |e| {
        events::typed(e).chars().count() >= wanted.chars().count()
    })?;
    ensure_typed(&events, wanted)?;
    cx.end()
}

/// The main window received exactly `wanted`, with every surrogate pair whole.
fn ensure_typed(events: &[Event], wanted: &str) -> Result<(), Failure> {
    let unpaired = events::unpaired(events);
    ensure!(
        unpaired.is_empty(),
        "the window received surrogate halves without their partner: {unpaired:04X?}"
    );
    let typed = events::typed(events);
    ensure!(typed == wanted, "typed {typed:?}, wanted {wanted:?}");
    Ok(())
}

/// An application that takes several queued keystrokes before translating them turns a burst of
/// Unicode packets into copies of the last character ("Hello,!!!!!!!!!!!" in Notepad). Every
/// character must arrive as typed, including both halves of a surrogate pair, which such an
/// application could otherwise take together and receive as two low halves.
fn type_into_busy_app(cx: &mut Ctx<'_>) -> Result<(), Failure> {
    let id = control(cx, "app")?;
    let text = "Hello, world! \u{e9}\u{65e5}\u{1f980} 0123456789\tz";
    cx.type_text(&id, text)?;
    let wanted = text.replace('\t', "\u{21E5}");
    let events = cx.expect("app", "all typed text", |e| {
        events::typed(e).chars().count() >= wanted.chars().count()
    })?;
    ensure_typed(&events, &wanted)?;
    cx.end()
}

fn press_punctuation(cx: &mut Ctx<'_>) -> Result<(), Failure> {
    let id = control(cx, "app")?;
    let keys: [(&str, u16, char); 9] = [
        ("comma", 0xBC, ','),
        ("period", 0xBE, '.'),
        ("slash", 0xBF, '/'),
        ("semicolon", 0xBA, ';'),
        ("quote", 0xDE, '\''),
        ("left_bracket", 0xDB, '['),
        ("minus", 0xBD, '-'),
        ("equals", 0xBB, '='),
        ("backtick", 0xC0, '`'),
    ];
    for (name, _, _) in keys {
        cx.press(&id, &[name])?;
    }
    cx.press(&id, &["enter"])?;
    cx.press(&id, &["tab"])?;
    let wanted: String = keys
        .iter()
        .map(|(_, _, c)| *c)
        .chain(['\u{23CE}', '\u{21E5}'])
        .collect();
    let events = cx.expect("app", "every key", |e| {
        events::typed(e).chars().count() >= wanted.chars().count()
    })?;
    let typed = events::typed(&events);
    ensure!(typed == wanted, "typed {typed:?}, wanted {wanted:?}");
    for (name, vk, _) in keys {
        ensure!(
            events::has_key_down(&events, vk),
            "{name} did not arrive as virtual key {vk:#04X}"
        );
    }
    cx.end()
}

/// Each baseline result counts what the server holds, and a refused baseline says why: the 17th
/// capture evicts the first, and an ID this server never issued is unknown. It sends no input.
fn baseline_refusal_reasons(cx: &mut Ctx<'_>) -> Result<(), Failure> {
    // A 4x4 region is compared as 16 RGBA pixels.
    const BYTES: u64 = 64;
    let region = json!({"x": 0, "y": 0, "width": 4, "height": 4});
    let mut ids = Vec::new();
    for captured in 1..=17_u64 {
        let baseline = cx.ok("capture_visual_baseline", region.clone())?;
        let held = captured.min(16);
        ensure!(
            baseline["baseline_count"] == held && baseline["bytes"] == held * BYTES,
            "baseline {captured} reports the wrong usage: {baseline}"
        );
        let id = baseline["baseline_id"]
            .as_str()
            .ok_or_else(|| Failure::assertion(format!("no baseline_id: {baseline}")))?;
        ids.push(id.to_owned());
    }
    let wait = |id: &str| json!({"baseline_id": id, "timeout_ms": 1, "stable_ms": 0});
    for (id, reason) in [
        (ids[0].as_str(), "evicted"),
        (
            "vb-00000000000000000000000000000000-0000000000000001",
            "unknown",
        ),
    ] {
        let refused = cx.refused("wait_for_change_since", wait(id))?;
        ensure!(
            refused.error_code() == Some("invalid_argument")
                && refused.error_reason() == Some(reason),
            "expected {reason}: {}",
            refused.structured
        );
    }
    cx.ok("wait_for_change_since", wait(&ids[16]))?;
    Ok(())
}

fn capture_occluded(cx: &mut Ctx<'_>) -> Result<(), Failure> {
    let id = cx.target("target")?;
    let cover = cx.target("cover")?;
    ensure!(id != cover, "the cover and the target share an id");
    let result = cx.call(
        "capture_window",
        json!({"window_id": id, "native": true, "include_cursor": false}),
    )?;
    ensure!(!result.is_error, "{}", result.structured);
    ensure!(
        result.structured["capture_method"] == "windows_print_window",
        "{}",
        result.structured
    );
    let data = result
        .image_data()
        .ok_or_else(|| Failure::assertion("capture_window returned no image"))?;
    let png = STANDARD
        .decode(data)
        .map_err(|error| Failure::assertion(format!("image is not base64: {error}")))?;
    let (distinct, green, magenta) = count_pixels(&png)?;
    ensure!(distinct >= 3, "the image is uniform: {distinct} colors");
    ensure!(green > 0, "the target's own pixels are missing");
    ensure!(magenta == 0, "the covering window leaked into the capture");
    Ok(())
}

fn count_pixels(bytes: &[u8]) -> Result<(usize, usize, usize), Failure> {
    let bad = |error: &dyn std::fmt::Display| Failure::assertion(format!("bad PNG: {error}"));
    let mut reader = png::Decoder::new(Cursor::new(bytes))
        .read_info()
        .map_err(|e| bad(&e))?;
    let size = reader
        .output_buffer_size()
        .ok_or_else(|| Failure::assertion("PNG too large"))?;
    let mut buffer = vec![0; size];
    let info = reader.next_frame(&mut buffer).map_err(|e| bad(&e))?;
    let step = match info.color_type {
        png::ColorType::Rgba => 4,
        png::ColorType::Rgb => 3,
        other => {
            return Err(Failure::assertion(format!(
                "unexpected PNG color type {other:?}"
            )));
        }
    };
    let mut distinct = std::collections::HashSet::new();
    let (mut green, mut magenta) = (0, 0);
    for pixel in buffer[..info.buffer_size()].chunks_exact(step) {
        let color = (pixel[0], pixel[1], pixel[2]);
        distinct.insert(color);
        green += usize::from(color == GREEN);
        magenta += usize::from(color == MAGENTA);
    }
    Ok((distinct.len(), green, magenta))
}

fn click_text_by_ocr(cx: &mut Ctx<'_>) -> Result<(), Failure> {
    let label = cx
        .window("app")?
        .regions
        .get("label")
        .ok_or_else(|| Failure::host("no label region"))?;
    let [left, top, right, bottom] = label;
    let id = control(cx, "app")?;
    let result = cx.call(
        "click_text",
        json!({
            "target_ref": id, "query": "Banana",
            "x": left, "y": top, "width": right - left, "height": bottom - top,
            "observation": {"mode": "none"}
        }),
    )?;
    ensure!(!result.is_error, "click_text failed: {}", result.structured);
    let events = cx.expect("app", "the OCR click", |e| {
        !events::left_downs(e, "main").is_empty()
    })?;
    let down = events::left_downs(&events, "main")[0];
    ensure!(
        cx.window("app")?.regions.contains("label", down),
        "the OCR click {down:?} missed the label {label:?}"
    );
    cx.end()
}

fn owned_dialog(cx: &mut Ctx<'_>) -> Result<(), Failure> {
    let id = cx.target("owner")?;
    let windows = cx.ok("list_windows", json!({}))?;
    let dialog = windows["windows"]
        .as_array()
        .and_then(|all| all.iter().find(|window| window["owner"] == id.as_str()))
        .ok_or_else(|| Failure::assertion(format!("no window owned by the fixture: {windows}")))?;
    let pid = cx.window("owner")?.process_id();
    ensure!(
        dialog["process_id"] == pid,
        "the dialog is another process: {dialog}"
    );
    cx.begin(&id)?;
    cx.focus(&id)?;
    let point = cx.center("owner", "dialog")?;
    let result = cx.click(&id, point)?;
    ensure!(
        !result.is_error,
        "the dialog click was refused: {}",
        result.structured
    );
    let events = cx.expect("owner", "the dialog click", |e| {
        !events::left_downs(e, "dialog").is_empty()
    })?;
    ensure!(
        events::near(events::left_downs(&events, "dialog")[0], point),
        "missed the dialog"
    );
    let button = cx.center("owner", "button")?;
    let result = cx.click(&id, button)?;
    ensure!(!result.is_error, "{}", result.structured);
    cx.expect("owner", "the button press", |e| {
        events::button_pressed(e, "ping")
    })?;
    cx.end()
}

/// A window owned by the approved window from another process, as a browser's file dialog is,
/// takes input in the same session when an action names it. Input named for the owner is refused
/// while the owned window is in front, and the refusal names it. Once it closes, the owner takes
/// input again without a new session.
fn owned_window_addressed(cx: &mut Ctx<'_>) -> Result<(), Failure> {
    let approved = cx.target("owner")?;
    let dialog = cx.target("owned")?;
    cx.begin(&approved)?;
    let focused = cx.ok(
        "focus_window",
        json!({"window_id": dialog, "observation": {"mode": "none"}}),
    )?;
    ensure!(focused["input"]["owned_window"] == true, "{focused}");

    let refused = cx.refused(
        "type_text",
        json!({"target_ref": approved, "text": "no", "observation": {"mode": "none"}}),
    )?;
    let foreground = &refused.structured["error"]["details"]["foreground"];
    ensure!(
        refused.error_reason() == Some("not_foreground")
            && refused.structured["next_step"] == "switch_target"
            && refused.structured["input"]["input_outcome"] == "not_started"
            && foreground["target_ref"] == dialog.as_str()
            && foreground["owned_by_target"] == true
            && foreground["addressable"] == true,
        "wrong refusal: {}",
        refused.structured
    );

    let typed = cx.ok(
        "type_text",
        json!({"target_ref": dialog, "text": "B2", "observation": {"mode": "none"}}),
    )?;
    ensure!(typed["input"]["owned_window"] == true, "{typed}");
    cx.expect("owned", "the text typed into it", |e| {
        events::typed(e) == "B2"
    })?;

    let title = cx.window("owned")?.title.clone();
    let output = cx.helper(&["--close-window", &title])?;
    ensure!(
        output.status.success(),
        "the owned window could not be closed"
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    while cx.ok("list_windows", json!({}))?["windows"]
        .as_array()
        .is_some_and(|all| all.iter().any(|window| window["id"] == dialog.as_str()))
    {
        ensure!(Instant::now() < deadline, "the owned window did not close");
        thread::sleep(Duration::from_millis(100));
    }
    // The same session: no new begin.
    cx.focus(&approved)?;
    cx.type_text(&approved, "A1")?;
    cx.expect(
        "owner",
        "the text typed after the owned window closed",
        |e| events::typed(e) == "A1",
    )?;
    let status = cx.ok("get_server_status", json!({}))?;
    ensure!(
        status["session"]["approved_target_ref"] == approved.as_str(),
        "the session changed its window: {status}"
    );
    cx.end()
}

/// An untitled popup of the target's process, such as a popup menu, gets no target reference.
/// The result still says that a window holds the foreground and whose it is, without its title.
fn untitled_popup_described(cx: &mut Ctx<'_>) -> Result<(), Failure> {
    let id = control(cx, "app")?;
    let button = cx.center("app", "button")?;
    let result = cx.click(&id, button)?;
    ensure!(!result.is_error, "{}", result.structured);
    cx.expect("app", "the popup", |e| {
        e.iter()
            .any(|event| matches!(event, Event::Other(line) if line == "main popup open"))
    })?;
    let pid = cx.window("app")?.process_id();
    let front = &result.structured["observation"]["foreground_window"];
    let expected = json!({
        "id": null,
        "class_name": "ControlFreakFixturePopup",
        "process_id": pid,
        "same_process_as_target": true
    });
    ensure!(
        *front == expected,
        "the popup is not described by class and process: {}",
        result.structured
    );
    ensure!(
        result.structured["input"]["target_remained_foreground"] == true,
        "a popup of the target's process should keep the target in front: {}",
        result.structured
    );
    cx.end()
}

fn foreign_refused(cx: &mut Ctx<'_>) -> Result<(), Failure> {
    let id = control(cx, "ledger")?;
    let foreign = cx.center("journal", "edit")?;
    let refused = cx.refused(
        "click_mouse",
        json!({"target_ref": id, "x": foreign.0, "y": foreign.1, "observation": {"mode": "none"}}),
    )?;
    ensure!(
        refused.error_code() == Some("target_invalidated")
            && refused.error_reason() == Some("foreign_destination")
            && refused.structured["error"]["retryable"] == true,
        "wrong refusal: {}",
        refused.structured
    );
    ensure!(
        refused.structured["input"]["input_outcome"] == "not_started",
        "{}",
        refused.structured
    );
    let edit = cx.center("ledger", "edit")?;
    let accepted = cx.click(&id, edit)?;
    ensure!(
        !accepted.is_error,
        "the session was poisoned: {}",
        accepted.structured
    );
    let events = cx.expect("ledger", "the click on the target", |e| {
        !events::left_downs(e, "main").is_empty()
    })?;
    ensure!(
        events::near(events::left_downs(&events, "main")[0], edit),
        "missed the target"
    );
    let leaked: Vec<Event> = cx
        .window("journal")?
        .events()
        .into_iter()
        .filter(Event::is_input)
        .collect();
    ensure!(
        leaked.is_empty(),
        "the foreign window received input: {leaked:?}"
    );
    cx.end()
}

/// Windows refuses `SetForegroundWindow` from a process that is not in front once the user has
/// worked in another application, unless one of the conditions Microsoft documents holds, such
/// as an expired foreground-lock timeout. The server starts before the user types the request,
/// so on a real desktop its own call is usually refused. This task recreates that: the harness
/// starts the server, then a click is injected into `journal`, the "app the user was working
/// in". `ledger` must then come to the front, by the server's own call when Windows grants it or
/// through the activation helper when it does not, and take a click. A direct grant means the
/// lock was not reproduced; the task records that in a note.
fn focus_after_user_input(cx: &mut Ctx<'_>) -> Result<(), Failure> {
    let ledger = cx.target("ledger")?;
    let journal = cx.center("journal", "edit")?;
    let output = cx.helper(&["--inject-click", &format!("{},{}", journal.0, journal.1)])?;
    ensure!(
        output.status.success(),
        "the fixture could not inject the click"
    );
    cx.expect("journal", "the injected click", |e| {
        !events::left_downs(e, "main").is_empty()
    })?;
    let foreground = cx.ok("list_windows", json!({}))?;
    let journal_id = cx.target("journal")?;
    ensure!(
        foreground["windows"][0]["id"] == journal_id.as_str()
            && foreground["windows"][0]["is_foreground"] == true,
        "the click did not leave journal in front: {foreground}"
    );
    let activations_before = events::activations(&cx.window("ledger")?.events());
    cx.begin(&ledger)?;
    let focused = cx.ok(
        "focus_window",
        json!({"window_id": ledger, "observation": {"mode": "none"}}),
    )?;
    match foreground_path(&focused["input"]) {
        Ok(ForegroundPath::Helper) => {}
        Ok(ForegroundPath::Direct) => cx.note(
            "Windows granted the server's own foreground request, so the foreground lock was not reproduced and the activation helper was not needed",
        ),
        Err(reason) => return Err(Failure::assertion(format!("{reason}: {focused}"))),
    }
    cx.expect("ledger", "an activation after the click", |e| {
        events::activations(e) > activations_before
    })?;
    let windows = cx.ok("list_windows", json!({}))?;
    ensure!(
        windows["windows"][0]["id"] == ledger.as_str()
            && windows["windows"][0]["is_foreground"] == true,
        "ledger is not in front: {windows}"
    );
    let edit = cx.center("ledger", "edit")?;
    let clicked = cx.click(&ledger, edit)?;
    ensure!(
        !clicked.is_error,
        "input after the helper's activation was refused: {}",
        clicked.structured
    );
    cx.expect("ledger", "the click after activation", |e| {
        !events::left_downs(e, "main").is_empty()
    })?;
    cx.end()
}

/// How `focus_window` brought the window to the front, by its `input.activation_helper`.
#[derive(Debug, PartialEq, Eq)]
enum ForegroundPath {
    /// Windows granted the server's own request; the field is absent.
    Direct,
    /// Windows refused the server and the helper's request was accepted.
    Helper,
}

fn foreground_path(input: &serde_json::Value) -> Result<ForegroundPath, String> {
    match &input["activation_helper"] {
        serde_json::Value::Null => Ok(ForegroundPath::Direct),
        helper if helper == "accepted" => Ok(ForegroundPath::Helper),
        helper => Err(format!(
            "the activation helper answered {helper} although focus_window succeeded"
        )),
    }
}

fn taskbar_target(cx: &mut Ctx<'_>) -> Result<(), Failure> {
    let capture = cx.ok(
        "capture_display",
        json!({"max_width": 320, "include_cursor": false}),
    )?;
    let target = capture["target_ref"]
        .as_str()
        .ok_or_else(|| Failure::assertion(format!("no target_ref for the taskbar: {capture}")))?
        .to_owned();
    cx.begin(&target)?;
    cx.end()
}

/// Adds an empty desktop to the right of the starting one, returns to the start, and switches to
/// the empty desktop with `switch_virtual_desktop`. Records what the server reported next to what
/// the shell's own record and `list_virtual_desktops` say, then removes the desktop again, whatever
/// the outcome, and checks the runner is back on the desktop it started on.
fn switch_to_empty_desktop(cx: &mut Ctx<'_>) -> Result<(), Failure> {
    let id = cx.target("app")?;
    let start = desktops::read(cx)?;
    let created = desktops::create(cx, &start)?.map_err(Failure::host)?;
    let switched = switch_to_created_desktop(cx, &id, &start, &created);
    let removed = desktops::remove(cx, &start, &created);
    switched.and(removed)
}

fn switch_to_created_desktop(
    cx: &mut Ctx<'_>,
    id: &str,
    start: &desktops::Desktops,
    created: &str,
) -> Result<(), Failure> {
    // A profile that never had a second desktop has no record of the first, so the desktop left
    // of the added one is the start. One step right of the start must reach the added desktop.
    let now = desktops::read(cx)?;
    let left_of_created = now
        .ids
        .iter()
        .position(|id| id == created)
        .and_then(|at| at.checked_sub(1))
        .map(|at| now.ids[at].clone());
    let origin = start.current.clone().or_else(|| left_of_created.clone());
    let Some(origin) = origin.filter(|origin| left_of_created.as_ref() == Some(origin)) else {
        return Err(Failure::host(format!(
            "the added desktop {created} is not right of the starting one: {start:?}, now {now:?}"
        )));
    };
    desktops::settle();
    snapshot(cx, id, "added")?;
    // The shell can drop a switch shortcut while it is still animating one, so this is retried
    // once.
    let mut back = false;
    for attempt in 1..=2 {
        desktops::shortcut(cx, "left")?;
        back = desktops::wait(cx, |now| now.current.as_deref() == Some(origin.as_str()))?.1;
        snapshot(cx, id, &format!("left-{attempt}"))?;
        if back {
            break;
        }
    }
    ensure!(
        back,
        "Ctrl+Win+Left did not return to the starting desktop {origin}"
    );
    desktops::settle();
    cx.begin(id)?;
    cx.focus(id)?;
    let result = cx.call(
        "switch_virtual_desktop",
        json!({"target_ref": id, "direction": "right", "observation": {"mode": "none"}}),
    )?;
    let switched = result.structured;
    let action = &switched["action"];
    let front = &switched["observation"]["foreground_window"];
    // The shell's record and the window's own desktop, both independent of the foreground window.
    let (shell, reached) = desktops::wait(cx, |now| now.current.as_deref() == Some(created))?;
    let (_, fixture_is_current) = snapshot(cx, id, "switched")?;
    cx.note(format!(
        "evidence switch is_error={} input_outcome={} before_id={} after_id={} transition={} \
         changed={} foreground={front} shell_start={origin} shell_created={created} \
         shell_after={} fixture_desktop_is_current={fixture_is_current}",
        result.is_error,
        switched["input"]["input_outcome"],
        action["before_id"],
        action["after_id"],
        action["transition"],
        action["changed"],
        shell.current.as_deref().unwrap_or("none"),
    ));
    ensure!(
        !result.is_error,
        "switch_virtual_desktop failed: {switched}"
    );
    ensure!(
        reached,
        "the shell never recorded the added desktop {created} as current: {shell:?}"
    );
    ensure!(
        fixture_is_current == false,
        "list_virtual_desktops should list the fixture's desktop as not current after the switch, \
         not {fixture_is_current}"
    );
    // No window names the empty desktop, so the server must say that it does not know it.
    let listed = cx.ok("list_virtual_desktops", json!({}))?;
    // The shell names no desktop for a dialog and calls it current, so its owner decides.
    let dialog_desktop = listed["desktops"].as_array().and_then(|desktops| {
        desktops.iter().find(|desktop| {
            desktop["windows"]
                .as_array()
                .is_some_and(|windows| windows.iter().any(|window| window["owner"] == id))
        })
    });
    ensure!(
        dialog_desktop.is_some_and(|desktop| desktop["id"] == origin.as_str()),
        "the dialog is not listed on its owner's desktop {origin}: {listed}"
    );
    ensure!(
        listed["current_known"] == false,
        "an empty current desktop should be reported as unknown: {listed}"
    );
    // The shell's desktop window is in front of the empty desktop and names no desktop, so the
    // change is confirmed by the server's own reading through the window that was left behind.
    ensure!(
        action["transition"] == "confirmed_changed",
        "the switch to the empty desktop was not confirmed: {switched}"
    );
    ensure!(
        action["before_id"] == origin.as_str(),
        "before_id is not the starting desktop {origin}: {switched}"
    );
    Ok(())
}

/// Reaches a window on another virtual desktop the way an agent does: finds it in
/// `list_virtual_desktops`, begins a session on it and calls `focus_window`. `ledger` stays on the
/// starting desktop and `journal` moves to an added one, so each desktop has a window of its own in
/// front. Goes to `ledger`, then back to `journal` after minimizing it, as a full-screen game
/// minimizes itself when it loses the foreground. Removes the desktop again, whatever the outcome.
fn focus_window_on_another_desktop(cx: &mut Ctx<'_>) -> Result<(), Failure> {
    cx.target("ledger")?;
    let journal = cx.target("journal")?;
    let start = desktops::read(cx)?;
    let created = desktops::create(cx, &start)?.map_err(Failure::host)?;
    let focused = focus_across_desktops(cx, &journal, &created);
    let removed = desktops::remove(cx, &start, &created);
    focused.and(removed)
}

fn focus_across_desktops(cx: &mut Ctx<'_>, journal: &str, created: &str) -> Result<(), Failure> {
    desktops::settle();
    let journal_title = cx.window("journal")?.title.clone();
    let joined = cx.helper(&["--join-desktop", &journal_title])?;
    ensure!(joined.status.success(), "journal was not asked to move");
    cx.expect("journal", "main joined desktop", |events| {
        events
            .iter()
            .any(|event| matches!(event, Event::Other(line) if line == "main joined desktop"))
    })?;
    desktops::settle();
    // Its old reference named the starting desktop.
    let (journal_now, _) = listed_window(cx, "journal", true)?;
    ensure!(
        journal_now != journal,
        "journal kept its reference on another desktop"
    );
    cx.begin(&journal_now)?;
    cx.focus(&journal_now)?;
    cx.end()?;

    let (ledger, ledger_desktop) = listed_window(cx, "ledger", false)?;
    ensure!(
        ledger_desktop != created,
        "ledger is listed on the added desktop {created}"
    );
    // Only list_virtual_desktops shows it, and a capture says where it is.
    let shown = cx.ok("list_windows", json!({}))?;
    ensure!(
        !shown.to_string().contains(&cx.window("ledger")?.title),
        "list_windows lists a window of another desktop: {shown}"
    );
    let capture = cx.refused("capture_window", json!({"window_id": ledger}))?;
    ensure!(
        capture
            .structured
            .to_string()
            .contains("another virtual desktop"),
        "the refusal does not say that the window is on another desktop: {}",
        capture.structured
    );
    reach(cx, "ledger", &ledger, &ledger_desktop)?;

    let minimized = cx.helper(&["--minimize-window", &journal_title])?;
    ensure!(
        minimized.status.success(),
        "journal was not asked to minimize"
    );
    desktops::settle();
    let (journal, journal_desktop) = listed_window(cx, "journal", false)?;
    ensure!(
        journal_desktop == created,
        "journal is listed on {journal_desktop}, not on the added desktop {created}"
    );
    reach(cx, "journal", &journal, created)
}

/// Adds a desktop, which leaves `owner` and `owned` on the starting one, and focuses `owned` in a
/// session on `owner`. Neither window is on the current desktop when the action is admitted.
fn focus_owned_window_on_another_desktop(cx: &mut Ctx<'_>) -> Result<(), Failure> {
    let approved = cx.target("owner")?;
    let dialog = cx.target("owned")?;
    let start = desktops::read(cx)?;
    let created = desktops::create(cx, &start)?.map_err(Failure::host)?;
    let focused = focus_owned_across_desktops(cx, &approved, &dialog, &created);
    let removed = desktops::remove(cx, &start, &created);
    focused.and(removed)
}

fn focus_owned_across_desktops(
    cx: &mut Ctx<'_>,
    approved: &str,
    dialog: &str,
    created: &str,
) -> Result<(), Failure> {
    desktops::settle();
    cx.begin(approved)?;
    // Only focus_window may address it from here.
    let refused = cx.refused(
        "type_text",
        json!({"target_ref": dialog, "text": "no", "observation": {"mode": "none"}}),
    )?;
    ensure!(
        refused.structured["input"]["input_outcome"] == "not_started",
        "input reached a window of another desktop: {}",
        refused.structured
    );
    // That ended the approval, as leaving the desktop always does.
    cx.end()?;
    cx.begin(approved)?;
    let focused = cx.ok(
        "focus_window",
        json!({"window_id": dialog, "observation": {"mode": "none"}}),
    )?;
    ensure!(focused["input"]["owned_window"] == true, "{focused}");
    let (now, left) = desktops::wait(cx, |now| now.current.as_deref() != Some(created))?;
    ensure!(
        left,
        "focus_window reported success but the shell is still on {created}: {now:?}"
    );
    let typed = cx.ok(
        "type_text",
        json!({"target_ref": dialog, "text": "D4", "observation": {"mode": "none"}}),
    )?;
    ensure!(typed["input"]["owned_window"] == true, "{typed}");
    cx.expect("owned", "only the text typed after the switch", |e| {
        events::typed(e) == "D4"
    })?;
    cx.end()
}

/// The reference of window `key` in `list_virtual_desktops` and the desktop it is listed on, which
/// must be marked current only if `current`.
fn listed_window(cx: &mut Ctx<'_>, key: &str, current: bool) -> Result<(String, String), Failure> {
    let title = cx.window(key)?.title.clone();
    let listed = cx.ok("list_virtual_desktops", json!({}))?;
    let found = listed["desktops"]
        .as_array()
        .into_iter()
        .flatten()
        .find_map(|desktop| {
            let window = desktop["windows"]
                .as_array()?
                .iter()
                .find(|window| window["title"] == title.as_str())?;
            Some((window["id"].as_str()?, desktop))
        });
    let Some((id, desktop)) = found else {
        return Err(Failure::assertion(format!(
            "list_virtual_desktops does not list {key}: {listed}"
        )));
    };
    ensure!(
        desktop["is_current"] == current && listed["current_known"] == true,
        "the desktop of {key} should have is_current={current}: {listed}"
    );
    Ok((
        id.to_owned(),
        desktop["id"].as_str().unwrap_or_default().to_owned(),
    ))
}

/// Focuses window `key` on the desktop `desktop`, which is not current, and proves with the
/// shell's own record that Windows went there and with a key press that the session works there.
fn reach(cx: &mut Ctx<'_>, key: &str, id: &str, desktop: &str) -> Result<(), Failure> {
    cx.begin(id)?;
    let result = cx.ok(
        "focus_window",
        json!({"window_id": id, "timeout_ms": 3000, "observation": {"mode": "metadata"}}),
    )?;
    let (now, reached) = desktops::wait(cx, |now| now.current.as_deref() == Some(desktop))?;
    cx.note(format!("evidence focus {key}: {result}, shell {now:?}"));
    ensure!(
        reached,
        "focus_window reported success but the shell is not on {desktop}: {now:?}"
    );
    ensure!(
        result["observation"]["foreground_window"]["id"] == id,
        "{key} is not the foreground window: {result}"
    );
    cx.press(id, &["enter"])?;
    cx.expect(key, "Enter", |events| {
        events
            .iter()
            .any(|event| matches!(event, Event::KeyDown { vk: 0x0D, .. }))
    })?;
    cx.end()
}

/// Notes the shell's desktops and what `list_virtual_desktops` reports for the fixture window
/// `id`: its desktop's `is_current`, read from the window itself rather than the foreground.
/// Returns that reading, `null` when the fixture's desktop is not listed.
fn snapshot(
    cx: &mut Ctx<'_>,
    id: &str,
    label: &str,
) -> Result<(desktops::Desktops, serde_json::Value), Failure> {
    let shell = desktops::read(cx)?;
    let listed = cx.ok("list_virtual_desktops", json!({}))?;
    let all = listed["desktops"].as_array().cloned().unwrap_or_default();
    let fixture_is_current = all
        .iter()
        .find(|desktop| {
            desktop["windows"]
                .as_array()
                .is_some_and(|windows| windows.iter().any(|window| window["id"] == id))
        })
        .map_or(serde_json::Value::Null, |desktop| {
            desktop["is_current"].clone()
        });
    let listed_current: Vec<serde_json::Value> = all
        .iter()
        .filter(|desktop| desktop["is_current"] == true)
        .map(|desktop| desktop["id"].clone())
        .collect();
    cx.note(format!(
        "desktops {label}: shell {shell:?}, fixture_desktop_is_current={fixture_is_current}, \
         listed_current={}",
        serde_json::Value::from(listed_current)
    ));
    Ok((shell, fixture_is_current))
}

/// Runs the fixture helper with `args` until it succeeds, for at most 20 seconds, and returns its
/// standard output. The session tab shows its controls a moment after the state that offers them.
fn helper_until(cx: &mut Ctx<'_>, args: &[&str], what: &str) -> Result<String, Failure> {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let output = cx.helper(args)?;
        if output.status.success() {
            return Ok(String::from_utf8_lossy(&output.stdout).into_owned());
        }
        ensure!(Instant::now() < deadline, "{what}");
        thread::sleep(Duration::from_millis(250));
    }
}

/// The centre of a control whose rectangle the fixture printed as `left top right bottom`.
fn centre_of(rect: &str) -> Result<(i32, i32), Failure> {
    let rect: Vec<i32> = rect
        .split_whitespace()
        .filter_map(|n| n.parse().ok())
        .collect();
    let [left, top, right, bottom] = <[i32; 4]>::try_from(rect.as_slice())
        .map_err(|_| Failure::assertion(format!("bad control rectangle {rect:?}")))?;
    Ok((left.midpoint(right), top.midpoint(bottom)))
}

fn injected_stop_click(cx: &mut Ctx<'_>) -> Result<(), Failure> {
    let id = control(cx, "app")?;
    let rect = helper_until(
        cx,
        &["--stop-button-rect"],
        "the Stop agent button never appeared during a session",
    )?;
    let center = centre_of(&rect)?;
    let refused = cx.refused(
        "click_mouse",
        json!({"target_ref": id, "x": center.0, "y": center.1, "observation": {"mode": "none"}}),
    )?;
    ensure!(
        refused.error_reason() == Some("own_indicator")
            && refused.error_message().contains("Stop button"),
        "wrong refusal: {}",
        refused.structured
    );
    let output = cx.helper(&["--inject-click", &format!("{},{}", center.0, center.1)])?;
    ensure!(
        output.status.success(),
        "the fixture could not inject the click"
    );
    thread::sleep(Duration::from_millis(500));
    let status = cx.ok("get_server_status", json!({}))?;
    ensure!(
        status["stop_state"] == "ready" && status.get("stop_reason").is_none(),
        "control was stopped: {status}"
    );
    let edit = cx.center("app", "edit")?;
    let accepted = cx.click(&id, edit)?;
    ensure!(
        !accepted.is_error,
        "control was stopped: {}",
        accepted.structured
    );
    cx.end()
}

/// After the user's stop the tab keeps an Allow again control that only input hardware can press.
/// The fixture stops the session the way UI Automation does (`BM_CLICK` on Stop agent), which the
/// server takes as the user's stop. Then it tries what a process the agent drives could do: a real
/// injected click on Allow again, `BM_CLICK`, and a left click sent and posted as window messages.
/// Input must stay closed with the `allow_again` recovery step, and a new session is refused.
fn injected_allow_again(cx: &mut Ctx<'_>) -> Result<(), Failure> {
    let id = control(cx, "app")?;
    helper_until(
        cx,
        &["--invoke-stop-button"],
        "the Stop agent button never appeared during a session",
    )?;
    let stopped = |status: &serde_json::Value| {
        status["stop_state"] == "stopped"
            && status["stop_reason"] == "user_stop"
            && status["input_admission"] == "closed"
            && status["recovery"]["action"] == "allow_again"
    };
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let status = cx.ok("get_server_status", json!({}))?;
        if stopped(&status) {
            break;
        }
        ensure!(
            Instant::now() < deadline,
            "the invoked Stop button did not leave a stop the user can reverse: {status}"
        );
        thread::sleep(Duration::from_millis(200));
    }
    let rect = helper_until(
        cx,
        &["--allow-again-rect"],
        "Allow again never appeared after the user's stop",
    )?;
    let center = centre_of(&rect)?;
    let output = cx.helper(&["--inject-click", &format!("{},{}", center.0, center.1)])?;
    ensure!(
        output.status.success(),
        "the fixture could not inject the click"
    );
    let output = cx.helper(&["--message-allow-again"])?;
    ensure!(
        output.status.success(),
        "the fixture could not message Allow again"
    );
    thread::sleep(Duration::from_millis(500));
    let status = cx.ok("get_server_status", json!({}))?;
    ensure!(stopped(&status), "input was allowed again: {status}");
    let refused = cx.refused("begin_control_session", json!({"target_ref": id}))?;
    ensure!(
        refused.error_code() == Some("desktop_work_stopped"),
        "a new session was not refused: {}",
        refused.structured
    );
    cx.end()
}

/// Windows adds a modifier the user holds to injected input, so Delete would arrive as
/// Shift+Delete and a click as a Shift-click. The fixture holds Shift the way a person does, with
/// a real key-down that stays down. Every input tool must be refused with `key_held` before
/// anything reaches the window, and work again once Shift is up. Shift is released whatever the
/// refusals did, so a failure never leaves it down for later tasks.
fn held_modifier_refused(cx: &mut Ctx<'_>) -> Result<(), Failure> {
    let id = control(cx, "app")?;
    let refusals = refused_while_shift_is_held(cx, &id);
    let released = release_key(cx, "0x10");
    if let (Err(refused), Err(stuck)) = (&refusals, &released) {
        return Err(Failure::new(stuck.kind, format!("{refused}; then {stuck}")));
    }
    refusals?;
    released?;
    // The release is queued input: wait until it arrived before expecting plain Delete.
    cx.expect("app", "Shift going up", |e| {
        e.iter()
            .any(|event| matches!(event, Event::KeyUp { vk: 0x10, .. }))
    })?;
    cx.press(&id, &["delete"])?;
    cx.expect("app", "Delete once Shift was released", |e| {
        e.iter()
            .any(|event| matches!(event, Event::KeyDown { role, vk: 0x2E } if role == "main"))
    })?;
    note_unicode_under_alt(cx)?;
    cx.end()
}

fn refused_while_shift_is_held(cx: &mut Ctx<'_>, id: &str) -> Result<(), Failure> {
    let held = cx.helper(&["--hold-key", "0x10"])?;
    ensure!(held.status.success(), "the fixture could not hold Shift");
    let events = cx.expect("app", "Shift going down", |e| {
        e.iter()
            .any(|event| matches!(event, Event::KeyDown { vk: 0x10, .. }))
    })?;
    let before = events.len();
    let edit = cx.center("app", "edit")?;
    let none = json!({"mode": "none"});
    for (tool, arguments) in [
        (
            "press_keys",
            json!({"target_ref": id, "keys": ["delete"], "observation": none}),
        ),
        (
            "type_text",
            json!({"target_ref": id, "text": "a", "observation": none}),
        ),
        (
            "click_mouse",
            json!({"target_ref": id, "x": edit.0, "y": edit.1, "observation": none}),
        ),
        (
            "scroll_mouse",
            json!({"target_ref": id, "x": edit.0, "y": edit.1, "delta_y": -120, "observation": none}),
        ),
    ] {
        let refused = cx.refused(tool, arguments)?;
        ensure!(
            refused.error_reason() == Some("key_held")
                && refused.structured["status"] == "not_started"
                && refused.structured["input"]["sent_events"] == 0,
            "{tool} was not refused before sending anything: {}",
            refused.structured
        );
    }
    thread::sleep(Duration::from_millis(300));
    let leaked: Vec<Event> = cx.window("app")?.events()[before..]
        .iter()
        .filter(|event| event.is_input())
        .cloned()
        .collect();
    ensure!(
        leaked.is_empty(),
        "input reached the window while Shift was held: {leaked:?}"
    );
    Ok(())
}

/// Records, without judging, how a Unicode packet typed under a held Alt reaches a window: as a
/// character, or as a menu mnemonic (`syschar`). The server refuses typing under Alt either way,
/// so this documents why rather than testing the server. Alt is released whatever happens.
fn note_unicode_under_alt(cx: &mut Ctx<'_>) -> Result<(), Failure> {
    let before = cx.window("app")?.events().len();
    let held = cx.helper(&["--hold-key", "0x12"]);
    let typed = match &held {
        Ok(output) if output.status.success() => cx.helper(&["--inject-unicode", "U+0061"]),
        _ => Err(Failure::host("Alt was not held, so nothing was typed")),
    };
    // Released even if holding or typing failed, before any of their errors is reported.
    release_key(cx, "0x12")?;
    ensure!(
        held?.status.success() && typed?.status.success(),
        "the fixture could not type under Alt"
    );
    thread::sleep(Duration::from_millis(300));
    let arrived: Vec<Event> = cx.window("app")?.events()[before..].to_vec();
    cx.note(format!(
        "a Unicode packet under a held Alt arrived as {arrived:?}"
    ));
    Ok(())
}

/// Releases a key the fixture held with `--hold-key`. Windows keeps an injected key down until
/// its key-up, across processes and later tasks, so a failure here is reported, never ignored.
fn release_key(cx: &mut Ctx<'_>, key: &str) -> Result<(), Failure> {
    let output = cx.helper(&["--release-key", key])?;
    ensure!(
        output.status.success(),
        "the fixture could not release key {key}; it may still be held"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_foreground_may_come_from_a_direct_grant_or_the_helper() {
        assert_eq!(
            foreground_path(&json!({"input_outcome": "delivered"})),
            Ok(ForegroundPath::Direct)
        );
        assert_eq!(
            foreground_path(&json!({"activation_helper": "accepted"})),
            Ok(ForegroundPath::Helper)
        );
        for helper in ["refused", "failed"] {
            assert!(foreground_path(&json!({ "activation_helper": helper })).is_err());
        }
    }
}
