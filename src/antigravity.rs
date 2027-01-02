//! The App launches this sidecar with agentapi on PATH. Mail arrives over the existing daemon event stream. The CLI runs
//! no sidecar: there a conversation's own shell hands the daemon what `agentapi` needs (`wake`), and the daemon runs it.
use crate::{agent, client::Link, proto::*, util};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{process::Stdio, time::Duration};
use tokio::{sync::mpsc, task::JoinSet};

pub fn app_transcript(path: &str) -> bool {
    path.replace('\\', "/").contains("/.gemini/antigravity/brain/")
}

pub fn cli_transcript(path: &str) -> bool {
    path.replace('\\', "/").contains("/.gemini/antigravity-cli/brain/")
}

/// The language server of a CLI conversation, which `agentapi` reaches it through. Only the shell commands its agent runs
/// are told of it, not its hooks or MCP servers.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct Route {
    pub address: String,
    pub token: String,
}

impl Route {
    /// Whether it is on this machine, as a CLI conversation's is (`localhost:<port>`): mail goes nowhere else.
    pub fn local(&self) -> bool {
        self.address.strip_prefix("localhost:").is_some_and(|port| port.parse::<u16>().is_ok())
            || self.address.parse::<std::net::SocketAddr>().is_ok_and(|a| a.ip().is_loopback())
    }
}

/// Without the token, for logs.
impl std::fmt::Debug for Route {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Route({})", self.address)
    }
}

/// `reason-network wake`, in the CLI's shell: hands the daemon the way into this conversation. Returns its address.
pub async fn wake(link: &std::sync::Arc<Link>) -> Result<String> {
    let var = |k: &str| std::env::var(k).ok().filter(|s| !s.is_empty());
    let found = || {
        let route = Route { address: var("ANTIGRAVITY_LS_ADDRESS")?, token: var("ANTIGRAVITY_CSRF_TOKEN")? };
        Some((agent::env_session_id("antigravity")?, route))
    };
    let (conversation_id, route) =
        found().context("run this in the shell of Antigravity's CLI: it lets messages wake that conversation")?;
    link.call(Request::AntigravityRoute { conversation_id, route }).await
}

/// What asks a CLI conversation's agent to run [`wake`].
pub fn wake_hint() -> Option<String> {
    let command = crate::setup::shell_cmd(&crate::setup::exe().ok()?, "wake");
    Some(format!(
        "So that teammates' messages can also reach you while you are idle, run `{command}` once now as a shell command \
         (it returns at once; nothing keeps running)."
    ))
}

/// Hands `text` to conversation `id` with `agentapi`, which starts a turn there if it is idle. The outer error: no
/// answer in time, so it may have.
pub async fn send(
    agentapi: std::process::Command,
    id: &str,
    text: &str,
) -> Result<Result<(), String>, tokio::time::error::Elapsed> {
    let status = util::no_window(tokio::process::Command::from(agentapi))
        .args(["send-message", id, text])
        .stdin(Stdio::null())
        // What it prints can name the conversation, which stays out of the log.
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .status();
    Ok(match tokio::time::timeout(Duration::from_secs(30), status).await? {
        Ok(status) if status.success() => Ok(()),
        Ok(status) => Err(status.to_string()),
        Err(e) => Err(e.to_string()),
    })
}

pub async fn run() -> Result<()> {
    agent::command_for("agentapi").context("Antigravity must launch this sidecar with agentapi on PATH")?;
    let (tx, mut events) = mpsc::unbounded_channel();
    let link = Link::new(Some(tx));
    let mut heartbeat = tokio::time::interval(Duration::from_secs(5));
    let mut deliveries = JoinSet::new();
    loop {
        tokio::select! {
            _ = heartbeat.tick() => {
                // Reattaches after daemon restart, discovers newly opened conversations, and retries failed handoffs.
                if link.call::<Value>(Request::AntigravityAttach).await.is_err() {
                    eprintln!("Reason Network: waiting for the local delivery service");
                }
            }
            Some(Event::Deliver { key, ids, text }) = events.recv() => {
                let link = link.clone();
                deliveries.spawn(async move {
                    let Some(id) = key.strip_prefix("antigravity:") else { return };
                    let Some(command) = agent::command_for("agentapi") else {
                        let _ = link.call::<Value>(Request::PushFailed {key,ids}).await;
                        return;
                    };
                    let request = if matches!(send(command, id, &text).await, Ok(Ok(()))) {
                        Request::Delivered { key, ids }
                    } else {
                        eprintln!("Reason Network: Antigravity handoff failed; the same messages remain queued");
                        Request::PushFailed { key, ids }
                    };
                    let _ = link.call::<Value>(request).await;
                });
            }
            Some(_) = deliveries.join_next(), if !deliveries.is_empty() => {}
        }
    }
}
