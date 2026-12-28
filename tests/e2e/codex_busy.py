"""Codex busy/idle and delivery routing against an isolated daemon, a queue-accepting fake CLI and fake rollouts.

The directory says a thread is busy while its turn runs, however long, and idle once its rollout records the turn's
end, also when no Stop hook said so (#274): the turn was interrupted or failed, or it was an internal subagent's, whose
hooks run as the thread's own.

Mail to a Codex turn that is still running waits for its next PostToolUse (or Stop), however long the turn runs.
Mail to a thread whose last turn ended (completed, interrupted or failed: the last two run no Stop hook) wakes it
through `codex queue`, as does mail to a thread that went offline within the last day; `codex queue` runs against the
`CODEX_HOME` the thread's hooks ran with. Once `codex queue` fails for an offline thread, its mail waits for its hooks,
and so does mail for one whose hooks last said it is in a folder that is off. Each fake rollout records turns the way
Codex does (`task_started`, then `task_complete` or `turn_aborted`); the fake CLI records queue commands and their
`CODEX_HOME`. Neither proves what real Codex shows.

    cargo build && python3 tests/e2e/codex_busy.py     # about 2.5 minutes: it waits out real two-minute gaps
"""
import json
import os
import queue
import socket
import sqlite3
import subprocess
import sys
import tempfile
import threading
import time

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
BIN = os.path.join(ROOT, "target", "debug", "reason-network")
LONG = 130  # past two minutes, the bound the hooks alone could tell

results = []
lock = threading.Lock()


def check(name, ok, detail=""):
    with lock:
        results.append(ok)
        print(f"{'PASS' if ok else 'FAIL'}: {name}" + ("" if ok else f"\n      {detail}"), flush=True)


with tempfile.TemporaryDirectory(prefix="rn-codex-") as d:
    queue_log, home_log = os.path.join(d, "queue.log"), os.path.join(d, "home.log")
    attempt_log = os.path.join(d, "attempts.log")
    off_dir = os.path.join(d, "personal")
    fake = os.path.join(d, "codex")
    with open(fake, "w") as f:
        f.write('#!/bin/sh\nprintf "%s\\n" "$3" >> "$CODEX_ATTEMPT_LOG"\n'
                'case "$*" in *"refuse this"*) echo "no app-server" >&2; exit 1;; esac\n'
                # The queue log last: a test that sees a message there may read the others at once.
                'printf "%s %s\\n" "${CODEX_HOME:-default}" "$3" >> "$CODEX_HOME_LOG"\n'
                'printf "%s\\n" "$*" >> "$CODEX_QUEUE_LOG"\n')
    os.chmod(fake, 0o755)
    env = {k: v for k, v in os.environ.items() if not k.startswith(("CLAUDE", "CODEX", "REASON_NETWORK", "TINCAN"))}
    env.update(REASON_NETWORK_HOME=os.path.join(d, "home"), REASON_NETWORK_NO_MDNS="1",
               REASON_NETWORK_NO_SERVICE="1", REASON_NETWORK_MACHINE="box",
               REASON_NETWORK_CODEX_BIN=fake, CODEX_QUEUE_LOG=queue_log, CODEX_HOME_LOG=home_log,
               CODEX_ATTEMPT_LOG=attempt_log)

    def run(*args, payload=None, cwd=d, home=None):
        e = dict(env, CODEX_HOME=home) if home else env
        r = subprocess.run([BIN, *args], env=e, cwd=cwd, input=json.dumps(payload) if payload else None,
                           capture_output=True, text=True, timeout=30)
        assert r.returncode == 0, r.stdout + r.stderr
        return (r.stdout + r.stderr).strip()

    class Thread:
        """One Codex thread: its folder (so its name, `<folder>-codex`), its hooks and its rollout."""

        def __init__(self, name, transcript=True, home=None):
            self.name, self.cwd, self.home = f"{name}-codex", os.path.join(d, name), home
            os.makedirs(self.cwd)
            if home:
                os.makedirs(home, exist_ok=True)
            self.rollout = os.path.join(d, f"rollout-{name}.jsonl") if transcript else None
            if self.rollout:
                self.record("session_meta", top=True)

        def record(self, kind, top=False, **extra):
            line = {"timestamp": "2026-10-22T00:00:00.000Z"}
            if top:
                line.update(type=kind, payload={"id": self.name})
            else:
                line.update(type="event_msg", payload={"type": kind, **extra})
            with open(self.rollout, "a") as f:
                f.write(json.dumps(line) + "\n")

        def hook(self, event, cwd=None, rollout=None):
            payload = {"session_id": f"thread-{self.name}", "cwd": cwd or self.cwd}
            if rollout or self.rollout:
                payload["transcript_path"] = rollout or self.rollout
            return run("hook", "codex", event, payload=payload, cwd=cwd or self.cwd, home=self.home)

        def start_turn(self):
            self.record("task_started", turn_id="t")
            self.hook("user-prompt-submit")

        def send(self, body, *flags):
            return run("send", self.name, *flags, body)

        def status(self):
            """What the directory says the thread is: busy or idle."""
            sessions = json.loads(run("who", "--json"))["sessions"]
            return next((s["status"] for s in sessions if s["name"] == self.name), None)

    def queued(body=None):
        """How many queue commands carried `body`; without one, the bodies queued so far (for failure details)."""
        text = open(queue_log).read() if os.path.exists(queue_log) else ""
        if body is not None:
            return text.count(body)
        return [line for line in text.splitlines() if line and not line.startswith(("queue ", "<", "From "))]

    def queued_within(body, secs):
        deadline = time.monotonic() + secs
        while not queued(body) and time.monotonic() < deadline:
            time.sleep(0.05)
        return queued(body) > 0

    def homes():
        return open(home_log).read().splitlines() if os.path.exists(home_log) else []

    def attempts(t):
        """How many times `codex queue` ran for thread `t`, whether or not it took the mail."""
        text = open(attempt_log).read() if os.path.exists(attempt_log) else ""
        return text.splitlines().count(f"thread-{t.name}")

    def read(body, secs=5):
        with sqlite3.connect(os.path.join(env["REASON_NETWORK_HOME"], "network.db")) as db:
            deadline = time.monotonic() + secs
            while True:
                row = db.execute("SELECT read_at FROM messages WHERE body = ?", (body,)).fetchone()
                if (row and row[0] is not None) or time.monotonic() >= deadline:
                    return bool(row and row[0] is not None)
                time.sleep(0.05)

    def shown_once(t, body, event="post-tool-use"):
        out = t.hook(event)
        again = t.hook("post-tool-use")
        return body in out and body not in again, f"{event}: {out!r}; next: {again!r}"

    # Each scenario runs in its own thread against the one daemon, so the real waits overlap.

    def busy():
        t = Thread("busy")
        t.start_turn()
        t.send("busy message")
        run("who")  # a queue command, if one were started, finishes meanwhile
        ok, detail = shown_once(t, "busy message")
        check("busy: the next PostToolUse shows the message, once", ok and '"PostToolUse"' in detail, detail)
        check("busy: …and it is not queued as well", queued("busy message") == 0, queued())

    def idle():
        t = Thread("idle")
        t.start_turn()
        t.hook("post-tool-use")
        t.hook("stop")
        t.record("task_complete", turn_id="t")
        out = t.send("idle message")
        check("idle: the sender hears it is queued into Codex", "queued into the Codex session" in out, out)
        check("idle: woken through codex queue", queued_within("idle message", 5), queued())
        check("idle: the queue's success counts as delivered", read("idle message"))
        check("idle: …and no hook shows it again", t.hook("post-tool-use") == "")
        check("idle: run against the daemon's own CODEX_HOME", f"default thread-{t.name}" in homes(), homes())

    def ending():
        # Mail that lands between Stop and the turn's end in the rollout.
        t = Thread("ending")
        t.start_turn()
        t.hook("post-tool-use")
        t.hook("stop")
        t.send("ending message")
        time.sleep(0.5)
        t.record("task_complete", turn_id="t")
        check("turn ending: queued once the rollout records the end", queued_within("ending message", 10), queued())
        check("turn ending: …once", read("ending message") and queued("ending message") == 1, queued())

    def interrupted():
        t = Thread("interrupted")
        t.start_turn()
        t.hook("post-tool-use")
        check("interrupted: busy while the turn runs", t.status() == "busy", t.status())
        t.record("turn_aborted", turn_id="t", reason="interrupted")  # no Stop
        check("interrupted: idle once the rollout records it, with no Stop hook", t.status() == "idle", t.status())
        t.send("after interrupt")
        check("interrupted: new mail wakes through codex queue right away", queued_within("after interrupt", 10),
              queued())
        check("interrupted: …once, and no hook shows it again",
              read("after interrupt") and queued("after interrupt") == 1 and t.hook("post-tool-use") == "")

    def interrupted_pending():
        t = Thread("pending")
        t.start_turn()
        t.hook("post-tool-use")
        bodies = [f"waiting at interrupt {i}" for i in range(3)]
        for body in bodies:
            t.send(body)
        time.sleep(1)
        check("interrupted with mail waiting: held for the hook while the turn runs",
              all(queued(b) == 0 for b in bodies), queued())
        t.record("turn_aborted", turn_id="t", reason="interrupted")  # no Stop
        check("interrupted with mail waiting: queued within seconds of the interrupt",
              all(queued_within(b, 10) for b in bodies), queued())
        time.sleep(3)
        check("interrupted with mail waiting: each once, in one queue command",
              all(read(b) and queued(b) == 1 for b in bodies) and queued("--thread thread-pending-codex ") == 1,
              queued())
        check("interrupted with mail waiting: no hook shows it again", t.hook("post-tool-use") == "")

    def daemon(request):
        """One request straight over the daemon's socket, as a hook client sends it; returns its result."""
        with socket.socket(socket.AF_UNIX) as sock:
            sock.settimeout(30)
            sock.connect(os.path.join(env["REASON_NETWORK_HOME"], "network.sock"))
            sock.sendall((json.dumps({"id": 1, **request}) + "\n").encode())
            reply = json.loads(sock.makefile().readline())
        assert reply.get("ok"), reply
        return reply.get("result")

    def unconfirmed():
        # A PostToolUse showed the mail, and its confirmation comes only after the turn was interrupted: while it may
        # still come, the mail is left to that hook, not queued as well (which would show it twice).
        t = Thread("late")
        t.start_turn()
        t.hook("post-tool-use")
        t.send("confirmed late")
        shown = daemon({"op": "hook", "agent": "codex", "event": "tool", "session_id": f"thread-{t.name}",
                        "cwd": t.cwd, "transcript": t.rollout})
        t.record("turn_aborted", turn_id="t", reason="interrupted")  # no Stop
        time.sleep(6)
        daemon({"op": "delivered", "key": f"codex:thread-{t.name}", "ids": shown["ids"]})
        time.sleep(3)
        check("confirmed late: the hook showed it, and it is not queued as well",
              "confirmed late" in (shown["text"] or "") and read("confirmed late") and queued("confirmed late") == 0,
              (shown, queued()))
        # A PostToolUse took the mail but could not print it, so never confirms: queued once that is overdue (90 s).
        u = Thread("unconfirmed")
        u.start_turn()
        u.hook("post-tool-use")
        u.send("never confirmed")
        r, w = os.pipe()
        os.close(r)
        try:
            payload = {"session_id": f"thread-{u.name}", "cwd": u.cwd, "transcript_path": u.rollout}
            subprocess.run([BIN, "hook", "codex", "post-tool-use"], env=env, cwd=u.cwd, input=json.dumps(payload),
                           text=True, stdout=w, stderr=subprocess.DEVNULL, timeout=30)
        finally:
            os.close(w)
        u.record("turn_aborted", turn_id="t", reason="interrupted")  # no Stop
        time.sleep(6)
        check("never confirmed: not queued at the interrupt, while its confirmation may come",
              queued("never confirmed") == 0, queued())
        check("never confirmed: queued once that is overdue", queued_within("never confirmed", 100), queued())
        time.sleep(3)
        check("never confirmed: …once", read("never confirmed") and queued("never confirmed") == 1, queued())

    def no_rollout():
        # A thread whose hooks name no rollout (Codex has none for a remote thread store): as before, codex queue.
        t = Thread("norollout", transcript=False)
        t.hook("user-prompt-submit")
        t.hook("post-tool-use")
        check("no rollout known: busy as its hooks said", t.status() == "busy", t.status())
        t.send("no rollout message")
        check("no rollout known: woken through codex queue, as before", queued_within("no rollout message", 5),
              queued())

    def other_home():
        # #199: a thread from another CODEX_HOME is woken through that home's app-server.
        home = os.path.join(d, "codex-b")
        t = Thread("otherhome", home=home)
        t.start_turn()
        t.hook("stop")
        t.record("task_complete", turn_id="t")
        t.send("other home message")
        check("other CODEX_HOME: woken through codex queue", queued_within("other home message", 5), queued())
        check("other CODEX_HOME: …run against that home", f"{os.path.realpath(home)} thread-{t.name}" in homes(),
              homes())

    def offline(name, home=None):
        """A thread whose turn ended and whose session then ended (as `codex resume` makes it look): offline."""
        t = Thread(name, home=home)
        t.start_turn()
        t.hook("stop")
        t.record("task_complete", turn_id="t")
        t.hook("session-end")
        return t

    def resumed():
        # #197: mail for a thread seen within the day starts its turn when it is resumed; its hooks don't show it too.
        home = os.path.join(d, "codex-c")
        t = offline("resumed", home=home)
        out = t.send("while you were away")
        check("offline, seen recently: the sender hears it starts a turn now or on resume",
              "starts a turn now if Codex can load the thread, or else when the thread is resumed" in out, out)
        check("offline, seen recently: queued into the thread", queued_within("while you were away", 5), queued())
        check("offline, seen recently: …with Codex asked to load it", queued(f"--thread thread-{t.name} --resume ") == 1)
        check("offline, seen recently: …against its CODEX_HOME", f"{os.path.realpath(home)} thread-{t.name}" in homes(),
              homes())
        check("offline, seen recently: counts as delivered", read("while you were away"))
        start, prompt = t.hook("session-start"), t.hook("user-prompt-submit")
        check("offline, seen recently: no hook of the resumed turn shows it again",
              "while you were away" not in start + prompt + t.hook("post-tool-use") + t.hook("stop"), (start, prompt))
        check("offline, seen recently: queued once", queued("while you were away") == 1, queued())
        out = t.send("now that you're back")
        check("offline, seen recently: back online at its first turn", "queued into the Codex session" in out, out)

    def refused():
        # `codex queue` fails: the mail stays unread and the first hook of the resumed thread shows it, once.
        t = offline("refused")
        t.send("refuse this message")
        time.sleep(2)
        check("offline, codex queue fails: the mail stays unread", not read("refuse this message", secs=1))
        # From then on its mail waits for its hooks: no `codex queue` per message, and the sender hears it waits.
        out = t.send("after the refusal")
        time.sleep(2)
        check("offline, codex queue failed: the next message waits, and the sender hears so",
              out.count("queued: last seen") == 1 and "starts a turn" not in out, out)
        check("offline, codex queue failed: …with no codex queue run for it", attempts(t) == 1
              and queued("after the refusal") == 0, (attempts(t), queued()))
        start, again = t.hook("session-start"), t.hook("post-tool-use")
        check("offline, codex queue fails: SessionStart of the resumed thread shows both, once",
              "refuse this message" in start and "after the refusal" in start and "refuse" not in again, (start, again))

    def stale():
        # Seen more than a day ago: the mail waits for its next turn, and nothing is queued into Codex.
        t = offline("stale")
        with sqlite3.connect(os.path.join(env["REASON_NETWORK_HOME"], "network.db")) as db:
            db.execute("UPDATE sessions SET last_seen = last_seen - 25 * 3600000 WHERE key = ?",
                       (f"codex:thread-{t.name}",))
        out = t.send("stale message")
        fyi = offline("fyi-offline")
        fyi_out = fyi.send("offline FYI", "--fyi")
        time.sleep(2)
        check("offline over a day: the sender hears it waits", "queued: last seen 1d ago" in out, out)
        check("offline over a day, or an FYI: not queued into Codex",
              queued("stale message") == 0 and queued("offline FYI") == 0, (fyi_out, queued()))
        ok, detail = shown_once(t, "stale message", event="session-start")
        check("offline over a day: its next SessionStart shows it, once", ok, detail)

    def off_folder():
        # Its hooks last said the thread is in a folder that is off: its mail waits, nothing goes into Codex.
        t = offline("offfolder")
        t.hook("user-prompt-submit", cwd=off_dir)
        out = t.send("while in the off folder")
        time.sleep(2)
        check("offline in a folder that is off: the mail waits", "queued: last seen" in out, out)
        check("offline in a folder that is off: …with no codex queue run for it",
              attempts(t) == 0 and queued("while in the off folder") == 0, (attempts(t), queued()))
        ok, detail = shown_once(t, "while in the off folder", event="session-start")
        check("offline in a folder that is off: back in one that is on, SessionStart shows it, once", ok, detail)

    def failed():
        t = Thread("failed")
        t.start_turn()
        t.hook("post-tool-use")
        t.record("task_complete", turn_id="t", last_agent_message=None,
                 error={"message": "stream disconnected"})  # a failed turn: no Stop
        check("failed turn: idle once the rollout records it, with no Stop hook", t.status() == "idle", t.status())
        t.send("after failure")
        check("failed turn: mail wakes through codex queue right away", queued_within("after failure", 10), queued())

    def starting():
        # The next prompt's hook runs before Codex has written that turn's start: the rollout still ends with the
        # turn before, which says nothing of this one.
        t = Thread("starting")
        t.start_turn()
        t.hook("stop")
        t.record("task_complete", turn_id="t")
        check("turn starting: idle after Stop", t.status() == "idle", t.status())
        t.hook("user-prompt-submit")
        time.sleep(3)
        check("turn starting: busy before the rollout records its start", t.status() == "busy", t.status())
        t.record("task_started", turn_id="u")
        check("turn starting: busy once it does", t.status() == "busy", t.status())
        t.record("task_complete", turn_id="u", error={"message": "stream disconnected"})  # no Stop
        check("turn starting: idle once the rollout records its end", t.status() == "idle", t.status())

    def subagent():
        # A subagent's hooks run under its thread's session id and name the subagent's own rollout; no Stop hook runs
        # for an internal one.
        t = Thread("subagent")
        sub = os.path.join(d, "rollout-subagent-child.jsonl")

        def record(kind):
            with open(sub, "a") as f:
                f.write(json.dumps({"type": "event_msg", "payload": {"type": kind, "turn_id": "s"}}) + "\n")

        t.start_turn()
        record("task_started")
        t.hook("post-tool-use", rollout=sub)
        record("task_complete")
        check("subagent done: busy while the turn that started it runs", t.status() == "busy", t.status())
        t.hook("post-tool-use")
        t.hook("stop")
        t.record("task_complete", turn_id="t")
        check("subagent: idle after Stop", t.status() == "idle", t.status())
        # One still at work after the thread's own turn ended.
        record("task_started")
        t.hook("post-tool-use", rollout=sub)
        check("subagent after the turn: busy while it runs", t.status() == "busy", t.status())
        record("task_complete")
        check("subagent after the turn: idle once its rollout records the end", t.status() == "idle", t.status())

    def continued():
        # Stop hands over mail (decision: block), so the turn goes on; mail for it still waits for the hook.
        t = Thread("continued")
        t.start_turn()
        t.hook("post-tool-use")
        t.send("first message")
        out = t.hook("stop")
        check("continued: Stop shows the first message as a block", "first message" in out and '"block"' in out, out)
        t.send("second message")
        time.sleep(3)
        check("continued: the second message is not queued while the turn goes on", queued("second message") == 0,
              queued())
        ok, detail = shown_once(t, "second message")
        check("continued: the next PostToolUse shows the second message, once", ok, detail)

    def long_call():
        # One tool call runs past two minutes (a long build); mail arrives during it.
        t = Thread("longcall")
        t.start_turn()
        t.hook("post-tool-use")
        time.sleep(LONG)
        check("long tool call: still busy, with no hook since it began", t.status() == "busy", t.status())
        t.send("during the long call")
        time.sleep(3)
        check("long tool call: mail during it is not queued behind the turn", queued("during the long call") == 0,
              queued())
        ok, detail = shown_once(t, "during the long call")
        check("long tool call: the PostToolUse after it shows the mail, once", ok, detail)

    def long_gap():
        # Mail arrives just after a tool call; the next one comes more than two minutes later (long thinking).
        t = Thread("longgap")
        t.start_turn()
        t.hook("post-tool-use")
        t.send("early in the gap")
        time.sleep(LONG)
        check("long gap: mail is still waiting for the hook, not queued", queued("early in the gap") == 0, queued())
        ok, detail = shown_once(t, "early in the gap")
        check("long gap: the next PostToolUse shows it, once", ok, detail)

    def long_turn():
        # A turn with many short tool calls, longer than any bound: every message arrives at the next tool call.
        t = Thread("longturn")
        t.start_turn()
        started, sent, missed = time.monotonic(), 0, []
        while time.monotonic() - started < LONG:
            body = f"long turn message {sent}"
            t.send(body)
            sent += 1
            time.sleep(10)
            out = t.hook("post-tool-use")
            if body not in out:
                missed.append((body, out))
            time.sleep(10)
            t.hook("post-tool-use")
        check(f"long turn: all {sent} messages arrived at the next PostToolUse", not missed, missed)
        check("long turn: none queued", queued("long turn message") == 0, queued())

    try:
        run("init", "codex-test", "--as", "alex", "--no-setup")
        os.makedirs(off_dir)
        run("folder", off_dir, "off")

        # FYI mail never wakes: it waits for check_inbox (or a pause).
        fyi = Thread("fyi")
        fyi.start_turn()
        cx = subprocess.Popen([BIN, "mcp"], env=env, cwd=fyi.cwd, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                              stderr=subprocess.DEVNULL, text=True)
        try:
            def rpc(request):
                cx.stdin.write(json.dumps(request) + "\n")
                cx.stdin.flush()
                if "id" not in request:
                    return None
                responses = queue.Queue()

                def receive():
                    while line := cx.stdout.readline():
                        response = json.loads(line)
                        if response.get("id") == request["id"]:
                            responses.put(response)
                            return

                threading.Thread(target=receive, daemon=True).start()
                return responses.get(timeout=10)

            rpc({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
                "protocolVersion": "2025-06-18", "capabilities": {},
                "clientInfo": {"name": "codex-mcp-client", "version": "1"}}})
            rpc({"jsonrpc": "2.0", "method": "notifications/initialized"})
            out = fyi.send("polled FYI", "--fyi")
            check("fyi: queued as FYI", "queued as FYI" in out, out)
            check("fyi: not shown at PostToolUse", fyi.hook("post-tool-use") == "")
            response = rpc({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {
                "name": "check_inbox", "arguments": {}, "_meta": {"sessionId": f"thread-{fyi.name}"}}})
            check("fyi: check_inbox returns it", "polled FYI" in json.dumps(response), response)
            check("fyi: never queued", queued("polled FYI") == 0, queued())
        finally:
            cx.kill()
            cx.wait()

        scenarios = [busy, idle, ending, interrupted, interrupted_pending, unconfirmed, failed, starting, subagent,
                     continued, no_rollout, other_home, resumed, refused, off_folder, stale, long_call, long_gap,
                     long_turn]
        print(f"Running {len(scenarios)} scenarios at once; the long ones wait {LONG} seconds", flush=True)
        threads = [threading.Thread(target=s) for s in scenarios]
        for th in threads:
            th.start()
        for th in threads:
            th.join()

        # A daemon restart while mail waits for a running turn: the next PostToolUse still shows it, once.
        r = Thread("restart")
        r.start_turn()
        r.hook("post-tool-use")
        r.send("across a restart")
        run("stop")
        ok, detail = shown_once(r, "across a restart")
        check("restart: mail waiting for a running turn reaches the next PostToolUse", ok, detail)
        check("restart: …and is not queued", queued("across a restart") == 0, queued())
    finally:
        run("stop")

    failed_count = results.count(False)
    print(f"\n{len(results) - failed_count}/{len(results)} passed")
    sys.exit(1 if failed_count else 0)
