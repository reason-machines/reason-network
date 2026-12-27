//! `mcp --no-register` keeps the agent's session out of the team's directory; everything else about it is as usual.
#![cfg(unix)]
use serde_json::{Value, json};
use std::{
    fs,
    io::{BufRead, BufReader, Write},
    path::{Path, PathBuf},
    process::{Child, ChildStdin, Command, Stdio},
    sync::mpsc,
    time::Duration,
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

/// A folder in `home` that is a checkout of `acme/<name>`.
fn checkout(home: &Path, name: &str) -> PathBuf {
    let dir = home.join(name);
    fs::create_dir_all(&dir).unwrap();
    let url = format!("git@github.com:acme/{name}.git");
    for args in [&["init", "-q"][..], &["remote", "add", "origin", &url]] {
        assert!(Command::new("git").args(args).current_dir(&dir).status().unwrap().success());
    }
    dir
}

#[test]
fn no_register_is_a_session_like_any_other_that_no_directory_lists() {
    for (case, args, env) in
        [("flag", &["--no-register"][..], &[][..]), ("env", &[], &[("REASON_NETWORK_NO_REGISTER", "1")])]
    {
        let (home, _) = team(case);
        let web = checkout(&home.0, "web");
        let mut mcp = Mcp::start(&home.0, &web, args, env);
        let list = mcp.call(2, "list_team", json!({}));
        assert!(list.contains("role") && !list.contains("web-codex") && !list.contains("← you"), "{case}: {list}");
        assert_eq!(directory(&home.0), ["alice/role"], "{case}");
        // It sends as itself, from its own name, with its folder's repository.
        let sent = mcp.send(3, "alice/role", "hello from a task");
        let got = run(&home.0, &["listen", "--as", "role", "--wait", "0"]);
        assert!(got.contains("from=\"alice/web-codex\"") && got.contains("repo=\"acme/web\""), "{case}: {got}");
        // A reply to that name reaches it, with `--reply-to` or without.
        run(&home.0, &["send", "--from", "alice/role", "--reply-to", &sent, "alice/web-codex", "the reply"]);
        let inbox = mcp.call(4, "check_inbox", json!({}));
        assert!(inbox.contains("the reply") && inbox.contains("from=\"alice/role\""), "{case}: {inbox}");
        let waiting = run(&home.0, &["send", "--from", "alice/role", "alice/web-codex", "another"]);
        assert!(waiting.contains("alice/web-codex"), "{case}: {waiting}");
        assert!(mcp.call(5, "check_inbox", json!({})).contains("another"), "{case}");
        // No group takes it in, and it is in no directory: live now, or offline once its server has gone.
        run(&home.0, &["send", "--from", "alice/terminal", "alice/*", "everyone"]);
        assert_eq!(mcp.call(6, "check_inbox", json!({})), "No messages.", "{case}");
        assert_eq!(directory(&home.0), ["alice/role", "alice/terminal"], "{case}");
        drop(mcp);
        std::thread::sleep(Duration::from_millis(500));
        assert_eq!(directory(&home.0), ["alice/role", "alice/terminal"], "{case}: listed once it left");
    }
}

#[test]
fn by_default_the_agent_is_listed() {
    let (home, folder) = team("default");
    let mut mcp = Mcp::start(&home.0, &folder, &[], &[]);
    let list = mcp.call(2, "list_team", json!({}));
    assert!(list.contains("task-codex") && list.contains("← you"), "{list}");
    assert_eq!(directory(&home.0), ["alice/role", "alice/task-codex"]);
}

/// Two such agents are two sessions: each gets the mail sent to it, and neither the other's.
#[test]
fn no_register_agents_each_have_their_own_mailbox() {
    let (home, folder) = team("two");
    let mut a = Mcp::start(&home.0, &folder, &["--no-register"], &[]);
    let mut b = Mcp::start(&home.0, &folder, &["--no-register"], &[]);
    a.send(2, "alice/role", "from a");
    b.send(2, "alice/role", "from b");
    let got = run(&home.0, &["listen", "--as", "role", "--wait", "0"]);
    let from = |body: &str| {
        let message = got.split("<reason-message").find(|m| m.contains(body)).expect(&got);
        message.split_once("from=\"").unwrap().1.split_once('"').unwrap().0.to_string()
    };
    let (name_a, name_b) = (from("from a"), from("from b"));
    assert_ne!(name_a, name_b, "{got}");
    a.start_tool(3, "check_inbox", json!({"wait_secs": 20}));
    run(&home.0, &["send", "--from", "alice/role", &name_b, "reply for b"]);
    assert!(a.replies.recv_timeout(Duration::from_secs(1)).is_err(), "A's wait ended on B's mail");
    run(&home.0, &["send", "--from", "alice/role", &name_a, "reply for a"]);
    let got_a = Mcp::tool_text(&a.reply(3));
    assert!(got_a.contains("reply for a") && !got_a.contains("reply for b"), "{got_a}");
    let got_b = b.call(3, "check_inbox", json!({}));
    assert!(got_b.contains("reply for b") && !got_b.contains("reply for a"), "{got_b}");
    assert_eq!(directory(&home.0), ["alice/role"]);
}

/// The agent's own hooks, which `setup` installs, make its session known before its MCP server says anything, and so
/// does a new conversation's: no directory lists either, and the hooks still tell the agent who it is.
#[test]
fn no_register_unlists_the_sessions_its_agents_hooks_make_known() {
    let (home, folder) = team("hooks");
    // The hooks and the MCP server are all this test's children: one agent process.
    let intro = codex_hook(&home.0, &folder, "session-start", "early");
    assert!(intro.contains("you are alice/task-codex"), "{intro}");
    assert_eq!(directory(&home.0), ["alice/role", "alice/task-codex"]);
    let mut mcp = Mcp::start(&home.0, &folder, &["--no-register"], &[]);
    // The client names the session a call comes from: the one the hooks made known, so one identity.
    let early = json!({"sessionId": "early"});
    let list = mcp.request(2, "tools/call", json!({"name": "list_team", "arguments": {}, "_meta": early}));
    assert!(!Mcp::tool_text(&list).contains("task-codex"), "{list}");
    assert_eq!(directory(&home.0), ["alice/role"]);
    let hello = json!({"to": "alice/role", "message": "hello"});
    let sent = mcp.request(3, "tools/call", json!({"name": "send_message", "arguments": hello, "_meta": early}));
    assert_ne!(sent["result"]["isError"], true, "{sent}");
    let got = run(&home.0, &["listen", "--as", "role", "--wait", "0"]);
    assert!(got.contains("from=\"alice/task-codex\""), "{got}");
    // Another conversation of that agent, which calls no tool: its hooks say who it is, and it is unlisted too.
    let intro = codex_hook(&home.0, &folder, "session-start", "late");
    assert!(intro.contains("you are alice/task-codex-2"), "{intro}");
    assert_eq!(directory(&home.0), ["alice/role"]);
    // The mark is the session's: its hooks bring it back unlisted after its server has gone.
    drop(mcp);
    codex_hook(&home.0, &folder, "session-end", "early");
    codex_hook(&home.0, &folder, "session-end", "late");
    assert_eq!(directory(&home.0), ["alice/role"]);
    codex_hook(&home.0, &folder, "user-prompt-submit", "early");
    assert_eq!(directory(&home.0), ["alice/role"]);
    // A server without the flag lists it again.
    let mut listed = Mcp::start(&home.0, &folder, &[], &[]);
    let call = json!({"name": "list_team", "arguments": {}, "_meta": {"sessionId": "early"}});
    assert!(Mcp::tool_text(&listed.request(2, "tools/call", call)).contains("← you"));
    assert_eq!(directory(&home.0), ["alice/role", "alice/task-codex"]);
}

/// A server whose client names no session finds the one its hooks say is busy, and registers nothing: that session too
/// is unlisted by a server with the flag, and listed again by one without it.
#[test]
fn a_session_a_server_finds_is_listed_as_that_server_says() {
    let (home, folder) = team("found");
    codex_hook(&home.0, &folder, "user-prompt-submit", "once");
    let mut mcp = Mcp::start(&home.0, &folder, &["--no-register"], &[]);
    mcp.call(2, "list_team", json!({}));
    assert_eq!(directory(&home.0), ["alice/role"]);
    drop(mcp);
    codex_hook(&home.0, &folder, "user-prompt-submit", "once");
    assert_eq!(directory(&home.0), ["alice/role"]);
    let mut listed = Mcp::start(&home.0, &folder, &[], &[]);
    let list = listed.call(2, "list_team", json!({}));
    assert!(list.contains("task-codex") && list.contains("← you"), "{list}");
    assert_eq!(directory(&home.0), ["alice/role", "alice/task-codex"]);
}

/// A server whose client names no session takes its agent's only busy one, wherever it is: one without the flag, in
/// another folder, must not list the session a `--no-register` server that is still connected unlisted.
#[test]
fn a_server_without_the_flag_does_not_list_a_connected_no_register_servers_session() {
    let (home, folder) = team("held");
    codex_hook(&home.0, &folder, "user-prompt-submit", "once");
    let mut mcp = Mcp::start(&home.0, &folder, &["--no-register"], &[]);
    mcp.call(2, "list_team", json!({}));
    assert_eq!(directory(&home.0), ["alice/role"]);
    let elsewhere = home.0.join("elsewhere");
    fs::create_dir_all(&elsewhere).unwrap();
    let mut other = Mcp::start(&home.0, &elsewhere, &[], &[]);
    other.call(2, "list_team", json!({}));
    assert_eq!(directory(&home.0), ["alice/role"]);
    // And through the task's own next call.
    mcp.call(3, "list_team", json!({}));
    assert_eq!(directory(&home.0), ["alice/role"]);
}

/// Claude Code set up with Reason Network: the daemon lists every session in Claude Code's registry. Not the one whose
/// MCP server runs with `--no-register`, which is where a scheduled task's numbered session came from.
#[test]
fn no_register_unlists_the_claude_code_session_its_registry_names() {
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
    mcp.send(3, "alice/role", "hello from a task");
    let got = run(&home.0, &["listen", "--as", "role", "--wait", "0"]);
    assert!(got.contains("from=\"alice/nightly\""), "{got}");
    // After `/clear` its process is in another conversation: not listed either.
    let entry = json!({"pid": me, "sessionId": "c2", "cwd": folder, "name": "nightly-2", "nameSource": "user"});
    fs::write(home.0.join(format!(".claude/sessions/{me}.json")), entry.to_string()).unwrap();
    assert_eq!(directory(&home.0), ["alice/role"]);
}

/// A folder that is off is off with the flag as without it, and what the model says never names the session.
#[test]
fn no_register_keeps_a_session_in_a_folder_that_is_off_off() {
    let (home, folder) = team("off");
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
    ] {
        let r = mcp.request(id, "tools/call", json!({"name": tool, "arguments": args, "_meta": meta}));
        assert_eq!(r["result"]["isError"], true, "{tool}: {r}");
        assert!(Mcp::tool_text(&r).contains("turned Reason Network off"), "{tool}: {r}");
    }
    let got = run(&home.0, &["listen", "--as", "role", "--wait", "0"]);
    assert!(!got.contains("leak"), "{got}");
    // Another session of the same server, in a folder that is on, still works.
    let fine = json!({"name": "list_team", "arguments": {"session_id": "blocked"}, "_meta": {"sessionId": "fine"}});
    assert_ne!(mcp.request(5, "tools/call", fine)["result"]["isError"], true);
    assert_eq!(directory(&home.0), ["alice/role"]);
}
