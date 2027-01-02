//! Native contracts: antigravity.google/docs/{hooks,mcp,sidecars}. No PostToolUse hook: it cannot inject messages, and
//! PreInvocation already runs before the model call that follows every tool call. Hooks run with `sh -c` on Unix and
//! `cmd /c` on Windows.
use super::*;

fn config_dir() -> PathBuf {
    home().join(".gemini/config")
}
pub(super) fn installed() -> bool {
    config_dir().exists() || agent::find_bin("antigravity").is_some()
}
pub(super) fn wired(exe: &Path) -> bool {
    ["mcp_config.json", "hooks.json"].iter().all(|p| has(config_dir().join(p), &me(exe)))
}

pub(super) fn apply(exe: &Path, remove: bool, dry: bool) -> Result<Option<Report>> {
    if !installed() {
        return Ok(None);
    }
    let dir = config_dir();
    let mut report = Report { agent: "Antigravity", ..Default::default() };
    let mcp = dir.join("mcp_config.json");
    let mut value = read_json(&mcp)?;
    let servers = obj(obj(&mut value)?.entry("mcpServers").or_insert_with(|| json!({})))?;
    if remove {
        servers.remove(AGENT_NAME);
    } else {
        servers.insert(AGENT_NAME.into(), json!({"command": exe.display().to_string(), "args": ["mcp"], "env": {"REASON_NETWORK_AGENT": "antigravity"}}));
    }
    report.write_json(&mcp, &value, dry)?;
    let hooks = dir.join("hooks.json");
    let mut value = read_json(&hooks)?;
    let definitions = obj(&mut value)?;
    if remove {
        definitions.remove(AGENT_NAME);
    } else {
        let enabled =
            definitions.get(AGENT_NAME).and_then(|value| value.get("enabled")).cloned().unwrap_or(json!(true));
        let handler = |event| json!({"type":"command","command":cmd_shell_cmd(exe,&format!("hook antigravity {event}")),"timeout":15});
        definitions.insert(
            AGENT_NAME.into(),
            json!({
                "enabled":enabled, "SessionStart":[handler("session-start")],
                "PreInvocation":[handler("user-prompt-submit")],
                "Stop":[handler("stop")],
            }),
        );
    }
    report.write_json(&hooks, &value, dry)?;
    let sidecar = dir.join("sidecars/reason-network/sidecar.json");
    let config = dir.join("config.json");
    let mut value = read_json(&config)?;
    let sidecars = obj(obj(&mut value)?.entry("sidecars").or_insert_with(|| json!({})))?;
    if remove {
        sidecars.remove(AGENT_NAME);
        if !dry && sidecar.exists() {
            std::fs::remove_file(&sidecar)?;
        }
    } else {
        let data = json!({"command": exe.display().to_string(), "args": ["antigravity-sidecar"], "restart_policy": "on-failure", "display_name": "Reason Network", "description": "Deliver messages to your existing agent conversations"});
        report.write_json(&sidecar, &data, dry)?;
        // Preserve an explicit decision to disable this sidecar.
        sidecars.entry(AGENT_NAME).or_insert_with(|| json!({"enabled": true}));
        report.notes.push("Reload Antigravity's MCP configuration and start a new conversation. App idle delivery needs the Reason Network sidecar enabled; CLI conversations that have had or sent a message are asked to run `reason-network wake` once, for mail to reach them while idle.".into());
    }
    report.write_json(&config, &value, dry)?;
    Ok(Some(report))
}
