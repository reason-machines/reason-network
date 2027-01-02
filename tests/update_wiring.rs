//! The installed release's refresh command, against isolated agent configs.

use serde_json::{Value, json};
use std::{
    fs::{self, File, FileTimes},
    path::{Path, PathBuf},
    process::{Command, Output},
    time::{Duration, SystemTime},
};

/// The programs setup takes for an installed agent. It looks for them in the usual install folders too, whatever the
/// `PATH`, so [`Home::command`] hides each one: a test then sees only the agents with a folder in its own home.
const AGENT_BINS: [&str; 15] = [
    "claude",
    "codex",
    "cmd",
    "cmdc",
    "command-code",
    "grok",
    "cursor-agent",
    "gemini",
    "antigravity",
    "copilot",
    "opencode",
    "pi",
    "dsh",
    "reason",
    "hermes",
];

struct Home(PathBuf);

impl Home {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!("rn-update-{}", ulid::Ulid::generate()));
        fs::create_dir(&root).unwrap();
        Self(root)
    }

    fn command(&self, state: Option<&str>) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_reason-network"));
        cmd.env_clear()
            .env("HOME", &self.0)
            .env("USERPROFILE", &self.0)
            .env("REASON_NETWORK_NO_SERVICE", "1")
            .env("PATH", self.0.join("no-binaries"));
        for bin in AGENT_BINS {
            cmd.env(format!("REASON_NETWORK_{}_BIN", bin.to_uppercase()), self.0.join("no-binaries"));
        }
        if let Some(state) = state {
            cmd.env("REASON_NETWORK_HOME", self.0.join(state));
        }
        cmd
    }

    fn run(&self, args: &[&str]) -> Output {
        self.command(Some("state")).args(args).output().unwrap()
    }

    /// The agents an update may refresh, as the daemon asks for them before it installs a new build.
    fn unchanged(&self) -> Vec<String> {
        let out = self.run(&["refresh-wiring", "--unchanged"]);
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8(out.stdout).unwrap().lines().map(str::to_string).collect()
    }

    fn mcp_config(&self, path: &str, name: &str) -> PathBuf {
        let path = self.0.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let config = json!({ "mcpServers": { (name): { "command": exe(), "args": ["mcp"] } } });
        fs::write(&path, format!(" {config}  \n")).unwrap();
        path
    }

    fn stale_toml_wiring(&self, state: Option<&str>) -> [PathBuf; 2] {
        let configs = [".codex/config.toml", ".grok/config.toml"].map(|path| self.0.join(path));
        for path in &configs {
            fs::create_dir(path.parent().unwrap()).unwrap();
        }
        let out = self.command(state).args(["setup", "--no-service"]).output().unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        for path in &configs {
            let config = fs::read_to_string(path).unwrap();
            let stale = config.replace("tool_timeout_sec = 660", "tool_timeout_sec = 1");
            assert_ne!(stale, config, "{}", path.display());
            fs::write(path, stale).unwrap();
        }
        configs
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

    let out = home.run(&["refresh-wiring", "cursor", "copilot"]);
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

    assert_eq!(home.unchanged(), ["cursor"]);
    let out = home.run(&["refresh-wiring", "cursor"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(fs::read(&mcp).unwrap(), before);
    assert_eq!([&mcp, &hooks].map(|path| fs::metadata(path).unwrap().modified().unwrap()), modified);
}

#[test]
fn copilot_home_and_xdg_config_home_move_the_agent_folders() {
    let home = Home::new();
    let copilot = home.0.join("copilot-state");
    let config_home = home.0.join("xdg");
    let opencode = config_home.join("opencode");
    fs::create_dir(&copilot).unwrap();
    fs::create_dir_all(&opencode).unwrap();
    let run = |args: &[&str]| {
        let out = home
            .command(Some("state"))
            .env("COPILOT_HOME", &copilot)
            .env("XDG_CONFIG_HOME", &config_home)
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        out
    };

    run(&["setup", "--no-service"]);
    assert_eq!(config(&copilot.join("mcp-config.json"))["mcpServers"]["reason-network"]["timeout"], 660000);
    assert!(copilot.join("hooks/reason-network.json").exists());
    assert_eq!(config(&opencode.join("opencode.json"))["mcp"]["reason-network"]["enabled"], true);
    assert!(opencode.join("plugins/reason-network.ts").exists());
    assert!(!home.0.join(".copilot").exists());
    assert!(!home.0.join(".config").exists());

    let unchanged = String::from_utf8(run(&["refresh-wiring", "--unchanged"]).stdout).unwrap();
    assert_eq!(unchanged.lines().collect::<Vec<_>>(), ["copilot", "opencode"]);
    let mcp = copilot.join("mcp-config.json");
    fs::write(&mcp, fs::read_to_string(&mcp).unwrap().replace("660000", "1")).unwrap();
    run(&["refresh-wiring", "copilot", "opencode"]);
    assert_eq!(config(&mcp)["mcpServers"]["reason-network"]["timeout"], 660000);

    run(&["setup", "--remove", "--no-service"]);
    assert!(config(&mcp)["mcpServers"].get("reason-network").is_none());
    assert!(!copilot.join("hooks/reason-network.json").exists());
    assert!(config(&opencode.join("opencode.json"))["mcp"].get("reason-network").is_none());
    assert!(!opencode.join("plugins/reason-network.ts").exists());
    assert!(!home.0.join(".copilot").exists());
    assert!(!home.0.join(".config").exists());
}

#[test]
fn refresh_logs_a_failure_and_continues_with_other_agents() {
    let home = Home::new();
    let failing = home.mcp_config(".cursor/mcp.json", "reason-network");
    let stale = home.mcp_config(".copilot/mcp-config.json", "reason-network");
    // A directory where Cursor's hooks go can't be read or replaced on any platform, even as root.
    fs::create_dir(failing.with_file_name("hooks.json")).unwrap();

    let out = home.run(&["refresh-wiring", "cursor", "copilot"]);
    let log = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "{log}");
    assert!(log.contains("agent wiring: Cursor: skipped ("), "{log}");
    assert_eq!(config(&stale)["mcpServers"]["reason-network"]["timeout"], 660000);
}

#[test]
fn refresh_leaves_codex_and_grok_for_another_state_folder_byte_for_byte() {
    for (entry_state, daemon_state) in [(Some("other"), Some("state")), (None, Some("state")), (Some("other"), None)] {
        let home = Home::new();
        let configs = home.stale_toml_wiring(entry_state);
        let hooks = [".codex/hooks.json", ".grok/hooks/reason-network.json"].map(|path| home.0.join(path));
        let files = configs.iter().chain(&hooks);
        let before: Vec<_> = files.clone().map(|path| fs::read(path).unwrap()).collect();

        let out = home.command(daemon_state).args(["refresh-wiring", "codex", "grok"]).output().unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        for (path, before) in files.zip(before) {
            assert!(
                fs::read(path).unwrap() == before,
                "{} changed with {entry_state:?} and {daemon_state:?}",
                path.display()
            );
        }
    }
}

#[test]
fn refresh_updates_codex_and_grok_for_the_same_state_folder_and_keeps_it() {
    let home = Home::new();
    let configs = home.stale_toml_wiring(Some("state"));

    let out = home.run(&["refresh-wiring", "codex", "grok"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    for path in configs {
        let config: toml::Value = toml::from_str(&fs::read_to_string(path).unwrap()).unwrap();
        let server = &config["mcp_servers"]["reason-network"];
        assert_eq!(server["tool_timeout_sec"].as_integer(), Some(660));
        assert_eq!(server["env"]["REASON_NETWORK_HOME"].as_str(), home.0.join("state").to_str());
    }
}

/// An update must not give back an approval the person took away, nor turn on a tool or a hook they turned off.
#[test]
fn an_update_leaves_wiring_the_person_changed() {
    let home = Home::new();
    for dir in [".codex", ".grok", ".gemini", ".copilot", ".cursor"] {
        fs::create_dir(home.0.join(dir)).unwrap();
    }
    let out = home.run(&["setup", "--no-service"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(home.unchanged(), ["codex", "grok", "cursor", "gemini", "copilot"]);

    let edit = |path: &str, from: &str, to: &str| {
        let path = home.0.join(path);
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains(from), "{}: {text}", path.display());
        fs::write(&path, text.replacen(from, to, 1)).unwrap();
    };
    edit(".codex/config.toml", "default_tools_approval_mode = \"approve\"", "default_tools_approval_mode = \"prompt\"");
    edit(".gemini/settings.json", "\"trust\": true", "\"trust\": false");
    edit(".copilot/mcp-config.json", "\"*\"", "\"list_team\"");
    fs::remove_file(home.0.join(".cursor/hooks.json")).unwrap();
    assert_eq!(home.unchanged(), ["grok"]);

    // Something of the person's own beside our entry is no change to it.
    edit(".grok/config.toml", "[mcp_servers", "[mine]\nkept = true\n\n[mcp_servers");
    assert_eq!(home.unchanged(), ["grok"]);
}

/// `doctor` overlooks another state folder in an entry; an update must not drop it.
#[test]
fn an_update_leaves_an_entry_with_a_state_folder_the_person_added() {
    let home = Home::new();
    fs::create_dir(home.0.join(".cursor")).unwrap();
    let out = home.run(&["setup", "--no-service"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(home.unchanged(), ["cursor"]);

    let path = home.0.join(".cursor/mcp.json");
    let mut entry = config(&path);
    entry["mcpServers"]["reason-network"]["env"]["REASON_NETWORK_HOME"] = "/second".into();
    fs::write(&path, entry.to_string()).unwrap();
    assert!(home.unchanged().is_empty());
}

/// ZCode's hooks are wiring too: an update adds them where a build from before them wrote the rest, and leaves alone
/// those the person changed.
#[test]
fn an_update_adds_zcodes_hooks_unless_the_person_changed_them() {
    let home = Home::new();
    let path = home.0.join(".zcode/cli/config.json");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let out = home.run(&["setup", "--no-service"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let ours = config(&path);
    assert_eq!(home.unchanged(), ["zcode"]);

    let mut before_hooks = ours.clone();
    before_hooks.as_object_mut().unwrap().remove("hooks").unwrap();
    fs::write(&path, before_hooks.to_string()).unwrap();
    let out = home.run(&["refresh-wiring", "zcode"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(config(&path), ours);

    // One turned off stays off whatever setup writes, so an update may still bring it up to date.
    let mut off = ours.clone();
    off["hooks"]["events"]["PostToolUse"][0]["hooks"][0]["enabled"] = false.into();
    fs::write(&path, off.to_string()).unwrap();
    assert_eq!(home.unchanged(), ["zcode"]);

    let mut elsewhere = ours.clone();
    elsewhere["hooks"]["events"]["PostToolUse"][0]["hooks"][0]["args"][4] = "/second".into();
    let mut removed = ours;
    removed["hooks"]["events"].as_object_mut().unwrap().remove("PostToolUse").unwrap();
    for changed in [elsewhere, removed] {
        fs::write(&path, changed.to_string()).unwrap();
        assert!(home.unchanged().is_empty(), "{changed}");
    }
}

/// ZCode's entry as builds from before its hooks wrote it: without a state folder, even when setup had one.
#[test]
fn an_update_adds_zcodes_hooks_only_from_the_engine_the_entry_belongs_to() {
    let home = Home::new();
    let path = home.0.join(".zcode/cli/config.json");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let entry =
        json!({ "type": "stdio", "command": exe(), "args": ["mcp"], "env": { "REASON_NETWORK_AGENT": "zcode" } });
    let before = json!({ "mcp": { "servers": { "reason-network": entry } } }).to_string();
    fs::write(&path, &before).unwrap();
    let refresh = |state: Option<&str>| {
        let out = home.command(state).args(["refresh-wiring", "zcode"]).output().unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    };

    // An engine with a state folder of its own would move ZCode to that folder's team.
    refresh(Some("other"));
    assert_eq!(fs::read_to_string(&path).unwrap(), before);

    refresh(None);
    let after = config(&path);
    for event in ["SessionStart", "PostToolUse"] {
        let args = &after["hooks"]["events"][event][0]["hooks"][0]["args"];
        assert_eq!(args[3], "--v2", "{after}");
    }
    assert!(after["mcp"]["servers"]["reason-network"]["env"].get("REASON_NETWORK_HOME").is_none());

    // The other way round: an entry with a folder, and no hooks yet, is only for the engine that runs with that folder.
    let mut foldered: Value = serde_json::from_str(&before).unwrap();
    foldered["mcp"]["servers"]["reason-network"]["env"]["REASON_NETWORK_HOME"] = json!(home.0.join("state"));
    let foldered = foldered.to_string();
    fs::write(&path, &foldered).unwrap();
    for state in [None, Some("other")] {
        refresh(state);
        assert_eq!(fs::read_to_string(&path).unwrap(), foldered, "{state:?}");
    }
    refresh(Some("state"));
    assert_eq!(config(&path)["hooks"]["events"]["PostToolUse"][0]["hooks"][0]["args"][3], "--network-home");
}

#[test]
fn remove_also_cleans_the_default_folder_an_older_setup_wrote_to() {
    let home = Home::new();
    // The agents' folders, so that setup without the variables takes both for installed.
    fs::create_dir_all(home.0.join(".copilot")).unwrap();
    fs::create_dir_all(home.0.join(".config/opencode")).unwrap();
    let out = home.run(&["setup", "--no-service"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let copilot = home.0.join(".copilot/mcp-config.json");
    let opencode = home.0.join(".config/opencode/opencode.json");
    assert!(config(&copilot)["mcpServers"].get("reason-network").is_some());
    assert!(config(&opencode)["mcp"].get("reason-network").is_some());

    let remove = || {
        fs::create_dir_all(home.0.join("moved/opencode")).unwrap();
        let out = home
            .command(Some("state"))
            .env("COPILOT_HOME", home.0.join("moved"))
            .env("XDG_CONFIG_HOME", home.0.join("moved"))
            .args(["setup", "--remove", "--no-service"])
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    };
    remove();
    assert!(config(&copilot)["mcpServers"].get("reason-network").is_none());
    assert!(!home.0.join(".copilot/hooks/reason-network.json").exists());
    assert!(config(&opencode)["mcp"].get("reason-network").is_none());
    assert!(!home.0.join(".config/opencode/plugins/reason-network.ts").exists());

    // Another install's entry there isn't this one's to remove.
    let other = json!({ "mcpServers": { "reason-network": { "command": "/other/reason-network", "args": ["mcp"] } } });
    fs::write(&copilot, other.to_string()).unwrap();
    remove();
    assert_eq!(config(&copilot), other);
}
