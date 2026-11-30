// pi-bridge approval extension — injected into every pi child the bridge spawns
// (`pi -e …/pi-bridge-approval.js`). Intercepts `tool_call` and asks the bridge for a
// decision; the bridge surfaces it to the desktop as `permission.asked` and the user's
// approve/reply comes back through `POST /internal/permission`'s held HTTP response.
//
// Environment (set by the bridge when spawning the child):
//   PI_BRIDGE_CALLBACK_URL  e.g. http://127.0.0.1:43151
//   PI_BRIDGE_CALLBACK_TOKEN  the bridge password (Bearer)
//   PI_BRIDGE_SESSION_ID      the opencode session this child serves
//   PI_BRIDGE_SAFE_TOOLS      comma list of tools that never need approval
//                             (default "read,grep,glob,ls,find,todo")
//
// Behavior:
//   - no env configured → extension is inert (pi run standalone keeps native behavior)
//   - tool in the safe list → allowed without asking
//   - otherwise → POST {sessionId, callId, tool, input} and await the desktop's decision
//   - channel failure / timeout → BLOCK (fail safe), with the reason the timeline shows

export default function (pi) {
  const baseUrl = process.env.PI_BRIDGE_CALLBACK_URL;
  const token = process.env.PI_BRIDGE_CALLBACK_TOKEN;
  const sessionId = process.env.PI_BRIDGE_SESSION_ID;
  const safe = new Set(
    (process.env.PI_BRIDGE_SAFE_TOOLS || "read,grep,glob,ls,find,todo")
      .split(",")
      .map((s) => s.trim())
      .filter(Boolean),
  );
  if (!baseUrl || !token || !sessionId) {
    console.error("[pi-bridge-approval] env 未配置，扩展不生效");
    return; // standalone pi run: nothing to do
  }
  console.error(`[pi-bridge-approval] 已加载: ${baseUrl} session=${sessionId} safe=${[...safe].join(",")}`);

  pi.on("tool_call", async (event) => {
    console.error(`[pi-bridge-approval] tool_call: ${event.toolName} (safe=${safe.has(event.toolName)})`);
    if (safe.has(event.toolName)) {
      return; // read-only tool: no approval needed
    }
    const controller = new AbortController();
    // The user may take their time in the desktop's approval UI.
    const timer = setTimeout(() => controller.abort(), 10 * 60 * 1000);
    try {
      console.error(`[pi-bridge-approval] fetch ${baseUrl}/internal/permission …`);
      const resp = await fetch(`${baseUrl}/internal/permission`, {
        method: "POST",
        headers: {
          "content-type": "application/json",
          authorization: `Bearer ${token}`,
        },
        body: JSON.stringify({
          sessionId,
          callId: event.toolCallId,
          tool: event.toolName,
          input: event.input ?? {},
        }),
        signal: controller.signal,
      });
      console.error(`[pi-bridge-approval] fetch 返回 ${resp.status}`);
      if (!resp.ok) {
        const text = await resp.text().catch(() => "");
        return { block: true, reason: `审批通道失败（${resp.status}）：${text.slice(0, 120)}` };
      }
      const answer = await resp.json();
      console.error(`[pi-bridge-approval] 审批结果: approve=${answer.approve}`);
      if (!answer.approve) {
        return { block: true, reason: answer.reason || "用户拒绝了该操作" };
      }
      // Approved: fall through, tool proceeds with its (possibly unchanged) input.
    } catch (error) {
      const why = error?.name === "AbortError" ? "审批超时（10 分钟未响应）" : `审批通道不可用：${error}`;
      console.error(`[pi-bridge-approval] fetch 异常: ${why}`);
      return { block: true, reason: why };
    } finally {
      clearTimeout(timer);
    }
  });
}
