// The extension passed in with -e when aca starts omp (crates/aca-core/src/agent/omp.rs), not installed into omp's config
// directory. Only forwards: omp's events become hook-protocol shape and go to `aca hook omp`; how the state changes is on
// aca's side (agent/lifecycle.rs).
// Does nothing when not started by aca (no ACA_SESSION_ID in the environment). Silent on any error: failing to report
// mustn't get in the way of the conversation.
// Subscribes to no tool event (tool_call, tool_result, tool_approval_*): any handler there stops omp from launching
// subagents early while a reply still streams. Approval and question dialogs reach aca through omp's own status report
// (OSC 7501) instead.
import { spawn } from "node:child_process";

export default function (pi: any) {
  const { ACA_SESSION_ID: id, ACA_BIN: bin, ACA_TOOL: tool } = process.env;
  if (!id || !bin) return;
  // Report one after another: aca receives them in the same order they happen here
  let chain: Promise<void> = Promise.resolve();
  const report = (ctx: any, event: string, extra: Record<string, unknown> = {}) => {
    const sm = ctx?.sessionManager;
    const payload = {
      hook_event_name: event,
      session_id: sm?.getSessionId?.() ?? "",
      transcript_path: sm?.getSessionFile?.() ?? "",
      cwd: ctx?.cwd ?? "",
      title: sm?.getSessionName?.() ?? "",
      ...extra,
    };
    chain = chain.then(
      () =>
        new Promise<void>((done) => {
          try {
            const p = spawn(bin, ["hook", tool || "omp"], { stdio: ["pipe", "ignore", "ignore"] });
            p.on("error", () => done());
            p.on("close", () => done());
            p.stdin.on("error", () => {});
            p.stdin.end(JSON.stringify(payload));
          } catch {
            done();
          }
        }),
    );
    return chain;
  };
  const text = (content: any) =>
    typeof content === "string" ? content : (content ?? []).filter((c: any) => c?.type === "text").map((c: any) => c.text).join("");

  // When the current turn was handed over: agent_end carries the whole context, so a reply older than this belongs to an
  // earlier turn
  let since = 0;
  // An automatic compaction also sends the session_*compact events: report it once, as automatic
  let auto = false;

  pi.on("session_start", (_e: any, ctx: any) => report(ctx, "SessionStart", { source: "startup" }));
  // /new, /resume and /fork switch the conversation in place; there's no shutdown and start pair as in pi
  pi.on("session_switch", (e: any, ctx: any) => report(ctx, "SessionStart", { source: e.reason || "resume" }));
  pi.on("before_agent_start", (e: any, ctx: any) => {
    // Bringing a parked subagent back, not a prompt
    if (e.reason === "revive") return;
    since = Date.now();
    report(ctx, "UserPromptSubmit", { prompt: e.prompt ?? "" });
  });
  // One per stopped loop: an automatic retry or continuation says willContinue, the real end doesn't. Waiting on background
  // work also says willContinue, but the turn is over for you until that work wakes it
  pi.on("agent_end", (e: any, ctx: any) => {
    if (e.willContinue && !e.awaitingAsyncWork) return;
    const last = [...(e.messages ?? [])].reverse().find((m: any) => m?.role === "assistant");
    const fresh = last && !(typeof last.timestamp === "number" && last.timestamp < since);
    // Esc before any reply puts the prompt back into the input box and leaves no reply of this turn
    if (!fresh || last.stopReason === "aborted") report(ctx, "Interrupt");
    else if (last.stopReason === "error") report(ctx, "StopFailure", { error: last.errorMessage || "" });
    else report(ctx, "Stop", { last_assistant_message: text(last.content), background_tasks: e.awaitingAsyncWork ? [{}] : [] });
  });
  pi.on("auto_compaction_start", (_e: any, ctx: any) => {
    auto = true;
    report(ctx, "PreCompact", { trigger: "auto" });
  });
  pi.on("auto_compaction_end", (_e: any, ctx: any) => {
    if (auto) report(ctx, "PostCompact", { trigger: "auto" });
    auto = false;
  });
  pi.on("session_before_compact", (_e: any, ctx: any) => {
    if (!auto) report(ctx, "PreCompact", { trigger: "manual" });
  });
  pi.on("session_compact", (_e: any, ctx: any) => {
    if (!auto) report(ctx, "PostCompact", { trigger: "manual" });
  });
  // On exit, let omp go only after it finishes reporting (it waits up to 2 seconds)
  pi.on("session_shutdown", (_e: any, ctx: any) => report(ctx, "SessionEnd", { reason: "quit" }));
}
