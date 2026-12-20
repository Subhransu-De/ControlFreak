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

test("releases once when the server arms control but the opening reply is lost", async () => {
  const calls = [];
  const controller = new AbortController();
  let armed = false;
  const callTool = async ({ name, arguments: args }) => {
    calls.push(name);
    if (name === "begin_control_session") {
      armed = true;
      controller.abort();
      throw new Error("lost opening reply");
    }
    assert.equal(name, "end_control_session");
    assert.deepEqual(args, {});
    armed = false;
    return wrap({ status: "closed" });
  };
  await assert.rejects(runApprovedPlan({
    callTool, target: "fixture", steps: [click], signal: controller.signal,
  }), /lost opening reply/);
  assert.deepEqual(calls, ["begin_control_session", "end_control_session"]);
  assert.equal(armed, false);
});

test("cleans up an ambiguous opening reply but skips a refusal or pre-cancelled plan", async () => {
  const calls = [];
  const controller = new AbortController();
  const run = reply => runApprovedPlan({
    target: "fixture", steps: [click], signal: controller.signal,
    callTool: async ({ name }) => {
      calls.push(name);
      return name === "end_control_session" ? wrap({ status: "not_owned" }) : reply;
    },
  });
  const uncertain = await run(undefined);
  assert.equal(uncertain.verified, false);
  assert.equal(uncertain.release.structuredContent.status, "not_owned");
  assert.deepEqual(calls.splice(0), ["begin_control_session", "end_control_session"]);
  assert.equal((await run({ isError: true })).verified, false);
  assert.deepEqual(calls.splice(0), ["begin_control_session"]);
  controller.abort();
  await assert.rejects(run(), { name: "AbortError" });
  assert.deepEqual(calls, []);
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
