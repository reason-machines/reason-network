//! `doctor` checks local wiring and reports runtime health without starting a daemon or creating state.
#![cfg(unix)]

use std::{fs, path::PathBuf, process::Command};

struct Home(PathBuf);

impl Home {
    fn new() -> Self {
        // Keep the daemon's socket path short, including on macOS.
        let root = PathBuf::from("/tmp").join(format!("rn-doctor-{}", ulid::Ulid::generate()));
        fs::create_dir(&root).unwrap();
        Self(root)
    }

    fn command(&self) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_reason-network"));
        cmd.env_clear()
            .env("HOME", &self.0)
            .env("REASON_NETWORK_HOME", self.0.join("state"))
            .env("PATH", self.0.join("no-binaries")) // no external relay fetches
            .env("REASON_NETWORK_CLAUDE_BIN", self.0.join("no-claude"))
            .env("REASON_NETWORK_HERMES_BIN", self.0.join("no-hermes"))
            .env("REASON_NETWORK_NO_UPDATE", "1")
            .env("REASON_NETWORK_NO_TRAY", "1")
            .env("REASON_NETWORK_NO_MDNS", "1")
            .env("REASON_NETWORK_NO_SERVICE", "1");
        cmd
    }

    fn doctor(&self) -> String {
        let out = self.command().arg("doctor").output().unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8(out.stdout).unwrap()
    }

    fn gemini_settings(&self) -> PathBuf {
        let settings = self.0.join(".gemini/settings.json");
        fs::create_dir(settings.parent().unwrap()).unwrap();
        fs::write(&settings, "{}\n").unwrap();
        settings
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        // If the regression returned, stop the daemon it started, even on assertion failure.
        if self.0.join("state/network.sock").exists() {
            let _ = self.command().arg("stop").output();
        }
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn reports_a_stopped_daemon_without_creating_state_and_still_checks_wiring() {
    let home = Home::new();
    let settings = home.gemini_settings();

    let output = home.doctor();
    assert!(!home.0.join("state").exists(), "doctor created state:\n{output}");
    assert!(output.contains("daemon not running"), "{output}");
    assert!(output.contains("login service: not installed"), "{output}");
    assert!(output.contains("Gemini CLI: MCP executable is missing or outdated"), "{output}");
    assert!(output.contains("Gemini CLI: runtime hook health unavailable"), "{output}");
    assert!(!output.contains("update/restart"), "{output}");
    assert_eq!(fs::read_to_string(settings).unwrap(), "{}\n");
}

#[test]
fn leaves_legacy_state_in_place() {
    let home = Home::new();
    let state = home.0.join("state");
    fs::create_dir(&state).unwrap();
    let legacy = state.join("tincan.db");
    let db = rusqlite::Connection::open(&legacy).unwrap();
    db.execute("CREATE TABLE fixture (id INTEGER)", []).unwrap();
    db.close().unwrap();
    let before = fs::read(&legacy).unwrap();

    let output = home.doctor();
    let files = fs::read_dir(state).unwrap().map(|f| f.unwrap().file_name()).collect::<Vec<_>>();
    assert_eq!(files, ["tincan.db"], "{output}");
    assert_eq!(fs::read(legacy).unwrap(), before);
    assert!(!home.0.join(".reason").exists());
    assert!(output.contains("daemon not running"), "{output}");
}

async fn doctor_with_diagnostics_reply(error: Option<(bool, &str)>) -> String {
    use serde_json::{Value, json};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    let home = Home::new();
    home.gemini_settings();
    let state = home.0.join("state");
    fs::create_dir(&state).unwrap();
    let listener = tokio::net::UnixListener::bind(state.join("network.sock")).unwrap();
    let server = async {
        let (stream, _) = listener.accept().await.unwrap();
        let (rd, mut wr) = stream.into_split();
        let mut lines = BufReader::new(rd).lines();
        let team: Value = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
        assert_eq!(team["op"], "team");
        let reply = json!({"id": team["id"], "ok": false, "error": "not in a team yet"});
        wr.write_all(format!("{reply}\n").as_bytes()).await.unwrap();

        let request: Value = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
        assert_eq!(request["op"], "diagnostics");
        if let Some((tagged, error)) = error {
            let id = if tagged { request["id"].clone() } else { json!(0) };
            let reply = json!({"id": id, "ok": false, "error": error});
            wr.write_all(format!("{reply}\n").as_bytes()).await.unwrap();
            // Keep the connection open until the client has acted on the error.
            assert!(lines.next_line().await.unwrap().is_none());
        }
    };
    let mut command = tokio::process::Command::from(home.command());
    command.arg("doctor").kill_on_drop(true);
    let (output, ()) =
        tokio::time::timeout(std::time::Duration::from_secs(5), async { tokio::join!(command.output(), server) })
            .await
            .expect("doctor should promptly handle the diagnostic reply or disconnect");
    let output = output.unwrap();
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    String::from_utf8(output.stdout).unwrap()
}

#[tokio::test]
async fn a_diagnostics_failure_does_not_suggest_updating_the_daemon() {
    for error in [None, Some((true, "could not read session health"))] {
        let output = doctor_with_diagnostics_reply(error).await;
        assert!(output.contains("Gemini CLI: runtime hook health unavailable"), "{output}");
        assert!(!output.contains("update/restart"), "{output}");
    }
}

#[tokio::test]
async fn an_explicit_diagnostics_rejection_suggests_updating_the_daemon() {
    for tagged in [true, false] {
        let error = "bad request: unknown variant `diagnostics`, expected one of `team`, `who`";
        let output = doctor_with_diagnostics_reply(Some((tagged, error))).await;
        assert!(output.contains("update/restart"), "{output}");
    }
}
