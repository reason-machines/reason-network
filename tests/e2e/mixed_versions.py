"""This build and an older one in one team: sign-in proofs and rn1 links leave older machines working.

    cargo build && REASON_NETWORK_OLD_BIN=<an older reason-network, e.g. 0.10.8> \
        env -u CLAUDE_CODE_MESSAGING_SOCKET python3 tests/e2e/mixed_versions.py

Needs internet (iroh relays/discovery).
"""
import json, os, re, subprocess, sys, tempfile, time
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from proofs import ANSWERS_JOINS, TRUST, proof, serve_relay_lists

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
NEW = os.path.join(ROOT, "target", "debug", "reason-network")
OLD = os.environ["REASON_NETWORK_OLD_BIN"]
D = tempfile.mkdtemp(prefix="reason-network-mixed-")
FAKE_BIN = os.path.join(D, "bin")
UNEXPECTED = os.path.join(D, "unexpected.log")
# Reason's relay list, served here for this build (debug): never the real one. The older build has no list.
RELAYS_URL = serve_relay_lists({"all": ["sfo1", "iad1", "fra1", "sin1"]}) + "/all.json"
# alex and nina run this build, olga the older one.
WHO = {"alex": (NEW, "laptop"), "olga": (OLD, "oldbox"), "nina": (NEW, "desk"), "nina2": (NEW, "pad"), "nina3": (NEW, "tab"), "mal": (NEW, "evil"),
       "cody": (NEW, "cbox"), "colin": (OLD, "coldbox"), "cora": (NEW, "corner"), "cleo": (NEW, "clap")}
results = []


def check(name, ok, detail=""):
    results.append(ok)
    print(f"{'PASS' if ok else 'FAIL'}: {name}" + ("" if ok else f"\n      {detail}"))


def env(who):
    e = {k: v for k, v in os.environ.items() if not k.startswith("CLAUDE")}
    e.update(HOME=os.path.join(D, "home"), PATH=FAKE_BIN + os.pathsep + os.environ["PATH"], DBUS_SESSION_BUS_ADDRESS="test", CLAUDE_CONFIG_DIR=os.path.join(D, "claude"),
             REASON_NETWORK_HOME=os.path.join(D, who), REASON_NETWORK_MACHINE=WHO[who][1], REASON_NETWORK_NO_MDNS="1",
             REASON_NETWORK_NO_SERVICE="1", REASON_NETWORK_NO_UPDATE="1", REASON_NETWORK_NO_TRAY="1",
             REASON_NETWORK_TRUST_KEYS=TRUST, REASON_NETWORK_RELAYS_URL=RELAYS_URL)
    return e


def cli(who, *args):
    r = subprocess.run([WHO[who][0], *args], env=env(who), capture_output=True, text=True, timeout=90)
    return (r.stdout + r.stderr).strip()


def until(who, args, ok, secs=45):
    """Runs the command until its output passes `ok` (machines find each other in their own time); the last output."""
    deadline = time.time() + secs
    while True:
        out = cli(who, *args)
        if ok(out) or time.time() > deadline:
            return out
        time.sleep(1)


def logged(who):
    p = os.path.join(D, who, "daemon.log")
    return open(p, errors="replace").read() if os.path.exists(p) else ""


def link_of(out):
    m = re.search(r"https://\S+/join/#\S+", out)
    return m.group(0) if m else ""


os.makedirs(FAKE_BIN)
os.makedirs(os.path.join(D, "home"))
for name in ("open", "xdg-open", "osascript", "notify-send"):
    with open(os.path.join(FAKE_BIN, name), "w") as f:
        f.write(f'#!/bin/sh\n{ANSWERS_JOINS}printf "{name} %s\\n" "$*" >> {UNEXPECTED}\n')
    os.chmod(os.path.join(FAKE_BIN, name), 0o755)

try:
    older = cli("olga", "--version")
    print(f"this build: {cli('alex', '--version')} · older: {older}")
    # rn1 links came with 0.11.0: an older build before it reads only tincan1 ones.
    m = re.search(r"(\d+)\.(\d+)\.(\d+)", older)
    reads_rn1 = m is not None and tuple(map(int, m.groups())) >= (0, 11, 0)
    ep = {w: cli(w, "endpoint") for w in ("alex", "nina", "nina2", "nina3", "mal")}
    out = cli("alex", "init", "mixed", "--proof", proof("u_alex", "alex", ep["alex"]), "--no-setup")
    check("this build starts a team, signed in", "You are alex on laptop." in out, out)
    link = link_of(cli("alex", "link"))
    out = cli("olga", "join", link, "--as", "olga", "--no-setup")
    if reads_rn1:
        check("the older build (0.11.0 or later) joins with the rn1 link", "Joined team mixed as olga on oldbox." in out, out)
    else:
        check("the older build can't read an rn1 link", "Joined" not in out, out)
        out = cli("olga", "join", link.replace("#rn1-", "#tincan1"), "--as", "olga", "--no-setup")
        check("…but joins with the same link as tincan1", "Joined team mixed as olga on oldbox." in out, out)
    out = until("alex", ["team"], lambda o: re.search(r"olga\s+oldbox\s+(direct|relay)", o))
    check("the older machine is connected, and alex still verified after its state came back",
          re.search(r"olga\s+oldbox\s+(direct|relay)", out) is not None and "alex (verified)" in out, out)
    out = until("olga", ["team"], lambda o: re.search(r"alex\s+laptop\s+(direct|relay)", o))
    check("the older machine sees alex, connected", re.search(r"alex\s+laptop\s+(direct|relay)", out) is not None, out)

    # A machine of this build joins through the older one, which knows nothing of proofs.
    old_link = link_of(cli("olga", "link"))
    out = cli("nina", "join", old_link, "--proof", proof("u_nina", "nina", ep["nina"]), "--no-setup")
    check("this build joins, signed in, through the older machine", "Joined team mixed as nina on desk." in out, out)
    check("…and its proof goes along anyway", "nina (verified)" in out, out)
    out = until("alex", ["team"], lambda o: re.search(r"nina \(verified\)\s+desk\s+(direct|relay)", o))
    check("alex's machine sees nina verified", re.search(r"nina \(verified\)\s+desk\s+(direct|relay)", out) is not None, out)
    three = lambda o: all(re.search(rf"{p}\s+{m}\s+(direct|relay|this machine)", o) for p, m in [("alex", "laptop"), ("olga", "oldbox"), ("nina", "desk")])
    out = until("olga", ["team"], three)
    check("the older machine has all three, every signed entry checking out", three(out), out)
    # nina's second computer, through the older machine's link: it asks the link's machines for one of nina's own,
    # whose word the older machine takes too.
    # (nina's machine is up and reachable: every machine sees it connected.)
    until("alex", ["team"], lambda o: re.search(r"nina \(verified\)\s+desk\s+(direct|relay)", o))
    old_link = link_of(cli("olga", "link"))  # now listing nina's machine too
    out = cli("nina2", "join", old_link, "--proof", proof("u_nina", "nina", ep["nina2"]), "--no-setup")
    check("another computer of nina's account joins through the older machine's link", "Joined team mixed as nina on pad." in out, out)
    check("…let in by nina's own machine", "joined team mixed as nina: let in by nina on desk" in logged("nina2"), logged("nina2")[-2000:])
    out = until("olga", ["team"], lambda o: re.search(r"nina\s+pad\s+(direct|relay)", o))
    check("…so the older machine takes it too", re.search(r"nina\s+pad\s+(direct|relay)", out) is not None, out)
    cli("nina2", "leave")
    cli("nina2", "stop")
    # With nina's machine off, the older machine first on its link says the name is taken; alex's machine, further
    # down, lets the new computer in on its proof (which the older machine doesn't take, as documented).
    cli("nina", "stop")
    until("olga", ["team"], lambda o: not re.search(r"nina\s+desk\s+(direct|relay)", o))
    out = cli("nina3", "join", link_of(cli("olga", "link")), "--proof", proof("u_nina", "nina", ep["nina3"]), "--no-setup")
    check("past the older machine's refusal, a machine of this build lets nina's computer in", "Joined team mixed as nina on tab." in out, out)
    check("…alex's, on its proof", "joined team mixed as nina: let in by alex on laptop" in logged("nina3"), logged("nina3")[-2000:])
    out = until("alex", ["team"], lambda o: re.search(r"nina \(verified\)\s+tab\s+(direct|relay)", o))
    check("…which this build's machines take", re.search(r"nina \(verified\)\s+tab\s+(direct|relay)", out) is not None, out)
    cli("nina3", "leave")
    cli("nina3", "stop")
    out = subprocess.run([NEW, "join", old_link, "--proof", proof("u_mal", "alex", ep["mal"]), "--no-setup", "--json"],
                         env=env("mal"), capture_output=True, text=True, timeout=90).stdout.strip()
    check("a taken name through the older machine is name_taken", out == '{"error":"name_taken"}', out)

    # Messages both ways, and the state kept across restarts.
    cli("olga", "listen", "--as", "t", "--wait", "0")
    cli("alex", "listen", "--as", "t", "--wait", "0")
    out = until("alex", ["send", "olga/t", "--from", "alex/t", "hello old friend"], lambda o: "→ olga/t" in o and "no session" not in o)
    check("this build sends to the older one", "→ olga/t" in out, out)
    out = cli("olga", "listen", "--as", "t", "--wait", "10")
    check("…which gets it", "hello old friend" in out, out)
    cli("olga", "send", "alex/t", "--from", "olga/t", "hello back")
    out = cli("alex", "listen", "--as", "t", "--wait", "10")
    check("and back", "hello back" in out, out)

    # Mail from the older machine that this build drops (held, then turned down): the notice goes back to it, where it
    # is an ordinary message, and mail keeps going both ways after it.
    cfg = os.path.join(D, "alex", "config.toml")
    plain = open(cfg).read() if os.path.exists(cfg) else ""
    with open(cfg, "w") as f:
        f.write(plain.replace("[inbound.people]", '[inbound.people]\nolga = "hold"', 1) if "[inbound.people]" in plain
                else plain + '\n[inbound.people]\nolga = "hold"\n')
    cli("alex", "stop")
    cli("alex", "team")  # its daemon again, with the policy
    until("olga", ["team"], lambda o: re.search(r"alex \(verified\)\s+laptop\s+(direct|relay)", o))
    out = cli("olga", "send", "alex/t", "--from", "olga/t", "for the hold (mixed e2e)\nnot quoted")
    check("the older machine sends to this build, which holds it", "→ alex/t" in out, out)
    out = until("alex", ["held"], lambda o: "for the hold (mixed e2e)" in o)
    check("…held there", "for the hold (mixed e2e)" in out, out)
    out = cli("alex", "reject", "--all")
    check("…and turned down", "Dropped 1." in out, out)
    # (A notice for another machine goes out with the outbox's next retry: within a minute.)
    out = cli("olga", "listen", "--as", "t", "--wait", "70")
    check("the older machine gets the notice as an ordinary message, with why",
          'Not delivered: your message to alex/t' in out and '"for the hold (mixed e2e)". alex turned it down' in out
          and "not quoted" not in out, out)
    with open(cfg, "w") as f:
        f.write(plain)
    cli("alex", "stop")
    cli("alex", "listen", "--as", "t", "--wait", "0")
    sent = until("alex", ["send", "olga/t", "--from", "alex/t", "still friends"], lambda o: "→ olga/t" in o and "no session" not in o)
    # (Just started again, this machine may queue it until it is connected.)
    out = until("olga", ["listen", "--as", "t", "--wait", "5"], lambda o: "still friends" in o, secs=90)
    check("…and mail still goes both ways: this build to the older one", "still friends" in out, (sent, out))
    cli("olga", "send", "alex/t", "--from", "olga/t", "still friends back")
    out = cli("alex", "listen", "--as", "t", "--wait", "10")
    check("…and back", "still friends back" in out, out)
    for w in ("alex", "olga"):
        cli(w, "stop")
    cli("olga", "team")
    out = until("alex", ["team"], lambda o: re.search(r"olga\s+oldbox\s+(direct|relay)", o))
    check("after both restart, people stay verified", "alex (verified)" in out and "nina (verified)" in out
          and re.search(r"olga\s+oldbox\s+(direct|relay)", out) is not None, out)

    # Four-word codes: this build looks for the machine that made one elsewhere than older builds do. Each way that ends
    # in an error (this build's says what to ask for), and the code's long form works.
    def one_time(who):
        out = cli(who, "invite", "--code")
        code = re.search(r"(?:One-time|Invite) code for [^:]*: ([a-z]+(?:-[a-z]+){3})", out)
        long = re.search(r"long form\s+instead: .* join (\S+)", out)
        return (code.group(1), long.group(1)) if code and long else ("", out)
    from concurrent.futures import ThreadPoolExecutor
    (new_code, new_long), (old_code, old_long) = one_time("alex"), one_time("olga")
    check("both builds make a code and its long form", bool(new_code and old_code), (new_long, old_long))
    with ThreadPoolExecutor() as both:
        a = both.submit(cli, "colin", "join", new_code, "--as", "colin", "--no-setup")
        b = both.submit(cli, "cody", "join", old_code, "--as", "cody", "--no-setup")
        # (How it says so is up to it: some name no address, some a machine that isn't online.)
        check("an older build can't join with this build's code", "Joined" not in a.result() and "Error" in a.result(), a.result())
        check("this build can't join with an older one's code, and says to ask for the long form",
              "Joined" not in b.result() and "ask for the long form" in b.result(), b.result())
    out = cli("colin", "join", new_long if reads_rn1 else new_long.replace("rn1-", "tincan1"), "--as", "colin", "--no-setup")
    check("…but with its long form it does", "Joined team mixed as colin on coldbox." in out, out)
    out = cli("cody", "join", old_long, "--as", "cody", "--no-setup")
    check("…and so does this build with the older one's", "Joined team mixed as cody on cbox." in out, out)
    # A code outlives a restart of the machine that made it. One from before an upgrade doesn't: it could be searched.
    code = one_time("alex")[0]
    _, before = one_time("colin")
    for w in ("alex", "colin"):
        cli(w, "stop")
    WHO["colin"] = (NEW, "coldbox")
    for w in ("alex", "colin"):
        cli(w, "team")
    out = cli("cora", "join", code, "--as", "cora", "--no-setup")
    check("a code still works after its machine restarts", "Joined team mixed as cora on corner." in out, out)
    out = cli("cleo", "join", before, "--as", "cleo", "--no-setup")
    check("an upgrade ends the unused codes made before it", "Joined" not in out and "already used" in out, out)
    check("…and says so in the log", "ended the one-time codes" in logged("colin"), logged("colin")[-1500:])
    check("the upgraded machine is still in the team", "colin" in cli("colin", "team") and "alex (verified)" in cli("colin", "team"))
    for w in ("cody", "colin", "cora"):
        cli(w, "leave")
    for w in ("cody", "colin", "cora", "cleo"):
        cli(w, "stop")

    # This build's MCP server for a Claude Code session on the older machine: with no inbox to push into yet, it tells
    # the daemon so, which an older daemon can't read. That mustn't hold up the pushes after it.
    import json, socket, threading
    claude_dir = os.path.join(D, "claude")
    os.makedirs(os.path.join(claude_dir, "sessions"), exist_ok=True)
    with open(os.path.join(claude_dir, ".claude.json"), "w") as f:
        json.dump({"mcpServers": {"reason-network": {"type": "stdio", "command": NEW, "args": ["mcp"]}}}, f)
    cli("olga", "stop")
    cli("olga", "team")  # the older daemon again, now seeing Claude Code set up
    proj = os.path.join(D, "mv-proj")
    os.makedirs(proj)
    claude_proc = subprocess.Popen(["sleep", "300"])
    entry = os.path.join(claude_dir, "sessions", f"{claude_proc.pid}.json")
    inbox_path = os.path.join(D, "mv.sock")
    def list_session(inbox):
        with open(entry, "w") as f:
            json.dump({"pid": claude_proc.pid, "sessionId": "mv-1", "cwd": proj, "kind": "interactive",
                       **({"messagingSocketPath": inbox_path} if inbox else {})}, f)
    list_session(False)
    until("olga", ["who"], lambda o: "mv-proj-claude" in o)
    srv = socket.socket(socket.AF_UNIX)
    srv.bind(inbox_path)
    srv.listen(4)
    frames = []
    def serve_inbox():
        while True:
            c, _ = srv.accept()
            frames.append(c.makefile().read())
    threading.Thread(target=serve_inbox, daemon=True).start()
    mcp = subprocess.Popen([NEW, "mcp"], stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, cwd=proj, text=True,
                           env=dict(env("olga"), CLAUDE_PID=str(claude_proc.pid), CLAUDE_CODE_SESSION_ID="mv-1"))
    def rpc(msg):
        mcp.stdin.write(json.dumps(msg) + "\n")
        mcp.stdin.flush()
    def reply(want):
        while True:
            m = json.loads(mcp.stdout.readline())
            if m.get("id") == want:
                return m
    rpc({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "claude-code", "version": "1"}}})
    reply(1)
    rpc({"jsonrpc": "2.0", "method": "notifications/initialized"})
    rpc({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": "list_team", "arguments": {}}})
    reply(2)
    out = cli("olga", "send", "mv-proj-claude", "first, with no inbox yet")
    check("the older daemon pushes to this build's Claude Code server, which has no inbox yet", "→ olga/mv-proj-claude" in out, out)
    time.sleep(2)
    list_session(True)
    cli("olga", "send", "mv-proj-claude", "second, once there is one")
    deadline = time.time() + 10
    while time.time() < deadline and "second, once there is one" not in "".join(frames):
        time.sleep(0.5)
    check("…and the next push still goes into the inbox once there is one", "second, once there is one" in "".join(frames),
          "".join(frames)[-500:])
    mcp.kill()
    claude_proc.kill()
finally:
    for w in WHO:
        subprocess.run([WHO[w][0], "stop"], env=env(w), capture_output=True, timeout=30)
log = open(UNEXPECTED).read() if os.path.exists(UNEXPECTED) else ""
check("nothing opened a browser or reached the real notifications", log == "", log)
print(f"\n{sum(results)}/{len(results)} checks passed  (state in {D})")
raise SystemExit(0 if all(results) else 1)
