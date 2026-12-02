#!/usr/bin/env python3
"""Contract checks for pi-bridge against opencode-kit's client behavior.

Every assertion mirrors a concrete reading of the opencode-rune client source:

  #  client source (opencode-rune/crates/...)                     what we assert
  -- ------------------------------------------------------------ --------------------------------
  1  servers/probe.rs (ServerInfo::from_json)                      /api/info 200, version string,
                                                                   paths.tmp string, capabilities obj
  2  client.rs:195 (Authorization Basic "opencode:<pw>")           401 without / wrong password
  3  client.rs:693 events()                                        /api/event 200 + text/event-stream,
                                                                   first record type=server.connected,
                                                                   heartbeat within the 25 s idle limit
  4  client.rs event_line()                                        records are `data: {json}` lines
  5  project.rs parse_project/parse_location                       /api/project array, /api/location
                                                                   directory+project.directory
  6  model/parse.rs parse_sessions                                 /api/session JSON array
  7  worker.rs Request::Active                                     /api/session/active -> 404 (fine)
  8  client/automations.rs is_*_endpoint_unsupported               unimplemented endpoints -> 404/501
  9  local_service.rs parse_service_json                           registration {url,port,password}

Usage:
  contract-check.py --url http://127.0.0.1:PORT --password PW [--skip-sse]
"""

import argparse
import base64
import json
import socket
import sys
import time
import urllib.error
import urllib.request

PASS, FAIL = 0, 0


def check(name, ok, detail=""):
    global PASS, FAIL
    ok = bool(ok)
    mark = "PASS" if ok else "FAIL"
    print(f"[{mark}] {name}" + (f" — {detail}" if detail and not ok else ""))
    PASS, FAIL = PASS + ok, FAIL + (not ok)


def auth_header(password):
    token = base64.b64encode(f"opencode:{password}".encode()).decode()
    return {"Authorization": f"Basic {token}"}


def request(url, password=None, timeout=10):
    req = urllib.request.Request(url, headers=auth_header(password) if password else {})
    try:
        with urllib.request.urlopen(req, timeout=timeout) as resp:
            return resp.status, dict(resp.headers), resp.read()
    except urllib.error.HTTPError as e:
        return e.code, dict(e.headers), e.read()


def raw_socket_connect_lines(host, port, path, password, seconds):
    """Read raw lines off the SSE socket for `seconds`, return them."""
    token = base64.b64encode(f"opencode:{password}".encode()).decode()
    req = (
        f"GET {path} HTTP/1.1\r\n"
        f"Host: {host}:{port}\r\n"
        f"Accept: text/event-stream\r\n"
        f"Authorization: Basic {token}\r\n"
        f"\r\n"
    )
    s = socket.create_connection((host, port), timeout=seconds)
    s.sendall(req.encode())
    s.settimeout(seconds)
    lines, deadline = [], time.monotonic() + seconds
    buf = b""
    while time.monotonic() < deadline:
        try:
            chunk = s.recv(4096)
        except socket.timeout:
            break
        if not chunk:
            break
        buf += chunk
    s.close()
    return buf.decode("utf-8", "replace")


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--url", required=True)
    ap.add_argument("--password", required=True)
    ap.add_argument("--skip-sse", action="store_true", help="skip the 12 s SSE heartbeat wait")
    ap.add_argument("--expect-registered", action="store_true", help="verify state-dir service.json")
    ap.add_argument("--state-file", help="path of the service.json registration to verify")
    args = ap.parse_args()

    base = args.url.rstrip("/")
    pw = args.password

    # --- 2. auth -----------------------------------------------------------------
    status, _, _ = request(f"{base}/api/info")
    check("no auth -> 401", status == 401, f"got {status}")
    status, _, _ = request(f"{base}/api/info", password="wrong-password")
    check("wrong password -> 401", status == 401, f"got {status}")

    # --- 1. /api/info ------------------------------------------------------------
    status, headers, body = request(f"{base}/api/info", password=pw)
    info = json.loads(body) if status == 200 else {}
    version = info.get("version")
    check("/api/info -> 200", status == 200, f"got {status}")
    check("/api/info version is a string", isinstance(version, str) and version, repr(version))
    check("/api/info paths.tmp is a string", isinstance(info.get("paths", {}).get("tmp"), str))
    check("/api/info capabilities.persistentPty is bool",
          isinstance(info.get("capabilities", {}).get("persistentPty"), bool))
    ctype = next((v for k, v in headers.items() if k.lower() == "content-type"), "")
    check("/api/info content-type json", "json" in ctype.lower())

    # --- 4+3. SSE -----------------------------------------------------------------
    host, port = base.replace("http://", "").split(":")
    raw = raw_socket_connect_lines(host, int(port), "/api/event", pw, 2 if args.skip_sse else 12)
    header, _, rest = raw.partition("\r\n\r\n")
    status_line = header.splitlines()[0]
    check("/api/event status line 200", " 200 " in status_line, status_line)
    check("/api/event content-type text/event-stream",
          "text/event-stream" in header.lower())

    data_lines = [l for l in rest.splitlines() if l.startswith("data:")]
    check("records are `data: {json}` lines", len(data_lines) >= 1)
    parsed = []
    for line in data_lines:
        try:
            parsed.append(json.loads(line[len("data:"):].strip()))
        except json.JSONDecodeError:
            pass
    check("every data line is one JSON object", len(parsed) == len(data_lines))
    check("first record is server.connected",
          bool(parsed) and parsed[0].get("type") == "server.connected", repr(parsed[:1]))
    if not args.skip_sse:
        types = [p.get("type") for p in parsed]
        check("heartbeat arrives within 12s (idle limit 25s)", "server.heartbeat" in types, repr(types))

    # --- 5. project / location ------------------------------------------------------
    status, _, body = request(f"{base}/api/project", password=pw)
    projects = json.loads(body) if status == 200 else None
    check("/api/project -> 200 array", status == 200 and isinstance(projects, list))
    if projects:
        p0 = projects[0]
        check("project shape (id/worktree/name/time.active)",
              isinstance(p0.get("id"), str) and isinstance(p0.get("worktree"), str)
              and isinstance(p0.get("name"), str) and "active" in p0.get("time", {}))
    status, _, body = request(f"{base}/api/location", password=pw)
    loc = json.loads(body) if status == 200 else {}
    check("/api/location directory+project.directory",
          status == 200 and loc.get("directory") and loc.get("project", {}).get("directory"))

    # --- tokens 形状（Tokens::parse 读嵌套 cache.read/cache.write） -----------------
    status, _, body = request(f"{base}/api/session", password=pw)
    sessions = json.loads(body) if status == 200 else []
    checked = False
    for sess in sessions[:3]:
        status, _, body = request(f"{base}/api/session/{sess['id']}/message", password=pw)
        if status != 200:
            continue
        for m in json.loads(body).get("data", []):
            if m.get("type") == "assistant":
                tokens = m.get("tokens") or {}
                check("assistant tokens 是 opencode 形状（嵌套 cache.read/cache.write）",
                      isinstance(tokens.get("cache"), dict) and "read" in tokens["cache"] and "write" in tokens["cache"],
                      repr(tokens)[:120])
                check("assistant tokens 有 reasoning 键", "reasoning" in tokens, repr(tokens)[:80])
                checked = True
                break
        if checked:
            break
    if not checked:
        # No assistant message to inspect (fresh bridge / CI without a model): the shape is
        # covered by the bridge's unit tests; skip rather than fail.
        print("[SKIP] tokens 形状（无 assistant 消息可查，由单测覆盖）")

    # --- 6/7. sessions ------------------------------------------------------------
    status, _, body = request(f"{base}/api/session?limit=120", password=pw)
    sessions = json.loads(body) if status == 200 else None
    check("/api/session -> 200 JSON array", status == 200 and isinstance(sessions, list))

    # --- 6b. session list filters (client.rs:605 children(), inbox/model.rs:694) ------
    # The desktop lists a session's subagent children via `?parentID=<id>` and root
    # sessions via `?parentID=null`; every row carries `parentID` (parse.rs:20).
    check("/api/session rows carry parentID key",
          isinstance(sessions, list) and all("parentID" in s for s in sessions))
    status, _, body = request(f"{base}/api/session?parentID=null", password=pw)
    roots = json.loads(body) if status == 200 else None
    check("?parentID=null -> only root sessions",
          status == 200 and isinstance(roots, list) and all(s.get("parentID") is None for s in roots))
    status, _, body = request(f"{base}/api/session?parentID=ses_nonexistent", password=pw)
    children = json.loads(body) if status == 200 else None
    check("?parentID=<unknown> -> empty array",
          status == 200 and children == [])
    # Child rows, when any exist, must name their parent and never appear under null.
    if isinstance(sessions, list):
        kids = [s for s in sessions if s.get("parentID")]
        check("child rows excluded from ?parentID=null",
              isinstance(roots, list) and all(k["id"] not in {r["id"] for r in roots} for k in kids))
    status, _, body = request(f"{base}/api/session?archived=true", password=pw)
    check("?archived=true -> empty array (no archive)",
          status == 200 and json.loads(body) == [])

    # --- 6c. inbox（model/inbox.rs：{data:[{id,type,payload,delivery}]}） ----------------
    if isinstance(sessions, list) and sessions:
        sid = sessions[0]["id"]
        status, _, body = request(f"{base}/api/session/{sid}/inbox", password=pw)
        inbox = json.loads(body).get("data") if status == 200 else None
        check("GET /inbox -> 200 {data:[…]}", isinstance(inbox, list))
        check("inbox rows well-shaped (or empty)",
              isinstance(inbox, list) and all(
                  i.get("type") == "user" and i.get("delivery") in ("queue", "steer") and "payload" in i
                  for i in inbox))
    # 未实现的 shell 停止 → 4xx/501，桌面写失败可读（非 5xx 崩溃）
    status, _, _ = request(f"{base}/api/shell/sh_nonexistent", password=pw)
    check("GET /api/shell/<unknown> -> 404", status == 404, f"got {status}")

    # --- 6d. automation（model/automation.rs：{data:[…]}，桌面轮询此列表） ----------------
    status, _, body = request(f"{base}/api/experimental/automation", password=pw)
    check("GET /automation -> 200 {data:[…]}",
          status == 200 and isinstance(json.loads(body).get("data"), list))
    # 不支持的类型在建时拒（422），不是存个坏数据
    import urllib.request as _ur
    def _post(path, payload):
        headers = {"content-type": "application/json", **auth_header(pw)}
        req = _ur.Request(base + path, data=json.dumps(payload).encode(), method="POST", headers=headers)
        try:
            with _ur.urlopen(req, timeout=10) as r:
                return r.status, json.loads(r.read() or b"{}")
        except urllib.error.HTTPError as e:
            return e.code, {}
    st, _ = _post("/api/experimental/automation", {"name": "x", "trigger": {"type": "event", "server": "s", "event": "e"}, "action": {"type": "shell", "command": "true"}})
    check("event trigger -> 422", st == 422, f"got {st}")
    st, _ = _post("/api/experimental/automation", {"name": "x", "trigger": {"type": "every", "every": "1h"}, "action": {"type": "code", "code": "1"}})
    check("code action -> 422", st == 422, f"got {st}")
    st, created = _post("/api/experimental/automation", {"name": "contract", "trigger": {"type": "every", "every": "1h"}, "action": {"type": "shell", "command": "true"}})
    auto = created.get("data", {})
    check("create -> 200 with nextDueAt", st == 200 and auto.get("nextDueAt"), f"got {st}")
    if auto.get("id"):
        aid = auto["id"]
        st, paused = _post(f"/api/experimental/automation/{aid}/pause", {})
        check("pause -> status paused", st == 200 and paused.get("data", {}).get("status") == "paused", f"got {st}")
        req = _ur.Request(f"{base}/api/experimental/automation/{aid}", method="DELETE", headers=auth_header(pw))
        with _ur.urlopen(req, timeout=10) as r:
            check("delete -> 204", r.status == 204, f"got {r.status}")
    # /api/command 必须列出 automation（桌面的创建引导探测）
    status, _, body = request(f"{base}/api/command", password=pw)
    cmds = json.loads(body) if status == 200 else []
    cmds = cmds if isinstance(cmds, list) else cmds.get("data", [])
    check("/api/command lists automation", any(c.get("name") == "automation" for c in cmds))
    status, _, _ = request(f"{base}/api/session/active", password=pw)
    check("/api/session/active -> 404 (none active)", status == 404, f"got {status}")

    # --- 8. graceful degradation (automation is supported since M4; job/plugin stay 404) ---
    status, _, _ = request(f"{base}/api/experimental/job", password=pw)
    check("/api/experimental/job -> 404 (unsupported)", status == 404, f"got {status}")
    status, _, _ = request(f"{base}/api/plugin", password=pw)
    check("/api/plugin -> 404 (unsupported)", status == 404, f"got {status}")
    status, _, _ = request(f"{base}/api/whatever/unknown", password=pw)
    check("unknown api route -> 404", status == 404, f"got {status}")

    # --- 9. registration ------------------------------------------------------------
    if args.expect_registered and args.state_file:
        reg = json.load(open(args.state_file))
        check("service.json url matches the bound port",
              reg.get("url") == base, f"{reg.get('url')} != {base}")
        check("service.json password matches", reg.get("password") == pw)
        check("service.json has id/version/pid",
              all(k in reg for k in ("id", "version", "pid")))

    print(f"\n{PASS} passed, {FAIL} failed")
    sys.exit(1 if FAIL else 0)


if __name__ == "__main__":
    main()
