//! Connection to the local daemon, starting it if needed. Long-lived clients (`reason-network mcp`) reconnect on their
//! own and re-register their sessions, so a daemon restart is invisible to the agent.

use crate::{ipc, paths, proto::*};
use anyhow::{Context, Result, bail};
use serde::de::DeserializeOwned;
use serde_json::Value;
use std::{
    collections::HashMap,
    io,
    process::{Command, Stdio},
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    sync::{mpsc, oneshot},
};

type Pending = Arc<Mutex<HashMap<u64, PendingCall>>>;

struct PendingCall {
    tx: oneshot::Sender<Reply>,
    diagnostics: bool,
}

#[derive(Debug)]
pub struct DiagnosticsUnsupported;

impl std::fmt::Display for DiagnosticsUnsupported {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the network daemon does not support diagnostics")
    }
}

impl std::error::Error for DiagnosticsUnsupported {}

/// The daemon went away (it restarts at each update) or didn't come back in time: a later call may reach it again.
#[derive(Debug)]
pub enum Away {
    Closed,
    NotStarted,
}

impl std::fmt::Display for Away {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Away::Closed => f.write_str(CLOSED),
            Away::NotStarted => write!(f, "could not start the network daemon; see {}", paths::log().display()),
        }
    }
}

impl std::error::Error for Away {}

fn rejects_diagnostics(reply: &Reply) -> bool {
    !reply.ok && reply.error.as_deref().is_some_and(|e| e.starts_with("bad request: unknown variant `diagnostics`"))
}

#[derive(Clone)]
struct Conn {
    tx: mpsc::UnboundedSender<String>,
    pending: Pending,
    alive: Arc<AtomicBool>,
    /// The last failure the daemon answered with no request's id: an older daemon can't read a request it doesn't
    /// know, and says so this way. Told to a call that then gets no answer.
    unmatched: Arc<Mutex<Option<String>>>,
}

/// How long a call waits for the daemon's answer, at most: an older daemon never answers a request it doesn't know
/// (it fails it under no id), and the caller mustn't wait for good. Calls that wait on purpose get that long, and more.
fn patience(req: &Request) -> Duration {
    match req {
        // Up to 10 minutes each, for a message or the person's answer.
        Request::Inbox { .. } | Request::Ask { .. } => Duration::from_secs(660),
        // Over the network.
        Request::CreateTeam { .. }
        | Request::Join { .. }
        | Request::Invite { .. }
        | Request::Link { .. }
        | Request::Remove { .. }
        | Request::Leave { .. }
        | Request::SetRelay { .. }
        | Request::Proof { .. } => Duration::from_secs(600),
        _ => Duration::from_secs(120),
    }
}

pub struct Link {
    conn: tokio::sync::Mutex<Option<Conn>>,
    regs: Mutex<HashMap<String, SessionReg>>,
    /// Where pushed events go. `None` for one-shot clients, which also don't reconnect.
    events: Option<mpsc::UnboundedSender<Event>>,
    next_id: AtomicU64,
    /// Start the daemon when it isn't running.
    start: bool,
    /// `mcp --no-register`: says so to each daemon it connects to, before it registers anything, with the agent
    /// process it serves once that is known (see [`Request::Unlisted`]). `None` for every other client.
    unlisted: Option<Mutex<Option<u32>>>,
    /// The last call made with [`Link::keep`]: made again first on each new connection, so a restarted daemon knows
    /// whoever this client speaks for before anything else is asked.
    kept: Mutex<Option<Request>>,
}

impl Link {
    pub fn new(events: Option<mpsc::UnboundedSender<Event>>) -> Arc<Self> {
        Self::with(events, true, false)
    }

    /// A one-shot client that never starts the daemon: it fails while none is running.
    pub fn existing() -> Arc<Self> {
        Self::with(None, false, false)
    }

    /// For `mcp --no-register`: the sessions it registers are unlisted (see [`Request::Unlisted`]).
    pub fn unlisted(events: mpsc::UnboundedSender<Event>) -> Arc<Self> {
        Self::with(Some(events), true, true)
    }

    fn with(events: Option<mpsc::UnboundedSender<Event>>, start: bool, unlisted: bool) -> Arc<Self> {
        let (conn, regs, kept) = (Default::default(), Default::default(), Default::default());
        let next_id = AtomicU64::new(1);
        Arc::new(Link { conn, regs, events, next_id, start, unlisted: unlisted.then(Default::default), kept })
    }

    /// Whether this is `mcp --no-register`'s link.
    pub fn unlists(&self) -> bool {
        self.unlisted.is_some()
    }

    /// `mcp --no-register`: the agent process it serves, said to the daemon now and to each one it reconnects to.
    pub async fn unlist_process(self: &Arc<Self>, pid: u32) {
        let Some(served) = &self.unlisted else { return };
        if served.lock().unwrap().replace(pid) != Some(pid) {
            let _ = self.call::<Value>(Request::Unlisted { pid: Some(pid) }).await;
        }
    }

    /// A link whose daemon is the test: the lines sent to it, and a way to answer them.
    #[cfg(test)]
    pub(crate) async fn fake() -> (Arc<Self>, mpsc::UnboundedReceiver<String>, impl Fn(&str)) {
        let link = Self::existing();
        let (tx, sent) = mpsc::unbounded_channel();
        let conn = Conn {
            tx,
            pending: Pending::default(),
            alive: Arc::new(AtomicBool::new(true)),
            unmatched: Default::default(),
        };
        *link.conn.lock().await = Some(conn.clone());
        (link, sent, move |line: &str| conn.dispatch(line, None))
    }

    pub async fn call<T: DeserializeOwned>(self: &Arc<Self>, req: Request) -> Result<T> {
        let conn = self.connect().await?;
        let v = self.raw(&conn, &req).await?;
        Ok(serde_json::from_value(v)?)
    }

    /// A bounded local query for interactive views; timed-out requests leave no pending reply behind.
    #[cfg(all(windows, feature = "desktop"))]
    pub async fn call_within<T: DeserializeOwned>(self: &Arc<Self>, req: Request, limit: Duration) -> Result<T> {
        let conn =
            tokio::time::timeout(limit, self.connect()).await.map_err(|_| anyhow!("daemon connection timed out"))??;
        let value = self.raw_within(&conn, &req, limit).await?;
        Ok(serde_json::from_value(value)?)
    }

    /// A call that is made again on every new connection (the latest one kept), before any other call there.
    pub async fn keep<T: DeserializeOwned>(self: &Arc<Self>, req: Request) -> Result<T> {
        let r = self.call(req.clone()).await?;
        *self.kept.lock().unwrap() = Some(req);
        Ok(r)
    }

    pub async fn register(self: &Arc<Self>, reg: SessionReg) -> Result<Registered> {
        let r = self.call(Request::Register { session: reg.clone() }).await?;
        remember(&mut self.regs.lock().unwrap(), reg);
        Ok(r)
    }

    /// How a registered session was said to be reached.
    pub fn registered_tier(&self, key: &str) -> Option<Tier> {
        self.regs.lock().unwrap().get(key).map(|r| r.tier)
    }

    async fn raw(&self, conn: &Conn, req: &Request) -> Result<Value> {
        self.raw_within(conn, req, patience(req)).await
    }

    async fn raw_within(&self, conn: &Conn, req: &Request, patience: Duration) -> Result<Value> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        let line = serde_json::to_string(&Frame { id, body: req })?;
        let diagnostics = matches!(req, Request::Diagnostics);
        {
            let mut pending = conn.pending.lock().unwrap();
            if !conn.alive.load(Ordering::Relaxed) {
                return Err(Away::Closed.into());
            }
            pending.insert(id, PendingCall { tx, diagnostics });
        }
        if conn.tx.send(line).is_err() {
            conn.pending.lock().unwrap().remove(&id);
            return Err(Away::Closed.into());
        }
        let reply = match tokio::time::timeout(patience, rx).await {
            Ok(reply) => reply.map_err(|_| Away::Closed)?,
            Err(_) => {
                conn.pending.lock().unwrap().remove(&id);
                let said =
                    conn.unmatched.lock().unwrap().take().map(|e| format!(" (it said: {e})")).unwrap_or_default();
                bail!("no answer from the network daemon in {}s{said}; is it an older version?", patience.as_secs())
            }
        };
        if reply.ok {
            Ok(reply.result.unwrap_or(Value::Null))
        } else if diagnostics && rejects_diagnostics(&reply) {
            Err(DiagnosticsUnsupported.into())
        } else {
            bail!(reply.error.unwrap_or_else(|| "unknown error".into()))
        }
    }

    async fn connect(self: &Arc<Self>) -> Result<Conn> {
        let mut slot = self.conn.lock().await;
        if let Some(c) = slot.as_ref()
            && c.alive.load(Ordering::Relaxed)
        {
            return Ok(c.clone());
        }
        let c = self.open(connect_or_start(self.start).await?).await?;
        let regs: Vec<SessionReg> = self.regs.lock().unwrap().values().cloned().collect();
        for reg in regs {
            if let Err(e) = self.raw(&c, &Request::Register { session: reg.clone() }).await {
                // Its folder was turned off meanwhile: it stays off, and the rest reconnect.
                if e.to_string() != crate::config::OFF_HERE {
                    return Err(e);
                }
                self.regs.lock().unwrap().remove(&reg.key);
            }
        }
        let kept = self.kept.lock().unwrap().clone();
        if let Some(req) = kept {
            self.raw(&c, &req).await?;
        }
        *slot = Some(c.clone());
        Ok(c)
    }

    /// A connection over `stream`. With `mcp --no-register`, one that has said so first, so nothing is registered with
    /// a daemon that would list it: one from before the flag refuses this, and the connection is closed again (each
    /// later call tries anew, and must not leave one more open).
    async fn open(self: &Arc<Self>, stream: ipc::Stream) -> Result<Conn> {
        let (c, reader) = self.spawn_io(stream);
        let unlisted = self.unlisted.as_ref().map(|served| *served.lock().unwrap());
        if let Some(pid) = unlisted
            && let Err(e) = self.raw(&c, &Request::Unlisted { pid }).await
        {
            reader.abort();
            if e.to_string().starts_with("bad request") {
                bail!("the network daemon running is older than `mcp --no-register`: update it and start this again");
            }
            return Err(e);
        }
        Ok(c)
    }

    /// The connection, and the task that reads it: aborted, it hangs up.
    fn spawn_io(self: &Arc<Self>, stream: ipc::Stream) -> (Conn, tokio::task::AbortHandle) {
        let (rd, mut wr) = tokio::io::split(stream);
        let (tx, mut rx) = mpsc::unbounded_channel::<String>();
        let conn = Conn {
            tx,
            pending: Pending::default(),
            alive: Arc::new(AtomicBool::new(true)),
            unmatched: Default::default(),
        };
        tokio::spawn(async move {
            while let Some(mut line) = rx.recv().await {
                line.push('\n');
                if wr.write_all(line.as_bytes()).await.is_err() {
                    break;
                }
            }
        });
        let (reader, alive, events, link) =
            (conn.clone(), conn.alive.clone(), self.events.clone(), Arc::downgrade(self));
        let pending = conn.pending.clone();
        let reading = tokio::spawn(async move {
            let mut lines = BufReader::new(rd).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                reader.dispatch(&line, events.as_ref());
            }
            alive.store(false, Ordering::Relaxed);
            pending.lock().unwrap().clear();
            if events.is_some() {
                tokio::spawn(reconnect(link));
            }
        });
        (conn, reading.abort_handle())
    }
}

impl Conn {
    /// A line from the daemon: an event, or the reply to a call, which it hands over.
    fn dispatch(&self, line: &str, events: Option<&mpsc::UnboundedSender<Event>>) {
        let Ok(v) = serde_json::from_str::<Value>(line) else { return };
        if v.get("event").is_some() {
            if let (Some(events), Ok(ev)) = (events, serde_json::from_value::<Event>(v)) {
                let _ = events.send(ev);
            }
            return;
        }
        let Ok(reply) = serde_json::from_value::<Reply>(v) else { return };
        let mut pending = self.pending.lock().unwrap();
        // Older daemons reject unknown requests under id 0. Only assign that reply when the connection has
        // exactly one outstanding call and the rejection names it.
        let id = if reply.id == 0 && rejects_diagnostics(&reply) && pending.len() == 1 {
            pending.iter().find(|(_, call)| call.diagnostics).map_or(0, |(&id, _)| id)
        } else {
            reply.id
        };
        match pending.remove(&id) {
            Some(call) => {
                let _ = call.tx.send(reply);
            }
            None if !reply.ok => *self.unmatched.lock().unwrap() = reply.error,
            None => {}
        }
    }
}

async fn reconnect(link: Weak<Link>) {
    // Backs off: every agent session runs one of these, and they must not storm a daemon that can't start.
    let mut wait = Duration::from_secs(1);
    loop {
        tokio::time::sleep(wait).await;
        let Some(link) = link.upgrade() else { return };
        match link.connect().await {
            Ok(_) => return,
            Err(e) => eprintln!("reason-network: reconnecting to daemon: {e:#}"),
        }
        wait = (wait * 2).min(Duration::from_secs(30));
    }
}

/// The daemon that holds the lock, if it is alive (it may still be starting).
pub fn running_daemon() -> Option<u32> {
    holder(&paths::lock())
}

/// Who holds the lock at `path`. Asked of the lock, not the pid: a daemon that exited holds none, even when a
/// parent that never reaps (a container's `sleep` as PID 1) leaves it a zombie whose pid still "exists".
fn holder(path: &std::path::Path) -> Option<u32> {
    if !crate::util::locked(path) {
        return None;
    }
    std::fs::read_to_string(path).ok()?.trim().parse().ok()
}

/// A call's connection to the daemon went away (it restarted, as it does after each update); the next call reconnects.
pub const CLOSED: &str = "network daemon connection closed";

/// The daemon is away for now (see [`Away`]), or none is listening yet: worth asking again shortly.
pub fn daemon_away(e: &anyhow::Error) -> bool {
    e.downcast_ref::<Away>().is_some() || daemon_not_running(e)
}

/// No daemon is listening on the local socket (or named pipe), rather than replying with an error.
pub fn daemon_not_running(e: &anyhow::Error) -> bool {
    e.downcast_ref::<io::Error>()
        .is_some_and(|e| matches!(e.kind(), io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused))
}

async fn connect_or_start(start: bool) -> Result<ipc::Stream> {
    match ipc::connect().await {
        Ok(s) => return Ok(s),
        Err(e) if !start => return Err(e).context("could not connect to the network daemon"),
        Err(_) => {}
    }
    // One is running (it may be starting or restarting): wait for it rather than start another.
    let mut child = None;
    if running_daemon().is_none() {
        // With the background service installed, the service starts it, so there is only ever its daemon.
        let by_service = crate::setup::service_installed()
            && crate::paths::env_var_os("NO_SERVICE").is_none()
            && crate::setup::start_service();
        if !by_service {
            child = Some(start_daemon(false)?);
        }
    }
    let failed = || anyhow::Error::from(Away::NotStarted);
    let mut connected = None;
    for _ in 0..100 {
        tokio::time::sleep(Duration::from_millis(50)).await;
        if let Ok(s) = ipc::connect().await {
            connected = Some(s);
            break;
        }
        // It exited: either another daemon got there first (keep waiting for it) or it can't start (give up now).
        if let Some(c) = child.as_mut()
            && c.try_wait().ok().flatten().is_some()
        {
            child = None;
            if running_daemon().is_none() {
                return Err(failed());
            }
        }
    }
    // Reaped when it exits, so a long-lived client (`reason-network mcp`) never collects zombies.
    if let Some(mut c) = child {
        std::thread::spawn(move || c.wait());
    }
    connected.ok_or_else(failed)
}

/// Starts `reason-network daemon` (`--service` with `service`) detached from this process group, logging to
/// `~/.reason/network/daemon.log`.
pub fn start_daemon(service: bool) -> Result<std::process::Child> {
    paths::ensure_home()?;
    let log = std::fs::OpenOptions::new().create(true).append(true).open(paths::log())?;
    let mut cmd = Command::new(crate::util::current_exe()?);
    cmd.arg("daemon").args(service.then_some("--service")).stdin(Stdio::null()).stdout(log.try_clone()?).stderr(log);
    #[cfg(unix)]
    let child = std::os::unix::process::CommandExt::process_group(&mut cmd, 0).spawn()?;
    #[cfg(windows)]
    let child = detach(&mut cmd)?;
    Ok(child)
}

/// On Windows: no window, out of reach of this console's Ctrl-C, and without our own standard handles, which
/// Windows would hand it otherwise (an agent reading a hook's output to the end would wait for the daemon too).
/// Nor any other handle we inherited: Windows PowerShell capturing our output hands us its own standard handles
/// as well. Also out of the starter's job when the job allows it: an SSH session's job ends everything at logout.
#[cfg(windows)]
fn detach(cmd: &mut Command) -> std::io::Result<std::process::Child> {
    use std::os::windows::{io::AsRawHandle, process::CommandExt};
    use windows_sys::Win32::{Foundation::*, System::Threading::*};
    let ours = [std::io::stdin().as_raw_handle(), std::io::stdout().as_raw_handle(), std::io::stderr().as_raw_handle()];
    // Handles are multiples of 4; what we inherited sits where it sat in our parent. (`cmd`'s own are made
    // inheritable again when it spawns.)
    for h in ours.into_iter().chain((4..1usize << 16).step_by(4).map(|h| h as HANDLE)) {
        // SAFETY: only clears inherit flags; a value that isn't an open handle just fails.
        unsafe { SetHandleInformation(h, HANDLE_FLAG_INHERIT, 0) };
    }
    let flags = CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP;
    cmd.creation_flags(flags | CREATE_BREAKAWAY_FROM_JOB).spawn().or_else(|_| cmd.creation_flags(flags).spawn())
}

/// Remembers a registration, to make again after a reconnect. An agent with an MCP server per session is in one
/// conversation at a time: a new one (Claude Code's `/clear`) replaces the one before, which must not come back.
fn remember(regs: &mut HashMap<String, SessionReg>, reg: SessionReg) {
    if !crate::agent::multiplexed(&reg.agent) {
        regs.retain(|_, r| r.agent != reg.agent);
    }
    regs.insert(reg.key.clone(), reg);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_request_an_older_daemon_cant_read_fails_instead_of_waiting_for_good() {
        let link = Link::existing();
        let (tx, mut sent) = mpsc::unbounded_channel();
        let conn = Conn {
            tx,
            pending: Pending::default(),
            alive: Arc::new(AtomicBool::new(true)),
            unmatched: Default::default(),
        };
        let req = Request::PushFailed { key: "claude-code:a".into(), ids: vec!["01M".into()] };
        let call = {
            let (link, conn) = (link.clone(), conn.clone());
            tokio::spawn(async move { link.raw_within(&conn, &req, Duration::from_millis(300)).await })
        };
        // What 0.12.6 answers: a failure under no request's id.
        let line = sent.recv().await.unwrap();
        assert!(line.contains("push_failed"), "{line}");
        conn.dispatch(r#"{"id":0,"ok":false,"error":"bad request: unknown variant `push_failed`"}"#, None);
        let e = call.await.unwrap().unwrap_err().to_string();
        assert!(
            e.starts_with("no answer from the network daemon") && e.contains("unknown variant `push_failed`"),
            "{e}"
        );
        assert!(conn.pending.lock().unwrap().is_empty());
        // A reply to its own id still comes through.
        let call = {
            let (link, conn) = (link.clone(), conn.clone());
            tokio::spawn(async move { link.raw_within(&conn, &Request::Team, Duration::from_secs(5)).await })
        };
        let line = sent.recv().await.unwrap();
        let id = serde_json::from_str::<Value>(&line).unwrap()["id"].as_u64().unwrap();
        conn.dispatch(&serde_json::to_string(&Reply::ok(id, serde_json::json!(7))).unwrap(), None);
        assert_eq!(call.await.unwrap().unwrap(), serde_json::json!(7));
    }

    /// What 0.12.18 does with `mcp --no-register`: it can't read `Unlisted`. Each call of the server then connects
    /// again, so the connection it was refused on must not stay open.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_connection_an_older_daemon_refuses_no_register_on_is_closed() {
        let (ours, theirs) = tokio::net::UnixStream::pair().unwrap();
        let daemon = tokio::spawn(async move {
            let (rd, mut wr) = tokio::io::split(theirs);
            let mut lines = BufReader::new(rd).lines();
            let line = lines.next_line().await.unwrap().unwrap();
            let id = serde_json::from_str::<Value>(&line).unwrap()["id"].as_u64().unwrap();
            let no = format!("{{\"id\":{id},\"ok\":false,\"error\":\"bad request: unknown variant `unlisted`\"}}\n");
            wr.write_all(no.as_bytes()).await.unwrap();
            // The client's end hanging up.
            lines.next_line().await
        });
        let (events, _pushed) = mpsc::unbounded_channel();
        let Err(e) = Link::unlisted(events).open(ours).await else { panic!("an older daemon took it") };
        assert!(e.to_string().contains("older than `mcp --no-register`"), "{e}");
        let closed = tokio::time::timeout(Duration::from_secs(5), daemon).await;
        assert!(matches!(closed, Ok(Ok(Ok(None)))), "left open: {closed:?}");
    }

    #[test]
    fn a_reconnect_registers_only_the_conversation_a_server_is_in_now() {
        let reg = |key: &str, agent: &str| crate::proto::SessionReg {
            key: key.into(),
            agent: agent.into(),
            cwd: "/".into(),
            agent_session_id: None,
            pid: None,
            tier: crate::proto::Tier::Pull,
            name: None,
            claude_dir: None,
        };
        let mut regs = super::HashMap::new();
        super::remember(&mut regs, reg("claude-code:before-clear", "claude-code"));
        super::remember(&mut regs, reg("claude-code:after-clear", "claude-code"));
        // A shared server (Codex's) serves several at once.
        super::remember(&mut regs, reg("codex:1", "codex"));
        super::remember(&mut regs, reg("codex:2", "codex"));
        let mut keys: Vec<&String> = regs.keys().collect();
        keys.sort();
        assert_eq!(keys, ["claude-code:after-clear", "codex:1", "codex:2"]);
    }

    #[test]
    fn a_daemon_runs_only_while_it_holds_the_lock() {
        let dir = std::env::temp_dir().join(format!("reason-network-lock-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("daemon.lock");
        // A pid left behind by a daemon that exited (or a zombie): the lock is free.
        std::fs::write(&path, std::process::id().to_string()).unwrap();
        assert_eq!(super::holder(&path), None);
        let held = crate::util::lock(&path, false).unwrap().expect("free lock");
        assert_eq!(super::holder(&path), Some(std::process::id()));
        drop(held);
        assert_eq!(super::holder(&path), None);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
