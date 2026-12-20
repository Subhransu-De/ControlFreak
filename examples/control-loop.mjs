// Client-side example. Use a dedicated MCP connection with no existing control session.
// Abort the signal on a user stop, a session_stopped notification or a cancelled turn.
const inputs = new Set([
  "move_mouse", "click_mouse", "drag_mouse", "scroll_mouse", "click_text",
  "press_keys", "type_text", "act_on_element", "run_actions",
]);

// A successful delivery still needs an application-specific effect check.
function delivered(reply, request) {
  const data = reply?.structuredContent;
  if (reply?.isError || data?.status !== "completed" || data.retry_action === false ||
      data.error || data.input?.input_outcome !== "input_sent" ||
      !["not_needed", "succeeded"].includes(data.input.cleanup) || data.input.split_character) {
    return false;
  }
  if (request.name === "run_actions") {
    const steps = data.action?.steps;
    if (!Array.isArray(steps) || !steps.length || steps.length !== request.arguments.steps?.length ||
        !steps.every((step, index) => step.index === index && step.status === "completed" &&
          step.action === request.arguments.steps[index].action &&
          !step.split_character && ["not_needed", "succeeded"].includes(step.cleanup))) return false;
  }
  return data.observation_status === "succeeded" && data.observation != null &&
    data.input.target_remained_foreground === true;
}

// callTool takes an MCP request and returns the unmodified CallToolResult.
// Each verify function must establish the intended effect using fresh evidence.
// A caller must decide how to recover after a refusal, timeout or lost reply.
export async function runApprovedPlan({ callTool, target, steps, signal }) {
  if (!target || !signal || !steps.length || steps.some(step =>
    !inputs.has(step.name) || typeof step.verify !== "function" ||
    (step.arguments?.target_ref !== undefined && step.arguments.target_ref !== target))) {
    throw new TypeError("Expected a bounded input plan for one approved target with verification");
  }
  const history = [];
  const result = { history, verified: false };
  const send = async (name, args) => {
    signal.throwIfAborted();
    const request = { name, arguments: { ...args, target_ref: target } };
    const reply = await callTool(request);
    history.push({ name, reply });
    return { request, reply };
  };
  signal.throwIfAborted();
  // A missing reply can still mean the server armed this dedicated connection.
  let refused = false;
  try {
    const { reply } = await send("begin_control_session", {});
    refused = reply?.isError === true;
    if (refused || reply?.structuredContent?.status !== "armed") return result;
    if (reply.structuredContent.session?.approved_target_ref !== target) return result;
    const focus = await send("focus_window", { observation: { mode: "metadata" } });
    if (signal.aborted || !delivered(focus.reply, focus.request)) return result;
    for (const step of steps) {
      const { request, reply } = await send(step.name, step.arguments);
      if (signal.aborted || !delivered(reply, request)) return result;
      if (await step.verify(reply) !== true || signal.aborted) return result;
    }
    result.verified = true;
    return result;
  } finally {
    // Cleanup is allowed after a stop. Never send more input or reopen admission here.
    if (!refused) result.release = await callTool({ name: "end_control_session", arguments: {} });
  }
}
