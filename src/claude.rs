//! Claude Code keeps one `~/.claude/sessions/<pid>.json` per live session (name, cwd, busy/idle). Reading them
//! lists every Claude session on this machine, including ones that don't have Reason Network loaded.

use crate::{agent::ClaudeSocket, paths, util};
use serde::Deserialize;
use std::{
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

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

/// What every entry Claude Code writes of its queue is called (`"type":"queue-operation"`): a string of its own in the
/// entry. Inside a message's text its quotes are escaped, so talk of it there never matches.
const QUEUE_ENTRY: &[u8] = b"\"queue-operation\"";

/// Whether `path` holds each of `needles` from byte `from` on, and where to read on from next time. Read in pieces (a
/// transcript runs to tens of megabytes), each with the end of the one before, so nothing is missed where two meet or
/// where a line was still being written.
fn holds(path: &std::path::Path, from: u64, needles: &[&[u8]]) -> Option<(u64, Vec<bool>)> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = std::fs::File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    // Shorter than what was read: written anew, so all of it is new.
    let from = if from > len { 0 } else { from };
    let keep = needles.iter().map(|n| n.len()).max().unwrap_or(0).saturating_sub(1);
    file.seek(SeekFrom::Start(from)).ok()?;
    let mut found = vec![false; needles.len()];
    let mut buf = vec![0u8; keep + (1 << 16)];
    let (mut kept, mut left) = (0, len - from);
    while left > 0 && !found.iter().all(|f| *f) {
        let want = (buf.len() - kept).min(usize::try_from(left).unwrap_or(usize::MAX));
        let n = file.read(&mut buf[kept..kept + want]).ok()?;
        if n == 0 {
            break;
        }
        left -= n as u64;
        let filled = kept + n;
        for (needle, found) in needles.iter().zip(found.iter_mut()) {
            *found = *found || (!needle.is_empty() && buf[..filled].windows(needle.len()).any(|w| w == *needle));
        }
        kept = keep.min(filled);
        buf.copy_within(filled - kept..filled, 0);
    }
    Some(((len - left).saturating_sub(keep as u64).max(from), found))
}

/// One push into a Claude Code session, looked for in Claude Code's own record of the conversation. Claude Code writes
/// each message it takes from its inbox into the transcript as it takes it, in a turn or not and before the model sees
/// it (a `queue-operation` entry, `enqueue`, with the text and so our message id). A push whose id turns up there
/// arrived; one whose id doesn't was written to a socket nobody read.
#[derive(Default)]
pub(crate) struct Pushed {
    /// How far each transcript has been read.
    read: std::collections::HashMap<std::path::PathBuf, u64>,
}

impl Pushed {
    /// Taken before the write. Of a transcript that is there already, only what it gains from now on is read: the
    /// same message may have been pushed before.
    pub(crate) fn before(transcripts: &[std::path::PathBuf]) -> Self {
        let len = |p: &std::path::PathBuf| Some((p.clone(), std::fs::metadata(p).ok()?.len()));
        Pushed { read: transcripts.iter().filter_map(len).collect() }
    }

    /// Which of `ids` have turned up in `transcripts`. One that wasn't there before the write is read whole.
    pub(crate) fn arrived(&mut self, transcripts: &[std::path::PathBuf], ids: &[String]) -> Vec<String> {
        let needles: Vec<&[u8]> = ids.iter().map(|i| i.as_bytes()).collect();
        let mut arrived = vec![false; ids.len()];
        for path in transcripts {
            let from = self.read.get(path).copied().unwrap_or(0);
            let Some((next, found)) = holds(path, from, &needles) else { continue };
            self.read.insert(path.clone(), next);
            arrived.iter_mut().zip(found).for_each(|(a, f)| *a = *a || f);
        }
        ids.iter().zip(arrived).filter(|(_, a)| *a).map(|(id, _)| id.clone()).collect()
    }
}

/// Whether the Claude Code we serve writes what it takes from its inbox into its transcripts at all: an older one
/// doesn't, and nothing can be read from the absence of an entry it never writes. Once one is seen (it writes them for
/// what its user types in a turn too), it does, in every conversation of that process.
#[derive(Default)]
pub(crate) struct Records {
    seen: bool,
    read: std::collections::HashMap<std::path::PathBuf, u64>,
}

impl Records {
    /// Whether any of `transcripts`, or one looked at before, has an entry of Claude Code's queue.
    pub(crate) fn any(&mut self, transcripts: &[std::path::PathBuf]) -> bool {
        for path in transcripts {
            if self.seen {
                break;
            }
            let from = self.read.get(path).copied().unwrap_or(0);
            if let Some((next, found)) = holds(path, from, &[QUEUE_ENTRY]) {
                self.read.insert(path.clone(), next);
                self.seen = found[0];
            }
        }
        self.seen
    }
}

/// How often a push is looked for in Claude Code's transcript, and for how long.
#[derive(Clone, Copy)]
pub(crate) struct Look {
    pub(crate) every: Duration,
    pub(crate) within: Duration,
}

/// Claude Code writes the entry as it takes the message, well within a second. It is looked for as long as the daemon
/// keeps the push in flight: after that the daemon shows the mail as unread again, which is the answer to a push that
/// never arrived.
pub(crate) const LOOK: Look = Look { every: Duration::from_millis(250), within: Duration::from_secs(90) };

/// The transcripts a push into session `key` can turn up in: the conversation it registered with, and `now`, the one its
/// Claude Code process is in now (after `/clear` that is another, and the message arrived all the same).
pub(crate) fn transcripts_of(key: &str, now: Option<String>) -> Vec<PathBuf> {
    conversations_of(key, now).iter().filter_map(|id| crate::doing::claude_transcript(id)).collect()
}

/// The key of the session an agent's conversation `id` is: what [`conversations_of`] reads the conversation back from.
pub(crate) fn conversation_key(agent: &str, id: &str) -> String {
    format!("{agent}:{id}")
}

/// The conversations of [`transcripts_of`]: the one session `key` names ([`conversation_key`]), and `now`, the one its
/// process is in, where that is another.
pub(crate) fn conversations_of(key: &str, now: Option<String>) -> Vec<String> {
    let registered = key.strip_prefix(crate::agent::CLAUDE_CODE).and_then(|k| k.strip_prefix(':')).map(str::to_string);
    let now = now.filter(|id| Some(id) != registered.as_ref());
    [registered, now].into_iter().flatten().collect()
}

/// Whether Claude Code's transcript can show `id` arriving with `text`: the text names it (an approval's frame names no
/// id), as Claude Code will write it down (nothing in it that JSON escapes).
pub(crate) fn named(text: &str, id: &str) -> bool {
    !id.is_empty() && text.contains(id) && serde_json::to_string(id).is_ok_and(|j| j.len() == id.len() + 2)
}

/// Passes to `delivered` which of `ids`, written into Claude Code's inbox as `text`, the session got: those whose id turns
/// up in its transcript after the write (see [`Pushed`]). Gives back what doesn't turn up: it is not read, and shown as
/// unread again. Where nothing says its Claude Code writes such entries (no transcript, or none that ever recorded a
/// message taken from the inbox: an older Claude Code), or the text names no id to look for, the write is the delivery,
/// as it always was.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn confirm<F: Future<Output = ()>>(
    records: Arc<Mutex<Records>>,
    ids: Vec<String>,
    text: String,
    mut pushed: Pushed,
    transcripts: impl Fn() -> Vec<PathBuf> + Clone + Send + 'static,
    look: Look,
    delivered: impl Fn(Vec<String>) -> F,
) -> Vec<String> {
    // What the text names no id for arrives with the rest of it: one write, one entry.
    let (mut waiting, mut unnamed): (Vec<String>, Vec<String>) = ids.into_iter().partition(|id| named(&text, id));
    let started = Instant::now();
    while !waiting.is_empty() {
        let (transcripts, records, looked_for) = (transcripts.clone(), records.clone(), waiting.clone());
        let looked = tokio::task::spawn_blocking(move || {
            let transcripts = transcripts();
            let arrived = pushed.arrived(&transcripts, &looked_for);
            let recorded = !arrived.is_empty() || records.lock().unwrap().any(&transcripts);
            (pushed, arrived, recorded)
        });
        let Ok((back, mut arrived, recorded)) = looked.await else { return waiting };
        pushed = back;
        if !recorded {
            break;
        }
        if !arrived.is_empty() {
            waiting.retain(|id| !arrived.contains(id));
            arrived.append(&mut unnamed);
            delivered(arrived).await;
            continue;
        }
        if started.elapsed() >= look.within {
            return waiting;
        }
        tokio::time::sleep(look.every).await;
    }
    waiting.append(&mut unnamed);
    if !waiting.is_empty() {
        delivered(waiting).await;
    }
    Vec::new()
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

    /// A transcript as Claude Code writes it: one JSON entry a line.
    fn transcript(name: &str) -> (std::path::PathBuf, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("reason-network-pushed-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        (dir.join("session.jsonl"), dir)
    }

    fn append(path: &std::path::Path, text: &str) {
        use std::io::Write;
        let mut f = std::fs::OpenOptions::new().create(true).append(true).open(path).unwrap();
        f.write_all(text.as_bytes()).unwrap();
    }

    fn enqueue(id: &str) -> String {
        let text = format!("<reason-message from=\"alex/api\" id=\"{id}\">\nhello\n</reason-message>\nFrom alex.");
        serde_json::json!({ "type": "queue-operation", "operation": "enqueue", "content": text }).to_string() + "\n"
    }

    #[test]
    fn a_push_has_arrived_once_the_transcript_gains_its_id_after_the_write() {
        let (path, dir) = transcript("gains");
        let ids = ["01AAA".to_string(), "01BBB".to_string()];
        // The same message, pushed once before: what the transcript held before this write says nothing of it.
        append(&path, &enqueue("01AAA"));
        let mut pushed = Pushed::before(std::slice::from_ref(&path));
        assert!(pushed.arrived(std::slice::from_ref(&path), &ids).is_empty());
        append(&path, "{\"type\":\"user\",\"message\":\"something else\"}\n");
        assert!(pushed.arrived(std::slice::from_ref(&path), &ids).is_empty());
        // An entry still being written when it is read is found once the rest is there.
        let entry = enqueue("01BBB");
        let cut = entry.find("01BBB").unwrap() + 3;
        append(&path, &entry[..cut]);
        assert!(pushed.arrived(std::slice::from_ref(&path), &ids).is_empty());
        append(&path, &entry[cut..]);
        assert_eq!(pushed.arrived(std::slice::from_ref(&path), &ids), ["01BBB"]);
        append(&path, &enqueue("01AAA"));
        assert_eq!(pushed.arrived(std::slice::from_ref(&path), &ids), ["01AAA"]);
        // A transcript that wasn't there before the write (the conversation after `/clear`) is read whole.
        let other = dir.join("next.jsonl");
        append(&other, &enqueue("01BBB"));
        assert_eq!(pushed.arrived(&[dir.join("missing.jsonl"), other], &ids), ["01BBB"]);
        assert!(pushed.arrived(std::slice::from_ref(&path), &[String::new()]).is_empty(), "no id is never found");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_id_is_found_wherever_the_pieces_a_long_transcript_is_read_in_meet() {
        let (path, dir) = transcript("pieces");
        let id = "01JX7Q2M9ZK4T8W3R6V5N0P1AB";
        let entry = enqueue(id);
        let at = entry.find(id).unwrap();
        // The id across the end of the first piece, at each place it can be cut.
        for cut in 0..=id.len() {
            let filler = "x".repeat((1 << 16) + id.len() - 1 - at - cut - 1);
            std::fs::write(&path, format!("{filler}\n{entry}{}", "y".repeat(1 << 17))).unwrap();
            let mut pushed = Pushed::default();
            assert_eq!(pushed.arrived(std::slice::from_ref(&path), &[id.to_string()]), [id], "cut at {cut}");
            assert!(pushed.arrived(std::slice::from_ref(&path), &[id.to_string()]).is_empty(), "read once");
        }
        // Written anew, shorter than what was read: read again from its start.
        let mut pushed = Pushed::before(std::slice::from_ref(&path));
        std::fs::write(&path, enqueue(id)).unwrap();
        assert_eq!(pushed.arrived(std::slice::from_ref(&path), &[id.to_string()]), [id]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn only_an_entry_of_claude_codes_queue_says_it_records_what_it_takes_from_its_inbox() {
        let (path, dir) = transcript("records");
        let mut records = Records::default();
        assert!(!records.any(&[dir.join("missing.jsonl")]), "no transcript");
        // Talk of such an entry, in a message, is not one: its quotes are escaped there.
        let talk = serde_json::json!({ "type": "user", "message": { "content": "{\"type\":\"queue-operation\"}" } });
        append(&path, &format!("{talk}\n{{\"type\":\"assistant\"}}\n"));
        assert!(!records.any(std::slice::from_ref(&path)), "an older Claude Code's transcript");
        append(&path, &enqueue("01AAA"));
        assert!(records.any(std::slice::from_ref(&path)));
        // Its Claude Code writes them: so it does in a conversation that has none yet.
        assert!(records.any(&[dir.join("missing.jsonl")]));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
