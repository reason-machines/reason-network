"""`codex_idle_minutes` against isolated daemons, an MCP server that holds a connection, a queue-accepting fake CLI and
fake rollouts.

With `codex_idle_minutes = 1`, a Codex thread goes offline a minute after its turn ended, though the MCP server that
registered it keeps its connection open (as the Codex app's does for as long as the app runs). Its name and mail are
kept; its next prompt brings it back under that name, and so does its MCP server's next call for it. A thread with a
turn still running, with unread mail, or without hooks stays online, and so does another agent's session. A second
daemon without the key keeps such a thread online, as before. Each fake rollout records turns the way Codex does; the
fake CLI records queue commands. Neither proves what real Codex shows.

With REASON_NETWORK_OLD_BIN=<an older reason-network>, also checks that that build starts on a config.toml with the key.

    cargo build && python3 tests/e2e/codex_idle.py     # about 2.5 minutes: it waits out the real minute, twice
"""
import json
import os
import queue
import sqlite3
import subprocess
import sys
import tempfile
import threading
import time

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
BIN = os.path.join(ROOT, "target", "debug", "reason-network")
OLD = os.environ.get("REASON_NETWORK_OLD_BIN")
MINUTE = 60  # codex_idle_minutes = 1
EARLY, LATE = 40, MINUTE + 20  # well inside the minute, and well past it

results = []
lock = threading.Lock()


def check(name, ok, detail=""):
    with lock:
        results.append(ok)
        print(f"{'PASS' if ok else 'FAIL'}: {name}" + ("" if ok else f"\n      {detail}"), flush=True)


with tempfile.TemporaryDirectory(prefix="rn-codex-idle-") as d:
    queue_log = os.path.join(d, "queue.log")
    fake = os.path.join(d, "codex")
    with open(fake, "w") as f:
        f.write('#!/bin/sh\nprintf "%s\\n" "$*" >> "$CODEX_QUEUE_LOG"\n')
    os.chmod(fake, 0o755)
    base = {k: v for k, v in os.environ.items() if not k.startswith(("CLAUDE", "CODEX", "REASON_NETWORK", "TINCAN"))}
    base.update(REASON_NETWORK_NO_MDNS="1", REASON_NETWORK_NO_SERVICE="1", REASON_NETWORK_NO_UPDATE="1",
                REASON_NETWORK_NO_TRAY="1", REASON_NETWORK_MACHINE="box", REASON_NETWORK_CODEX_BIN=fake,
                CODEX_QUEUE_LOG=queue_log)

    class Daemon:
        """One isolated daemon (its own state folder), with `config` at the top of its config.toml."""

        def __init__(self, name, config="", binary=BIN):
            self.name, self.bin, self.home = name, binary, os.path.join(d, f"home-{name}")
            self.env = dict(base, REASON_NETWORK_HOME=self.home)
            self.run("init", "codex-test", "--as", "alex", "--no-setup")
            path = os.path.join(self.home, "config.toml")
            with open(path) as f:
                written = f.read()
            with open(path, "w") as f:
                f.write(config + written)
            self.run("stop")  # the next command starts a daemon that reads it

        def run(self, *args, payload=None, cwd=d):
            r = subprocess.run([self.bin, *args], env=self.env, cwd=cwd, input=json.dumps(payload) if payload else None,
                               capture_output=True, text=True, timeout=30)
            assert r.returncode == 0, r.stdout + r.stderr
            return (r.stdout + r.stderr).strip()

        def sessions(self, *flags):
            r = subprocess.run([self.bin, "who", "--json", *flags], env=self.env, cwd=d, capture_output=True, text=True,
                               timeout=30)
            assert r.returncode == 0, r.stdout + r.stderr
            return {s["name"]: s["status"] for s in json.loads(r.stdout)["sessions"]}

        def status(self, name):
            """What `who --all` says the session `name` is (`busy`, `idle`, `live`, `offline`); None if not listed."""
            return self.sessions("--all").get(name)

        def listed(self, name):
            """Whether plain `who` lists it: online."""
            return name in self.sessions()

        def config(self):
            with open(os.path.join(self.home, "config.toml")) as f:
                return f.read()

    class Mcp:
        """An MCP server Codex runs once for all its threads: it names the thread in each call, and stays connected."""

        def __init__(self, daemon):
            cwd = os.path.join(d, f"app-{daemon.name}")
            os.makedirs(cwd)
            self.p = subprocess.Popen([daemon.bin, "mcp"], env=daemon.env, cwd=cwd, stdin=subprocess.PIPE,
                                      stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True)
            self.waiting, self.lock, self.next = {}, threading.Lock(), 1
            threading.Thread(target=self.receive, daemon=True).start()
            self.rpc("initialize", {"protocolVersion": "2025-06-18", "capabilities": {},
                                    "clientInfo": {"name": "codex-mcp-client", "version": "1"}})
            self.send({"jsonrpc": "2.0", "method": "notifications/initialized"})

        def receive(self):
            while line := self.p.stdout.readline():
                response = json.loads(line)
                with self.lock:
                    waiting = self.waiting.pop(response.get("id"), None)
                if waiting:
                    waiting.put(response)

        def send(self, request):
            with self.lock:
                self.p.stdin.write(json.dumps(request) + "\n")
                self.p.stdin.flush()

        def rpc(self, method, params):
            with self.lock:
                id, self.next = self.next, self.next + 1
                self.waiting[id] = queue.Queue()
            self.send({"jsonrpc": "2.0", "id": id, "method": method, "params": params})
            return self.waiting[id].get(timeout=30)

        def call(self, thread, tool, **arguments):
            """A tool call from `thread` (a session id); the result's text, and whether it is an error."""
            r = self.rpc("tools/call", {"name": tool, "arguments": arguments, "_meta": {"sessionId": thread}})
            result = r.get("result", {})
            return json.dumps(r), bool(r.get("error") or result.get("isError"))

        def close(self):
            self.p.kill()
            self.p.wait()

    class Thread:
        """One Codex thread: its folder (so its name, `<folder>-codex`), its hooks and its rollout."""

        def __init__(self, daemon, name):
            self.daemon, self.name, self.cwd = daemon, f"{name}-codex", os.path.join(d, daemon.name, name)
            self.id = f"thread-{self.name}"
            os.makedirs(self.cwd)
            self.rollout = os.path.join(d, daemon.name, f"rollout-{name}.jsonl")
            self.record("session_meta", top=True)

        def record(self, kind, top=False, **extra):
            line = {"timestamp": "2026-12-12T00:00:00.000Z"}
            if top:
                line.update(type=kind, payload={"id": self.name})
            else:
                line.update(type="event_msg", payload={"type": kind, **extra})
            with open(self.rollout, "a") as f:
                f.write(json.dumps(line) + "\n")

        def hook(self, event, agent="codex"):
            payload = {"session_id": self.id, "cwd": self.cwd, "transcript_path": self.rollout}
            return self.daemon.run("hook", agent, event, payload=payload, cwd=self.cwd)

        def turn(self, mcp=None, end="task_complete"):
            """A whole turn: its prompt, a tool call (of Reason Network's, with `mcp`), and its end."""
            self.record("task_started", turn_id="t")
            self.hook("user-prompt-submit")
            if mcp:
                out, error = mcp.call(self.id, "check_inbox")
                assert not error, out
            self.hook("post-tool-use")
            self.hook("stop")
            if end:
                self.record(end, turn_id="t")

        def send(self, body, *flags):
            return self.daemon.run("send", self.name, *flags, body)

        def status(self):
            return self.daemon.status(self.name)

        def offline_within(self, secs):
            deadline = time.monotonic() + secs
            while self.status() != "offline" and time.monotonic() < deadline:
                time.sleep(1)
            return self.status() == "offline" and not self.daemon.listed(self.name)

    def queued_within(body, secs):
        deadline = time.monotonic() + secs
        while time.monotonic() < deadline:
            if os.path.exists(queue_log) and body in open(queue_log).read():
                return True
            time.sleep(0.05)
        return False

    def read(daemon, body):
        with sqlite3.connect(os.path.join(daemon.home, "network.db")) as db:
            row = db.execute("SELECT read_at FROM messages WHERE body = ?", (body,)).fetchone()
            return bool(row and row[0] is not None)

    # Each scenario runs in its own thread against the one daemon and its one MCP server, so the real waits overlap.

    def finished(daemon, mcp):
        t = Thread(daemon, "finished")
        t.turn(mcp)
        ended = time.monotonic()
        check("finished: idle and listed when its turn ends", t.status() == "idle" and daemon.listed(t.name))
        time.sleep(EARLY)
        check("finished: still online before the minute is over", t.status() == "idle" and daemon.listed(t.name))
        gone = t.offline_within(LATE - EARLY)
        took = time.monotonic() - ended
        check("finished: offline once it has been idle a minute, its MCP server still connected",
              gone and mcp.p.poll() is None, (t.status(), took))
        check("finished: …not before", took >= MINUTE - 2, took)
        # Offline as any Codex thread seen within the day: mail that wakes goes into the thread, the rest waits.
        out = t.send("after it went offline")
        check("finished: the sender hears it is offline and the mail starts a turn", "which is offline" in out, out)
        check("finished: …through codex queue", queued_within("after it went offline", 5)
              and queued_within(f"--thread {t.id} ", 1))
        out = t.send("for when you are back", "--fyi")
        check("finished: mail that doesn't wake waits for it", "queued: last seen" in out, out)
        # Its next prompt, in the same thread.
        t.record("task_started", turn_id="t")
        shown = t.hook("user-prompt-submit")
        check("finished: back at its next prompt, under its name", t.status() == "busy" and daemon.listed(t.name),
              t.status())
        check("finished: …with the mail that waited", "for when you are back" in shown, shown)
        out, error = mcp.call(t.id, "send_message", to=f"alex/{peer.name}", message="back again")
        check("finished: …and its MCP server's tools work as before", not error, out)

    def unprompted(daemon, mcp):
        # No hook runs before its MCP server next speaks for it (Codex asks to trust changed hooks again).
        t = Thread(daemon, "unprompted")
        t.turn(mcp)
        check("no hook: offline once idle a minute", t.offline_within(LATE), t.status())
        out, error = mcp.call(t.id, "send_message", to=f"alex/{peer.name}", message="still here")
        check("no hook: its MCP server's next call for it works", not error and "isn't registered" not in out, out)
        check("no hook: …and it is back under its name", t.status() in ("live", "idle", "busy")
              and daemon.listed(t.name), t.status())

    def running(daemon, mcp):
        t = Thread(daemon, "running")
        t.record("task_started", turn_id="t")
        t.hook("user-prompt-submit")
        mcp.call(t.id, "check_inbox")
        t.hook("post-tool-use")
        time.sleep(LATE)
        check("turn running: online past the minute", t.status() == "busy" and daemon.listed(t.name), t.status())

    def continued(daemon, mcp):
        # Its Stop hook ran and the turn goes on (a Stop that hands over mail does that): the rollout records no end.
        t = Thread(daemon, "continued")
        t.turn(mcp, end=None)
        time.sleep(LATE)
        check("turn goes on after Stop: online past the minute", t.status() == "idle" and daemon.listed(t.name),
              t.status())
        t.record("turn_aborted", turn_id="t", reason="interrupted")  # no Stop
        check("turn goes on after Stop: offline once its rollout records the end", t.offline_within(10), t.status())

    def unread(daemon, mcp):
        t = Thread(daemon, "unread")
        t.turn(mcp)
        t.send("read me at your next pause", "--fyi")
        time.sleep(LATE)
        check("unread mail: online past the minute", t.status() == "idle" and daemon.listed(t.name), t.status())
        shown = t.hook("stop")
        check("unread mail: a hook shows it", "read me at your next pause" in shown and read(daemon, "read me at your "
              "next pause"), shown)
        time.sleep(EARLY)
        check("unread mail: read, still online before a minute is over", t.status() == "idle", t.status())
        check("unread mail: read, offline a minute after that hook", t.offline_within(LATE - EARLY), t.status())

    def unhooked(daemon, mcp):
        # Codex hasn't been told to trust the hooks: its MCP server alone knows the thread, and nothing says it is idle.
        out, error = mcp.call("thread-unhooked", "check_inbox")
        name = f"app-{daemon.name}-codex"
        time.sleep(LATE)
        check("no hooks at all: online past the minute", not error and daemon.status(name) == "live"
              and daemon.listed(name), (out, daemon.status(name)))

    def others(daemon, mcp):
        # Other agents' sessions, idle by their hooks: the setting is Codex's alone.
        made = []
        for agent in ("cursor", "gemini"):
            t = Thread(daemon, f"other-{agent}")
            t.name = f"other-{agent}-{agent}"
            for event in ("session-start", "user-prompt-submit", "stop"):
                t.hook(event, agent=agent)
            made.append(t)
        time.sleep(LATE)
        for t in made:
            check(f"another agent ({t.name}): online past the minute", t.status() == "idle" and daemon.listed(t.name),
                  t.status())

    def unset(daemon, mcp):
        t = Thread(daemon, "plain")
        t.turn(mcp)
        time.sleep(LATE)
        check("without the key: an idle thread stays online, as before", t.status() == "idle"
              and daemon.listed(t.name), t.status())

    daemons, servers = [], []
    try:
        idle = Daemon("idle", "codex_idle_minutes = 1\n")
        plain = Daemon("plain")
        daemons += [idle, plain]
        # The CLI rewrites the file (a folder turned off, then on): the key stays where it was.
        off_dir = os.path.join(d, "personal")
        os.makedirs(off_dir)
        idle.run("folder", off_dir, "off")
        idle.run("folder", off_dir, "on")
        check("config: the key is still there after the CLI rewrote the file",
              idle.config().startswith("codex_idle_minutes = 1\n"), idle.config())
        check("config: no warning about it", "could not read" not in idle.run("who")
              and "paused" not in idle.run("who"), idle.run("who"))
        check("config: a file without the key is not given one", "codex_idle_minutes" not in plain.config(),
              plain.config())

        if OLD:
            old = Daemon("old", "codex_idle_minutes = 30\n", binary=OLD)
            daemons.append(old)
            out = old.run("who")
            check(f"older build ({old.run('--version')}): starts on a config.toml with the key, without a warning",
                  "could not read" not in out and "paused" not in out and "alex" in out, out)
            t = Thread(old, "old")
            t.turn()
            check("older build: its sessions register as before", old.status(t.name) == "idle", old.status(t.name))
            check("older build: the key is left in the file", "codex_idle_minutes = 30" in old.config(), old.config())

        mcp, plain_mcp = Mcp(idle), Mcp(plain)
        servers += [mcp, plain_mcp]
        # Someone for the others to write to: a thread whose turn runs throughout.
        peer = Thread(idle, "peer")
        peer.record("task_started", turn_id="t")
        peer.hook("user-prompt-submit")
        scenarios = [(finished, idle, mcp), (unprompted, idle, mcp), (running, idle, mcp), (continued, idle, mcp),
                     (unread, idle, mcp), (unhooked, idle, mcp), (others, idle, mcp), (unset, plain, plain_mcp)]
        print(f"Running {len(scenarios)} scenarios at once; they wait out a real minute", flush=True)
        threads = [threading.Thread(target=s, args=(daemon, server)) for s, daemon, server in scenarios]
        for th in threads:
            th.start()
        for th in threads:
            th.join()
    finally:
        for server in servers:
            server.close()
        for daemon in daemons:
            try:
                daemon.run("stop")
            except Exception as e:  # the checks' results matter more than a daemon that is already gone
                print(f"stopping {daemon.name}: {e}", flush=True)

    failed_count = results.count(False)
    print(f"\n{len(results) - failed_count}/{len(results)} passed")
    sys.exit(1 if failed_count else 0)
