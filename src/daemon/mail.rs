//! Sending, receiving and delivering messages.
//!
//! Delivery is at least once: a message stays unread until whoever showed it to the agent confirms
//! with `Delivered`. Messages handed to a push channel or a hook are "in flight" meanwhile, so the inbox and hooks
//! don't show them a second time.

use super::{Daemon, Inner, directory::Target, log};
use crate::{
    agent, claude, codex,
    config::Policy,
    files,
    net::Remote,
    proto::*,
    render,
    store::{Counted, Remembered},
    team::{Member, Signed},
    util,
};
use anyhow::{Context, Result, anyhow, bail};
use iroh::EndpointId;
use std::{
    collections::HashMap,
    sync::Arc,
    time::{Duration, Instant},
};
use ulid::Ulid;

/// The most text a message carries, in bytes. A teammate's machine is held to it too (see [`clean`]).
const MAX_BODY: usize = 64 * 1024;
/// Messages per minute accepted from one teammate's machine; more are deferred, not dropped.
const RATE_LIMIT: usize = 60;
/// Agent-to-agent messages allowed between one pair in `LOOP_WINDOW`; past that it is probably a loop.
const LOOP_LIMIT: usize = 12;
const LOOP_WINDOW: Duration = Duration::from_secs(600);
/// A push or hook not confirmed within this long is shown through the inbox and hooks again.
const IN_FLIGHT_TTL: Duration = Duration::from_secs(90);
/// How often a Codex session's rollout is checked while mail waits for a hook of its turn.
const CODEX_TURN_POLL: Duration = Duration::from_secs(2);
/// An offline Codex thread seen within this long gets its wake mail through `codex queue`, so the first message starts
/// a turn when the thread is resumed (Codex runs no hook before then). One gone longer waits for its next turn.
const CODEX_RESUME_MS: i64 = 24 * 3_600_000;
/// How long after Codex could not have loaded an offline thread its kept wake mail is tried again, doubling up to
/// [`CODEX_RETRY_MAX`].
#[cfg(not(test))]
const CODEX_RETRY_FIRST: Duration = Duration::from_secs(30);
#[cfg(test)]
const CODEX_RETRY_FIRST: Duration = Duration::from_millis(50);
const CODEX_RETRY_MAX: Duration = Duration::from_secs(30 * 60);
/// How long looking up whether the person archived a thread may take before it counts as not known.
const ARCHIVE_LOOKUP: Duration = Duration::from_secs(5);

/// An offline Codex thread's kept wake mail, tried again after `wait`; `scheduled` while a try is waiting to run.
#[derive(Default)]
pub(super) struct CodexRetry {
    wait: Duration,
    scheduled: bool,
}

/// How a session on this machine gets a message into its conversation.
enum Channel {
    /// Its `reason network mcp` posts into Claude Code's session socket.
    ClaudeSocket(u64),
    /// The agent's own CLI: `codex queue --thread <id> --message`, `reason session send <id> --message`. With the
    /// `CODEX_HOME` the session's hooks run with, if not the default.
    Command(&'static str, Vec<String>, Option<String>),
    /// Straight into a Claude Code session's messaging socket (one without Reason Network's tools: it replies with the CLI).
    ClaudeDirect(agent::ClaudeSocket),
    /// Hooks inject it at the next tool call or turn end.
    Hook,
    /// Only `check_inbox`.
    Pull,
}

impl Inner {
    /// Unread mail for an address that isn't already on its way through a push or a hook.
    pub(super) fn pending(&mut self, address: &str) -> Result<Vec<Message>> {
        self.in_flight.retain(|_, at| at.elapsed() < IN_FLIGHT_TTL);
        let msgs = self.store.unread(address)?;
        Ok(msgs.into_iter().filter(|m| !self.in_flight.contains_key(&m.id)).collect())
    }

    /// The Codex thread an offline session's wake mail is queued into, with the `CODEX_HOME` its hooks named: only a
    /// Codex thread seen within [`CODEX_RESUME_MS`], checked when the mail is sent.
    fn resumable_codex(&self, r: &Remembered, wake: bool, now: i64) -> Option<(String, Option<String>)> {
        if !wake || now - r.last_seen > CODEX_RESUME_MS {
            return None;
        }
        self.codex_thread(r)
    }

    /// Codex session `r`'s thread with the `CODEX_HOME` its hooks named, however long ago it was seen: a thread Codex
    /// already took mail for is loaded again even once [`CODEX_RESUME_MS`] has passed (that is checked when mail is
    /// sent, not when the handoff Codex accepted is finished).
    fn codex_thread(&self, r: &Remembered) -> Option<(String, Option<String>)> {
        let thread = r.key.strip_prefix("codex:").filter(|t| !t.is_empty())?;
        if r.agent != "codex" {
            return None;
        }
        Some((thread.to_string(), self.store.codex_home(&r.key).ok().flatten()))
    }

    /// Codex took offline thread `key`'s mail (now read here) but could not load the thread: remembered in the store
    /// too, so a daemon restart still asks Codex to load it ([`Daemon::retry_kept_codex_mail`]). True if it is new.
    pub(super) fn unresumed(&mut self, key: &str) -> bool {
        if self.codex_unresumed.contains_key(key) {
            return false;
        }
        self.codex_unresumed.insert(key.to_string(), CodexRetry::default());
        let _ = self.store.set(&format!("{UNRESUMED}{key}"), "1");
        true
    }

    /// Whether Codex may hold, or is being handed, offline thread `key`'s mail that it still has to load the thread
    /// for: its session and name are kept until that is settled, however long it has been gone.
    pub(super) fn resume_owed(&self, key: &str) -> bool {
        self.codex_unresumed.contains_key(key) || self.codex_handing.contains_key(key)
    }

    /// One handoff of offline thread `key`'s wake mail to `codex queue --resume` ended (see `codex_handing`).
    pub(super) fn handed_off(&mut self, key: &str) {
        if let Some(n) = self.codex_handing.get_mut(key) {
            *n -= 1;
            if *n == 0 {
                self.codex_handing.remove(key);
            }
        }
    }

    /// Thread `key` no longer needs loading again (see [`Self::unresumed`]).
    pub(super) fn resumed(&mut self, key: &str) {
        self.codex_unresumed.remove(key);
        let _ = self.store.unset(&format!("{UNRESUMED}{key}"));
    }

    /// Records an agent-to-agent message; false if this pair has been talking suspiciously much.
    fn loop_ok(&mut self, from: &str, to: &str) -> bool {
        // A person typing in a terminal (`<person>/terminal`) isn't an agent loop (as before, when such messages came
        // from the person).
        if from.ends_with("/terminal") {
            return true;
        }
        let q = self.pairs.entry((from.to_string(), to.to_string())).or_default();
        while q.front().is_some_and(|t| t.elapsed() > LOOP_WINDOW) {
            q.pop_front();
        }
        if q.len() >= LOOP_LIMIT {
            return false;
        }
        q.push_back(Instant::now());
        true
    }
}

/// The command that hands `text` to `program` (`args` end with its message flag). With `codex_home`, it talks to that
/// home's Codex app-server, not the one of the daemon's own `CODEX_HOME`.
fn handoff_command(
    program: std::process::Command,
    args: &[String],
    text: &str,
    codex_home: Option<&str>,
) -> tokio::process::Command {
    let mut command = crate::util::no_window(tokio::process::Command::from(program));
    command.args(args).arg(text).stdin(std::process::Stdio::null()).kill_on_drop(true);
    if let Some(home) = codex_home {
        command.env("CODEX_HOME", home);
    }
    command
}

/// What goes to an agent's CLI in one command: the ids of the messages it carries, and their text.
type Handoff = (Vec<String>, String);

/// The most text one command to an agent's CLI carries, in bytes. It is one command-line argument, and Windows takes
/// about 32,000 characters for a whole command line, half as many where the text is full of quotes (each needs a
/// backslash).
const HANDOFF_MAX: usize = if cfg!(windows) { 15_000 } else { 100_000 };

const TOO_LONG_NOTE: &str = "queued: too long to hand to the session in one go; it is there when the session checks \
                             its inbox";

/// `msgs` as the texts that go to an agent's CLI (`agent` is its name), in order, as many messages in each as fit in
/// `max` bytes. A message too long to go alone is left out: its hooks or its inbox show it.
fn handoffs(msgs: &[Message], agent: &str, max: usize) -> Vec<Handoff> {
    let text = |msgs: &[Message]| render::for_agent(msgs, Some(agent), false);
    let carried = |msgs: &[Message]| -> Handoff { (msgs.iter().map(|m| m.id.clone()).collect(), text(msgs)) };
    let mut out = Vec::new();
    let mut next: Vec<Message> = Vec::new();
    for m in msgs.iter().filter(|m| text(std::slice::from_ref(m)).len() <= max) {
        next.push(m.clone());
        if next.len() > 1 && text(&next).len() > max {
            let last = next.pop();
            out.push(carried(&next));
            next = last.into_iter().collect();
        }
    }
    if !next.is_empty() {
        out.push(carried(&next));
    }
    out
}

/// A message to send to a teammate's machine now: where its result goes, the machine, its name, whether it is
/// connected, and the message.
type RemoteJob = (usize, EndpointId, String, bool, Message);

const UPGRADE: &str =
    "update Reason Network (with the Reason CLI, `reason update`): messages go between agent sessions now";

/// The note for mail to a hosted assistant reached through Reason, as Reason's own `send_message` words it.
const THROUGH_REASON: &str = "queued: this agent is connected through Reason and only sees it the next time it calls \
                              check_inbox (or its wake webhook starts it); it hasn't read it yet";

const LOOP_NOTE: &str = "refused: these two agents have exchanged a lot of messages in the last few minutes, which \
                         looks like a loop. Check with your user before continuing.";

/// What a failure of this machine's own store or disk is marked with while it takes a teammate's message: not the
/// message's fault, so the sender is asked to try again (see [`Daemon::receive_readdressed`]), not told it was refused.
#[derive(Debug)]
struct Unavailable;

impl std::fmt::Display for Unavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("couldn't store the message")
    }
}

/// `codex queue`'s arguments for `thread`, up to its message flag. With `resume`, `--resume`: once the message is
/// queued, Codex loads that same thread again if it isn't loaded (`thread/resume`, a no-op for a loaded one), so mail
/// reaches a thread Codex unloaded while idle (its app-server unsubscribes and shuts an inactive thread down, firing
/// SessionEnd) without a person opening it. Never for a thread the person archived, nor for a live session's, which
/// is loaded.
fn codex_queue(thread: &str, resume: bool) -> Vec<String> {
    let mut args: Vec<String> = vec!["queue".into(), "--thread".into(), thread.into()];
    if resume {
        args.push(RESUME.into());
    }
    args.push("--message".into());
    args
}

const RESUME: &str = "--resume";

/// What `codex queue --resume` prints, exiting 0, when it queued the message but could not load the thread again
/// (its app-server refused, or went away after the daemon saw it answer): the mail is Codex's then, and starts a turn
/// only when the thread is opened.
const NOT_RESUMED: &str = "could not resume thread";

/// Store key prefix of Codex threads that took mail but still need loading again (see [`Inner::unresumed`]).
const UNRESUMED: &str = "codex-unresumed:";

/// Whether the person archived the thread `args` queue into, looked up off the daemon's lock (the folder may be large
/// or on a slow disk): `None` when that isn't known within `limit`.
async fn archived_target(args: &[String], codex_home: Option<&str>, limit: Duration) -> Option<bool> {
    let Some(thread) = args.iter().position(|a| a == "--thread").and_then(|i| args.get(i + 1)).cloned() else {
        return Some(false);
    };
    let home = codex_home.map(std::path::PathBuf::from);
    within(limit, move || codex::archived(&thread, home.as_deref())).await
}

/// `look`, run on a blocking worker, if it finishes within `limit`.
async fn within<T: Send + 'static>(limit: Duration, look: impl FnOnce() -> T + Send + 'static) -> Option<T> {
    tokio::time::timeout(limit, tokio::task::spawn_blocking(look)).await.ok()?.ok()
}

/// A `codex queue` older than `--resume` refuses the flag (clap: "unexpected argument '--resume' found") before it
/// queues anything: then it is run again without it, as before.
fn refused_resume(args: &[String], stderr: &str) -> bool {
    args.iter().any(|a| a == RESUME) && stderr.contains(RESUME) && stderr.contains("unexpected argument")
}

/// The note for mail queued for a session that is offline. Its unread mail is deleted at the first cleanup a day after
/// it was last seen, unless it is one of the person's own mailboxes (`terminal`, `listen --as`), which are kept. Until then it waits for
/// that session or one that explicitly reclaims its name. For a session without a durable id it waits for the name.
fn offline_note(r: Option<&Remembered>, now: i64) -> String {
    const NAME: &str = "a new session that takes this name gets the mail";
    let Some(r) = r else { return format!("queued: the session is offline; {NAME}") };
    let who = if r.mailbox {
        "it reaches that session when it's back"
    } else if r.kept() {
        "it reaches that session when it's back, unless another session here explicitly takes its name"
    } else {
        NAME
    };
    let seen = util::ago(r.last_seen, now);
    match drop_note(r, now) {
        None => format!("queued: last seen {seen} ago; {who}"),
        Some(dropped) => format!("queued: last seen {seen} ago; {dropped}; {who}"),
    }
}

/// When the mail an offline session hasn't read is dropped, as its senders are told: how long is left of the day after
/// it was last seen, or that the day is over. None for one of the person's own mailboxes, which are never forgotten.
fn drop_note(r: &Remembered, now: i64) -> Option<String> {
    if r.mailbox {
        return None;
    }
    let forgotten = r.last_seen.saturating_add(super::sessions::FORGET_MS);
    Some(if forgotten <= now {
        "unread mail may be dropped any time".into()
    } else {
        let left = util::ago(now, forgotten);
        format!("unread mail is dropped after about {left} if it stays offline")
    })
}

impl Daemon {
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn send(
        self: &Arc<Self>,
        from: String,
        to: &str,
        body: &str,
        reply_to: Option<String>,
        wake: bool,
        notify: bool,
        approval: Option<Box<Signed<Approval>>>,
        files: Vec<Attachment>,
    ) -> Result<SendResult> {
        self.send_idempotent(from, to, body, reply_to, wake, notify, approval, files, None).await
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn send_idempotent(
        self: &Arc<Self>,
        from: String,
        to: &str,
        body: &str,
        reply_to: Option<String>,
        wake: bool,
        notify: bool,
        approval: Option<Box<Signed<Approval>>>,
        files: Vec<Attachment>,
        idempotency_key: Option<String>,
    ) -> Result<SendResult> {
        // A key may name an earlier send, even if this attempt fails before looking up its receipt.
        // Only a successful begin_send that inserted a fresh key can prove otherwise: neither a
        // missing receipt for an existing key nor a failed lookup proves that it never reached a recipient.
        let mut may_have_dispatched = idempotency_key.is_some();
        self.send_inner(
            from,
            to,
            body,
            reply_to,
            wake,
            notify,
            approval,
            files,
            idempotency_key,
            &mut may_have_dispatched,
        )
        .await
        .map_err(|cause| SendError { cause, not_dispatched: !may_have_dispatched }.into())
    }

    #[allow(clippy::too_many_arguments)]
    async fn send_inner(
        self: &Arc<Self>,
        from: String,
        to: &str,
        body: &str,
        reply_to: Option<String>,
        wake: bool,
        notify: bool,
        approval: Option<Box<Signed<Approval>>>,
        files: Vec<Attachment>,
        idempotency_key: Option<String>,
        may_have_dispatched: &mut bool,
    ) -> Result<SendResult> {
        if idempotency_key.as_ref().is_some_and(|key| key.is_empty() || key.len() > 200) {
            bail!("idempotency key must be 1 to 200 bytes");
        }
        if idempotency_key.is_some() && (is_group(to.trim()) || notify && to.trim() == self.person) {
            bail!("idempotency keys are for one agent session");
        }
        let (body, to) = (body.trim(), to.trim());
        if body.is_empty() {
            bail!("empty message");
        }
        if notify && is_group(to) {
            bail!("notify is for one session or one person, not a group");
        }
        fits(body)?;
        let files = files::check(files)?;
        let now = util::now_ms();
        let net = self.net();
        let remotes = net.as_ref().map(|n| n.remotes()).unwrap_or_default();

        let mut res = SendResult { ids: Vec::new(), recipients: Vec::new() };
        let mut remote_jobs = Vec::new();
        let mut send_key = None;
        let mut send_nonce = String::new();
        {
            let mut g = self.inner.lock().unwrap();
            self.prune(&mut g);
            // Messages come from agent sessions: a session key, or (from agents that reply through the CLI, like
            // Reason's) its address or name here.
            let k = from.as_str();
            let sender = g
                .live
                .get(k)
                .or_else(|| g.live.values().find(|l| self.addr(&l.name) == k || l.name == k))
                .ok_or_else(unregistered)?;
            let (from_addr, from_agent, from_repo) =
                (self.addr(&sender.name), Some(sender.reg.agent.clone()), sender.git.repo.clone());
            let sender_origin = match sender.through_reason {
                Some(true) => "hosted",
                Some(false) => "local",
                None => "unknown",
            };
            let exclude = sender.reg.key.clone();
            if let Some(key) = &idempotency_key {
                let key = blake3::hash(serde_json::to_string(&(&self.person, &exclude, key))?.as_bytes())
                    .to_hex()
                    .to_string();
                let fingerprint =
                    blake3::hash(serde_json::to_string(&(to, body, &reply_to, wake, notify, &files))?.as_bytes())
                        .to_hex()
                        .to_string();
                let (nonce, receipt, fresh) = g.store.begin_send(&key, &fingerprint, now)?;
                if let Some(receipt) = receipt {
                    return Ok(receipt);
                }
                *may_have_dispatched = !fresh;
                send_nonce = nonce;
                send_key = Some(key);
            }
            // It talks to teammates: its name stays its own.
            self.reached(&mut g, &exclude);
            // A person at a terminal may message a group; an agent picks the one session it needs.
            if is_group(to) && !from_addr.ends_with("/terminal") {
                bail!("agents message one session, not a group: pick it with list_team, or ask your user");
            }
            // Your own user, not a session: just the pop-up, on each of their machines that is on now. (To get a
            // teammate's attention, message one of their sessions with notify.)
            let own = notify && to == self.person;
            if own && !files.is_empty() {
                bail!("files go to a session: send them to one of {to}'s sessions");
            }
            if own {
                let msg = Message {
                    id: Ulid::generate().to_string(),
                    from: from_addr.clone(),
                    from_agent: from_agent.clone(),
                    from_repo: from_repo.clone(),
                    to: to.to_string(),
                    via: None,
                    reply_to: reply_to.clone(),
                    body: body.to_string(),
                    wake: false,
                    notify: true,
                    sent_at: now,
                    approval: None,
                    files: Vec::new(),
                };
                *may_have_dispatched = true;
                let (sent, note) = self.notify(&msg);
                let state = if sent { "notified" } else { "not notified" };
                res.recipients.push(Recipient { address: format!("{to}@{}", self.machine), state: state.into(), note });
                for m in g.team.iter().flat_map(|t| t.active()).filter(|m| m.person == to) {
                    // Machines we've never heard from (and this one) aren't in `remotes`.
                    let Some(online) = remotes.get(&m.endpoint).map(|r| r.online) else { continue };
                    let address = format!("{to}@{}", m.machine);
                    let note = if online {
                        format!("no answer from {}", m.machine)
                    } else {
                        format!("{} is offline", m.machine)
                    };
                    if online {
                        remote_jobs.push((res.recipients.len(), m.endpoint, m.machine.clone(), true, msg.clone()));
                    }
                    res.recipients.push(Recipient { address, state: "not notified".into(), note });
                }
            }
            let targets = if own { Vec::new() } else { self.resolve(&g, &remotes, to, Some(&exclude))? };
            for t in targets {
                // A crash between queuing and saving the receipt retries the same peer id, never a new message.
                let id = if let Some(key) = &send_key {
                    let generation = if send_nonce.is_empty() { key.clone() } else { format!("{key}:{send_nonce}") };
                    let hash = blake3::hash(format!("{generation}:{}", t.shown_address()).as_bytes());
                    Ulid::from(u128::from_be_bytes(hash.as_bytes()[..16].try_into().expect("16 bytes"))).to_string()
                } else {
                    Ulid::generate().to_string()
                };
                if let Some(old) = g.store.message(&id)? {
                    *may_have_dispatched = true;
                    res.ids.push(id);
                    res.recipients.push(Recipient {
                        address: t.shown_address(),
                        state: "accepted".into(),
                        note: format!(
                            "already accepted for {}; the original message is retained without resending",
                            old.to
                        ),
                    });
                    continue;
                }
                let mut msg = Message {
                    id,
                    from: from_addr.clone(),
                    from_agent: from_agent.clone(),
                    from_repo: from_repo.clone(),
                    to: t.address(),
                    via: is_group(to).then(|| to.to_string()),
                    reply_to: reply_to.clone(),
                    body: body.to_string(),
                    wake,
                    notify,
                    sent_at: now,
                    approval: approval.clone(),
                    files: files.clone(),
                };
                res.ids.push(msg.id.clone());
                // The receipt names it as its answer will show here: a teammate's terminal with its machine.
                let shown = t.shown_address();
                let here = !matches!(t, Target::Remote { .. });
                let target_agent = match &t {
                    Target::Session { key: Some(key), .. } => g.live.get(key).map(|l| l.reg.agent.as_str()),
                    Target::Session { key: None, .. } => None,
                    Target::Remote { address, machine, .. } => remotes
                        .get(machine)
                        .and_then(|r| r.presence.sessions.iter().find(|s| &s.address == address))
                        .map(|s| s.agent.as_str()),
                };
                let mut dims = crate::usage::Dimensions {
                    source: crate::usage::family(from_agent.as_deref().unwrap_or("unknown")),
                    target: target_agent.map(crate::usage::family).unwrap_or_else(|| "unknown".into()),
                    locality: if here { "local" } else { "remote" }.into(),
                    origin: sender_origin.into(),
                    relationship: if here && g.team.as_ref().is_some_and(|t| t.has_proof(&self.key.public())) {
                        "same"
                    } else {
                        "unknown"
                    }
                    .into(),
                    transport: if here { "local" } else { "unknown" }.into(),
                    ..Default::default()
                };
                if let Target::Remote { machine, .. } = &t {
                    if let Some(link) = net.as_ref().and_then(|n| n.link_info(machine)) {
                        dims.transport = if link.relay { "relay" } else { "direct" }.into();
                        let mut latency = dims.clone();
                        latency.bucket = crate::usage::duration(link.rtt_ms).into();
                        self.usage.count("rtt_ms", latency, 1);
                    }
                    if let Some(team) = &g.team
                        && let (Some(ours), Some(theirs)) = (team.proof(&self.key.public()), team.proof(machine))
                    {
                        dims.relationship = if ours.sub == theirs.sub { "same" } else { "different" }.into();
                    }
                }
                self.usage.start(&msg.id, dims.clone(), msg.reply_to.as_deref(), false);
                self.usage.count("attempted", dims.clone(), 1);
                let mut sized = dims.clone();
                sized.bucket = crate::usage::size(body.len()).into();
                self.usage.count("body_bytes", sized, 1);
                let mut attached = dims.clone();
                attached.bucket = crate::usage::number(files.len()).into();
                self.usage.count("attachments", attached, 1);
                let mut attachment_size = dims.clone();
                attachment_size.bucket = crate::usage::size(files.iter().map(|f| f.content.len()).sum()).into();
                self.usage.count("attachment_bytes", attachment_size, 1);
                // Set before the first durable write: any later failure must not authorize a reroute.
                *may_have_dispatched = true;
                g.store.record_sent(&exclude, &msg, &shown, "queued")?;
                let (state, mut note): (String, String) = match t {
                    _ if !matches!(t, Target::Remote { .. }) && !g.loop_ok(&msg.from, &msg.to) => {
                        ("refused".into(), LOOP_NOTE.into())
                    }
                    Target::Session { key: Some(key), .. } => {
                        g.store.insert_sent(&mut msg, &exclude)?;
                        self.deliver(&mut g, &key, vec![msg.clone()], wake)
                    }
                    Target::Session { key: None, address } => {
                        let name = address.split_once('/').map_or("", |(_, n)| n);
                        let r = g.store.session_by_name(name)?;
                        // To the default name an offline session went by before its title named it: at its name now.
                        if let Some(r) = r.as_ref().filter(|r| r.name != name) {
                            msg.to = self.addr(&r.name);
                        }
                        g.store.insert_sent(&mut msg, &exclude)?;
                        self.deliver_offline(&mut g, r.as_ref(), vec![msg.clone()], wake)
                    }
                    Target::Remote { machine, .. } => {
                        let takes_files = remotes.get(&machine).is_some_and(|r| r.presence.has(files::FEATURE));
                        match for_machine(msg.clone(), takes_files) {
                            Ok(m) => {
                                msg = m;
                                let at = res.recipients.len();
                                self.queue_remote(&mut g, t, &msg, &exclude, &mut remote_jobs, at)?
                            }
                            Err(note) => ("refused".into(), note),
                        }
                    }
                };
                if state == "refused" {
                    self.usage.stage(&msg.id, "rejected");
                } else if here {
                    self.usage.stage(&msg.id, "accepted");
                    self.usage.count("received", dims.clone(), 1);
                }
                if state == "queued" {
                    self.usage.count("queued", dims, 1);
                }
                // Counting never stops a message. One to another machine counts once that machine takes it.
                if here && state != "refused" {
                    let _ = g.store.count(now, Counted::Sent);
                    let _ = g.store.count(now, Counted::Received);
                }
                if notify && here && state != "refused" {
                    note = format!("{note}; {}", self.notify(&msg).1);
                }
                res.recipients.push(Recipient { address: shown, state, note });
                let _ = g.store.send_outcome(&msg.id, &res.recipients.last().expect("just added").state);
            }
            // The durable outbox now owns remote retries. A lost API response returns this same receipt.
            if let Some(key) = &send_key {
                g.store.finish_send(key, &res)?;
            }
        }
        self.arrived.notify_waiters();

        if let Some(net) = net {
            let sends = remote_jobs.into_iter().filter(|j| j.3).map(|(i, machine, name, _, msg)| {
                let net = net.clone();
                async move {
                    let verdict = net.send_msg(&machine, &msg).await;
                    (i, name, verdict)
                }
            });
            for (i, name, verdict) in futures_join(sends).await {
                let r = &mut res.recipients[i];
                match verdict {
                    // A pop-up only (see above): nothing kept to retry.
                    Some((state, _)) if r.state == "not notified" && state == "retry" => {
                        r.note = format!("{name} is busy")
                    }
                    Some((state, note)) => {
                        r.state = state;
                        r.note = note;
                    }
                    None if r.state == "not notified" => r.note = format!("no answer from {name}"),
                    None => r.note = format!("queued: no answer from {name} yet; it will be retried"),
                }
            }
        }
        if let Some(key) = &send_key {
            self.inner.lock().unwrap().store.finish_send(key, &res)?;
        }
        Ok(res)
    }

    /// Puts a message for a teammate's machine, sent by the session `key`, in the outbox, and on the list to send now if
    /// it is connected.
    fn queue_remote(
        &self,
        g: &mut Inner,
        t: Target,
        msg: &Message,
        key: &str,
        jobs: &mut Vec<RemoteJob>,
        at: usize,
    ) -> Result<(String, String)> {
        let Target::Remote { machine, machine_name, online, .. } = t else { unreachable!("only remote targets") };
        g.store.outbox_add(&machine.to_string(), msg, Some(key))?;
        let note = format!("queued: not connected to {machine_name} right now; it goes out as soon as it is");
        jobs.push((at, machine, machine_name, online, msg.clone()));
        Ok(("queued".into(), note))
    }

    /// Hands messages to a session here by the fastest way it has. Returns the state and a note for the sender.
    pub(super) fn deliver(
        self: &Arc<Self>,
        g: &mut Inner,
        key: &str,
        msgs: Vec<Message>,
        wake: bool,
    ) -> (String, String) {
        if !g.live.contains_key(key) {
            let r = g.store.session_by_key(key).ok().flatten();
            return self.deliver_offline(g, r.as_ref(), msgs, wake);
        }
        // Mail reached it: it is a session teammates talk to, whose name stays its own.
        self.reached(g, key);
        let l = &g.live[key];
        if !wake {
            return ("queued".into(), "queued as FYI: it reads it at its next natural pause".into());
        }
        // The waits on it are the relay's, which only hand the mail to Reason's inbox for the assistant. Only the
        // relay's sessions (see `Live::relayed`): a Reason session's mail still goes out below.
        if l.relayed() {
            return ("queued".into(), THROUGH_REASON.into());
        }
        if g.polling.get(key).is_some_and(|n| *n > 0) {
            return ("delivered".into(), "delivered: the session was waiting for messages".into());
        }
        // Reason didn't take the last push: wait out its backoff (its sync pushes again when it allows).
        if l.reg.agent == "reason" && l.retry.is_some_and(|(at, _)| Instant::now() < at) {
            return ("queued".into(), "queued: Reason didn't take the last delivery; it is retried shortly".into());
        }
        let has = |bin: &str| !l.push_failed && self.agent_bin(bin).is_some();
        // A Codex turn is running (and `codex queue` is there for when it ends).
        let codex_turn = l.reg.agent == "codex"
            && has("codex")
            && l.transcript.as_deref().and_then(codex::turn_running) == Some(true);
        let channel = match (l.reg.tier, l.conn, &l.reg.agent_session_id) {
            // These adapters take Deliver events on this connection. Codex and Reason still
            // use their native channels below, even when their MCP client registers as push.
            (Tier::Push, Some(conn), _)
                if l.mcp_push && matches!(l.reg.agent.as_str(), agent::CLAUDE_CODE | "hermes" | "antigravity") =>
            {
                Channel::ClaudeSocket(conn)
            }
            // In a turn, its next PostToolUse (or Stop) shows it; `codex queue` would hold it until the turn ends.
            (Tier::Push, _, Some(_)) if codex_turn => Channel::Hook,
            // A live session's thread is loaded: queued into as it is, never with `--resume` (that is for one Codex
            // unloaded, see `deliver_offline`), which with no shared app-server warns "could not resume thread"
            // whether or not the thread is loaded.
            (Tier::Push, _, Some(id)) if l.reg.agent == "codex" && has("codex") => {
                Channel::Command("codex", codex_queue(id, false), l.codex_home.clone())
            }
            (Tier::Push, _, Some(id)) if l.reg.agent == "reason" && has("reason") => {
                Channel::Command("reason", vec!["session".into(), "send".into(), id.clone(), "--message".into()], None)
            }
            (Tier::Push, _, id) if l.reg.agent == agent::CLAUDE_CODE && !l.push_failed => {
                match claude::socket_for(id.as_deref(), l.reg.pid) {
                    Some(sock) => Channel::ClaudeDirect(sock),
                    None => Channel::Pull,
                }
            }
            _ if l.last_hook.is_some() => Channel::Hook,
            _ => Channel::Pull,
        };
        let ids: Vec<String> = msgs.iter().map(|m| m.id.clone()).collect();
        let cli = matches!(channel, Channel::ClaudeDirect(_));
        let text = render::for_agent(&msgs, Some(&l.reg.agent), cli);
        let claude_session = l.reg.agent_session_id.clone();
        let hook_note = if matches!(l.reg.agent.as_str(), "opencode" | "pi") {
            "queued: delivered within seconds once the session is idle"
        } else if l.reg.agent == "cli" {
            "queued: it gets it the next time it listens"
        } else {
            "queued: it sees it at its next tool call or when its turn ends"
        };
        match channel {
            Channel::ClaudeSocket(conn) => {
                let Some(tx) = g.conns.get(&conn) else {
                    return ("queued".into(), "queued: this agent only sees it when it checks its inbox".into());
                };
                let ev = Event::Deliver { key: key.to_string(), ids: ids.clone(), text };
                let _ = tx.send(serde_json::to_string(&ev).expect("event serializes"));
                for id in ids {
                    g.in_flight.insert(id, Instant::now());
                }
                ("pushed".into(), "accepted by the delivery adapter; waiting for its handoff acknowledgment".into())
            }
            Channel::Command(bin, args, codex_home) => {
                // One command line carries only so much: a long batch goes in several commands, in order.
                let batches = handoffs(&msgs, bin, HANDOFF_MAX);
                if batches.is_empty() {
                    return ("queued".into(), TOO_LONG_NOTE.into());
                }
                for id in batches.iter().flat_map(|(ids, _)| ids) {
                    g.in_flight.insert(id.clone(), Instant::now());
                }
                self.send_with(bin, args, codex_home, key.to_string(), batches, false);
                (
                    "pushed".into(),
                    format!(
                        "queued into the {} session: it runs after the current turn, or now if idle",
                        agent::label(bin)
                    ),
                )
            }
            Channel::ClaudeDirect(sock) => {
                for id in &ids {
                    g.in_flight.insert(id.clone(), Instant::now());
                }
                self.post_direct(key.to_string(), sock, ids, text);
                let note = claude::held_note(claude_session.as_deref())
                    .unwrap_or("delivered into the session: it reads it between tool calls, or wakes up if idle");
                ("pushed".into(), note.into())
            }
            Channel::Hook => {
                if codex_turn {
                    self.watch_codex_turn(g, key);
                }
                ("queued".into(), hook_note.into())
            }
            Channel::Pull => ("queued".into(), "queued: this agent only sees it when it checks its inbox".into()),
        }
    }

    /// Mail for a session here that is offline waits for it, except wake mail for a Codex thread seen within the last
    /// day: that goes to `codex queue --resume`, which queues it and loads that same thread again (by its id: never
    /// another chat), and the thread starts a turn with it. Offline is not over: Codex unloads an idle thread (its
    /// SessionEnd fires and its MCP server exits) though the conversation is there to come back to. A thread the
    /// person archived is not brought back: its mail is queued without `--resume`, for when they open it. In
    /// flight meanwhile, so the hooks of that turn don't show it again; if `codex queue` fails, they show it instead,
    /// and that thread's mail waits for them until its next SessionStart or a `codex queue` that works. Never for a
    /// thread in a folder that is off.
    fn deliver_offline(
        self: &Arc<Self>,
        g: &mut Inner,
        r: Option<&Remembered>,
        msgs: Vec<Message>,
        wake: bool,
    ) -> (String, String) {
        let now = util::now_ms();
        let resumable = r
            .filter(|r| !g.codex_failed.contains(&r.key))
            .filter(|r| !self.cfg.off_in(&r.cwd) && !g.off.contains_key(&r.key))
            .and_then(|r| Some((r, g.resumable_codex(r, wake, now)?)));
        let Some((r, (thread, codex_home))) = resumable.filter(|_| self.agent_bin("codex").is_some()) else {
            return ("queued".into(), offline_note(r, now));
        };
        // Wake mail still unread here for it goes along, oldest first: kept while Codex could not have loaded it, from
        // before a daemon restart too (the retry schedule isn't kept across one, the mail is).
        let msgs = {
            let mut kept: Vec<Message> =
                g.pending(&self.addr(&r.name)).unwrap_or_default().into_iter().filter(|m| m.wake).collect();
            let new: Vec<Message> = msgs.into_iter().filter(|m| !kept.iter().any(|k| k.id == m.id)).collect();
            kept.extend(new);
            kept
        };
        // One command line carries only so much: a long batch goes in several commands, in order.
        let batches = handoffs(&msgs, &r.agent, HANDOFF_MAX);
        if batches.is_empty() {
            return ("queued".into(), offline_note(Some(r), now));
        }
        for id in batches.iter().flat_map(|(ids, _)| ids) {
            g.in_flight.insert(id.clone(), Instant::now());
        }
        let (retrying, unresumed) = (g.codex_retry.contains_key(&r.key), g.codex_unresumed.contains_key(&r.key));
        *g.codex_handing.entry(r.key.clone()).or_default() += 1;
        self.send_with("codex", codex_queue(&thread, true), codex_home, r.key.clone(), batches, true);
        let seen = util::ago(r.last_seen, now);
        let then = if retrying {
            "whether the person archived it could not be told in time last time, so the mail is kept here and tried \
             again (or the thread's hooks show it if the person opens it first)"
                .to_string()
        } else if unresumed {
            "Codex took earlier mail but could not load it again, so it is asked to load that same thread again until \
             it can (or the mail waits in the thread for the person to open it)"
                .to_string()
        } else {
            // An archived thread's mail stays unread here, so it goes with the thread when that is forgotten, as any
            // offline session's does ([`offline_note`]). The "Not delivered" notice then goes to each sender that
            // notice reaches, not to one known only by its process (`Remembered::kept`), so the note promises none.
            let dropped = drop_note(r, now).map(|d| format!(": {d}")).unwrap_or_default();
            format!(
                "Codex is asked to load that same thread again, which starts a turn with it; with no app-server to \
                 load it (Codex Desktop), it starts when they open it. If the person archived it, it waits here until \
                 they unarchive it{dropped}"
            )
        };
        ("pushed".into(), format!("for the Codex thread, which is offline (last seen {seen} ago): {then}"))
    }

    /// Codex runs no Stop hook when a turn is interrupted or fails: until the turn `key` is in ends, checks its
    /// rollout, and once it has ended hands the wake mail no hook took to `codex queue`. One watch per session.
    /// The watch is not kept across a daemon restart: if the daemon restarts while mail waits for a running turn, and
    /// that turn then ends without Stop before any of its hooks runs, the mail waits until the next prompt.
    fn watch_codex_turn(self: &Arc<Self>, g: &mut Inner, key: &str) {
        if !g.codex_watch.insert(key.to_string()) {
            return;
        }
        let (this, key) = (self.clone(), key.to_string());
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(CODEX_TURN_POLL).await;
                let mut g = this.inner.lock().unwrap();
                let Some(l) = g.live.get(&key) else {
                    g.codex_watch.remove(&key);
                    return;
                };
                let (address, transcript) = (this.addr(&l.name), l.transcript.clone());
                if !g.store.unread_wakes(&address).unwrap_or_default() {
                    g.codex_watch.remove(&key);
                    return;
                }
                if transcript.as_deref().and_then(codex::turn_running) == Some(true) {
                    continue;
                }
                // What a hook showed and hasn't confirmed yet is left to it until its confirmation is overdue.
                let waiting: Vec<Message> =
                    g.pending(&address).unwrap_or_default().into_iter().filter(|m| m.wake).collect();
                if waiting.is_empty() {
                    continue;
                }
                g.codex_watch.remove(&key);
                this.deliver(&mut g, &key, waiting, true);
                return;
            }
        });
    }

    /// A session's MCP server had no inbox to push `ids` into: they are unread again, for the session to read when it
    /// checks, and nothing is pushed through it until it registers knowing one (or Claude Code lists one to post into).
    pub(super) fn push_failed(&self, key: &str, ids: &[String]) {
        for id in ids {
            self.usage.stage(id, "push_failed");
        }
        let mut g = self.inner.lock().unwrap();
        let _ = g.store.queue_again(ids);
        for id in ids {
            g.in_flight.remove(id);
        }
        if let Some(l) = g.live.get_mut(key) {
            l.mcp_push = false;
            l.reg.tier = l.reg.tier.max(Tier::Pull);
            if l.reg.agent == "antigravity" {
                let wait = l.retry.map_or(Duration::from_secs(10), |(_, wait)| (wait * 2).min(Duration::from_secs(60)));
                l.retry = Some((Instant::now() + wait, wait));
                if l.last_hook.is_some() {
                    l.reg.tier = Tier::Turn;
                }
            }
        }
        log(&format!("pushing to {}: its MCP server knows no inbox; left unread", self.logged(&g, key)));
        drop(g);
        self.arrived.notify_waiters();
    }

    /// Posts into a Claude Code session's messaging socket; read once it took it.
    fn post_direct(self: &Arc<Self>, key: String, sock: agent::ClaudeSocket, ids: Vec<String>, text: String) {
        let this = self.clone();
        tokio::spawn(async move {
            let res = tokio::task::spawn_blocking(move || agent::post_to_claude(&sock, &text)).await;
            let mut g = this.inner.lock().unwrap();
            for id in &ids {
                g.in_flight.remove(id);
            }
            if !matches!(res, Ok(Ok(()))) {
                this.arrived.notify_waiters();
            }
            match res {
                Ok(Ok(())) => {
                    let changed = g.store.mark_read(&ids, util::now_ms()).unwrap_or_default();
                    let _ = g.store.handoff(&changed, util::now_ms());
                    for id in &changed {
                        this.usage.stage(id, "delivered");
                    }
                }
                Ok(Err(e)) => log(&format!("delivering to Claude session {}: {e}", this.logged(&g, &key))),
                Err(e) => log(&format!("delivering to Claude session {}: {e}", this.logged(&g, &key))),
            }
        });
    }

    /// Ends `key`'s `check_inbox` wait (its client gave up on it), then pushes what arrived meanwhile the usual way:
    /// while it was waiting, pushes were skipped.
    pub(super) async fn stop_waiting(self: &Arc<Self>, key: &str) {
        if let Some(l) = self.inner.lock().unwrap().live.get_mut(key) {
            l.stop_gen += 1;
        }
        self.arrived.notify_waiters();
        for _ in 0..40 {
            if !self.inner.lock().unwrap().polling.contains_key(key) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        let mut g = self.inner.lock().unwrap();
        let Some(address) = g.live.get(key).map(|l| self.addr(&l.name)) else { return };
        let waiting: Vec<Message> = g.pending(&address).unwrap_or_default().into_iter().filter(|m| m.wake).collect();
        if !waiting.is_empty() {
            self.deliver(&mut g, key, waiting, true);
        }
    }

    /// Hands `batches` one after another to the agent's own CLI (`args` end with its message flag), against `codex_home`
    /// if set. When one fails, the rest are given up with it: see `handed`. With `offline`, wake mail for a thread
    /// that isn't loaded: what to ask of Codex is decided once for the thread, before the first command (see the
    /// comments below), and `--resume` goes only with the last command, so Codex loads the thread once, with all of it.
    #[allow(clippy::too_many_arguments)]
    fn send_with(
        self: &Arc<Self>,
        bin: &'static str,
        args: Vec<String>,
        codex_home: Option<String>,
        key: String,
        batches: Vec<Handoff>,
        offline: bool,
    ) {
        let this = self.clone();
        tokio::spawn(async move {
            let run = |args: Vec<String>, text: String| {
                let (this, codex_home) = (&this, &codex_home);
                async move {
                    let program =
                        this.agent_bin(bin).map(|b| agent::command_at(&b)).ok_or_else(|| format!("{bin} not found"))?;
                    let out = handoff_command(program, &args, &text, codex_home.as_deref()).output();
                    match tokio::time::timeout(Duration::from_secs(30), out).await {
                        Ok(Ok(o)) if o.status.success() => Ok(String::from_utf8_lossy(&o.stderr).trim().to_string()),
                        Ok(Ok(o)) => Err(String::from_utf8_lossy(&o.stderr).trim().to_string()),
                        Ok(Err(e)) => Err(e.to_string()),
                        Err(_) => Err("timed out".into()),
                    }
                }
            };
            let mut args = args;
            // A `codex queue` older than `--resume` (and its shared app-server) takes the mail as before, without it.
            if args.iter().any(|a| a == RESUME) && !this.codex_queue_resumes().await {
                args.retain(|a| a != RESUME);
            }
            if args.iter().any(|a| a == RESUME) {
                let home = codex_home.as_deref();
                // One offline whose home has no app-server on its control socket (Codex Desktop runs its own over
                // stdio, so there this is the usual case): Codex holds the mail and starts a turn with it when the
                // person opens the thread, as before `--resume`. One offline not known in time to be unarchived isn't
                // handed to Codex yet: it is kept here and tried again.
                let keep = match archived_target(&args, home, ARCHIVE_LOOKUP).await {
                    Some(false) if offline && this.codex_app_server_up(home).await => None,
                    // Codex refuses to queue into an archived thread ("session ... is archived"), and the person chose
                    // to put it away: nothing is run, and the mail waits here, unread, for the thread's hooks once they
                    // unarchive and use it. Not a failure: no warning, no retry, and later mail isn't held back.
                    Some(true) if offline => {
                        let ids: Vec<String> = batches.into_iter().flat_map(|(ids, _)| ids).collect();
                        let mut g = this.inner.lock().unwrap();
                        for id in &ids {
                            g.in_flight.remove(id);
                        }
                        g.codex_retry.remove(&key);
                        g.handed_off(&key);
                        drop(g);
                        this.arrived.notify_waiters();
                        return;
                    }
                    Some(_) => {
                        args.retain(|a| a != RESUME);
                        None
                    }
                    None if offline => Some("whether the person archived it was not known in time"),
                    // A live session's thread (never sent here with `--resume`): loaded, so only queued into.
                    None => {
                        args.retain(|a| a != RESUME);
                        None
                    }
                };
                if let Some(why) = keep {
                    let ids: Vec<String> = batches.into_iter().flat_map(|(ids, _)| ids).collect();
                    this.keep_for_codex(&key, &ids, why);
                    if offline {
                        this.inner.lock().unwrap().handed_off(&key);
                    }
                    return;
                }
            }
            // `--resume` only with the last command: Codex loads the thread once, with all of the mail queued.
            let plain: Vec<String> = args.iter().filter(|a| *a != RESUME).cloned().collect();
            let last = batches.len().saturating_sub(1);
            let mut rest = batches.into_iter().enumerate();
            while let Some((i, (ids, text))) = rest.next() {
                let args = if i == last { args.clone() } else { plain.clone() };
                let mut res = run(args.clone(), text.clone()).await;
                if let Err(why) = &res
                    && refused_resume(&args, why)
                {
                    res = run(plain.clone(), text).await;
                }
                if res.is_err() {
                    // Once, with all that is left: `handed` backs off a Reason session each time it is told of a failure.
                    let left: Vec<String> = ids.into_iter().chain(rest.flat_map(|(_, (ids, _))| ids)).collect();
                    this.handed(bin, &key, &left, res.map(drop), None);
                    break;
                }
                // Queued, but not loaded again: the mail is Codex's, not to be queued twice; it says so from now on.
                // Only for an offline handoff: a live session's thread is loaded, whatever `codex queue` warns.
                let unresumed = match &res {
                    Ok(warn) if offline && warn.contains(NOT_RESUMED) => Some(warn.clone()),
                    _ => None,
                };
                this.handed(bin, &key, &ids, res.map(drop), unresumed);
            }
            // Only now: had the thread reached Codex, `handed` has recorded that it still has to be loaded.
            if offline {
                this.inner.lock().unwrap().handed_off(&key);
            }
        });
    }

    /// Whether this machine's `codex queue` has `--resume` (its help names it), remembered for the binary as it is now.
    /// Not known (no help in time): it is tried, and a `codex queue` that refuses the flag is run again without it.
    async fn codex_queue_resumes(&self) -> bool {
        let Some(bin) = self.agent_bin("codex") else { return true };
        let stamp = std::fs::metadata(&bin).and_then(|m| m.modified()).ok();
        if let Some((at, when, has)) = self.codex_resume_flag.lock().unwrap().as_ref()
            && *at == bin
            && *when == stamp
        {
            return *has;
        }
        let mut command = crate::util::no_window(tokio::process::Command::from(agent::command_at(&bin)));
        command.args(["queue", "--help"]).stdin(std::process::Stdio::null()).kill_on_drop(true);
        let has = match tokio::time::timeout(Duration::from_secs(10), command.output()).await {
            Ok(Ok(o)) => String::from_utf8_lossy(&o.stdout).contains(RESUME),
            _ => return true,
        };
        *self.codex_resume_flag.lock().unwrap() = Some((bin, stamp, has));
        has
    }

    /// Offline Codex threads with wake mail still unread here, after a daemon restart: offered to Codex again, as
    /// mail kept while Codex could not have loaded them is (the schedule isn't kept across a restart, the mail is).
    pub(super) fn retry_kept_codex_mail(self: &Arc<Self>) {
        let mut g = self.inner.lock().unwrap();
        // Threads Codex took mail for but had not loaded when the daemon stopped: asked to load them again.
        let unresumed = g.store.prefixed(UNRESUMED).unwrap_or_default();
        for (key, _) in unresumed {
            let key = &key[UNRESUMED.len()..];
            if g.live.contains_key(key) {
                g.resumed(key);
                continue;
            }
            g.unresumed(key);
            log(&format!(
                "codex took mail for {} before the daemon restarted but had not loaded the thread; asking it to \
                 load the thread again",
                self.logged(&g, key)
            ));
            self.schedule_resume(&mut g, key);
        }
        let now = util::now_ms();
        let keys: Vec<String> = g
            .store
            .sessions()
            .unwrap_or_default()
            .into_iter()
            .filter(|r| !g.live.contains_key(&r.key) && g.resumable_codex(r, true, now).is_some())
            .filter(|r| g.store.unread_wakes(&self.addr(&r.name)).unwrap_or_default())
            .map(|r| r.key)
            .collect();
        drop(g);
        for key in keys {
            self.keep_for_codex(&key, &[], "has wake mail from before the daemon restarted");
        }
    }

    /// Whether a Codex app-server that can load a thread answers for the Codex home `home` (in a test, its fake).
    async fn codex_app_server_up(&self, home: Option<&str>) -> bool {
        #[cfg(test)]
        if let Some(up) = *self.fake_codex_app_server.lock().unwrap() {
            return up;
        }
        codex::app_server_up(home.map(std::path::Path::new)).await
    }

    /// Codex could not have loaded offline thread `key` (`why`): its wake mail `ids` stay unread here, for its hooks
    /// if the person opens it first, and are offered to Codex again after a backoff (doubling from
    /// [`CODEX_RETRY_FIRST`] to [`CODEX_RETRY_MAX`]), never queued in Codex twice.
    fn keep_for_codex(self: &Arc<Self>, key: &str, ids: &[String], why: &str) {
        let mut g = self.inner.lock().unwrap();
        for id in ids {
            g.in_flight.remove(id);
        }
        let retry = g.codex_retry.entry(key.to_string()).or_default();
        let first = retry.wait.is_zero();
        retry.wait = if first { CODEX_RETRY_FIRST } else { (retry.wait * 2).min(CODEX_RETRY_MAX) };
        let (wait, schedule) = (retry.wait, !retry.scheduled);
        retry.scheduled = true;
        if first {
            log(&format!(
                "codex thread {} is offline and {why}: its wake mail is kept here and tried again",
                self.logged(&g, key)
            ));
        }
        drop(g);
        self.arrived.notify_waiters();
        if schedule {
            let (this, key) = (self.clone(), key.to_string());
            tokio::spawn(async move {
                tokio::time::sleep(wait).await;
                this.retry_codex(&key);
            });
        }
    }

    /// Offers offline Codex thread `key`'s kept wake mail to Codex again; stops once there is none, the thread is
    /// back, or it is no longer one to wake.
    fn retry_codex(self: &Arc<Self>, key: &str) {
        let mut g = self.inner.lock().unwrap();
        let Some(retry) = g.codex_retry.get_mut(key) else { return };
        retry.scheduled = false;
        let r = if g.live.contains_key(key) { None } else { g.store.session_by_key(key).ok().flatten() };
        let waiting: Vec<Message> = r
            .as_ref()
            .map(|r| g.pending(&self.addr(&r.name)).unwrap_or_default().into_iter().filter(|m| m.wake).collect())
            .unwrap_or_default();
        if waiting.is_empty() {
            g.codex_retry.remove(key);
            return;
        }
        if self.deliver_offline(&mut g, r.as_ref(), waiting, true).0 != "pushed" {
            g.codex_retry.remove(key);
        }
    }

    /// Codex took offline thread `key`'s mail but could not load the thread (`codex_unresumed`): after a backoff
    /// (doubling from [`CODEX_RETRY_FIRST`] to [`CODEX_RETRY_MAX`]) asks it to load that same thread again, without
    /// queueing anything, until it does, the thread is back or archived, or it is no longer one to wake.
    fn schedule_resume(self: &Arc<Self>, g: &mut Inner, key: &str) {
        let Some(retry) = g.codex_unresumed.get_mut(key) else { return };
        retry.wait = if retry.wait.is_zero() { CODEX_RETRY_FIRST } else { (retry.wait * 2).min(CODEX_RETRY_MAX) };
        if std::mem::replace(&mut retry.scheduled, true) {
            return;
        }
        let (this, key, wait) = (self.clone(), key.to_string(), retry.wait);
        tokio::spawn(async move {
            tokio::time::sleep(wait).await;
            this.resume_codex(&key).await;
        });
    }

    /// One try of [`Self::schedule_resume`].
    async fn resume_codex(self: &Arc<Self>, key: &str) {
        let target = {
            let mut g = self.inner.lock().unwrap();
            let Some(retry) = g.codex_unresumed.get_mut(key) else { return };
            retry.scheduled = false;
            // Back (its hooks run, so it is loaded), or no longer one to wake: nothing to load.
            let r = if g.live.contains_key(key) { None } else { g.store.session_by_key(key).ok().flatten() };
            let target = r
                .as_ref()
                .filter(|r| !self.cfg.off_in(&r.cwd) && !g.off.contains_key(&r.key))
                .and_then(|r| g.codex_thread(r));
            if target.is_none() {
                g.resumed(key);
            }
            target
        };
        let Some((thread, home)) = target else { return };
        let res = match archived_target(&codex_queue(&thread, false), home.as_deref(), ARCHIVE_LOOKUP).await {
            Some(true) => None,
            None => Some(Err("whether the person archived it was not known in time".to_string())),
            // No app-server on its home's control socket (Codex Desktop has none): nothing can load it, and asking
            // again would never end; the mail waits in the thread for the person to open it.
            Some(false) if !self.codex_app_server_up(home.as_deref()).await => None,
            Some(false) => Some(self.codex_resume(&thread, home.as_deref()).await),
        };
        let mut g = self.inner.lock().unwrap();
        if !g.codex_unresumed.contains_key(key) {
            return;
        }
        match res {
            // Archived meanwhile, or nothing to load it: its mail waits in the thread for when the person opens it.
            None => g.resumed(key),
            Some(Ok(_)) => {
                g.resumed(key);
                log(&format!("codex loaded thread {} again; the mail it holds starts a turn", self.logged(&g, key)));
            }
            Some(Err(_)) => self.schedule_resume(&mut g, key),
        }
    }

    /// Asks Codex to load `thread` (of the Codex home `home`) again (in a test, its fake).
    async fn codex_resume(&self, thread: &str, home: Option<&str>) -> std::result::Result<bool, String> {
        #[cfg(test)]
        {
            let _ = (thread, home);
            let mut fake = self.fake_codex_resume.lock().unwrap();
            fake.0 += 1;
            return if fake.1 { Ok(true) } else { Err("fake app-server refused".into()) };
        }
        #[allow(unreachable_code)]
        {
            let program = self.agent_bin("codex").map(|b| agent::command_at(&b)).ok_or("codex not found")?;
            codex::resume(program, thread, home.map(std::path::Path::new)).await
        }
    }

    /// What came of handing `ids` to `bin` for `key`: read once it took them, else unread again for its hooks to show.
    fn handed(
        self: &Arc<Self>,
        bin: &str,
        key: &str,
        ids: &[String],
        res: std::result::Result<(), String>,
        unresumed: Option<String>,
    ) {
        let mut g = self.inner.lock().unwrap();
        for id in ids {
            g.in_flight.remove(id);
        }
        if let Some(why) = unresumed {
            if g.unresumed(key) {
                log(&format!(
                    "codex queued mail for {} but could not load the thread again ({why}); asking it to load the \
                     thread again until it can",
                    self.logged(&g, key)
                ));
            }
            self.schedule_resume(&mut g, key);
        } else if res.is_ok() && g.codex_unresumed.contains_key(key) {
            g.resumed(key);
        }
        if bin == "codex" && res.is_ok() {
            g.codex_failed.remove(key);
            g.codex_retry.remove(key);
        } else if bin == "codex" {
            g.codex_failed.insert(key.to_string());
        }
        if res.is_err() {
            self.arrived.notify_waiters();
        }
        match res {
            Ok(()) => {
                let changed = g.store.mark_read(ids, util::now_ms()).unwrap_or_default();
                // A local native queue is an agent input handoff; the cloud command only acknowledges its server.
                if bin != "reason" {
                    let _ = g.store.handoff(&changed, util::now_ms());
                    for id in &changed {
                        self.usage.stage(id, "delivered");
                    }
                }
                if let Some(l) = g.live.get_mut(key) {
                    l.retry = None;
                }
            }
            // Reason has no hooks to fall back on: its sync pushes again, backing off (15 s doubling to 30 min).
            Err(why) if bin == "reason" => {
                let who = self.logged(&g, key);
                if let Some(l) = g.live.get_mut(key) {
                    if l.retry.is_none() {
                        log(&format!("{bin} delivery to {who} failed ({why}); retrying with backoff"));
                    }
                    let wait = l.retry.map_or(Duration::from_secs(15), |(_, w)| (w * 2).min(Duration::from_secs(1800)));
                    l.retry = Some((Instant::now() + wait, wait));
                }
            }
            Err(why) => {
                log(&format!("{bin} delivery to {} failed ({why}); falling back to hooks", self.logged(&g, key)));
                // Hooks (or check_inbox) show it instead; tell senders the truth from now on.
                if let Some(l) = g.live.get_mut(key) {
                    l.push_failed = true;
                    l.reg.tier = Tier::Turn;
                }
            }
        }
    }

    #[cfg(test)]
    pub fn receive(self: &Arc<Self>, peer: EndpointId, msg: Message) -> Result<(String, String)> {
        self.receive_readdressed(peer, msg).map(|(state, note, _)| (state, note))
    }

    /// A message from a teammate's machine. Returns the state and a note for the sender. A `retry` state
    /// means "not now": the sender keeps it in its outbox. With the address it went to, when that is not the one it
    /// was sent to: the name the session it was sent to (at the default name it went by before its title named it)
    /// goes by now, which its replies come from.
    pub fn receive_readdressed(
        self: &Arc<Self>,
        peer: EndpointId,
        msg: Message,
    ) -> Result<(String, String, Option<String>)> {
        let mut to = None;
        let (state, note) = match self.receive_to(peer, msg, &mut to) {
            // Its own store or disk failed (full, locked, gone): the sender keeps the message for another try.
            Err(e) if e.is::<Unavailable>() => {
                log(&format!("couldn't take a message from {}: {e:#}", peer.fmt_short()));
                ("retry".into(), format!("queued: {} can't store it right now; retrying later", self.machine))
            }
            taken => taken?,
        };
        Ok((state, note, to))
    }

    fn receive_to(
        self: &Arc<Self>,
        peer: EndpointId,
        msg: Message,
        to: &mut Option<String>,
    ) -> Result<(String, String)> {
        let (sender, machine) = self
            .team_state()
            .and_then(|t| t.member(&peer).map(|m| (m.person.clone(), m.machine.clone())))
            .ok_or_else(|| anyhow!("not a team member"))?;
        let mut msg = clean(msg)?;
        // Messages go between agent sessions (or, with notify, to a person's screen); an older Reason Network may still send
        // to or from a person.
        if !msg.from.contains('/') || (!msg.to.contains('/') && !msg.notify) {
            bail!(UPGRADE);
        }
        // A machine speaks only for its own agents.
        if !msg.from.starts_with(&format!("{sender}/")) {
            bail!("{} cannot send as {}", sender, msg.from);
        }
        if let Some(a) = &msg.approval
            && !self.team_state().is_some_and(|t| approval_holds(a, t.name(), &peer, &sender, &msg.to))
        {
            msg.approval = None;
            msg.body.push_str("\n\n(It came with an approval that didn't verify.)");
        }
        let policy = self.cfg.policy_for(&sender);
        if policy == Policy::Refuse {
            return Ok(("refused".into(), format!("{} doesn't accept messages from {sender}", self.person)));
        }
        if !self.allow(&peer) {
            return Ok((
                "retry".into(),
                format!("queued: {} is receiving a lot right now; retrying shortly", self.machine),
            ));
        }
        let Some((person, name)) = msg.to.split_once('/') else {
            // Only your own machines pop up for you without a session.
            if msg.to != self.person || sender != self.person {
                bail!("a pop-up without a session is only for your own user");
            }
            let (sent, note) = self.notify(&msg);
            return Ok((if sent { "notified" } else { "not notified" }.into(), note));
        };
        if person != self.person {
            bail!("{} is not on this machine", msg.to);
        }
        let name = name.to_string();
        let asked = msg.to.clone();

        let res = {
            let mut g = self.inner.lock().unwrap();
            self.prune(&mut g);
            // Sent again (word that it was taken got lost on the way): where it went then, not where its name leads now.
            if let Some(had) = g.store.message(&msg.id).context(Unavailable)? {
                if render::without_machine(&had.from) == msg.from && had.to != asked {
                    *to = Some(had.to);
                }
                return Ok(("queued".into(), "already delivered".into()));
            }
            let key = g.live_called(&name);
            // To the default name a live session went by before its title named it: that session's, at its name now.
            let name = match key.as_ref().map(|k| &g.live[k]) {
                Some(l) if l.name != name => {
                    msg.to = self.addr(&l.name);
                    l.name.clone()
                }
                _ => name,
            };
            let remembered = if key.is_none() { g.store.session_by_name(&name).context(Unavailable)? } else { None };
            // To the default name an offline session went by before its title named it: at its name now.
            let name = match remembered.as_ref() {
                Some(r) if r.name != name => {
                    msg.to = self.addr(&r.name);
                    r.name.clone()
                }
                _ => name,
            };
            let name = name.as_str();
            // Where it went, said only once it is taken: not for a refusal or a "retry".
            let went = (msg.to != asked).then(|| msg.to.clone());
            if key.is_none()
                && remembered
                    .as_ref()
                    .is_none_or(|r| self.cfg.off_in(&r.cwd) && !(self.cfg.all_folders_off && policy == Policy::Hold))
            {
                return Ok(("refused".into(), format!("no session called {} on {}", msg.to, self.machine)));
            }
            // Files take room here: past the quota, the sender's machine keeps the message and tries again later.
            let bytes = files::size(&msg.files);
            if bytes > 0 {
                let kept = g.store.files_kept().context(Unavailable)?;
                let from_sender = g.store.files_kept_from(&sender).context(Unavailable)?;
                if let Err(why) = g.quota.admit(&sender, bytes, kept, from_sender, Instant::now()) {
                    return Ok((
                        "retry".into(),
                        format!("queued: {} can't take these files now ({why}); retrying later", self.machine),
                    ));
                }
            }
            if !g.loop_ok(&msg.from, &msg.to) {
                return Ok(("refused".into(), LOOP_NOTE.into()));
            }
            // Only an older Reason Network still sends an agent's group message; a teammate's isn't taken.
            let sender = msg.from.split_once('/').map_or(msg.from.as_str(), |(p, _)| p);
            if msg.via.is_some() && !msg.from.ends_with("/terminal") && sender != self.person {
                let note = format!("refused: agents message one of {}'s sessions, not a group", self.person);
                return Ok(("refused".into(), note));
            }
            *to = went;
            // Each machine has its own terminal: replies go back to the one this came from.
            msg.from = render::shown_from(&msg.from, &machine);
            // A held message's files are saved only once the person approves it.
            let held = policy == Policy::Hold;
            // Held for a session whose name is kept, it is that session's: it goes when the session does.
            let kept = held && g.store.session_by_name(name).context(Unavailable)?.is_some_and(|r| r.kept());
            // Counted once, when it is new here; a held one once approved.
            if g.store.insert_from(&mut msg, held, Some(&peer.to_string())).context(Unavailable)? && !held {
                self.record_remote_received(&msg);
                let _ = g.store.count(util::now_ms(), Counted::Received);
            }
            let (state, note) = match key {
                _ if kept => (
                    "held".into(),
                    format!("held until {} approves it; dropped if that session is gone for a day first", self.person),
                ),
                _ if held => ("held".into(), format!("held until {} approves it", self.person)),
                Some(key) => self.deliver(&mut g, &key, vec![msg.clone()], msg.wake),
                None => self.deliver_offline(&mut g, remembered.as_ref(), vec![msg.clone()], msg.wake),
            };
            if msg.notify { (state, format!("{note}; {}", self.notify(&msg).1)) } else { (state, note) }
        };
        self.arrived.notify_waiters();
        // The sender's session can be answered right away, before its machine's next presence names it.
        if let (Some(net), Some((_, from))) = (self.net(), msg.from.split_once('/')) {
            net.note_session(&peer, from.split_once('@').map_or(from, |(n, _)| n));
        }
        Ok(res)
    }

    /// `peer` answered message `id` from our outbox with `state` and `note`, and where it went when not to the address it
    /// was sent to. Whether its sender `seen` that answer decides whether a refusal gets a notice (see
    /// `Store::outbox_done`), which passes `note` on.
    pub fn acked(&self, peer: &EndpointId, id: &str, state: &str, note: &str, to: Option<String>, seen: bool) {
        // Only once it was taken: a "retry" may go elsewhere next time, or nowhere.
        if let Some(to) = to.filter(|_| state != "refused" && state != "retry") {
            self.readdressed(peer, id, &to);
        }
        // "retry": the other side is busy; keep it in the outbox for the next flush.
        if state != "retry" {
            self.outbox_done(id, state != "refused", seen, note);
        }
    }

    /// `peer` delivered message `id` to `to`, the name the session it was sent to goes by now (see
    /// `receive_readdressed`): its receipt waits for a reply from there. Only for a session of the person it was sent
    /// to, on that person's machine.
    pub fn readdressed(&self, peer: &EndpointId, id: &str, to: &str) {
        let Some((person, machine)) =
            self.team_state().and_then(|t| t.member(peer).map(|m| (m.person.clone(), m.machine.clone())))
        else {
            return;
        };
        let theirs =
            |a: &str| render::without_machine(a).split_once('/').is_some_and(|(p, n)| p == person && !n.is_empty());
        if !theirs(to) || to.contains('@') {
            return;
        }
        let g = self.inner.lock().unwrap();
        if let Ok(Some(old)) = g.store.receipt_recipient(id)
            && theirs(&old)
        {
            let _ = g.store.readdress_receipt(id, &old, &render::shown_from(to, &machine));
        }
    }

    fn allow(&self, peer: &EndpointId) -> bool {
        let mut rate = self.rate.lock().unwrap();
        let q = rate.entry(peer.to_string()).or_default();
        while q.front().is_some_and(|t| t.elapsed() > Duration::from_secs(60)) {
            q.pop_front();
        }
        if q.len() >= RATE_LIMIT {
            return false;
        }
        q.push_back(Instant::now());
        true
    }

    /// A session's unread messages. Waits up to `wait_secs` for one. Marks
    /// them read unless `peek`, in which case the client confirms with `Delivered`.
    pub(super) async fn inbox(&self, key: String, wait_secs: u64, peek: bool) -> Result<Inbox> {
        let (agent, stop) = {
            let g = self.inner.lock().unwrap();
            let l = g.live.get(&key).ok_or_else(unregistered)?;
            (Some(l.reg.agent.clone()), l.stop_gen)
        };
        let deadline = tokio::time::Instant::now() + Duration::from_secs(wait_secs);
        let _polling = (wait_secs > 0).then(|| Polling::start(self, &key));
        loop {
            // Register interest before checking, so a message landing in between still wakes us.
            let arrived = self.arrived.notified();
            tokio::pin!(arrived);
            arrived.as_mut().enable();
            let messages = {
                let mut g = self.inner.lock().unwrap();
                // The client gave up on this wait (or the session is gone): end it with nothing.
                let Some(l) = g.live.get(&key).filter(|l| l.stop_gen == stop) else {
                    return Ok(Inbox { messages: Vec::new(), text: String::new() });
                };
                // By its current name: a rename while waiting frees the old one for another session.
                let address = self.addr(&l.name);
                let messages = g.pending(&address)?;
                if !messages.is_empty() && !peek {
                    let ids: Vec<String> = messages.iter().map(|m| m.id.clone()).collect();
                    let changed = g.store.mark_read(&ids, util::now_ms())?;
                    if g.live.get(&key).is_some_and(|l| l.through_reason == Some(false)) {
                        g.store.handoff(&changed, util::now_ms())?;
                        for id in &changed {
                            self.usage.stage(id, "delivered");
                        }
                    }
                }
                messages
            };
            if !messages.is_empty() || tokio::time::Instant::now() >= deadline {
                // A `reason network listen` session replies with the CLI.
                let text = render::for_agent(&messages, agent.as_deref(), agent.as_deref() == Some("cli"));
                return Ok(Inbox { messages, text });
            }
            let _ = tokio::time::timeout_at(deadline, arrived).await;
        }
    }

    // Both immediate receipt and an approved hold enter the eligible inbox once.
    // Keep their observation together; neither telemetry failure can hold up delivery.
    fn record_remote_received(&self, msg: &Message) {
        let dims = crate::usage::Dimensions {
            source: msg.from_agent.as_deref().map(crate::usage::family).unwrap_or_else(|| "unknown".into()),
            locality: "remote".into(),
            ..Default::default()
        };
        self.usage.start(&msg.id, dims.clone(), msg.reply_to.as_deref(), true);
        self.usage.count("received", dims, 1);
    }

    /// Names the machine each message kept from before notices came from (see [`crate::store::Store::sourceless`]), so
    /// its notice can go back there if it is dropped. A session of this person's remembered here under that name sent
    /// it from here, unless the last presence of another machine of theirs in the team names it (agent sessions there
    /// have addresses without a machine too); else it came from the sender's machine its address names (a terminal's),
    /// the sender's only machine (unless it is this person's, whose session here may be forgotten), or the only one of
    /// theirs whose last presence names the session (unless a session here has the name too). Otherwise it stays
    /// unknown, and goes without a notice if dropped: an engine from before notices kept nothing more to tell by, and a
    /// guess could hand its first line to another conversation under the name. While some is unknown, each presence
    /// looks again (`sourceless`): the team may have changed since, or that presence may be the evidence.
    pub(super) fn find_sources(&self, g: &mut Inner) -> Result<()> {
        let rows = g.store.sourceless()?;
        let me = self.key.public();
        let members: Vec<&Member> = g.team.iter().flat_map(|t| t.active()).filter(|m| m.endpoint != me).collect();
        // Each machine's last presence, read once: whether it names a session, if it has said.
        let presences: HashMap<EndpointId, Remote> = members
            .iter()
            .filter_map(|m| {
                let saved = g.store.get(&format!("presence:{}", m.endpoint)).ok().flatten()?;
                Some((m.endpoint, serde_json::from_str(&saved).ok()?))
            })
            .collect();
        let names = |m: &Member, name: &str| {
            let p = &presences.get(&m.endpoint)?.presence;
            Some(p.sessions.iter().any(|s| s.name == name) || p.kept.iter().chain(&p.known).any(|k| k == name))
        };
        let (mut found, mut unknown) = (Vec::new(), false);
        for (id, from) in rows {
            let (address, machine) = from.split_once('@').map_or((from.as_str(), None), |(a, m)| (a, Some(m)));
            let Some((person, name)) = address.split_once('/') else { continue };
            let theirs: Vec<&Member> = members
                .iter()
                .copied()
                .filter(|m| m.person == person && machine.is_none_or(|n| m.machine == n))
                .collect();
            let named: Vec<&Member> = theirs.iter().copied().filter(|m| names(m, name) == Some(true)).collect();
            let mine = person == self.person && machine.is_none();
            let here = if mine { g.store.session_by_name(name)? } else { None };
            match (&theirs[..], &named[..], here) {
                // Put down as sent by the conversation that holds the name now: which one did isn't kept from before
                // notices, so a later one under the name may be told in its place (the text is the person's own either
                // way). Mail from then still in the outbox tells nobody instead: it has no key (see `Store::tell`).
                (_, [], Some(s)) => found.push((id, String::new(), Some(s.key))),
                (_, _, Some(_)) => unknown = true,
                (_, [only], None) => found.push((id, only.endpoint.to_string(), None)),
                ([only], _, None) if !mine => found.push((id, only.endpoint.to_string(), None)),
                _ => unknown = true,
            }
        }
        g.store.set_sources(&found)?;
        g.sourceless = unknown;
        Ok(())
    }

    /// Checks for notices of mail dropped here (see [`crate::store::notice`]) every few seconds.
    pub(super) async fn notices_loop(self: Arc<Self>) {
        loop {
            tokio::time::sleep(Duration::from_secs(2)).await;
            self.deliver_notices();
        }
    }

    /// Hands notices for senders here to those that are live; the others' wait in their inbox like any mail. A
    /// teammate's goes out with the rest of the outbox. Only those still waiting: in the seconds since it was stored, a
    /// hook or the inbox may have shown one already (see [`Inner::pending`]).
    fn deliver_notices(self: &Arc<Self>) {
        let mut g = self.inner.lock().unwrap();
        let notices = g.store.take_notices();
        if notices.is_empty() {
            return;
        }
        for m in notices {
            let name = m.to.split_once('/').map_or("", |(_, n)| n);
            let Some(key) = g.live.iter().find(|(_, l)| l.name == name).map(|(k, _)| k.clone()) else { continue };
            if g.pending(&m.to).is_ok_and(|p| p.iter().any(|w| w.id == m.id)) {
                self.deliver(&mut g, &key, vec![m.clone()], m.wake);
            }
        }
        drop(g);
        self.arrived.notify_waiters();
    }

    /// Approves or drops held messages. Approved ones go to their session now.
    pub(super) fn settle(self: &Arc<Self>, ids: &[String], release: bool) -> Result<usize> {
        let mut g = self.inner.lock().unwrap();
        let (msgs, unsaved) = g.store.settle_held(ids, release)?;
        for (id, why) in &unsaved {
            log(&format!("held message {id} stays held: its files couldn't be saved ({why})"));
        }
        if release {
            for m in &msgs {
                self.record_remote_received(m);
                let name = m.to.split_once('/').map_or("", |(_, n)| n);
                if let Some(key) = g.live_called(name) {
                    self.deliver(&mut g, &key, vec![m.clone()], m.wake);
                }
            }
        }
        drop(g);
        self.arrived.notify_waiters();
        Ok(msgs.len())
    }
}

/// Marks a session as waiting in `check_inbox` for as long as it lives.
struct Polling<'a> {
    daemon: &'a Daemon,
    key: String,
}

impl<'a> Polling<'a> {
    fn start(daemon: &'a Daemon, key: &str) -> Self {
        *daemon.inner.lock().unwrap().polling.entry(key.to_string()).or_default() += 1;
        Polling { daemon, key: key.to_string() }
    }
}

impl Drop for Polling<'_> {
    fn drop(&mut self) {
        let mut g = self.daemon.inner.lock().unwrap();
        if let Some(n) = g.polling.get_mut(&self.key) {
            *n -= 1;
            if *n == 0 {
                g.polling.remove(&self.key);
            }
        }
    }
}

pub(super) fn unregistered() -> anyhow::Error {
    anyhow!(
        "this session isn't registered with Reason Network; restart the agent session, or use the reason-network tools"
    )
}

/// Keeps a field to plain characters, so nothing a peer sends can reshape what agents are shown.
fn tidy(s: &str, extra: &str, max: usize) -> Option<String> {
    let t: String = s.chars().filter(|c| c.is_ascii_alphanumeric() || extra.contains(*c)).take(max).collect();
    (!t.is_empty()).then_some(t)
}

/// Whether an approval that came from `peer` (a machine of `sender`'s) to the session `to` stands: signed by that machine
/// for this team, as its own person's answer, for that session, and of a sane size (in characters, as the sender cuts
/// it). Which request it answers is the approver's machine's word: the frame shows `about`, for the agent to check.
pub(super) fn approval_holds(a: &Signed<Approval>, team: &str, peer: &EndpointId, sender: &str, to: &str) -> bool {
    let b = &a.body;
    let size: usize = [&b.about, &b.asker, &b.question, &b.request, &b.note].iter().map(|s| s.chars().count()).sum();
    size <= 2000 && a.by == *peer && b.approver == sender && b.asker == to && a.verify(team, "approval")
}

/// A message's text within [`MAX_BODY`].
fn fits(body: &str) -> Result<()> {
    if body.len() > MAX_BODY {
        // A path means nothing on the recipient's computer.
        bail!(
            "message is {} KB; the limit is {} KB (send a small text file with `files`, or a link)",
            body.len().div_ceil(1024),
            MAX_BODY / 1024
        );
    }
    Ok(())
}

/// Validates a message from a peer and strips its metadata down to safe characters.
fn clean(m: Message) -> Result<Message> {
    let ok = |s: &str, extra: &str| {
        !s.is_empty() && s.len() <= 120 && s.chars().all(|c| c.is_ascii_alphanumeric() || extra.contains(c))
    };
    // Every engine names a message by a ULID, as written: one id, in one case.
    let canonical = Ulid::from_string(&m.id).is_ok_and(|u| u.to_string() == m.id);
    if !canonical || !ok(&m.from, "-/") || !ok(&m.to, "-/") {
        bail!("malformed message");
    }
    // Held to what its sender's machine checks (as are its files, below): past that, it is refused and nothing kept.
    fits(&m.body)?;
    Ok(Message {
        from_agent: m.from_agent.as_deref().and_then(|s| tidy(s, "-", 30)),
        from_repo: m.from_repo.as_deref().and_then(|s| tidy(s, "-_./", 100)),
        via: m.via.as_deref().and_then(|s| tidy(s, "-_./:*@", 100)),
        reply_to: m.reply_to.as_deref().and_then(|s| tidy(s, "", 40)),
        files: files::check(m.files)?,
        ..m
    })
}

/// A message as it goes to a teammate's machine. One whose engine doesn't take files (its presence doesn't say so)
/// would drop them without a word: they are written out in the text instead, if that fits, and otherwise it isn't sent.
fn for_machine(mut msg: Message, takes_files: bool) -> Result<Message, String> {
    if msg.files.is_empty() || takes_files {
        return Ok(msg);
    }
    match files::inline(&msg.body, &msg.files, &msg.to, MAX_BODY) {
        Some(body) => {
            (msg.body, msg.files) = (body, Vec::new());
            Ok(msg)
        }
        None => Err(format!("{} needs to update Reason Network to receive files", msg.to)),
    }
}

/// Runs futures concurrently and collects their outputs in order.
async fn futures_join<F>(futs: impl Iterator<Item = F>) -> Vec<F::Output>
where
    F: std::future::Future + Send + 'static,
    F::Output: Send + 'static,
{
    let handles: Vec<_> = futs.map(tokio::spawn).collect();
    let mut out = Vec::with_capacity(handles.len());
    for h in handles {
        if let Ok(v) = h.await {
            out.push(v);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::sessions::Rename;
    use crate::team::TeamState;
    use iroh::SecretKey;
    use serde::Deserialize;
    use std::collections::HashMap;

    #[tokio::test]
    async fn a_message_between_sessions_here_counts_as_sent_and_received_once() {
        let d = Arc::new(super::super::test_daemon(crate::config::Config::default()));
        let reg = |key: &str, cwd: &str| SessionReg {
            key: key.into(),
            agent: "codex".into(),
            cwd: cwd.into(),
            agent_session_id: None,
            pid: None,
            tier: Tier::Pull,
            name: None,
            claude_dir: None,
        };
        d.register(Some(1), reg("codex:1", "/work/api"), crate::git::GitInfo::default()).unwrap();
        let to = d.register(Some(2), reg("codex:2", "/work/web"), crate::git::GitInfo::default()).unwrap().address;
        let res = d.send("codex:1".into(), &to, "hi", None, true, false, None, Vec::new()).await.unwrap();
        assert_eq!(res.recipients[0].state, "queued");
        let days = d.inner.lock().unwrap().store.counts(util::now_ms()).unwrap();
        assert_eq!(days.iter().map(|d| (d.sent, d.received)).collect::<Vec<_>>(), [(1, 1)]);
    }

    const HOUR: i64 = 3_600_000;

    fn codex(key: &str) -> SessionReg {
        SessionReg {
            key: key.into(),
            agent: "codex".into(),
            cwd: "/work/api".into(),
            agent_session_id: None,
            pid: None,
            tier: Tier::Pull,
            name: None,
            claude_dir: None,
        }
    }

    /// Not Codex: mail for it while it is offline only waits (see `deliver_offline`).
    fn gemini(key: &str) -> SessionReg {
        SessionReg { agent: "gemini".into(), ..codex(key) }
    }

    fn disk_daemon() -> (Arc<Daemon>, rusqlite::Connection, std::path::PathBuf) {
        let home = std::env::temp_dir().join(format!("reason-network-send-{}", Ulid::generate()));
        std::fs::create_dir_all(&home).unwrap();
        let path = home.join("network.db");
        let store = crate::store::Store::open(&path, home.join("inbox")).unwrap();
        let d = Arc::new(Daemon::with(crate::config::Config::default(), store, SecretKey::generate()).unwrap());
        (d, rusqlite::Connection::open(path).unwrap(), home)
    }

    #[tokio::test]
    async fn a_fresh_send_refused_before_dispatch_has_a_typed_code() {
        let d = Arc::new(super::super::test_daemon(crate::config::Config::default()));
        let error = d.send("missing".into(), "alex/api", "hello", None, true, false, None, vec![]).await.unwrap_err();
        let reply = serde_json::to_value(Reply::err(7, error)).unwrap();
        assert_eq!(reply["error"], unregistered().to_string());
        assert_eq!(reply["code"], "send_not_dispatched");
        let error = d.send("missing".into(), "alex/api", "", None, true, false, None, vec![]).await.unwrap_err();
        let reply = serde_json::to_value(Reply::err(8, error)).unwrap();
        assert_eq!(reply["error"], "empty message");
        assert_eq!(reply["code"], "send_not_dispatched");
    }

    #[tokio::test]
    async fn a_fresh_key_can_report_a_recipient_refusal_but_a_pending_key_or_failed_lookup_cannot() {
        let (d, db, home) = disk_daemon();
        d.register(Some(1), codex("codex:1"), crate::git::GitInfo::default()).unwrap();
        let send = |key: &str| {
            d.send_idempotent(
                "codex:1".into(),
                "no-such-recipient",
                "hello",
                None,
                true,
                false,
                None,
                vec![],
                Some(key.into()),
            )
        };
        let fresh = Reply::err(7, send("job-1").await.unwrap_err());
        assert!(fresh.error.as_deref().unwrap().starts_with("no session called 'no-such-recipient'"));
        assert_eq!(fresh.code.as_deref(), Some("send_not_dispatched"));
        // The failed resolution left a pending key. A retry cannot assume what happened on that attempt.
        let pending = Reply::err(8, send("job-1").await.unwrap_err());
        assert_eq!(pending.error, fresh.error);
        assert_eq!(pending.code, None);
        assert_eq!(
            db.query_row("SELECT count(*) FROM send_keys WHERE receipt IS NULL", [], |r| r.get::<_, i64>(0)).unwrap(),
            1
        );
        // A different job is independently proven fresh.
        assert_eq!(Reply::err(9, send("job-2").await.unwrap_err()).code.as_deref(), Some("send_not_dispatched"));
        // Even an actual insertion is not enough if the following receipt read cannot complete.
        db.execute_batch(
            "CREATE TRIGGER corrupt_receipt AFTER INSERT ON send_keys
             BEGIN UPDATE send_keys SET receipt='invalid JSON' WHERE key=NEW.key; END;",
        )
        .unwrap();
        let failed_lookup = Reply::err(10, send("job-3").await.unwrap_err());
        assert!(failed_lookup.error.unwrap().contains("expected value"));
        assert_eq!(failed_lookup.code, None);
        for table in ["messages", "outbox", "sent_receipts"] {
            assert_eq!(db.query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r.get::<_, i64>(0)).unwrap(), 0);
        }
        drop(db);
        drop(d);
        std::fs::remove_dir_all(home).unwrap();
    }

    #[tokio::test]
    async fn a_receipt_failure_after_push_never_says_not_dispatched_and_retries_do_not_push_again() {
        // Fail either finish_send: the first saves the queued result, the second the peer result.
        for condition in ["1", "OLD.receipt IS NOT NULL"] {
            let (d, db, home) = disk_daemon();
            d.register(Some(1), codex("codex:1"), crate::git::GitInfo::default()).unwrap();
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
            d.inner.lock().unwrap().conns.insert(7, tx);
            let to = d
                .register(
                    Some(7),
                    SessionReg { agent: agent::CLAUDE_CODE.into(), tier: Tier::Push, ..codex("claude-code:2") },
                    crate::git::GitInfo::default(),
                )
                .unwrap()
                .address;
            db.execute_batch(&format!(
                "CREATE TRIGGER fail_receipt BEFORE UPDATE OF receipt ON send_keys WHEN {condition}
                 BEGIN SELECT RAISE(FAIL, 'receipt persistence failed'); END;"
            ))
            .unwrap();
            let send = || {
                d.send_idempotent("codex:1".into(), &to, "hello", None, true, false, None, vec![], Some("job-1".into()))
            };
            let reply = serde_json::to_value(Reply::err(7, send().await.unwrap_err())).unwrap();
            assert!(reply["error"].as_str().unwrap().contains("receipt persistence failed"));
            assert_eq!(reply.get("code"), None);
            // The push happened, not merely an attempted database write.
            let Event::Deliver { ids, .. } = serde_json::from_str(&rx.try_recv().unwrap()).unwrap();
            assert_eq!(ids.len(), 1);
            assert_eq!(d.inner.lock().unwrap().store.unread(&to).unwrap().len(), 1);
            db.execute_batch("DROP TRIGGER fail_receipt;").unwrap();
            let receipt = send().await.unwrap();
            assert_eq!(receipt.ids, ids);
            let cached = send().await.unwrap();
            assert_eq!(serde_json::to_value(cached).unwrap(), serde_json::to_value(receipt).unwrap());
            assert!(rx.try_recv().is_err());
            assert_eq!(d.inner.lock().unwrap().store.unread(&to).unwrap().len(), 1);
            drop(db);
            drop(d);
            std::fs::remove_dir_all(home).unwrap();
        }
    }

    #[tokio::test]
    async fn a_keyed_retry_cannot_claim_no_dispatch_when_its_receipt_or_sender_is_unavailable() {
        let (d, db, home) = disk_daemon();
        d.register(Some(1), codex("codex:1"), crate::git::GitInfo::default()).unwrap();
        let to = d.register(Some(2), codex("codex:2"), crate::git::GitInfo::default()).unwrap().address;
        let send =
            || d.send_idempotent("codex:1".into(), &to, "hello", None, true, false, None, vec![], Some("job-1".into()));
        let receipt = send().await.unwrap();
        db.execute_batch("UPDATE send_keys SET receipt='invalid JSON';").unwrap();
        let reply = Reply::err(7, send().await.unwrap_err());
        assert!(reply.error.unwrap().contains("expected value"));
        assert_eq!(reply.code, None);
        // SQLite lookup itself can fail too, with the earlier message still present.
        db.execute_batch("ALTER TABLE send_keys RENAME TO saved_send_keys;").unwrap();
        let reply = Reply::err(8, send().await.unwrap_err());
        assert!(reply.error.unwrap().contains("no such table"));
        assert_eq!(reply.code, None);
        d.inner.lock().unwrap().live.remove("codex:1");
        let reply = Reply::err(9, send().await.unwrap_err());
        assert_eq!(reply.error.as_deref(), Some(unregistered().to_string().as_str()));
        assert_eq!(reply.code, None);
        let messages = d.inner.lock().unwrap().store.unread(&to).unwrap();
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].id, receipt.ids[0]);
        drop(db);
        drop(d);
        std::fs::remove_dir_all(home).unwrap();
    }

    #[tokio::test]
    async fn an_unkeyed_send_stops_classifying_errors_before_its_first_durable_attempt() {
        for table in ["sent_receipts", "messages"] {
            let (d, db, home) = disk_daemon();
            d.register(Some(1), codex("codex:1"), crate::git::GitInfo::default()).unwrap();
            let to = d.register(Some(2), codex("codex:2"), crate::git::GitInfo::default()).unwrap().address;
            db.execute_batch(&format!(
                "CREATE TRIGGER fail_write BEFORE INSERT ON {table}
                 BEGIN SELECT RAISE(FAIL, 'durable write failed'); END;"
            ))
            .unwrap();
            let error = d.send("codex:1".into(), &to, "hello", None, true, false, None, vec![]).await.unwrap_err();
            let reply = Reply::err(7, error);
            assert!(reply.error.unwrap().contains("durable write failed"));
            assert_eq!(reply.code, None);
            assert!(d.inner.lock().unwrap().store.unread(&to).unwrap().is_empty());
            drop(db);
            drop(d);
            std::fs::remove_dir_all(home).unwrap();
        }
    }

    /// Takes a session here offline, last seen `ago` before now. Returns its name.
    fn gone(d: &Daemon, key: &str, ago: i64) -> String {
        let mut g = d.inner.lock().unwrap();
        let name = g.live.remove(key).unwrap().name;
        g.store.touch_session(&name, util::now_ms() - ago).unwrap();
        name
    }

    /// A Codex thread's hook, run with `CODEX_HOME` set to `home`.
    fn codex_hook(thread: &str, event: &str, home: Option<&str>) -> HookCall {
        HookCall {
            through_reason: Some(false),
            agent: "codex".into(),
            event: event.into(),
            session_id: thread.into(),
            cwd: Some("/work/api".into()),
            pid: None,
            mail: true,
            transcript: None,
            doing: None,
            keep: false,
            name: None,
            dirs: Vec::new(),
            codex_home: home.map(str::to_string),
        }
    }

    #[test]
    fn the_codex_queue_command_runs_against_the_home_the_sessions_hooks_named() {
        let args = |c: &tokio::process::Command| c.as_std().get_args().map(|a| a.to_owned()).collect::<Vec<_>>();
        let env = |c: &tokio::process::Command| {
            c.as_std().get_envs().find(|(k, _)| *k == "CODEX_HOME").and_then(|(_, v)| v.map(|v| v.to_owned()))
        };
        let program = || std::process::Command::new("codex");
        let theirs = handoff_command(program(), &codex_queue("t1", true), "hi", Some("/work/.codex-b"));
        assert_eq!(args(&theirs), ["queue", "--thread", "t1", "--resume", "--message", "hi"]);
        assert_eq!(env(&theirs).as_deref(), Some(std::ffi::OsStr::new("/work/.codex-b")));
        // Unset: the command gets the daemon's own environment, as before.
        let default = handoff_command(program(), &codex_queue("t1", true), "hi", None);
        assert_eq!(args(&default), args(&theirs));
        assert_eq!(default.as_std().get_envs().count(), 0);
        // An archived thread is only queued into, not loaded again.
        let archived = handoff_command(program(), &codex_queue("t1", false), "hi", None);
        assert_eq!(args(&archived), ["queue", "--thread", "t1", "--message", "hi"]);
    }

    #[test]
    fn only_a_codex_that_refuses_the_resume_flag_is_asked_again_without_it() {
        let with = codex_queue("t1", true);
        let clap =
            "error: unexpected argument '--resume' found\n\nUsage: codex queue --thread <THREAD> --message <TEXT>";
        assert!(refused_resume(&with, clap));
        // Any other failure is a failure: its hooks show the mail.
        assert!(!refused_resume(&with, "the local app-server daemon does not support thread/queue/add"));
        assert!(!refused_resume(&with, "Warning: message was queued, but could not resume thread t1: --resume"));
        // Already without it: nothing to drop.
        assert!(!refused_resume(&codex_queue("t1", false), clap));
    }

    #[test]
    fn a_handoff_is_cut_into_texts_that_each_fit_and_leaves_out_a_message_that_cant() {
        let msg = |body: usize| from_bob("alex/api", "x".repeat(body), Vec::new());
        let (a, b, huge, c, d) = (msg(400), msg(400), msg(5000), msg(400), msg(400));
        let text = |msgs: &[&Message]| {
            render::for_agent(&msgs.iter().map(|m| (*m).clone()).collect::<Vec<_>>(), Some("codex"), false)
        };
        // Room for two of them, not three.
        let max = text(&[&a, &b]).len();
        let all = [a.clone(), b.clone(), huge.clone(), c.clone(), d.clone()];
        let got = handoffs(&all, "codex", max);
        let ids = |msgs: &[&Message]| msgs.iter().map(|m| m.id.clone()).collect::<Vec<_>>();
        assert_eq!(got.iter().map(|(ids, _)| ids.clone()).collect::<Vec<_>>(), [ids(&[&a, &b]), ids(&[&c, &d])]);
        assert!(got.iter().all(|(_, t)| t.len() <= max));
        assert_eq!(got[0].1, text(&[&a, &b]));
        assert_eq!(got[1].1, text(&[&c, &d]));
        // All in one when it fits, and nothing to hand over when no message does.
        assert_eq!(handoffs(&all[..2], "codex", 1 << 20).len(), 1);
        assert!(handoffs(&[huge], "codex", max).is_empty());
    }

    #[tokio::test]
    async fn an_offline_codex_thread_seen_within_a_day_takes_wake_mail_through_codex_queue_in_its_home() {
        let d = Arc::new(super::super::test_daemon(crate::config::Config::default()));
        let home = "/work/.codex-b";
        d.hook(codex_hook("t1", "start", Some(home))).await.unwrap();
        // A thread from the default home: `codex queue` runs as before.
        d.hook(codex_hook("t2", "start", None)).await.unwrap();
        assert_eq!(d.inner.lock().unwrap().live["codex:t1"].codex_home.as_deref(), Some(home));
        let (name, default) = (gone(&d, "codex:t1", 3 * HOUR), gone(&d, "codex:t2", HOUR));
        let g = d.inner.lock().unwrap();
        let r = g.store.session_by_name(&name).unwrap().unwrap();
        let now = util::now_ms();
        assert_eq!(g.resumable_codex(&r, true, now), Some(("t1".into(), Some(home.into()))));
        let r2 = g.store.session_by_name(&default).unwrap().unwrap();
        assert_eq!(g.resumable_codex(&r2, true, now), Some(("t2".into(), None)));
        // An FYI waits for the thread's next turn: it starts none.
        assert_eq!(g.resumable_codex(&r, false, now), None);
        // Seen longer ago than a day, at the time the mail is sent: it waits.
        assert_eq!(g.resumable_codex(&r, true, r.last_seen + CODEX_RESUME_MS + 1), None);
        // Only a Codex thread its agent named.
        let by_process = Remembered { key: "proc:7".into(), ..r.clone() };
        assert_eq!(g.resumable_codex(&by_process, true, now), None);
        let other = Remembered { agent: "gemini".into(), key: "gemini:t1".into(), ..r.clone() };
        assert_eq!(g.resumable_codex(&other, true, now), None);
    }

    #[tokio::test]
    async fn mail_for_a_codex_thread_offline_for_over_a_day_waits_with_the_offline_note() {
        let d = Arc::new(super::super::test_daemon(crate::config::Config::default()));
        d.register(Some(1), gemini("gemini:1"), crate::git::GitInfo::default()).unwrap();
        d.hook(codex_hook("t1", "start", Some("/work/.codex-b"))).await.unwrap();
        let name = gone(&d, "codex:t1", 25 * HOUR);
        let res = d.send("gemini:1".into(), &name, "hi", None, true, false, None, Vec::new()).await.unwrap();
        assert_eq!(res.recipients[0].state, "queued");
        let note = &res.recipients[0].note;
        assert!(note.starts_with("queued: last seen 1d ago; unread mail may be dropped any time"), "{note}");
        let to = d.addr(&name);
        assert!(d.inner.lock().unwrap().in_flight.is_empty());
        assert_eq!(d.inner.lock().unwrap().store.unread(&to).unwrap().len(), 1);
        // Back at its next turn, its hook shows it.
        let shown = d.hook(codex_hook("t1", "start", Some("/work/.codex-b"))).await.unwrap();
        assert!(shown.text.unwrap().contains("hi"));
    }

    /// An offline Codex thread with mail handed to `codex queue` and not answered yet, as `deliver_offline` leaves it.
    async fn codex_queue_in_flight() -> (Arc<Daemon>, String, Vec<String>) {
        let d = Arc::new(super::super::test_daemon(crate::config::Config::default()));
        d.hook(codex_hook("t1", "start", None)).await.unwrap();
        // The MCP connection makes this a reachable conversation even on runners without the Codex CLI.
        d.register(Some(1), codex("codex:t1"), crate::git::GitInfo::default()).unwrap();
        let name = gone(&d, "codex:t1", HOUR);
        let to = d.addr(&name);
        let mut msg = Message {
            id: Ulid::generate().to_string(),
            from: format!("{}/web", d.person),
            from_agent: Some("claude-code".into()),
            from_repo: None,
            to: to.clone(),
            via: None,
            reply_to: None,
            body: "please look at the failing test".into(),
            wake: true,
            notify: false,
            sent_at: util::now_ms(),
            approval: None,
            files: Vec::new(),
        };
        let mut g = d.inner.lock().unwrap();
        assert!(g.store.session_by_name(&name).unwrap().unwrap().kept());
        g.store.insert(&mut msg, false).unwrap();
        g.in_flight.insert(msg.id.clone(), Instant::now());
        drop(g);
        (d, to, vec![msg.id])
    }

    #[tokio::test]
    async fn reclaim_skips_an_old_codex_handoff_and_only_a_failed_handoff_becomes_available() {
        for accepted in [true, false] {
            let (d, address, ids) = codex_queue_in_flight().await;
            d.register(Some(2), gemini("gemini:new"), crate::git::GitInfo::default()).unwrap();
            let name = address.split_once('/').unwrap().1;
            let req =
                Request::SetStatus { key: "gemini:new".into(), doing: None, name: Some(name.into()), reclaim: true };
            let new = d.handle(2, req).await.unwrap();
            assert_eq!(new["address"], address);
            assert_eq!(new["unread"], 0);
            assert!(d.inbox("gemini:new".into(), 0, false).await.unwrap().messages.is_empty());
            let mut waiting = Box::pin(d.inbox("gemini:new".into(), 10, false));
            assert!(futures_lite::future::poll_once(&mut waiting).await.is_none());
            d.handed("codex", "codex:t1", &ids, if accepted { Ok(()) } else { Err("offline".into()) }, None);
            let inbox = if accepted {
                d.inbox("gemini:new".into(), 0, false).await.unwrap()
            } else {
                tokio::time::timeout(Duration::from_secs(1), waiting).await.expect("retry wakes the inbox").unwrap()
            };
            let got: Vec<_> = inbox.messages.into_iter().map(|msg| msg.id).collect();
            assert_eq!(got, if accepted { vec![] } else { ids });
            assert!(d.inbox("gemini:new".into(), 0, false).await.unwrap().messages.is_empty());
        }
    }

    #[tokio::test]
    async fn mail_codex_queue_took_is_never_shown_again_by_the_hooks_of_the_turn_it_starts() {
        let (d, to, ids) = codex_queue_in_flight().await;
        // Resumed while `codex queue` still runs: SessionStart doesn't show it too.
        let start = d.hook(codex_hook("t1", "start", None)).await.unwrap();
        assert_eq!((start.text, start.ids), (None, Vec::<String>::new()));
        d.handed("codex", "codex:t1", &ids, Ok(()), None);
        assert!(d.inner.lock().unwrap().store.unread(&to).unwrap().is_empty());
        for event in ["prompt", "tool", "stop"] {
            assert_eq!(d.hook(codex_hook("t1", event, None)).await.unwrap().text, None, "{event}");
        }
    }

    #[tokio::test]
    async fn mail_codex_queue_failed_to_take_stays_unread_and_its_hooks_show_it_once() {
        let (d, to, ids) = codex_queue_in_flight().await;
        d.handed("codex", "codex:t1", &ids, Err("no app-server".into()), None);
        assert_eq!(d.inner.lock().unwrap().store.unread(&to).unwrap().len(), 1);
        let start = d.hook(codex_hook("t1", "start", None)).await.unwrap();
        assert!(start.text.unwrap().contains("please look at the failing test"));
        assert_eq!(start.ids, ids);
        // Shown, and waiting for the hook to confirm it: no other hook shows it meanwhile.
        assert_eq!(d.hook(codex_hook("t1", "stop", None)).await.unwrap().text, None);
    }

    #[tokio::test]
    async fn a_codex_threads_session_start_clears_its_failed_codex_queue() {
        let (d, _, ids) = codex_queue_in_flight().await;
        d.handed("codex", "codex:t1", &ids, Err("no app-server".into()), None);
        let failed = || d.inner.lock().unwrap().codex_failed.contains("codex:t1");
        assert!(failed());
        // Its other hooks leave the mark: its offline mail keeps waiting for its hooks.
        for event in ["prompt", "tool", "stop"] {
            d.hook(codex_hook("t1", event, None)).await.unwrap();
            assert!(failed(), "{event}");
        }
        // Started again: its offline wake mail gets another try at `codex queue`.
        d.hook(codex_hook("t1", "start", None)).await.unwrap();
        assert!(!failed());
    }

    /// A hook the Reason CLI's relay sends for a hosted assistant it carries (an app connected through Reason), or,
    /// with `through_reason` false, one of the same agent running here.
    fn app_hook(id: &str, event: &str, through_reason: bool) -> HookCall {
        HookCall { through_reason: Some(through_reason), agent: "grok".into(), ..codex_hook(id, event, None) }
    }

    #[tokio::test]
    async fn wake_mail_to_an_app_connected_through_reason_is_queued_while_the_relay_waits_and_reaches_that_wait() {
        let d = Arc::new(super::super::test_daemon(crate::config::Config::default()));
        d.register(Some(1), codex("codex:s"), crate::git::GitInfo::default()).unwrap();
        // The relay's session for the app, and the same agent in a session of its own: each waits in `check_inbox`.
        for (id, through_reason) in [("app", true), ("own", false)] {
            let to = d.hook(app_hook(id, "start", through_reason)).await.unwrap().address.unwrap();
            let key = format!("grok:{id}");
            let waiting = tokio::spawn({
                let (d, key) = (d.clone(), key.clone());
                async move { d.inbox(key, 5, false).await.unwrap() }
            });
            for _ in 0..500 {
                if d.inner.lock().unwrap().polling.get(&key).is_some_and(|n| *n > 0) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            let res = d.send("codex:s".into(), &to, "are you there?", None, true, false, None, Vec::new());
            let sent = res.await.unwrap().recipients.remove(0);
            if through_reason {
                // The wait is the relay's: the app hasn't seen it, and its sender is told so.
                assert_eq!((sent.state.as_str(), sent.note.as_str()), ("queued", THROUGH_REASON), "{id}");
            } else {
                assert_eq!(sent.state, "delivered", "{id}: {}", sent.note);
            }
            // Either way the wait gets it, at once: the relay hands it on to Reason's inbox for the app.
            let t0 = std::time::Instant::now();
            let got: Vec<String> = waiting.await.unwrap().messages.into_iter().map(|m| m.body).collect();
            assert_eq!(got, ["are you there?"], "{id}");
            assert!(t0.elapsed() < Duration::from_secs(2), "{id}");
            assert!(d.inner.lock().unwrap().store.unread(&to).unwrap().is_empty(), "{id}");
            // Between the relay's waits too, and after its later hooks: queued for its next `check_inbox`.
            d.hook(app_hook(id, "stop", through_reason)).await.unwrap();
            let res = d.send("codex:s".into(), &to, "and now?", None, true, false, None, Vec::new());
            let later = res.await.unwrap().recipients.remove(0);
            assert_eq!(later.state, "queued", "{id}: {}", later.note);
            assert_eq!(later.note == THROUGH_REASON, through_reason, "{id}: {}", later.note);
            assert_eq!(d.inbox(key, 0, false).await.unwrap().messages.len(), 1, "{id}");
            // FYI mail reads as it does for any session.
            let res = d.send("codex:s".into(), &to, "fyi", None, false, false, None, Vec::new());
            let fyi = res.await.unwrap().recipients.remove(0);
            assert!(fyi.state == "queued" && fyi.note.starts_with("queued as FYI"), "{id}: {}", fyi.note);
        }
    }

    /// A fake `reason` for `d` to run: it records each command's arguments in a file of its own in the folder returned.
    #[cfg(unix)]
    fn fake_reason(d: &Daemon) -> std::path::PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("reason-network-fake-reason-{}", Ulid::generate()));
        let log = dir.join("commands");
        std::fs::create_dir_all(&log).unwrap();
        let bin = dir.join("reason");
        std::fs::write(&bin, format!("#!/bin/sh\nprintf '%s' \"$*\" > '{}/'$$\n", log.display())).unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        d.fake_bins.lock().unwrap().insert("reason", bin);
        log
    }

    /// The `reason session send` commands the fake recorded in `log`, once every one started has finished.
    #[cfg(unix)]
    async fn reason_sent(d: &Daemon, log: &std::path::Path) -> Vec<String> {
        for _ in 0..1000 {
            if d.inner.lock().unwrap().in_flight.is_empty() {
                return std::fs::read_dir(log)
                    .unwrap()
                    .map(|f| std::fs::read_to_string(f.unwrap().path()).unwrap())
                    .collect();
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("reason session send never finished");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn wake_mail_to_a_reason_session_is_still_sent_into_it() {
        let d = Arc::new(super::super::test_daemon(crate::config::Config::default()));
        let log = fake_reason(&d);
        d.register(Some(1), codex("codex:s"), crate::git::GitInfo::default()).unwrap();
        // As the sync with `reason session list` registers one: without a connection, to push into.
        let reg = SessionReg {
            agent: "reason".into(),
            agent_session_id: Some("r1".into()),
            tier: Tier::Push,
            cwd: "~".into(),
            ..codex("reason:r1")
        };
        let to = d.register(None, reg, crate::git::GitInfo::default()).unwrap().address;
        // It carries the flag an app connected through Reason has, and is not one.
        {
            let mut g = d.inner.lock().unwrap();
            let l = g.live.get_mut("reason:r1").unwrap();
            assert_eq!(l.through_reason, Some(true));
            // Seen in that list just now, which keeps it.
            l.last_hook = Some(util::now_ms());
        }
        let res = d.send("codex:s".into(), &to, "review this", None, true, false, None, Vec::new());
        let sent = res.await.unwrap().recipients.remove(0);
        assert!(sent.state == "pushed" && sent.note.starts_with("queued into the Reason session"), "{}", sent.note);
        let commands = reason_sent(&d, &log).await;
        assert_eq!(commands.len(), 1, "{commands:?}");
        assert!(commands[0].starts_with("session send r1 --message "), "{commands:?}");
        assert!(commands[0].contains("review this"), "{commands:?}");
        assert!(d.inner.lock().unwrap().store.unread(&to).unwrap().is_empty());
        // Mail a failed push left behind goes out the same way, when its sync sends it again.
        let wait = Duration::from_secs(60);
        d.inner.lock().unwrap().live.get_mut("reason:r1").unwrap().retry = Some((Instant::now() + wait, wait));
        let res = d.send("codex:s".into(), &to, "left behind", None, true, false, None, Vec::new());
        let held = res.await.unwrap().recipients.remove(0);
        assert!(held.state == "queued" && held.note.starts_with("queued: Reason didn't take"), "{}", held.note);
        let state = {
            let mut g = d.inner.lock().unwrap();
            g.live.get_mut("reason:r1").unwrap().retry = None;
            let waiting = g.pending(&to).unwrap();
            assert_eq!(waiting.len(), 1);
            d.deliver(&mut g, "reason:r1", waiting, true).0
        };
        assert_eq!(state, "pushed");
        let commands = reason_sent(&d, &log).await;
        assert_eq!(commands.len(), 2, "{commands:?}");
        assert!(commands.iter().any(|c| c.contains("left behind")), "{commands:?}");
        assert!(d.inner.lock().unwrap().store.unread(&to).unwrap().is_empty());
        let _ = std::fs::remove_dir_all(log.parent().unwrap());
    }

    /// A fake `codex` for `d` to run: it records each command, as `CODEX_HOME|arguments`, in a file of its own in the
    /// folder returned, and fails if `fails`, as `codex queue` does when it can't reach an app-server.
    #[cfg(unix)]
    fn fake_codex(d: &Daemon, fails: bool) -> std::path::PathBuf {
        fake_codex_ending(d, if fails { "echo 'no app-server' >&2; exit 1" } else { "exit 0" })
    }

    /// [`fake_codex`] whose commands end with the shell `end`, after recording them.
    #[cfg(unix)]
    fn fake_codex_ending(d: &Daemon, end: &str) -> std::path::PathBuf {
        fake_codex_with_help(d, "      --resume  Load the thread again if it is not loaded", end)
    }

    /// [`fake_codex_ending`] whose `codex queue --help` prints `help` (not recorded).
    #[cfg(unix)]
    fn fake_codex_with_help(d: &Daemon, help: &str, end: &str) -> std::path::PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("reason-network-fake-codex-{}", Ulid::generate()));
        let log = dir.join("commands");
        std::fs::create_dir_all(&log).unwrap();
        let bin = dir.join("codex");
        let script = format!(
            "#!/bin/sh\n[ \"$*\" = 'queue --help' ] && {{ echo '{help}'; exit 0; }}\n\
             printf '%s|%s' \"${{CODEX_HOME:-default}}\" \"$*\" > '{}/'$$\n{end}\n",
            log.display()
        );
        std::fs::write(&bin, script).unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        d.fake_bins.lock().unwrap().insert("codex", bin);
        log
    }

    /// The `codex queue` commands for `thread` the fake recorded in `log`, each as `CODEX_HOME|message`, once every one
    /// started has finished.
    #[cfg(unix)]
    async fn codex_queued(d: &Daemon, log: &std::path::Path, thread: &str) -> Vec<String> {
        for _ in 0..1000 {
            if d.inner.lock().unwrap().in_flight.is_empty() {
                let start = format!("|queue --thread {thread} --message ");
                let commands =
                    codex_commands(log).into_iter().map(|c| c.replacen(" --resume --message ", " --message ", 1));
                return commands.filter_map(|c| c.split_once(&start).map(|(home, m)| format!("{home}|{m}"))).collect();
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("codex queue never finished");
    }

    /// Every command the fake recorded in `log`, as `CODEX_HOME|arguments`.
    #[cfg(unix)]
    fn codex_commands(log: &std::path::Path) -> Vec<String> {
        std::fs::read_dir(log).unwrap().map(|f| std::fs::read_to_string(f.unwrap().path()).unwrap()).collect()
    }

    /// Feedback (sline, 2026-11-11): a Codex Desktop thread idle for 3 h was unsubscribed by Codex's app-server, which
    /// shut it down (SessionEnd); the daemon took it offline and its mail sat unread until the person woke that same
    /// thread by hand. Its mail now asks Codex to resume that same thread; a thread the person archived stays put.
    #[cfg(unix)]
    #[tokio::test]
    async fn mail_resumes_a_codex_thread_codex_unloaded_but_never_one_the_person_archived() {
        let d = Arc::new(super::super::test_daemon(crate::config::Config::default()));
        let log = fake_codex(&d, false);
        let home = log.parent().unwrap().join("codex-home");
        std::fs::create_dir_all(home.join("sessions/2026/11/11")).unwrap();
        std::fs::create_dir_all(home.join("archived_sessions")).unwrap();
        std::fs::write(home.join("archived_sessions/rollout-2026-11-10T09-00-00-t2.jsonl"), "{}\n").unwrap();
        let home_s = home.to_str().unwrap();
        d.register(Some(1), gemini("gemini:1"), crate::git::GitInfo::default()).unwrap();
        let mut names = Vec::new();
        for (conn, thread) in [(2, "t1"), (3, "t2")] {
            let key = format!("codex:{thread}");
            d.hook(codex_hook(thread, "start", Some(home_s))).await.unwrap();
            d.register(Some(conn), codex(&key), crate::git::GitInfo::default()).unwrap();
            // Codex's app-server unloads it: SessionEnd, then its MCP server exits. Offline, not forgotten: its name
            // and route are kept.
            d.hook(codex_hook(thread, "end", Some(home_s))).await.unwrap();
            d.drop_conn(conn);
            let g = d.inner.lock().unwrap();
            assert!(!g.live.contains_key(&format!("codex:{thread}")));
            let r = g.store.session_by_key(&format!("codex:{thread}")).unwrap().unwrap();
            assert!(r.kept(), "{thread}");
            names.push(r.name);
        }
        let send = |name: String| {
            let d = d.clone();
            async move {
                let res = d.send("gemini:1".into(), &name, "the build is green", None, true, false, None, Vec::new());
                res.await.unwrap().recipients.remove(0)
            }
        };
        let unloaded = send(names[0].clone()).await;
        assert_eq!(unloaded.state, "pushed");
        assert!(
            unloaded.note.contains("Codex is asked to load that same thread again, which starts a turn with it;"),
            "{}",
            unloaded.note
        );
        let archived = send(names[1].clone()).await;
        assert_eq!(archived.state, "pushed");
        assert!(archived.note.contains("If the person archived it, it waits here"), "{}", archived.note);
        assert_eq!(codex_queued(&d, &log, "t1").await.len(), 1);
        let commands = codex_commands(&log);
        let ran = |args: &str| commands.iter().filter(|c| c.contains(&format!("|queue {args} --message "))).count();
        // The same thread, by its id: loaded again by Codex, never a new chat.
        assert_eq!((ran("--thread t1 --resume"), ran("--thread t1")), (1, 0), "{commands:?}");
        // Archived: Codex refuses to queue into it, so nothing is run; the mail waits here, unread, for its hooks.
        for _ in 0..400 {
            if d.inner.lock().unwrap().codex_handing.is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let commands = codex_commands(&log);
        assert_eq!((ran("--thread t2 --resume"), ran("--thread t2")), (0, 0), "{commands:?}");
        assert!(commands.iter().all(|c| !c.contains("--thread t2 ")), "{commands:?}");
        {
            let g = d.inner.lock().unwrap();
            assert_eq!(g.store.unread(&d.addr(&names[1])).unwrap().len(), 1);
            assert!(!g.codex_retry.contains_key("codex:t2") && !g.codex_failed.contains("codex:t2"));
        }
        assert!(commands.iter().all(|c| c.starts_with(&format!("{home_s}|"))), "{commands:?}");
        let _ = std::fs::remove_dir_all(log.parent().unwrap());
    }

    /// With #153 on main: an archived thread's mail waits here unread, so it goes with the thread once that has been
    /// offline a day, like any offline session's. The sender's note says so, with the time left, and the sender gets
    /// the "Not delivered" notice when a prune forgets the thread. Not before: a prune within the day keeps both.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_archived_codex_thread_offline_past_a_day_is_forgotten_and_its_sender_told() {
        let mut d = super::super::test_daemon(crate::config::Config::default());
        // Past the startup grace: day-old sessions are forgotten on each prune.
        d.startup_grace_ends = std::time::Instant::now();
        let d = Arc::new(d);
        let log = fake_codex(&d, false);
        let home = log.parent().unwrap().join("codex-home");
        std::fs::create_dir_all(home.join("sessions/2026/11/11")).unwrap();
        std::fs::create_dir_all(home.join("archived_sessions")).unwrap();
        std::fs::write(home.join("archived_sessions/rollout-2026-11-10T09-00-00-t2.jsonl"), "{}\n").unwrap();
        d.register(Some(1), gemini("gemini:1"), crate::git::GitInfo::default()).unwrap();
        d.hook(codex_hook("t2", "start", home.to_str())).await.unwrap();
        // Half an hour past 3 h, so the time left reads 20h however long the test takes to get to the note.
        let name = gone(&d, "codex:t2", 3 * HOUR + HOUR / 2);
        let to = d.addr(&name);
        let sent = d.send("gemini:1".into(), &name, "the build is green", None, true, false, None, Vec::new());
        let mut sent = sent.await.unwrap();
        let (id, told) = (sent.ids.remove(0), sent.recipients.remove(0));
        assert_eq!(told.state, "pushed");
        assert!(
            told.note.ends_with(
                "If the person archived it, it waits here until they unarchive it: unread mail is dropped after about \
                 20h if it stays offline"
            ),
            "{}",
            told.note
        );
        for _ in 0..400 {
            if d.inner.lock().unwrap().codex_handing.is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        // Archived: no `codex queue` ran, and the mail is unread here.
        assert!(codex_commands(&log).iter().all(|c| !c.contains("--thread t2 ")), "{:?}", codex_commands(&log));
        let kept = |d: &Daemon| {
            let g = d.inner.lock().unwrap();
            (g.store.session_by_key("codex:t2").unwrap().is_some(), g.store.unread(&to).unwrap().len())
        };
        let notices = || {
            let d = d.clone();
            async move { d.inbox("gemini:1".into(), 0, false).await.unwrap() }
        };
        // Within the day a prune keeps the thread and its mail, and the sender hears nothing.
        d.prune(&mut d.inner.lock().unwrap());
        d.deliver_notices();
        assert_eq!(kept(&d), (true, 1));
        assert!(notices().await.messages.is_empty());
        // Still offline, and archived, a day after it was last seen: the next prune forgets it with its unread mail.
        let past = util::now_ms() - crate::daemon::sessions::FORGET_MS - HOUR;
        d.inner.lock().unwrap().store.touch_session(&name, past).unwrap();
        d.prune(&mut d.inner.lock().unwrap());
        d.deliver_notices();
        assert_eq!(kept(&d), (false, 0));
        let inbox = notices().await;
        assert_eq!(inbox.messages.len(), 1, "{}", inbox.text);
        assert_eq!(inbox.messages[0].reply_to.as_ref(), Some(&id));
        let text = &inbox.text;
        assert!(text.contains(&format!("Not delivered: your message to {to}")), "{text}");
        assert!(text.contains(": \"the build is green\". "), "{text}");
        assert!(text.contains(&format!("{to} was offline for more than a day and is forgotten")), "{text}");
        assert!(codex_commands(&log).iter().all(|c| !c.contains("--thread t2 ")), "{:?}", codex_commands(&log));
        let _ = std::fs::remove_dir_all(log.parent().unwrap());
    }

    /// Codex exits 0 when it queued the message but could not load the thread again (its app-server refused, or went
    /// away), and says so on stderr. The mail is Codex's then: not queued twice. Review of #218 (P1): the daemon asks
    /// Codex to load that same thread again, only that, with backoff until it does, and senders hear the truth meanwhile.
    #[cfg(unix)]
    #[tokio::test]
    async fn mail_codex_queued_but_could_not_resume_is_resumed_later_without_queueing_it_again() {
        let d = Arc::new(super::super::test_daemon(crate::config::Config::default()));
        let log = fake_codex_ending(
            &d,
            "case \"$*\" in *--resume*) echo 'Warning: message was queued, but could not resume thread t1: no \
             app-server daemon' >&2;; esac; exit 0",
        );
        d.register(Some(1), gemini("gemini:1"), crate::git::GitInfo::default()).unwrap();
        d.hook(codex_hook("t1", "start", None)).await.unwrap();
        let name = gone(&d, "codex:t1", HOUR);
        let to = d.addr(&name);
        let send = |text: &'static str| {
            let (d, name) = (d.clone(), name.clone());
            async move {
                let res = d.send("gemini:1".into(), &name, text, None, true, false, None, Vec::new());
                res.await.unwrap().recipients.remove(0)
            }
        };
        let resumes = || d.fake_codex_resume.lock().unwrap().0;
        let first = send("first").await;
        assert!(first.note.contains("Codex is asked to load that same thread again"), "{}", first.note);
        // Taken once, by Codex's own queue: read, not queued again, not left to the hooks.
        assert_eq!(codex_queued(&d, &log, "t1").await.len(), 1);
        assert!(d.inner.lock().unwrap().store.unread(&to).unwrap().is_empty());
        assert!(!d.inner.lock().unwrap().codex_failed.contains("codex:t1"));
        assert!(d.inner.lock().unwrap().codex_unresumed.contains_key("codex:t1"));
        // The next sender hears the truth.
        let second = send("second").await;
        assert_eq!(second.state, "pushed");
        assert!(second.note.contains("could not load it again, so it is asked to load"), "{}", second.note);
        assert_eq!(codex_queued(&d, &log, "t1").await.len(), 2);
        // Codex is asked to load the thread again, and again while it can't: never by queueing the mail again.
        for _ in 0..400 {
            if resumes() >= 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(resumes() >= 2, "{}", resumes());
        assert!(d.inner.lock().unwrap().codex_unresumed.contains_key("codex:t1"));
        // Once it can, it loads it, and stops asking.
        d.fake_codex_resume.lock().unwrap().1 = true;
        for _ in 0..400 {
            if !d.inner.lock().unwrap().codex_unresumed.contains_key("codex:t1") {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(!d.inner.lock().unwrap().codex_unresumed.contains_key("codex:t1"));
        let asked = resumes();
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert_eq!(resumes(), asked);
        assert_eq!(codex_queued(&d, &log, "t1").await.len(), 2);
        // Not resumed again, then the thread starts again: nothing left to ask.
        d.fake_codex_resume.lock().unwrap().1 = false;
        send("third").await;
        assert_eq!(codex_queued(&d, &log, "t1").await.len(), 3);
        assert!(d.inner.lock().unwrap().codex_unresumed.contains_key("codex:t1"));
        d.hook(codex_hook("t1", "start", None)).await.unwrap();
        assert!(!d.inner.lock().unwrap().codex_unresumed.contains_key("codex:t1"));
        let asked = resumes();
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert_eq!(resumes(), asked);
        let _ = std::fs::remove_dir_all(log.parent().unwrap());
    }

    /// Review of #218 (at 5893463): a live session's thread is loaded, so its mail goes to `codex queue` without
    /// `--resume`, as before #218. With no shared app-server (the usual case with Codex Desktop) `codex queue --resume`
    /// prints "could not resume thread" and exits 0 for a loaded thread too, which was recorded as a thread still to be
    /// loaded: a false log line, a `codex-unresumed:` row, and a wrong note to a sender if it then went offline. Nor is
    /// that warning, whatever prints it, counted for a push to a live session.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_live_idle_codex_sessions_mail_is_queued_without_resume_and_never_counted_as_not_loaded() {
        for end in [
            // As Codex does: the warning only when it was asked to load the thread.
            "case \"$*\" in *--resume*) echo 'Warning: message was queued, but could not resume thread t1: start a \
             local daemon or specify a server with --remote' >&2;; esac; exit 0",
            // Whatever it was asked.
            "echo 'Warning: message was queued, but could not resume thread t1: no app-server daemon' >&2; exit 0",
        ] {
            let d = Arc::new(super::super::test_daemon(crate::config::Config::default()));
            let log = fake_codex_ending(&d, end);
            d.register(Some(1), gemini("gemini:1"), crate::git::GitInfo::default()).unwrap();
            // Live and idle: its hooks ran, no turn is running, and `codex` is there to queue into it.
            d.hook(codex_hook("t1", "start", None)).await.unwrap();
            let name = {
                let mut g = d.inner.lock().unwrap();
                let l = g.live.get_mut("codex:t1").unwrap();
                l.reg.tier = Tier::Push;
                l.name.clone()
            };
            let to = d.addr(&name);
            let res = d.send("gemini:1".into(), &name, "the build is green", None, true, false, None, Vec::new());
            let sent = res.await.unwrap().recipients.remove(0);
            assert!(sent.state == "pushed" && sent.note.starts_with("queued into the Codex session"), "{}", sent.note);
            assert_eq!(codex_queued(&d, &log, "t1").await.len(), 1);
            let commands = codex_commands(&log);
            assert!(commands.iter().all(|c| c.contains("|queue --thread t1 --message ")), "{commands:?}");
            let g = d.inner.lock().unwrap();
            // Taken by Codex's queue: read here, and nothing says the thread is still to be loaded.
            assert!(g.store.unread(&to).unwrap().is_empty());
            assert!(g.codex_unresumed.is_empty() && !g.resume_owed("codex:t1"), "{end}");
            assert!(g.store.get(&format!("{UNRESUMED}codex:t1")).unwrap().is_none(), "{end}");
            assert!(!g.codex_failed.contains("codex:t1") && g.live.contains_key("codex:t1"));
            drop(g);
            let _ = std::fs::remove_dir_all(log.parent().unwrap());
        }
    }

    /// Review of #218 (P1 and P2): a thread Codex took mail for but could not load is still asked to load again after
    /// the daemon restarts (the mail is read here, so only the store remembers it), and once the thread passes the
    /// 24 h cutoff for new wakes: that cutoff is checked when mail is sent, not when Codex's accepted handoff finishes.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_thread_codex_took_mail_for_is_loaded_again_after_a_restart_and_past_the_cutoff() {
        let mut d = super::super::test_daemon(crate::config::Config::default());
        // Past the startup grace: day-old sessions are forgotten on each prune.
        d.startup_grace_ends = std::time::Instant::now();
        let d = Arc::new(d);
        let log = fake_codex_ending(
            &d,
            "case \"$*\" in *--resume*) echo 'Warning: message was queued, but could not resume thread t1: no \
             app-server daemon' >&2;; esac; exit 0",
        );
        d.register(Some(1), gemini("gemini:1"), crate::git::GitInfo::default()).unwrap();
        d.hook(codex_hook("t1", "start", None)).await.unwrap();
        let name = gone(&d, "codex:t1", CODEX_RESUME_MS - 10_000);
        let to = d.addr(&name);
        let res = d.send("gemini:1".into(), &name, "held by codex", None, true, false, None, Vec::new());
        res.await.unwrap();
        assert_eq!(codex_queued(&d, &log, "t1").await.len(), 1);
        assert!(d.inner.lock().unwrap().store.unread(&to).unwrap().is_empty());
        let resumes = || d.fake_codex_resume.lock().unwrap().0;
        let pending = || d.inner.lock().unwrap().codex_unresumed.contains_key("codex:t1");
        let stored = || d.inner.lock().unwrap().store.get(&format!("{UNRESUMED}codex:t1")).unwrap().is_some();
        let asked_more = |than: usize| {
            let d = d.clone();
            async move {
                for _ in 0..400 {
                    if d.fake_codex_resume.lock().unwrap().0 > than {
                        return true;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                false
            }
        };
        assert!(pending() && stored());
        // Past the cutoff for new wakes: the accepted handoff is still finished.
        d.inner.lock().unwrap().store.touch_session(&name, util::now_ms() - CODEX_RESUME_MS - HOUR).unwrap();
        // Review of #218: pruning day-old sessions keeps the row of a thread still to be loaded again.
        {
            let mut g = d.inner.lock().unwrap();
            d.prune(&mut g);
            assert!(g.store.session_by_key("codex:t1").unwrap().is_some(), "pruned a thread still to be loaded");
        }
        let asked = resumes();
        assert!(asked_more(asked).await, "no resume once past the cutoff");
        assert!(pending());
        // The daemon restarts: nothing in memory, the mail read. The store still says the thread needs loading.
        {
            let mut g = d.inner.lock().unwrap();
            g.codex_unresumed.clear();
            g.codex_retry.clear();
            g.in_flight.clear();
        }
        d.retry_kept_codex_mail();
        assert!(pending());
        let asked = resumes();
        assert!(asked_more(asked).await, "no resume after the restart");
        // Codex can load it now: it does, once, and nothing is queued again or left to ask after another restart.
        d.fake_codex_resume.lock().unwrap().1 = true;
        for _ in 0..400 {
            if !pending() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(!pending() && !stored());
        d.retry_kept_codex_mail();
        assert!(!pending());
        assert_eq!(codex_queued(&d, &log, "t1").await.len(), 1);
        let _ = std::fs::remove_dir_all(log.parent().unwrap());
    }

    /// Review of #218 (P2s at b18380f): a thread whose wake mail is being handed to `codex queue --resume` keeps its
    /// session and name while the command runs, even once it is a day old and was never reached before: a prune that
    /// lands meanwhile, or another session wanting the name, would otherwise leave Codex's mail with no thread to load.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_thread_being_handed_mail_keeps_its_session_and_name_until_codex_answers() {
        let mut d = super::super::test_daemon(crate::config::Config::default());
        d.startup_grace_ends = std::time::Instant::now();
        let d = Arc::new(d);
        let gate = std::env::temp_dir().join(format!("reason-network-gate-{}", Ulid::generate()));
        let log = fake_codex_ending(
            &d,
            &format!(
                "case \"$*\" in *--resume*) while [ ! -f '{}' ]; do sleep 0.02; done; echo 'Warning: message was \
                 queued, but could not resume thread t1: no app-server daemon' >&2;; esac; exit 0",
                gate.display()
            ),
        );
        d.register(Some(1), gemini("gemini:1"), crate::git::GitInfo::default()).unwrap();
        d.hook(codex_hook("t1", "start", None)).await.unwrap();
        let name = gone(&d, "codex:t1", CODEX_RESUME_MS - 10_000);
        let res = d.send("gemini:1".into(), &name, "held by codex", None, true, false, None, Vec::new());
        res.await.unwrap();
        // The command runs; meanwhile the thread passes a day gone, was never reached, and the sessions are pruned.
        for _ in 0..400 {
            if std::fs::read_dir(&log).unwrap().next().is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        {
            let mut g = d.inner.lock().unwrap();
            assert!(g.resume_owed("codex:t1"));
            g.store.touch_session(&name, util::now_ms() - CODEX_RESUME_MS - HOUR).unwrap();
            let mut r = g.store.session_by_key("codex:t1").unwrap().unwrap();
            r.attached = false;
            g.store.upsert_session(&r, &d.person).unwrap();
            d.prune(&mut g);
            let r = g.store.session_by_key("codex:t1").unwrap();
            assert!(r.is_some(), "pruned a thread whose mail is being handed to Codex");
            assert!(d.holds(&g, &r.unwrap(), util::now_ms()), "another session could take its name");
        }
        std::fs::write(&gate, "").unwrap();
        assert_eq!(codex_queued(&d, &log, "t1").await.len(), 1);
        let asked = d.fake_codex_resume.lock().unwrap().0;
        for _ in 0..400 {
            if d.fake_codex_resume.lock().unwrap().0 > asked {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(d.fake_codex_resume.lock().unwrap().0 > asked, "no resume after the handoff");
        {
            let mut g = d.inner.lock().unwrap();
            assert!(g.codex_unresumed.contains_key("codex:t1") && g.codex_handing.is_empty());
            d.prune(&mut g);
            let r = g.store.session_by_key("codex:t1").unwrap().expect("pruned a thread still to be loaded");
            assert!(d.holds(&g, &r, util::now_ms()));
        }
        let _ = std::fs::remove_file(&gate);
        let _ = std::fs::remove_dir_all(log.parent().unwrap());
    }

    /// Review of #218 (no-socket handoff): with no Codex app-server on the home's control socket (Codex Desktop runs
    /// its own over stdio, so there this is the usual case), wake mail goes to `codex queue` without `--resume`, as
    /// before #218: Codex holds it and starts a turn when the person opens the thread. Read once handed over, never
    /// queued twice, never kept here, and nothing asks Codex to load the thread later.
    #[cfg(unix)]
    #[tokio::test]
    async fn with_no_codex_app_server_wake_mail_is_queued_into_the_thread_once_without_resume() {
        let d = Arc::new(super::super::test_daemon(crate::config::Config::default()));
        let log = fake_codex(&d, false);
        *d.fake_codex_app_server.lock().unwrap() = Some(false);
        d.register(Some(1), gemini("gemini:1"), crate::git::GitInfo::default()).unwrap();
        d.hook(codex_hook("t1", "start", None)).await.unwrap();
        let name = gone(&d, "codex:t1", HOUR);
        let to = d.addr(&name);
        let send = |text: &'static str| {
            let (d, name) = (d.clone(), name.clone());
            async move {
                let res = d.send("gemini:1".into(), &name, text, None, true, false, None, Vec::new());
                res.await.unwrap().recipients.remove(0)
            }
        };
        let unread = || d.inner.lock().unwrap().store.unread(&to).unwrap().len();
        let settled = || async {
            for _ in 0..400 {
                if unread() == 0 && d.inner.lock().unwrap().codex_handing.is_empty() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        let first = send("first").await;
        assert_eq!(first.state, "pushed");
        assert!(first.note.contains("it starts when they open it"), "{}", first.note);
        settled().await;
        assert_eq!(unread(), 0);
        let commands = codex_commands(&log);
        assert_eq!(commands.len(), 1, "{commands:?}");
        assert!(commands[0].contains("|queue --thread t1 --message "), "{commands:?}");
        {
            let g = d.inner.lock().unwrap();
            assert!(g.codex_retry.is_empty() && g.codex_unresumed.is_empty());
        }
        // Later mail goes the same way, alone: what Codex took is not queued again.
        send("second").await;
        settled().await;
        let queued = codex_queued(&d, &log, "t1").await;
        assert_eq!(queued.len(), 2, "{queued:?}");
        assert_eq!(queued.iter().filter(|q| q.contains("first")).count(), 1, "{queued:?}");
        assert!(codex_commands(&log).iter().all(|c| !c.contains(RESUME)));
        // A thread left still to be loaded (by an earlier `codex queue --resume`) is let go once no app-server can
        // load it: it waits in the thread, and Codex is not asked again and again.
        {
            let mut g = d.inner.lock().unwrap();
            g.unresumed("codex:t1");
            d.schedule_resume(&mut g, "codex:t1");
        }
        for _ in 0..400 {
            if !d.inner.lock().unwrap().codex_unresumed.contains_key("codex:t1") {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(!d.inner.lock().unwrap().codex_unresumed.contains_key("codex:t1"));
        assert_eq!(d.fake_codex_resume.lock().unwrap().0, 0);
        // Nothing left to try: no more `codex queue`.
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(codex_commands(&log).len(), 2);
        let _ = std::fs::remove_dir_all(log.parent().unwrap());
    }

    /// Review of #218 (P2): which mail is kept is in the store, the retry schedule only in memory. After a daemon
    /// restart, wake mail still unread here (kept by an earlier build of this change, say) goes with the next wake mail,
    /// oldest first, and is offered to Codex again by itself, with an app-server or without one.
    #[cfg(unix)]
    #[tokio::test]
    async fn wake_mail_kept_before_a_daemon_restart_still_reaches_the_codex_thread() {
        let d = Arc::new(super::super::test_daemon(crate::config::Config::default()));
        let log = fake_codex(&d, false);
        d.register(Some(1), gemini("gemini:1"), crate::git::GitInfo::default()).unwrap();
        d.hook(codex_hook("t1", "start", None)).await.unwrap();
        let name = gone(&d, "codex:t1", HOUR);
        let to = d.addr(&name);
        let send = |text: &'static str| {
            let (d, name) = (d.clone(), name.clone());
            async move {
                let res = d.send("gemini:1".into(), &name, text, None, true, false, None, Vec::new());
                res.await.unwrap().recipients.remove(0)
            }
        };
        let kept = || d.inner.lock().unwrap().codex_retry.contains_key("codex:t1");
        let keep = |text: &str| {
            let mut m = from_bob(&to, text.to_string(), Vec::new());
            m.wake = true;
            d.inner.lock().unwrap().store.insert(&mut m, false).unwrap();
        };
        let unread = || d.inner.lock().unwrap().store.unread(&to).unwrap().len();
        keep("before the restart");
        // With an app-server: the next wake mail takes the kept one along, first.
        *d.fake_codex_app_server.lock().unwrap() = Some(true);
        send("after it").await;
        let queued = codex_queued(&d, &log, "t1").await;
        assert_eq!(queued.len(), 1, "{queued:?}");
        let (a, b) = (queued[0].find("before the restart").unwrap(), queued[0].find("after it").unwrap());
        assert!(a < b, "{queued:?}");
        assert_eq!(unread(), 0);
        // Kept again, and nothing new is sent, with no app-server: the restarted daemon offers it to Codex by itself,
        // without `--resume`.
        keep("kept again");
        *d.fake_codex_app_server.lock().unwrap() = Some(false);
        d.retry_kept_codex_mail();
        for _ in 0..400 {
            if unread() == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let queued = codex_queued(&d, &log, "t1").await;
        assert_eq!(queued.len(), 2, "{queued:?}");
        // The fake logs one file per call, named by its pid: read_dir order says nothing about which came first.
        let again: Vec<&String> = queued.iter().filter(|q| q.contains("kept again")).collect();
        assert!(again.len() == 1 && !again[0].contains("after it"), "{queued:?}");
        let commands = codex_commands(&log);
        assert_eq!(commands.iter().filter(|c| c.contains("|queue --thread t1 --message ")).count(), 1, "{commands:?}");
        assert!(!kept());
        let _ = std::fs::remove_dir_all(log.parent().unwrap());
    }

    /// Review of #218 (P2): an archive lookup that doesn't finish in time is not known, not "archived": the mail
    /// isn't handed over without `--resume` (which would leave it waiting in Codex) but kept and tried again.
    #[tokio::test]
    async fn an_archive_lookup_that_takes_too_long_is_not_known() {
        let slow = within(Duration::from_millis(20), || {
            std::thread::sleep(Duration::from_millis(300));
            false
        });
        assert_eq!(slow.await, None);
        assert_eq!(within(Duration::from_secs(5), || true).await, Some(true));
        let home = std::env::temp_dir().join(format!("reason-network-archive-{}", Ulid::generate()));
        std::fs::create_dir_all(home.join("archived_sessions")).unwrap();
        std::fs::write(home.join("archived_sessions/rollout-2026-11-10T09-00-00-t2.jsonl"), "{}\n").unwrap();
        let h = home.to_str();
        assert_eq!(archived_target(&codex_queue("t2", true), h, ARCHIVE_LOOKUP).await, Some(true));
        assert_eq!(archived_target(&codex_queue("t1", true), h, ARCHIVE_LOOKUP).await, Some(false));
        let _ = std::fs::remove_dir_all(home);
    }

    /// The app-server `codex queue --resume` loads a thread through answers on the home's control socket.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_codex_app_server_is_up_only_while_its_control_socket_answers() {
        // Short: a socket's path has to fit about 100 bytes (macOS's temp folder alone takes half of that).
        let home = std::path::Path::new("/tmp").join(format!("rn-cx-{}", &Ulid::generate().to_string()[16..]));
        let dir = home.join("app-server-control");
        std::fs::create_dir_all(&dir).unwrap();
        assert!(!codex::app_server_up(Some(&home)).await);
        let listener = tokio::net::UnixListener::bind(dir.join("app-server-control.sock")).unwrap();
        assert!(codex::app_server_up(Some(&home)).await);
        // A socket left behind by an app-server that exited answers nothing.
        drop(listener);
        assert!(!codex::app_server_up(Some(&home)).await);
        let _ = std::fs::remove_dir_all(home);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_codex_without_queue_resume_still_takes_an_offline_threads_mail() {
        let d = Arc::new(super::super::test_daemon(crate::config::Config::default()));
        let refuses = "case \"$*\" in *--resume*) echo \"error: unexpected argument '--resume' found\" >&2; exit 2;; esac; exit 0";
        // Review of #218 (P2): one whose help doesn't name `--resume` (and with no shared app-server, as such a Codex
        // has none) is asked without it, once: the mail isn't kept waiting for a server that never comes.
        let old = fake_codex_with_help(&d, "Usage: codex queue --thread <THREAD> --message <TEXT>", refuses);
        *d.fake_codex_app_server.lock().unwrap() = Some(false);
        d.register(Some(1), gemini("gemini:1"), crate::git::GitInfo::default()).unwrap();
        d.hook(codex_hook("t1", "start", None)).await.unwrap();
        let name = gone(&d, "codex:t1", HOUR);
        let to = d.addr(&name);
        let res = d.send("gemini:1".into(), &name, "hi", None, true, false, None, Vec::new()).await.unwrap();
        assert_eq!(res.recipients[0].state, "pushed");
        assert_eq!(codex_queued(&d, &old, "t1").await.len(), 1);
        assert!(codex_commands(&old).iter().all(|c| !c.contains(RESUME)), "{:?}", codex_commands(&old));
        assert!(d.inner.lock().unwrap().store.unread(&to).unwrap().is_empty());
        assert!(!d.inner.lock().unwrap().codex_retry.contains_key("codex:t1"));
        let _ = std::fs::remove_dir_all(old.parent().unwrap());
        // One whose help names it but that refuses it anyway: tried with `--resume`, refused, asked again as before.
        let d = Arc::new(super::super::test_daemon(crate::config::Config::default()));
        let log = fake_codex_ending(&d, refuses);
        d.register(Some(1), gemini("gemini:1"), crate::git::GitInfo::default()).unwrap();
        d.hook(codex_hook("t1", "start", None)).await.unwrap();
        let name = gone(&d, "codex:t1", HOUR);
        let to = d.addr(&name);
        let res = d.send("gemini:1".into(), &name, "hi", None, true, false, None, Vec::new()).await.unwrap();
        assert_eq!(res.recipients[0].state, "pushed");
        // Asked with `--resume`, refused, asked again as before: taken.
        assert_eq!(codex_queued(&d, &log, "t1").await.len(), 2);
        assert!(d.inner.lock().unwrap().store.unread(&to).unwrap().is_empty());
        assert!(!d.inner.lock().unwrap().codex_failed.contains("codex:t1"));
        let _ = std::fs::remove_dir_all(log.parent().unwrap());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn wake_mail_from_here_and_from_a_teammate_goes_into_a_codex_thread_offline_since_today() {
        let (d, bob, _) = with_teammate();
        let log = fake_codex(&d, false);
        d.hook(codex_hook("t1", "start", Some("/work/.codex-b"))).await.unwrap();
        let name = gone(&d, "codex:t1", HOUR);
        let to = d.addr(&name);
        let res = d.send("codex:1".into(), &name, "from a session here", None, true, false, None, Vec::new());
        let sent = res.await.unwrap().recipients.remove(0);
        let mut msg = from_bob(&to, "from bob's agent".into(), Vec::new());
        msg.wake = true;
        let received = d.receive(bob.public(), msg).unwrap();
        for (state, note) in [(sent.state, sent.note), received] {
            assert_eq!(state, "pushed");
            assert!(note.starts_with("for the Codex thread, which is offline (last seen 1h ago)"), "{note}");
        }
        let queued = codex_queued(&d, &log, "t1").await;
        assert_eq!(queued.len(), 2, "{queued:?}");
        assert!(queued.iter().any(|q| q.contains("from a session here")) && queued.iter().any(|q| q.contains("bob")));
        // Against the home its hooks named, and with the reply tool named as Codex has it.
        assert!(queued.iter().all(|q| q.starts_with("/work/.codex-b|<reason-message ")), "{queued:?}");
        assert!(queued.iter().all(|q| q.contains("mcp__reason_network__send_message")), "{queued:?}");
        // Taken: read, and the turn it starts doesn't show it again.
        assert!(d.inner.lock().unwrap().store.unread(&to).unwrap().is_empty());
        assert_eq!(d.hook(codex_hook("t1", "start", Some("/work/.codex-b"))).await.unwrap().text, None);
        let _ = std::fs::remove_dir_all(log.parent().unwrap());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn mail_too_long_for_one_codex_queue_command_goes_in_several_or_waits_for_the_hooks() {
        let (d, _, _) = with_teammate();
        let log = fake_codex(&d, false);
        *d.fake_codex_app_server.lock().unwrap() = Some(true);
        d.hook(codex_hook("t1", "start", None)).await.unwrap();
        let name = gone(&d, "codex:t1", HOUR);
        let to = d.addr(&name);
        let wake = |body: String| {
            let mut m = from_bob(&to, body, Vec::new());
            m.wake = true;
            m
        };
        let hand = |msgs: Vec<Message>| {
            let mut g = d.inner.lock().unwrap();
            let r = g.store.session_by_name(&name).unwrap().unwrap();
            for m in &msgs {
                g.store.insert(&mut m.clone(), false).unwrap();
            }
            d.deliver_offline(&mut g, Some(&r), msgs, true)
        };
        // Four messages that fit a command each, not two together, and that no command line takes all at once: four
        // commands, a message in each, and all taken.
        let each = HANDOFF_MAX * 6 / 10;
        let digits = ["1", "2", "3", "4"];
        let (state, _) = hand(digits.iter().map(|digit| wake(digit.repeat(each))).collect());
        assert_eq!(state, "pushed");
        let queued = codex_queued(&d, &log, "t1").await;
        assert_eq!(queued.len(), 4, "{:?}", queued.iter().map(String::len).collect::<Vec<_>>());
        assert!(queued.iter().all(|q| q.len() <= "default|".len() + HANDOFF_MAX));
        for digit in digits {
            assert_eq!(queued.iter().filter(|q| q.contains(&digit.repeat(each))).count(), 1);
        }
        // Decided once for the thread: only one of them asks Codex to load it (the last, once all are queued).
        let commands = codex_commands(&log);
        assert_eq!(commands.iter().filter(|c| c.contains(" --resume ")).count(), 1, "{commands:?}");
        assert!(d.inner.lock().unwrap().store.unread(&to).unwrap().is_empty());
        // One too long for any command: nothing runs for it, and it waits, unread, for the hooks of the turn.
        let (state, note) = hand(vec![wake("5".repeat(HANDOFF_MAX + 1))]);
        assert!(state == "queued" && note.starts_with("queued: last seen 1h ago"), "{state}: {note}");
        assert_eq!(codex_queued(&d, &log, "t1").await.len(), 4);
        assert_eq!(d.inner.lock().unwrap().store.unread(&to).unwrap().len(), 1);
        let _ = std::fs::remove_dir_all(log.parent().unwrap());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn once_codex_queue_fails_for_an_offline_codex_thread_its_mail_waits_for_its_hooks() {
        let (d, bob, _) = with_teammate();
        let log = fake_codex(&d, true);
        d.hook(codex_hook("t1", "start", None)).await.unwrap();
        let name = gone(&d, "codex:t1", HOUR);
        let to = d.addr(&name);
        let send = |body: &'static str| {
            let (d, name) = (d.clone(), name.clone());
            async move {
                let res = d.send("codex:1".into(), &name, body, None, true, false, None, Vec::new()).await;
                res.unwrap().recipients.remove(0)
            }
        };
        assert_eq!(send("first try").await.state, "pushed");
        assert_eq!(codex_queued(&d, &log, "t1").await.len(), 1);
        // No second process for it, and the sender hears the truth: it waits.
        let second = send("second try").await;
        assert_eq!(second.state, "queued");
        assert!(second.note.starts_with("queued: last seen 1h ago"), "{}", second.note);
        let mut msg = from_bob(&to, "from bob's agent".into(), Vec::new());
        msg.wake = true;
        let (state, note) = d.receive(bob.public(), msg).unwrap();
        assert!(state == "queued" && note.starts_with("queued: last seen 1h ago"), "{state}: {note}");
        assert_eq!(codex_queued(&d, &log, "t1").await.len(), 1);
        // Its hooks show all of it when it is back.
        let shown = d.hook(codex_hook("t1", "start", None)).await.unwrap().text.unwrap();
        assert!(["first try", "second try", "from bob's agent"].iter().all(|b| shown.contains(b)), "{shown}");
        let _ = std::fs::remove_dir_all(log.parent().unwrap());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn once_codex_queue_takes_a_threads_mail_again_its_offline_mail_goes_through_it_again() {
        let (d, _, _) = with_teammate();
        let failing = fake_codex(&d, true);
        d.hook(codex_hook("t1", "start", None)).await.unwrap();
        let name = gone(&d, "codex:t1", HOUR);
        let to = d.addr(&name);
        let send = |body: &'static str| {
            let (d, name) = (d.clone(), name.clone());
            async move {
                let res = d.send("codex:1".into(), &name, body, None, true, false, None, Vec::new()).await;
                res.unwrap().recipients.remove(0)
            }
        };
        assert_eq!(send("first try").await.state, "pushed");
        assert_eq!(codex_queued(&d, &failing, "t1").await.len(), 1);
        assert!(d.inner.lock().unwrap().codex_failed.contains("codex:t1"));
        // Back at a prompt (no SessionStart, which clears the mark too), with `codex queue` working again: its hook
        // shows what failed, and it takes mail through `codex queue`, as with `codex` on PATH.
        let working = fake_codex(&d, false);
        let shown = d.hook(codex_hook("t1", "prompt", None)).await.unwrap();
        assert!(shown.text.unwrap().contains("first try"));
        d.handle(0, Request::Delivered { key: "codex:t1".into(), ids: shown.ids }).await.unwrap();
        d.inner.lock().unwrap().live.get_mut("codex:t1").unwrap().reg.tier = Tier::Push;
        let live = send("while it is here").await;
        assert!(live.state == "pushed" && live.note.starts_with("queued into the Codex session"), "{}", live.note);
        assert_eq!(codex_queued(&d, &working, "t1").await.len(), 1);
        assert!(!d.inner.lock().unwrap().codex_failed.contains("codex:t1"));
        // Offline again: its next wake mail goes through `codex queue` again, which takes it once.
        gone(&d, "codex:t1", HOUR);
        let later = send("once it is gone again").await;
        assert!(later.state == "pushed" && later.note.starts_with("for the Codex thread"), "{}", later.note);
        let queued = codex_queued(&d, &working, "t1").await;
        assert_eq!(queued.len(), 2, "{queued:?}");
        assert_eq!(queued.iter().filter(|q| q.contains("once it is gone again")).count(), 1, "{queued:?}");
        assert!(d.inner.lock().unwrap().store.unread(&to).unwrap().is_empty());
        // Read: the turn it starts doesn't show it again.
        assert_eq!(d.hook(codex_hook("t1", "start", None)).await.unwrap().text, None);
        for log in [failing, working] {
            let _ = std::fs::remove_dir_all(log.parent().unwrap());
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn no_codex_queue_for_an_offline_codex_thread_in_a_folder_that_is_off() {
        let folders = std::collections::BTreeMap::from([("/work/personal".to_string(), "off".to_string())]);
        let d = Arc::new(super::super::test_daemon(crate::config::Config { folders, ..Default::default() }));
        let log = fake_codex(&d, false);
        d.register(Some(1), gemini("gemini:1"), crate::git::GitInfo::default()).unwrap();
        // Its hooks last said it is in a folder that is off: it was in one that is on when it was here.
        d.hook(codex_hook("t1", "start", None)).await.unwrap();
        let name = gone(&d, "codex:t1", HOUR);
        let off = HookCall { cwd: Some("/work/personal".into()), ..codex_hook("t1", "prompt", None) };
        assert!(d.hook(off).await.is_err());
        let res = d.send("gemini:1".into(), &name, "hi", None, true, false, None, Vec::new()).await.unwrap();
        assert_eq!(res.recipients[0].state, "queued", "{}", res.recipients[0].note);
        // Remembered in a folder that is off (turned off since). In a folder of its own: never the first one's name.
        d.hook(HookCall { cwd: Some("/work/web".into()), ..codex_hook("t2", "start", None) }).await.unwrap();
        let other = gone(&d, "codex:t2", HOUR);
        {
            let mut g = d.inner.lock().unwrap();
            let mut r = g.store.session_by_name(&other).unwrap().unwrap();
            r.cwd = "/work/personal/notes".into();
            let mut msg = from_bob(&d.addr(&other), "hi".into(), Vec::new());
            msg.wake = true;
            g.store.insert(&mut msg, false).unwrap();
            assert_eq!(d.deliver_offline(&mut g, Some(&r), vec![msg], true).0, "queued");
        }
        assert!(codex_queued(&d, &log, "t2").await.is_empty());
        assert_eq!(std::fs::read_dir(&log).unwrap().count(), 0);
        let _ = std::fs::remove_dir_all(log.parent().unwrap());
    }

    #[test]
    fn queued_mail_says_when_it_may_be_dropped_and_who_gets_it() {
        let seen = |key: &str, agent: &str| Remembered {
            name: "api-codex".into(),
            key: key.into(),
            agent: agent.into(),
            cwd: "/work/api".into(),
            repo: None,
            branch: None,
            doing: None,
            tier: Tier::Pull,
            last_seen: 0,
            attached: true,
            mailbox: agent == "cli",
        };
        let back = "it reaches that session when it's back, unless another session here explicitly takes its name";
        assert_eq!(
            offline_note(Some(&seen("codex:1", "codex")), 3 * HOUR),
            format!("queued: last seen 3h ago; unread mail is dropped after about 21h if it stays offline; {back}")
        );
        assert_eq!(
            offline_note(Some(&seen("codex:1", "codex")), 24 * HOUR),
            format!("queued: last seen 1d ago; unread mail may be dropped any time; {back}")
        );
        // The person's own mailboxes are never forgotten.
        assert_eq!(
            offline_note(Some(&seen("cli:t", "cli")), 30 * HOUR),
            "queued: last seen 1d ago; it reaches that session when it's back"
        );
        // A session known only by its process can't come back: a new one in its place gets the mail.
        let name = "a new session that takes this name gets the mail";
        assert_eq!(
            offline_note(Some(&seen("proc:7", "zed")), 3 * HOUR),
            format!("queued: last seen 3h ago; unread mail is dropped after about 21h if it stays offline; {name}")
        );
        assert_eq!(offline_note(None, 0), format!("queued: the session is offline; {name}"));
    }

    #[tokio::test]
    async fn a_sender_renamed_since_hears_at_its_new_name_and_one_that_took_its_old_name_does_not() {
        let d = Arc::new(super::super::test_daemon(Default::default()));
        let at = |key: &str, cwd: &str| SessionReg { cwd: cwd.into(), ..codex(key) };
        let old = d.register(Some(1), at("codex:renamed", "/work/api"), Default::default()).unwrap().address;
        let plain = d.register(Some(2), at("codex:plain", "/work/web"), Default::default()).unwrap().address;
        d.register(Some(3), at("codex:receiver", "/work/docs"), Default::default()).unwrap();
        let receiver = gone(&d, "codex:receiver", 3 * HOUR);
        let to = d.addr(&receiver);
        let mut sent = Vec::new();
        for from in ["codex:renamed", "codex:plain"] {
            let s = d.send(from.into(), &to, "the plan", None, true, false, None, Vec::new()).await.unwrap();
            sent.push(s.ids[0].clone());
        }
        // One sender renames itself, still live under the same key; a new conversation in its folder takes the old name.
        let renamed = d.set_status("codex:renamed", None, Some("renamed".into()), Rename::Explicit).unwrap().address;
        assert_ne!(renamed, old);
        let taker = d.register(Some(4), at("codex:taker", "/work/api"), Default::default()).unwrap().address;
        assert_eq!(taker, old);
        {
            let g = d.inner.lock().unwrap();
            let r = g.store.session_by_name(&receiver).unwrap().unwrap();
            g.store.forget_session(&r, &d.person).unwrap();
        }
        d.deliver_notices();
        let told = |key: &str| {
            let d = d.clone();
            let key = key.to_string();
            async move {
                let inbox = d.inbox(key, 0, false).await.unwrap();
                inbox.messages.into_iter().map(|m| (m.to, m.reply_to.unwrap_or_default())).collect::<Vec<_>>()
            }
        };
        // Each sender hears of its own mail, at the name it goes by now; the one under the old name hears nothing.
        assert_eq!(told("codex:renamed").await, [(renamed, sent[0].clone())]);
        assert_eq!(told("codex:plain").await, [(plain, sent[1].clone())]);
        assert!(told("codex:taker").await.is_empty());
    }

    #[tokio::test]
    async fn a_session_here_hears_when_its_mail_to_a_forgotten_session_is_dropped() {
        let d = Arc::new(super::super::test_daemon(Default::default()));
        d.register(Some(1), codex("codex:sender"), Default::default()).unwrap();
        d.register(Some(2), codex("codex:receiver"), Default::default()).unwrap();
        let receiver = gone(&d, "codex:receiver", 3 * HOUR);
        let to = d.addr(&receiver);
        let sent = d.send("codex:sender".into(), &to, "the plan\ndetails", None, true, false, None, Vec::new()).await;
        let id = sent.unwrap().ids.remove(0);
        {
            let g = d.inner.lock().unwrap();
            let r = g.store.session_by_name(&receiver).unwrap().unwrap();
            g.store.forget_session(&r, &d.person).unwrap();
        }
        d.deliver_notices();
        let inbox = d.inbox("codex:sender".into(), 0, false).await.unwrap();
        assert_eq!(inbox.messages.len(), 1);
        assert_eq!(inbox.messages[0].reply_to.as_ref(), Some(&id));
        let text = &inbox.text;
        assert!(text.contains(&format!("Not delivered: your message to {to}")), "{text}");
        assert!(text.contains(": \"the plan\". ") && !text.contains("details"), "{text}");
        // Why: the session is gone, so it is for another one.
        assert!(text.contains(&format!("{to} was offline for more than a day and is forgotten")), "{text}");
        // From Reason Network, with nothing to reply to.
        assert!(
            text.ends_with(&format!("</reason-message>\nFrom Reason Network on {}'s machine.", d.person)),
            "{text}"
        );
    }

    #[tokio::test]
    async fn a_new_session_taking_a_lapsed_name_gets_neither_the_old_ones_mail_nor_its_notices() {
        let d = Arc::new(super::super::test_daemon(Default::default()));
        let at = |key: &str, cwd: &str| SessionReg { cwd: cwd.into(), ..codex(key) };
        let old = d.register(Some(1), at("codex:old", "/work/api"), Default::default()).unwrap().address;
        let to = d.register(Some(2), at("codex:receiver", "/work/web"), Default::default()).unwrap().address;
        d.register(Some(3), at("codex:other", "/work/docs"), Default::default()).unwrap();
        gone(&d, "codex:receiver", 3 * HOUR);
        let send = |from: &'static str, to: String, body: &'static str| {
            let d = d.clone();
            async move { d.send(from.into(), &to, body, None, true, false, None, Vec::new()).await }
        };
        send("codex:old", to.clone(), "the old plan").await.unwrap();
        // The old conversation is gone two days, with mail it never read; its name lapses and a new one takes it.
        let name = gone(&d, "codex:old", 48 * HOUR);
        let theirs = send("codex:other", old.clone(), "for the old one").await.unwrap().ids.remove(0);
        {
            let g = d.inner.lock().unwrap();
            let r = g.store.session_by_name(&name).unwrap().unwrap();
            g.store.forget_session(&r, &d.person).unwrap();
        }
        let new = d.register(Some(4), at("codex:new", "/work/api"), Default::default()).unwrap().address;
        assert_eq!(new, old);
        // The mail the old one sent is dropped too: its notice isn't for the new one.
        {
            let g = d.inner.lock().unwrap();
            let r = g.store.session_by_name(to.split_once('/').unwrap().1).unwrap().unwrap();
            g.store.forget_session(&r, &d.person).unwrap();
        }
        d.deliver_notices();
        assert!(d.inbox("codex:new".into(), 0, false).await.unwrap().messages.is_empty());
        let told = d.inbox("codex:other".into(), 0, false).await.unwrap().messages;
        assert_eq!(told.iter().map(|m| m.reply_to.as_deref()).collect::<Vec<_>>(), [Some(theirs.as_str())]);
    }

    #[tokio::test]
    async fn a_notice_already_shown_or_on_its_way_is_not_pushed_again() {
        let d = Arc::new(super::super::test_daemon(Default::default()));
        d.register(Some(1), codex("codex:receiver"), Default::default()).unwrap();
        let receiver = gone(&d, "codex:receiver", 3 * HOUR);
        // A Claude Code session whose MCP server takes pushes, sending mail the receiver never reads.
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        d.inner.lock().unwrap().conns.insert(7, tx);
        let claude = SessionReg {
            key: "claude-code:a".into(),
            agent: agent::CLAUDE_CODE.into(),
            cwd: "/work/web".into(),
            agent_session_id: None,
            pid: None,
            tier: Tier::Push,
            name: None,
            claude_dir: None,
        };
        let from = d.register(Some(7), claude, Default::default()).unwrap().address;
        for body in ["one", "two", "three"] {
            let to = d.addr(&receiver);
            d.send("claude-code:a".into(), &to, body, None, true, false, None, Vec::new()).await.unwrap();
        }
        assert!(rx.try_recv().is_err());
        let notices = {
            let mut g = d.inner.lock().unwrap();
            let r = g.store.session_by_name(&receiver).unwrap().unwrap();
            g.store.forget_session(&r, &d.person).unwrap();
            let notices = g.store.unread(&from).unwrap();
            // Before the notices are handed over, a hook showed the first, and the second is on its way.
            g.store.mark_read(std::slice::from_ref(&notices[0].id), util::now_ms()).unwrap();
            g.in_flight.insert(notices[1].id.clone(), Instant::now());
            notices
        };
        d.deliver_notices();
        let mut pushed = Vec::new();
        while let Ok(line) = rx.try_recv() {
            let Event::Deliver { ids, .. } = serde_json::from_str(&line).unwrap();
            pushed.extend(ids);
        }
        assert_eq!(pushed, [notices[2].id.clone()]);
    }

    fn remembered(name: &str) -> Remembered {
        Remembered {
            name: name.into(),
            key: format!("codex:{name}"),
            agent: "codex".into(),
            cwd: "/work".into(),
            repo: None,
            branch: None,
            doing: None,
            tier: Tier::Pull,
            last_seen: 0,
            attached: true,
            mailbox: false,
        }
    }

    /// alex's daemon, in `team` if given, with mail from `senders` (id, from) waiting for the offline session
    /// `alex/gone`, kept as an engine from before notices kept it: nothing says where it came from. Sessions `gone`, `api`
    /// and `terminal` are remembered. Returns the folder to remove once the daemon is gone.
    fn backlog(
        key: &SecretKey,
        team: Option<TeamState>,
        senders: &[(&str, &str)],
    ) -> (Arc<Daemon>, std::path::PathBuf) {
        backlog_seen(key, team, senders, &[])
    }

    /// [`backlog`], with the last presence of each of `presences` (machine, the session names it gave) kept from before.
    fn backlog_seen(
        key: &SecretKey,
        team: Option<TeamState>,
        senders: &[(&str, &str)],
        presences: &[(&SecretKey, &[&str])],
    ) -> (Arc<Daemon>, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("reason-network-backlog-{}", Ulid::generate()));
        std::fs::create_dir_all(&dir).unwrap();
        let (db, inbox) = (dir.join("network.db"), dir.join("inbox"));
        {
            let store = crate::store::Store::open(&db, inbox.clone()).unwrap();
            if let Some(team) = team {
                store.set("team", &serde_json::to_string(&team).unwrap()).unwrap();
            }
            for name in ["gone", "api", "terminal"] {
                store.upsert_session(&remembered(name), "alex").unwrap();
            }
            for (machine, names) in presences {
                let presence =
                    crate::net::Presence { known: names.iter().map(|n| n.to_string()).collect(), ..Default::default() };
                let saved = Remote { presence, last_seen: 0, online: true };
                store.set(&format!("presence:{}", machine.public()), &serde_json::to_string(&saved).unwrap()).unwrap();
            }
            for (id, from) in senders {
                let mut m = Message {
                    id: id.to_string(),
                    from: from.to_string(),
                    from_agent: None,
                    from_repo: None,
                    to: "alex/gone".into(),
                    via: None,
                    reply_to: None,
                    body: "before the upgrade".into(),
                    wake: true,
                    notify: false,
                    sent_at: 0,
                    approval: None,
                    files: Vec::new(),
                };
                store.insert(&mut m, false).unwrap();
            }
        }
        rusqlite::Connection::open(&db)
            .unwrap()
            .execute_batch(
                "DROP INDEX messages_sourceless; ALTER TABLE messages DROP COLUMN source;
                 ALTER TABLE messages DROP COLUMN sender_key; ALTER TABLE outbox DROP COLUMN sender_key;",
            )
            .unwrap();
        let cfg = crate::config::Config { person: Some("alex".into()), ..Default::default() };
        let store = crate::store::Store::open(&db, inbox).unwrap();
        (Arc::new(super::super::Daemon::with(cfg, store, key.clone()).unwrap()), dir)
    }

    #[test]
    fn mail_queued_before_notices_tells_its_sender_on_the_machine_it_came_from() {
        let key = SecretKey::generate();
        let [bob, mini, carol, carol2, dave, dave2] = std::array::from_fn(|_| SecretKey::generate());
        // alex on laptop and mini; bob on one machine; carol and dave on two each.
        let mut team = TeamState::found("acme", "alex", "laptop", &key);
        for (k, person, machine) in [
            (&bob, "bob", "xps"),
            (&mini, "alex", "mini"),
            (&carol, "carol", "air"),
            (&carol2, "carol", "pro"),
            (&dave, "dave", "nuc"),
            (&dave2, "dave", "pi"),
        ] {
            team.put_member(&key, k.public(), person, machine, true);
        }
        let senders =
            [("01BOB", "bob/web"), ("01MINI", "alex/terminal@mini"), ("01HERE", "alex/api"), ("01CAROL", "carol/web")];
        // A session here that is forgotten since may have sent `alex/forgotten`'s, as much as alex's mini.
        let more = [("01DAVE", "dave/web"), ("01FORGOT", "alex/forgotten")];
        let (d, dir) = backlog(&key, Some(team), &[&senders[..], &more[..]].concat());
        // Either of carol's or dave's machines could have sent theirs: unknown until a presence says which. alex/api's
        // is from the `api` session here, as no presence of alex's mini names one there.
        let unknown = |d: &Daemon| -> Vec<String> {
            d.inner.lock().unwrap().store.sourceless().unwrap().into_iter().map(|(id, _)| id).collect()
        };
        assert_eq!(unknown(&d), ["01CAROL", "01DAVE", "01FORGOT"]);
        let presence = crate::net::Presence { known: vec!["web".into()], ..Default::default() };
        d.save_presence(&carol2.public(), &Remote { presence, last_seen: 0, online: true });
        assert_eq!(unknown(&d), ["01DAVE", "01FORGOT"]);
        let g = d.inner.lock().unwrap();
        g.store.forget_session(&remembered("gone"), "alex").unwrap();
        let outbox = |machine: &SecretKey| -> Vec<(String, Option<String>)> {
            let msgs = g.store.outbox_for(&machine.public().to_string(), 0).unwrap().0;
            msgs.into_iter().map(|m| (m.to, m.reply_to)).collect()
        };
        let one = |to: &str, id: &str| vec![(to.to_string(), Some(id.to_string()))];
        assert_eq!(outbox(&bob), one("bob/web", "01BOB"));
        // A terminal's goes back to its own machine, never to the terminal here.
        assert_eq!(outbox(&mini), one("alex/terminal", "01MINI"));
        assert_eq!(outbox(&carol2), one("carol/web", "01CAROL"));
        // Unknown when dropped, dave's and alex/forgotten's go without one, rather than to a machine that may not have
        // sent them.
        assert!([&carol, &dave, &dave2].iter().all(|k| outbox(k).is_empty()));
        let here: Vec<(String, Option<String>)> =
            g.store.take_notices().into_iter().map(|m| (m.to, m.reply_to)).collect();
        assert_eq!(here, one("alex/api", "01HERE"));
        assert!(g.store.unread("alex/terminal").unwrap().is_empty());
        drop(g);
        drop(d);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn mail_from_before_notices_is_put_down_as_sent_here_unless_another_machine_of_the_persons_names_the_session() {
        // An `api` session is remembered here, but agent sessions on alex's other machines have addresses without a
        // machine too. alex's pi left the team: no longer one of alex's machines, whatever it last said.
        let cases: [(&str, bool, &[&str], bool); 5] = [
            ("no other machine", false, &[], true),
            ("one whose presence names it", true, &["api"], false),
            ("one that hasn't said", true, &[], true),
            ("one whose presence names others", true, &["web"], true),
            ("one that left, naming it", false, &["api"], true),
        ];
        for (case, in_team, names, here) in cases {
            let (key, mini, pi) = (SecretKey::generate(), SecretKey::generate(), SecretKey::generate());
            let mut team = TeamState::found("acme", "alex", "laptop", &key);
            team.put_member(&key, pi.public(), "alex", "pi", true);
            team.put_member(&key, pi.public(), "alex", "pi", false);
            if in_team {
                team.put_member(&key, mini.public(), "alex", "mini", true);
            }
            let said =
                if names.is_empty() && in_team { vec![] } else { vec![(if in_team { &mini } else { &pi }, names)] };
            let (d, dir) = backlog_seen(&key, Some(team), &[("01API", "alex/api")], &said);
            let g = d.inner.lock().unwrap();
            assert_eq!(g.store.sourceless().unwrap().is_empty(), here, "{case}");
            g.store.forget_session(&remembered("gone"), "alex").unwrap();
            let notices: Vec<(String, Option<String>)> =
                g.store.take_notices().into_iter().map(|m| (m.to, m.reply_to)).collect();
            let told = if here { vec![("alex/api".to_string(), Some("01API".to_string()))] } else { vec![] };
            assert_eq!(notices, told, "{case}");
            // Never to a machine that may not have sent it.
            for k in [&mini, &pi] {
                assert!(g.store.outbox_for(&k.public().to_string(), 0).unwrap().0.is_empty(), "{case}");
            }
            drop(g);
            drop(d);
            std::fs::remove_dir_all(&dir).unwrap();
        }
    }

    #[test]
    fn mail_from_before_notices_is_placed_by_a_presence_after_the_team_changes() {
        let key = SecretKey::generate();
        let (carol, carol2) = (SecretKey::generate(), SecretKey::generate());
        let team = TeamState::found("acme", "alex", "laptop", &key);
        // From carol, before any machine of hers is in the team here.
        let (d, dir) = backlog(&key, Some(team), &[("01CAROL", "carol/web")]);
        {
            let mut g = d.inner.lock().unwrap();
            let team = g.team.as_mut().unwrap();
            team.put_member(&key, carol.public(), "carol", "air", true);
            team.put_member(&key, carol2.public(), "carol", "pro", true);
        }
        // Two machines of hers now: the one whose presence names the session sent it.
        let presence = crate::net::Presence { known: vec!["web".into()], ..Default::default() };
        d.save_presence(&carol2.public(), &Remote { presence, last_seen: 0, online: true });
        let g = d.inner.lock().unwrap();
        assert!(g.store.sourceless().unwrap().is_empty());
        g.store.forget_session(&remembered("gone"), "alex").unwrap();
        let sent = |k: &SecretKey| g.store.outbox_for(&k.public().to_string(), 0).unwrap().0;
        let notices: Vec<Option<String>> = sent(&carol2).into_iter().map(|m| m.reply_to).collect();
        assert_eq!(notices, [Some("01CAROL".to_string())]);
        assert!(sent(&carol).is_empty());
        drop(g);
        drop(d);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn mail_queued_here_before_notices_tells_its_sender_without_a_team() {
        let key = SecretKey::generate();
        let (d, dir) = backlog(&key, None, &[("01TERM", "alex/terminal"), ("01GONE", "alex/forgotten")]);
        let g = d.inner.lock().unwrap();
        g.store.forget_session(&remembered("gone"), "alex").unwrap();
        // From the terminal here; a sender no longer remembered here can't be told.
        let here: Vec<(String, Option<String>)> =
            g.store.take_notices().into_iter().map(|m| (m.to, m.reply_to)).collect();
        assert_eq!(here, [("alex/terminal".to_string(), Some("01TERM".to_string()))]);
        assert_eq!(g.store.unread("alex/terminal").unwrap()[0].reply_to.as_deref(), Some("01TERM"));
        drop(g);
        drop(d);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn sending_to_an_offline_session_here_says_when_its_mail_may_be_dropped() {
        let d = Arc::new(super::super::test_daemon(crate::config::Config::default()));
        d.register(Some(1), codex("codex:1"), crate::git::GitInfo::default()).unwrap();
        let to = d.register(Some(2), gemini("gemini:2"), crate::git::GitInfo::default()).unwrap().address;
        gone(&d, "gemini:2", 3 * HOUR);
        let res = d.send("codex:1".into(), &to, "hi", None, true, false, None, Vec::new()).await.unwrap();
        assert_eq!(res.recipients[0].state, "queued");
        let note = &res.recipients[0].note;
        assert!(note.starts_with("queued: last seen 3h ago; unread mail is dropped after about 2"), "{note}");
    }

    #[test]
    fn a_teammate_sending_to_an_offline_session_is_told_when_its_mail_may_be_dropped() {
        let cfg = crate::config::Config { person: Some("alex".into()), ..Default::default() };
        let d = Arc::new(super::super::test_daemon(cfg));
        let bob = SecretKey::generate();
        let mut team = TeamState::found("acme", &d.person, &d.machine, &d.key);
        team.put_member(&d.key, bob.public(), "bob", "xps", true);
        d.inner.lock().unwrap().team = Some(team);
        d.register(Some(1), gemini("gemini:1"), crate::git::GitInfo::default()).unwrap();
        let name = gone(&d, "gemini:1", 3 * HOUR);
        let msg = Message {
            id: Ulid::generate().to_string(),
            from: "bob/web".into(),
            from_agent: None,
            from_repo: None,
            to: format!("alex/{name}"),
            via: None,
            reply_to: None,
            body: "hi".into(),
            wake: true,
            notify: false,
            sent_at: 0,
            approval: None,
            files: Vec::new(),
        };
        let (state, note) = d.receive(bob.public(), msg).unwrap();
        assert_eq!(state, "queued");
        assert!(note.starts_with("queued: last seen 3h ago; unread mail is dropped after about 2"), "{note}");
        assert!(note.ends_with("unless another session here explicitly takes its name"), "{note}");
    }

    #[test]
    fn a_message_from_a_teammates_terminal_is_answered_on_that_machine() {
        let cfg = crate::config::Config { person: Some("alex".into()), ..Default::default() };
        let d = Arc::new(super::super::test_daemon(cfg));
        let bob = SecretKey::generate();
        let mut team = TeamState::found("acme", &d.person, &d.machine, &d.key);
        team.put_member(&d.key, bob.public(), "bob", "xps", true);
        d.inner.lock().unwrap().team = Some(team);
        let to = d.register(Some(1), codex("codex:1"), crate::git::GitInfo::default()).unwrap().address;
        let msg = Message {
            id: Ulid::generate().to_string(),
            from: "bob/terminal".into(),
            from_agent: Some("cli".into()),
            from_repo: None,
            to: to.clone(),
            via: None,
            reply_to: None,
            body: "hi".into(),
            wake: true,
            notify: false,
            sent_at: 0,
            approval: None,
            files: Vec::new(),
        };
        d.receive(bob.public(), msg).unwrap();
        let got = d.inner.lock().unwrap().store.unread(&to).unwrap();
        assert_eq!(got[0].from, "bob/terminal@xps");
        let text = render::for_agent(&got, Some("codex"), false);
        assert!(
            text.contains("From bob, typed in a terminal.") && text.contains("send_message) to \"bob/terminal@xps\""),
            "{text}"
        );
        // Asked the other way: a message to `bob/terminal` names it in its receipt as Bob's answer will show here, so a
        // reply with no `reply_to` matches it (the Reason CLI and server match answers that way).
        let mut terminal = d.row("terminal", "cli", "/", None);
        terminal.tier = Tier::Pull;
        let remotes = HashMap::from([(
            bob.public(),
            crate::net::Remote {
                presence: crate::net::Presence { sessions: vec![terminal], ..Default::default() },
                last_seen: util::now_ms(),
                online: true,
            },
        )]);
        let g = d.inner.lock().unwrap();
        let targets = d.resolve(&g, &remotes, "bob/terminal", None).unwrap();
        assert_eq!(targets.iter().map(|t| t.shown_address()).collect::<Vec<_>>(), [got[0].from.clone()]);
        // A teammate's session goes by its name alone, there and here.
        let mut web = d.row("web-codex", "codex", "/", None);
        web.tier = Tier::Pull;
        let remotes = HashMap::from([(
            bob.public(),
            crate::net::Remote {
                presence: crate::net::Presence { sessions: vec![web], ..Default::default() },
                last_seen: util::now_ms(),
                online: true,
            },
        )]);
        let targets = d.resolve(&g, &remotes, "bob/web-codex", None).unwrap();
        assert_eq!(targets.iter().map(|t| t.shown_address()).collect::<Vec<_>>(), ["bob/web-codex"]);
    }

    #[tokio::test]
    async fn a_waiting_inbox_follows_its_session_through_a_rename() {
        let d = Arc::new(super::super::test_daemon(crate::config::Config::default()));
        let named = |key: &str, name: &str| SessionReg { name: Some(name.into()), ..codex(key) };
        let old = d.register(Some(1), named("codex:a", "old"), crate::git::GitInfo::default()).unwrap().address;
        d.register(Some(2), codex("codex:s"), crate::git::GitInfo::default()).unwrap();
        let waiting = tokio::spawn({
            let d = d.clone();
            async move { d.inbox("codex:a".into(), 5, true).await.unwrap() }
        });
        tokio::time::sleep(Duration::from_millis(50)).await;
        let new = d.set_status("codex:a", None, Some("new".into()), Rename::Explicit).unwrap().address;
        // Another session takes the name it gave up; its mail is its own.
        d.register(Some(3), named("codex:b", "old"), crate::git::GitInfo::default()).unwrap();
        for (to, body) in [(&old, "for b"), (&new, "for a")] {
            d.send("codex:s".into(), to, body, None, true, false, None, Vec::new()).await.unwrap();
        }
        let got: Vec<String> = waiting.await.unwrap().messages.into_iter().map(|m| m.body).collect();
        assert_eq!(got, ["for a"]);
        let b: Vec<String> = d.inner.lock().unwrap().pending(&old).unwrap().into_iter().map(|m| m.body).collect();
        assert_eq!(b, ["for b"]);
    }

    #[tokio::test]
    async fn a_reading_wait_never_marks_the_new_owners_mail_read() {
        let d = Arc::new(super::super::test_daemon(crate::config::Config::default()));
        let named = |key: &str, name: &str| SessionReg { name: Some(name.into()), ..codex(key) };
        let old = d.register(Some(1), named("codex:a", "old"), crate::git::GitInfo::default()).unwrap().address;
        d.register(Some(2), codex("codex:s"), crate::git::GitInfo::default()).unwrap();
        let waiting = tokio::spawn({
            let d = d.clone();
            async move { d.inbox("codex:a".into(), 5, false).await.unwrap() }
        });
        tokio::time::sleep(Duration::from_millis(50)).await;
        let new = d.set_status("codex:a", None, Some("new".into()), Rename::Explicit).unwrap().address;
        d.register(Some(3), named("codex:b", "old"), crate::git::GitInfo::default()).unwrap();
        for (to, body) in [(&old, "for b"), (&new, "for a")] {
            d.send("codex:s".into(), to, body, None, true, false, None, Vec::new()).await.unwrap();
        }
        let got: Vec<String> = waiting.await.unwrap().messages.into_iter().map(|m| m.body).collect();
        assert_eq!(got, ["for a"]);
        let b: Vec<String> = d.inner.lock().unwrap().store.unread(&old).unwrap().into_iter().map(|m| m.body).collect();
        assert_eq!(b, ["for b"]);
        assert!(d.inner.lock().unwrap().store.unread(&new).unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_wait_whose_session_leaves_ends_empty_and_leaves_the_mail() {
        let d = Arc::new(super::super::test_daemon(crate::config::Config::default()));
        let named = |key: &str, name: &str| SessionReg { name: Some(name.into()), ..gemini(key) };
        let old = d.register(Some(1), named("gemini:a", "old"), crate::git::GitInfo::default()).unwrap().address;
        d.register(Some(2), codex("codex:s"), crate::git::GitInfo::default()).unwrap();
        let waiting = tokio::spawn({
            let d = d.clone();
            async move { d.inbox("gemini:a".into(), 5, false).await.unwrap() }
        });
        tokio::time::sleep(Duration::from_millis(50)).await;
        d.drop_conn(1);
        d.register(Some(3), named("gemini:b", "old"), crate::git::GitInfo::default()).unwrap();
        let t0 = std::time::Instant::now();
        d.send("codex:s".into(), &old, "for b", None, true, false, None, Vec::new()).await.unwrap();
        let got = waiting.await.unwrap().messages;
        assert!(got.is_empty());
        assert!(t0.elapsed() < Duration::from_secs(2));
        assert_eq!(d.inner.lock().unwrap().store.unread(&old).unwrap().len(), 1);
    }

    #[tokio::test]
    async fn reclaim_pushes_waiting_mail_to_the_replacements_connection() {
        let d = Arc::new(super::super::test_daemon(crate::config::Config::default()));
        d.register(Some(1), codex("codex:sender"), crate::git::GitInfo::default()).unwrap();
        let old = SessionReg { name: Some("handoff".into()), ..gemini("gemini:old") };
        let address = d.register(Some(2), old, crate::git::GitInfo::default()).unwrap().address;
        d.drop_conn(2);
        let sent =
            d.send("codex:sender".into(), &address, "waiting message", None, true, false, None, vec![]).await.unwrap();
        assert_eq!(sent.recipients[0].state, "queued");
        let fyi = d
            .send("codex:sender".into(), &address, "for a natural pause", None, false, false, None, vec![])
            .await
            .unwrap();

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        d.inner.lock().unwrap().conns.insert(7, tx);
        let key = "claude-code:new";
        let reg = SessionReg { agent: agent::CLAUDE_CODE.into(), tier: Tier::Push, ..codex(key) };
        d.register(Some(7), reg, crate::git::GitInfo::default()).unwrap();
        let rename =
            || Request::SetStatus { key: key.into(), doing: None, name: Some("handoff".into()), reclaim: true };
        // The CLI uses a different connection from the session's MCP server.
        let reply = d.handle(9, rename()).await.unwrap();
        assert_eq!(reply["address"], address);
        assert_eq!(reply["unread"], 2);
        let Event::Deliver { key: recipient, ids, text } = serde_json::from_str(&rx.try_recv().unwrap()).unwrap();
        assert_eq!(recipient, key);
        assert_eq!(ids, sent.ids);
        assert!(text.contains("waiting message") && !text.contains("for a natural pause"));
        d.handle(9, rename()).await.unwrap();
        assert!(rx.try_recv().is_err());
        d.handle(7, Request::Delivered { key: key.into(), ids }).await.unwrap();
        let inbox = d.inbox(key.into(), 0, false).await.unwrap();
        assert_eq!(inbox.messages.into_iter().map(|m| m.id).collect::<Vec<_>>(), fyi.ids);
    }

    #[tokio::test]
    async fn a_claude_session_is_told_delivered_only_through_a_server_that_knows_its_inbox() {
        let d = Arc::new(super::super::test_daemon(crate::config::Config::default()));
        d.register(Some(1), codex("codex:1"), crate::git::GitInfo::default()).unwrap();
        // Claude Code's MCP server, connected, before Claude Code has listed its inbox.
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        d.inner.lock().unwrap().conns.insert(7, tx);
        let claude = |tier| SessionReg {
            key: "claude-code:a".into(),
            agent: agent::CLAUDE_CODE.into(),
            cwd: "/work/web".into(),
            agent_session_id: None,
            pid: None,
            tier,
            name: None,
            claude_dir: None,
        };
        let to = d.register(Some(7), claude(Tier::Pull), crate::git::GitInfo::default()).unwrap().address;
        let send = |body: &'static str| d.send("codex:1".into(), &to, body, None, true, false, None, Vec::new());
        let r = send("one").await.unwrap();
        assert_eq!((r.recipients[0].state.as_str(), rx.try_recv().is_err()), ("queued", true));
        // Its inbox has turned up: the server registers again, as push; what waited, and the next, go through it.
        d.register(Some(7), claude(Tier::Push), crate::git::GitInfo::default()).unwrap();
        let r = send("two").await.unwrap();
        assert_eq!(r.recipients[0].state, "pushed");
        let mut pushed = Vec::new();
        while let Ok(line) = rx.try_recv() {
            let Event::Deliver { ids, .. } = serde_json::from_str(&line).unwrap();
            pushed.extend(ids);
        }
        assert_eq!(pushed.len(), 2);
        // The server finds it can't after all: unread again, and not pushed through it any more.
        let key = "claude-code:a".to_string();
        d.push_failed(&key, &pushed);
        {
            let g = d.inner.lock().unwrap();
            assert!(g.in_flight.is_empty());
            assert!(!g.live[&key].mcp_push);
        }
        let unread: Vec<String> = d.inner.lock().unwrap().pending(&to).unwrap().into_iter().map(|m| m.body).collect();
        assert_eq!(unread, ["one", "two"]);
        let r = send("three").await.unwrap();
        assert_eq!((r.recipients[0].state.as_str(), rx.try_recv().is_err()), ("queued", true));
    }

    #[tokio::test]
    async fn a_codex_session_has_one_turn_watch_and_it_ends_once_its_wake_mail_is_read() {
        let d = Arc::new(super::super::test_daemon(crate::config::Config::default()));
        d.register(Some(1), codex("codex:1"), crate::git::GitInfo::default()).unwrap();
        let reg = SessionReg { cwd: "/work/web".into(), ..codex("codex:2") };
        let to = d.register(Some(2), reg, crate::git::GitInfo::default()).unwrap().address;
        let send = |body: &'static str, wake| d.send("codex:1".into(), &to, body, None, wake, false, None, Vec::new());
        send("fyi", false).await.unwrap();
        send("wake", true).await.unwrap();
        // Its turn runs.
        let rollout = std::env::temp_dir().join(format!("reason-network-watch-{}.jsonl", Ulid::generate()));
        std::fs::write(&rollout, "{\"type\":\"event_msg\",\"payload\":{\"type\":\"task_started\"}}\n").unwrap();
        d.inner.lock().unwrap().live.get_mut("codex:2").unwrap().transcript = Some(rollout.clone());

        let tasks = || tokio::runtime::Handle::current().metrics().num_alive_tasks();
        let watching = || d.inner.lock().unwrap().codex_watch.contains("codex:2");
        let before = tasks();
        {
            let mut g = d.inner.lock().unwrap();
            d.watch_codex_turn(&mut g, "codex:2");
            d.watch_codex_turn(&mut g, "codex:2");
        }
        assert_eq!(tasks(), before + 1, "more mail for the turn starts no second watch");
        tokio::time::sleep(CODEX_TURN_POLL + Duration::from_millis(500)).await;
        assert!(watching(), "watching while wake mail waits and the turn runs");
        // A hook took the wake mail; the FYI mail is still unread, and keeps no watch going.
        let wake: Vec<String> = {
            let g = d.inner.lock().unwrap();
            g.store.unread(&to).unwrap().into_iter().filter(|m| m.wake).map(|m| m.id).collect()
        };
        d.inner.lock().unwrap().store.mark_read(&wake, util::now_ms()).unwrap();
        tokio::time::sleep(CODEX_TURN_POLL + Duration::from_millis(500)).await;
        assert!(!watching(), "the watch ended");
        assert!(tasks() <= before, "…and its task with it");
        let _ = std::fs::remove_file(&rollout);
    }

    #[test]
    fn a_peers_message_id_is_a_ulid_as_written() {
        let msg = |id: &str| Message {
            id: id.into(),
            from: "bob/api".into(),
            from_agent: None,
            from_repo: None,
            to: "alex/web".into(),
            via: None,
            reply_to: None,
            body: "hi".into(),
            wake: true,
            notify: false,
            sent_at: 0,
            approval: None,
            files: Vec::new(),
        };
        let id = Ulid::generate().to_string();
        assert!(clean(msg(&id)).is_ok());
        for bad in [id.to_lowercase(), "CON".into(), "01ALICEMSG".into(), format!("{id}0"), String::new()] {
            assert!(clean(msg(&bad)).is_err(), "{bad}");
        }
    }

    fn approval(asker: &str, approver: &str) -> Approval {
        Approval {
            about: "01REQ".into(),
            asker: asker.into(),
            approver: approver.into(),
            approved: true,
            question: "Rename it?".into(),
            request: "please rename billing".into(),
            note: String::new(),
            at: 1,
        }
    }

    #[test]
    fn an_approval_stands_only_from_its_approvers_machine_to_the_session_that_asked() {
        let (bob, mallory) = (SecretKey::generate(), SecretKey::generate());
        let real = Signed::new(approval("alice/api", "bob"), &bob, "acme", "approval");
        assert!(approval_holds(&real, "acme", &bob.public(), "bob", "alice/api"));
        // Passed on by another machine; claimed for bob by another person's machine; to another session; another team.
        assert!(!approval_holds(&real, "acme", &mallory.public(), "mallory", "alice/api"));
        let claimed = Signed::new(approval("alice/api", "bob"), &mallory, "acme", "approval");
        assert!(!approval_holds(&claimed, "acme", &mallory.public(), "mallory", "alice/api"));
        assert!(!approval_holds(&real, "acme", &bob.public(), "bob", "alice/other"));
        assert!(!approval_holds(&real, "other", &bob.public(), "bob", "alice/api"));
        // Changed after it was signed, or too big.
        let mut changed = real.clone();
        changed.body.approved = false;
        assert!(!approval_holds(&changed, "acme", &bob.public(), "bob", "alice/api"));
        // A full-size answer in any script stands; one bigger than the sender would make doesn't.
        let mut cjk = approval("alice/api", "bob");
        (cjk.request, cjk.question, cjk.note) = ("请".repeat(501), "吗".repeat(401), "好".repeat(500));
        assert!(approval_holds(&Signed::new(cjk, &bob, "acme", "approval"), "acme", &bob.public(), "bob", "alice/api"));
        let mut big = approval("alice/api", "bob");
        big.note = "x".repeat(3000);
        let big = Signed::new(big, &bob, "acme", "approval");
        assert!(!approval_holds(&big, "acme", &bob.public(), "bob", "alice/api"));
    }

    #[test]
    fn an_older_engine_gets_the_files_in_the_text_or_nothing() {
        let msg = |content: &str| Message {
            id: "01M".into(),
            from: "alex/web".into(),
            from_agent: None,
            from_repo: None,
            to: "bob/api".into(),
            via: None,
            reply_to: None,
            body: "the config".into(),
            wake: true,
            notify: false,
            sent_at: 0,
            approval: None,
            files: vec![Attachment { name: "app.toml".into(), content: content.into(), path: None }],
        };
        // An engine that takes files gets them as they are.
        assert_eq!(for_machine(msg("port = 1"), true).unwrap().files.len(), 1);
        // One that doesn't: written out in the text, as nothing it doesn't know would be dropped.
        let sent = for_machine(msg("port = 1"), false).unwrap();
        assert!(sent.files.is_empty());
        assert!(sent.body.starts_with("the config\n\n(bob/api runs an older Reason Network"), "{}", sent.body);
        assert!(sent.body.ends_with("app.toml:\n```\nport = 1\n```"), "{}", sent.body);
        // Too much to write out: not sent, and the sender is told why.
        let e = for_machine(msg(&"x".repeat(MAX_BODY)), false).unwrap_err();
        assert_eq!(e, "bob/api needs to update Reason Network to receive files");
        // Nothing to carry: as it is.
        let mut plain = msg("");
        plain.files.clear();
        assert_eq!(for_machine(plain, false).unwrap().body, "the config");
        // What an older engine reads of a message with files: the message, without them (hence the above).
        #[derive(Deserialize)]
        struct Older {
            body: String,
        }
        let wire = serde_json::to_string(&msg("port = 1")).unwrap();
        assert_eq!(serde_json::from_str::<Older>(&wire).unwrap().body, "the config");
    }

    /// A daemon for alex, with bob's machine on the team and a session here. Returns it, bob's key and the session.
    fn with_teammate() -> (Arc<Daemon>, SecretKey, String) {
        with_inbound_policy(Policy::Accept)
    }

    fn with_inbound_policy(policy: Policy) -> (Arc<Daemon>, SecretKey, String) {
        let cfg = crate::config::Config {
            person: Some("alex".into()),
            inbound: crate::config::Inbound { default: policy, ..Default::default() },
            ..Default::default()
        };
        let d = Arc::new(super::super::test_daemon(cfg));
        let bob = SecretKey::generate();
        let mut team = TeamState::found("acme", &d.person, &d.machine, &d.key);
        team.put_member(&d.key, bob.public(), "bob", "xps", true);
        d.inner.lock().unwrap().team = Some(team);
        let to = d.register(Some(1), codex("codex:1"), crate::git::GitInfo::default()).unwrap().address;
        (d, bob, to)
    }

    fn from_bob(to: &str, body: String, files: Vec<Attachment>) -> Message {
        Message {
            id: Ulid::generate().to_string(),
            from: "bob/web".into(),
            from_agent: None,
            from_repo: None,
            to: to.into(),
            via: None,
            reply_to: None,
            body,
            wake: false,
            notify: false,
            sent_at: 0,
            approval: None,
            files,
        }
    }

    #[tokio::test]
    async fn held_mail_reaches_the_replacement_only_after_approval() {
        let (d, bob, address) = with_inbound_policy(Policy::Hold);
        let name = gone(&d, "codex:1", 0);
        assert!(d.inner.lock().unwrap().store.session_by_name(&name).unwrap().unwrap().kept());
        let msg = from_bob(&address, "for review".into(), vec![]);
        let id = msg.id.clone();
        assert_eq!(d.receive(bob.public(), msg).unwrap().0, "held");

        let key = "gemini:new";
        d.register(Some(2), gemini(key), crate::git::GitInfo::default()).unwrap();
        let req = Request::SetStatus { key: key.into(), doing: None, name: Some(name), reclaim: true };
        let reply = d.handle(2, req).await.unwrap();
        assert_eq!(reply["address"], address);
        assert_eq!(reply["unread"], 0);
        assert!(d.inbox(key.into(), 0, false).await.unwrap().messages.is_empty());
        assert_eq!(d.settle(std::slice::from_ref(&id), true).unwrap(), 1);
        let inbox = d.inbox(key.into(), 0, false).await.unwrap();
        assert_eq!(inbox.messages.into_iter().map(|m| m.id).collect::<Vec<_>>(), [id]);
    }

    /// Takes `msg` from bob's machine: its error, if refused, after checking nothing of it was kept.
    fn refused(d: &Arc<Daemon>, bob: &SecretKey, to: &str, msg: Message) -> String {
        let id = msg.id.clone();
        let e = d.receive(bob.public(), msg).expect_err("refused").to_string();
        let g = d.inner.lock().unwrap();
        assert!(!g.store.has(&id).unwrap() && g.store.unread(to).unwrap().is_empty(), "kept: {e}");
        e
    }

    #[test]
    fn a_teammates_message_is_held_to_the_size_limit_it_was_sent_under() {
        let (d, bob, to) = with_teammate();
        // Past the limit (an engine changed to skip its own check): refused, and none of it kept or shown.
        let e = refused(&d, &bob, &to, from_bob(&to, "x".repeat(MAX_BODY + 1), Vec::new()));
        assert_eq!(e, "message is 65 KB; the limit is 64 KB (send a small text file with `files`, or a link)");
        let e = refused(&d, &bob, &to, from_bob(&to, "x".repeat(4 << 20), Vec::new()));
        assert!(e.starts_with("message is 4096 KB; the limit is 64 KB"), "{e}");
        // At the limit, as an honest engine may send it: taken as before.
        let (state, _) = d.receive(bob.public(), from_bob(&to, "x".repeat(MAX_BODY), Vec::new())).unwrap();
        assert_eq!(state, "queued");
        let got = d.inner.lock().unwrap().store.unread(&to).unwrap();
        assert_eq!(got.iter().map(|m| m.body.len()).collect::<Vec<_>>(), [MAX_BODY]);
    }

    #[test]
    fn a_teammates_files_are_held_to_the_limits_they_were_sent_under() {
        use files::{MAX_FILE, MAX_FILES, MAX_TOTAL};
        let (d, bob, to) = with_teammate();
        let file =
            |i: usize, bytes: usize| Attachment { name: format!("{i}.txt"), content: "x".repeat(bytes), path: None };
        let msg = |files: Vec<Attachment>| from_bob(&to, "the logs".into(), files);
        let e = refused(&d, &bob, &to, msg((0..=MAX_FILES).map(|i| file(i, 1)).collect()));
        assert_eq!(e, format!("{} files; a message carries at most {MAX_FILES}", MAX_FILES + 1));
        let e = refused(&d, &bob, &to, msg(vec![file(0, MAX_FILE + 1)]));
        assert!(e.starts_with("0.txt is 257 KB; a file can be at most 256 KB"), "{e}");
        let e = refused(&d, &bob, &to, msg(vec![file(0, MAX_FILE), file(1, MAX_FILE), file(2, 1)]));
        assert!(e.starts_with("the files come to more than 512 KB"), "{e}");
        // The most an honest engine sends in one message: the most text, the most files, as many bytes as files carry.
        let mut most: Vec<Attachment> = (0..MAX_FILES - 2).map(|i| file(i, 0)).collect();
        most.extend([file(8, MAX_FILE), file(9, MAX_TOTAL - MAX_FILE)]);
        let (state, _) = d.receive(bob.public(), from_bob(&to, "x".repeat(MAX_BODY), most)).unwrap();
        assert_eq!(state, "queued");
        let got = d.inner.lock().unwrap().store.unread(&to).unwrap();
        assert_eq!((got.len(), got[0].body.len(), got[0].files.len()), (1, MAX_BODY, MAX_FILES));
    }

    #[test]
    fn a_message_this_machine_cant_store_is_asked_again_not_refused() {
        let (d, db, home) = disk_daemon();
        let bob = SecretKey::generate();
        let mut team = TeamState::found("acme", &d.person, &d.machine, &d.key);
        team.put_member(&d.key, bob.public(), "bob", "xps", true);
        d.inner.lock().unwrap().team = Some(team);
        let to = d.register(Some(1), codex("codex:1"), crate::git::GitInfo::default()).unwrap().address;
        let unread = || d.inner.lock().unwrap().store.unread(&to).unwrap().len();

        // A file where the inbox folder should be, as a full or a locked disk would leave it: the files can't be saved.
        std::fs::write(home.join("inbox"), "").unwrap();
        let file = Attachment { name: "a.md".into(), content: "x".into(), path: None };
        let msg = from_bob(&to, "the logs".into(), vec![file]);
        let (state, note) = d.receive(bob.public(), msg.clone()).unwrap();
        assert_eq!(state, "retry", "{note}");
        assert!(note.contains("retrying later"), "{note}");
        assert_eq!(unread(), 0);
        // The sender's machine keeps it and sends it again, as it does at its next flush: taken once the disk works.
        std::fs::remove_file(home.join("inbox")).unwrap();
        assert_eq!(d.receive(bob.public(), msg).unwrap().0, "queued");
        assert_eq!(unread(), 1);

        // The same when the database fails, whatever the message carries.
        db.execute_batch("ALTER TABLE messages RENAME TO messages_away").unwrap();
        let text = from_bob(&to, "the logs, again".into(), Vec::new());
        assert_eq!(d.receive(bob.public(), text.clone()).unwrap().0, "retry");
        db.execute_batch("ALTER TABLE messages_away RENAME TO messages").unwrap();
        assert_eq!(d.receive(bob.public(), text).unwrap().0, "queued");
        assert_eq!(unread(), 2);
        drop(db);
        let _ = std::fs::remove_dir_all(home);
    }
}
