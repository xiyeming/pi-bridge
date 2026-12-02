// pi-bridge automation extension — injected into every pi child the bridge spawns
// (`pi -e …/pi-bridge-automation.js`). Registers the `automation` tool so the model can
// create and manage scheduled prompts/shell commands; every call is forwarded to the
// bridge (`POST /internal/automation`), which owns the scheduler (docs/automation-mapping.md).
//
// Environment (set by the bridge when spawning the child, shared with the approval
// extension):
//   PI_BRIDGE_CALLBACK_URL    e.g. http://127.0.0.1:43151
//   PI_BRIDGE_CALLBACK_TOKEN  the bridge password (Bearer)
//   PI_BRIDGE_SESSION_ID      the opencode session this child serves
//
// Without the env the tool still registers but reports the bridge as unreachable, so a
// standalone `pi` keeps working.

import { Type } from "typebox";

export default function (pi) {
  const baseUrl = process.env.PI_BRIDGE_CALLBACK_URL;
  const token = process.env.PI_BRIDGE_CALLBACK_TOKEN;
  const sessionId = process.env.PI_BRIDGE_SESSION_ID;

  async function call(op, args) {
    if (!baseUrl || !token) {
      return { error: "pi-bridge is not reachable (extension env missing); automations need a session run by pi-bridge" };
    }
    const res = await fetch(`${baseUrl}/internal/automation`, {
      method: "POST",
      headers: { "content-type": "application/json", authorization: `Bearer ${token}` },
      body: JSON.stringify({ op, sessionID: sessionId, args }),
    });
    const text = await res.text();
    let body;
    try {
      body = JSON.parse(text);
    } catch {
      body = { raw: text };
    }
    if (!res.ok) {
      return { error: body.error || `bridge answered ${res.status}` };
    }
    return body;
  }

  pi.registerTool({
    name: "automation",
    label: "Automation",
    description:
      "Create and manage this project's automations: scheduled prompts or shell commands. " +
      "action=create needs name, trigger and action. Triggers: {type:\"at\", at: ISO time} runs once; " +
      "{type:\"every\", every:\"30s|15m|2h|1d\"} repeats; {type:\"cron\", cron:\"m h dom mon dow\"} repeats on a cron; " +
      "each takes an optional tz (IANA name). Actions: {type:\"prompt\", prompt, to:{session: id}} messages a session " +
      "(queued while it is busy); {type:\"prompt\", prompt, to:{subagent: agent}} runs a fresh agent session; " +
      "{type:\"shell\", command} runs a command in the project. Event triggers and code actions are NOT supported. " +
      "Use action=list to find ids before pause/resume/delete. An empty list request shows name, trigger, status and next run.",
    parameters: Type.Object({
      action: Type.Union([Type.Literal("create"), Type.Literal("list"), Type.Literal("pause"), Type.Literal("resume"), Type.Literal("delete")], {
        description: "What to do",
      }),
      name: Type.Optional(Type.String({ description: "create: a short label shown in lists" })),
      trigger: Type.Optional(
        Type.Object(
          {
            type: Type.Union([Type.Literal("at"), Type.Literal("every"), Type.Literal("cron")]),
            at: Type.Optional(Type.String({ description: "at: RFC 3339 or YYYY-MM-DD HH:MM" })),
            every: Type.Optional(Type.String({ description: "every: 30s, 15m, 2h, 1d" })),
            cron: Type.Optional(Type.String({ description: "cron: m h dom mon dow" })),
            tz: Type.Optional(Type.String({ description: "IANA time zone, default UTC" })),
          },
          { description: "create: when it runs" },
        ),
      ),
      action_detail: Type.Optional(
        Type.Object(
          {
            type: Type.Union([Type.Literal("prompt"), Type.Literal("shell")]),
            prompt: Type.Optional(Type.String()),
            to: Type.Optional(
              Type.Object({
                session: Type.Optional(Type.String({ description: "target session id" })),
                subagent: Type.Optional(Type.String({ description: "agent name for a fresh session" })),
              }),
            ),
            command: Type.Optional(Type.String({ description: "shell: the command" })),
          },
          { description: "create: what it runs (field name is action_detail because action names the operation)" },
        ),
      ),
      id: Type.Optional(Type.String({ description: "pause/resume/delete: the automation id" })),
      expires: Type.Optional(Type.String({ description: "create: ISO time after which it stops" })),
      directory: Type.Optional(Type.String({ description: "list: only this project" })),
    }),
    async execute(_toolCallId, params) {
      const wrap = (body) => ({ content: [{ type: "text", text: JSON.stringify(body, null, 2) }], details: body });
      switch (params.action) {
        case "create": {
          if (!params.name || !params.trigger) return wrap({ error: "create needs name and trigger" });
          if (!params.action_detail) return wrap({ error: "create needs action_detail (the prompt or shell to run)" });
          const body = await call("create", {
            name: params.name,
            trigger: params.trigger,
            action: params.action_detail,
            ...(params.expires ? { expires: params.expires } : {}),
          });
          return wrap(body);
        }
        case "list":
          return wrap(await call("list", params.directory ? { directory: params.directory } : {}));
        case "pause":
        case "resume":
        case "delete": {
          if (!params.id) return wrap({ error: `${params.action} needs id (find it with list)` });
          return wrap(await call(params.action, { id: params.id }));
        }
      }
    },
  });
}
