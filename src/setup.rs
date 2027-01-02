//! `setup`: wires Reason Network into every agent on this machine (MCP server, plus hooks where the agent has them) and
//! installs the daemon as a login service. `setup --remove` undoes it. Every file it edits
//! is backed up once, as `<file>.bak-reason`. Also `doctor`.
//!
//! Earlier builds wired agents in under `LEGACY_NAME`. Each step here also takes out what this binary's path put
//! there under that name, so an update moves an agent over and leaves nothing behind; another program of that name
//! (at another path) keeps its wiring.

use crate::{AGENT_NAME, CLI, LEGACY_NAME, agent, client::Link, config::Config, paths, proto::*, render};
use anyhow::{Context, Result, anyhow};
use serde_json::{Map, Value, json};
use std::{
    path::{Path, PathBuf},
    process::Command,
};

mod antigravity;
mod gemini;
mod hermes;
mod zcode;

/// The service's name. A non-default `REASON_NETWORK_HOME` gets its own, so a second instance (or a test) can never
/// replace the real one.
///
/// On macOS a second name goes with the plist naming the Reason app (`names_reason_app`): macOS decides which app a
/// login item belongs to the first time it sees its name, and keeps that through reloads and reboots, so a service
/// first seen under the old name stays under the certificate holder's. The new name is used only once the app is
/// there, or already in use: a Mac that first saw it without the app would keep the holder's name for it for good.
fn service_name() -> String {
    #[cfg(target_os = "macos")]
    {
        let now = service_label(MAC_SERVICE);
        if service_path_for(&now).exists() || reason_app().exists() {
            return now;
        }
    }
    service_label("com.reasonmachines.network")
}

#[cfg(target_os = "macos")]
const MAC_SERVICE: &str = "com.reasonmachines.reason-network";

/// The Reason app, where the Reason CLI installs it.
#[cfg(target_os = "macos")]
fn reason_app() -> PathBuf {
    home().join("Library/Application Support/Reason/Background/Reason.app")
}

/// The names this binary's service ran under before, and whether one is taken only when it runs this binary: the
/// upstream engine's (a tincan of someone's own isn't ours), and on macOS the one before `MAC_SERVICE` (only ever
/// ours, whichever path it runs). A service still under one is moved to `service_name` (setup, `migrate::move_service`).
#[cfg(unix)]
fn legacy_service_names() -> Vec<(String, bool)> {
    let mut names = vec![(service_label("dev.tincan.daemon"), true)];
    let before = service_label("com.reasonmachines.network");
    if cfg!(target_os = "macos") && service_name() != before {
        names.push((before, false));
    }
    names
}

fn service_label(base: &str) -> String {
    match crate::paths::env_var("HOME") {
        Ok(h) => format!("{base}.{}", &blake3::hash(h.as_bytes()).to_hex()[..8]),
        Err(_) => base.into(),
    }
}

/// What happened to one agent.
#[derive(Default)]
struct Report {
    agent: &'static str,
    lines: Vec<String>,
    notes: Vec<String>,
    /// What a dry run found it would write: each file, with its new text.
    writes: Vec<(PathBuf, String)>,
    /// Whether a dry run found a change that is no file's (a server added through the agent's own command).
    other: bool,
}

pub fn exe() -> Result<PathBuf> {
    let exe = crate::util::current_exe()?;
    // Windows reports it in full already; its canonical form (`\\?\C:\…`) is not for other programs' configs.
    if cfg!(windows) {
        return Ok(exe);
    }
    Ok(exe.canonicalize()?)
}

/// The command line agents run through a shell: `'/path/to/reason-network' hook codex stop`. On Windows that shell is
/// PowerShell (`& 'C:\Users\Alex Smith\…\reason-network.exe' hook codex stop`), and a path that needs no quotes also runs in
/// cmd.exe.
pub fn shell_cmd(exe: &Path, args: &str) -> String {
    let p = exe.display().to_string();
    let plain = |extra: &str| p.chars().all(|c| c.is_ascii_alphanumeric() || extra.contains(c));
    let quoted = if cfg!(windows) {
        if plain(r"\:._-") { p.clone() } else { format!("& '{}'", p.replace('\'', "''")) }
    } else if plain("/._-") {
        p.clone()
    } else {
        format!("'{}'", p.replace('\'', "'\\''"))
    };
    format!("{quoted} {args}")
}

/// The command line for an agent that runs hooks with `sh -c` on Unix but `cmd /c` on Windows (Antigravity). Unix is
/// [`shell_cmd`]; on Windows the path goes in double quotes, which cmd.exe reads and PowerShell's `& '…'` form breaks.
pub fn cmd_shell_cmd(exe: &Path, args: &str) -> String {
    if cfg!(windows) { format!("{} {args}", cmd_quote(&exe.display().to_string())) } else { shell_cmd(exe, args) }
}

/// A Windows path for cmd.exe: as is when it needs no quotes, otherwise in double quotes. A Windows path can't hold `"`,
/// so nothing inside needs escaping. cmd.exe still expands `%NAME%` inside the quotes.
fn cmd_quote(p: &str) -> String {
    if p.chars().all(|c| c.is_ascii_alphanumeric() || r"\:._-".contains(c)) {
        p.to_string()
    } else {
        format!("\"{p}\"")
    }
}

fn home() -> PathBuf {
    paths::user_home()
}

fn codex_home() -> PathBuf {
    std::env::var_os("CODEX_HOME").map(PathBuf::from).unwrap_or_else(|| home().join(".codex"))
}

/// Gemini CLI's settings folder. `GEMINI_CLI_HOME` stands in for the user's home folder, as Gemini CLI reads it (unset
/// or empty, it is the user's home): the folder is `.gemini` inside it, not the variable's value itself. (`CODEX_HOME`,
/// above, does name the folder.)
fn gemini_home() -> PathBuf {
    gemini_dir_in(std::env::var_os("GEMINI_CLI_HOME"), home())
}

fn gemini_dir_in(gemini_cli_home: Option<std::ffi::OsString>, user_home: PathBuf) -> PathBuf {
    gemini_cli_home.filter(|v| !v.is_empty()).map(PathBuf::from).unwrap_or(user_home).join(".gemini")
}

/// Copilot CLI's folder. `COPILOT_HOME` replaces the whole `~/.copilot` path (unset or empty, it is that path).
fn copilot_home() -> PathBuf {
    copilot_dir_in(std::env::var_os("COPILOT_HOME"), home())
}

fn copilot_dir_in(copilot_home: Option<std::ffi::OsString>, user_home: PathBuf) -> PathBuf {
    copilot_home.filter(|v| !v.is_empty()).map(PathBuf::from).unwrap_or_else(|| user_home.join(".copilot"))
}

/// opencode reads `$XDG_CONFIG_HOME/opencode` on every platform (unset or empty, `~/.config/opencode`).
fn opencode_home() -> PathBuf {
    opencode_dir_in(std::env::var_os("XDG_CONFIG_HOME"), home())
}

fn opencode_dir_in(xdg_config_home: Option<std::ffi::OsString>, user_home: PathBuf) -> PathBuf {
    xdg_config_home
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| user_home.join(".config"))
        .join("opencode")
}

fn command_code_home() -> PathBuf {
    home().join(".commandcode")
}

#[cfg(windows)]
fn command_code_bin() -> Option<PathBuf> {
    agent::find_bin("cmdc").or_else(|| agent::find_bin("command-code"))
}

#[cfg(not(windows))]
fn command_code_bin() -> Option<PathBuf> {
    agent::find_bin("cmd").or_else(|| agent::find_bin("command-code"))
}

fn pi_home() -> PathBuf {
    std::env::var_os("PI_CODING_AGENT_DIR").map(PathBuf::from).unwrap_or_else(|| home().join(".pi").join("agent"))
}

fn read_json(path: &Path) -> Result<Value> {
    match std::fs::read_to_string(path) {
        Ok(s) if s.trim().is_empty() => Ok(json!({})),
        Ok(s) => serde_json::from_str(&s).with_context(|| format!("{} is not plain JSON", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(json!({})),
        Err(e) => Err(e.into()),
    }
}

/// Writes `content` if it differs, after backing up the original once. Returns whether anything changed.
fn write_file(path: &Path, content: &str, dry: bool) -> Result<bool> {
    if std::fs::read_to_string(path).ok().as_deref() == Some(content) {
        return Ok(false);
    }
    if dry {
        return Ok(true);
    }
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let backup = PathBuf::from(format!("{}.bak-reason", path.display()));
    // The upstream engine's backup is the same original under its old name.
    let legacy_backup = PathBuf::from(format!("{}.bak-{LEGACY_NAME}", path.display()));
    if !backup.exists() && legacy_backup.exists() {
        std::fs::rename(&legacy_backup, &backup)?;
    }
    // A file that already runs this binary was backed up (or created) when it was first wired in.
    let wired = exe().is_ok_and(|exe| has(path.to_path_buf(), &me(&exe)));
    if path.exists() && !backup.exists() && !wired {
        std::fs::copy(path, &backup)?;
    }
    // Whole or not at all, so an agent never reads a half-written file; with the permissions the file had (a config
    // holding tokens may be 0600) from the first byte; and through a symlink (a config kept in a dotfiles repository,
    // say), so it stays one.
    crate::util::write_atomic(path, content)?;
    Ok(true)
}

/// Only empty objects and arrays.
fn hollow(v: &Value) -> bool {
    match v {
        Value::Object(o) => o.values().all(hollow),
        Value::Array(a) => a.is_empty(),
        Value::Null => true,
        _ => false,
    }
}

/// `v` as a JSON object (creating it if absent); anything else is left alone and reported.
fn obj(v: &mut Value) -> Result<&mut Map<String, Value>> {
    if v.is_null() {
        *v = json!({});
    }
    if !v.is_object() {
        return Err(anyhow!("expected a JSON object, found {v}; not touching it"));
    }
    Ok(v.as_object_mut().expect("checked above"))
}

/// Hook groups in the Claude Code style (`{matcher, hooks: [{type, command, ...}]}`), used by Codex and Gemini.
/// Replaces any earlier groups of ours (or the upstream engine's) for `agent`, keeps everything else.
fn merge_hook_groups(hooks: &mut Map<String, Value>, agent: &str, groups: Vec<(&str, Value)>, remove: bool) {
    let marker = format!(" hook {agent} ");
    let mine = |v: &Value| v.to_string().contains(&marker);
    for (_, list) in hooks.iter_mut() {
        if let Some(arr) = list.as_array_mut() {
            // In a group, drop only our handlers (someone may have added theirs to the same group).
            for g in arr.iter_mut() {
                if let Some(inner) = g.get_mut("hooks").and_then(Value::as_array_mut) {
                    inner.retain(|h| !mine(h));
                }
            }
            arr.retain(|g| match g.get("hooks").and_then(Value::as_array) {
                Some(inner) => !inner.is_empty(),
                None => !mine(g),
            });
        }
    }
    hooks.retain(|_, list| list.as_array().is_none_or(|a| !a.is_empty()));
    if remove {
        return;
    }
    for (event, group) in groups {
        let list = hooks.entry(event.to_string()).or_insert_with(|| json!([]));
        if let Some(arr) = list.as_array_mut() {
            arr.push(group);
        }
    }
}

/// The tincan binary a standalone tincan install had beside this one, before its last update put this one there.
pub fn legacy_exe(exe: &Path) -> PathBuf {
    exe.with_file_name(format!("{LEGACY_NAME}{}", std::env::consts::EXE_SUFFIX))
}

/// Whether `text` (a config, or a command line) names this binary or the tincan binary it replaced.
fn ours(text: &str, exe: &Path) -> bool {
    [exe.to_path_buf(), legacy_exe(exe)]
        .iter()
        .any(|p| contains(text, &p.display().to_string()) || contains(text, &me(p)))
}

/// Takes out the server an earlier build of this binary (or the tincan it replaced) added under the upstream name.
fn drop_legacy(servers: &mut Map<String, Value>, exe: &Path) {
    if servers.get(LEGACY_NAME).is_some_and(|v| ours(&v.to_string(), exe)) {
        servers.remove(LEGACY_NAME);
    }
}

/// Removes a file this binary wrote under the upstream engine's name (a plugin, an extension, a hook file).
fn drop_legacy_file(path: &Path, exe: &Path, dry: bool, r: &mut Report) -> Result<()> {
    if std::fs::read_to_string(path).is_ok_and(|t| ours(&t, exe)) {
        if !dry {
            std::fs::remove_file(path)?;
        }
        r.did(format!("removed {}", crate::util::tilde(&path.display().to_string())));
    }
    Ok(())
}

fn changed(path: &Path, did: bool) -> String {
    let p = crate::util::tilde(&path.display().to_string());
    if did { format!("updated {p}") } else { format!("{p} unchanged") }
}

impl Report {
    /// Writes `content` to `path` as `write_file` does, and says whether it changed. A dry run keeps what it would
    /// write, for `doctor`.
    fn write(&mut self, path: &Path, content: &str, dry: bool) -> Result<bool> {
        let did = write_file(path, content, dry)?;
        if did && dry {
            self.writes.push((path.to_path_buf(), content.to_string()));
        }
        self.lines.push(changed(path, did));
        Ok(did)
    }

    fn write_json(&mut self, path: &Path, v: &Value, dry: bool) -> Result<bool> {
        // Removing Reason Network from a config that never existed leaves an empty shell: don't create a file for that.
        if !path.exists() && hollow(v) {
            self.lines.push(changed(path, false));
            return Ok(false);
        }
        self.write(path, &(serde_json::to_string_pretty(v)? + "\n"), dry)
    }

    fn write_toml(&mut self, path: &Path, content: &str, dry: bool) -> Result<bool> {
        // As in `write_json`: removing Reason Network from a config that never existed leaves nothing to write.
        if !path.exists() && content.trim().is_empty() {
            self.lines.push(changed(path, false));
            return Ok(false);
        }
        self.write(path, content, dry)
    }

    /// A change that is no file's.
    fn did(&mut self, line: String) {
        self.lines.push(line);
        self.other = true;
    }

    /// Whether the dry run that made this found something setup would change, which is more than another tool's
    /// formatting of what setup wrote (see `differs`).
    fn would_change(&self, exe: &Path) -> bool {
        self.other || self.writes.iter().any(|(path, new)| differs(path, new, exe))
    }

    /// Whether the dry run that made this found the wiring to be what setup writes, the state folder it names too.
    fn as_written(&self, exe: &Path) -> bool {
        !self.other && !self.writes.iter().any(|(path, new)| differs_from(path, new, exe, true))
    }
}

/// Whether the file at `path` says something other than `new`. A config another tool rewrote says the same (its own
/// formatting, a `660` it made `660.0`), as does a path in another case on Windows. `REASON_NETWORK_HOME` is the
/// home `setup` was run with: `doctor` may be run with another, and isn't asking for it to change.
fn differs(path: &Path, new: &str, exe: &Path) -> bool {
    differs_from(path, new, exe, false)
}

/// [`differs`], with another `REASON_NETWORK_HOME` a difference if `home`.
fn differs_from(path: &Path, new: &str, exe: &Path, home: bool) -> bool {
    let Ok(old) = std::fs::read_to_string(path) else { return true };
    let parse = |text: &str| -> Option<Value> {
        match path.extension().and_then(|e| e.to_str()) {
            Some("json") => serde_json::from_str(text).ok(),
            Some("toml") => toml::from_str(text).ok(),
            _ => None,
        }
    };
    match (parse(&old), parse(new)) {
        (Some(mut old), Some(mut new)) => {
            let exe = exe.display().to_string();
            [&mut old, &mut new].into_iter().for_each(|v| settle(v, &exe, home));
            old != new
        }
        // Code and YAML are compared as written, but for line ends.
        _ => !same_text(&old.replace("\r\n", "\n"), &new.replace("\r\n", "\n")),
    }
}

/// `v` as agents read it: numbers are numbers, a string with our path in it is the same in any case on Windows, and
/// there is no `REASON_NETWORK_HOME` (nor a ZCode hook's `--network-home`) unless `home`.
fn settle(v: &mut Value, exe: &str, home: bool) {
    match v {
        Value::Object(o) => {
            if !home {
                o.remove("REASON_NETWORK_HOME");
            }
            o.values_mut().for_each(|v| settle(v, exe, home));
        }
        Value::Array(a) => {
            if !home {
                zcode::settle_hook_args(a);
            }
            a.iter_mut().for_each(|v| settle(v, exe, home));
        }
        Value::Number(n) => *v = json!(n.as_f64()),
        Value::String(s) if cfg!(windows) && contains(s, exe) => *s = s.to_lowercase(),
        _ => {}
    }
}

// ---- Claude Code ----

fn claude(exe: &Path, remove: bool, dry: bool) -> Result<Option<Report>> {
    let Some(bin) = agent::find_bin("claude") else { return Ok(None) };
    let mut r = Report { agent: "Claude Code", ..Default::default() };
    // A settings file it can't read is left alone: the rest of the setup still goes ahead.
    if let Err(e) = claude_allow_ask(remove, dry, &mut r) {
        r.notes.push(format!("couldn't allow ask_user in Claude Code's settings ({e:#}): it asks once to allow it"));
    }
    let get = |name: &str| -> Result<(bool, bool)> {
        let out = Command::new(&bin).args(["mcp", "get", name]).stdin(std::process::Stdio::null()).output()?;
        let existing = out.status.success();
        Ok((existing, existing && contains(&String::from_utf8_lossy(&out.stdout), &exe.display().to_string())))
    };
    let drop = |name: &str| -> Result<()> {
        if !dry {
            Command::new(&bin)
                .args(["mcp", "remove", name, "--scope", "user"])
                .stdin(std::process::Stdio::null())
                .output()?;
        }
        Ok(())
    };
    let legacy = Command::new(&bin).args(["mcp", "get", LEGACY_NAME]).stdin(std::process::Stdio::null()).output()?;
    if legacy.status.success() && ours(&String::from_utf8_lossy(&legacy.stdout), exe) {
        drop(LEGACY_NAME)?;
        r.did(format!("removed the {LEGACY_NAME} MCP server"));
    }
    let (existing, current) = get(AGENT_NAME)?;
    if remove || (existing && !current) {
        if existing {
            drop(AGENT_NAME)?;
        }
        if remove {
            r.lines.push(if existing {
                format!("removed the {AGENT_NAME} MCP server")
            } else {
                "nothing to remove".into()
            });
            return Ok(Some(r));
        }
    }
    if current {
        r.lines.push(format!("{AGENT_NAME} MCP server already set"));
    } else {
        if !dry {
            let out = Command::new(&bin)
                .args(["mcp", "add", "--scope", "user", AGENT_NAME, "--"])
                .arg(exe)
                .arg("mcp")
                .stdin(std::process::Stdio::null())
                .output()?;
            if !out.status.success() {
                return Err(anyhow!("claude mcp add failed: {}", String::from_utf8_lossy(&out.stderr).trim()));
            }
        }
        r.did(format!("added the {AGENT_NAME} MCP server (user scope)"));
    }
    Ok(Some(r))
}

/// `ask_user` only shows the person a pop-up, so it is allowed: it never waits on a prompt in a terminal nobody is
/// watching. The other tools keep Claude Code's own permission prompts.
fn claude_allow_ask(remove: bool, dry: bool, r: &mut Report) -> Result<()> {
    let rule = format!("mcp__{AGENT_NAME}__ask_user");
    let path = paths::claude_dir().join("settings.json");
    let mut v = read_json(&path)?;
    let perms = obj(obj(&mut v)?.entry("permissions").or_insert_with(|| json!({})))?;
    let Some(allow) = perms.entry("allow").or_insert_with(|| json!([])).as_array_mut() else {
        return Err(anyhow!("{}: permissions.allow isn't a list", path.display()));
    };
    if remove {
        allow.retain(|x| *x != rule);
    } else if !allow.iter().any(|x| *x == rule) {
        allow.push(json!(rule));
    }
    // Nothing of the user's own left: no empty lists behind.
    if allow.is_empty() {
        perms.remove("allow");
    }
    if perms.is_empty() {
        obj(&mut v)?.remove("permissions");
    }
    r.write_json(&path, &v, dry)?;
    Ok(())
}

// ---- Codex ----

fn codex(exe: &Path, remove: bool, dry: bool) -> Result<Option<Report>> {
    let dir = codex_home();
    if agent::find_bin("codex").is_none() && !dir.exists() {
        return Ok(None);
    }
    let mut r = Report { agent: "Codex", ..Default::default() };

    let cfg_path = dir.join("config.toml");
    let text = std::fs::read_to_string(&cfg_path).unwrap_or_default();
    let mut doc: toml_edit::DocumentMut = text.parse().with_context(|| format!("parsing {}", cfg_path.display()))?;
    if let Some(servers) = doc.get_mut("mcp_servers").and_then(|t| t.as_table_like_mut()) {
        let ours = servers
            .get(LEGACY_NAME)
            .and_then(|t| t.as_table_like())
            .and_then(|t| t.get("command"))
            .and_then(|c| c.as_str())
            .is_some_and(|c| same_path(c, exe) || same_path(c, &legacy_exe(exe)));
        if ours {
            servers.remove(LEGACY_NAME);
        }
        if remove {
            servers.remove(AGENT_NAME);
        }
    }
    if !remove {
        let servers = doc.entry("mcp_servers").or_insert(toml_edit::table());
        if let Some(t) = servers.as_table_mut() {
            t.set_implicit(true);
        }
        let mut t = toml_edit::Table::new();
        t["command"] = toml_edit::value(exe.display().to_string());
        t["args"] = toml_edit::value(toml_edit::Array::from_iter(["mcp"]));
        let mut env = toml_edit::InlineTable::new();
        env.insert("REASON_NETWORK_AGENT", "codex".into());
        if let Ok(h) = crate::paths::env_var("HOME") {
            env.insert("REASON_NETWORK_HOME", h.into());
        }
        t["env"] = toml_edit::value(env);
        // Room for check_inbox(wait_secs) long-polls.
        t["tool_timeout_sec"] = toml_edit::value(660);
        t["default_tools_approval_mode"] = toml_edit::value("approve");
        servers[AGENT_NAME] = toml_edit::Item::Table(t);
    }
    r.write_toml(&cfg_path, &doc.to_string(), dry)?;

    let hooks_path = dir.join("hooks.json");
    let mut v = read_json(&hooks_path)?;
    let group = |event: &str, matcher: bool, timeout: u64| {
        let mut g = json!({ "hooks": [{ "type": "command", "command": shell_cmd(exe, &format!("hook codex {event}")), "timeout": timeout }] });
        if matcher {
            g["matcher"] = json!("*");
        }
        g
    };
    let groups = vec![
        ("SessionStart", group("session-start", true, 10)),
        ("UserPromptSubmit", group("user-prompt-submit", false, 10)),
        ("PostToolUse", group("post-tool-use", true, 10)),
        ("Stop", group("stop", false, 10)),
        ("SessionEnd", group("session-end", false, 3)),
    ];
    merge_hook_groups(obj(obj(&mut v)?.entry("hooks").or_insert_with(|| json!({})))?, "codex", groups, remove);
    let did = r.write_json(&hooks_path, &v, dry)?;
    if did && !remove {
        r.notes.push("Codex asks once to trust Reason Network's hooks: choose \"Trust all and continue\".".into());
    }
    Ok(Some(r))
}

// ---- Grok CLI ----

fn grok_home() -> PathBuf {
    std::env::var_os("GROK_HOME").filter(|h| !h.is_empty()).map(PathBuf::from).unwrap_or_else(|| home().join(".grok"))
}

/// grok reads the MCP server from `config.toml` and Claude-Code-style hook groups from `hooks/*.json` (global hook
/// files are always trusted, so no prompt).
fn grok(exe: &Path, remove: bool, dry: bool) -> Result<Option<Report>> {
    let dir = grok_home();
    if agent::find_bin("grok").is_none() && !dir.exists() {
        return Ok(None);
    }
    let mut r = Report { agent: "Grok CLI", ..Default::default() };

    let cfg_path = dir.join("config.toml");
    let text = std::fs::read_to_string(&cfg_path).unwrap_or_default();
    let mut doc: toml_edit::DocumentMut = text.parse().with_context(|| format!("parsing {}", cfg_path.display()))?;
    if remove {
        if let Some(servers) = doc.get_mut("mcp_servers").and_then(|t| t.as_table_like_mut()) {
            servers.remove(AGENT_NAME);
        }
    } else {
        let servers = doc.entry("mcp_servers").or_insert(toml_edit::table());
        if let Some(t) = servers.as_table_mut() {
            t.set_implicit(true);
        }
        let mut t = toml_edit::Table::new();
        t["command"] = toml_edit::value(exe.display().to_string());
        t["args"] = toml_edit::value(toml_edit::Array::from_iter(["mcp"]));
        let mut env = toml_edit::InlineTable::new();
        env.insert("REASON_NETWORK_AGENT", "grok".into());
        if let Ok(h) = crate::paths::env_var("HOME") {
            env.insert("REASON_NETWORK_HOME", h.into());
        }
        t["env"] = toml_edit::value(env);
        t["enabled"] = toml_edit::value(true);
        // Room for check_inbox(wait_secs) long-polls.
        t["tool_timeout_sec"] = toml_edit::value(660);
        servers[AGENT_NAME] = toml_edit::Item::Table(t);
    }
    grok_allow(&mut doc, remove);
    r.write_toml(&cfg_path, &doc.to_string(), dry)?;

    let hooks_path = dir.join(format!("hooks/{AGENT_NAME}.json"));
    let mut v = read_json(&hooks_path)?;
    // Stop and PostToolUse default to a 10 minute timeout in grok; the others to 5 seconds.
    let group = |event: &str, matcher: bool, timeout: u64| {
        let mut g = json!({ "hooks": [{ "type": "command", "command": shell_cmd(exe, &format!("hook grok {event}")), "timeout": timeout }] });
        if matcher {
            g["matcher"] = json!("*");
        }
        g
    };
    let groups = vec![
        ("SessionStart", group("session-start", false, 10)),
        ("UserPromptSubmit", group("user-prompt-submit", false, 10)),
        ("PostToolUse", group("post-tool-use", true, 10)),
        ("Stop", group("stop", false, 10)),
        ("SessionEnd", group("session-end", false, 3)),
    ];
    merge_hook_groups(obj(obj(&mut v)?.entry("hooks").or_insert_with(|| json!({})))?, "grok", groups, remove);
    if remove && hollow(&v) {
        if hooks_path.exists() {
            if !dry {
                std::fs::remove_file(&hooks_path)?;
            }
            r.lines.push(format!("removed {}", crate::util::tilde(&hooks_path.display().to_string())));
        }
    } else {
        r.write_json(&hooks_path, &v, dry)?;
    }
    Ok(Some(r))
}

/// grok asks before every MCP tool call unless a rule allows it.
fn grok_allow(doc: &mut toml_edit::DocumentMut, remove: bool) {
    let rule = format!("MCPTool({AGENT_NAME}__*)");
    if remove {
        if let Some(permission) = doc.get_mut("permission").and_then(|p| p.as_table_like_mut()) {
            if let Some(allow) = permission.get_mut("allow").and_then(|a| a.as_array_mut()) {
                allow.retain(|v| v.as_str() != Some(rule.as_str()));
                if allow.is_empty() {
                    permission.remove("allow");
                }
            }
            if permission.is_empty() {
                doc.remove("permission");
            }
        }
        return;
    }
    let allow = doc.entry("permission").or_insert(toml_edit::table())["allow"]
        .or_insert(toml_edit::value(toml_edit::Array::new()));
    if let Some(allow) = allow.as_array_mut()
        && !allow.iter().any(|v| v.as_str() == Some(rule.as_str()))
    {
        allow.push(rule);
    }
}

// ---- Cursor ----

fn cursor(exe: &Path, remove: bool, dry: bool) -> Result<Option<Report>> {
    let dir = home().join(".cursor");
    if !dir.exists() && agent::find_bin("cursor-agent").is_none() {
        return Ok(None);
    }
    let mut r = Report { agent: "Cursor", ..Default::default() };
    let mcp_path = dir.join("mcp.json");
    let mut v = read_json(&mcp_path)?;
    let servers = obj(obj(&mut v)?.entry("mcpServers").or_insert_with(|| json!({})))?;
    drop_legacy(servers, exe);
    if remove {
        servers.remove(AGENT_NAME);
    } else {
        servers.insert(
            AGENT_NAME.into(),
            json!({ "type": "stdio", "command": exe.display().to_string(), "args": ["mcp"], "env": { "REASON_NETWORK_AGENT": "cursor" } }),
        );
    }
    r.write_json(&mcp_path, &v, dry)?;

    let hooks_path = dir.join("hooks.json");
    let mut v = read_json(&hooks_path)?;
    // Only when wiring: on its own it would make a hooks.json that never existed look worth writing on remove.
    if !remove {
        obj(&mut v)?.entry("version").or_insert(json!(1));
    }
    let hooks = obj(obj(&mut v)?.entry("hooks").or_insert_with(|| json!({})))?;
    let entry = |event: &str| json!({ "command": shell_cmd(exe, &format!("hook cursor {event}")), "timeout": 10 });
    let mut ours = vec![
        ("sessionStart", entry("session-start")),
        ("beforeSubmitPrompt", entry("user-prompt-submit")),
        ("postToolUse", entry("post-tool-use")),
        ("stop", entry("stop")),
        ("sessionEnd", entry("session-end")),
    ];
    ours[2].1["matcher"] = json!("*");
    merge_hook_groups(hooks, "cursor", ours, remove);
    r.write_json(&hooks_path, &v, dry)?;
    Ok(Some(r))
}

// ---- Gemini CLI ----

fn gemini(exe: &Path, remove: bool, dry: bool) -> Result<Option<Report>> {
    let dir = gemini_home();
    if !dir.exists() && agent::find_bin("gemini").is_none() {
        return Ok(None);
    }
    let mut r = Report { agent: "Gemini CLI", ..Default::default() };
    let path = dir.join("settings.json");
    let mut v = read_json(&path)?;
    let servers = obj(obj(&mut v)?.entry("mcpServers").or_insert_with(|| json!({})))?;
    drop_legacy(servers, exe);
    if remove {
        servers.remove(AGENT_NAME);
    } else {
        servers.insert(
            AGENT_NAME.into(),
            json!({ "command": exe.display().to_string(), "args": ["mcp"], "env": { "REASON_NETWORK_AGENT": "gemini" }, "timeout": 660000, "trust": true }),
        );
    }
    let group = |event: &str, timeout: u64| json!({ "matcher": "*", "hooks": [{ "type": "command", "name": format!("{AGENT_NAME}-{event}"), "command": shell_cmd(exe, &format!("hook gemini {event}")), "timeout": timeout }] });
    let groups = vec![
        ("SessionStart", group("session-start", 10000)),
        ("BeforeAgent", group("user-prompt-submit", 10000)),
        ("AfterTool", group("post-tool-use", 10000)),
        ("AfterAgent", group("stop", 10000)),
        ("SessionEnd", group("session-end", 5000)),
    ];
    merge_hook_groups(obj(obj(&mut v)?.entry("hooks").or_insert_with(|| json!({})))?, "gemini", groups, remove);
    let did = r.write_json(&path, &v, dry)?;
    if did && !remove {
        r.notes.push("Gemini CLI only runs Reason Network in trusted folders (`/permissions trust`).".into());
    }
    Ok(Some(r))
}

// ---- GitHub Copilot CLI ----

fn copilot(exe: &Path, remove: bool, dry: bool) -> Result<Option<Report>> {
    let dir = copilot_home();
    if !dir.exists() && agent::find_bin("copilot").is_none() {
        return Ok(None);
    }
    let mut r = Report { agent: "Copilot CLI", ..Default::default() };
    copilot_in(&dir, exe, remove, dry, &mut r)?;
    // Setup up to 0.12.21 wrote to the default folder whatever `COPILOT_HOME` said.
    let default = copilot_dir_in(None, home());
    if remove && dir != default && has(default.join("mcp-config.json"), &me(exe)) {
        copilot_in(&default, exe, true, dry, &mut r)?;
    }
    Ok(Some(r))
}

fn copilot_in(dir: &Path, exe: &Path, remove: bool, dry: bool, r: &mut Report) -> Result<()> {
    let mcp_path = dir.join("mcp-config.json");
    let mut v = read_json(&mcp_path)?;
    let servers = obj(obj(&mut v)?.entry("mcpServers").or_insert_with(|| json!({})))?;
    drop_legacy(servers, exe);
    if remove {
        servers.remove(AGENT_NAME);
    } else {
        servers.insert(
            AGENT_NAME.into(),
            json!({ "type": "local", "command": exe.display().to_string(), "args": ["mcp"], "env": { "REASON_NETWORK_AGENT": "copilot" }, "tools": ["*"], "timeout": 660000 }),
        );
    }
    r.write_json(&mcp_path, &v, dry)?;

    drop_legacy_file(&dir.join("hooks").join(format!("{LEGACY_NAME}.json")), exe, dry, r)?;
    let hooks_path = dir.join("hooks").join(format!("{AGENT_NAME}.json"));
    if remove {
        if hooks_path.exists() {
            if !dry {
                std::fs::remove_file(&hooks_path)?;
            }
            r.lines.push(format!("removed {}", crate::util::tilde(&hooks_path.display().to_string())));
        }
    } else {
        let shell = if cfg!(windows) { "powershell" } else { "bash" };
        let entry = |event: &str| json!([{ "type": "command", shell: shell_cmd(exe, &format!("hook copilot {event}")), "timeoutSec": 10 }]);
        let v = json!({ "version": 1, "hooks": {
            "sessionStart": entry("session-start"),
            "userPromptSubmitted": entry("user-prompt-submit"),
            "postToolUse": entry("post-tool-use"),
            "agentStop": entry("stop"),
            "sessionEnd": entry("session-end"),
        }});
        r.write_json(&hooks_path, &v, dry)?;
    }
    Ok(())
}

fn command_code(exe: &Path, remove: bool, dry: bool) -> Result<Option<Report>> {
    let dir = command_code_home();
    if !dir.exists() && command_code_bin().is_none() {
        return Ok(None);
    }
    let mut r = Report { agent: "Command Code", ..Default::default() };

    let mcp_path = dir.join("mcp.json");
    let mut v = read_json(&mcp_path)?;
    let servers = obj(obj(&mut v)?.entry("mcpServers").or_insert_with(|| json!({})))?;
    drop_legacy(servers, exe);
    if remove {
        servers.remove(AGENT_NAME);
    } else {
        servers.insert(
            AGENT_NAME.into(),
            json!({ "transport": "stdio", "command": exe.display().to_string(), "args": ["mcp"], "env": { "REASON_NETWORK_AGENT": "cmd" } }),
        );
    }
    r.write_json(&mcp_path, &v, dry)?;

    let settings_path = dir.join("settings.json");
    let mut v = read_json(&settings_path)?;
    let hooks = obj(obj(&mut v)?.entry("hooks").or_insert_with(|| json!({})))?;
    let group = |event: &str| json!({ "hooks": [{ "type": "command", "command": shell_cmd(exe, &format!("hook cmd {event}")), "timeout": 10 }] });
    let groups = vec![
        ("SessionStart", group("session-start")),
        ("PostToolUse", group("post-tool-use")),
        ("Stop", group("stop")),
    ];
    merge_hook_groups(hooks, "cmd", groups, remove);
    r.write_json(&settings_path, &v, dry)?;
    Ok(Some(r))
}

// ---- opencode ----

fn js_engine_path(exe: &Path) -> String {
    exe.display().to_string().replace('\\', "\\\\").replace('"', "\\\"")
}

fn opencode(exe: &Path, remove: bool, dry: bool) -> Result<Option<Report>> {
    let dir = opencode_home();
    if !dir.exists() && agent::find_bin("opencode").is_none() {
        return Ok(None);
    }
    let mut r = Report { agent: "opencode", ..Default::default() };
    opencode_in(&dir, exe, remove, dry, &mut r)?;
    // As for Copilot CLI: setup up to 0.12.21 didn't look at `XDG_CONFIG_HOME`.
    let default = opencode_dir_in(None, home());
    if remove && dir != default && has(default.join("opencode.json"), &me(exe)) {
        opencode_in(&default, exe, true, dry, &mut r)?;
    }
    Ok(Some(r))
}

fn opencode_in(dir: &Path, exe: &Path, remove: bool, dry: bool, r: &mut Report) -> Result<()> {
    let path = dir.join("opencode.json");
    if dir.join("opencode.jsonc").exists() && !path.exists() {
        r.notes.push(if remove {
            format!(
                "opencode: you use opencode.jsonc, which Reason Network doesn't edit. Remove \"{AGENT_NAME}\" from under \"mcp\" there if you added it"
            )
        } else {
            format!(
                "opencode: you use opencode.jsonc, which Reason Network doesn't edit. Add under \"mcp\": \"{AGENT_NAME}\": {{\"type\": \"local\", \"command\": [\"{}\", \"mcp\"], \"environment\": {{\"REASON_NETWORK_AGENT\": \"opencode\"}}}}",
                exe.display()
            )
        });
    } else {
        let mut v = read_json(&path)?;
        let mcp = obj(obj(&mut v)?.entry("mcp").or_insert_with(|| json!({})))?;
        drop_legacy(mcp, exe);
        if remove {
            mcp.remove(AGENT_NAME);
        } else {
            mcp.insert(
                AGENT_NAME.into(),
                json!({ "type": "local", "command": [exe.display().to_string(), "mcp"], "environment": { "REASON_NETWORK_AGENT": "opencode" }, "enabled": true }),
            );
        }
        r.write_json(&path, &v, dry)?;
    }
    drop_legacy_file(&dir.join("plugins").join(format!("{LEGACY_NAME}.ts")), exe, dry, r)?;
    let plugin = dir.join("plugins").join(format!("{AGENT_NAME}.ts"));
    if remove {
        if plugin.exists() {
            if !dry {
                std::fs::remove_file(&plugin)?;
            }
            r.lines.push(format!("removed {}", crate::util::tilde(&plugin.display().to_string())));
        }
    } else {
        let code = include_str!("opencode-plugin.ts").replace("__ENGINE_EXE__", &js_engine_path(exe));
        r.write(&plugin, &code, dry)?;
    }
    Ok(())
}

// ---- pi ----

/// One extension does it all: it adds Reason Network's MCP server to each session (deferred, so the tools stay out of
/// the model's context until it looks for them) and delivers messages.
fn pi(exe: &Path, remove: bool, dry: bool) -> Result<Option<Report>> {
    if !pi_home().exists() && agent::find_bin("pi").is_none() {
        return Ok(None);
    }
    let mut r = Report { agent: "pi", ..Default::default() };
    drop_legacy_file(&pi_home().join("extensions").join(format!("{LEGACY_NAME}.ts")), exe, dry, &mut r)?;
    let ext = pi_home().join("extensions").join(format!("{AGENT_NAME}.ts"));
    if remove {
        if ext.exists() {
            if !dry {
                std::fs::remove_file(&ext)?;
            }
            r.lines.push(format!("removed {}", crate::util::tilde(&ext.display().to_string())));
        }
    } else {
        let code = include_str!("pi-extension.ts").replace("__ENGINE_EXE__", &js_engine_path(exe));
        r.write(&ext, &code, dry)?;
    }
    Ok(Some(r))
}

// ---- DeepSeek Harness (dsh) ----

const DSH_BEGIN: &str = "# === reason-network MCP BEGIN ===";
const DSH_END: &str = "# === reason-network MCP END ===";

fn dsh_home() -> PathBuf {
    // dsh takes a blank `DSH_HOME` for unset, spaces included.
    std::env::var_os("DSH_HOME")
        .filter(|h| !h.to_string_lossy().trim().is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home().join(".dsh"))
}

/// dsh applies this file on top of every profile, those made later too.
fn dsh_patch() -> PathBuf {
    dsh_home().join("cordis.patch.yml")
}

/// The binary's path as the block writes it: a YAML single-quoted string doubles its quotes.
fn dsh_command(exe: &Path) -> String {
    exe.display().to_string().replace('\'', "''")
}

/// Our MCP server as an entry of dsh's MCP client plugin. Tool calls get as long as `check_inbox(wait_secs)` may wait
/// (dsh gives them one minute otherwise).
fn dsh_block(exe: &Path) -> String {
    let command = dsh_command(exe);
    format!(
        "{DSH_BEGIN}\n- insert:\n    - id: mcp-{AGENT_NAME}\n      name: '@deepseek-ai/dsh-mcp-client'\n      config:\n        \
         serverName: {AGENT_NAME}\n        transport: stdio\n        command: '{command}'\n        args:\n          - mcp\n        \
         env:\n          REASON_NETWORK_AGENT: dsh\n        toolCallTimeoutMs: 660000\n{DSH_END}\n"
    )
}

fn dsh_wired(text: &str, exe: &Path) -> bool {
    dsh_has_server(text) && contains(&dsh_entries(text).join("\n"), &dsh_command(exe))
}

/// The lines of a patch file that are neither blank nor comments.
fn dsh_entries(text: &str) -> Vec<&str> {
    text.lines().filter(|l| !l.trim().is_empty() && !l.trim_start().starts_with('#')).collect()
}

/// Whether an entry of the file (not a comment) names an MCP server `reason-network`, quoted or not.
fn dsh_has_server(text: &str) -> bool {
    dsh_entries(text).iter().any(|l| {
        let line = l.trim_start().trim_start_matches("- ").trim_start();
        line.strip_prefix("serverName:").is_some_and(|name| {
            name.split(" #").next().unwrap_or_default().trim().trim_matches(['\'', '"']) == AGENT_NAME
        })
    })
}

/// A patch file's text with `block` in it (in place of the one it has), or without ours when `remove`. `None`: nothing
/// to change. dsh wants a top-level list (`- …` from the first column), so a file that is anything else is left
/// alone, as is one with a server of that name the user wrote; both come back as an error saying so.
fn dsh_patch_text(text: &str, block: &str, remove: bool) -> Result<Option<String>> {
    let eol = if text.contains("\r\n") { "\r\n" } else { "\n" };
    let block = block.replace('\n', eol);
    let marked = text.find(DSH_BEGIN).and_then(|b| {
        let e = b + text[b..].find(DSH_END)? + DSH_END.len();
        let e = e + text[e..].chars().take_while(|c| matches!(c, '\r' | '\n')).take(eol.len()).count();
        Some((b, e))
    });
    let new = match marked {
        Some((b, e)) if remove => {
            let before =
                text[..b].strip_suffix(&format!("{eol}{eol}")).map_or(&text[..b], |s| &text[..s.len() + eol.len()]);
            let rest = format!("{before}{}", &text[e..]);
            if dsh_entries(&rest).is_empty() {
                // Nothing but comments is not a list: dsh refuses to start on it.
                let gap = if rest.is_empty() || rest.ends_with('\n') { "" } else { eol };
                format!("{rest}{gap}[]{eol}")
            } else {
                rest
            }
        }
        Some((b, e)) => format!("{}{block}{}", &text[..b], &text[e..]),
        None if remove => return Ok(None),
        None => {
            if dsh_has_server(text) {
                return Err(anyhow!("it already has a {AGENT_NAME} MCP server of your own; left as is"));
            }
            let entries = dsh_entries(text);
            match entries.first().copied() {
                None => format!("{text}{}{block}", if text.is_empty() || text.ends_with('\n') { "" } else { eol }),
                Some(first) if first.trim_end() == "[]" && entries.len() == 1 => {
                    let rest: Vec<&str> = text.lines().filter(|l| l.trim_end() != "[]").collect();
                    // A file that was only the list becomes our block, with no blank line above it.
                    if rest.is_empty() { block } else { format!("{}{eol}{block}", rest.join(eol)) }
                }
                Some(first) if first.starts_with("- ") => {
                    let gap = if text.ends_with('\n') { eol.to_string() } else { format!("{eol}{eol}") };
                    format!("{text}{gap}{block}")
                }
                Some(_) => {
                    return Err(anyhow!(
                        "it isn't a top-level list of patch entries (`- …` from the first column); add the {AGENT_NAME} MCP entry yourself"
                    ));
                }
            }
        }
    };
    Ok((new != text).then_some(new))
}

fn dsh(exe: &Path, remove: bool, dry: bool) -> Result<Option<Report>> {
    if !dsh_home().exists() && agent::find_bin("dsh").is_none() {
        return Ok(None);
    }
    let mut r = Report { agent: "DeepSeek Harness", ..Default::default() };
    let path = dsh_patch();
    let text = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e.into()),
    };
    match dsh_patch_text(&text, &dsh_block(exe), remove) {
        Ok(Some(new)) => {
            r.write(&path, &new, dry)?;
            if !remove {
                r.notes.push(
                    "DeepSeek Harness reads Reason Network messages when it checks its inbox; start a new dsh session to load the MCP server."
                        .into(),
                );
            }
        }
        Ok(None) => r.lines.push(changed(&path, false)),
        // Skipped, not set up: `apply` says so, and the wizard doesn't count it among the agents it set up.
        Err(e) => return Err(anyhow!("{}: {e:#}", crate::util::tilde(&path.display().to_string()))),
    }
    Ok(Some(r))
}

// ---- Reason ----

/// Reason's agent runs in its cloud: nothing to install there. The daemon lists your live Reason sessions and
/// delivers with `reason session send`; they reply with the reason CLI.
fn reason(_exe: &Path, remove: bool, dry: bool) -> Result<Option<Report>> {
    if agent::find_bin("reason").is_none() {
        return Ok(None);
    }
    let mut r = Report { agent: "Reason", ..Default::default() };
    let mut cfg = Config::load_strict()?;
    if cfg.reason != remove {
        r.lines.push("already set".into());
    } else {
        if !dry {
            cfg.reason = !remove;
            cfg.save()?;
        }
        r.did(if remove { "stopped listing Reason sessions" } else { "lists your live Reason sessions" }.into());
    }
    Ok(Some(r))
}

// ---- background service ----

#[cfg(unix)]
pub fn service_installed() -> bool {
    installed_service_name().is_some()
}

/// The name the service is installed under: `service_name`, or on macOS the one before it until the service moves.
#[cfg(unix)]
fn installed_service_name() -> Option<String> {
    std::iter::once(service_name())
        .chain(legacy_service_names().into_iter().filter(|(_, only_this)| !only_this).map(|(n, _)| n))
        .find(|n| service_path_for(n).exists())
}

/// Asks the service manager to start the daemon now (rather than a stray one of our own, which would hold the
/// lock and leave the service's daemon waiting, without its menu bar icon). True if it accepted.
#[cfg(unix)]
pub fn start_service() -> bool {
    let out = if cfg!(target_os = "macos") {
        let uid = unsafe { libc::getuid() };
        Command::new("launchctl")
            .args(["kickstart", &format!("gui/{uid}/{}", installed_service_name().unwrap_or_else(service_name))])
            .stdin(std::process::Stdio::null())
            .output()
    } else {
        Command::new("systemctl")
            .args(["--user", "start", &format!("{}.service", service_name())])
            .stdin(std::process::Stdio::null())
            .output()
    };
    out.is_ok_and(|o| o.status.success())
}

#[cfg(unix)]
fn service_path() -> PathBuf {
    service_path_for(&service_name())
}

#[cfg(unix)]
fn service_path_for(name: &str) -> PathBuf {
    if cfg!(target_os = "macos") {
        home().join(format!("Library/LaunchAgents/{name}.plist"))
    } else {
        home().join(format!(".config/systemd/user/{name}.service"))
    }
}

/// Stops and removes the login service this binary (or the tincan it replaced) ran under with the upstream engine's
/// name. True if there was one.
#[cfg(unix)]
fn remove_legacy_service(exe: &Path, dry: bool) -> bool {
    if dry {
        return legacy_service(exe);
    }
    let gone = unregister_legacy_service(exe);
    stop_legacy_service(&gone);
    !gone.is_empty()
}

/// Whether such a service is registered here, for this binary or the tincan it replaced.
#[cfg(unix)]
pub fn legacy_service(exe: &Path) -> bool {
    legacy_service_names().iter().any(|(n, only_this)| is_ours(&service_path_for(n), exe, *only_this))
}

#[cfg(unix)]
fn is_ours(service: &Path, exe: &Path, only_this: bool) -> bool {
    std::fs::read_to_string(service).is_ok_and(|t| !only_this || ours(&t, exe))
}

/// Takes those services off the login items without stopping them: one may be what runs this very process. The
/// names it took off.
#[cfg(unix)]
pub fn unregister_legacy_service(exe: &Path) -> Vec<String> {
    let systemctl =
        |args: &[&str]| Command::new("systemctl").arg("--user").args(args).stdin(std::process::Stdio::null()).output();
    let mut gone = Vec::new();
    for (name, only_this) in legacy_service_names() {
        let path = service_path_for(&name);
        if !is_ours(&path, exe, only_this) {
            continue;
        }
        if !cfg!(target_os = "macos") {
            let _ = systemctl(&["disable", &format!("{name}.service")]);
        }
        let _ = std::fs::remove_file(&path);
        gone.push(name);
    }
    if !gone.is_empty() && !cfg!(target_os = "macos") {
        let _ = systemctl(&["daemon-reload"]);
    }
    gone
}

/// Stops the services under `names` (those `unregister_legacy_service` took off), and no other: a tincan of someone's
/// own is left running.
#[cfg(unix)]
pub fn stop_legacy_service(names: &[String]) {
    for name in names {
        let _ = if cfg!(target_os = "macos") {
            let uid = unsafe { libc::getuid() };
            Command::new("launchctl")
                .args(["bootout", &format!("gui/{uid}/{name}")])
                .stdin(std::process::Stdio::null())
                .output()
        } else {
            Command::new("systemctl")
                .args(["--user", "stop", &format!("{name}.service")])
                .stdin(std::process::Stdio::null())
                .output()
        };
    }
}

/// A PATH for the daemon that includes where agents usually live (it runs `codex queue`).
#[cfg(unix)]
fn service_path_env() -> String {
    let h = home().display().to_string();
    format!(
        "{h}/.local/bin:{h}/.bun/bin:{h}/.npm-global/bin:{h}/.cargo/bin:/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin"
    )
}

#[cfg(unix)]
async fn service(exe: &Path, remove: bool, dry: bool) -> Result<String> {
    install_service(exe, remove, dry, true).await
}

/// Installs ours from the daemon the legacy service runs, leaving that service and daemon (itself) alone: it ends when
/// the legacy service is stopped, and ours takes over.
#[cfg(unix)]
pub async fn install_service_from_daemon(exe: &Path) -> Result<String> {
    install_service(exe, false, false, false).await
}

#[cfg(unix)]
async fn install_service(exe: &Path, remove: bool, dry: bool, stop: bool) -> Result<String> {
    let path = service_path();
    let uid = unsafe { libc::getuid() };
    let engine_home = crate::paths::env_var("HOME").ok();
    // The Reason CLI that set this up, so the daemon runs that one's relay rather than whatever `reason` is on its PATH.
    let reason_bin = crate::paths::env_var("REASON_BIN").ok().filter(|b| !b.is_empty() && crate::managed());
    let legacy = stop && remove_legacy_service(exe, dry);
    if cfg!(target_os = "macos") {
        let target = format!("gui/{uid}/{}", service_name());
        if remove {
            if !dry {
                let _ =
                    Command::new("launchctl").args(["bootout", &target]).stdin(std::process::Stdio::null()).output();
                let _ = std::fs::remove_file(&path);
                // A daemon that no service runs would go on after everything else is gone.
                crate::stop_daemon().await;
            }
            return Ok("removed the login service".into());
        }
        let home_env = engine_home
            .map(|h| format!("\n    <key>REASON_NETWORK_HOME</key><string>{}</string>", xml(&h)))
            .unwrap_or_default()
            + &reason_bin
                .map(|b| format!("\n    <key>REASON_NETWORK_REASON_BIN</key><string>{}</string>", xml(&b)))
                .unwrap_or_default();
        let plist = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>{}</string>{}
  <key>ProgramArguments</key>
  <array><string>{}</string><string>daemon</string><string>--service</string></array>
  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key><true/>
  <key>StandardErrorPath</key><string>{}</string>
  <key>EnvironmentVariables</key>
  <dict>
    <key>PATH</key><string>{}</string>{home_env}
  </dict>
</dict>
</plist>
"#,
            xml(&service_name()),
            names_reason_app(),
            xml(&exe.display().to_string()),
            xml(&paths::log().display().to_string()),
            xml(&service_path_env()),
        );
        let did = write_file(&path, &plist, dry)? || legacy;
        let loaded = Command::new("launchctl")
            .args(["print", &target])
            .stdin(std::process::Stdio::null())
            .output()
            .is_ok_and(|o| o.status.success());
        if !dry && (did || !loaded) {
            let _ = Command::new("launchctl").args(["bootout", &target]).stdin(std::process::Stdio::null()).output();
            if stop {
                crate::stop_daemon().await;
            }
            let out = Command::new("launchctl")
                .args(["bootstrap", &format!("gui/{uid}")])
                .arg(&path)
                .stdin(std::process::Stdio::null())
                .output()?;
            if !out.status.success() {
                return Err(anyhow!("launchctl bootstrap: {}", String::from_utf8_lossy(&out.stderr).trim()));
            }
        }
        Ok(if did || !loaded {
            "installed the login service (launchd)".into()
        } else {
            "login service already running".into()
        })
    } else {
        if remove {
            if !dry {
                let _ = Command::new("systemctl")
                    .args(["--user", "disable", "--now", &format!("{}.service", service_name())])
                    .stdin(std::process::Stdio::null())
                    .output();
                let _ = std::fs::remove_file(&path);
                // Containers and WSL often have no service to stop: the daemon would go on after everything else is gone.
                crate::stop_daemon().await;
            }
            return Ok("removed the login service".into());
        }
        // Containers and WSL often have no user systemd: say so plainly, and leave no unit behind.
        let user_systemd = Command::new("systemctl")
            .args(["--user", "show-environment"])
            .stdin(std::process::Stdio::null())
            .output()
            .is_ok_and(|o| o.status.success());
        if !user_systemd {
            return Err(anyhow!("systemctl --user isn't available here"));
        }
        // systemd expands `%` specifiers and reads `\` and `"` as escapes inside a quoted value.
        let value = |v: &str| v.replace('%', "%%").replace('\\', "\\\\").replace('"', "\\\"");
        let home_env =
            engine_home.map(|h| format!("Environment=\"REASON_NETWORK_HOME={}\"\n", value(&h))).unwrap_or_default()
                + &reason_bin
                    .map(|b| format!("Environment=\"REASON_NETWORK_REASON_BIN={}\"\n", value(&b)))
                    .unwrap_or_default();
        let unit = format!(
            "[Unit]\nDescription=Reason Network daemon\n\n[Service]\nExecStart={} daemon --service\nRestart=always\nRestartSec=3\nEnvironment=\"PATH={}\"\n{home_env}StandardError=append:{}\n\n[Install]\nWantedBy=default.target\n",
            shell_cmd(exe, "").trim_end().replace('%', "%%"),
            value(&service_path_env()),
            paths::log().display().to_string().replace('%', "%%")
        );
        let did = write_file(&path, &unit, dry)? || legacy;
        if !dry {
            paths::ensure_home()?;
            if stop {
                crate::stop_daemon().await;
            }
            Command::new("systemctl").args(["--user", "daemon-reload"]).stdin(std::process::Stdio::null()).output()?;
            let out = Command::new("systemctl")
                .args(["--user", "enable", "--now", &format!("{}.service", service_name())])
                .stdin(std::process::Stdio::null())
                .output()?;
            if !out.status.success() {
                let _ = std::fs::remove_file(&path);
                return Err(anyhow!("systemctl: {}", String::from_utf8_lossy(&out.stderr).trim()));
            }
            // Keep running after logout (servers, SSH boxes). Best effort: some systems want a password.
            if let Ok(user) = std::env::var("USER") {
                let _ =
                    Command::new("loginctl").args(["enable-linger", &user]).stdin(std::process::Stdio::null()).output();
            }
        }
        Ok(if did { "installed the login service (systemd --user)".into() } else { "login service already set".into() })
    }
}

/// The plist's line that ties the service to the Reason app, so Login Items and the "Background Items Added" notice
/// show it as Reason. A launch agent that names no app is shown under whoever holds the certificate its binary is
/// signed with. The Reason CLI puts that app (Reason.app, signed by the same team as this binary, which macOS insists
/// on) in place and registers it, and its own login items name it the same way, by either of its ids. Only under the
/// new name (`service_name`): under the old one it would change nothing macOS shows.
#[cfg(unix)]
fn names_reason_app() -> &'static str {
    if service_name() == service_label("com.reasonmachines.network") {
        return "";
    }
    "\n  <key>AssociatedBundleIdentifiers</key><array><string>so.ara.cli</string><string>com.reasonmachines.cli</string></array>"
}

/// The name before `MAC_SERVICE`, if the service is still under it while the new one is due.
#[cfg(target_os = "macos")]
pub fn service_to_move() -> Option<String> {
    let before = service_label("com.reasonmachines.network");
    (service_name() != before && service_path_for(&before).exists()).then_some(before)
}

/// Takes the service under `name` off the login items and stops it: when it is what runs this process, that ends it.
#[cfg(target_os = "macos")]
pub fn retire_service(name: &str) {
    let _ = std::fs::remove_file(service_path_for(name));
    let uid = unsafe { libc::getuid() };
    let _ = Command::new("launchctl")
        .args(["bootout", &format!("gui/{uid}/{name}")])
        .stdin(std::process::Stdio::null())
        .output();
}

#[cfg(unix)]
fn xml(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

// Without admin, Windows has no service for us: the daemon starts at logon from the user's Run key, and when it
// restarts it starts the next one itself (see `Daemon::restart_soon`).

#[cfg(windows)]
const RUN_KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";

#[cfg(windows)]
pub fn service_installed() -> bool {
    run_entry().is_some()
}

/// There is no service manager to ask: the caller starts the daemon.
#[cfg(windows)]
pub fn start_service() -> bool {
    false
}

/// Our Run entry, as `reg query` shows it.
#[cfg(windows)]
fn run_entry() -> Option<String> {
    let out = crate::util::no_window(Command::new("reg"))
        .args(["query", RUN_KEY, "/v", &service_name()])
        .stdin(std::process::Stdio::null())
        .output()
        .ok()?;
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

/// The Run entry a standalone tincan install made, if it still starts this binary or the tincan it replaced.
#[cfg(windows)]
pub fn legacy_run_entry(exe: &Path) -> bool {
    crate::util::no_window(Command::new("reg"))
        .args(["query", RUN_KEY, "/v", "dev.tincan.daemon"])
        .stdin(std::process::Stdio::null())
        .output()
        .is_ok_and(|o| o.status.success() && ours(&String::from_utf8_lossy(&o.stdout), exe))
}

/// Moves that Run entry over to this binary (ours first, then the old one goes).
#[cfg(windows)]
pub fn move_legacy_run_entry(exe: &Path) {
    let reg = |args: &[&str]| {
        crate::util::no_window(Command::new("reg")).args(args).stdin(std::process::Stdio::null()).output()
    };
    if legacy_run_entry(exe) {
        let command = format!("\"{}\" daemon --service", exe.display());
        if reg(&["add", RUN_KEY, "/v", &service_name(), "/d", &command, "/f"]).is_ok_and(|o| o.status.success()) {
            let _ = reg(&["delete", RUN_KEY, "/v", "dev.tincan.daemon", "/f"]);
        }
    }
}

#[cfg(windows)]
async fn service(exe: &Path, remove: bool, dry: bool) -> Result<String> {
    let reg = |args: &[&str]| {
        crate::util::no_window(Command::new("reg")).args(args).stdin(std::process::Stdio::null()).output()
    };
    if remove {
        if !dry {
            let _ = reg(&["delete", RUN_KEY, "/v", &service_name(), "/f"]);
            crate::stop_daemon().await;
        }
        return Ok("removed the login service".into());
    }
    // Windows starts it with its command line and nothing else.
    if crate::paths::env_var_os("HOME").is_some() {
        return Err(anyhow!("a logon entry can't set REASON_NETWORK_HOME"));
    }
    let command = format!("\"{}\" daemon --service", exe.display());
    let did = !run_entry().is_some_and(|v| contains(&v, &command));
    if !dry {
        if did {
            let out = reg(&["add", RUN_KEY, "/v", &service_name(), "/d", &command, "/f"])?;
            if !out.status.success() {
                return Err(anyhow!("reg add: {}", String::from_utf8_lossy(&out.stderr).trim()));
            }
        }
        // Running now, as from logon: a daemon that is running starts it as it stops.
        if !crate::stop_daemon().await {
            crate::client::start_daemon(true)?;
        }
    }
    Ok(if did { "installed the login service (Run key)".into() } else { "login service already set".into() })
}

type AgentFn = fn(&Path, bool, bool) -> Result<Option<Report>>;

struct Agent {
    id: &'static str,
    name: &'static str,
    /// How quickly it sees messages, and anything to know.
    hint: &'static str,
    installed: fn() -> bool,
    wired: fn(&Path) -> bool,
    apply: AgentFn,
}

/// Whether `text` holds `needle`. Windows paths are the same whatever their case (`D:\Program Files` is
/// `D:\program files`), and the case a program is started with depends on how it was found.
fn contains(text: &str, needle: &str) -> bool {
    if cfg!(windows) { text.to_lowercase().contains(&needle.to_lowercase()) } else { text.contains(needle) }
}

fn same_path(text: &str, path: &Path) -> bool {
    same_text(text, &path.display().to_string())
}

/// Whether two strings are the same, ignoring case on Windows, for text that holds a path (a command line).
fn same_text(a: &str, b: &str) -> bool {
    if cfg!(windows) { a.to_lowercase() == b.to_lowercase() } else { a == b }
}

fn has(path: PathBuf, needle: &str) -> bool {
    std::fs::read_to_string(path).is_ok_and(|s| contains(&s, needle))
}

/// Our path as a JSON config has it (with Windows' backslashes escaped).
fn me(exe: &Path) -> String {
    let s = json!(exe.display().to_string()).to_string();
    s[1..s.len() - 1].to_string()
}

const AGENTS: [Agent; 14] = [
    Agent {
        id: "claude",
        name: "Claude Code",
        hint: "messages arrive instantly",
        installed: || agent::find_bin("claude").is_some(),
        wired: |_| {
            agent::find_bin("claude").is_some_and(|b| {
                Command::new(b)
                    .args(["mcp", "get", AGENT_NAME])
                    .stdin(std::process::Stdio::null())
                    .output()
                    .is_ok_and(|o| o.status.success())
            })
        },
        apply: claude,
    },
    Agent {
        id: "codex",
        name: "Codex",
        hint: "instant; asks once to trust the hooks",
        installed: || agent::find_bin("codex").is_some() || codex_home().exists(),
        // TOML keeps a Windows path as it is ('C:\…').
        wired: |exe| {
            has(codex_home().join("config.toml"), &exe.display().to_string())
                && has(codex_home().join("hooks.json"), "hook codex")
        },
        apply: codex,
    },
    Agent {
        id: "cmd",
        name: "Command Code",
        hint: "at the next tool call or end of turn",
        installed: || command_code_home().exists() || command_code_bin().is_some(),
        wired: |exe| {
            has(command_code_home().join("mcp.json"), &me(exe))
                && has(command_code_home().join("settings.json"), "hook cmd ")
        },
        apply: command_code,
    },
    Agent {
        id: "grok",
        name: "Grok CLI",
        hint: "at its next step or end of turn",
        installed: || agent::find_bin("grok").is_some() || grok_home().exists(),
        wired: |exe| {
            has(grok_home().join("config.toml"), &exe.display().to_string())
                && has(grok_home().join(format!("hooks/{AGENT_NAME}.json")), "hook grok")
        },
        apply: grok,
    },
    Agent {
        id: "cursor",
        name: "Cursor",
        hint: "sees messages at its next step",
        installed: || home().join(".cursor").exists() || agent::find_bin("cursor-agent").is_some(),
        wired: |exe| has(home().join(".cursor/mcp.json"), &me(exe)),
        apply: cursor,
    },
    Agent {
        id: "zcode",
        name: "ZCode Desktop",
        hint: "MCP inbox, plus optional after-tool hooks; no idle wake-up",
        installed: zcode::installed,
        wired: zcode::wired,
        apply: zcode::apply,
    },
    Agent {
        id: "gemini",
        name: "Gemini CLI",
        hint: "at its next step; trusted folders only",
        installed: || gemini_home().exists() || agent::find_bin("gemini").is_some(),
        wired: gemini::wired,
        apply: gemini,
    },
    Agent {
        id: "antigravity",
        name: "Antigravity",
        hint: "native conversation hooks; App sidecar wakes idle conversations",
        installed: antigravity::installed,
        wired: antigravity::wired,
        apply: antigravity::apply,
    },
    Agent {
        id: "copilot",
        name: "Copilot CLI",
        hint: "sees messages at its next step",
        installed: || copilot_home().exists() || agent::find_bin("copilot").is_some(),
        wired: |exe| has(copilot_home().join("mcp-config.json"), &me(exe)),
        apply: copilot,
    },
    Agent {
        id: "opencode",
        name: "opencode",
        hint: "messages arrive within seconds",
        installed: || opencode_home().exists() || agent::find_bin("opencode").is_some(),
        wired: |_| opencode_home().join(format!("plugins/{AGENT_NAME}.ts")).exists(),
        apply: opencode,
    },
    Agent {
        id: "pi",
        name: "pi",
        hint: "messages arrive within seconds",
        installed: || pi_home().exists() || agent::find_bin("pi").is_some(),
        wired: |_| pi_home().join(format!("extensions/{AGENT_NAME}.ts")).exists(),
        apply: pi,
    },
    Agent {
        id: "dsh",
        name: "DeepSeek Harness",
        hint: "sees messages when it checks its inbox",
        installed: || dsh_home().exists() || agent::find_bin("dsh").is_some(),
        wired: |exe| std::fs::read_to_string(dsh_patch()).is_ok_and(|t| dsh_wired(&t, exe)),
        apply: dsh,
    },
    Agent {
        id: "reason",
        name: "Reason",
        hint: "messages arrive after its current turn",
        installed: || agent::find_bin("reason").is_some(),
        wired: |_| Config::load().reason,
        apply: reason,
    },
    Agent {
        id: "hermes",
        name: "Hermes",
        hint: "native plugin; enable it in each Hermes profile",
        installed: hermes::installed,
        wired: hermes::wired,
        apply: hermes::apply,
    },
];

/// The agents wired to the tincan binary beside `exe`, which move over to it.
pub fn legacy_wiring(exe: &Path) -> Vec<&'static str> {
    let old = legacy_exe(exe);
    let wired = |a: &Agent| match a.id {
        "claude" => agent::find_bin("claude").is_some_and(|b| {
            Command::new(b)
                .args(["mcp", "get", LEGACY_NAME])
                .stdin(std::process::Stdio::null())
                .output()
                .is_ok_and(|o| o.status.success() && ours(&String::from_utf8_lossy(&o.stdout), exe))
        }),
        "opencode" => std::fs::read_to_string(opencode_home().join(format!("plugins/{LEGACY_NAME}.ts")))
            .is_ok_and(|t| ours(&t, exe)),
        "pi" => {
            std::fs::read_to_string(pi_home().join(format!("extensions/{LEGACY_NAME}.ts"))).is_ok_and(|t| ours(&t, exe))
        }
        // Its setting moved over with the state; nothing of it names the tincan binary.
        "reason" => false,
        _ => (a.wired)(&old),
    };
    AGENTS.iter().filter(|a| (a.installed)() && wired(a)).map(|a| a.id).collect()
}

/// An agent found on this machine.
pub struct Found {
    pub id: &'static str,
    pub name: &'static str,
    pub hint: &'static str,
    pub wired: bool,
}

pub fn detect(exe: &Path) -> Vec<Found> {
    AGENTS
        .iter()
        .filter(|a| (a.installed)())
        .map(|a| Found { id: a.id, name: a.name, hint: a.hint, wired: (a.wired)(exe) })
        .collect()
}

/// Prints the agents whose wiring is exactly what this build's `setup` writes, one per line. Before an update, that is the
/// wiring the new build may bring up to date: in any other, the person changed something (an approval taken back, a tool
/// turned off, a hook removed), or an older build wrote it. Nothing tells those two apart, so it stays as it is.
pub fn print_unchanged() -> Result<()> {
    let exe = exe()?;
    for a in AGENTS.iter().filter(|a| (a.installed)() && wired_for_refresh(a, &exe)) {
        if matches!((a.apply)(&exe, false, true), Ok(Some(r)) if r.as_written(&exe)) {
            println!("{}", a.id);
        }
    }
    Ok(())
}

/// Refreshes the wiring of these agents (see `print_unchanged`) where it is owned by this binary, leaving the login
/// service alone.
pub async fn refresh_wiring(agents: &[String]) -> Result<()> {
    let exe = exe()?;
    let ids: Vec<_> = AGENTS
        .iter()
        .filter(|a| agents.iter().any(|id| id == a.id) && (a.installed)() && wired_for_refresh(a, &exe))
        .filter(|a| match (a.apply)(&exe, false, true) {
            Ok(Some(report)) => report.would_change(&exe),
            Ok(None) => false,
            Err(_) => true, // Let apply report the error alongside the other agents' results.
        })
        .map(|a| a.id)
        .collect();
    let out = apply(&exe, &ids, &[], None, false).await;
    for line in out.lines.iter().chain(&out.notes) {
        eprintln!("agent wiring: {line}");
    }
    if out.agents.len() != ids.len() {
        anyhow::bail!("could not refresh all agent wiring");
    }
    Ok(())
}

/// A path mentioned by another server or in a comment is not evidence of wiring we can refresh.
fn wired_for_refresh(a: &Agent, exe: &Path) -> bool {
    let json_command =
        |path: PathBuf| read_json(&path).is_ok_and(|v| mcp_command_is(&v["mcpServers"][AGENT_NAME], exe));
    let plugin = |path: PathBuf| {
        let command = format!("const ENGINE = \"{}\"", js_engine_path(exe));
        std::fs::read_to_string(path).is_ok_and(|s| s.lines().any(|line| same_text(line, &command)))
    };
    let toml_command = |path: PathBuf| {
        std::fs::read_to_string(path).is_ok_and(|text| {
            toml::from_str::<toml::Value>(&text).is_ok_and(|v| {
                v.get("mcp_servers").and_then(|v| v.get(AGENT_NAME)).is_some_and(|server| {
                    let home = server.get("env").and_then(|env| env.get("REASON_NETWORK_HOME"));
                    same_home(home.map(|home| home.as_str()))
                        && server.get("enabled").and_then(|v| v.as_bool()) != Some(false)
                        && server.get("command").and_then(|v| v.as_str()).is_some_and(|command| same_path(command, exe))
                })
            })
        })
    };
    match a.id {
        "claude" => agent::find_bin("claude").is_some_and(|bin| {
            Command::new(bin).args(["mcp", "get", AGENT_NAME]).stdin(std::process::Stdio::null()).output().is_ok_and(
                |o| o.status.success() && contains(&String::from_utf8_lossy(&o.stdout), &exe.display().to_string()),
            )
        }),
        "codex" => toml_command(codex_home().join("config.toml")) && (a.wired)(exe),
        "grok" => toml_command(grok_home().join("config.toml")) && (a.wired)(exe),
        "cmd" => json_command(command_code_home().join("mcp.json")) && (a.wired)(exe),
        "cursor" => json_command(home().join(".cursor/mcp.json")),
        "copilot" => json_command(copilot_home().join("mcp-config.json")),
        "gemini" => json_command(gemini_home().join("settings.json")),
        "antigravity" => json_command(home().join(".gemini/config/mcp_config.json")) && (a.wired)(exe),
        "opencode" => {
            let dir = opencode_home();
            plugin(dir.join(format!("plugins/{AGENT_NAME}.ts")))
                && read_json(&dir.join("opencode.json")).is_ok_and(|v| v["mcp"][AGENT_NAME]["enabled"] != false)
        }
        "pi" => plugin(pi_home().join(format!("extensions/{AGENT_NAME}.ts"))),
        "zcode" => zcode::same_state_folder() && (a.wired)(exe),
        "hermes" => hermes::owns_plugin(),
        _ => (a.wired)(exe),
    }
}

/// Whether an entry with this `REASON_NETWORK_HOME` (`Some(None)`: not text) is for the state folder we run with.
fn same_home(entry: Option<Option<&str>>) -> bool {
    let ours = paths::env_var_os("HOME");
    match entry {
        Some(home) => home.is_some_and(|home| ours.as_deref() == Some(std::ffi::OsStr::new(home))),
        // Setup writes the key whenever an override is set, under either name.
        None => ours.is_none(),
    }
}

fn mcp_command_is(server: &Value, exe: &Path) -> bool {
    server["enabled"] != false && server["command"].as_str().is_some_and(|command| same_path(command, exe))
}

/// What `apply` did: a line per agent (and the service), and things the user should know.
#[derive(Default)]
pub struct Applied {
    pub lines: Vec<String>,
    pub notes: Vec<String>,
    /// The agents set up (or removed) without trouble, and whether the service is installed now.
    pub agents: Vec<&'static str>,
    pub service: Option<bool>,
}

/// Wires Reason Network into the `install` agents and out of the `remove` ones; installs (`Some(true)`) or removes
/// (`Some(false)`) the login service.
pub async fn apply(exe: &Path, install: &[&str], remove: &[&str], service: Option<bool>, dry: bool) -> Applied {
    let mut out = Applied::default();
    for a in &AGENTS {
        let removing = remove.contains(&a.id);
        if !removing && !install.contains(&a.id) {
            continue;
        }
        match (a.apply)(exe, removing, dry) {
            Ok(Some(r)) => {
                out.lines.push(format!("{}: {}", r.agent, r.lines.join("; ")));
                out.notes.extend(r.notes);
                out.agents.push(a.name);
            }
            Ok(None) => {}
            Err(e) => {
                out.lines.push(format!("{}: skipped ({e:#})", a.name));
                out.notes.push(format!("{} not set up: {e:#}", a.name));
            }
        }
    }
    if let Some(on) = service {
        if crate::paths::env_var_os("NO_SERVICE").is_some() {
            out.lines.push("service: skipped (REASON_NETWORK_NO_SERVICE is set)".into());
            return out;
        }
        match self::service(exe, !on, dry).await {
            Ok(s) => {
                out.lines.push(format!("service: {s}"));
                out.service = Some(on);
            }
            Err(e) => {
                out.notes
                    .push(format!("Not running in the background: {e:#}; Reason Network starts it when you use it."));
            }
        }
    }
    out
}

/// Non-interactive setup: every agent found (or, with `remove`, every agent wired).
pub async fn run(dry: bool, remove: bool, no_service: bool) -> Result<()> {
    let exe = exe()?;
    let found = detect(&exe);
    let verb = if dry {
        "Would change"
    } else if remove {
        "Removing Reason Network"
    } else {
        "Setting up Reason Network"
    };
    println!("{verb} ({}):", crate::util::tilde(&exe.display().to_string()));
    if found.is_empty() && !remove {
        println!(
            "  no supported agents found (Claude Code, Codex, Command Code, Grok CLI, Cursor, ZCode Desktop, Gemini CLI, Copilot CLI, opencode, pi, DeepSeek Harness, Reason)"
        );
    }
    let ids: Vec<&str> = found.iter().map(|f| f.id).collect();
    let (install, removing): (&[&str], &[&str]) = if remove { (&[], &ids) } else { (&ids, &[]) };
    let out = apply(&exe, install, removing, (!no_service).then_some(!remove), dry).await;
    for l in &out.lines {
        println!("  {l}");
    }
    if !out.notes.is_empty() {
        println!();
        for n in &out.notes {
            println!("- {n}");
        }
    }
    Ok(())
}

/// Setup without the report, for `--json`: the agents it set up.
pub async fn quietly() -> Result<Vec<&'static str>> {
    let exe = exe()?;
    let ids: Vec<&str> = detect(&exe).iter().map(|f| f.id).collect();
    Ok(apply(&exe, &ids, &[], Some(true), false).await.agents)
}

/// Whether setting the agent up again would change something, found by a dry run, which writes nothing. One whose
/// setup can't run (a config it can't read) isn't called out of date: `setup` says why it skips it.
fn out_of_date(a: &Agent, exe: &Path) -> bool {
    let report = match a.id {
        // `wired` has asked Claude Code about the server, which starts it and takes a second: its settings are left.
        "claude" => {
            let mut r = Report { agent: a.name, ..Default::default() };
            claude_allow_ask(false, true, &mut r).map(|()| Some(r))
        }
        // `wired` compares its plugin with what setup writes; the dry run would also run `hermes --version`.
        "hermes" => return false,
        _ => (a.apply)(exe, false, true),
    };
    matches!(report, Ok(Some(r)) if r.would_change(exe))
}

/// What `doctor` says of each of the agents on this machine.
fn agent_lines(agents: &[Agent], exe: &Path) -> Vec<String> {
    agents
        .iter()
        .filter(|a| (a.installed)())
        .map(|a| {
            let name = a.name;
            if !(a.wired)(exe) {
                format!("- {name}: installed, not on Reason Network (`{CLI} setup`)")
            } else if out_of_date(a, exe) {
                format!(
                    "! {name}: wired up, but out of date (`{CLI} setup`; `{CLI} setup --dry-run` shows what it would change)"
                )
            } else {
                format!("✓ {name}: wired up")
            }
        })
        .collect()
}

/// Read-only checks, one line each.
pub async fn doctor() -> Result<()> {
    let exe = exe()?;
    println!("reason-network {} at {}", env!("CARGO_PKG_VERSION"), crate::util::tilde(&exe.display().to_string()));
    let link = Link::existing();
    match link.call::<TeamInfo>(Request::Team).await {
        Ok(t) => {
            let online = t.machines.iter().filter(|m| !m.is_me && m.online).count();
            let others = t.machines.len().saturating_sub(1);
            let team = crate::shown(&crate::team::shown_name(&t.name));
            println!("✓ daemon running; team {team} with {others} other machine(s), {online} connected");
            print!("{}", crate::shown(&render::team(&t)).lines().skip(1).map(|l| format!("{l}\n")).collect::<String>());
            if let Some(u) = &t.udp {
                println!("  {}", render::udp_port(u));
            }
            if t.relay_connected == Some(false) {
                let relay = crate::shown(&render::relay(t.relay.as_deref()));
                println!(
                    "  ! can't reach the team's relay {relay}: until it's up, teammates are only found on this network"
                );
            }
            if others > 0 && online == 0 {
                println!(
                    "  ! no teammate connected: check your internet, or that their machines are on (`{CLI} doctor` there)"
                );
                // Nothing tells a machine that was off when the team changed relays where the team went.
                println!(
                    "  ! if the team changed relays while this machine was off, set the same one here: `{CLI} relay <url>`"
                );
                println!("    (or `default` for Reason's); `{CLI} team` on a teammate's machine shows which");
            }
        }
        Err(e) if e.to_string().contains("not in a team") => {
            println!("✓ daemon running");
            let removed = e.to_string().contains(crate::daemon::REMOVED);
            let why = if removed { "this computer was removed from its team" } else { "not in a team yet" };
            println!("- {why}: run `{CLI}`");
        }
        Err(e) if crate::client::daemon_not_running(&e) => println!("- daemon not running; runtime health unavailable"),
        Err(e) => println!("✗ daemon: {}", crate::shown(&format!("{e:#}"))),
    }
    let cfg = crate::config::Config::load();
    if let Some(warning) = cfg.warning() {
        println!("! {warning}");
    }
    let (odd, set): (Vec<_>, Vec<_>) = cfg.folders.iter().partition(|e| cfg.odd_folders().contains(e));
    let names = |state: &str| set.iter().filter(|(_, v)| *v == state).map(|(k, _)| k.as_str()).collect::<Vec<_>>();
    if !names("off").is_empty() {
        println!("- Reason Network is off in {}", names("off").join(", "));
        if !names("on").is_empty() {
            println!("  and on in {}", names("on").join(", "));
        }
    }
    for (k, v) in odd {
        let why = if v == "off" { "not a full path" } else { "it can be \"off\" or \"on\"" };
        println!("  ! folders: \"{k}\" = \"{v}\" is ignored: {why}");
    }
    let svc = service_installed();
    println!(
        "{} login service: {}",
        if svc { "✓" } else { "-" },
        if svc { "installed".into() } else { format!("not installed (`{CLI} setup`)") }
    );
    for line in agent_lines(&AGENTS, &exe) {
        println!("{line}");
    }
    gemini::doctor(&exe, &link).await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grok_allow_rule() {
        let mut doc: toml_edit::DocumentMut = "[permission]\nallow = [\"Bash(ls)\"]\n".parse().unwrap();
        grok_allow(&mut doc, false);
        grok_allow(&mut doc, false);
        assert_eq!(doc.to_string(), "[permission]\nallow = [\"Bash(ls)\", \"MCPTool(reason-network__*)\"]\n");
        grok_allow(&mut doc, true);
        assert_eq!(doc.to_string(), "[permission]\nallow = [\"Bash(ls)\"]\n");
        let mut doc = toml_edit::DocumentMut::new();
        grok_allow(&mut doc, false);
        assert!(doc.to_string().contains("MCPTool(reason-network__*)"));
        grok_allow(&mut doc, true);
        assert_eq!(doc.to_string(), "");
    }

    #[test]
    fn gemini_cli_home_is_the_home_the_gemini_folder_is_in() {
        let user = PathBuf::from("/home/alex");
        assert_eq!(gemini_dir_in(None, user.clone()), user.join(".gemini"));
        // Gemini CLI keeps its settings in `.gemini` inside the folder `GEMINI_CLI_HOME` names, not in that folder.
        let set = std::ffi::OsString::from("/srv/gemini-state");
        assert_eq!(gemini_dir_in(Some(set), user.clone()), PathBuf::from("/srv/gemini-state").join(".gemini"));
        // An empty value counts as unset, as it does for Gemini CLI.
        assert_eq!(gemini_dir_in(Some(std::ffi::OsString::new()), user.clone()), user.join(".gemini"));
    }

    #[test]
    fn copilot_home_is_the_copilot_folder_itself() {
        let user = PathBuf::from("/home/alex");
        assert_eq!(copilot_dir_in(None, user.clone()), user.join(".copilot"));
        // Unlike `GEMINI_CLI_HOME`, `COPILOT_HOME` replaces the whole `~/.copilot` path.
        let set = std::ffi::OsString::from("/srv/copilot-state");
        assert_eq!(copilot_dir_in(Some(set), user.clone()), PathBuf::from("/srv/copilot-state"));
        assert_eq!(copilot_dir_in(Some(std::ffi::OsString::new()), user.clone()), user.join(".copilot"));
    }

    #[test]
    fn xdg_config_home_holds_the_opencode_folder() {
        let user = PathBuf::from("/home/alex");
        assert_eq!(opencode_dir_in(None, user.clone()), user.join(".config").join("opencode"));
        let set = std::ffi::OsString::from("/srv/config");
        assert_eq!(opencode_dir_in(Some(set), user.clone()), PathBuf::from("/srv/config").join("opencode"));
        assert_eq!(
            opencode_dir_in(Some(std::ffi::OsString::new()), user.clone()),
            user.join(".config").join("opencode")
        );
    }

    /// Makes `link` a symlink to `target`; false where this account may not make one (Windows without developer mode).
    fn symlink(target: &Path, link: &Path) -> bool {
        #[cfg(unix)]
        let made = std::os::unix::fs::symlink(target, link);
        #[cfg(windows)]
        let made = std::os::windows::fs::symlink_file(target, link);
        made.is_ok()
    }

    #[test]
    fn a_config_that_is_a_symlink_is_written_through_it_and_stays_one() {
        let dir = std::env::temp_dir().join(format!("reason-setup-{}", ulid::Ulid::generate()));
        let (kept, home) = (dir.join("dotfiles"), dir.join("home"));
        std::fs::create_dir_all(&kept).unwrap();
        std::fs::create_dir_all(&home).unwrap();
        let (real, link) = (kept.join("settings.json"), home.join("settings.json"));
        std::fs::write(&real, "{}\n").unwrap();
        if symlink(&real, &link) {
            assert!(write_file(&link, "{\"a\": 1}\n", false).unwrap());
            assert!(link.symlink_metadata().unwrap().file_type().is_symlink(), "the link is still a link");
            assert_eq!(std::fs::read_to_string(&real).unwrap(), "{\"a\": 1}\n", "the file it points to has the change");
            assert_eq!(std::fs::read_to_string(&link).unwrap(), "{\"a\": 1}\n");
            // Nothing else is left beside the real file but what was there.
            let mut names: Vec<_> = std::fs::read_dir(&kept).unwrap().map(|e| e.unwrap().file_name()).collect();
            names.sort();
            assert_eq!(names, ["settings.json"]);
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A file in a folder of its own.
    fn file(name: &str, text: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("reason-setup-{}", ulid::Ulid::generate()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(name), text).unwrap();
        dir.join(name)
    }

    #[test]
    fn removing_from_a_toml_config_that_never_existed_writes_nothing() {
        let mut r = Report::default();
        let missing = std::env::temp_dir().join(format!("reason-setup-{}", ulid::Ulid::generate())).join("config.toml");
        // What removing Reason Network leaves of a config that was never there.
        assert!(!r.write_toml(&missing, "", false).unwrap());
        assert!(!missing.exists());
        assert_eq!(r.lines, [changed(&missing, false)]);
        // A config that is there is still written, even when nothing is left in it.
        let path = file("config.toml", "[mcp_servers.reason-network]\ncommand = \"rn\"\n");
        assert!(r.write_toml(&path, "", false).unwrap());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "");
    }

    fn codex_config(exe: &Path, home: &str) -> String {
        format!(
            "[mcp_servers.reason-network]\ncommand = '{}'\nargs = [\"mcp\"]\nenv = {{ REASON_NETWORK_AGENT = \"codex\", REASON_NETWORK_HOME = \"{home}\" }}\ntool_timeout_sec = 660\n\n[mcp_servers.other]\ncommand = \"/bin/echo\"\n",
            exe.display()
        )
    }

    #[test]
    fn a_config_another_tool_rewrote_is_not_out_of_date() {
        let exe =
            Path::new(if cfg!(windows) { r"D:\Program Files\rn\reason-network.exe" } else { "/opt/rn/reason-network" });
        let ours = codex_config(exe, "/home/a/.rn");
        // What the Codex CLI makes of it when it adds another server: the inline table is a table, `660` is `660.0`.
        let rewritten = format!(
            "[mcp_servers.reason-network]\ncommand = '{}'\nargs = [\"mcp\"]\ntool_timeout_sec = 660.0\n\n[mcp_servers.reason-network.env]\nREASON_NETWORK_AGENT = \"codex\"\nREASON_NETWORK_HOME = \"/home/b/.rn\"\n\n[mcp_servers.other]\ncommand = \"/bin/echo\"\n",
            exe.display()
        );
        let path = file("config.toml", &rewritten);
        assert!(!differs(&path, &ours, exe));
        // A different setting, or a different binary, is.
        assert!(differs(&path, &ours.replace("[\"mcp\"]", "[\"mcp\", \"--x\"]"), exe));
        assert!(differs(&path, &codex_config(Path::new("/elsewhere/reason-network"), "/home/a/.rn"), exe));
        // The same in JSON, as another tool would save it: no trailing newline, another order.
        let server = json!({ "command": exe.display().to_string(), "args": ["mcp"], "timeout": 660000 });
        let new = serde_json::to_string_pretty(&json!({ "mcpServers": { AGENT_NAME: server } })).unwrap() + "\n";
        let saved = format!(
            r#"{{"mcpServers":{{"reason-network":{{"timeout":660000.0,"args":["mcp"],"command":{}}}}}}}"#,
            json!(exe.display().to_string())
        );
        let path = file("mcp.json", &saved);
        assert!(!differs(&path, &new, exe));
        assert!(differs(&path, &new.replace("660000", "1"), exe));
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn a_path_in_another_case_is_the_same_file_on_windows_only() {
        let (written, asked) = if cfg!(windows) {
            (Path::new(r"D:\program files\rn\reason-network.exe"), Path::new(r"D:\Program Files\rn\reason-network.exe"))
        } else {
            (Path::new("/opt/rn/reason-network"), Path::new("/opt/RN/reason-network"))
        };
        let hook = |exe: &Path| json!({ "hooks": { "Stop": [{ "hooks": [{ "type": "command", "command": shell_cmd(exe, "hook codex stop") }] }] } });
        let path = file("hooks.json", &hook(written).to_string());
        let new = serde_json::to_string_pretty(&hook(asked)).unwrap() + "\n";
        assert_eq!(differs(&path, &new, asked), !cfg!(windows));
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn code_is_compared_as_written_but_for_line_ends() {
        let exe = Path::new("/opt/rn/reason-network");
        let path = file("plugin.ts", "const exe = \"/opt/rn/reason-network\";\r\nrun(exe);\r\n");
        assert!(!differs(&path, "const exe = \"/opt/rn/reason-network\";\nrun(exe);\n", exe));
        assert!(differs(&path, "const exe = \"/opt/rn/reason-network\";\nrun(exe, 1);\n", exe));
        assert!(differs(&path.with_file_name("gone.ts"), "x", exe), "no file yet");
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }
    #[test]
    fn hook_groups_merge_and_remove() {
        let mut hooks = serde_json::from_value::<Map<String, Value>>(json!({
            "Stop": [{ "hooks": [{ "type": "command", "command": "other-tool stop" }] }],
            "PostToolUse": [{ "matcher": "*", "hooks": [{ "type": "command", "command": "/x/reason-network hook codex post-tool-use" }] }],
        }))
        .unwrap();
        let ours = |e: &str| json!({ "hooks": [{ "type": "command", "command": format!("/y/reason-network hook codex {e} ") }] });
        merge_hook_groups(
            &mut hooks,
            "codex",
            vec![("Stop", ours("stop")), ("PostToolUse", ours("post-tool-use"))],
            false,
        );
        assert_eq!(hooks["Stop"].as_array().unwrap().len(), 2, "keeps other tools' hooks");
        assert_eq!(hooks["PostToolUse"].as_array().unwrap().len(), 1, "replaces our earlier hook");
        merge_hook_groups(&mut hooks, "codex", vec![], true);
        assert_eq!(hooks["Stop"].as_array().unwrap().len(), 1);
        assert!(!hooks.contains_key("PostToolUse"));
    }

    const DSH_PATCH: &str = "# Your patch layer\n\n- id: agent-loop\n  config:\n    maxParallelToolCalls: 20\n";

    #[test]
    fn dsh_patch_gets_our_block_once_and_loses_it_again() {
        let block = dsh_block(Path::new("/usr/local/bin/reason-network"));
        let with = dsh_patch_text(DSH_PATCH, &block, false).unwrap().unwrap();
        assert!(with.starts_with(DSH_PATCH) && with.contains(&block), "{with}");
        assert_eq!(dsh_patch_text(&with, &block, false).unwrap(), None, "already there");
        let moved = dsh_block(Path::new("/opt/reason-network"));
        let updated = dsh_patch_text(&with, &moved, false).unwrap().unwrap();
        assert!(updated.contains("/opt/reason-network") && !updated.contains("/usr/local/bin"), "{updated}");
        assert_eq!(dsh_patch_text(&with, &block, true).unwrap().as_deref(), Some(DSH_PATCH), "removal restores it");
        assert_eq!(dsh_patch_text(DSH_PATCH, &block, true).unwrap(), None, "nothing to remove");
    }

    #[test]
    fn dsh_patch_stays_a_list_when_our_block_goes() {
        let block = dsh_block(Path::new("/x/reason-network"));
        // What dsh ships: comments and an empty list. Without the list dsh refuses to start.
        let shipped = "# patch layer\n[]\n";
        let with = dsh_patch_text(shipped, &block, false).unwrap().unwrap();
        assert!(!with.contains("[]") && with.contains(&block), "{with}");
        assert_eq!(dsh_patch_text(&with, &block, true).unwrap().as_deref(), Some(shipped));
        // A file made for our block, or an empty one, goes back to an empty list as well.
        let made = dsh_patch_text("", &block, false).unwrap().unwrap();
        assert_eq!(made, block);
        assert_eq!(dsh_patch_text(&made, &block, true).unwrap().as_deref(), Some("[]\n"));
    }

    #[test]
    fn dsh_patch_only_takes_a_top_level_list() {
        let block = dsh_block(Path::new("/x/reason-network"));
        // Appending to any of these would leave a file dsh can't parse.
        assert!(dsh_patch_text("  - id: a\n    name: b\n", &block, false).is_err(), "indented list");
        assert!(dsh_patch_text("---\n[]\n", &block, false).is_err(), "document marker");
        assert!(dsh_patch_text("agents: []\n", &block, false).is_err(), "a mapping");
        let crlf = dsh_patch_text(&DSH_PATCH.replace('\n', "\r\n"), &block, false).unwrap().unwrap();
        assert!(!crlf.replace("\r\n", "").contains('\n'), "line ends stay CRLF");
    }

    #[test]
    fn dsh_patch_leaves_a_server_of_the_users_own_alone() {
        let block = dsh_block(Path::new("/x/reason-network"));
        let own = "- insert:\n    - id: my-rn\n      name: '@deepseek-ai/dsh-mcp-client'\n      config:\n        serverName: reason-network\n";
        let why = dsh_patch_text(own, &block, false).unwrap_err().to_string();
        assert!(why.contains("of your own"), "{why}");
        assert_eq!(dsh_patch_text(own, &block, true).unwrap(), None, "`--remove` leaves it");
        // However YAML quotes the name; a comment about it is not a server.
        for quoted in ["\"reason-network\"", "'reason-network'", "reason-network # mine"] {
            let own = format!("- insert:\n    - config:\n        serverName: {quoted}\n");
            assert!(dsh_patch_text(&own, &block, false).is_err(), "{quoted}");
        }
        let commented = "# serverName: reason-network\n- id: agent-loop\n";
        assert!(dsh_patch_text(commented, &block, false).unwrap().unwrap().contains(&block), "commented out");
        assert!(!dsh_wired("# serverName: reason-network\n", Path::new("/x/reason-network")));
    }

    #[test]
    fn dsh_patch_that_is_only_the_empty_list_round_trips() {
        let block = dsh_block(Path::new("/x/reason-network"));
        let with = dsh_patch_text("[]\n", &block, false).unwrap().unwrap();
        assert_eq!(with, block, "no blank line above our block");
        assert_eq!(dsh_patch_text(&with, &block, true).unwrap().as_deref(), Some("[]\n"));
    }

    #[test]
    fn dsh_wiring_is_found_through_the_yaml_quote() {
        let exe = Path::new(r"C:\Users\O'Neil\reason-network.exe");
        let block = dsh_block(exe);
        assert!(block.contains(r"'C:\Users\O''Neil\reason-network.exe'"), "{block}");
        assert!(dsh_wired(&block, exe));
        assert!(!dsh_wired(&block, Path::new(r"C:\Users\other\reason-network.exe")));
        assert!(!dsh_wired("", exe));
    }

    #[test]
    #[cfg(unix)]
    fn quoting() {
        assert_eq!(shell_cmd(Path::new("/usr/local/bin/reason-network"), "mcp"), "/usr/local/bin/reason-network mcp");
        assert_eq!(shell_cmd(Path::new("/Users/a b/reason-network"), "mcp"), "'/Users/a b/reason-network' mcp");
    }

    #[test]
    fn cmd_quoting() {
        assert_eq!(
            cmd_quote(r"C:\Users\alex\.local\bin\reason-network.exe"),
            r"C:\Users\alex\.local\bin\reason-network.exe"
        );
        assert_eq!(
            cmd_quote(r"C:\Users\Alex Smith\.local\bin\reason-network.exe"),
            r#""C:\Users\Alex Smith\.local\bin\reason-network.exe""#
        );
        assert_eq!(
            cmd_quote(r"C:\Users\Alex O'Neil\reason-network.exe"),
            r#""C:\Users\Alex O'Neil\reason-network.exe""#
        );
    }

    #[test]
    #[cfg(windows)]
    fn cmd_shell_quoting() {
        assert_eq!(
            cmd_shell_cmd(Path::new(r"C:\Users\Alex Smith\reason-network.exe"), "hook antigravity stop"),
            r#""C:\Users\Alex Smith\reason-network.exe" hook antigravity stop"#
        );
    }

    #[test]
    #[cfg(unix)]
    fn cmd_shell_quoting() {
        let exe = Path::new("/Users/a b/reason-network");
        assert_eq!(cmd_shell_cmd(exe, "hook antigravity stop"), shell_cmd(exe, "hook antigravity stop"));
    }

    #[test]
    #[cfg(windows)]
    fn quoting() {
        assert_eq!(
            shell_cmd(Path::new(r"C:\Users\alex\.local\bin\reason-network.exe"), "mcp"),
            r"C:\Users\alex\.local\bin\reason-network.exe mcp"
        );
        assert_eq!(
            shell_cmd(Path::new(r"C:\Users\Alex O'Neil\reason-network.exe"), "mcp"),
            r"& 'C:\Users\Alex O''Neil\reason-network.exe' mcp"
        );
        assert_eq!(me(Path::new(r"C:\a\reason-network.exe")), r"C:\\a\\reason-network.exe");
    }

    #[test]
    #[cfg(windows)]
    fn paths_match_whatever_their_case() {
        let exe = Path::new(r"D:\Program Files\reason-network\reason-network.exe");
        assert!(ours(r"command = 'D:\program files\reason-network\reason-network.exe'", exe));
        assert!(ours(r#""command": "d:\\PROGRAM FILES\\reason-network\\reason-network.exe""#, exe));
        assert!(same_path(r"D:\program files\reason-network\reason-network.exe", exe));
        assert!(!same_path(r"D:\program files\reason-network\other.exe", exe));
        // Both fold case beyond ASCII, as Windows does: one spelling can't match in one and not the other.
        let exe = Path::new(r"C:\Users\Jörg\reason-network.exe");
        assert!(ours(r"command = 'C:\USERS\JÖRG\reason-network.exe'", exe));
        assert!(same_path(r"C:\USERS\JÖRG\reason-network.exe", exe));
    }

    #[cfg(unix)]
    #[test]
    fn on_macos_the_service_is_tied_to_the_reason_app_under_its_new_name() {
        let names = legacy_service_names();
        // A tincan is moved only when it runs this binary: it may be someone's own.
        assert_eq!(names[0], (service_label("dev.tincan.daemon"), true));
        let before = service_label("com.reasonmachines.network");
        if service_name() == before {
            // Linux, or a Mac without the Reason app: as before.
            assert_eq!(names.len(), 1);
        } else {
            // A Mac with the Reason app: the old name is moved away whatever path its plist runs.
            assert_eq!(names[1], (before.clone(), false));
        }
        assert!(!names.iter().any(|(n, _)| *n == service_name()));
        assert_eq!(names_reason_app().is_empty(), service_name() == before);
    }
}
