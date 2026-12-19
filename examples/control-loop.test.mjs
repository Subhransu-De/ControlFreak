import assert from "node:assert/strict";
import test from "node:test";
import { runApprovedPlan } from "./control-loop.mjs";

const wrap = data => ({ isError: false, structuredContent: data });
const ok = {
  status: "completed", input: { input_outcome: "input_sent", cleanup: "not_needed", target_remained_foreground: true },
  observation_status: "succeeded", observation: { foreground_window: { id: "fixture" } },
};
const click = { name: "click_mouse", arguments: { x: 1, y: 1 }, verify: () => true };

function fixture(action, first = click) {
  const controller = new AbortController();
  const calls = [];
  const callTool = async request => {
    calls.push(request.name);
    if (request.name === "end_control_session") {
      assert.deepEqual(request.arguments, {});
      return wrap({ status: "closed" });
    }
    assert.equal(request.arguments.target_ref, "fixture");
    if (request.name === "begin_control_session")
      return wrap({ status: "armed", session: { approved_target_ref: "fixture" } });
    if (request.name === "focus_window") return wrap(ok);
    return action(controller);
  };
  return { calls, run: () => runApprovedPlan({ callTool, target: "fixture", steps: [first, click], signal: controller.signal }) };
}

for (const status of ["partially_sent", "unknown", "completed_unverified", "not_started"]) {
  test("halts on " + status + " even with isError=false", async () => {
    const { calls, run } = fixture(() => wrap({ ...ok, status, retry_action: false }));
    const result = await run();
    assert.equal(result.verified, false);
    assert.equal(result.history.at(-1).reply.structuredContent.status, status);
    assert.deepEqual(calls, ["begin_control_session", "focus_window", "click_mouse", "end_control_session"]);
  });
}

test("checks evidence, foreground, batch reports and user stop before the next input", async () => {
  for (const action of [
    () => wrap({ ...ok, observation_status: "failed" }),
    () => wrap({ ...ok, input: { ...ok.input, target_remained_foreground: false } }),
    () => ({ ...wrap(ok), isError: true }),
    controller => { controller.abort(); return wrap(ok); },
  ]) {
    const { run, calls } = fixture(action);
    assert.equal((await run()).verified, false);
    assert.equal(calls.length, 4);
  }
  const batch = { ...click, name: "run_actions", arguments: { steps: [{ action: "click", x: 1, y: 1 }] } };
  const { run, calls } = fixture(() => wrap({ ...ok, action: { steps: [{ index: 0, status: "skipped", action: "click", cleanup: "not_needed" }] } }), batch);
  assert.equal((await run()).verified, false);
  assert.equal(calls.length, 4);
});

test("never replays a lost reply and releases the session", async () => {
  const { run, calls } = fixture(() => { throw new Error("lost reply"); });
  await assert.rejects(run, /lost reply/);
  assert.equal(calls.length, 4);
  assert.equal(calls.at(-1), "end_control_session");
});

test("only a verified effect permits the next action", async () => {
  for (const verified of [true, false]) {
    const { run, calls } = fixture(() => wrap(ok), { ...click, verify: () => verified });
    const result = await run();
    assert.equal(result.verified, verified);
    assert.equal(calls.length, verified ? 5 : 4);
    assert.equal(result.release.structuredContent.status, "closed");
  }
});
