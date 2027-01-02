//! The per-machine daemon: knows the live sessions here, talks to teammates' daemons, routes messages, keeps
//! mailboxes. Split by concern: `sessions` (who is running here), `directory` (who is where, and resolving
//! addresses), `mail` (sending, receiving, delivering), `teamops` (membership and the network).

pub(crate) mod anchor;
mod antigravity;
mod ask;
mod diagnostics;
mod directory;
mod door;
mod mail;
mod notify;
mod reason;
pub mod runtime;
mod sessions;
mod teamops;
pub(crate) mod update;

pub use teamops::REMOVED;

pub use teamops::Refused;

use crate::{
    config::Config,
    git::{self, GitInfo},
    ipc,
    net::Net,
    paths,
    proto::*,
    store::Store,
    team::TeamState,
    util,
};
use anyhow::{Result, anyhow};
use iroh::SecretKey;
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    sync::{Arc, Mutex, RwLock},
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    sync::{Notify, mpsc},
};

const GIT_TTL: Duration = Duration::from_secs(30);
pub(crate) const MAX_WAIT: u64 = 600;

/// Runs the daemon. Only one runs per state folder (`REASON_NETWORK_HOME`): a second one exits, or with `service` waits its turn.
pub async fn run(service: bool) -> Result<()> {
    // Windows runs what starts at logon in a console window of its own: carry on in a hidden process instead.
    #[cfg(windows)]
    if service && std::io::IsTerminal::is_terminal(&std::io::stderr()) {
        crate::client::start_daemon(true)?;
        return Ok(());
    }
    #[cfg(unix)]
    util::raise_open_files();
    paths::ensure_home()?;
    let lock = tokio::task::spawn_blocking(move || util::lock(&paths::lock(), service)).await??;
    let Some(_lock) = lock else {
        log("another daemon is already running");
        return Ok(());
    };
    // Before anything is served: once the service has moved, this daemon ends and the new one takes over.
    #[cfg(target_os = "macos")]
    if service {
        crate::migrate::move_service(log).await;
    }
    let mut listener = ipc::Listener::bind()?;
    let daemon = Arc::new(Daemon::open()?);
    if daemon.cfg.debug_log {
        daemon.known_to_debug_log(daemon.team_state().as_ref());
        match crate::debuglog::start() {
            Ok(()) => log(&format!("debug log on: {}", crate::debuglog::path().display())),
            Err(e) => log(&format!("debug log not started: {e}")),
        }
    }
    log(&format!("listening on {} as {}@{}", paths::socket().display(), daemon.person, daemon.machine));
    daemon.tell_removed();
    if daemon.team_state().is_some()
        && let Err(e) = daemon.start_net().await
    {
        log(&format!("network not started: {e:#}"));
    }
    // Normally the service's daemon; a daemon started some other way stands in for it while it runs.
    if daemon.cfg.tray() && (service || crate::setup::service_installed()) {
        tokio::spawn(tray());
    }
    if daemon.cfg.reason {
        tokio::spawn(daemon.clone().reason_loop());
    }
    if crate::managed() {
        tokio::spawn(daemon.clone().relay_loop());
    }
    tokio::spawn(daemon.clone().notices_loop());
    tokio::spawn(crate::migrate::run(log));
    tokio::spawn(daemon.clone().relays_loop());
    if update::allowed(daemon.cfg.auto_update, daemon.team_state().is_some()) {
        tokio::spawn(daemon.clone().update_loop());
    }
    loop {
        match listener.accept().await {
            Ok(stream) => {
                tokio::spawn(daemon.clone().serve(stream));
            }
            // Out of file handles, say: that client is turned away, but the daemon (and every live session, wait and
            // handoff it holds) carries on.
            Err(e) => {
                log(&format!("a local connection couldn't be accepted: {e}"));
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
        }
    }
}

/// Keeps the menu bar icon up while we run. It exits 0 when the user hides it, and on its own when we exit.
async fn tray() {
    let Ok(exe) = util::current_exe() else { return };
    for _ in 0..5 {
        match util::no_window(tokio::process::Command::new(&exe))
            .arg("tray")
            .stdin(std::process::Stdio::null())
            .status()
            .await
        {
            Ok(st) if st.success() => return,
            Ok(st) => log(&format!("menu bar icon exited ({st}); restarting it")),
            Err(e) => return log(&format!("menu bar icon not started: {e}")),
        }
        tokio::time::sleep(Duration::from_secs(5)).await;
    }
}

/// The answer to a request this daemon can't read (from a newer client, say): under its id when that much reads, so
/// the caller gets it rather than waiting.
fn bad_request(line: &str, e: serde_json::Error) -> Reply {
    let id = serde_json::from_str::<Value>(line).ok().and_then(|v| v.get("id")?.as_u64()).unwrap_or(0);
    Reply::err(id, anyhow!("bad request: {e}"))
}

fn log(msg: &str) {
    eprintln!("[{}] {msg}", util::now_ms());
}

pub struct Daemon {
    usage: crate::usage::Usage,
    person: String,
    machine: String,
    cfg: Config,
    key: SecretKey,
    inner: Mutex<Inner>,
    /// Woken on every new message, for `Inbox` long-polls.
    arrived: Notify,
    git_cache: Mutex<HashMap<String, GitSeen>>,
    net: RwLock<Option<Arc<Net>>>,
    /// Held while the network starts, stops or is swapped, and while an invite is made: one at a time, so two networks
    /// never run on this machine's key, and an invite isn't made on one that is going away.
    net_lock: tokio::sync::Mutex<()>,
    /// Held while joining a team, which can wait minutes for someone's yes: one join at a time. Whether one succeeded.
    joining: tokio::sync::Mutex<bool>,
    /// Recent message times per sender, for the rate limit.
    rate: Mutex<HashMap<String, VecDeque<Instant>>>,
    /// When a notification from each sender was last shown here.
    shown: Mutex<HashMap<String, Instant>>,
    /// Each session's `ask_user` question that is up, with its answer once there is one.
    asks: Mutex<HashMap<String, ask::Asking>>,
    /// Who asks to join the team, and what this machine's person said.
    door: Mutex<door::Door>,
    /// Until this deadline, sessions that were live before startup get time to register again.
    startup_grace_ends: Instant,
    /// Held once more by each request whose reply isn't written yet: a restart waits for those (see `replies_out`).
    replies: Arc<()>,
    /// Whether the log says presence names only some of the names kept here.
    capped: std::sync::atomic::AtomicBool,
    /// Set once this daemon is on its way out to start again (`restart_soon`).
    restarting: std::sync::atomic::AtomicBool,
    /// Until when Reason sessions are listed without `--fields`, which the installed `reason` refused.
    plain_until: Mutex<Option<Instant>>,
    /// When the CLI's relay last said what it found when it listed the Reason sessions.
    relay_listed: Mutex<Option<Instant>>,
    /// Agent CLIs a test runs in place of the ones on this machine.
    #[cfg(test)]
    fake_bins: Mutex<HashMap<&'static str, std::path::PathBuf>>,
    /// What `answer_held` told teammates' machines: (machine, message, state).
    #[cfg(test)]
    told: Mutex<Vec<(String, String, String)>>,
}

struct Inner {
    store: Store,
    live: HashMap<String, Live>,
    /// During startup, only a conversation seen live by this daemon can be known to have left.
    seen_since_start: HashSet<String>,
    conns: HashMap<u64, mpsc::UnboundedSender<String>>,
    antigravity_conn: Option<u64>,
    /// Connections of `mcp --no-register` servers, each with the agent process it serves once it has said: the
    /// sessions they register, and that process's, are unlisted (see `Live::unlisted`).
    unlisted_conns: HashMap<u64, Option<u32>>,
    next_conn: u64,
    team: Option<TeamState>,
    /// Messages handed to a push channel or a hook and not yet confirmed; hidden from inbox and hooks meanwhile.
    in_flight: HashMap<String, Instant>,
    /// Sessions waiting in `check_inbox` right now (they get new mail there instead of a push).
    polling: HashMap<String, usize>,
    /// The pushes that started a finished Reason session in the last day, by its key: when, and a message each carried
    /// (see `Daemon::starts`).
    starts: HashMap<String, Vec<(i64, String)>>,
    /// The team the CLI's relay last said is the network of the workspace it is signed in to. Only it can tell.
    workspace_team: Option<String>,
    /// When this machine's agents sent each other session a message lately, per (from, to) (see `count_pair`).
    pairs: HashMap<(String, String), VecDeque<Instant>>,
    /// When the inbox folder was last swept of files no longer kept (ms).
    swept: i64,
    /// Teammates' files taken in the last hour, for the quota.
    quota: crate::files::Quota,
    /// Sessions whose hooks say they are in a folder that is off: whether each is mid-turn, and when it last said.
    off: HashMap<String, (bool, i64)>,
    /// Codex sessions whose wake mail waits for a hook of the turn they are in, watched for that turn ending first.
    codex_watch: HashSet<String>,
    /// Codex sessions whose last `codex queue` failed: while they are offline, their mail waits for their hooks, until
    /// their next SessionStart or a `codex queue` that works.
    codex_failed: HashSet<String>,
    /// Some mail kept from before notices doesn't say which machine it came from yet (see `find_sources`).
    sourceless: bool,
}

/// A session running on this machine.
struct Live {
    through_reason: Option<bool>,
    reg: SessionReg,
    name: String,
    /// The client connection (`reason network mcp`) that owns it; `None` for sessions known only through hooks.
    conn: Option<u64>,
    git: GitInfo,
    doing: Option<String>,
    since: i64,
    /// From hooks: `busy`/`idle` and when it changed.
    status: Option<(String, i64)>,
    last_hook: Option<i64>,
    /// A Reason session that has replied and waits for its next message, each of which starts a paid turn in the cloud.
    /// It is idle to the agents here, in no group and in no other list, and teammates' machines hear its name only, as
    /// an `unlisted` one's.
    finished: bool,
    /// The rollouts a Codex session's hooks named since they last said it is busy (its own and its subagents', whose
    /// hooks run as its own), and how far each was read at the last such hook. No Stop hook runs when a turn fails or
    /// is interrupted, nor for an internal subagent: the session is idle once each of these records a turn's end
    /// after that (see `end_codex_turns`).
    busy_turns: Vec<(std::path::PathBuf, u64)>,
    /// Its push channel failed (e.g. `codex queue`); stick to hooks from now on.
    push_failed: bool,
    /// The agent's transcript (from its hooks), which says what the session is doing.
    transcript: Option<std::path::PathBuf>,
    /// A push that failed is retried from this time on, after waiting this long (doubling up to 30 min).
    retry: Option<(Instant, Duration)>,
    /// Bumped to end this session's `check_inbox` wait (its client gave up on it).
    stop_gen: u64,
    /// Its MCP connection pushes into it (it registered as `push`, knowing the agent's inbox). Claude Code's only.
    mcp_push: bool,
    /// One of the person's own mailboxes: `terminal`, or a name they gave with `listen --as`. Kept for good.
    mailbox: bool,
    /// It could be reached beyond its own hooks: an MCP server connected for it or attached a call to it, a push channel
    /// delivers into it (Claude Code's inbox, `codex queue`, the opencode and pi plugins, Reason), or it is one of the
    /// person's own mailboxes. Only such a session keeps its name while offline: a run only its hooks ever saw (a
    /// one-shot or headless run without Reason Network's tools) was never reachable, and won't be.
    attached: bool,
    /// The `CODEX_HOME` a Codex session's hooks run with; `None` for the default home (and other agents).
    codex_home: Option<String>,
    /// Its hooks have already said who it is on Reason Network (Antigravity hooks run before every invocation).
    introduced: bool,
    /// The default name it went by before its conversation's title named it, which it was told at its start: that
    /// name is still its own (no other session takes it) and mail to it comes here. Remembered with the session
    /// (`Store::set_former`), so it stays so after a restart and while the session is offline, until it is forgotten.
    former: Option<String>,
    /// Its hooks have told it the name it goes by now, in place of `former`.
    told_renamed: bool,
    /// Its MCP server runs with `--no-register`: a session like any other, but in no directory. Not in `who` here,
    /// in no group, and teammates' machines hear its name only (as an offline session's), so mail to it still finds
    /// it. The mark is kept with the session for as long as it is remembered, so it holds when its hooks bring it
    /// back; a server without the flag that registers or finds it lists it again.
    unlisted: bool,
    /// How mail wakes it while idle, if it is a conversation of Antigravity's CLI.
    cli: antigravity::Cli,
}

pub fn load_key() -> Result<SecretKey> {
    load_key_at(&paths::home().join("machine.key"))
}

/// The key in `path`; a new one, kept there, only when there is no such file yet. A file that is there but can't be
/// read (held by a scanner for a moment, a permission) is an error and is left as it is: a new key in its place would
/// make this a different machine, one that no team knows. The key is its owner's alone to read (mode 0600; on Windows,
/// as the profile folder it is in): from the moment it is made, and one found readable by others is made so where it
/// can be.
fn load_key_at(path: &std::path::Path) -> Result<SecretKey> {
    load_key_with(path, keep_private)
}

/// Makes a key that others on this computer can read its owner's alone.
#[cfg(unix)]
fn keep_private(key: &std::path::Path) -> std::io::Result<()> {
    if std::os::unix::fs::MetadataExt::mode(&std::fs::metadata(key)?) & 0o077 != 0 {
        util::chmod(key, 0o600)?;
    }
    Ok(())
}

#[cfg(not(unix))]
fn keep_private(_: &std::path::Path) -> std::io::Result<()> {
    Ok(())
}

/// `load_key_at`, given what makes a key private: that can fail, and a test makes it.
fn load_key_with(
    path: &std::path::Path,
    keep_private: impl Fn(&std::path::Path) -> std::io::Result<()>,
) -> Result<SecretKey> {
    match std::fs::read(path) {
        Ok(bytes) => {
            let arr: [u8; 32] = bytes.as_slice().try_into().map_err(|_| anyhow!("{} is corrupt", path.display()))?;
            // Where it can't be (the key is mounted read-only, or is another user's file, as for a bot), it is used
            // as it is, as it was before keys were made private.
            if let Err(e) = keep_private(path) {
                log(&format!("{} may be readable by others, and couldn't be made private: {e}", path.display()));
            }
            return Ok(SecretKey::from_bytes(&arr));
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(anyhow!("can't read {}: {e}", path.display())),
    }
    let key = SecretKey::generate();
    let mut new = std::fs::OpenOptions::new();
    new.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut new, 0o600);
    std::io::Write::write_all(&mut new.open(path)?, &key.to_bytes())?;
    Ok(key)
}

impl Daemon {
    pub(crate) fn usage_transport(&self, metric: &'static str, relay: bool, rtt: u64) {
        let mut dims = crate::usage::Dimensions { locality: "remote".into(), ..Default::default() };
        if metric == "path_changed" {
            dims.transport = if relay { "relay" } else { "direct" }.into();
        }
        self.usage.count(metric, dims.clone(), 1);
        if rtt > 0 {
            dims.bucket = crate::usage::duration(rtt).into();
            self.usage.count("rtt_ms", dims, 1);
        }
    }
    fn open() -> Result<Self> {
        let cfg = Config::load();
        if let Some(warning) = cfg.warning() {
            log(&warning);
        }
        let mut daemon = Self::with(cfg, Store::open(&paths::db(), paths::inbox())?, load_key()?)?;
        if let Some(note) = daemon.unused_machine_name() {
            log(&note);
        }
        daemon.usage = crate::usage::Usage::open(paths::home().join("usage.sqlite"));
        Ok(daemon)
    }

    /// What the log says when the config file names this machine and its team calls it something else: in a team the
    /// roster's name stands (see `with`), so the setting does nothing until this machine leaves and joins again.
    fn unused_machine_name(&self) -> Option<String> {
        let set = self.cfg.machine.as_deref().map(util::slug).filter(|n| !n.is_empty())?;
        let inner = self.inner.lock().unwrap();
        let member = inner.team.as_ref()?.member(&self.key.public())?;
        (member.machine != set).then(|| {
            format!(
                "`machine` in config.toml ({set}) is not used: this machine is in a team as {}, and a team's name for a \
                 machine stands. To change it, run `{} leave` and join again",
                member.machine,
                crate::CLI
            )
        })
    }

    fn with(cfg: Config, store: Store, key: SecretKey) -> Result<Self> {
        let team: Option<TeamState> =
            store.get("team")?.and_then(|s| serde_json::from_str(&s).ok()).map(TeamState::without_odd_names);
        // In a team, who we are is what the signed roster says, whatever the config file says.
        let member = team.as_ref().and_then(|t| t.member(&key.public()));
        let daemon = Daemon {
            usage: Default::default(),
            person: member.as_ref().map_or_else(|| cfg.person(), |m| m.person.clone()),
            machine: member.map_or_else(|| util::hostname(cfg.machine.as_deref()), |m| m.machine),
            key,
            cfg,
            inner: Mutex::new(Inner {
                store,
                live: HashMap::new(),
                seen_since_start: HashSet::new(),
                conns: HashMap::new(),
                antigravity_conn: None,
                unlisted_conns: HashMap::new(),
                next_conn: 0,
                team,
                in_flight: HashMap::new(),
                polling: HashMap::new(),
                pairs: HashMap::new(),
                starts: HashMap::new(),
                workspace_team: None,
                swept: 0,
                quota: Default::default(),
                off: HashMap::new(),
                codex_watch: HashSet::new(),
                codex_failed: HashSet::new(),
                sourceless: false,
            }),
            arrived: Notify::new(),
            git_cache: Mutex::new(HashMap::new()),
            net: RwLock::new(None),
            net_lock: tokio::sync::Mutex::new(()),
            joining: tokio::sync::Mutex::new(false),
            rate: Mutex::new(HashMap::new()),
            shown: Mutex::new(HashMap::new()),
            asks: Mutex::new(HashMap::new()),
            door: Default::default(),
            startup_grace_ends: Instant::now() + sessions::startup_grace(),
            plain_until: Mutex::new(None),
            replies: Default::default(),
            relay_listed: Mutex::new(None),
            capped: Default::default(),
            restarting: Default::default(),
            #[cfg(test)]
            fake_bins: Default::default(),
            #[cfg(test)]
            told: Default::default(),
        };
        if let Err(e) = daemon.find_sources(&mut daemon.inner.lock().unwrap()) {
            log(&format!("finding where mail from before notices came from: {e:#}"));
        }
        Ok(daemon)
    }

    /// The agent's own CLI `bin` on this machine. In a test only its fake: never the CLI of whoever runs the tests.
    fn agent_bin(&self, bin: &str) -> Option<std::path::PathBuf> {
        #[cfg(test)]
        return self.fake_bins.lock().unwrap().get(bin).cloned();
        #[cfg(not(test))]
        crate::agent::find_bin(bin)
    }

    fn addr(&self, name: &str) -> String {
        format!("{}/{name}", self.person)
    }

    /// A session, as the log names it: by its address. Its key carries its agent's session id, which stays out of it.
    fn logged(&self, g: &Inner, key: &str) -> String {
        g.live.get(key).map_or_else(|| "a session that has gone".into(), |l| self.addr(&l.name))
    }

    fn net(&self) -> Option<Arc<Net>> {
        self.net.read().unwrap().clone()
    }

    /// A session here came or went: teammates hear about it right away.
    fn presence_changed(&self) {
        if let Some(net) = self.net() {
            net.presence_changed();
        }
    }

    async fn serve(self: Arc<Self>, stream: ipc::Accepted) {
        let (rd, wr) = tokio::io::split(stream);
        let wr = Arc::new(tokio::sync::Mutex::new(wr));
        let (tx, mut rx) = mpsc::unbounded_channel::<String>();
        let conn = {
            let mut g = self.inner.lock().unwrap();
            g.next_conn += 1;
            let id = g.next_conn;
            g.conns.insert(id, tx.clone());
            id
        };
        let out = wr.clone();
        let writer = tokio::spawn(async move {
            while let Some(mut line) = rx.recv().await {
                line.push('\n');
                if out.lock().await.write_all(line.as_bytes()).await.is_err() {
                    break;
                }
            }
        });
        let mut lines = BufReader::new(rd).lines();
        // Inbox long-polls end with their connection; anything else finishes (a half-done `leave` would not).
        let mut waits = tokio::task::JoinSet::new();
        while let Ok(Some(line)) = lines.next_line().await {
            while waits.try_join_next().is_some() {}
            let f = match serde_json::from_str::<Frame<Request>>(&line) {
                Ok(f) => f,
                Err(e) => {
                    let _ = tx.send(serde_json::to_string(&bad_request(&line, e)).expect("reply serializes"));
                    continue;
                }
            };
            let wait = matches!(f.body, Request::Inbox { .. } | Request::Ask { .. });
            let (this, wr) = (self.clone(), wr.clone());
            let owed = (!wait).then(|| self.replies.clone());
            // Each request runs on its own task: an inbox long-poll must not block the connection.
            let task = async move {
                let reply = match this.handle(conn, f.body).await {
                    Ok(v) => Reply::ok(f.id, v),
                    Err(e) => Reply::err(f.id, e),
                };
                let line = serde_json::to_string(&reply).expect("reply serializes") + "\n";
                let _ = wr.lock().await.write_all(line.as_bytes()).await;
                drop(owed);
            };
            if wait {
                waits.spawn(task);
            } else {
                tokio::spawn(task);
            }
        }
        waits.abort_all();
        self.drop_conn(conn);
        writer.abort();
    }

    async fn handle(self: &Arc<Self>, conn: u64, req: Request) -> Result<Value> {
        let operation = match &req {
            Request::Who { .. } => Some("who"),
            Request::Send { .. } => Some("send"),
            Request::Inbox { .. } => Some("inbox"),
            Request::Ask { .. } => Some("ask"),
            _ => None,
        };
        if let Some(operation) = operation {
            self.usage.count("tool", crate::usage::Dimensions { bucket: operation.into(), ..Default::default() }, 1);
        }
        Ok(match req {
            Request::Register { session } => {
                let git = self.git(&session.cwd).await;
                json!(self.register(Some(conn), session, git)?)
            }
            Request::SetStatus { key, doing, name, reclaim } => {
                let rename = if reclaim { sessions::Rename::Explicit } else { sessions::Rename::Automatic };
                let (r, reclaimed) = self.set_status_quiet(&key, doing, name, rename)?;
                if reclaimed {
                    let mut g = self.inner.lock().unwrap();
                    // A hook may have read the mail, or the owner changed, since the rename released the lock.
                    if g.live.get(&key).is_some_and(|l| l.name == r.name) {
                        let wake: Vec<_> = g.pending(&r.address)?.into_iter().filter(|m| m.wake).collect();
                        if !wake.is_empty() {
                            self.deliver(&mut g, &key, wake, true);
                        }
                    }
                }
                json!(r)
            }
            Request::Who { me, filter, all } => json!(self.who(me, filter, all).await?),
            Request::Send { from, to, body, reply_to, wake, notify, files, purpose, idempotency_key } => {
                let dims = crate::usage::Dimensions {
                    bucket: purpose.unwrap_or_else(|| "unknown".into()),
                    ..Default::default()
                };
                self.usage.count("purpose", dims, 1);
                json!(
                    self.send_idempotent(from, &to, &body, reply_to, wake, notify, None, files, idempotency_key)
                        .await?
                )
            }
            Request::Inbox { key, wait_secs, peek } => json!(self.inbox(key, wait_secs.min(MAX_WAIT), peek).await?),
            Request::Unread { key } => json!(self.unread(&key)?),
            Request::Ask { key, question, about, reply } => json!(self.ask(key, question, about, reply).await?),
            Request::StopWaiting { key } => {
                self.stop_waiting(&key).await;
                Value::Null
            }
            Request::Delivered { key, ids } => {
                let mut g = self.inner.lock().unwrap();
                let changed = g.store.mark_read(&ids, util::now_ms())?;
                // Hosted relays acknowledge a handover to a server inbox, not agent consumption.
                let handed_to_agent = g.live.get(&key).is_some_and(|l| l.through_reason == Some(false));
                for id in &changed {
                    if handed_to_agent {
                        self.usage.stage(id, "delivered");
                    }
                }
                for id in &ids {
                    g.in_flight.remove(id);
                }
                if handed_to_agent {
                    g.store.handoff(&changed, util::now_ms())?;
                }
                if let Some(l) = g.live.get_mut(&key) {
                    l.retry = None;
                }
                Value::Null
            }
            Request::PushFailed { key, ids } => {
                self.push_failed(&key, &ids);
                Value::Null
            }
            Request::Hook(h) => json!(self.hook(h).await?),
            Request::Attach { agent, cwd } => {
                let key = self.attach(&agent, &cwd)?;
                self.mark_attached(conn, key.as_deref())?;
                json!(key)
            }
            Request::Unlisted { pid } => {
                self.unlist(conn, pid)?;
                Value::Null
            }
            Request::Linked { agent, pid } => json!(self.linked(&agent, pid)),
            Request::CreateTeam { name, person, relay, proof } => {
                json!(self.create_team(&name, &person, relay, proof).await?)
            }
            Request::Join { ticket, person, switch, proof, introduction } => {
                json!(self.join_team(&ticket, &person, proof, introduction, switch).await?)
            }
            Request::Proof { jws, workspace, team } => {
                json!(self.attach_proof(&jws, workspace.as_deref().zip(team.as_deref()))?)
            }
            Request::Invite { me, hours } => json!(self.invite(me, hours).await?),
            Request::Team => json!(self.team_info()?),
            Request::Usage => {
                let mut report = json!(self.usage.snapshot());
                if report.is_object() {
                    report["health"] = self.diagnostics()?;
                }
                report
            }
            Request::Diagnostics => self.diagnostics()?,
            Request::DeliveryStatus { from, ids } => {
                json!(self.inner.lock().unwrap().store.delivery_status(&from, &ids)?)
            }
            Request::AntigravityAttach => json!(self.attach_antigravity(conn)?),
            Request::AntigravitySession { conversation_id } => {
                let mut g = self.inner.lock().unwrap();
                self.prune(&mut g);
                let key = format!("antigravity:{conversation_id}");
                let key = g.live.get(&key).filter(|l| l.last_hook.is_some()).map(|_| key);
                drop(g);
                self.mark_found(conn, key.as_deref())?;
                json!(key)
            }
            Request::AntigravityRoute { conversation_id, route } => {
                json!(self.route_antigravity(&conversation_id, route)?)
            }
            Request::Link { new } => json!(self.link(new).await?),
            Request::Remove { who } => json!(self.remove(&who)?),
            Request::Leave { force } => json!(self.leave(force).await?),
            Request::SetRelay { url } => json!(self.set_relay(url).await?),
            Request::SetAnchor { machine, trust } => json!(self.set_anchor(&machine, trust)?),
            Request::Held => json!(self.inner.lock().unwrap().store.held()?),
            Request::Settle { ids, release } => json!(self.settle(&ids, release)?),
            Request::Shutdown => {
                self.restart_soon();
                Value::Null
            }
        })
    }

    /// Keeps Reason's relay list fresh, unless the team runs its own relay. A new list applies at the next start.
    async fn relays_loop(self: Arc<Self>) {
        loop {
            if self.team_state().is_none_or(|t| t.relay().is_none()) {
                crate::relays::refresh().await;
            }
            tokio::time::sleep(crate::relays::EVERY).await;
        }
    }

    /// Waits until every reply under way is written, at most `most`.
    async fn replies_out(&self, most: Duration) {
        let end = Instant::now() + most;
        while Arc::strong_count(&self.replies) > 1 && Instant::now() < end {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// Exits shortly (after the reply goes out). The service manager, or the next client, starts a fresh
    /// daemon, which picks up changed config and team state. Once: asked again before it is gone, it does nothing more.
    fn restart_soon(self: &Arc<Self>) {
        if self.restarting.swap(true, std::sync::atomic::Ordering::Relaxed) {
            return;
        }
        let this = self.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(150)).await;
            // On a busy machine a reply can take longer, and a join that worked then ended in "connection closed".
            // Less than the 5 s a command waits for this daemon to go (`wait_exit`).
            this.replies_out(Duration::from_secs(2)).await;
            if let Some(net) = this.net() {
                net.shutdown().await;
            }
            #[cfg(unix)]
            let _ = std::fs::remove_file(paths::socket());
            // Windows has no service manager to bring us back: start the one that takes over once we're gone.
            #[cfg(windows)]
            if crate::setup::service_installed() {
                let _ = crate::client::start_daemon(true);
            }
            crate::debuglog::flush();
            std::process::exit(0);
        });
    }

    async fn git(&self, cwd: &str) -> GitInfo {
        self.git_from(cwd, git::lookup).await
    }

    /// The checkout `cwd` is in, by `lookup` (`git::lookup`, or a test's stand-in), asked once per `GIT_TTL` and by
    /// one caller at a time: the others wait for that answer. When git doesn't answer, the folder keeps what it last did.
    async fn git_from(&self, cwd: &str, lookup: impl FnOnce(&str) -> Option<GitInfo> + Send + 'static) -> GitInfo {
        let turn = {
            let mut cache = self.git_cache.lock().unwrap();
            let seen = cache.entry(cwd.to_string()).or_default();
            if let Some(info) = seen.fresh() {
                return info;
            }
            seen.turn.clone()
        };
        let turn = turn.lock_owned().await;
        // Whoever had the turn before this may have just asked.
        if let Some(info) = self.git_cache.lock().unwrap().get(cwd).and_then(GitSeen::fresh) {
            return info;
        }
        let dir = cwd.to_string();
        // The turn goes with the lookup and comes back with its answer: it lasts until git is done and what it said is
        // kept, and not a moment less if this caller is gone by then.
        let (answer, _turn) = tokio::task::spawn_blocking(move || (lookup(&dir), turn)).await.ok().unzip();
        let mut cache = self.git_cache.lock().unwrap();
        let seen = cache.entry(cwd.to_string()).or_default();
        if seen.took(answer.flatten()) {
            log(&format!(
                "no answer from git in {cwd} (it couldn't be started, or took over {:?}): it keeps the repo and branch last seen there, if any",
                git::BUDGET
            ));
        }
        seen.info.clone()
    }
}

/// What the daemon knows of one folder's checkout.
#[derive(Default)]
struct GitSeen {
    /// Git's last answer here. A lookup git doesn't answer leaves it, so a session keeps its repo and branch while its
    /// folder is slow, and a folder that is slow only sometimes doesn't come and go in presence.
    info: GitInfo,
    /// When git was last asked here, answered or not: not again within `GIT_TTL`.
    asked: Option<Instant>,
    /// Git didn't answer the last time. The log says so once, not at every lookup, until git answers again.
    silent: bool,
    /// Held for the length of a lookup: whoever else wants this folder waits for that answer rather than start git too.
    turn: Arc<tokio::sync::Mutex<()>>,
}

impl GitSeen {
    fn fresh(&self) -> Option<GitInfo> {
        self.asked.is_some_and(|at| at.elapsed() < GIT_TTL).then(|| self.info.clone())
    }

    /// Takes what a lookup came back with. True when git has just stopped answering here, which the log should say.
    fn took(&mut self, answer: Option<GitInfo>) -> bool {
        self.asked = Some(Instant::now());
        let was_silent = std::mem::replace(&mut self.silent, answer.is_none());
        if let Some(info) = answer {
            self.info = info;
        }
        self.silent && !was_silent
    }
}

/// A daemon on an in-memory store, outside any team, with `cfg`.
#[cfg(test)]
pub(crate) fn test_daemon(cfg: Config) -> Daemon {
    let inbox = std::env::temp_dir().join(format!("reason-network-inbox-{}", ulid::Ulid::generate()));
    let store = Store::open(std::path::Path::new(":memory:"), inbox).unwrap();
    Daemon::with(cfg, store, SecretKey::generate()).unwrap()
}

#[cfg(test)]
pub(crate) fn test_anchor_peer(peer: &SecretKey) -> Arc<Daemon> {
    let d = Arc::new(test_daemon(Config { person: Some("alex".into()), ..Default::default() }));
    let mut team = TeamState::found("test", "alex", "local", &d.key);
    team.put_member(&d.key, peer.public(), "alex", "anchor", true);
    team.put_member(&d.key, SecretKey::generate().public(), "bob", "teammate", true);
    team.select_anchor(&d.key, Some(peer.public())).unwrap();
    d.inner.lock().unwrap().team = Some(team);
    d
}

#[cfg(test)]
impl Daemon {
    /// Its store and its person, for tests outside the daemon.
    pub(crate) fn with_store<R>(&self, f: impl FnOnce(&Store, &str) -> R) -> R {
        f(&self.inner.lock().unwrap().store, &self.person)
    }

    /// Has the shell script `answer` stand in for the pop-up that asks about a joiner (the question is `$1`), which it
    /// returns the path of.
    #[cfg(unix)]
    pub(crate) fn answers(&self, answer: &str) -> std::path::PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let path = std::env::temp_dir().join(format!("reason-network-door-{}", ulid::Ulid::generate()));
        std::fs::write(&path, format!("#!/bin/sh\n{answer}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        self.fake_bins.lock().unwrap().insert("pop-up", path.clone());
        path
    }

    /// Its team's id and link secret, made now.
    #[cfg(unix)]
    pub(crate) fn with_link(&self) -> (String, String) {
        let mut g = self.inner.lock().unwrap();
        let team = g.team.as_mut().unwrap();
        team.new_link(&self.key);
        (team.id.clone(), team.link_secret().unwrap().to_string())
    }

    /// Puts this machine in `other`'s team.
    #[cfg(unix)]
    pub(crate) fn same_team_as(&self, other: &Daemon) {
        let mut g = other.inner.lock().unwrap();
        let team = g.team.as_mut().unwrap();
        team.put_member(&other.key, self.key.public(), "bea", "mini", true);
        self.inner.lock().unwrap().team = Some(team.clone());
    }

    /// Puts this machine in a team with `teammate`'s, for tests outside the daemon.
    pub(crate) fn team_up(&self, teammate: iroh::EndpointId) {
        let mut team = TeamState::found("acme", &self.person, &self.machine, &self.key);
        team.put_member(&self.key, teammate, "bob", "xps", true);
        self.inner.lock().unwrap().team = Some(team);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A daemon whose stored team has this machine in it as `machine`.
    fn in_team_as(machine: &str, cfg: Config) -> Daemon {
        let key = SecretKey::generate();
        let inbox = std::env::temp_dir().join(format!("reason-network-inbox-{}", ulid::Ulid::generate()));
        let store = Store::open(std::path::Path::new(":memory:"), inbox).unwrap();
        let team = TeamState::found("acme", "alex", machine, &key);
        store.set("team", &serde_json::to_string(&team).unwrap()).unwrap();
        Daemon::with(cfg, store, key).unwrap()
    }

    fn named(machine: &str) -> Config {
        Config { machine: Some(machine.into()), ..Config::default() }
    }

    /// `util::hostname` owns the order and has its own test; this is that the daemon hands it the config's name.
    #[test]
    fn outside_a_team_the_machine_name_is_the_configs() {
        let d = test_daemon(named("Studio Box"));
        assert_eq!(d.machine, util::hostname(Some("Studio Box")));
        // With `REASON_NETWORK_MACHINE` set where the tests run, that name wins over both.
        if paths::env_var("MACHINE").is_err() {
            assert_eq!(d.machine, "studio-box");
        }
    }

    #[test]
    fn in_a_team_the_rosters_machine_name_stands_whatever_the_config_says() {
        assert_eq!(in_team_as("mbp", named("studio")).machine, "mbp");
        assert_eq!(in_team_as("mbp", Config::default()).machine, "mbp");
    }

    #[test]
    fn a_config_machine_name_the_team_overrides_is_noted_and_only_then() {
        let note = in_team_as("mbp", named("Studio Box")).unused_machine_name().expect("a name the team overrides");
        assert!(note.contains("(studio-box)") && note.contains("as mbp") && !note.contains('\n'), "{note}");
        // The same name (as it would be taken: slugged), no name, or no team: nothing to say.
        assert_eq!(in_team_as("mbp", named("MBP")).unused_machine_name(), None);
        assert_eq!(in_team_as("mbp", named("!!!")).unused_machine_name(), None);
        assert_eq!(in_team_as("mbp", Config::default()).unused_machine_name(), None);
        assert_eq!(test_daemon(named("studio")).unused_machine_name(), None);
    }

    /// An empty folder of its own, for a test that writes files.
    fn scratch_dir() -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("reason-network-key-{}", ulid::Ulid::generate()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn a_machine_key_is_made_once_and_read_after() {
        let dir = scratch_dir();
        let path = dir.join("machine.key");
        let first = load_key_at(&path).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), first.to_bytes());
        assert_eq!(load_key_at(&path).unwrap().to_bytes(), first.to_bytes());
        // A file of the wrong size is not a key, and not something to write over.
        std::fs::write(&path, b"short").unwrap();
        assert!(load_key_at(&path).unwrap_err().to_string().contains("is corrupt"));
        assert_eq!(std::fs::read(&path).unwrap(), b"short");
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A key made by an earlier build, or copied here, may be readable by others on this computer.
    #[cfg(unix)]
    #[test]
    fn a_machine_key_is_only_its_owners_new_or_from_before() {
        use std::os::unix::fs::PermissionsExt;
        let dir = scratch_dir();
        let path = dir.join("machine.key");
        let mode = || std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        let key = load_key_at(&path).unwrap();
        assert_eq!(mode(), 0o600);
        util::chmod(&path, 0o644).unwrap();
        assert_eq!(load_key_at(&path).unwrap().to_bytes(), key.to_bytes());
        assert_eq!(mode(), 0o600);
        // A file that is no key is left as it is found.
        std::fs::write(&path, b"short").unwrap();
        util::chmod(&path, 0o644).unwrap();
        assert!(load_key_at(&path).is_err());
        assert_eq!(mode(), 0o644);
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A key this machine can read and can't change (mounted read-only for a bot, say) is used as it is, as it was
    /// before keys were made private.
    #[test]
    fn a_machine_key_that_cant_be_made_private_still_loads() {
        let dir = scratch_dir();
        let path = dir.join("machine.key");
        let key = load_key_at(&path).unwrap();
        let denied = |_: &std::path::Path| Err(std::io::ErrorKind::PermissionDenied.into());
        assert_eq!(load_key_with(&path, denied).unwrap().to_bytes(), key.to_bytes());
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Makes `path` unreadable to this process, but still writable, until the returned value is dropped. None where
    /// that can't be done. (A file that can't be read but can be written over is what the old code took for "no key".)
    #[cfg(windows)]
    fn block_reading(path: &std::path::Path) -> Option<std::fs::File> {
        use std::os::windows::fs::OpenOptionsExt;
        // Another handle that lets others write but not read, as a virus scanner's is for a moment.
        const FILE_SHARE_WRITE: u32 = 2;
        std::fs::OpenOptions::new().read(true).share_mode(FILE_SHARE_WRITE).open(path).ok()
    }

    #[cfg(unix)]
    struct Unreadable(std::path::PathBuf);

    #[cfg(unix)]
    impl Drop for Unreadable {
        fn drop(&mut self) {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o600)).ok();
        }
    }

    /// A file its owner may write but not read.
    #[cfg(unix)]
    fn block_reading(path: &std::path::Path) -> Option<Unreadable> {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o200)).ok()?;
        let blocked = Unreadable(path.to_path_buf());
        // Root reads anything: then there is no unreadable file to try.
        std::fs::read(path).is_err().then_some(blocked)
    }

    /// The key file is there, and for the moment this process can't read it. It isn't gone, so it isn't made anew.
    #[test]
    fn a_machine_key_that_cant_be_read_is_not_replaced() {
        let dir = scratch_dir();
        let path = dir.join("machine.key");
        let key = load_key_at(&path).unwrap();
        if let Some(blocked) = block_reading(&path) {
            let err = load_key_at(&path).expect_err("a key that can't be read is an error, not a new key");
            assert!(err.to_string().contains("can't read"), "{err}");
            drop(blocked);
            assert_eq!(std::fs::read(&path).unwrap(), key.to_bytes(), "the key stays what it was");
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_request_this_daemon_cant_read_is_answered_under_its_id() {
        let line = r#"{"id":42,"op":"something_newer","key":"x"}"#;
        let e = serde_json::from_str::<super::Frame<super::Request>>(line).unwrap_err();
        let r = super::bad_request(line, e);
        assert_eq!((r.id, r.ok), (42, false));
        assert!(r.error.unwrap().starts_with("bad request:"));
        let e = serde_json::from_str::<super::Frame<super::Request>>("not json").unwrap_err();
        assert_eq!(super::bad_request("not json", e).id, 0);
    }

    fn checkout(branch: &str) -> super::GitInfo {
        super::GitInfo { root: Some("/work/api".into()), repo: Some("acme/api".into()), branch: Some(branch.into()) }
    }

    #[tokio::test]
    async fn a_folder_git_stops_answering_in_keeps_its_last_repo_and_branch() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static ASKED: AtomicUsize = AtomicUsize::new(0);
        let d = super::test_daemon(crate::config::Config::default());
        // What git says in `/work/api`, where it is asked again only once `GIT_TTL` has passed.
        let git = async |answer: Option<super::GitInfo>, ttl_passed: bool| {
            if ttl_passed {
                d.git_cache.lock().unwrap().get_mut("/work/api").unwrap().asked = None;
            }
            let lookup = move |_: &str| {
                ASKED.fetch_add(1, Ordering::SeqCst);
                answer
            };
            let info = d.git_from("/work/api", lookup).await;
            (info.repo, info.branch, ASKED.load(Ordering::SeqCst))
        };
        let (acme, main, fix) = (Some("acme/api".to_string()), Some("main".to_string()), Some("fix".to_string()));
        assert_eq!(git(Some(checkout("main")), false).await, (acme.clone(), main.clone(), 1));
        assert_eq!(git(Some(checkout("fix")), false).await, (acme.clone(), main.clone(), 1));
        // Git doesn't answer: the folder keeps what it had, and git isn't asked again within the TTL either.
        assert_eq!(git(None, true).await, (acme.clone(), main.clone(), 2));
        assert_eq!(git(Some(checkout("fix")), false).await, (acme.clone(), main.clone(), 2));
        assert_eq!(git(None, true).await, (acme.clone(), main, 3));
        // It answers again.
        assert_eq!(git(Some(checkout("fix")), true).await, (acme, fix, 4));
        // A folder git never answered in has neither.
        assert!(d.git_from("/work/web", |_| None).await.repo.is_none());
    }

    #[test]
    fn a_folder_git_doesnt_answer_in_is_logged_once_until_it_answers_again() {
        let mut seen = super::GitSeen::default();
        assert!(!seen.took(Some(checkout("main"))));
        assert!(seen.took(None));
        assert!(!seen.took(None));
        assert!(!seen.took(None));
        assert_eq!(seen.info.repo.as_deref(), Some("acme/api"));
        assert!(!seen.took(Some(checkout("main"))));
        assert!(seen.took(None));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn git_is_asked_once_in_a_folder_however_many_ask_at_once() {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };
        let d = Arc::new(super::test_daemon(crate::config::Config::default()));
        let asked = Arc::new(AtomicUsize::new(0));
        let asking: Vec<_> = (0..20)
            .map(|_| {
                let (d, asked) = (d.clone(), asked.clone());
                tokio::spawn(async move {
                    let lookup = move |_: &str| {
                        asked.fetch_add(1, Ordering::SeqCst);
                        std::thread::sleep(std::time::Duration::from_millis(300));
                        Some(checkout("main"))
                    };
                    d.git_from("/work/api", lookup).await
                })
            })
            .collect();
        for one in asking {
            // Each has the answer the one lookup gave.
            assert_eq!(one.await.unwrap().repo.as_deref(), Some("acme/api"));
        }
        assert_eq!(asked.load(Ordering::SeqCst), 1);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_lookup_waits_for_its_own_folders_only() {
        use std::{sync::mpsc::channel, time::Duration};
        let d = std::sync::Arc::new(super::test_daemon(crate::config::Config::default()));
        let ((started, begun), (release, held)) = (channel::<()>(), channel::<()>());
        let slow = tokio::spawn({
            let d = d.clone();
            let lookup = move |_: &str| {
                let _ = started.send(());
                let _ = held.recv();
                None
            };
            async move { d.git_from("/work/slow", lookup).await }
        });
        tokio::task::spawn_blocking(move || begun.recv()).await.unwrap().unwrap();
        let other = tokio::time::timeout(Duration::from_secs(30), d.git_from("/work/api", |_| Some(checkout("main"))));
        assert_eq!(other.await.expect("answered while git hangs elsewhere").repo.as_deref(), Some("acme/api"));
        release.send(()).unwrap();
        assert!(slow.await.unwrap().repo.is_none());
    }
}
