//! The installed release's refresh command, against isolated agent configs.

use serde_json::{Value, json};
use std::{
    fs::{self, File, FileTimes},
    path::{Path, PathBuf},
    process::{Command, Output},
    time::{Duration, SystemTime},
};

struct Home(PathBuf);

impl Home {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!("rn-update-{}", ulid::Ulid::generate()));
        fs::create_dir(&root).unwrap();
        Self(root)
    }

    fn run(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_reason-network"))
            .env_clear()
            .env("HOME", &self.0)
            .env("USERPROFILE", &self.0)
            .env("REASON_NETWORK_HOME", self.0.join("state"))
            .env("REASON_NETWORK_NO_SERVICE", "1")
            .env("PATH", self.0.join("no-binaries"))
            .args(args)
            .output()
            .unwrap()
    }

    fn mcp_config(&self, path: &str, name: &str) -> PathBuf {
        let path = self.0.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let config = json!({ "mcpServers": { (name): { "command": exe(), "args": ["mcp"] } } });
        fs::write(&path, format!(" {config}  \n")).unwrap();
        path
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn exe() -> PathBuf {
    let path = PathBuf::from(env!("CARGO_BIN_EXE_reason-network"));
    if cfg!(windows) { path } else { path.canonicalize().unwrap() }
}

fn config(path: &Path) -> Value {
    serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
}

#[test]
fn refresh_leaves_an_unwired_agent_file_byte_for_byte() {
    let home = Home::new();
    let unwired = home.mcp_config(".cursor/mcp.json", "another-server");
    let stale = home.mcp_config(".copilot/mcp-config.json", "reason-network");
    let before = fs::read(&unwired).unwrap();

    let out = home.run(&["refresh-wiring"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(fs::read(unwired).unwrap(), before);
    assert!(!home.0.join(".cursor/hooks.json").exists());
    assert_eq!(config(&stale)["mcpServers"]["reason-network"]["timeout"], 660000);
}

#[test]
fn refresh_does_not_rewrite_current_wiring() {
    let home = Home::new();
    let mcp = home.mcp_config(".cursor/mcp.json", "reason-network");
    let out = home.run(&["setup", "--no-service"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));

    // The settings have the same meaning in compact JSON. Compare mtimes too, to catch even an identical rewrite.
    let before = serde_json::to_vec(&config(&mcp)).unwrap();
    fs::write(&mcp, &before).unwrap();
    let old = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000_000);
    let hooks = home.0.join(".cursor/hooks.json");
    for path in [&mcp, &hooks] {
        File::options().write(true).open(path).unwrap().set_times(FileTimes::new().set_modified(old)).unwrap();
    }
    let modified = [&mcp, &hooks].map(|path| fs::metadata(path).unwrap().modified().unwrap());

    let out = home.run(&["refresh-wiring"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(fs::read(&mcp).unwrap(), before);
    assert_eq!([&mcp, &hooks].map(|path| fs::metadata(path).unwrap().modified().unwrap()), modified);
}

#[test]
fn refresh_logs_a_write_failure_and_continues_with_other_agents() {
    let home = Home::new();
    let blocked = home.mcp_config(".cursor/mcp.json", "reason-network");
    let stale = home.mcp_config(".copilot/mcp-config.json", "reason-network");
    let before = fs::read(&blocked).unwrap();
    // A directory where setup needs its temporary file fails on every platform, even as root.
    fs::create_dir(blocked.with_extension("json.tmp-reason")).unwrap();

    let out = home.run(&["refresh-wiring"]);
    let log = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "{log}");
    assert!(log.contains("agent wiring: Cursor: skipped ("), "{log}");
    assert_eq!(fs::read(blocked).unwrap(), before);
    assert_eq!(config(&stale)["mcpServers"]["reason-network"]["timeout"], 660000);
}
