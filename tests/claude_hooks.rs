//! Reason Network's own hooks in Claude Code (`setup --claude-hooks`) never hold Claude Code up, and come out again.
#![cfg(unix)]
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant},
};
struct Home(PathBuf);
impl Drop for Home {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
fn home(case: &str) -> Home {
    let home = Home(std::env::temp_dir().join(format!("rn-claude-hooks-{}-{case}", std::process::id())));
    fs::create_dir_all(home.0.join(".claude")).unwrap();
    home
}
/// The binary, keeping its state in `home`, with no daemon, service, updater, tray or mDNS, and no `claude` on PATH.
fn reason_network(home: &Path) -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_reason-network"));
    c.env("HOME", home)
        .env("REASON_NETWORK_HOME", home)
        .env("CLAUDE_CONFIG_DIR", home.join(".claude"))
        .env("PATH", "/usr/bin:/bin")
        .env("REASON_NETWORK_CLAUDE_BIN", "/nonexistent")
        .env("REASON_NETWORK_NO_UPDATE", "1")
        .env("REASON_NETWORK_NO_TRAY", "1")
        .env("REASON_NETWORK_NO_MDNS", "1")
        .env("REASON_NETWORK_NO_SERVICE", "1");
    c
}
#[test]
fn the_waiting_hook_ends_soon_when_no_daemon_answers() {
    let home = home("no-daemon");
    // As Claude Code lists the session the hook runs for: this process, the hook's parent.
    let sessions = home.0.join(".claude/sessions");
    fs::create_dir_all(&sessions).unwrap();
    fs::write(sessions.join(format!("{}.json", std::process::id())), r#"{"sessionId":"s1"}"#).unwrap();
    let started = Instant::now();
    let mut child = reason_network(&home.0)
        .args(["hook", "claude-code", "clicked-stop"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let cwd = home.0.display().to_string();
    let payload = format!(r#"{{"session_id":"s1","cwd":"{cwd}","hook_event_name":"Stop"}}"#);
    child.stdin.take().unwrap().write_all(payload.as_bytes()).unwrap();
    let out = child.wait_with_output().unwrap();
    // It tried for a while (the daemon may be restarting), and not for long.
    assert!(started.elapsed() >= Duration::from_secs(5), "it took {:?}", started.elapsed());
    assert!(started.elapsed() < Duration::from_secs(20), "it took {:?}", started.elapsed());
    // Exit 2 would wake the session with nothing to say.
    assert_ne!(out.status.code(), Some(2), "{}", String::from_utf8_lossy(&out.stderr));
}
#[test]
fn the_hooks_do_nothing_in_an_agent_that_runs_claude_codes_hooks_too() {
    // Cursor, Copilot CLI and Devin: no Claude Code session lists the process.
    let home = home("not-claude");
    let started = Instant::now();
    let mut child = reason_network(&home.0)
        .args(["hook", "claude-code", "clicked-stop"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(br#"{"session_id":"s1","hook_event_name":"Stop"}"#).unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(started.elapsed() < Duration::from_secs(5), "it took {:?}", started.elapsed());
    assert_eq!(out.status.code(), Some(0));
    assert!(out.stdout.is_empty() && out.stderr.is_empty());
}
#[test]
fn setup_remove_takes_the_hooks_out_without_claude_on_path() {
    let home = home("remove");
    let settings = home.0.join(".claude/settings.json");
    let exe = env!("CARGO_BIN_EXE_reason-network");
    let ours =
        |event: &str| format!(r#"{{"hooks":[{{"type":"command","command":"'{exe}' hook claude-code {event}"}}]}}"#);
    let theirs = r#"{"hooks":[{"type":"command","command":"say done"}]}"#;
    fs::write(
        &settings,
        format!(
            r#"{{"model":"opus","hooks":{{"Stop":[{theirs},{}],"PostToolUse":[{}]}}}}"#,
            ours("clicked-stop"),
            ours("clicked-post-tool-use")
        ),
    )
    .unwrap();
    let out = reason_network(&home.0).args(["setup", "--remove"]).output().unwrap();
    let after = fs::read_to_string(&settings).unwrap();
    assert!(!after.contains("hook claude-code"), "{after}\n{}", String::from_utf8_lossy(&out.stdout));
    assert!(after.contains("say done") && after.contains("opus"), "{after}");
}
