//! Reason sessions. Reason's agent runs in its cloud, so there is no hook or MCP server here: when `reason` is on
//! (`reason network setup`), the daemon lists your Reason sessions (`reason session list --json`) every few seconds,
//! and delivers to them with `reason session send`. They reply through the Reason Network CLI, which runs here.
//! Where that CLI's relay runs (below), it reads the list instead and prints it here: starting the CLI for each is
//! thousands of starts a day.
//! A Reason session finishes after each reply and goes on with the next message, so one that finished is idle, not
//! gone. It stays reachable for a day after it last wrote to someone on Reason Network: of those the relay lists (the
//! newest sessions this person started), the `FINISHED` that replied last. The others go offline when they finish. The
//! CLI's own list also holds sessions that others started and this person can open, so only the working ones are taken
//! from it. Teammates see the working ones only (see `Live::finished`), and `Daemon::starts` says whose mail starts one.
//!
//! Where the Reason CLI manages this engine, the daemon also keeps the CLI's `reason network __relay` running: it
//! carries the workspace's cloud agents' calls (Reason's hosted tools) onto the network, for as long as the daemon runs.

use super::{Daemon, log};
use crate::{agent, git::GitInfo, proto::*, util};
use anyhow::{Result, bail};
use serde_json::Value;
use std::{
    collections::HashSet,
    process::Stdio,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::io::AsyncBufReadExt;

const EVERY: Duration = Duration::from_secs(15);
/// The relay lists the sessions as often. Not heard for this long (an older CLI, a relay that stopped or hangs), the
/// daemon lists them itself.
const RELAY_QUIET: Duration = Duration::from_secs(50);
/// The most finished sessions kept reachable, those that replied last.
const FINISHED: usize = 5;
/// How long a session's own message keeps it reachable, and how long mail for it can start it.
pub(super) const DAY_MS: i64 = 24 * 3_600_000;
/// What the loop reads of each session. With only these, Reason answers "unchanged" (the CLI keeps the last page)
/// until one of them changes, instead of sending every session's prompt and usage every 15 s.
const FIELDS: &str = "title,repo,branch,status,finished_at,is_archived";
/// When the narrow list fails and the plain one works (a CLI from before `--fields`, a server that refuses one of
/// them), the plain list is read for this long before trying again (the CLI updates itself).
const PLAIN_FOR: Duration = Duration::from_secs(3600);
/// The relay is started again this long after it stops, doubling up to `RELAY_MAX_WAIT` while it keeps stopping.
const RELAY_WAIT: Duration = Duration::from_secs(30);
const RELAY_MAX_WAIT: Duration = Duration::from_secs(600);

impl Daemon {
    pub(super) async fn reason_loop(self: Arc<Self>) {
        let mut failing = false;
        loop {
            match self.reason_sync().await {
                Ok(()) => failing = false,
                Err(e) if !failing => {
                    log(&format!("listing Reason sessions: {e:#}"));
                    failing = true;
                }
                Err(_) => {}
            }
            tokio::time::sleep(EVERY).await;
        }
    }

    /// Keeps `reason network __relay` running. It reads nothing from its stdin, and ends when that closes: with this
    /// daemon, however it ends. Its stderr goes where the daemon's does (the log). Asked to, it prints the person's
    /// Reason sessions (`relay_says`).
    pub(super) async fn relay_loop(self: Arc<Self>) {
        let mut wait = RELAY_WAIT;
        let mut missing = false;
        loop {
            let started = std::time::Instant::now();
            match agent::find_bin("reason") {
                None if !missing => {
                    log(
                        "reason network __relay: the reason CLI isn't on this daemon's PATH; Reason's cloud agents can't reach this computer's agents",
                    );
                    missing = true;
                }
                None => {}
                Some(bin) => {
                    missing = false;
                    match self.run_relay(&bin).await {
                        Ok(status) => log(&format!("reason network __relay stopped ({status})")),
                        Err(e) => log(&format!("reason network __relay: {e}")),
                    }
                }
            }
            if started.elapsed() > RELAY_MAX_WAIT {
                wait = RELAY_WAIT;
            }
            tokio::time::sleep(wait).await;
            wait = (wait * 2).min(RELAY_MAX_WAIT);
        }
    }

    /// Runs the relay until it ends.
    async fn run_relay(self: &Arc<Self>, bin: &std::path::Path) -> std::io::Result<std::process::ExitStatus> {
        let mut cmd = crate::util::no_window(tokio::process::Command::new(bin));
        cmd.args(["network", "__relay"]).stdin(Stdio::piped()).stdout(Stdio::piped()).kill_on_drop(true);
        // Never the one this daemon was started with: nobody would read what that asks for.
        match self.cfg.reason {
            true => cmd.env("REASON_NETWORK_LIST_SESSIONS", "1"),
            false => cmd.env_remove("REASON_NETWORK_LIST_SESSIONS"),
        };
        let mut child = cmd.spawn()?;
        // Held here, not left to `wait`, which would close it first.
        let _stdin = child.stdin.take();
        let out = child.stdout.take();
        tokio::select! {
            ended = child.wait() => ended,
            () = self.read_relay(out) => child.wait().await,
        }
    }

    /// Whether the relay lists the Reason sessions, so this daemon needn't.
    fn relay_lists(&self) -> bool {
        self.relay_listed.lock().unwrap().is_some_and(|at| at.elapsed() < RELAY_QUIET)
    }

    /// Reads what the relay prints, until it closes its stdout.
    async fn read_relay(self: &Arc<Self>, out: Option<impl tokio::io::AsyncRead + Unpin>) {
        let Some(out) = out else { return };
        let mut lines = tokio::io::BufReader::new(out).lines();
        let mut failing = false;
        while let Ok(Some(line)) = lines.next_line().await {
            match self.relay_says(&line) {
                Ok(()) => failing = false,
                Err(e) if !failing => {
                    log(&format!("listing Reason sessions: {e:#}"));
                    failing = true;
                }
                Err(_) => {}
            }
        }
    }

    /// `{"type":"sessions","items":[…]}`, each time the relay listed the sessions, or `"error"` when it couldn't. With
    /// `"workspace":true` this computer's network is the one of the workspace the CLI is signed in to; without it (an older
    /// CLI), it counts as another. Any other line is for a later version.
    fn relay_says(self: &Arc<Self>, line: &str) -> Result<()> {
        let Ok(said) = serde_json::from_str::<Value>(line) else { return Ok(()) };
        if said["type"] != "sessions" || !self.cfg.reason {
            return Ok(());
        }
        *self.relay_listed.lock().unwrap() = Some(Instant::now());
        {
            let mut g = self.inner.lock().unwrap();
            g.workspace_team = g.team.as_ref().filter(|_| said["workspace"] == true).map(|t| t.id.clone());
        }
        if let Some(e) = said["error"].as_str() {
            bail!("{e}");
        }
        self.take_list(&said, true)
    }

    async fn reason_sync(self: &Arc<Self>) -> Result<()> {
        let Some(bin) = agent::find_bin("reason") else { return Ok(()) };
        self.sync_from(&bin).await
    }

    async fn sync_from(self: &Arc<Self>, bin: &std::path::Path) -> Result<()> {
        if self.relay_lists() {
            return Ok(());
        }
        let narrow = self.plain_until.lock().unwrap().is_none_or(|until| Instant::now() >= until);
        let narrowed =
            if narrow { list_sessions(bin, true).await.ok().filter(|out| out.status.success()) } else { None };
        let out = match narrowed {
            Some(out) => out,
            None => {
                let out = list_sessions(bin, false).await?;
                // Whatever the narrow list failed on, the plain one works: read it for a while. When both fail
                // (signed out, offline), the next time tries narrow again.
                if narrow && out.status.success() {
                    *self.plain_until.lock().unwrap() = Some(Instant::now() + PLAIN_FOR);
                }
                out
            }
        };
        if !out.status.success() {
            bail!("{}", String::from_utf8_lossy(&out.stderr).trim());
        }
        // The relay may have spoken meanwhile, as at a start: its list has the finished ones, which this one would drop.
        if self.relay_lists() {
            return Ok(());
        }
        self.take_list(&serde_json::from_slice(&out.stdout)?, false)
    }

    /// Makes the sessions of `list` the ones listed here, and sends them the mail that waits. With `finished`, those that
    /// stay reachable after their reply too: only for a list of the sessions this person started.
    fn take_list(self: &Arc<Self>, list: &Value, finished: bool) -> Result<()> {
        let now = util::now_ms();
        let items = list["items"].as_array().map_or(&[][..], Vec::as_slice);
        let (mut live, mut replied): (Vec<&Value>, Vec<&Value>) =
            items.iter().filter(|s| s["is_archived"] != true).partition(|s| s["finished_at"].is_null());
        if finished {
            let wrote = self.inner.lock().unwrap().store.wrote_since(now - DAY_MS)?;
            replied.retain(|s| session_key(s).is_some_and(|key| wrote.contains(&key)));
            replied.sort_by_key(|s| std::cmp::Reverse(s["finished_at"].as_str().and_then(util::from_utc)));
            live.extend(replied.into_iter().take(FINISHED));
        }

        let mut seen = HashSet::new();
        for s in live {
            let Some(key) = session_key(s) else { continue };
            let text = |k: &str| s[k].as_str().filter(|v| !v.is_empty()).map(str::to_string);
            let title = text("title").map(|t| crate::team::without_tickets(&t));
            seen.insert(key.clone());
            if !self.inner.lock().unwrap().live.contains_key(&key) {
                let git = GitInfo { root: None, repo: text("repo"), branch: text("branch") };
                // Named for its repo, else for the first words of its title (kept once chosen).
                let name = git
                    .repo
                    .is_none()
                    .then(|| title.as_deref().map(first_words))
                    .flatten()
                    .map(|t| util::joined(&t, "reason"));
                let reg = SessionReg {
                    key: key.clone(),
                    agent: "reason".into(),
                    cwd: "~".into(),
                    agent_session_id: key.strip_prefix("reason:").map(str::to_string),
                    pid: None,
                    tier: Tier::Push,
                    name,
                    claude_dir: None,
                };
                // Quietly: its mail goes out below, once it is known whether it has finished, when not all mail starts it.
                self.register_quiet(None, reg, git)?;
            }
            let mut g = self.inner.lock().unwrap();
            if let Some(l) = g.live.get_mut(&key) {
                // Seen just now: keeps it from being pruned like a session whose hooks went quiet.
                l.last_hook = Some(now);
                l.doing = title;
                l.finished = !s["finished_at"].is_null();
                let status = if s["status"].as_str() == Some("running") { "busy" } else { "idle" };
                // Idle since its last reply, not since this daemon first saw it: a restart makes no old one look new.
                let finished = s["finished_at"].as_str().and_then(util::from_utc).filter(|_| status == "idle");
                if l.status.as_ref().is_none_or(|(st, at)| st != status || finished.is_some_and(|f| f != *at)) {
                    l.status = Some((status.to_string(), finished.unwrap_or(now)));
                }
            }
            // Mail a failed push left behind goes out again, and what waited for it to work.
            let address = g.live.get(&key).map(|l| self.addr(&l.name));
            if let Some(address) = address {
                let waiting: Vec<_> = g.pending(&address)?.into_iter().filter(|m| m.wake).collect();
                if !waiting.is_empty() {
                    self.deliver(&mut g, &key, waiting, true);
                }
            }
        }
        let mut g = self.inner.lock().unwrap();
        let gone: Vec<String> = g
            .live
            .iter()
            .filter(|(k, l)| l.reg.agent == "reason" && !seen.contains(*k))
            .map(|(k, _)| k.clone())
            .collect();
        for key in gone {
            if let Some(l) = g.live.remove(&key) {
                let _ = g.store.touch_session(&l.name, now);
            }
        }
        Ok(())
    }
}

/// The key here of a session as Reason lists it.
fn session_key(s: &Value) -> Option<String> {
    s["session_id"].as_str().or(s["id"].as_str()).map(|id| format!("reason:{id}"))
}

async fn list_sessions(bin: &std::path::Path, narrow: bool) -> Result<std::process::Output> {
    let mut args = vec!["session", "list", "--limit", "20", "--json"];
    if narrow {
        args.extend(["--fields", FIELDS]);
    }
    let out = crate::util::no_window(tokio::process::Command::new(bin))
        .args(args)
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .output();
    Ok(tokio::time::timeout(Duration::from_secs(30), out).await??)
}

fn first_words(title: &str) -> String {
    util::slug(&title.split_whitespace().take(3).collect::<Vec<_>>().join(" "))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::path::PathBuf;

    /// A stub `reason` whose `session list --fields …` fails with `narrow_err`, and whose plain list prints one live
    /// session, or fails with `plain_err`. Each call's arguments go to `calls`. Its folder goes when it does.
    struct Stub {
        dir: PathBuf,
        bin: PathBuf,
        calls: PathBuf,
    }

    impl Stub {
        fn new(narrow_err: &str, plain_err: Option<&str>) -> Stub {
            let plain = match plain_err {
                Some(e) => format!("echo '{e}' >&2; exit 1"),
                None => r#"echo '{"items":[{"session_id":"r-1","status":"running","title":"Fix flaky billing test","finished_at":null,"is_archived":false}]}'"#.into(),
            };
            Stub::running(narrow_err, plain)
        }

        /// The same, with the plain list running `plain`.
        fn running(narrow_err: &str, plain: String) -> Stub {
            let dir = std::env::temp_dir().join(format!("reason-network-reason-{}", ulid::Ulid::generate()));
            std::fs::create_dir_all(&dir).unwrap();
            let (bin, calls) = (dir.join("reason"), dir.join("calls"));
            let script = format!(
                "#!/bin/sh\necho \"$*\" >> '{}'\ncase \" $* \" in *' --fields '*) echo '{narrow_err}' >&2; exit 1;; esac\n{plain}\n",
                calls.display()
            );
            // Written by a child: a file this process has open for writing, which a test forking at that moment
            // holds open until its exec, can't be run (ETXTBSY).
            let written = std::process::Command::new("sh")
                .args(["-c", "printf '%s' \"$1\" > \"$2\" && chmod 755 \"$2\"", "sh", &script])
                .arg(&bin)
                .status()
                .unwrap();
            assert!(written.success());
            Stub { dir, bin, calls }
        }

        /// Whether each call so far asked narrow.
        fn calls(&self) -> Vec<bool> {
            std::fs::read_to_string(&self.calls).unwrap().lines().map(|l| l.contains("--fields")).collect()
        }
    }

    impl Drop for Stub {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    #[tokio::test]
    async fn a_narrow_list_that_fails_falls_back_to_the_plain_list_for_a_while() {
        let d = Arc::new(super::super::test_daemon(Default::default()));
        let stub = Stub::new("Reason: 400 Bad Request: fields: \"repo\" is not a property", None);
        d.sync_from(&stub.bin).await.unwrap();
        assert!(d.inner.lock().unwrap().live.contains_key("reason:r-1"));
        d.sync_from(&stub.bin).await.unwrap();
        assert_eq!(stub.calls(), [true, false, false]);
        // Once the while is up, narrow is tried again.
        *d.plain_until.lock().unwrap() = Some(Instant::now());
        d.sync_from(&stub.bin).await.unwrap();
        assert_eq!(stub.calls(), [true, false, false, true, false]);
        assert!(d.inner.lock().unwrap().live.contains_key("reason:r-1"));
    }

    #[tokio::test]
    async fn a_reason_session_titled_with_an_invite_line_shows_it_without_the_link() {
        let d = Arc::new(super::super::test_daemon(Default::default()));
        let ticket = format!("rn1-{}", "AbCd_-09".repeat(12));
        let title = format!("Join the Reason Network: https://reasonmachines.com/network/join/#{ticket}");
        let item = serde_json::json!({"session_id": "r-1", "status": "running", "title": title, "finished_at": null});
        let stub = Stub::running("no", format!("echo '{}'", serde_json::json!({ "items": [item] })));
        d.sync_from(&stub.bin).await.unwrap();
        let doing = d.inner.lock().unwrap().live["reason:r-1"].doing.clone();
        assert_eq!(doing.as_deref(), Some("Join the Reason Network: (team link)"));
    }

    fn reason_daemon() -> Arc<Daemon> {
        Arc::new(super::super::test_daemon(crate::config::Config { reason: true, ..Default::default() }))
    }

    /// Session `r-1` as Reason lists it.
    fn listed(status: &str, finished: Option<&str>, archived: bool) -> Value {
        serde_json::json!([{"session_id": "r-1", "status": status, "title": "Fix it", "finished_at": finished,
            "is_archived": archived}])
    }

    fn relay_lists(d: &Arc<Daemon>, items: Value) {
        d.relay_says(&serde_json::json!({"type": "sessions", "items": items}).to_string()).unwrap();
    }

    /// Session `id` here wrote to `to` this long ago.
    fn wrote(d: &Daemon, id: &str, to: &str, ago: i64) {
        let m = Message { sent_at: util::now_ms() - ago, ..message(&ulid::Ulid::generate().to_string(), "me/it", to) };
        d.inner.lock().unwrap().store.record_sent(&format!("reason:{id}"), &m, to, "queued").unwrap();
    }

    fn message(id: &str, from: &str, to: &str) -> Message {
        Message {
            id: id.into(),
            from: from.into(),
            from_agent: None,
            from_repo: None,
            to: to.into(),
            via: None,
            reply_to: None,
            body: "still there?".into(),
            wake: true,
            notify: false,
            sent_at: util::now_ms(),
            approval: None,
            files: Vec::new(),
        }
    }

    const DONE: Option<&str> = Some("2026-12-27T22:40:59.314Z");

    #[tokio::test]
    async fn a_reason_session_that_wrote_to_someone_stays_between_replies_until_it_is_archived() {
        let d = reason_daemon();
        let sync = async |items: Value| {
            relay_lists(&d, items);
            let rows = d.local_rows(None, false).await.unwrap();
            rows.into_iter().map(|r| (r.reason_session.unwrap(), r.status, r.since.unwrap())).collect::<Vec<_>>()
        };
        let before = util::now_ms();
        let rows = sync(listed("running", None, false)).await;
        assert!(rows.len() == 1 && rows[0].0 == "r-1" && rows[0].1 == "busy" && rows[0].2 >= before, "{rows:?}");
        let name = d.inner.lock().unwrap().live["reason:r-1"].name.clone();
        wrote(&d, "r-1", "bob/web", 60_000);
        // It replied: idle since then, however late this daemon saw it, and under the same name.
        assert_eq!(sync(listed("exit", DONE, false)).await, [("r-1".into(), "idle".into(), 1_798_411_259_314)]);
        assert_eq!(d.inner.lock().unwrap().live["reason:r-1"].name, name);
        assert_eq!(sync(listed("running", None, false)).await[0].1, "busy");
        assert_eq!(sync(listed("exit", DONE, true)).await, []);
    }

    #[tokio::test]
    async fn the_clis_own_list_gives_no_finished_session_and_the_relays_brings_it_back_with_its_name_and_mail() {
        let d = reason_daemon();
        wrote(&d, "r-1", "bob/web", 60_000);
        relay_lists(&d, listed("exit", DONE, false));
        let name = d.inner.lock().unwrap().live["reason:r-1"].name.clone();
        let mut m = Message { via: Some("*".into()), ..message("all", &d.addr("terminal"), &d.addr(&name)) };
        d.inner.lock().unwrap().store.insert(&mut m, false).unwrap();
        // The relay went quiet. The CLI's list may hold a colleague's session, so a finished one isn't taken from it.
        *d.relay_listed.lock().unwrap() = None;
        let list = serde_json::json!({"items": listed("exit", DONE, false)});
        let stub = Stub::running("no", format!("echo '{list}'"));
        d.sync_from(&stub.bin).await.unwrap();
        assert!(d.inner.lock().unwrap().live.is_empty());
        // Back with the relay: the same name, and the group's message still waits instead of starting a turn.
        relay_lists(&d, listed("exit", DONE, false));
        let g = d.inner.lock().unwrap();
        let l = &g.live["reason:r-1"];
        assert!(l.name == name && l.retry.is_none(), "{}", l.name);
        assert_eq!(g.store.unread_count(&d.addr(&name)).unwrap(), 1);
    }

    #[tokio::test]
    async fn old_mail_starts_no_finished_session_and_goes_in_when_it_next_works() {
        let d = reason_daemon();
        // Where pushes go: it takes each message.
        let stub = Stub::running("no", "exit 0".into());
        d.fake_bins.lock().unwrap().insert("reason", stub.bin.clone());
        wrote(&d, "r-1", "bob/web", 60_000);
        relay_lists(&d, listed("exit", DONE, false));
        let to = d.addr(&d.inner.lock().unwrap().live["reason:r-1"].name);
        let leave = |id: &str, age: i64| {
            let mut m = Message { sent_at: util::now_ms() - age, ..message(id, &d.addr("terminal"), &to) };
            d.inner.lock().unwrap().store.insert(&mut m, false).unwrap();
        };
        let going = || d.inner.lock().unwrap().in_flight.keys().cloned().collect::<HashSet<String>>();
        leave("old", DAY_MS + 60_000);
        relay_lists(&d, listed("exit", DONE, false));
        assert!(going().is_empty());
        // A push that failed within the day still goes out again, alone.
        leave("new", DAY_MS - 60_000);
        relay_lists(&d, listed("exit", DONE, false));
        assert_eq!(going(), HashSet::from(["new".to_string()]));
        relay_lists(&d, listed("running", None, false));
        assert!(going().contains("old"));
    }

    #[tokio::test]
    async fn of_the_finished_the_five_that_replied_last_of_those_that_wrote_within_a_day_stay() {
        let d = reason_daemon();
        // The later in the list, the later its last reply; the first one works.
        let item = |i: usize| {
            let finished = (i > 0).then(|| format!("2026-12-27T22:{i:02}:00.000Z"));
            let status = if i > 0 { "exit" } else { "running" };
            serde_json::json!({"session_id": format!("r-{i}"), "status": status, "finished_at": finished,
                "is_archived": i == 11})
        };
        let here = || {
            let g = d.inner.lock().unwrap();
            (0..12).filter(|i| g.live.contains_key(&format!("reason:r-{i}"))).collect::<Vec<usize>>()
        };
        relay_lists(&d, (0..12).map(item).collect());
        assert_eq!(here(), [0]);
        // The last three to reply: one never wrote, one wrote longer ago, one was refused. The archived one takes no place.
        for i in [1, 2, 3, 4, 5, 6, 7, 11] {
            wrote(&d, &format!("r-{i}"), "bob/web", DAY_MS - 60_000);
        }
        wrote(&d, "r-9", "bob/web", DAY_MS + 60_000);
        let refused = message("no", "me/it", "bob/web");
        d.inner.lock().unwrap().store.record_sent("reason:r-10", &refused, "bob/web", "refused").unwrap();
        relay_lists(&d, (0..12).map(item).collect());
        assert_eq!(here(), [0, 3, 4, 5, 6, 7]);
    }

    #[tokio::test]
    async fn a_teammate_is_not_shown_a_finished_session_and_only_their_answer_on_the_workspaces_network_starts_it() {
        let d = reason_daemon();
        let stub = Stub::running("no", "exit 0".into());
        d.fake_bins.lock().unwrap().insert("reason", stub.bin.clone());
        d.team_up(iroh::SecretKey::generate().public());
        let says = |workspace: Value, items: Value| {
            let line = serde_json::json!({"type": "sessions", "workspace": workspace, "items": items});
            d.relay_says(&line.to_string()).unwrap();
        };
        says(true.into(), listed("running", None, false));
        assert_eq!(d.presence().await.sessions.len(), 1);
        wrote(&d, "r-1", "bob/web", 60_000);
        says(true.into(), listed("exit", DONE, false));
        // The person's own agents see it idle; teammates' machines hear its name only, so an answer reaches it.
        assert_eq!(d.local_rows(None, false).await.unwrap()[0].status, "idle");
        let name = d.inner.lock().unwrap().live["reason:r-1"].name.clone();
        let presence = d.presence().await;
        assert!(presence.sessions.is_empty() && presence.known.contains(&name) && presence.kept.contains(&name));

        let mut n = 0;
        let mut send = |from: &str| {
            n += 1;
            let mut m = message(&format!("m{n}"), from, &d.addr(&name));
            let mut g = d.inner.lock().unwrap();
            g.store.insert(&mut m, false).unwrap();
            d.deliver(&mut g, "reason:r-1", vec![m], true)
        };
        assert_eq!(send("bob/web").0, "pushed");
        // One it never wrote to, and one whose name only begins like that of someone it did.
        for cold in ["eve/web", "bo/web"] {
            let (state, note) = send(cold);
            assert!(state == "queued" && note.contains("workspace network") && note.contains("next works"), "{note}");
        }
        // On any other network the answer waits too: the relay says it isn't the workspace's, or (an older one) nothing.
        for other in [Value::from(false), Value::Null, "true".into()] {
            says(other, listed("exit", DONE, false));
            assert_eq!(send("bob/web").0, "queued");
        }
        // The person's own are not asked for either.
        assert_eq!(send(&d.addr("terminal")).0, "pushed");
        // The network was the workspace's; the person has moved to another since.
        says(true.into(), listed("exit", DONE, false));
        d.team_up(iroh::SecretKey::generate().public());
        assert_eq!(send("bob/web").0, "queued");
    }

    #[tokio::test]
    async fn the_eleventh_start_in_a_day_waits_and_a_push_that_failed_was_none() {
        let d = reason_daemon();
        let stub = Stub::running("no", "exit 0".into());
        d.fake_bins.lock().unwrap().insert("reason", stub.bin.clone());
        wrote(&d, "r-1", "bob/web", 60_000);
        relay_lists(&d, listed("exit", DONE, false));
        let to = d.addr(&d.inner.lock().unwrap().live["reason:r-1"].name);
        let send = |id: &str| {
            let mut m = message(id, &d.addr("terminal"), &to);
            let mut g = d.inner.lock().unwrap();
            g.store.insert(&mut m, false).unwrap();
            d.deliver(&mut g, "reason:r-1", vec![m], true)
        };
        for n in 1..=10 {
            assert_eq!(send(&format!("m{n}")).0, "pushed", "{n}");
        }
        let (state, note) = send("m11");
        assert!(state == "queued" && note.contains("10 times in the last day"), "{note}");
        // Reason didn't take the tenth, so it started nothing.
        d.handed("reason", "reason:r-1", &["m10".into()], Err("away".into()));
        d.inner.lock().unwrap().live.get_mut("reason:r-1").unwrap().retry = None;
        assert_eq!(send("m12").0, "pushed");
        assert_eq!(send("m13").0, "queued");
        // A day after the first, there is room for one again; and a session at work takes any.
        d.inner.lock().unwrap().starts.get_mut("reason:r-1").unwrap()[0].0 -= DAY_MS + 1;
        assert_eq!(send("m14").0, "pushed");
        assert_eq!(send("m15").0, "queued");
        relay_lists(&d, listed("running", None, false));
        assert_eq!(send("m16").0, "pushed");
    }

    #[tokio::test]
    async fn the_clis_own_list_is_dropped_when_the_relay_spoke_while_it_was_read() {
        let d = reason_daemon();
        wrote(&d, "r-1", "bob/web", 60_000);
        let started = std::env::temp_dir().join(format!("reason-network-cli-list-{}", ulid::Ulid::generate()));
        let list = serde_json::json!({"items": listed("exit", DONE, false)});
        let stub = Stub::running(
            "no",
            format!("touch '{0}'; while [ -e '{0}' ]; do sleep 0.05; done; echo '{list}'", started.display()),
        );
        let relay = async {
            while !started.exists() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            relay_lists(&d, listed("exit", DONE, false));
            std::fs::remove_file(&started).unwrap();
        };
        let (synced, ()) = tokio::join!(d.sync_from(&stub.bin), relay);
        synced.unwrap();
        assert!(d.inner.lock().unwrap().live.contains_key("reason:r-1"));
    }

    #[tokio::test]
    async fn a_list_that_fails_either_way_is_one_error_and_tries_narrow_again() {
        let d = Arc::new(super::super::test_daemon(Default::default()));
        let signed_out = "Reason: Not signed in. Run reason login.";
        let stub = Stub::new(signed_out, Some(signed_out));
        assert_eq!(d.sync_from(&stub.bin).await.unwrap_err().to_string(), signed_out);
        assert!(d.plain_until.lock().unwrap().is_none());
        assert_eq!(stub.calls(), [true, false]);
    }

    /// A `reason` whose relay notes what it was asked and, asked for the sessions, prints one and then waits as the real
    /// one does.
    fn relaying() -> Stub {
        let relay = r#"echo "${REASON_NETWORK_LIST_SESSIONS-unset}" >> "$0.asked"
[ "$REASON_NETWORK_LIST_SESSIONS" = 1 ] && echo '{"type":"sessions","items":[{"session_id":"r-1","status":"running","title":"Fix it","finished_at":null}]}'
exec cat"#;
        Stub::running("no", format!("[ \"$2\" = __relay ] || exit 1\n{relay}"))
    }

    /// Runs its relay until `done`.
    async fn relay_until(d: &Arc<Daemon>, stub: &Stub, done: impl Fn() -> bool) {
        let (run, bin) = (d.clone(), stub.bin.clone());
        let relay = tokio::spawn(async move { run.run_relay(&bin).await });
        let until = Instant::now() + Duration::from_secs(20);
        while !done() {
            assert!(Instant::now() < until && !relay.is_finished());
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        relay.abort();
    }

    #[tokio::test]
    async fn the_cli_is_not_started_for_a_list_the_relay_gives() {
        let d = Arc::new(super::super::test_daemon(crate::config::Config { reason: true, ..Default::default() }));
        let stub = relaying();
        relay_until(&d, &stub, || d.inner.lock().unwrap().live.contains_key("reason:r-1")).await;
        std::fs::write(&stub.calls, "").unwrap();
        d.sync_from(&stub.bin).await.unwrap();
        assert!(stub.calls().is_empty());
        // Quiet for a while, the relay no longer counts.
        *d.relay_listed.lock().unwrap() = Instant::now().checked_sub(RELAY_QUIET);
        d.sync_from(&stub.bin).await.unwrap_err();
        assert_eq!(stub.calls(), [true, false]);
    }

    #[tokio::test]
    async fn a_relay_is_asked_for_the_sessions_only_where_they_are_listed() {
        let d = Arc::new(super::super::test_daemon(Default::default()));
        let stub = relaying();
        let asked = || std::fs::read_to_string(format!("{}.asked", stub.bin.display())).unwrap_or_default();
        relay_until(&d, &stub, || asked().ends_with('\n')).await;
        assert_eq!(asked(), "unset\n");
    }

    #[tokio::test]
    async fn a_list_the_relay_could_not_read_takes_nobody_away() {
        let d = Arc::new(super::super::test_daemon(crate::config::Config { reason: true, ..Default::default() }));
        let live = || d.inner.lock().unwrap().live.contains_key("reason:r-1");
        // What isn't a list changes nothing, and doesn't count as one.
        for line in ["", "not json", "{}", r#"{"type":"later","items":[]}"#] {
            d.relay_says(line).unwrap();
        }
        assert!(!d.relay_lists());
        d.relay_says(r#"{"type":"sessions","items":[{"session_id":"r-1","finished_at":null}]}"#).unwrap();
        let away = d.relay_says(r#"{"type":"sessions","error":"Reason is away"}"#).unwrap_err();
        assert_eq!(away.to_string(), "Reason is away");
        assert!(live() && d.relay_lists());
        d.relay_says(r#"{"type":"sessions","items":[]}"#).unwrap();
        assert!(!live());
    }

    #[tokio::test]
    async fn a_daemon_that_lists_no_reason_sessions_ignores_the_relays() {
        let d = Arc::new(super::super::test_daemon(Default::default()));
        d.relay_says(r#"{"type":"sessions","items":[{"session_id":"r-1","finished_at":null}]}"#).unwrap();
        assert!(d.inner.lock().unwrap().live.is_empty() && !d.relay_lists());
    }
}
