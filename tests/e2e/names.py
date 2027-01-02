"""A session's name stays with its conversation across daemon restarts, here and on the person's other machine.

    cargo build && [REASON_NETWORK_OLD_BIN=<an older reason-network, e.g. 0.12.6>] \
        env -u CLAUDE_CODE_MESSAGING_SOCKET python3 tests/e2e/names.py

Needs internet for the other machines (iroh relays/discovery). With a build from before 0.12.7, it also checks terminals
with an older engine in the team.
"""
import json, os, re, socket, subprocess, sys, tempfile, time
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from proofs import ANSWERS_JOINS, TRUST, proof, serve_relay_lists

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
BIN = os.path.join(ROOT, "target", "debug", "reason-network")
D = tempfile.mkdtemp(prefix="reason-network-names-")
MACHINE = {"one": "laptop", "two": "desk", "three": "pad", "olga": "oldbox"}
OLD = os.environ.get("REASON_NETWORK_OLD_BIN")
if OLD and [int(n) for n in re.findall(r"\d+", subprocess.check_output([OLD, "--version"], text=True))] >= [0, 12, 7]:
    OLD = None  # It can tell one person's terminals apart, so there is nothing to check with it.
FAKE_BIN = os.path.join(D, "bin")
UNEXPECTED = os.path.join(D, "unexpected.log")
RELAYS_URL = serve_relay_lists({"all": ["sfo1", "iad1", "fra1", "sin1"]}) + "/all.json"
PROJ = os.path.join(D, "proj")
PROJ2 = os.path.join(D, "batch")
results = []


def check(name, ok, detail=""):
    results.append(ok)
    print(f"{'PASS' if ok else 'FAIL'}: {name}" + ("" if ok else f"\n      {detail}"))


def env(who, **extra):
    e = {k: v for k, v in os.environ.items() if not k.startswith("CLAUDE")}
    e.update(HOME=os.path.join(D, "home"), PATH=FAKE_BIN + os.pathsep + os.environ["PATH"], DBUS_SESSION_BUS_ADDRESS="test", CLAUDE_CONFIG_DIR=os.path.join(D, "claude"),
             REASON_NETWORK_HOME=os.path.join(D, who), REASON_NETWORK_MACHINE=MACHINE[who], REASON_NETWORK_NO_MDNS="1",
             REASON_NETWORK_NO_SERVICE="1", REASON_NETWORK_NO_UPDATE="1", REASON_NETWORK_NO_TRAY="1",
             REASON_NETWORK_TRUST_KEYS=TRUST, REASON_NETWORK_RELAYS_URL=RELAYS_URL,
             REASON_NETWORK_OSASCRIPT_BIN=os.path.join(FAKE_BIN, "osascript"), REASON_NETWORK_CODEX_BIN=os.path.join(FAKE_BIN, "codex"))
    e.update(extra)
    return e


def cli(who, *args, **extra):
    exe = OLD if who == "olga" else BIN
    r = subprocess.run([exe, *args], env=env(who, **extra), capture_output=True, text=True, timeout=90, cwd=PROJ)
    return (r.stdout + r.stderr).strip()


def claude(who, event, sid, cwd=PROJ):
    """A hook of a Claude Code session `sid` working in `cwd`; what it prints."""
    payload = {"session_id": sid, "cwd": cwd}
    r = subprocess.run([BIN, "hook", "claude-code", event], env=env(who), capture_output=True, text=True,
                       input=json.dumps(payload), timeout=30, cwd=cwd)
    return r.stdout.strip()


def you_are(out):
    m = re.search(r"you are (\S+?)\.", out)
    return m.group(1) if m else out


def name_of(who, sid):
    """The address of Claude Code session `sid`, as `status` run in its shell says."""
    out = cli(who, "status", CLAUDECODE="1", CLAUDE_CODE_SESSION_ID=sid)
    m = re.search(r"You are (\S+?)\.$", out)
    return m.group(1) if m else out


class Mcp:
    """An agent's MCP server: Claude Code's, with its session id, or a client's that gives none."""

    def __init__(self, who, client, **extra):
        self.p = subprocess.Popen([BIN, "mcp"], stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
                                  env=env(who, **extra), cwd=PROJ, text=True, bufsize=1)
        self.id = 0
        self.req("initialize", {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": client, "version": "1"}})
        self.p.stdin.write(json.dumps({"jsonrpc": "2.0", "method": "notifications/initialized"}) + "\n")

    def req(self, method, params):
        self.id += 1
        self.p.stdin.write(json.dumps({"jsonrpc": "2.0", "id": self.id, "method": method, "params": params}) + "\n")
        while True:
            msg = json.loads(self.p.stdout.readline())
            if msg.get("id") == self.id:
                return msg

    def tool(self, name, args):
        res = self.req("tools/call", {"name": name, "arguments": args}).get("result", {})
        return "\n".join(c.get("text", "") for c in res.get("content", []))

    def close(self):
        self.p.stdin.close()
        self.p.wait(5)


def until(fn, ok, secs=45):
    deadline = time.time() + secs
    while True:
        out = fn()
        if ok(out) or time.time() > deadline:
            return out
        time.sleep(1)


os.makedirs(FAKE_BIN)
os.makedirs(os.path.join(D, "home"))
os.makedirs(os.path.join(D, "claude", "sessions"))
os.makedirs(PROJ)
for name in ("open", "xdg-open", "osascript", "notify-send", "codex"):
    with open(os.path.join(FAKE_BIN, name), "w") as f:
        f.write(f'#!/bin/sh\n{ANSWERS_JOINS}printf "{name} %s\\n" "$*" >> {UNEXPECTED}\n')
    os.chmod(os.path.join(FAKE_BIN, name), 0o755)

try:
    ep = {w: cli(w, "endpoint") for w in ("one", "two")}
    out = cli("one", "init", "names", "--proof", proof("u_lars", "lars", ep["one"]), "--no-setup")
    check("a team, signed in", "You are lars on laptop." in out, out)

    # --- one machine: restarts ---
    # Two Claude Code conversations, each with its hooks and its MCP server (which Claude Code gives the session id).
    servers = {}
    for sid in ("conv-a", "conv-b"):
        claude("one", "session-start", sid)
        servers[sid] = Mcp("one", "claude-code", CLAUDE_CODE_SESSION_ID=sid)
        servers[sid].tool("list_team", {})
    a, b = name_of("one", "conv-a"), name_of("one", "conv-b")
    check("two Claude Code conversations in one folder", (a, b) == ("lars/proj-claude", "lars/proj-claude-2"), (a, b))
    # Both end (Claude Code restarts), and so does the daemon.
    for sid, server in servers.items():
        server.close()
        claude("one", "session-end", sid)
    out = cli("one", "send", "proj-claude", "bug report for conversation A")
    check("mail for the offline conversation waits for it, and the sender is told so",
          "it reaches that session when it's back" in out and "a new session that takes this name" not in out, out)
    cli("one", "stop")
    # After the restart a new conversation in the same folder registers first.
    c = claude("one", "session-start", "conv-c")
    check("…a new conversation after the restart gets the next free name", you_are(c) == "lars/proj-claude-3", c)
    check("…and none of the other's mail", "bug report" not in c, c)
    out = cli("one", "status", "--name", "proj-claude", CLAUDECODE="1", CLAUDE_CODE_SESSION_ID="conv-c")
    wait = re.search(r"try again in about (\d+) minutes?\.", out)
    check("an explicit rename explains how soon to retry or recover the unseen name",
          "'proj-claude' has not reconnected since the daemon restart" in out
          and "Resume the original conversation" in out and "end it and retry" in out
          and wait is not None and 1 <= int(wait[1]) <= 360, out)
    back = claude("one", "session-start", "conv-a")
    check("the first conversation comes back as itself", name_of("one", "conv-a") == "lars/proj-claude", name_of("one", "conv-a"))
    check("…and its mail reaches it", "bug report for conversation A" in back, back)
    out = claude("one", "session-start", "conv-b")
    check("so does the second, whose name was kept through the restart", you_are(out) == "lars/proj-claude-2", out)
    out = cli("one", "who")
    check("who lists each under its own name", all(n in out for n in ("proj-claude ", "proj-claude-2", "proj-claude-3")), out)

    # Only an explicit rename may take a conversation's name and mail.
    out = cli("one", "status", "--name", "handoff", CLAUDECODE="1", CLAUDE_CODE_SESSION_ID="conv-a")
    check("the original conversation names itself handoff", "You are lars/handoff." in out, out)
    out = cli("one", "status", "--name", "handoff", CLAUDECODE="1", CLAUDE_CODE_SESSION_ID="conv-c")
    check("a live owner keeps its name", "taken by a live session" in out, out)
    claude("one", "session-end", "conv-a")
    cli("one", "send", "handoff", "--fyi", "mail for the handoff")
    out = cli("one", "status", "--name", "handoff", CLAUDECODE="1", CLAUDE_CODE_SESSION_ID="conv-c")
    check("an explicit rename takes the offline name", "You are lars/handoff." in out, out)
    got = claude("one", "stop", "conv-c")
    check("the new owner receives the queued mail", "mail for the handoff" in got, got)
    back = claude("one", "session-start", "conv-a")
    check("the former owner resumes under a free name without that mail",
          name_of("one", "conv-a") == "lars/proj-claude" and "mail for the handoff" not in back, back)
    cli("one", "send", "proj-claude", "--fyi", "for the resumed conversation")
    got = claude("one", "stop", "conv-a")
    check("the resumed conversation receives new mail at its own address", "for the resumed conversation" in got, got)
    claude("one", "session-end", "conv-a")
    out = cli("one", "status", "--name", "auth", CLAUDECODE="1", CLAUDE_CODE_SESSION_ID="conv-c")
    check("…another name is fine", "You are lars/auth." in out, out)
    out = cli("one", "listen", "--as", "proj-claude", "--wait", "0")
    check("listen --as the offline conversation's name gets the next free one", "You are lars/proj-claude-3." in out, out)

    # A headless run only its hooks saw couldn't be messaged: its name isn't kept from the next one.
    os.makedirs(PROJ2)
    first = you_are(claude("one", "session-start", "run-1", cwd=PROJ2))
    claude("one", "session-end", "run-1", cwd=PROJ2)
    second = you_are(claude("one", "session-start", "run-2", cwd=PROJ2))
    claude("one", "session-end", "run-2", cwd=PROJ2)
    check("a one-shot run's name goes to the next run, not a suffix", first == second == "lars/batch-claude", (first, second))

    # Gemini is reached through its hooks only: once they hand it mail, its name is kept like any other.
    def gemini(event, sid):
        r = subprocess.run([BIN, "hook", "gemini", event], env=env("one"), capture_output=True, text=True,
                           input=json.dumps({"session_id": sid, "cwd": PROJ}), timeout=30, cwd=PROJ)
        return r.stdout.strip()
    gemini("session-start", "g1")
    g1 = until(lambda: cli("one", "who"), lambda o: "proj-gemini" in o)
    cli("one", "send", "proj-gemini", "for gemini g1")
    got = gemini("stop", "g1")
    check("a Gemini session gets mail through its hooks", "for gemini g1" in got, got)
    gemini("session-end", "g1")
    cli("one", "send", "proj-gemini", "more for g1")
    gemini("session-start", "g2")
    out = cli("one", "who")
    check("…and once it's gone, a new Gemini session there gets the next name", "proj-gemini-2" in out, out)
    got = gemini("stop", "g1")
    check("…while g1, back, is proj-gemini with what came meanwhile", "more for g1" in got, got)
    gemini("session-end", "g1")
    cli("one", "send", "proj-gemini", "--fyi", "handoff from hook-only g1")
    gemini("session-start", "g2")
    out = cli("one", "status", "--name", "proj-gemini", REASON_NETWORK_AGENT="gemini", GEMINI_SESSION_ID="g2")
    check("a replacement takes the offline hook-only session's name", "You are lars/proj-gemini." in out, out)
    back = gemini("session-start", "g1")
    out = cli("one", "status", REASON_NETWORK_AGENT="gemini", GEMINI_SESSION_ID="g1")
    check("the old owner resumes under a free name without seeing the waiting mail",
          "You are lars/proj-gemini-2." in out and "handoff from hook-only g1" not in back, (out, back))
    got = gemini("stop", "g2")
    check("its hook receives the mail queued for the old owner", "handoff from hook-only g1" in got, got)

    # An agent that gives no session id: as before, the next session in its place takes the name and its mail.
    zed = Mcp("one", "zed")
    out = zed.tool("list_team", {})
    check("an MCP client without session ids registers", "proj-zed" in out, out)
    zed.close()
    time.sleep(1)
    out = cli("one", "send", "proj-zed", "for whoever runs zed here")
    check("…its mail's note says a new session there gets it", "a new session that takes this name gets the mail" in out, out)
    zed = Mcp("one", "zed")
    out = zed.tool("check_inbox", {})
    check("…and one does", "for whoever runs zed here" in out, out)
    zed.close()

    # A push session gets reclaimed mail through its MCP server without calling an inbox or running a hook.
    old = Mcp("one", "claude-code", CLAUDE_CODE_SESSION_ID="push-old")
    try:
        old.tool("list_team", {})
        out = cli("one", "status", "--name", "push-handoff", CLAUDECODE="1", CLAUDE_CODE_SESSION_ID="push-old")
        check("the former push owner names itself", "You are lars/push-handoff." in out, out)
    finally:
        old.close()
    until(lambda: cli("one", "who"), lambda o: "push-handoff" not in o)
    out = cli("one", "send", "push-handoff", "waiting for the push replacement")
    check("the message waits for the offline push owner", "it reaches that session when it's back" in out, out)
    with socket.socket(socket.AF_UNIX) as inbox:
        path = os.path.join(D, "push.sock")
        inbox.bind(path)
        inbox.listen(1)
        inbox.settimeout(5)
        replacement = Mcp("one", "claude-code", CLAUDE_CODE_SESSION_ID="push-new",
                          CLAUDE_CODE_MESSAGING_SOCKET=path)
        try:
            replacement.tool("list_team", {})
            out = cli("one", "status", "--name", "push-handoff", CLAUDECODE="1", CLAUDE_CODE_SESSION_ID="push-new")
            check("the push session reclaims the name", "You are lars/push-handoff." in out, out)
            try:
                connection, _ = inbox.accept()
                with connection:
                    connection.settimeout(5)
                    with connection.makefile() as frames:
                        pushed = frames.read()
            except socket.timeout:
                pushed = ""
            check("the MCP server pushes reclaimed mail into the session without an inbox check",
                  "waiting for the push replacement" in pushed, pushed)
            replacement.tool("send_message", {"to": "lars/terminal", "message": "answer from the push replacement"})
            out = cli("one", "listen", "--as", "terminal", "--wait", "5")
            check("the sender receives the replacement's reply from its reclaimed address",
                  "answer from the push replacement" in out and "lars/push-handoff" in out, out)
        finally:
            replacement.close()

    # --- two machines of the same person ---
    link = re.search(r"https://\S+/join/#\S+", cli("one", "link")).group(0)
    out = cli("two", "join", link, "--proof", proof("u_lars", "lars", ep["two"]), "--no-setup")
    check("lars's second computer joins", "Joined team names as lars on desk." in out, out)
    out = until(lambda: cli("two", "who"), lambda o: "proj-claude-2" in o)
    check("the second computer sees the first's sessions", "proj-claude-2" in out, out)
    # Its presence once proj-claude-2 is offline too: both names are kept on the first computer.
    claude("one", "session-end", "conv-b")
    out = until(lambda: cli("two", "who"), lambda o: "proj-claude-2" not in o)
    check("…and when one goes offline", "auth" in out and "proj-claude-2" not in out, out)
    d = claude("two", "session-start", "conv-d")
    check("a new conversation there gets none of the names kept on the first", you_are(d) not in ("lars/proj-claude", "lars/proj-claude-2"), d)
    out = cli("two", "status", "--name", "proj-claude", CLAUDECODE="1", CLAUDE_CODE_SESSION_ID="conv-d")
    check("an explicit rename cannot take a name kept on another machine", "another of your machines" in out, out)
    # Each computer has its own terminal, whatever the other's is doing.
    out = cli("one", "listen", "--as", "terminal", "--wait", "0")
    check("the first computer's terminal", "You are lars/terminal." in out, out)
    until(lambda: cli("two", "who"), lambda o: re.search(r"terminal\s+cli", o) is not None)
    out = cli("two", "listen", "--as", "terminal", "--wait", "0")
    check("…and the second's, with the first's live: no suffix", "You are lars/terminal." in out, out)
    out = cli("two", "send", "lars/proj-claude", "from the desk")
    check("mail from there to the kept name goes to the first computer, for its conversation",
          "it reaches that session when it's back" in out, out)
    back = until(lambda: claude("one", "session-start", "conv-a"), lambda o: "from the desk" in o, secs=20)
    check("…which gets it when it's back, as itself", "from the desk" in back and name_of("one", "conv-a") == "lars/proj-claude", back)
    check("…from the desk's terminal, by name", 'send_message to "lars/terminal@desk"' in back, back)
    out = cli("one", "send", "lars/terminal@desk", "--from", "proj-claude", "got it, desk")
    check("a reply to it goes to that computer", "→ lars/terminal" in out and "refused" not in out, out)
    out = until(lambda: cli("two", "listen", "--as", "terminal", "--wait", "5"), lambda o: "got it, desk" in o, secs=30)
    check("…and its terminal reads it", "got it, desk" in out, out)
    out = cli("one", "listen", "--as", "terminal", "--wait", "0")
    check("…not this one's", "got it, desk" not in out, out)

    # An older engine can't tell two terminals of one person apart in a reply: while one is in the team, a second
    # terminal on at once is `terminal-2`, as before.
    if OLD:
        out = cli("olga", "join", link, "--as", "olga", "--no-setup")
        check("an older engine joins", "Joined team names as olga on oldbox." in out, out)
        until(lambda: cli("two", "team"), lambda o: re.search(r"olga\s+oldbox\s+(direct|relay)", o) is not None)
        out = until(lambda: cli("two", "listen", "--as", "terminal", "--wait", "0"), lambda o: "terminal-2" in o)
        check("…so the second computer's terminal, used again, is terminal-2", "You are lars/terminal-2." in out, out)
        # With the older machine off, a new computer of lars's joins: never having heard from it, it still counts it.
        cli("olga", "stop")
        until(lambda: cli("one", "team"), lambda o: not re.search(r"olga\s+oldbox\s+(direct|relay)", o))
        link = re.search(r"https://\S+/join/#\S+", cli("one", "link")).group(0)
        out = cli("three", "join", link, "--proof", proof("u_lars", "lars", cli("three", "endpoint")), "--no-setup")
        check("a third computer joins while the older one is off", "Joined team names as lars on pad." in out, out)
        until(lambda: cli("three", "who"), lambda o: "terminal-2" in o)
        out = cli("three", "listen", "--as", "terminal", "--wait", "0")
        check("…and its terminal takes the next free name", "You are lars/terminal-3." in out, out)
finally:
    for w in MACHINE:
        if w != "olga" or OLD:
            subprocess.run([OLD if w == "olga" else BIN, "stop"], env=env(w), capture_output=True, timeout=30)
log = open(UNEXPECTED).read() if os.path.exists(UNEXPECTED) else ""
check("nothing opened a browser or reached the real notifications", log == "", log)
print(f"\n{sum(results)}/{len(results)} checks passed  (state in {D})")
raise SystemExit(0 if all(results) else 1)
