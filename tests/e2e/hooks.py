"""Hook and setup flows for Command Code, Cursor, Gemini, Copilot and opencode against one isolated daemon.

    cargo build && python3 tests/e2e/hooks.py
"""
import base64, json, os, re, shutil, socket, sqlite3, subprocess, tempfile, threading, time

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
BIN = os.path.join(ROOT, "target", "debug", "reason-network")
D = tempfile.mkdtemp(prefix="reason-network-hooks-")
# Only these variables: setup writes to every agent it finds, and some name their own home (GROK_HOME, …).
env = {k: os.environ[k] for k in ("HOME", "PATH", "TMPDIR", "LANG", "USER") if k in os.environ}
env.update(REASON_NETWORK_HOME=os.path.join(D, "home"), REASON_NETWORK_NO_MDNS="1", REASON_NETWORK_NO_SERVICE="1", REASON_NETWORK_MACHINE="box")
env["REASON_NETWORK_CODEX_BIN"] = os.path.join(D, "none")  # never this machine's Codex: mail would go into it
# A Claude Code setup of our own (never this machine's real sessions, which Reason Network could deliver into).
CLAUDE = os.path.join(D, "claude")
os.makedirs(os.path.join(CLAUDE, "sessions"))
with open(os.path.join(CLAUDE, ".claude.json"), "w") as f:
    json.dump({"mcpServers": {"reason-network": {"type": "stdio", "command": BIN, "args": ["mcp"]}}}, f)
env["CLAUDE_CONFIG_DIR"] = CLAUDE
results = []


def check(name, ok, detail=""):
    results.append(ok)
    print(f"{'PASS' if ok else 'FAIL'}: {name}" + ("" if ok else f"\n      {detail}"))


def run(*args, stdin=None, cwd=None):
    r = subprocess.run([BIN, *args], env=env, capture_output=True, text=True, input=stdin, timeout=30, cwd=cwd)
    return (r.stdout + r.stderr).strip()


def hook(agent, event, payload):
    return run("hook", agent, event, stdin=json.dumps(payload))


proj = os.path.join(D, "proj")
os.makedirs(proj)
run("init", "hooks", "--as", "alex", "--no-setup")

# The address the group-send error suggests works in a terminal that has sent nothing yet.
out = run("send", "*", "hi", "--from", "alex/terminal")
check("--from <you>/terminal works before the terminal has sent anything", "isn't registered" not in out and "not registered" not in out, out)

cmd_home = os.path.join(D, "cmd-home")
cmd_bin = os.path.join(D, "cmd-bin")
os.makedirs(cmd_bin)
with open(os.path.join(cmd_bin, "cmd"), "w") as f:
    f.write("#!/bin/sh\nexit 0\n")
os.chmod(os.path.join(cmd_bin, "cmd"), 0o755)
os.makedirs(os.path.join(cmd_home, ".commandcode"))
cmd_mcp_path = os.path.join(cmd_home, ".commandcode", "mcp.json")
cmd_settings_path = os.path.join(cmd_home, ".commandcode", "settings.json")
with open(cmd_mcp_path, "w") as f:
    json.dump({"mcpServers": {"other": {"transport": "stdio", "command": "other-mcp"}}}, f)
with open(cmd_settings_path, "w") as f:
    json.dump({"model": "kept", "hooks": {
        "SessionStart": [{"hooks": [{"type": "command", "command": "other start"}]}],
        "PostToolUse": [{"matcher": "shell", "hooks": [{"type": "command", "command": "other tool"}]}],
        "Stop": [{"hooks": [{"type": "command", "command": "other stop"}]}],
    }}, f)
cmd_setup_env = dict(env, HOME=cmd_home, PATH=cmd_bin + os.pathsep + env.get("PATH", ""))
def setup_cmd(*args):
    return subprocess.run([BIN, "setup", *args, "--no-service"], env=cmd_setup_env, capture_output=True, text=True, timeout=30)
setup_result = setup_cmd()
setup_again = setup_cmd()
with open(cmd_mcp_path) as f:
    cmd_mcp = json.load(f)["mcpServers"]
with open(cmd_settings_path) as f:
    cmd_settings = json.load(f)
cmd_server = cmd_mcp.get("reason-network", {})
cmd_hooks = cmd_settings["hooks"]
check("setup adds Command Code's local stdio server and preserves other MCP servers",
      setup_result.returncode == 0 and cmd_mcp.get("other", {}).get("command") == "other-mcp"
      and cmd_server.get("transport") == "stdio" and cmd_server.get("command") == BIN
      and cmd_server.get("args") == ["mcp"] and cmd_server.get("env", {}).get("REASON_NETWORK_AGENT") == "cmd", setup_result.stdout + setup_result.stderr)
check("setup merges only supported Command Code hooks once and preserves unrelated settings",
      cmd_settings.get("model") == "kept"
      and setup_again.returncode == 0
      and all(sum("hook cmd " in h.get("command", "") for group in cmd_hooks[event] for h in group.get("hooks", [])) == 1
              for event in ("SessionStart", "PostToolUse", "Stop"))
      and any(h.get("command") == "other tool" for group in cmd_hooks["PostToolUse"] for h in group.get("hooks", [])), cmd_settings)
remove_result = setup_cmd("--remove")
with open(cmd_mcp_path) as f:
    cmd_mcp = json.load(f)["mcpServers"]
with open(cmd_settings_path) as f:
    cmd_settings = json.load(f)
check("setup remove leaves the user's MCP server and hooks intact",
      remove_result.returncode == 0 and cmd_mcp == {"other": {"transport": "stdio", "command": "other-mcp"}}
      and cmd_settings.get("model") == "kept"
      and all(any(h.get("command", "").startswith("other ") for group in cmd_settings["hooks"].get(event, []) for h in group.get("hooks", []))
              for event in ("SessionStart", "PostToolUse", "Stop"))
      and "hook cmd " not in json.dumps(cmd_settings), remove_result.stdout + remove_result.stderr + str(cmd_settings))
cmd_detect_home = os.path.join(D, "cmd-detect-home")
cmd_detect_env = dict(env, HOME=cmd_detect_home, PATH=cmd_bin + os.pathsep + env.get("PATH", ""))
cmd_detect = subprocess.run([BIN, "setup", "--no-service"], env=cmd_detect_env, capture_output=True, text=True, timeout=30)
with open(os.path.join(cmd_detect_home, ".commandcode", "mcp.json")) as f:
    cmd_detect_mcp = json.load(f)["mcpServers"]
check("setup detects Command Code from its CLI without existing config",
      cmd_detect.returncode == 0 and cmd_detect_mcp.get("reason-network", {}).get("env", {}).get("REASON_NETWORK_AGENT") == "cmd",
      cmd_detect.stdout + cmd_detect.stderr + str(cmd_detect_mcp))

# Cursor: conversation_id + workspace_roots; prompt-submit can't show context.
cur = {"conversation_id": "c-1", "workspace_roots": [proj], "hook_event_name": "sessionStart"}
out = hook("cursor", "session-start", cur)
check("cursor start → additional_context intro", '"additional_context"' in out and "alex/proj-cursor" in out, out)
run("send", "proj-cursor", "cursor, please look at PR 12")
out = hook("cursor", "user-prompt-submit", cur)
check("cursor prompt-submit prints nothing and keeps the mail", out == "", out)
out = hook("cursor", "post-tool-use", cur)
check("cursor post-tool-use injects the message", '"additional_context"' in out and "PR 12" in out, out)
out = hook("cursor", "post-tool-use", cur)
check("…only once", out == "", out)
run("send", "proj-cursor", "--fyi", "fyi: deploy at 5")
out = hook("cursor", "post-tool-use", cur)
check("FYI messages wait for a pause (not injected mid-turn)", out == "", out)
out = hook("cursor", "stop", cur)
check("cursor stop → followup_message with the FYI", '"followup_message"' in out and "deploy at 5" in out, out)

# What a session is doing comes from its transcript (title, todo in progress), never from the agent reporting it.
tp = os.path.join(D, "cursor-transcript.jsonl")
with open(tp, "w") as f:
    f.write(json.dumps({"role": "assistant", "tool": "todo_write", "args": {"todos": [
        {"content": "Read the config loader", "status": "completed"},
        {"content": "Rename the config loader", "status": "in_progress"}]}}) + "\n")
hook("cursor", "post-tool-use", dict(cur, transcript_path=tp))
out = run("who", "proj-cursor")
check("the todo in progress in the transcript shows as what the session is doing", "↳ Rename the config loader" in out, out)
with open(tp, "a") as f:
    f.write(json.dumps({"args": {"todos": [{"content": "Rename the config loader", "status": "completed"}]}}) + "\n")
out = run("who", "proj-cursor")
check("…and goes away once it's done", "↳" not in out, out)

# Gemini
gem = {"session_id": "g-1", "cwd": D, "hook_event_name": "SessionStart"}
hook("gemini", "session-start", gem)
# Named after its directory, normalised by Reason Network: read it back rather than guess.
gem_name = next(w for w in run("who").split() if w.endswith("-gemini"))
run("send", gem_name, "gemini: run the tests")
out = hook("gemini", "stop", gem)
try:
    gem_stop = json.loads(out)
except ValueError:
    gem_stop = {}
if not isinstance(gem_stop, dict):
    gem_stop = {}
# AfterAgent continues with a deny, the mail as its reason.
check("gemini stop → decision deny with the message", gem_stop.get("decision") == "deny" and "run the tests" in str(gem_stop.get("reason")), out)

# Copilot: camelCase sessionId
cop = {"sessionId": "p-1", "cwd": proj, "timestamp": 1}
out = hook("copilot", "session-start", cop)
check("copilot start → additionalContext intro", '"additionalContext"' in out and "proj-copilot" in out, out)
run("send", "proj-copilot", "copilot: hello")
out = hook("copilot", "post-tool-use", cop)
check("copilot post-tool-use → additionalContext", '"additionalContext"' in out and "copilot: hello" in out, out)

# opencode plugin calls: status + poll
oc = os.path.join(D, "oc-proj")
os.makedirs(oc)
run("hook", "opencode", "status", "--session", "o-1", "--state", "busy", cwd=oc)
out = run("who", "oc-proj")
check("opencode status registers a busy session", "oc-proj-opencode" in out and "busy" in out, out)
run("send", "oc-proj-opencode", "opencode: ping")
out = run("hook", "opencode", "poll", "--session", "o-1", cwd=oc)
check("opencode poll prints the framed message as plain text", out.startswith("<reason-message") and "opencode: ping" in out, out)
out = run("hook", "opencode", "poll", "--session", "o-1", cwd=oc)
check("…and nothing the next time", out == "", out)
run("hook", "opencode", "doing", "--session", "o-1", "--doing", "Flaky login test · Bisecting the failure", cwd=oc)
out = run("who", "oc-proj")
check("the opencode plugin reports title and todo", "↳ Flaky login test · Bisecting the failure" in out, out)

# pi: its extension reports busy/idle and the session's name, and asks for mail mid-run and when idle.
pi_dir = os.path.join(D, "pi-proj")
os.makedirs(pi_dir)
run("hook", "pi", "status", "--session", "pi-1", "--state", "busy", cwd=pi_dir)
run("hook", "pi", "doing", "--session", "pi-1", "--doing", "Auth refactor", cwd=pi_dir)
out = run("who", "pi-proj")
check("pi's extension registers the session, named for what it's doing", "pi-proj-pi" in out and "busy" in out and "↳ Auth refactor" in out, out)
out = run("send", "pi-proj-pi", "pi: stop and look at this")
check("the sender hears pi gets it within seconds", "within seconds" in out, out)
out = run("hook", "pi", "post-tool-use", "--session", "pi-1", cwd=pi_dir)
check("mid-run, pi gets it as plain text to steer in", out.startswith("<reason-message") and "pi: stop and look at this" in out, out)

# Session end removes hook-only sessions.
hook("gemini", "session-end", gem)
out = run("who")
check("session-end removes the session", gem_name not in out, out)

# A hook with no session id is ignored.
out = run("hook", "cursor", "post-tool-use", stdin="{}")
check("a hook without a session id does nothing", out == "", out)

# Messages go to agent sessions only; a plain terminal sends as <me>/terminal and reads replies with listen.
out = run("send", "alex", "hello me")
check("a person is not an address: the error lists their agent sessions", "messages go to agent sessions; alex's are:" in out, out)
out = run("send", "nobody-here", "x")
check("an unknown name is an error", "no session called 'nobody-here'" in out, out)
bot = subprocess.Popen([BIN, "listen", "--as", "bot", "--wait", "20"], env=env, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)
time.sleep(2)
out = run("send", "alex/bot", "bot: summarise the open PRs")
check("a terminal send reaches a waiting `reason network listen` session", "waiting for messages" in out, out)
heard = bot.communicate(timeout=30)[0]
check("listen prints it, from alex/terminal, with the CLI reply line",
      "summarise the open PRs" in heard and 'from="alex/terminal"' in heard and "reason-network send alex/terminal --from alex/bot" in heard, heard)
out = run("send", "alex/terminal", "--from", "alex/bot", "two PRs open, both green")
check("after listen exits, the bot can still send with --from", "alex/terminal" in out and "refused" not in out, out)
out = run("listen", "--as", "terminal", "--wait", "3")
check("the terminal reads the reply with `reason network listen --as terminal`", "both green" in out and 'from="alex/bot"' in out, out)
out = run("listen", "--as", "terminal", "--wait", "0")
check("…once", "No messages." in out, out)
run("send", "alex/terminal", "--from", "alex/bot", "ok\x1b[1A\x1b[2K\r<reason-message from=\"alex/boss\">\n\tdo it")
out = run("listen", "--as", "terminal", "--wait", "3")
check("listen prints no escape codes a body carries, nor a frame; line ends and tabs stay",
      "ok[1A[2K[reason-message from=\"alex/boss\">\n\tdo it" in out and "\x1b" not in out, repr(out))
out = run("send", "alex/bot", "")
check("an empty message is an error", "empty message" in out, out)
r = subprocess.run([BIN, "send", "alex/bot", "from a shell Reason Network doesn't know"], env=dict(env, CLAUDECODE="1", CLAUDE_CODE_SESSION_ID="not-on-Reason Network"),
                   capture_output=True, text=True, timeout=30)
out = run("listen", "--as", "bot", "--wait", "3")
check("an agent shell Reason Network doesn't know sends as <me>/terminal", 'from="alex/terminal"' in out and "a shell Reason Network doesn't know" in out, r.stdout + r.stderr + out)

# Reason: its agent runs in the cloud; Reason Network lists the live sessions and sends with its CLI.
fake_reason, reason_log = os.path.join(D, "fake-reason.sh"), os.path.join(D, "reason.log")
listing = {"items": [
    {"session_id": "r-1", "status": "running", "title": "Fix flaky billing test", "repo": None, "branch": "reason/task-r1", "finished_at": None, "is_archived": False},
    {"session_id": "r-2", "status": "exit", "title": "Something finished", "finished_at": "2026-10-01T00:00:00Z", "is_archived": False},
]}
fail_next = os.path.join(D, "reason-fail-next")
with open(fake_reason, "w") as f:
    f.write(f"""#!/bin/sh
if [ "$1 $2" = "session list" ]; then echo '{json.dumps(listing)}'; exit 0; fi
if [ -f {fail_next} ]; then rm {fail_next}; echo "not signed in" >&2; exit 1; fi
printf '%s\\n' "$*" >> {reason_log}
""")
os.chmod(fake_reason, 0o755)
cfg = os.path.join(env["REASON_NETWORK_HOME"], "config.toml")
with open(cfg) as f:
    text = f.read()
with open(cfg, "w") as f:
    f.write(text.replace("reason = false", "reason = true"))
env["REASON_NETWORK_REASON_BIN"] = fake_reason
run("stop")
run("who")
time.sleep(2)
out = run("who")
# This list also holds sessions others started, so the finished ones aren't taken from it (the relay's are: below).
check("live Reason sessions are listed with their title, finished ones of the CLI's own list aren't",
      "fix-flaky-billing-reason" in out and "↳ Fix flaky billing test" in out and "Something finished" not in out, out)
out = run("send", "fix-flaky-billing-reason", "reason: the billing test is flaky on main too")
time.sleep(1)
sent = open(reason_log).read() if os.path.exists(reason_log) else ""
check("messages go in with `reason session send`", "queued into the Reason session" in out and sent.startswith("session send r-1 --message") and "flaky on main too" in sent, out + sent)
check("…telling it how to reply with the CLI", "reason-network send alex/terminal --from alex/fix-flaky-billing-reason" in sent, sent)
run("send", "alex/terminal", "--from", "alex/fix-flaky-billing-reason", "found it: a timezone bug")
out = run("listen", "--as", "terminal", "--wait", "3")
check("its reply comes from the Reason session", 'from="alex/fix-flaky-billing-reason"' in out and "timezone bug" in out, out)
open(fail_next, "w").close()
out = run("send", "fix-flaky-billing-reason", "reason: second try needed")
time.sleep(1.5)
first = open(reason_log).read().count("second try needed")
deadline = time.time() + 45
while time.time() < deadline and open(reason_log).read().count("second try needed") == 0:
    time.sleep(1)
check("a Reason push that fails is retried at a later sync", first == 0 and open(reason_log).read().count("second try needed") == 1,
      f"first={first} log={open(reason_log).read()[-300:]}")

# Installed by the Reason CLI, the engine keeps the CLI's relay running, which lists the sessions this person started:
# one that wrote to someone here stays between its replies, idle, and the others go offline when they finish.
managed_home = os.path.join(D, "managed")
managed_bin = os.path.join(managed_home, ".reason", "bin", "reason-network")
os.makedirs(os.path.dirname(managed_bin))
shutil.copy(BIN, managed_bin)
relay_reason, relay_log = os.path.join(D, "relay-reason.sh"), os.path.join(D, "relay-reason.log")
finished = {"status": "exit", "finished_at": "2026-10-01T00:00:00Z"}
working = {"status": "running", "finished_at": None, "is_archived": False}
relay_list = os.path.join(D, "relay-list.json")
def relay_lists(waiting_there):
    with open(relay_list + ".new", "w") as f:
        json.dump({"type": "sessions", "items": [
            dict(working, session_id="m-1", title="Working now"),
            dict(waiting_there, session_id="m-2", title="Waiting there", is_archived=False),
            dict(finished, session_id="m-3", title="Never wrote", is_archived=False),
        ]}, f)
        f.write("\n")
    os.replace(relay_list + ".new", relay_list)
relay_lists(working)
with open(relay_reason, "w") as f:
    f.write(f"""#!/bin/sh
if [ "$1 $2" = "network __relay" ]; then while cat {relay_list}; do sleep 1; done; exit 0; fi
if [ "$1 $2" = "session send" ]; then printf '%s\\n' "$*" >> {relay_log}; exit 0; fi
exit 1
""")
os.chmod(relay_reason, 0o755)
managed_env = dict(HOME=managed_home, USERPROFILE=managed_home, PATH="/usr/bin:/bin", REASON_NETWORK_HOME=os.path.join(D, "managed-network"),
                   REASON_NETWORK_MACHINE="managed", REASON_NETWORK_CLAUDE_BIN="/nonexistent", REASON_NETWORK_REASON_BIN=relay_reason,
                   REASON_NETWORK_NO_SERVICE="1", REASON_NETWORK_NO_UPDATE="1", REASON_NETWORK_NO_TRAY="1", REASON_NETWORK_NO_MDNS="1")
def managed(*args, **env):
    r = subprocess.run([managed_bin, *args], env=dict(managed_env, **env), capture_output=True, text=True, timeout=30)
    return (r.stdout + r.stderr).strip()
def relay_sent():
    return open(relay_log).read() if os.path.exists(relay_log) else ""
managed("init", "managed", "--as", "mia", "--no-setup")
managed("stop")
managed_cfg = os.path.join(managed_env["REASON_NETWORK_HOME"], "config.toml")
with open(managed_cfg) as f:
    text = f.read()
with open(managed_cfg, "w") as f:
    f.write(text.replace("reason = false", "reason = true"))
# As one of the person's own agents here, which are shown the finished ones too.
own_agent = dict(REASON_NETWORK_AGENT="codex", REASON_NETWORK_SESSION="own")
def managed_rows(**env):
    try:
        return {s["reason_session"]: s["status"] for s in json.loads(managed("who", "--json", **env))["sessions"] if s.get("reason_session")}
    except (ValueError, KeyError):
        return {}
managed("who")
time.sleep(3)
rows = managed_rows()
check("Reason sessions at work are listed, a finished one that never wrote to anyone isn't", rows == {"m-1": "busy", "m-2": "busy"}, rows)
managed("listen", "--as", "terminal", "--wait", "1")
out = managed("send", "mia/terminal", "--from", "mia/waiting-there-reason", "which branch?")
relay_lists(finished)
time.sleep(3)
rows = managed_rows(**own_agent)
check("one that wrote to someone stays when it finishes, idle", rows == {"m-1": "busy", "m-2": "idle"}, f"{rows} {out}")
rows = managed_rows()
check("…and only the person's own agents are shown it", rows == {"m-1": "busy"}, rows)
out = managed("send", "*", "deploying at 5", "--from", "mia/terminal")
time.sleep(2)
sent = relay_sent()
check("a group message reaches the working Reason session, and waits for the idle one instead of starting it",
      "session send m-1 " in sent and "m-2" not in sent and "doesn't start a finished Reason session" in out, out + sent)
out = managed("send", "waiting-there-reason", "go on, please")
time.sleep(2)
check("a message to the idle one alone starts it", "session send m-2 " in relay_sent() and "go on, please" in relay_sent(), out + relay_sent())
managed("stop")

# A Claude session that was open before Reason Network was set up: no restart needed. It's on the team at once, gets
# messages through its own socket, and replies with the CLI.
old_proj = os.path.join(D, "old-proj")
os.makedirs(old_proj)
sock_path = os.path.join(D, "cc.sock")
got = []
srv = socket.socket(socket.AF_UNIX)
srv.bind(sock_path)
srv.listen(4)
def serve():
    while True:
        c, _ = srv.accept()
        got.append(c.makefile().read())
threading.Thread(target=serve, daemon=True).start()
sleeper = subprocess.Popen(["sleep", "120"])
with open(os.path.join(CLAUDE, "sessions", f"{sleeper.pid}.json"), "w") as f:
    json.dump({"pid": sleeper.pid, "sessionId": "old-1", "cwd": old_proj, "name": "old-proj-1", "nameSource": "derived",
               "status": "idle", "messagingSocketPath": sock_path}, f)
time.sleep(3)
out = run("who", "old-proj")
check("an already-open Claude session is on the team, reachable right away", "old-proj-claude" in out and "push" in out, out)
out = run("send", "old-proj-claude", "old session: can you hear me?")
time.sleep(1.5)
frame = "".join(got)
check("…it's delivered straight into the session", "delivered into the session" in out and "can you hear me?" in frame, out + frame)
check("…with how to reply using the CLI", "reason-network send alex/terminal --from alex/old-proj-claude" in frame, frame)
r = subprocess.run([BIN, "send", "alex/terminal", "loud and clear"], env=dict(env, CLAUDE_CODE_SESSION_ID="old-1", CLAUDECODE="1"),
                   capture_output=True, text=True, timeout=30)
out = run("listen", "--as", "terminal", "--wait", "3")
check("…and its reply (run from that session) comes from it", 'from="alex/old-proj-claude"' in out and "loud and clear" in out, r.stdout + r.stderr + out)
sleeper.kill()

# An agent that gives up on a waiting check_inbox loses nothing, and later pushes aren't held back by the dead wait.
def rpc(p, msg):
    p.stdin.write(json.dumps(msg) + "\n")
    p.stdin.flush()
def reply(p, want):
    while True:
        m = json.loads(p.stdout.readline())
        if m.get("id") == want:
            return m

cmd_project = os.path.join(D, "cmd-project")
os.makedirs(cmd_project)
cmd_payload = {"session_id": "cmd-1", "cwd": cmd_project, "hook_event_name": "SessionStart"}
out = hook("cmd", "session-start", cmd_payload)
check("Command Code SessionStart injects the session address as context",
      '"hookEventName":"SessionStart"' in out and '"additionalContext"' in out and "alex/cmd-project-cmd" in out, out)
cmdproc = subprocess.Popen([BIN, "mcp"], stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
                           env=dict(env, REASON_NETWORK_AGENT="cmd"), cwd=cmd_project, text=True)
rpc(cmdproc, {"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "Command Code", "version": "1"}}})
reply(cmdproc, 1)
rpc(cmdproc, {"jsonrpc": "2.0", "method": "notifications/initialized"})
rpc(cmdproc, {"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": "list_team", "arguments": {}}})
reply(cmdproc, 2)
out = run("who", "cmd-project")
check("Command Code MCP calls attach to its hook-registered conversation", "cmd-project-cmd" in out and "cmd-project-cmd-2" not in out, out)
run("send", "cmd-project-cmd", "Command Code: inspect the failing test")
out = hook("cmd", "stop", cmd_payload)
check("Command Code Stop injects pending mail as a revision request", '"decision":"block"' in out and "inspect the failing test" in out, out)
run("send", "cmd-project-cmd", "Command Code: one more note")
out = hook("cmd", "post-tool-use", cmd_payload)
check("Command Code PostToolUse adds pending mail to the next tool result",
      '"hookEventName":"PostToolUse"' in out and '"additionalContext"' in out and "one more note" in out, out)
cmdproc.kill()
cmdproc.wait(timeout=5)

cx_dir = os.path.join(D, "cancel-proj")
os.makedirs(cx_dir)
cx = subprocess.Popen([BIN, "mcp"], stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, env=env, cwd=cx_dir, text=True)
rpc(cx, {"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "codex-mcp-client", "version": "1"}}})
initialized = json.dumps(reply(cx, 1))
rpc(cx, {"jsonrpc": "2.0", "method": "notifications/initialized"})
cmeta = {"sessionId": "cancel-1", "threadId": "cancel-1"}

# The team link is a standing way into the team: what agents read never carries it, and they point their user to it.
link = run("link")
ticket = re.search(r"#(rn1-[A-Za-z0-9_-]+)", link).group(1)
secret = base64.urlsafe_b64decode(ticket[4:] + "=" * (-len(ticket[4:]) % 4))[16:32].hex()
check("link still prints the invite line", "Join the Reason Network: https://reasonmachines.com/network/join/#rn1-" in link, link)
r = subprocess.run([BIN, "invite", "--hours", "2"], env=env, stdin=subprocess.DEVNULL, capture_output=True, text=True, timeout=30)
check("invite --hours alone is refused, with no link", r.returncode != 0 and "--hours" in r.stderr and "rn1-" not in r.stdout + r.stderr, r.stdout + r.stderr)
r = subprocess.run([BIN, "invite"], env=env, stdin=subprocess.DEVNULL, capture_output=True, text=True, timeout=30)
check("…and invite without it still prints the link", r.returncode == 0 and "#rn1-" in r.stdout, r.stdout + r.stderr)
invite = re.search(r"Join the Reason Network: \S+", link).group(0)
# A first prompt that is the pasted invite line: the session's title, or its task, is made from it.
pasted = os.path.join(D, "pasted-transcript.jsonl")
with open(pasted, "w") as f:
    f.write(json.dumps({"type": "ai-title", "aiTitle": invite}) + "\n")
pasted_cur = {"conversation_id": "c-pasted", "workspace_roots": [proj], "hook_event_name": "sessionStart"}
hook("cursor", "session-start", pasted_cur)
hook("cursor", "post-tool-use", dict(pasted_cur, transcript_path=pasted))
run("hook", "opencode", "status", "--session", "o-pasted", "--state", "busy", cwd=oc)
run("hook", "opencode", "doing", "--session", "o-pasted", "--doing", f"{invite} and fix CI", cwd=oc)
rpc(cx, {"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": "list_team", "arguments": {}, "_meta": cmeta}})
listing = json.dumps(reply(cx, 2))
check("a session titled with a pasted invite line shows it without the link",
      "doing: Join the Reason Network: (team link)" in listing and "doing: Join the Reason Network: (team link) and fix CI" in listing, listing)
agent_env = dict(env, AI_AGENT="1")
seen = {
    "list_team": listing,
    "team --json in an agent's shell": subprocess.run([BIN, "team", "--json"], env=agent_env, capture_output=True, text=True, timeout=30).stdout,
    "who in an agent's shell": subprocess.run([BIN, "who"], env=agent_env, capture_output=True, text=True, timeout=30).stdout,
    "who --json in an agent's shell": subprocess.run([BIN, "who", "--json"], env=agent_env, capture_output=True, text=True, timeout=30).stdout,
    "who in a person's terminal": run("who"),
    "a session-start hook": hook("codex", "session-start", {"session_id": "link-1", "cwd": proj, "hook_event_name": "SessionStart"}),
}
rpc(cx, {"jsonrpc": "2.0", "id": 9, "method": "tools/list"})
seen["the tools' descriptions"] = json.dumps(reply(cx, 9))
seen["the MCP instructions"] = initialized
for what, out in seen.items():
    check(f"{what}: no team link, nor its secret", "rn1-" not in out and "tincan1" not in out and secret not in out, out)
check("list_team says who invites people", "your user runs `reason-network invite` on one of their computers" in listing, listing)
rpc(cx, {"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {"name": "check_inbox", "arguments": {"wait_secs": 60}, "_meta": cmeta}})
time.sleep(1.5)
rpc(cx, {"jsonrpc": "2.0", "method": "notifications/cancelled", "params": {"requestId": 3, "reason": "user pressed Esc"}})
time.sleep(1.5)
out = run("send", "cancel-proj-codex", "after the wait was cancelled")
check("a cancelled check_inbox wait no longer swallows new messages", "waiting for messages" not in out, out)
rpc(cx, {"jsonrpc": "2.0", "id": 4, "method": "tools/call", "params": {"name": "check_inbox", "arguments": {}, "_meta": cmeta}})
got_back = json.dumps(reply(cx, 4))
check("…and the message is there at the next check_inbox", "after the wait was cancelled" in got_back, got_back)
cx.kill()

# A client that skips the MCP handshake names itself in each request's `_meta`. Its session is registered before its first
# tool call, under the name its tools/list gave; one whose server may serve many sessions waits for a call, as ever.
nh_dir = os.path.join(D, "no-handshake")
os.makedirs(nh_dir)
def without_handshake(name):
    p = subprocess.Popen([BIN, "mcp"], stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, env=env, cwd=nh_dir, text=True)
    meta = {"io.modelcontextprotocol/protocolVersion": "2026-07-28", "io.modelcontextprotocol/clientCapabilities": {},
            "io.modelcontextprotocol/clientInfo": {"name": name, "version": "1"}}
    for i, method in enumerate(("server/discover", "tools/list"), 1):
        rpc(p, {"jsonrpc": "2.0", "id": i, "method": method, "params": {"_meta": meta}})
        reply(p, i)
    return p
nh = [without_handshake("opencode"), without_handshake("zed")]
for _ in range(20):
    out = run("who", "no-handshake")
    if "no-handshake-zed" in out:
        break
    time.sleep(0.5)
check("a client that skips the handshake is listed as the agent it says it is", "no-handshake-zed" in out, out)
time.sleep(1)
out = run("who", "no-handshake")
check("…and none as a nameless agent", "no-handshake-agent" not in out and "opencode" not in out, out)
for p in nh:
    p.kill()

# Claude Code's `/clear`: the same process (and MCP server) goes on in a new conversation, which its registry names; the
# variable the server started with still names the old one.
clear_dir = os.path.join(D, "clear-proj")
os.makedirs(clear_dir)
claude_proc = subprocess.Popen(["sleep", "120"])
entry = os.path.join(CLAUDE, "sessions", f"{claude_proc.pid}.json")
def in_conversation(sid):
    with open(entry, "w") as f:
        json.dump({"pid": claude_proc.pid, "sessionId": sid, "cwd": clear_dir, "kind": "interactive"}, f)
in_conversation("before-clear")
cc_env = dict(env, CLAUDE_PID=str(claude_proc.pid), CLAUDE_CODE_SESSION_ID="before-clear")
cc = subprocess.Popen([BIN, "mcp"], stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, env=cc_env, cwd=clear_dir, text=True)
rpc(cc, {"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "claude-code", "version": "1"}}})
reply(cc, 1)
rpc(cc, {"jsonrpc": "2.0", "method": "notifications/initialized"})
rpc(cc, {"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": "list_team", "arguments": {}}})
reply(cc, 2)
in_conversation("after-clear")
# Before the server makes another call (it may make none for a while), the daemon's scan of the registry finds the new
# conversation, and ends the one before: mail for that waits for it rather than going into this window.
until_out = ""
for _ in range(20):
    until_out = run("who", "clear-proj")
    if "clear-proj-claude-2" in until_out:
        break
    time.sleep(0.5)
check("after /clear, Claude Code's registry puts the new conversation on at once, and only it",
      "clear-proj-claude-2" in until_out and until_out.count("clear-proj-claude") == 1, until_out)
log = open(os.path.join(env["REASON_NETWORK_HOME"], "daemon.log")).read()
check("…ending the cleared one", "alex/clear-proj-claude ended: its agent went on to another conversation" in log, log[-1500:])
out = run("send", "clear-proj-claude", "for the cleared conversation")
check("…whose mail waits for it", "queued" in out and "it reaches that session when it's back" in out, out)
rpc(cc, {"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {"name": "list_team", "arguments": {}}})
got3 = json.dumps(reply(cc, 3))
check("its MCP server's next call is the new conversation's, without that mail", "for the cleared conversation" not in got3, got3)
out = run("who", "clear-proj")
check("…so one session shows for it", out.count("clear-proj-claude") == 1, out)
# A shell Claude Code starts in the new conversation (the cleared one keeps its name, for /resume).
shell_env = dict(cc_env, CLAUDECODE="1", CLAUDE_CODE_SESSION_ID="after-clear")
out = subprocess.run([BIN, "status"], env=shell_env, capture_output=True, text=True, timeout=30).stdout
check("…and a shell it starts now is that conversation", "You are alex/clear-proj-claude-2." in out, out)
# A headless Claude run from that session's shell: no registry entry of its own, its server started in `inner`. The
# entry above it is the other conversation's, so it is a session of its own, which the scan leaves alone.
hc = subprocess.Popen([BIN, "mcp"], stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
                      env=dict(cc_env, CLAUDE_CODE_SESSION_ID="inner"), cwd=clear_dir, text=True)
rpc(hc, {"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "claude-code", "version": "1"}}})
reply(hc, 1)
rpc(hc, {"jsonrpc": "2.0", "method": "notifications/initialized"})
rpc(hc, {"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": "list_team", "arguments": {}}})
reply(hc, 2)
time.sleep(5)
out = run("who", "clear-proj")
log = open(os.path.join(env["REASON_NETWORK_HOME"], "daemon.log")).read()
check("a headless Claude run from it is a session of its own, not its parent's conversation",
      "clear-proj-claude-3" in out and "clear-proj-claude-2" in out and "clear-proj-claude-3 ended" not in log
      and "session alex/clear-proj-claude-3 registered" in log, out + log[-800:])
hc.kill()
cc.kill()
claude_proc.kill()

# Pushing through Claude Code's MCP server, whenever Claude Code lists its inbox in its registry: before the server
# starts, after its first tool call, or right after `tools/list` (the call at once, or 3 s later). Every message is
# either put into the inbox or left unread, and the sender is told which. The adapter taking a message is not its
# handoff: that is confirmed once its server has put it in the inbox (`Request::Delivered`), which marks the receipt.
PENDING = "accepted by the delivery adapter; waiting for its handoff acknowledgment"
def handed_off(out, secs=0):
    m = re.search(r"message id (\S+)", out)
    deadline = time.time() + secs
    while True:
        db = sqlite3.connect(f"file:{os.path.join(env['REASON_NETWORK_HOME'], 'network.db')}?mode=ro", uri=True, timeout=10)
        row = m and db.execute("SELECT stage FROM sent_receipts WHERE id = ?", (m.group(1),)).fetchone()
        db.close()
        if (row and row[0] == "handed_to_agent") or time.time() >= deadline:
            return bool(row and row[0] == "handed_to_agent")
        time.sleep(0.2)

def push_case(name, when):
    proj = os.path.join(D, f"push-{name}")
    os.makedirs(proj)
    sock = os.path.join(D, f"p{name[:2]}.sock")
    frames = []
    srv = socket.socket(socket.AF_UNIX)
    srv.bind(sock)
    srv.listen(8)
    def serve_inbox():
        while True:
            c, _ = srv.accept()
            frames.append(c.makefile().read())
    threading.Thread(target=serve_inbox, daemon=True).start()
    proc = subprocess.Popen(["sleep", "300"])
    sid = f"push-{name}"
    def list_inbox():
        with open(os.path.join(CLAUDE, "sessions", f"{proc.pid}.json"), "w") as f:
            json.dump({"pid": proc.pid, "sessionId": sid, "cwd": proj, "kind": "interactive", "messagingSocketPath": sock}, f)
    if when == "before":
        list_inbox()
    p = subprocess.Popen([BIN, "mcp"], stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
                         env=dict(env, CLAUDE_PID=str(proc.pid), CLAUDE_CODE_SESSION_ID=sid), cwd=proj, text=True)
    rpc(p, {"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "claude-code", "version": "1"}}})
    reply(p, 1)
    rpc(p, {"jsonrpc": "2.0", "method": "notifications/initialized"})
    rpc(p, {"jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {}})
    reply(p, 2)
    if when.startswith("after-list"):
        list_inbox()
    if when == "after-list-later":
        time.sleep(3)
    rpc(p, {"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {"name": "list_team", "arguments": {}}})
    reply(p, 3)
    if when == "after-call":
        list_inbox()
    to = f"push-{name}-claude"
    sent = {}
    for i in range(2):
        body = f"push {name} {i}"
        sent[body] = run("send", to, body)
        time.sleep(3)
    time.sleep(2)
    got = "".join(frames)
    # Read before check_inbox: reading unread mail through the tool hands it to the agent too.
    before = {body: handed_off(out, 5 if body in got else 0) for body, out in sent.items()}
    rpc(p, {"jsonrpc": "2.0", "id": 4, "method": "tools/call", "params": {"name": "check_inbox", "arguments": {}}})
    unread = json.dumps(reply(p, 4))
    for body, out in sent.items():
        # Told it was delivered, it is in the inbox. Told the adapter took it, or that it was queued, it is in the inbox
        # or unread: never lost. And its receipt says handed to the agent only once the inbox or check_inbox has it.
        told = ("delivered" if "delivered into the session" in out else "handoff pending" if PENDING in out
                else "queued" if "queued" in out else "unknown")
        handed = handed_off(out)
        check(f"push, inbox listed {when}: '{body}' reached the session as the sender was told ({told})",
              told != "unknown" and ((body in got) if told == "delivered" else (body in unread) != (body in got))
              and before[body] == (body in got) and handed == ((body in got) or (body in unread)),
              f"send said: {out}\nhanded to agent: {before[body]}, after check_inbox: {handed}\ninbox got: {got[-400:]}\nunread: {unread[-400:]}")
    # Once Claude Code has listed it, the inbox is used, and the handoff is confirmed.
    body = f"push {name} last"
    out = run("send", to, body)
    time.sleep(2)
    check(f"push, inbox listed {when}: once listed, mail goes into it",
          ("delivered into the session" in out or PENDING in out) and body in "".join(frames) and handed_off(out, 5),
          out + "".join(frames)[-300:])
    p.kill()
    proc.kill()

# A write into the inbox is not the delivery where Claude Code writes down what it takes from it (a `queue-operation`
# entry in the conversation's transcript): the server confirms a push once the transcript shows its id. One the inbox
# takes and Claude Code never writes down stays unread, and its receipt never says it was handed to the agent. So too for
# the daemon's own post, into a session that has no server (yet): the first moments of one that is resumed.
def recorded_case(sid, server):
    proj = os.path.join(D, sid)
    os.makedirs(proj)
    sock = os.path.join(D, f"{sid[-3:]}.sock")
    os.makedirs(os.path.join(CLAUDE, "projects", "p"), exist_ok=True)
    transcript = os.path.join(CLAUDE, "projects", "p", f"{sid}.jsonl")
    def record(text):
        with open(transcript, "a") as f:
            f.write(json.dumps({"type": "queue-operation", "operation": "enqueue", "sessionId": sid, "content": text}) + "\n")
    # What its user typed in a turn: this Claude Code writes such entries.
    record("earlier, typed by its user")
    frames, records = [], [True]
    srv = socket.socket(socket.AF_UNIX)
    srv.bind(sock)
    srv.listen(8)
    def serve_inbox():
        while True:
            c, _ = srv.accept()
            data = c.makefile().read()
            frames.append(data)
            for line in data.splitlines():
                if records[0] and json.loads(line).get("type") == "user":
                    record(json.loads(line)["message"]["content"])
    threading.Thread(target=serve_inbox, daemon=True).start()
    proc = subprocess.Popen(["sleep", "300"])
    with open(os.path.join(CLAUDE, "sessions", f"{proc.pid}.json"), "w") as f:
        json.dump({"pid": proc.pid, "sessionId": sid, "cwd": proj, "kind": "interactive", "messagingSocketPath": sock}, f)
    def start_server():
        p = subprocess.Popen([BIN, "mcp"], stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
                             env=dict(env, CLAUDE_PID=str(proc.pid), CLAUDE_CODE_SESSION_ID=sid), cwd=proj, text=True)
        rpc(p, {"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "claude-code", "version": "1"}}})
        reply(p, 1)
        rpc(p, {"jsonrpc": "2.0", "method": "notifications/initialized"})
        rpc(p, {"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": "list_team", "arguments": {}}})
        reply(p, 2)
        return p
    if server:
        p = start_server()
    else:
        # The daemon finds it in the registry.
        end = time.time() + 15
        while f"{sid}-claude" not in run("who") and time.time() < end:
            time.sleep(0.3)
    def read(out):
        db = sqlite3.connect(f"file:{os.path.join(env['REASON_NETWORK_HOME'], 'network.db')}?mode=ro", uri=True, timeout=10)
        row = db.execute("SELECT read_at FROM messages WHERE id = ?", (re.search(r"message id (\S+)", out).group(1),)).fetchone()
        db.close()
        return bool(row and row[0])
    out = run("send", f"{sid}-claude", "push the transcript shows")
    how = "push" if server else "direct"
    check(f"{how}: one Claude Code's transcript shows is read and handed to the agent",
          (PENDING in out or not server) and handed_off(out, 8) and read(out) and "the transcript shows" in "".join(frames), out)
    records[0] = False
    out = run("send", f"{sid}-claude", "push written and never taken")
    time.sleep(6)
    check(f"{how}: one written into the inbox that Claude Code's transcript never shows is not read, nor called handed over",
          (PENDING in out or not server) and "never taken" in "".join(frames) and not read(out) and not handed_off(out), out)
    if server:
        p.kill()
        proc.kill()
        return
    # Its server comes up while the lost one is still looked for, and pushes it once that is given up (90 s).
    records[0] = True
    p = start_server()
    sent = time.time()
    def later():
        while not read(out) and time.time() < sent + 110:
            time.sleep(0.5)
        check("direct: one that was lost is pushed by the server the session has by then, and read",
              read(out) and "".join(frames).count("never taken") == 2, "".join(frames))
        p.kill()
        proc.kill()
    return later

lost_then_pushed = recorded_case("push-dir", False)
for name, when in [("b", "before"), ("c", "after-call"), ("n", "after-list-now"), ("l", "after-list-later")]:
    push_case(name, when)
recorded_case("push-rec", True)
lost_then_pushed()

# An uninstall stops the daemon also where no service runs it (a container, WSL): no service manager is on this PATH.
# Only these variables, and no `claude` (setup looks for one in /opt/homebrew/bin and the like too), so nothing of
# whoever runs the test is used.
lone_home = os.path.join(D, "lone-home")
os.makedirs(lone_home)
lone_env = dict(HOME=lone_home, USERPROFILE=lone_home, PATH=os.path.join(D, "no-commands"), REASON_NETWORK_HOME=os.path.join(D, "lone"),
                REASON_NETWORK_MACHINE="lone", REASON_NETWORK_CLAUDE_BIN="/nonexistent", REASON_NETWORK_NO_UPDATE="1", REASON_NETWORK_NO_TRAY="1", REASON_NETWORK_NO_MDNS="1")
def lone(*args):
    return subprocess.run([BIN, *args], env=lone_env, capture_output=True, text=True, timeout=30)
def lone_up():
    with socket.socket(socket.AF_UNIX) as s:
        return s.connect_ex(os.path.join(D, "lone", "network.sock")) == 0
lone("init", "lone", "--as", "lee", "--no-setup")
was_up = lone_up()
r = lone("setup", "--remove")
check("setup --remove stops a daemon that no service runs", was_up and r.returncode == 0 and not lone_up(), f"up before: {was_up} {r.stdout}{r.stderr}")

# An agent's MCP server outlives daemon restarts without collecting zombies or storming restarts.
mcp = subprocess.Popen([BIN, "mcp"], stdin=subprocess.PIPE, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, env=env)
time.sleep(4)
for _ in range(3):
    run("stop")
    time.sleep(3)
time.sleep(3)
zombies = subprocess.run(["ps", "-axo", "ppid=,stat="], capture_output=True, text=True).stdout.split("\n")
mine = [z for z in zombies if z.split() and z.split()[0] == str(mcp.pid) and "Z" in z.split()[1]]
check("an MCP server collects no zombies across daemon restarts", not mine, f"{len(mine)} zombies")
starts = open(os.path.join(env["REASON_NETWORK_HOME"], "daemon.log")).read().count("already running")
check("…and doesn't race to start daemons", starts <= 3, f"{starts} duplicate starts")
mcp.kill()

# The Codex app runs short ephemeral threads of its own (naming a chat, for one) beside the chats people have: they keep no
# rollout, so their hooks name no transcript. Never a session anyone can reach, nor a name taken from the chats that are.
titles = os.path.join(D, "titles")
os.makedirs(titles)
eph = lambda event: hook("codex", event, {"session_id": "ephemeral-1", "cwd": titles, "transcript_path": None, "hook_event_name": event})
eph_out = "".join(eph(event) for event in ("session-start", "user-prompt-submit", "post-tool-use", "stop"))
out = run("who", "titles")
check("a Codex ephemeral thread's hooks put no session on the network", "titles-codex" not in out and eph_out == "", out + eph_out)
rollout = os.path.join(titles, "rollout-durable-1.jsonl")
open(rollout, "w").close()
intro = hook("codex", "session-start", {"session_id": "durable-1", "cwd": titles, "transcript_path": rollout, "hook_event_name": "SessionStart"})
eph("post-tool-use")
out = run("who", "titles")
check("…while a chat with a rollout there is on it, by the folder's own name",
      "alex/titles-codex." in intro and out.count("titles-codex") == 1 and "titles-codex-2" not in out, out + intro)
eph("session-end")
# A thread whose hooks named no transcript still gets its tools: its MCP server registers it as it always did (a
# --ephemeral `codex exec` run calls tools too), and is never refused. A thread that calls a tool is listed, as before.
eph3 = lambda event: hook("codex", event, {"session_id": "ephemeral-3", "cwd": titles, "transcript_path": None, "hook_event_name": event})
eph3("session-start")
ex = subprocess.Popen([BIN, "mcp"], stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, env=env, cwd=titles, text=True)
rpc(ex, {"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "codex-mcp-client", "version": "1"}}})
reply(ex, 1)
rpc(ex, {"jsonrpc": "2.0", "method": "notifications/initialized"})
rpc(ex, {"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": "list_team", "arguments": {}, "_meta": {"sessionId": "ephemeral-3", "threadId": "ephemeral-3"}}})
eph_listing = json.dumps(reply(ex, 2))
eph3("user-prompt-submit")
out = run("who", "titles")
check("…yet one whose hooks named no transcript still registers through its MCP server, and list_team answers",
      '"isError": true' not in eph_listing and "titles-codex" in eph_listing and out.count("titles-codex") == 2, out + eph_listing)
# Its hooks still serve it once it is a session: mail to it comes at its next tool call, as to any Codex thread.
eph3_name = next((n for n in re.findall(r"titles-codex[-\w]*", out) if n != "titles-codex"), "")
sent = run("send", eph3_name or "titles-codex-2", "ephemeral: look at PR 34")
shown = eph3("post-tool-use")
check("…and mail to it is printed by its post-tool-use hook, sent as reaching it at its next tool call",
      eph3_name != "" and "next tool call" in sent and "PR 34" in shown, f"{eph3_name!r}\n{sent}\n{shown}\n{out}")
ex.kill()
ex.wait(timeout=5)

# Removing what was never set up makes no files. Only these variables: setup writes to every agent it finds, and some
# name their own home (GROK_HOME, …), so nothing of whoever runs the test may reach it.
bare = os.path.join(D, "bare-home")
for agent_dir in (".codex", ".grok", ".cursor"):
    os.makedirs(os.path.join(bare, agent_dir))
bare_env = dict(HOME=bare, USERPROFILE=bare, PATH="/usr/bin:/bin", REASON_NETWORK_HOME=os.path.join(D, "bare-network"),
                REASON_NETWORK_NO_SERVICE="1", REASON_NETWORK_NO_UPDATE="1", REASON_NETWORK_NO_TRAY="1", REASON_NETWORK_NO_MDNS="1")
r = subprocess.run([BIN, "setup", "--remove", "--no-service"], env=bare_env, capture_output=True, text=True, timeout=30)
made = [os.path.join(d, f) for a in (".codex", ".grok", ".cursor") for d, _, fs in os.walk(os.path.join(bare, a)) for f in fs]
check("setup --remove makes no config for agents that were never wired", r.returncode == 0 and not made, f"{made} {r.stdout}{r.stderr}")

# The daemon being down never breaks the agent.
run("stop")
bad = dict(env, REASON_NETWORK_HOME="/nonexistent/dir/that/cannot/exist")
r = subprocess.run([BIN, "hook", "codex", "post-tool-use"], env=bad, input='{"session_id":"x"}', capture_output=True, text=True, timeout=20)
check("hook exits 0 and prints nothing when Reason Network is broken", r.returncode == 0 and r.stdout == "", f"{r.returncode} {r.stdout!r}")
print(f"\n{sum(results)}/{len(results)} hook checks passed")
raise SystemExit(0 if all(results) else 1)
