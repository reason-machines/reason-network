//! `mcp --no-register` keeps the agent out of the team's directory, and its tools still work.
#![cfg(unix)]
use serde_json::{Value, json};
use std::{
    fs,
    io::{BufRead, BufReader, Write},
    path::{Path, PathBuf},
    process::{Child, ChildStdin, Command, Stdio},
    sync::mpsc,
    time::{Duration, Instant},
};
struct Home(PathBuf);
impl Drop for Home {
    fn drop(&mut self) {
        let _ = reason_network(&self.0).arg("stop").output();
        let _ = fs::remove_dir_all(&self.0);
    }
}
struct Running(Child);
impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}
/// The binary, keeping its state in `home` and starting no service, updater, tray or mDNS. With nothing of the
/// environment the tests run in: no agent's session, no `CLAUDE_CONFIG_DIR` (whose registry lists the real Claude Code
/// sessions of whoever runs them), and on its `PATH` only `git` and `ps` (see [`tools`]), so no agent's CLI either.
fn reason_network(home: &Path) -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_reason-network"));
    c.env_clear()
        .env("HOME", home)
        .env("REASON_NETWORK_HOME", home)
        .env("PATH", home.join("bin"))
        .env("REASON_NETWORK_NO_UPDATE", "1")
        .env("REASON_NETWORK_NO_TRAY", "1")
        .env("REASON_NETWORK_NO_MDNS", "1")
        .env("REASON_NETWORK_NO_SERVICE", "1");
    c
}
/// `home/bin`, with the `git` and `ps` of whoever runs the tests and nothing else: the daemon asks git for a folder's
/// repository, and a hook asks `ps` which process its agent is.
fn tools(home: &Path) {
    let bin = home.join("bin");
    fs::create_dir_all(&bin).unwrap();
    for tool in ["git", "ps"] {
        let found = Command::new("sh").args(["-c", &format!("command -v {tool}")]).output().unwrap();
        let real = String::from_utf8(found.stdout).unwrap();
        assert!(!real.trim().is_empty(), "no {tool} to run the tests with");
        let script = bin.join(tool);
        fs::write(&script, format!("#!/bin/sh\nexec {} \"$@\"\n", real.trim())).unwrap();
        fs::set_permissions(&script, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    }
}
fn run(home: &Path, args: &[&str]) -> String {
    let out = reason_network(home).args(args).output().unwrap();
    assert!(out.status.success(), "{args:?}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout).into_owned()
}
/// Every session in the team's directory, offline ones too, as `who --json --all` gives them.
fn sessions(home: &Path) -> Vec<Value> {
    let who: Value = serde_json::from_str(&run(home, &["who", "--json", "--all"])).unwrap();
    who["sessions"].as_array().unwrap().clone()
}
/// Every session's address in the team's directory, in order.
fn directory(home: &Path) -> Vec<String> {
    let mut all: Vec<String> = sessions(home).iter().map(|s| s["address"].as_str().unwrap().to_string()).collect();
    all.sort();
    all
}
/// A Codex hook of this test's process in `folder`, as `setup` installs them: what it printed for the agent.
fn codex_hook(home: &Path, folder: &Path, event: &str, session: &str) -> String {
    let mut hook = reason_network(home);
    let out = hook.args(["hook", "codex", event, "--session", session]).current_dir(folder).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout).into_owned()
}
/// An MCP server for a Codex client, started with `args` (and `env`) in `folder`.
struct Mcp {
    _server: Running,
    stdin: ChildStdin,
    replies: mpsc::Receiver<Value>,
    instructions: String,
}
impl Mcp {
    fn start(home: &Path, folder: &Path, args: &[&str], env: &[(&str, &str)]) -> Mcp {
        Self::start_as("codex-mcp-client", home, folder, args, env)
    }
    fn start_as(client: &str, home: &Path, folder: &Path, args: &[&str], env: &[(&str, &str)]) -> Mcp {
        let mut server = reason_network(home);
        server.arg("mcp").args(args).envs(env.iter().copied()).current_dir(folder);
        let mut server =
            Running(server.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().unwrap());
        let stdin = server.0.stdin.take().unwrap();
        let stdout = server.0.stdout.take().unwrap();
        let (tx, replies) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                let _ = tx.send(serde_json::from_str(&line).unwrap());
            }
        });
        let mut mcp = Mcp { _server: server, stdin, replies, instructions: String::new() };
        let client = json!({"name": client, "version": "1"});
        let init = json!({"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": client});
        let reply = mcp.request(1, "initialize", init);
        mcp.instructions = reply["result"]["instructions"].as_str().unwrap_or_default().to_string();
        writeln!(mcp.stdin, "{}", json!({"jsonrpc": "2.0", "method": "notifications/initialized"})).unwrap();
        mcp
    }
    fn request(&mut self, id: u64, method: &str, params: Value) -> Value {
        self.start_call(id, method, params);
        self.reply(id)
    }
    fn start_call(&mut self, id: u64, method: &str, params: Value) {
        writeln!(self.stdin, "{}", json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params})).unwrap();
    }
    fn start_tool(&mut self, id: u64, tool: &str, arguments: Value) {
        self.start_call(id, "tools/call", json!({"name": tool, "arguments": arguments}));
    }
    fn tool_text(reply: &Value) -> String {
        reply["result"]["content"][0]["text"].as_str().unwrap().to_string()
    }
    fn reply(&mut self, id: u64) -> Value {
        loop {
            let reply = self.replies.recv_timeout(Duration::from_secs(20)).expect("no reply from the MCP server");
            if reply["id"] == id {
                return reply;
            }
        }
    }
    fn call(&mut self, id: u64, tool: &str, arguments: Value) -> String {
        Self::tool_text(&self.request(id, "tools/call", json!({"name": tool, "arguments": arguments})))
    }
    /// The id of the one message a send_message call sent.
    fn send(&mut self, id: u64, to: &str, message: &str) -> String {
        let sent = self.call(id, "send_message", json!({"to": to, "message": message}));
        sent.lines().find_map(|l| l.strip_prefix("message id ")).expect(&sent).trim().to_string()
    }
}
/// A team of one (alice), with `alice/role` standing in for a long-lived session to message.
fn team(name: &str) -> (Home, PathBuf) {
    team_after(name, |_| {})
}
/// [`team`], with `prepare` run in its home before its daemon starts.
fn team_after(name: &str, prepare: impl FnOnce(&Path)) -> (Home, PathBuf) {
    let home = Home(std::env::temp_dir().join(format!("rn-no-register-{name}-{}", std::process::id())));
    let folder = home.0.join("task");
    fs::create_dir_all(&folder).unwrap();
    tools(&home.0);
    prepare(&home.0);
    run(&home.0, &["init", "team", "--as", "alice", "--no-setup"]);
    run(&home.0, &["listen", "--as", "role", "--wait", "0"]);
    (home, folder)
}

#[test]
fn no_register_lists_sends_and_reads_without_a_session_of_its_own() {
    for (case, args, env) in
        [("flag", &["--no-register"][..], &[][..]), ("env", &[], &[("REASON_NETWORK_NO_REGISTER", "1")])]
    {
        let (home, folder) = team(case);
        let mut mcp = Mcp::start(&home.0, &folder, args, env);
        assert!(mcp.instructions.contains("--no-register"), "{case}");
        let list = mcp.call(2, "list_team", json!({}));
        assert!(list.contains("role") && !list.contains("← you"), "{case}: {list}");
        assert_eq!(directory(&home.0), ["alice/role"], "{case}: list_team registered nothing");
        let sent = mcp.send(3, "alice/role", "hello from a task");
        let got = run(&home.0, &["listen", "--as", "role", "--wait", "0"]);
        assert!(got.contains("from=\"alice/tasks\"") && got.contains("hello from a task"), "{case}: {got}");
        // An agent's message, not one the person typed: no group sends.
        assert!(got.contains("From another of your user's agents, not typed by your user: "), "{case}: {got}");
        let group = mcp.call(4, "send_message", json!({"to": "alice/*", "message": "everyone"}));
        assert!(group.contains("not a group"), "{case}: {group}");
        run(&home.0, &["send", "--from", "alice/role", "--reply-to", &sent, "alice/tasks", "the reply"]);
        let inbox = mcp.call(5, "check_inbox", json!({}));
        assert!(inbox.contains("the reply") && inbox.contains("from=\"alice/role\""), "{case}: {inbox}");
        // The one shared mailbox is all there is: no session named after this agent or its folder.
        assert_eq!(directory(&home.0), ["alice/role", "alice/tasks"], "{case}");
    }
}

#[test]
fn by_default_the_agent_is_a_session_of_its_own() {
    let (home, folder) = team("default");
    let mut mcp = Mcp::start(&home.0, &folder, &[], &[]);
    assert!(!mcp.instructions.contains("--no-register"));
    let list = mcp.call(2, "list_team", json!({}));
    assert!(list.contains("← you"), "{list}");
    let sessions = directory(&home.0);
    assert!(sessions.iter().any(|s| s.ends_with("-codex")), "{sessions:?}");
    mcp.call(3, "send_message", json!({"to": "alice/role", "message": "hello"}));
    let got = run(&home.0, &["listen", "--as", "role", "--wait", "0"]);
    assert!(got.contains("-codex\"") && !got.contains("alice/tasks"), "{got}");
}

/// Agents sharing the mailbox each read only the replies to what they sent, and one giving up on a wait ends no other's.
#[test]
fn no_register_agents_get_only_their_own_replies() {
    let (home, folder) = team("shared");
    let mut a = Mcp::start(&home.0, &folder, &["--no-register"], &[]);
    let mut b = Mcp::start(&home.0, &folder, &["--no-register"], &[]);
    let to_a = a.send(2, "alice/role", "from a");
    let to_b = b.send(2, "alice/role", "from b");
    // Mail to the mailbox that answers neither is left for `listen --as tasks`.
    run(&home.0, &["send", "--from", "alice/role", "alice/tasks", "for nobody"]);
    a.start_tool(3, "check_inbox", json!({"wait_secs": 20}));
    b.start_tool(3, "check_inbox", json!({"wait_secs": 20}));
    std::thread::sleep(Duration::from_millis(500));
    run(&home.0, &["send", "--from", "alice/role", "--reply-to", &to_b, "alice/tasks", "reply for b"]);
    run(&home.0, &["send", "--from", "alice/role", "--reply-to", &to_a, "alice/tasks", "reply for a"]);
    let (got_a, got_b) = (Mcp::tool_text(&a.reply(3)), Mcp::tool_text(&b.reply(3)));
    assert!(got_a.contains("reply for a") && !got_a.contains("reply for b") && !got_a.contains("nobody"), "{got_a}");
    assert!(got_b.contains("reply for b") && !got_b.contains("reply for a") && !got_b.contains("nobody"), "{got_b}");
    assert_eq!(a.call(4, "check_inbox", json!({})), "No messages.");
    let left = run(&home.0, &["listen", "--as", "tasks", "--wait", "0"]);
    assert!(left.contains("for nobody") && !left.contains("reply for"), "{left}");

    // A cancels its wait; B's goes on to its end.
    a.start_tool(5, "check_inbox", json!({"wait_secs": 20}));
    b.start_tool(5, "check_inbox", json!({"wait_secs": 3}));
    std::thread::sleep(Duration::from_millis(500));
    let started = Instant::now();
    let cancel = json!({"jsonrpc": "2.0", "method": "notifications/cancelled", "params": {"requestId": 5}});
    writeln!(a.stdin, "{cancel}").unwrap();
    assert_eq!(Mcp::tool_text(&b.reply(5)), "No messages.");
    assert!(started.elapsed() > Duration::from_secs(2), "B's wait ended with A's: {:?}", started.elapsed());

    // Its answer couldn't tell one such agent from another: ask_user is off.
    let tools = a.request(6, "tools/list", json!({}));
    assert!(!tools.to_string().contains("\"ask_user\""), "{tools}");
    let asked = a.request(7, "tools/call", json!({"name": "ask_user", "arguments": {"question": "Proceed?"}}));
    assert_eq!(asked["result"]["isError"], true, "{asked}");
}

/// A --no-register agent waiting in check_inbox takes only the replies to what it sent: other mail to the mailbox
/// isn't reported as delivered to a waiting session, and stays for `listen --as tasks`.
#[test]
fn no_register_waits_leave_other_mail_queued_not_delivered() {
    let (home, folder) = team("queued");
    let mut a = Mcp::start(&home.0, &folder, &["--no-register"], &[]);
    let to_a = a.send(2, "alice/role", "from a");
    a.start_tool(3, "check_inbox", json!({"wait_secs": 20}));
    std::thread::sleep(Duration::from_millis(500));
    let sent = run(&home.0, &["send", "--from", "alice/role", "alice/tasks", "for nobody"]);
    assert!(sent.contains("alice/tasks: queued") && !sent.contains("delivered"), "{sent}");
    // The agent is still waiting: that mail wasn't its to take.
    assert!(a.replies.recv_timeout(Duration::from_secs(2)).is_err(), "the wait ended on mail that wasn't a reply");
    // Nor is it told to go and read it.
    let mut b = Mcp::start(&home.0, &folder, &["--no-register"], &[]);
    let to_b = b.call(2, "send_message", json!({"to": "alice/role", "message": "from b"}));
    assert!(!to_b.contains("unread message"), "{to_b}");
    run(&home.0, &["send", "--from", "alice/role", "--reply-to", &to_a, "alice/tasks", "reply for a"]);
    let got = Mcp::tool_text(&a.reply(3));
    assert!(got.contains("reply for a") && !got.contains("for nobody"), "{got}");
    let left = run(&home.0, &["listen", "--as", "tasks", "--wait", "0"]);
    assert!(left.contains("for nobody") && !left.contains("reply for a"), "{left}");
}

/// A session whose hooks said its folder is off gets nothing from a shared --no-register server either.
#[test]
fn no_register_keeps_a_session_in_an_off_folder_off() {
    let (home, folder) = team("off");
    let off = home.0.join("private");
    fs::create_dir_all(&off).unwrap();
    run(&home.0, &["folder", off.to_str().unwrap(), "off"]);
    let mut hook = reason_network(&home.0);
    hook.args(["hook", "codex", "user-prompt-submit", "--session", "blocked"]).current_dir(&off);
    assert!(hook.output().unwrap().status.success());
    let mut mcp = Mcp::start(&home.0, &folder, &["--no-register"], &[]);
    let meta = json!({"sessionId": "blocked"});
    for (id, tool, args) in [
        (2, "list_team", json!({})),
        (3, "send_message", json!({"to": "alice/role", "message": "leak"})),
        (4, "check_inbox", json!({})),
    ] {
        let r = mcp.request(id, "tools/call", json!({"name": tool, "arguments": args, "_meta": meta}));
        assert_eq!(r["result"]["isError"], true, "{tool}: {r}");
        assert!(Mcp::tool_text(&r).contains("turned Reason Network off"), "{tool}: {r}");
    }
    let got = run(&home.0, &["listen", "--as", "role", "--wait", "0"]);
    assert!(!got.contains("leak"), "{got}");
    // Another session of the same server, in a folder that is on, still works.
    let ok =
        mcp.request(5, "tools/call", json!({"name": "list_team", "arguments": {}, "_meta": {"sessionId": "fine"}}));
    assert_ne!(ok["result"]["isError"], true, "{ok}");
}

/// The reply a recipient is told to send reaches the agent that asked, and an idempotency key two such agents happen to
/// share sends two messages, each answered to its own sender.
#[test]
fn no_register_replies_sent_as_instructed_reach_the_asker() {
    let (home, folder) = team("instructed");
    let mut a = Mcp::start(&home.0, &folder, &["--no-register"], &[]);
    let mut b = Mcp::start(&home.0, &folder, &["--no-register"], &[]);
    let args = json!({"to": "alice/role", "message": "same request", "idempotency_key": "request-1"});
    let ids: Vec<String> = [&mut a, &mut b]
        .into_iter()
        .map(|m| {
            let sent = m.call(2, "send_message", args.clone());
            assert!(sent.contains("Sent from alice/tasks"), "{sent}");
            sent.lines().find_map(|l| l.strip_prefix("message id ")).expect(&sent).trim().to_string()
        })
        .collect();
    assert_ne!(ids[0], ids[1], "one agent's key answered for the other");
    let got = run(&home.0, &["listen", "--as", "role", "--wait", "0"]);
    // The command the recipient is told to run, as it says it.
    let line = got.lines().find_map(|l| l.split_once("Reply if useful: ").map(|(_, c)| c)).expect(&got);
    let command = line.strip_suffix("\"<reply>\"").expect(line);
    let words: Vec<&str> = command.split_whitespace().skip(1).collect();
    assert!(words.contains(&"--reply-to"), "{line}");
    run(&home.0, &[&words[..], &["the reply"]].concat());
    // It answers the last message listed: B's.
    let got_b = b.call(3, "check_inbox", json!({"wait_secs": 5}));
    assert!(got_b.contains("the reply"), "{got_b}");
    assert_eq!(a.call(3, "check_inbox", json!({})), "No messages.");
}

/// An agent known only by its hooks (Gemini) gives its MCP server no session id: its process's off-folder session is
/// still refused.
#[test]
fn no_register_keeps_a_hook_known_session_in_an_off_folder_off() {
    let (home, folder) = team("hooks-off");
    let off = home.0.join("private");
    fs::create_dir_all(&off).unwrap();
    run(&home.0, &["folder", off.to_str().unwrap(), "off"]);
    // The hook and the MCP server are both this test's children: one agent process.
    let mut hook = reason_network(&home.0);
    hook.args(["hook", "gemini", "user-prompt-submit"]).current_dir(&off).stdin(Stdio::piped());
    let mut hook = hook.spawn().unwrap();
    let input = json!({"session_id": "g1", "cwd": off.to_str().unwrap()});
    writeln!(hook.stdin.take().unwrap(), "{input}").unwrap();
    assert!(hook.wait().unwrap().success());
    let mut mcp = Mcp::start_as("gemini-cli-mcp-client", &home.0, &folder, &["--no-register"], &[]);
    for (id, tool, args) in
        [(2, "list_team", json!({})), (3, "send_message", json!({"to": "alice/role", "message": "leak"}))]
    {
        let r = mcp.request(id, "tools/call", json!({"name": tool, "arguments": args}));
        assert_eq!(r["result"]["isError"], true, "{tool}: {r}");
        assert!(Mcp::tool_text(&r).contains("turned Reason Network off"), "{tool}: {r}");
    }
    let got = run(&home.0, &["listen", "--as", "role", "--wait", "0"]);
    assert!(!got.contains("leak"), "{got}");
}

/// Two rounds, each side doing just what it is told: the asker's follow-up goes by its own send_message, so the answer
/// to that comes back to it too.
#[test]
fn no_register_follow_ups_sent_as_instructed_get_their_replies() {
    let (home, folder) = team("two-rounds");
    let mut a = Mcp::start(&home.0, &folder, &["--no-register"], &[]);
    let reply_as_told = |home: &Path, text: &str| {
        let got = run(home, &["listen", "--as", "role", "--wait", "0"]);
        let line = got.lines().find_map(|l| l.split_once("Reply if useful: ").map(|(_, c)| c)).expect(&got);
        let words: Vec<&str> = line.strip_suffix("\"<reply>\"").expect(line).split_whitespace().skip(1).collect();
        run(home, &[&words[..], &[text]].concat());
    };
    a.send(2, "alice/role", "first question");
    reply_as_told(&home.0, "first answer");
    let got = a.call(3, "check_inbox", json!({"wait_secs": 5}));
    assert!(got.contains("first answer"), "{got}");
    // What the asker is told to do: its own tool, to the one that answered.
    let told = got.lines().find_map(|l| l.split_once("Reply if useful with ").map(|(_, t)| t)).expect(&got);
    assert!(told.starts_with("mcp__reason_network__send_message"), "{told}");
    let to = told.split_once(" to \"").and_then(|(_, t)| t.split_once('"')).map(|(t, _)| t).expect(told);
    a.send(4, to, "follow-up");
    reply_as_told(&home.0, "second answer");
    let got = a.call(5, "check_inbox", json!({"wait_secs": 5}));
    assert!(got.contains("second answer"), "{got}");
}

/// A conversation in a folder that is off, then a new one in the same agent process in a folder that is on, with no
/// end hook between (Command Code has none): the new one isn't refused for the old one.
#[test]
fn no_register_lets_a_new_conversation_past_an_old_off_one() {
    let (home, folder) = team("hooks-replaced");
    let off = home.0.join("private");
    fs::create_dir_all(&off).unwrap();
    run(&home.0, &["folder", off.to_str().unwrap(), "off"]);
    for (session, dir) in [("g1", &off), ("g2", &folder)] {
        let mut hook = reason_network(&home.0);
        hook.args(["hook", "gemini", "user-prompt-submit"]).current_dir(dir).stdin(Stdio::piped());
        let mut hook = hook.spawn().unwrap();
        let input = json!({"session_id": session, "cwd": dir.to_str().unwrap()});
        writeln!(hook.stdin.take().unwrap(), "{input}").unwrap();
        assert!(hook.wait().unwrap().success());
    }
    let mut mcp = Mcp::start_as("gemini-cli-mcp-client", &home.0, &folder, &["--no-register"], &[]);
    let r = mcp.request(2, "tools/call", json!({"name": "list_team", "arguments": {}}));
    assert_ne!(r["result"]["isError"], true, "{r}");
}

/// An agent `setup` gave our hooks: its hooks register its session by themselves. With its MCP server on
/// `--no-register` they register none, and the one a hook made before the server said so is gone, offline list too.
#[test]
fn no_register_keeps_the_sessions_of_the_agents_hooks_out_of_the_directory() {
    let (home, folder) = team("hooks-listed");
    // The hook and the MCP server are both this test's children: one agent process.
    let intro = codex_hook(&home.0, &folder, "session-start", "early");
    assert!(intro.contains("you are alice/task-codex"), "{intro}");
    assert_eq!(directory(&home.0), ["alice/role", "alice/task-codex"]);
    let mut mcp = Mcp::start(&home.0, &folder, &["--no-register"], &[]);
    let list = mcp.call(2, "list_team", json!({}));
    assert!(!list.contains("task-codex"), "{list}");
    assert_eq!(directory(&home.0), ["alice/role"]);
    // Its later hooks, in that conversation and in a new one: no session, and nothing said to the agent of one.
    for (event, session) in [("user-prompt-submit", "early"), ("session-start", "late"), ("stop", "late")] {
        assert_eq!(codex_hook(&home.0, &folder, event, session), "", "{event} {session}");
    }
    assert_eq!(directory(&home.0), ["alice/role"]);
    // One identity: what it sends comes from the mailbox, and that is all that joined the directory.
    mcp.send(3, "alice/role", "hello from a task");
    let got = run(&home.0, &["listen", "--as", "role", "--wait", "0"]);
    assert!(got.contains("from=\"alice/tasks\""), "{got}");
    assert_eq!(directory(&home.0), ["alice/role", "alice/tasks"]);
    // Another agent's hooks are that agent's: listed as ever.
    let mut hook = reason_network(&home.0);
    hook.args(["hook", "cursor", "session-start", "--session", "c1"]).current_dir(&folder);
    assert!(hook.output().unwrap().status.success());
    assert_eq!(directory(&home.0), ["alice/role", "alice/task-cursor", "alice/tasks"]);
}

/// Claude Code set up with Reason Network: the daemon lists every session in Claude Code's registry. Not the one whose
/// MCP server runs with `--no-register`, which is also where a scheduled Claude Code task's numbered session came from.
#[test]
fn no_register_keeps_a_claude_code_session_in_its_registry_out_of_the_directory() {
    let (home, folder) = team_after("registry", |home| {
        let wired = json!({"mcpServers": {"reason-network": {"command": "reason-network", "args": ["mcp"]}}});
        fs::write(home.join(".claude.json"), wired.to_string()).unwrap();
        fs::create_dir_all(home.join(".claude/sessions")).unwrap();
    });
    // This test's process stands in for Claude Code's: alive, and the parent of the MCP server.
    let me = std::process::id();
    let entry = json!({"pid": me, "sessionId": "c1", "cwd": folder, "name": "nightly", "nameSource": "user"});
    fs::write(home.0.join(format!(".claude/sessions/{me}.json")), entry.to_string()).unwrap();
    assert_eq!(directory(&home.0), ["alice/nightly", "alice/role"], "the registry's session is listed by default");
    let env = [("CLAUDE_CODE_SESSION_ID", "c1")];
    let mut mcp = Mcp::start_as("claude-code", &home.0, &folder, &["--no-register"], &env);
    let list = mcp.call(2, "list_team", json!({}));
    assert!(list.contains("role") && !list.contains("nightly"), "{list}");
    assert_eq!(directory(&home.0), ["alice/role"]);
    // After `/clear` its process is in another conversation: still not listed.
    let entry = json!({"pid": me, "sessionId": "c2", "cwd": folder, "name": "nightly-2", "nameSource": "user"});
    fs::write(home.0.join(format!(".claude/sessions/{me}.json")), entry.to_string()).unwrap();
    assert_eq!(directory(&home.0), ["alice/role"]);
    mcp.send(3, "alice/role", "hello from a task");
    assert_eq!(directory(&home.0), ["alice/role", "alice/tasks"]);
}

/// Which session a call comes from is what the client says (`_meta`), never what the model says: a `session_id`
/// argument doesn't get a session in a folder that is off past it. The argument is Antigravity's alone, and there only
/// for a conversation its hooks made known.
#[test]
fn no_register_takes_no_session_id_from_the_model_past_a_folder_that_is_off() {
    let (home, folder) = team("argument");
    let off = home.0.join("private");
    fs::create_dir_all(&off).unwrap();
    run(&home.0, &["folder", off.to_str().unwrap(), "off"]);
    codex_hook(&home.0, &off, "user-prompt-submit", "blocked");
    let mut mcp = Mcp::start(&home.0, &folder, &["--no-register"], &[]);
    let meta = json!({"sessionId": "blocked"});
    for (id, tool, args) in [
        (2, "list_team", json!({"session_id": "x"})),
        (3, "send_message", json!({"to": "alice/role", "message": "leak", "session_id": "x"})),
        (4, "check_inbox", json!({"session_id": "x"})),
        (5, "message_status", json!({"ids": ["01ARZ3NDEKTSV4RRFFQ69G5FAV"], "session_id": "x"})),
    ] {
        let r = mcp.request(id, "tools/call", json!({"name": tool, "arguments": args, "_meta": meta}));
        assert_eq!(r["result"]["isError"], true, "{tool}: {r}");
        assert!(Mcp::tool_text(&r).contains("turned Reason Network off"), "{tool}: {r}");
    }
    // Nor does naming the off session get a session in a folder that is on refused.
    let fine = json!({"name": "list_team", "arguments": {"session_id": "blocked"}, "_meta": {"sessionId": "fine"}});
    assert_ne!(mcp.request(6, "tools/call", fine)["result"]["isError"], true);
    // Antigravity: an id its hooks never registered is no conversation of its own.
    let mut antigravity = Mcp::start_as("antigravity-client", &home.0, &folder, &["--no-register"], &[]);
    for (id, tool, args) in [
        (2, "list_team", json!({"session_id": "unknown"})),
        (3, "send_message", json!({"to": "alice/role", "message": "leak", "session_id": "unknown"})),
    ] {
        let r = antigravity.request(id, "tools/call", json!({"name": tool, "arguments": args}));
        assert_eq!(r["result"]["isError"], true, "{tool}: {r}");
        assert!(Mcp::tool_text(&r).contains("Antigravity conversation is not identified"), "{tool}: {r}");
    }
    let got = run(&home.0, &["listen", "--as", "role", "--wait", "0"]);
    assert!(!got.contains("leak"), "{got}");
    assert_eq!(directory(&home.0), ["alice/role"]);
}

/// Agents in different repositories send from the one mailbox: each message names the repository of the agent that
/// sent it, whichever of them used the mailbox first, and the mailbox itself names none.
#[test]
fn no_register_messages_name_the_repository_of_the_agent_that_sent_them() {
    let (home, _) = team("repos");
    let checkout = |name: &str| {
        let dir = home.0.join(name);
        fs::create_dir_all(&dir).unwrap();
        let url = format!("git@github.com:acme/{name}.git");
        for args in [&["init", "-q"][..], &["remote", "add", "origin", &url]] {
            assert!(Command::new("git").args(args).current_dir(&dir).status().unwrap().success());
        }
        dir
    };
    let (web, billing) = (checkout("web"), checkout("billing"));
    let mut a = Mcp::start(&home.0, &web, &["--no-register"], &[]);
    a.send(2, "alice/role", "from web");
    let got = run(&home.0, &["listen", "--as", "role", "--wait", "0"]);
    assert!(got.contains("repo=\"acme/web\""), "{got}");
    let mut b = Mcp::start(&home.0, &billing, &["--no-register"], &[]);
    b.send(2, "alice/role", "from billing");
    let got = run(&home.0, &["listen", "--as", "role", "--wait", "0"]);
    assert!(got.contains("repo=\"acme/billing\"") && !got.contains("acme/web"), "{got}");
    a.send(3, "alice/role", "from web again");
    let got = run(&home.0, &["listen", "--as", "role", "--wait", "0"]);
    assert!(got.contains("repo=\"acme/web\"") && !got.contains("acme/billing"), "{got}");
    let all = sessions(&home.0);
    let tasks = all.iter().find(|s| s["address"] == "alice/tasks").expect("the mailbox");
    assert!(tasks["repo"].is_null(), "{tasks}");
}

/// One MCP server for all of an agent's sessions (Codex's) is started in the folder of one of them. A message names
/// the repository of the session that sent it, the one the client says the call comes from, by the folder that
/// session's hooks said: not the folder the server was started in. A session whose folder nobody said names none.
#[test]
fn no_register_names_the_repository_of_the_session_that_called_a_shared_server() {
    let (home, _) = team("shared-server");
    let checkout = |name: &str| {
        let dir = home.0.join(name);
        fs::create_dir_all(&dir).unwrap();
        let url = format!("git@github.com:acme/{name}.git");
        for args in [&["init", "-q"][..], &["remote", "add", "origin", &url]] {
            assert!(Command::new("git").args(args).current_dir(&dir).status().unwrap().success());
        }
        dir
    };
    let (web, accounting, billing) = (checkout("web"), checkout("accounting"), checkout("billing"));
    // One thread's hook fires before the server starts (listed, until then), another's after: one agent process.
    codex_hook(&home.0, &accounting, "session-start", "accounting-thread");
    let mut mcp = Mcp::start(&home.0, &web, &["--no-register"], &[]);
    let mut send = |id: u64, thread: Option<&str>, message: &str| {
        let mut call = json!({"name": "send_message", "arguments": {"to": "alice/role", "message": message}});
        if let Some(thread) = thread {
            call["_meta"] = json!({"sessionId": thread});
        }
        let r = mcp.request(id, "tools/call", call);
        assert_ne!(r["result"]["isError"], true, "{r}");
        run(&home.0, &["listen", "--as", "role", "--wait", "0"])
    };
    let got = send(2, Some("accounting-thread"), "from accounting");
    assert!(got.contains("repo=\"acme/accounting\"") && !got.contains("acme/web"), "{got}");
    assert_eq!(codex_hook(&home.0, &billing, "user-prompt-submit", "billing-thread"), "");
    let got = send(3, Some("billing-thread"), "from billing");
    assert!(got.contains("repo=\"acme/billing\"") && !got.contains("acme/web"), "{got}");
    // A thread no hook told the folder of: no repository, rather than the one the server happens to be in.
    let got = send(4, Some("unheard-thread"), "from somewhere");
    assert!(got.contains("from somewhere") && !got.contains("repo="), "{got}");
    // A call that names no session is the server's own, in the folder it was started in.
    let got = send(5, None, "from web");
    assert!(got.contains("repo=\"acme/web\""), "{got}");
    // A thread that moved on to another folder: its latest hook says where.
    assert_eq!(codex_hook(&home.0, &billing, "user-prompt-submit", "accounting-thread"), "");
    let got = send(6, Some("accounting-thread"), "from billing now");
    assert!(got.contains("repo=\"acme/billing\"") && !got.contains("acme/accounting"), "{got}");
    assert_eq!(directory(&home.0), ["alice/role", "alice/tasks"]);
}
