//! Claude Code keeps one `~/.claude/sessions/<pid>.json` per live session (name, cwd, busy/idle). Reading them
//! lists every Claude session on this machine, including ones that don't have Reason Network loaded.

use crate::{agent::ClaudeSocket, paths, util};
use serde::Deserialize;

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClaudeSession {
    pub pid: u32,
    pub session_id: Option<String>,
    pub cwd: Option<String>,
    pub name: Option<String>,
    /// `user` after a `/rename` (`derived` for the default name).
    pub name_source: Option<String>,
    pub status: Option<String>,
    pub status_updated_at: Option<i64>,
    pub started_at: Option<i64>,
    /// Where the session takes messages from peers (what SendMessage uses).
    pub messaging_socket_path: Option<String>,
    /// Read from another profile's registry than the daemon's own (see [`scan_in`]).
    #[serde(skip)]
    pub elsewhere: bool,
}

pub fn scan() -> Vec<ClaudeSession> {
    scan_in(&[])
}

/// `scan`, also reading the registries in the Claude Code directories `others` (profiles other than ours, from
/// `CLAUDE_CONFIG_DIR`). A session listed in more than one is read once.
pub fn scan_in(others: &[std::path::PathBuf]) -> Vec<ClaudeSession> {
    let mut dirs = vec![paths::claude_sessions()];
    for d in others.iter().map(|d| d.join("sessions")) {
        if !dirs.contains(&d) {
            dirs.push(d);
        }
    }
    let mut seen = std::collections::HashSet::new();
    dirs.iter()
        .enumerate()
        .filter_map(|(i, d)| Some((i > 0, std::fs::read_dir(d).ok()?)))
        .flat_map(|(elsewhere, dir)| dir.flatten().map(move |e| (elsewhere, e.path())))
        .filter(|(_, p)| p.extension().is_some_and(|x| x == "json"))
        .filter_map(|(elsewhere, p)| {
            let s = serde_json::from_str::<ClaudeSession>(&std::fs::read_to_string(p).ok()?).ok()?;
            Some(ClaudeSession { elsewhere, ..s })
        })
        .filter(|s| util::pid_alive(s.pid) && seen.insert(s.pid))
        .collect()
}

impl ClaudeSession {
    /// A short name for the directory: Claude Code's own, or, when it named the session after its title (`auto`),
    /// the first words of it (the whole title shows as what it's doing).
    pub fn label(&self) -> Option<String> {
        let name = self.name.as_deref()?;
        let name = if self.name_source.as_deref() == Some("auto") {
            name.split_whitespace().take(3).collect::<Vec<_>>().join(" ")
        } else {
            name.to_string()
        };
        Some(util::slug(&name)).filter(|n| !n.is_empty())
    }

    /// The name someone chose for the session (`/rename`), as opposed to the one Claude Code made up.
    pub fn chosen_name(&self) -> Option<&str> {
        let chosen = matches!(self.name_source.as_deref(), Some("user" | "peer" | "hook"));
        self.name.as_deref().filter(|_| chosen)
    }
}

/// Whether Reason Network is one of Claude Code's MCP servers here (`reason network setup` chose Claude Code). Read once: the
/// daemon restarts after setup.
pub fn wired() -> bool {
    static WIRED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *WIRED.get_or_init(|| {
        let file = match std::env::var_os("CLAUDE_CONFIG_DIR") {
            Some(dir) => std::path::PathBuf::from(dir).join(".claude.json"),
            None => paths::user_home().join(".claude.json"),
        };
        std::fs::read(file)
            .ok()
            .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
            .is_some_and(|v| v["mcpServers"][crate::AGENT_NAME].is_object())
    })
}

const HELD: &str = "held by Claude Code for its user's approval: the session skips permission prompts and has no \
                    `reason-network mcp` of its own (restart it, or turn the server on in /mcp, and it takes messages \
                    straight away)";

/// What to tell the sender of a message posted straight into a Claude Code session, when Claude Code will hold it. A
/// session without a `reason-network mcp` of its own (open before setup, or its server turned off or crashed) can't
/// post with its own token, so the post reaches it as a stranger's, and a session that skips permission prompts holds
/// those for its user unless `crossSessionInbound` is `accept`. `None`: not known to be held (the mode is not in its
/// transcript).
pub fn held_note(session: Option<&str>) -> Option<&'static str> {
    let mode = permission_mode(&crate::doing::claude_transcript(session?)?)?;
    held_by(&mode, inbound_setting().as_deref()).then_some(HELD)
}

fn held_by(mode: &str, setting: Option<&str>) -> bool {
    mode == "bypassPermissions" && setting != Some("accept")
}

/// `crossSessionInbound` in the user's own `settings.json`, if set. Managed settings and a session's `--settings`
/// take precedence over it and are not read, so a session can differ.
fn inbound_setting() -> Option<String> {
    let text = std::fs::read_to_string(paths::claude_dir().join("settings.json")).ok()?;
    let v: serde_json::Value = serde_json::from_str(&text).ok()?;
    v["crossSessionInbound"].as_str().map(str::to_string)
}

/// The permission mode a session's transcript last records (Claude Code writes it with the session's entries).
fn permission_mode(transcript: &std::path::Path) -> Option<String> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = std::fs::File::open(transcript).ok()?;
    let len = file.metadata().ok()?.len();
    file.seek(SeekFrom::Start(len.saturating_sub(2 << 20))).ok()?;
    let mut tail = Vec::new();
    file.read_to_end(&mut tail).ok()?;
    // The first line may be cut by the seek; it just doesn't parse.
    tail.split(|&b| b == b'\n').rev().find_map(|line| {
        let v: serde_json::Value = serde_json::from_slice(line).ok()?;
        v.get("permissionMode")?.as_str().map(str::to_string)
    })
}

/// What Claude Code's own registry says a live session is doing (`busy`, `idle`, or `waiting` on its user) and since
/// when (ms), by its id or process. `dir`: its Claude Code directory, when that may not be the daemon's own. `None`:
/// no entry of a live process says.
pub fn status_of(session_id: Option<&str>, pid: Option<u32>, dir: Option<&str>) -> Option<(String, Option<i64>)> {
    if session_id.is_none() && pid.is_none() {
        return None;
    }
    let dirs: Vec<std::path::PathBuf> = dir.map(Into::into).into_iter().collect();
    let c = scan_in(&dirs).into_iter().find(|c| {
        (session_id.is_some() && c.session_id.as_deref() == session_id) || (pid.is_some() && Some(c.pid) == pid)
    })?;
    Some((c.status?, c.status_updated_at))
}

/// Whether Claude Code calls our `tool` without asking, in a session working in `cwd`, as far as its settings files
/// say: the user's own `settings.json` allows it by name (what `setup` writes), and neither that file nor the
/// project's (`.claude/settings.json`, `.claude/settings.local.json`) denies it or asks for it. Managed settings and
/// a session's own flags are not read (see [`inbound_setting`]).
pub fn allows(tool: &str, cwd: &str) -> bool {
    let project = std::path::Path::new(cwd).join(".claude");
    allows_in(
        &paths::claude_dir().join("settings.json"),
        &[project.join("settings.json"), project.join("settings.local.json")],
        tool,
    )
}

/// [`allows`], of the user's settings file `user` and the project's `others`. A user's file that is missing or not
/// plain JSON allows nothing.
pub fn allows_in(user: &std::path::Path, others: &[std::path::PathBuf], tool: &str) -> bool {
    let read = |path: &std::path::Path| -> Option<serde_json::Value> {
        serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()
    };
    let server = format!("mcp__{}", crate::AGENT_NAME);
    let (rule, every) = (format!("{server}__{tool}"), format!("{server}__*"));
    let names = |v: &serde_json::Value, list: &str, rules: &[&str]| {
        let listed = v["permissions"][list].as_array();
        listed.is_some_and(|a| a.iter().filter_map(serde_json::Value::as_str).any(|r| rules.contains(&r)))
    };
    // A rule for the whole server takes the tool with it.
    let against = [rule.as_str(), server.as_str(), every.as_str()];
    let refuses = |v: &serde_json::Value| names(v, "deny", &against) || names(v, "ask", &against);
    let Some(user) = read(user) else { return false };
    names(&user, "allow", &[rule.as_str()])
        && !refuses(&user)
        && !others.iter().filter_map(|p| read(p)).any(|v| refuses(&v))
}

/// The messaging socket of a live session, by its id or process.
pub fn socket_for(session_id: Option<&str>, pid: Option<u32>) -> Option<ClaudeSocket> {
    let c = scan().into_iter().find(|c| {
        (session_id.is_some() && c.session_id.as_deref() == session_id) || (pid.is_some() && Some(c.pid) == pid)
    })?;
    Some(ClaudeSocket { path: c.messaging_socket_path?.into(), token: peer_token(c.pid) })
}

/// The token a session's messaging socket wants from its peers, which Claude Code asks for on Windows only. It
/// leaves it for them in `~/.claude/sessions/<pid>.<hash>.key`.
pub fn peer_token(pid: u32) -> Option<String> {
    if !cfg!(windows) {
        return None;
    }
    let prefix = format!("{pid}.");
    std::fs::read_dir(paths::claude_sessions()).ok()?.flatten().find_map(|e| {
        let name = e.file_name().into_string().ok()?;
        if !name.starts_with(&prefix) || !name.ends_with(".key") {
            return None;
        }
        let v: serde_json::Value = serde_json::from_slice(&std::fs::read(e.path()).ok()?).ok()?;
        v["peerToken"].as_str().map(str::to_string)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn held_only_when_the_session_skips_prompts_and_the_setting_doesnt_accept() {
        assert!(held_by("bypassPermissions", None));
        assert!(held_by("bypassPermissions", Some("hold")));
        assert!(!held_by("bypassPermissions", Some("accept")));
        assert!(!held_by("auto", None));
        assert!(!held_by("default", Some("hold")));
    }

    fn scratch(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("reason-network-{name}-{}", ulid::Ulid::generate()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn a_tool_is_allowed_only_where_the_users_settings_name_it_and_nothing_refuses_it() {
        let dir = scratch("allow");
        let (user, project) = (dir.join("settings.json"), dir.join("project.json"));
        let allowed = |user_json: &str, project_json: Option<&str>| {
            std::fs::write(&user, user_json).unwrap();
            let _ = std::fs::remove_file(&project);
            if let Some(json) = project_json {
                std::fs::write(&project, json).unwrap();
            }
            allows_in(&user, std::slice::from_ref(&project), "acknowledge_delivery")
        };
        let ack = "mcp__reason-network__acknowledge_delivery";
        let with = |lists: &str| format!(r#"{{"permissions":{{"allow":["Bash(ls)","{ack}"]{lists}}}}}"#);
        // What `setup` writes today, and what it wrote before this tool: only the first allows it.
        assert!(allowed(&with(""), None));
        assert!(!allowed(r#"{"permissions":{"allow":["mcp__reason-network__ask_user"]}}"#, None));
        // No file, an empty one, one that isn't JSON, no list, another tool's rule: nothing is allowed.
        assert!(!allows_in(&dir.join("missing.json"), &[], "acknowledge_delivery"));
        for odd in ["", "{}", "not json", r#"{"permissions":{}}"#, r#"{"permissions":{"allow":"all"}}"#] {
            assert!(!allowed(odd, None), "{odd}");
        }
        assert!(!allowed(r#"{"permissions":{"allow":["mcp__reason-network__acknowledge_delivery_too"]}}"#, None));
        // Allowed, and refused all the same: by name, or with the whole server, in the user's file or the project's.
        for refused in [ack, "mcp__reason-network", "mcp__reason-network__*"] {
            for list in ["deny", "ask"] {
                assert!(!allowed(&with(&format!(r#","{list}":["{refused}"]"#)), None), "{list} {refused}");
                let project = format!(r#"{{"permissions":{{"{list}":["{refused}"]}}}}"#);
                assert!(!allowed(&with(""), Some(&project)), "project {list} {refused}");
            }
        }
        // Rules about other tools refuse nothing here, and a project file that isn't JSON says nothing.
        assert!(allowed(&with(r#","deny":["Bash(rm:*)"],"ask":["mcp__other__tool"]"#), Some("not json")));
        assert!(allowed(&with(""), Some(r#"{"permissions":{"deny":["mcp__reason-network__ask_user"]}}"#)));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_registry_says_what_a_live_session_is_doing_and_since_when() {
        let dir = scratch("registry");
        std::fs::create_dir_all(dir.join("sessions")).unwrap();
        let (pid, id) = (std::process::id(), format!("s-{}", ulid::Ulid::generate()));
        let profile = dir.to_string_lossy().into_owned();
        let says = |entry: serde_json::Value| {
            std::fs::write(dir.join("sessions").join(format!("{pid}.json")), entry.to_string()).unwrap();
            status_of(Some(&id), None, Some(&profile))
        };
        let entry = |status: serde_json::Value| serde_json::json!({"pid": pid, "sessionId": id, "status": status});
        assert_eq!(says(serde_json::json!({"pid": pid, "sessionId": id})), None, "an entry that doesn't say");
        assert_eq!(says(entry("busy".into())), Some(("busy".into(), None)));
        let mut idle = entry("idle".into());
        idle["statusUpdatedAt"] = 1_700_000_000_000_i64.into();
        assert_eq!(says(idle), Some(("idle".into(), Some(1_700_000_000_000))));
        // Another conversation's entry is not this session's, and a session named by nothing has none.
        assert_eq!(status_of(Some("another"), None, Some(&profile)), None);
        assert_eq!(status_of(None, None, Some(&profile)), None);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_last_permission_mode_in_the_transcript_counts() {
        let dir = std::env::temp_dir().join(format!("reason-network-mode-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("session.jsonl");
        let lines = [
            r#"{"type":"user","permissionMode":"bypassPermissions","message":"a"}"#,
            r#"{"type":"assistant","message":"no mode here"}"#,
            r#"{"type":"permission-mode","permissionMode":"auto"}"#,
            r#"{"type":"assistant","message":"still no mode"}"#,
        ];
        std::fs::write(&path, lines.join("\n") + "\n").unwrap();
        assert_eq!(permission_mode(&path).as_deref(), Some("auto"));
        std::fs::write(&path, "not json\n{\"type\":\"user\"}\n").unwrap();
        assert_eq!(permission_mode(&path), None, "no mode recorded");
        assert_eq!(permission_mode(&dir.join("missing.jsonl")), None);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
