//! `reason-network mcp`: the stdio MCP server an agent spawns. A thin client of the daemon.

use crate::{
    agent::{self, ClaudeSocket},
    claude::{self, LOOK, Look, conversation_key},
    client::Link,
    proto::*,
    render,
};
use anyhow::Result;
use rmcp::{
    ErrorData as McpError, Peer, RoleServer, ServerHandler, ServiceExt,
    handler::server::{router::tool::ToolRouter, wrapper::Parameters},
    model::{
        CallToolResult, ContentBlock, Implementation, ListToolsResult, PaginatedRequestParams, ServerCapabilities,
        ServerConfig,
    },
    service::RequestContext,
    tool, tool_handler, tool_router,
    transport::stdio,
};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::Value;
use std::{
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::sync::mpsc;

/// How agents should use Reason Network, kept once: in the skill, for agents with the tools and without.
const SKILL: &str = include_str!("skill.md");

fn instructions() -> String {
    // Windows checkouts may have turned the file's line ends into \r\n.
    let rules = SKILL.split_once("## How to behave").map_or(String::new(), |(_, r)| r.trim().replace('\r', ""));
    format!("Reason Network connects you with your teammates' coding agents.\n\n{rules}")
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ListArgs {
    /// Antigravity: the conversation id supplied by your Reason Network hook. Other agents omit it.
    #[serde(default)]
    pub session_id: Option<String>,
    /// Only sessions matching this text (person, session, agent, repo, branch, directory or what it's doing).
    #[serde(default)]
    pub filter: Option<String>,
    /// Also list sessions that went offline in the last day, and give long-idle sessions a row each.
    #[serde(default)]
    pub all: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct SendArgs {
    /// Antigravity: the conversation id supplied by your Reason Network hook. Other agents omit it.
    #[serde(default)]
    pub session_id: Option<String>,
    /// Reuse this key when retrying the same message after a lost response. A new key sends a new message.
    #[serde(default)]
    pub idempotency_key: Option<String>,
    /// "person/session@machine" from list_team; a reply goes to the message's from (with notify, `to` may be your
    /// user's name).
    pub to: String,
    /// The message, with the point in the first line.
    pub message: String,
    /// Id of the message you are replying to.
    #[serde(default)]
    pub reply_to: Option<String>,
    /// Also pop it up on that person's screen: a heads-up, for when they must act themselves. `to` may then be your
    /// own user's name, to reach them.
    #[serde(default)]
    pub notify: Option<bool>,
    /// Paths of files in your working folder or repository to send with it, at most 10: text (markdown, code, JSON, logs,
    /// config), 256 KB each and 512 KB in all, and PNG or JPEG images, 1 MB each and 1.5 MB in all. No other binaries, no
    /// hidden files. The recipient gets copies, and their person sees the images when their agent asks them about it.
    #[serde(default)]
    pub files: Option<Vec<String>>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct DeliveryArgs {
    /// Antigravity: the conversation id supplied by your Reason Network hook. Other agents omit it.
    #[serde(default)]
    pub session_id: Option<String>,
    /// Message ids returned by send_message. This checks progress without sending again.
    pub ids: Vec<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct AskArgs {
    /// Antigravity: the conversation id supplied by your Reason Network hook. Other agents omit it.
    #[serde(default)]
    pub session_id: Option<String>,
    /// The question itself, in one or two short, plain sentences.
    pub question: String,
    /// True only when you need their yes or no to something specific (may this be deployed, deleted, sent?): the pop-up
    /// has Yes and No. Otherwise it has a reply box, and what they write there is an answer, never an approval.
    #[serde(default)]
    pub approval: Option<bool>,
    /// When it's about a teammate's message, its id (the `id="…"` of their `<reason-message>`): your user sees that
    /// request in the pop-up, and its sender gets the answer too: with `approval`, their yes or no signed by this
    /// machine; otherwise their reply, unsigned, which approves nothing.
    #[serde(default)]
    pub about: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct InboxArgs {
    /// Antigravity: the conversation id supplied by your Reason Network hook. Other agents omit it.
    #[serde(default)]
    pub session_id: Option<String>,
    /// If nothing is waiting, wait up to this many seconds for a message (max 600). Default 0.
    #[serde(default)]
    pub wait_secs: Option<u64>,
}

#[derive(Clone)]
pub struct ReasonNetworkMcp {
    link: Arc<Link>,
    env_agent: Option<&'static str>,
    /// The inbox of the Claude Code session we serve, once known (see [`agent::claude_socket`]).
    claude: Arc<Mutex<Option<Arc<ClaudeSocket>>>>,
    /// The agent named by the client's `clientInfo`, once known.
    client_agent: Arc<Mutex<Option<&'static str>>>,
    /// Gemini: it has gone by its hooks' session (so between two conversations, the next is waited for).
    hooks_linked: Arc<AtomicBool>,
    /// Whether our Claude Code writes what it takes from its inbox into its transcripts (see [`confirm`]).
    records: Arc<Mutex<claude::Records>>,
    tool_router: ToolRouter<Self>,
}

/// With `unlisted` (`mcp --no-register`), the sessions it registers are in no directory (see [`Request::Unlisted`]).
pub async fn run(unlisted: bool) -> Result<()> {
    let (tx, mut events) = mpsc::unbounded_channel();
    let server = ReasonNetworkMcp {
        link: if unlisted { Link::unlisted(tx) } else { Link::new(Some(tx)) },
        env_agent: agent::detect_env(),
        claude: Default::default(),
        client_agent: Default::default(),
        hooks_linked: Default::default(),
        records: Default::default(),
        tool_router: ReasonNetworkMcp::tool_router(),
    };
    let service = server.clone().serve(stdio()).await?;

    let s = server.clone();
    tokio::spawn(async move {
        while let Some(ev) = events.recv().await {
            s.on_event(ev).await;
        }
    });

    // Agents with one MCP process per session get registered up front, so they can receive before their
    // first tool call. The pause skips health checks (`claude mcp list`) that connect and leave at once.
    let (s, peer) = (server.clone(), service.peer().clone());
    tokio::spawn(async move {
        // `--no-register` says whom it serves at once, and though no tool is ever called: its agent's hooks, or Claude
        // Code's registry, make its sessions known meanwhile. Again after the pause, for a process found only then.
        s.unlist(s.agent(&peer, None)).await;
        tokio::time::sleep(Duration::from_secs(3)).await;
        let agent = s.agent(&peer, None);
        s.unlist(agent).await;
        if agent::multiplexed(agent) || off_here() {
            return;
        }
        let hooks = agent::session_from_hooks(agent);
        for _ in 0..if hooks { 40 } else { 0 } {
            if s.linked(agent).await.is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        match s.session(agent, None).await {
            Err(e) => eprintln!("reason-network: registering session: {e:#}"),
            // Registered by process after all: once its hooks turn up, it goes by their session.
            Ok(key) if hooks && key.starts_with("proc:") => {
                for _ in 0..60 {
                    tokio::time::sleep(Duration::from_secs(2)).await;
                    if s.linked(agent).await.is_some() {
                        let _ = s.session(agent, None).await;
                        break;
                    }
                }
            }
            Ok(_) => {}
        }
    });

    service.waiting().await?;
    Ok(())
}

#[tool_router]
impl ReasonNetworkMcp {
    #[tool(
        description = "Check your outgoing messages without resending: queued, accepted, held, handed_to_agent, replied, rejected or expired. held: the recipient's machine keeps it until its person approves (then accepted) or turns it down (then rejected). Remote agent handoff may be unobserved; accepted does not mean read. Any session on the sending machine can check a message; one another session sent names it as sentBy. Receipts become unknown after seven days.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn message_status(
        &self,
        Parameters(a): Parameters<DeliveryArgs>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        let key = match self.session_for(&ctx, a.session_id.as_deref()).await {
            Ok(key) => key,
            Err(e) => return Ok(failure(e)),
        };
        let result = self
            .link
            .call::<Value>(Request::DeliveryStatus { from: key.clone(), ids: a.ids })
            .await
            .map(|v| v.to_string());
        Ok(self.finish(&key, result, Some(&ctx)).await)
    }
    #[tool(
        description = "List your team's live agent sessions: who, which machine and agent, repo@branch, busy/idle, \
                       and what each is doing. Use it to find the right recipient.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn list_team(
        &self,
        Parameters(a): Parameters<ListArgs>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        let key = match self.session_for(&ctx, a.session_id.as_deref()).await {
            Ok(k) => k,
            Err(e) => return Ok(failure(e)),
        };
        let all = a.all.unwrap_or(false);
        let fold = render::folds(a.filter.as_deref(), all);
        let req = Request::Who { me: Some(key.clone()), filter: a.filter, all };
        let res = self.link.call::<Directory>(req).await.map(|d| render::directory_for_agent(&d, fold));
        Ok(self.finish(&key, res, Some(&ctx)).await)
    }

    #[tool(
        description = "Send a message to one teammate's agent session, optionally with small text files and images."
    )]
    async fn send_message(
        &self,
        Parameters(a): Parameters<SendArgs>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        let key = match self.session_for(&ctx, a.session_id.as_deref()).await {
            Ok(k) => k,
            Err(e) => return Ok(failure(e)),
        };
        let notify = a.notify.unwrap_or(false);
        let paths = a.files.unwrap_or_default();
        let files = match if self.agent(&ctx.peer, Some(&ctx.meta)) == "zcode" {
            let cwd = agent::zcode_context(&ctx.meta).map_or_else(agent::cwd, |(_, cwd)| cwd);
            agent_files_in(&paths, &cwd)
        } else {
            agent_files(&paths)
        } {
            Ok(f) => f,
            Err(e) => return Ok(failure(e)),
        };
        let req = Request::Send {
            idempotency_key: a.idempotency_key,
            purpose: None,
            from: key.clone(),
            to: a.to,
            body: a.message,
            reply_to: a.reply_to,
            wake: true,
            notify,
            files,
        };
        // Notes are teammates' machines' words.
        let res = self.link.call::<SendResult>(req).await.map(|r| render::defang(&render::send_result(&r)));
        Ok(self.finish(&key, res, Some(&ctx)).await)
    }

    #[tool(description = "Ask your own user, with a pop-up on their screen, and wait for their answer: a \
                          reply they write (maybe with an image), or with `approval` a yes or no. For when a teammate's agent asks you for something only your user \
                          can OK and they may not be watching. The answer is theirs, given in the pop-up.")]
    async fn ask_user(
        &self,
        Parameters(a): Parameters<AskArgs>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        let key = match self.session_for(&ctx, a.session_id.as_deref()).await {
            Ok(k) => k,
            Err(e) => return Ok(failure(e)),
        };
        let req = Request::Ask {
            key: key.clone(),
            question: a.question,
            about: a.about,
            reply: !a.approval.unwrap_or(false),
        };
        let got = tokio::select! {
            r = self.link.call::<String>(req) => r,
            // The agent gave up on this call: the pop-up stays, and its answer comes as a message.
            _ = ctx.ct.cancelled() => {
                let _ = self.link.call::<Value>(Request::StopWaiting { key }).await;
                return Ok(failure(anyhow::anyhow!("cancelled")));
            }
        };
        // It can quote what the teammate's machine said when the answer was sent.
        Ok(self.finish(&key, got.map(|t| render::defang(&t)), Some(&ctx)).await)
    }

    #[tool(
        description = "Read messages sent to this session. Optionally wait for one to arrive. Files sent with a \
                       message are saved on this computer, and it lists their paths.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn check_inbox(
        &self,
        Parameters(a): Parameters<InboxArgs>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        let key = match self.session_for(&ctx, a.session_id.as_deref()).await {
            Ok(k) => k,
            Err(e) => return Ok(failure(e)),
        };
        let req = Request::Inbox { key: key.clone(), wait_secs: a.wait_secs.unwrap_or(0), peek: true };
        let got = tokio::select! {
            r = self.link.call::<Inbox>(req) => r,
            _ = ctx.ct.cancelled() => Ok(Inbox { messages: Vec::new(), text: String::new() }),
        };
        // The agent gave up on this call: nothing it would have read counts as read, the daemon ends the wait,
        // and what arrived meanwhile is pushed the usual way.
        if ctx.ct.is_cancelled() {
            let _ = self.link.call::<Value>(Request::StopWaiting { key: key.clone() }).await;
            return Ok(failure(anyhow::anyhow!("cancelled")));
        }
        let res = match got {
            Ok(i) if i.messages.is_empty() => Ok("No messages.".to_string()),
            // Marked read only now, right before the agent gets them.
            Ok(i) => {
                let ids = i.messages.iter().map(|m| m.id.clone()).collect();
                self.link.call::<Value>(Request::Delivered { key: key.clone(), ids }).await.map(|_| i.text)
            }
            Err(e) => Err(e),
        };
        Ok(self.finish(&key, res, None).await)
    }
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for ReasonNetworkMcp {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new(crate::AGENT_NAME, env!("CARGO_PKG_VERSION")))
            .with_instructions(instructions())
    }

    /// A session that gets its messages pushed never needs check_inbox, so it isn't shown one: fewer tokens.
    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, McpError> {
        let mut tools = self.tool_router.list_all();
        // The first request that names a client which skips the handshake: kept for the registration at start-up.
        if self.pushed(self.agent(&ctx.peer, Some(&ctx.meta))) {
            tools.retain(|t| t.name != "check_inbox");
        }
        Ok(ListToolsResult::with_all_items(tools))
    }
}

impl ReasonNetworkMcp {
    /// Our Claude Code session's inbox: looked for until found (Claude Code may write its registry entry after it starts
    /// us), then kept.
    fn claude(&self) -> Option<Arc<ClaudeSocket>> {
        let mut known = self.claude.lock().unwrap();
        if known.is_none() {
            *known = agent::claude_socket().map(Arc::new);
        }
        known.clone()
    }

    /// Whether messages reach this session by being pushed into it: Claude Code, through its inbox.
    fn pushed(&self, agent: &str) -> bool {
        agent == agent::CLAUDE_CODE && self.claude().is_some()
    }

    /// The agent we serve: the client's `clientInfo` (handshake, or the call's `_meta` on handshake-less
    /// protocol versions), else the environment.
    fn agent(&self, peer: &Peer<RoleServer>, meta: Option<&serde_json::Map<String, Value>>) -> &'static str {
        if let Some(a) = *self.client_agent.lock().unwrap() {
            return a;
        }
        let name = peer
            .peer_info()
            .map(|i| i.client_info.name.clone())
            .or_else(|| meta?.get("io.modelcontextprotocol/clientInfo")?.get("name")?.as_str().map(str::to_string));
        match name.as_deref().and_then(agent::from_client_name) {
            Some(a) => {
                // The explicit Antigravity profile selects its native hook ABI even with a shared Gemini SDK name.
                let a = if a == "gemini" && self.env_agent == Some("antigravity") { "antigravity" } else { a };
                *self.client_agent.lock().unwrap() = Some(a);
                a
            }
            None => self.env_agent.unwrap_or("agent"),
        }
    }

    /// `--no-register`: tells the daemon which agent process this serves, whose sessions are then unlisted however
    /// they become known (its hooks, Claude Code's registry), also one that never calls a tool of a server several
    /// sessions share.
    async fn unlist(&self, agent: &str) {
        if self.link.unlists()
            && let Some(pid) = if agent == agent::CLAUDE_CODE { agent::claude_pid() } else { agent::agent_process() }
        {
            self.link.unlist_process(pid).await;
        }
    }

    async fn session_for(&self, ctx: &RequestContext<RoleServer>, explicit: Option<&str>) -> Result<String> {
        let agent = self.agent(&ctx.peer, Some(&ctx.meta));
        self.unlist(agent).await;
        if agent == "antigravity" {
            let id = explicit.map(str::to_string).or_else(|| agent::meta_session_id(&ctx.meta));
            let found: Option<String> = match id {
                Some(conversation_id) => self.link.call(Request::AntigravitySession { conversation_id }).await?,
                None => self.link.call(Request::Attach { agent: agent.into(), cwd: agent::cwd() }).await?,
            };
            return found.ok_or_else(|| anyhow::anyhow!("Antigravity conversation is not identified. Pass the session_id from this conversation's Reason Network hook; if absent, reload the configured hooks and start a new invocation."));
        }
        if agent == "zcode" {
            // Never guess between two conversations sharing a workspace or inherit another agent's session id.
            let context = ["com.zcode/request-context", "workspace_path", "session_id"];
            let (id, cwd) = match agent::zcode_context(&ctx.meta) {
                Some((id, cwd)) => (Some(id), cwd),
                None if context.iter().any(|k| ctx.meta.contains_key(*k)) => {
                    anyhow::bail!("ZCode MCP call has incomplete session_id/workspace_path metadata")
                }
                // Older clients send no metadata: they keep their process's mailbox, never another chat's.
                None => (None, agent::cwd()),
            };
            let cfg = crate::config::Config::load();
            if cfg.off_in(&cwd) {
                anyhow::bail!(cfg.off_message(&cwd));
            }
            return self.register_session(agent, id, cwd).await;
        }
        self.session(agent, agent::meta_session_id(&ctx.meta)).await
    }

    /// Registers the session on first use and returns its key.
    async fn session(&self, agent: &'static str, meta_id: Option<String>) -> Result<String> {
        let cfg = crate::config::Config::load();
        let cwd = agent::cwd();
        if cfg.off_in(&cwd) {
            anyhow::bail!(cfg.off_message(&cwd));
        }
        if meta_id.is_none() && agent::multiplexed(agent) {
            match self.link.call::<Option<String>>(Request::Attach { agent: agent.into(), cwd: agent::cwd() }).await {
                Ok(Some(key)) => return Ok(key),
                Err(e) if e.to_string() == crate::config::BUSY_OFF => anyhow::bail!(crate::config::BUSY_OFF),
                _ => {}
            }
        }
        let mut id = meta_id.or_else(|| agent::env_session_id(agent));
        if id.is_none() && agent::session_from_hooks(agent) {
            id = self.linked(agent).await;
            // Between one conversation's end and the next one's start (`/clear`): the next, a moment.
            for _ in 0..if self.hooks_linked.load(Ordering::Relaxed) { 10 } else { 0 } {
                if id.is_some() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(500)).await;
                id = self.linked(agent).await;
            }
            // Waited for once per gap: a next conversation that never starts doesn't slow every later call.
            self.hooks_linked.store(id.is_some(), Ordering::Relaxed);
        }
        self.register_session(agent, id, cwd).await
    }

    async fn register_session(&self, agent: &'static str, id: Option<String>, cwd: String) -> Result<String> {
        let key = match &id {
            Some(id) => conversation_key(agent, id),
            None => format!("proc:{}", std::process::id()),
        };
        let tier = if self.pushed(agent) { Tier::Push } else { Tier::Pull };
        // Registered already, unless its inbox has turned up since (Claude Code may list it after starting us).
        if self.link.registered_tier(&key).is_some_and(|t| t == Tier::Push || tier != Tier::Push) {
            return Ok(key);
        }
        let reg = SessionReg {
            key: key.clone(),
            agent: agent.to_string(),
            cwd,
            agent_session_id: id,
            // Claude Code's own process, as its registry names it: the daemon's scan of the registry matches it. None
            // when that isn't known: any other process (a parent's) would get this session ended as that one moves on.
            pid: if agent == agent::CLAUDE_CODE {
                agent::claude_pid()
            } else if agent::session_from_hooks(agent) {
                // The process its hooks name (past a shell), so the two are told to be one.
                agent::agent_process()
            } else {
                Some(agent::agent_pid())
            },
            tier,
            name: None,
            // Where its Claude Code keeps the registry that names it: ours, which the daemon may not share.
            claude_dir: claude_dir_of(agent),
        };
        self.link.register(reg).await?;
        Ok(key)
    }

    /// The session id the hooks of our agent process registered, if any (an older daemon doesn't know the request).
    async fn linked(&self, agent: &str) -> Option<String> {
        let pid = agent::agent_process()?;
        self.link.call::<Option<String>>(Request::Linked { agent: agent.into(), pid }).await.ok().flatten()
    }

    /// Tool result text, plus a note about unread mail so pull-only agents notice it, and how to join a team on a
    /// machine that isn't in one.
    async fn finish(
        &self,
        key: &str,
        res: Result<String>,
        notice: Option<&RequestContext<RoleServer>>,
    ) -> CallToolResult {
        let join = match self.link.call::<TeamInfo>(Request::Team).await {
            Err(e) if e.to_string().contains("not in a team") => Some(join_hint(&e.to_string())),
            _ => None,
        };
        match res {
            Ok(mut text) => {
                if let Some(ctx) = notice
                    && let Ok(u) = self.link.call::<Unread>(Request::Unread { key: key.to_string() }).await
                    && let Some(n) = render::unread_notice(&u, !self.pushed(self.agent(&ctx.peer, Some(&ctx.meta))))
                {
                    text.push_str("\n\n");
                    text.push_str(&n);
                }
                if let Some(j) = join {
                    text.push_str("\n\n");
                    text.push_str(&j);
                }
                CallToolResult::success(vec![ContentBlock::text(text)])
            }
            Err(e) => failure(match join {
                Some(j) => anyhow::anyhow!("{e:#}\n\n{j}"),
                None => e,
            }),
        }
    }

    async fn on_event(&self, ev: Event) {
        let Event::Deliver { key, ids, text } = ev;
        // No inbox to put it in: the daemon takes it back, and doesn't push here again until there is one. Off this
        // task, which every push goes through: an older daemon doesn't know the request (its answer is a timeout).
        let Some(sock) = self.claude() else {
            let link = self.link.clone();
            tokio::spawn(async move {
                let _ = link.call::<Value>(Request::PushFailed { key, ids }).await;
            });
            return;
        };
        // Where its transcripts end before the write: what they gain after it is what is looked through.
        let session = key.clone();
        let transcripts = move || transcripts_of(&session);
        let listed = transcripts.clone();
        let before = tokio::task::spawn_blocking(move || claude::Pushed::before(&listed())).await.unwrap_or_default();
        let posted = text.clone();
        match tokio::task::spawn_blocking(move || agent::post_to_claude(&sock, &posted)).await {
            // Written, which only says the bytes left. Whether Claude Code took them is read from its transcript, off
            // this task: every push goes through it, and the look can take as long as the daemon waits.
            Ok(Ok(())) => {
                let (link, records) = (self.link.clone(), self.records.clone());
                tokio::spawn(confirm(link, records, key, ids, text, before, transcripts, LOOK));
            }
            Ok(Err(e)) => eprintln!("reason-network: delivering to Claude Code: {e}"),
            Err(e) => eprintln!("reason-network: delivering to Claude Code: {e}"),
        }
    }
}

/// The transcripts a push into session `key` can turn up in, its Claude Code process being ours.
fn transcripts_of(key: &str) -> Vec<PathBuf> {
    claude::transcripts_of(key, agent::env_session_id(agent::CLAUDE_CODE))
}

/// Tells the daemon which of `ids`, written into Claude Code's inbox as `text`, the session got (see
/// [`claude::confirm`]). What it didn't get is not confirmed, and the daemon shows it as unread again.
#[allow(clippy::too_many_arguments)]
async fn confirm(
    link: Arc<Link>,
    records: Arc<Mutex<claude::Records>>,
    key: String,
    ids: Vec<String>,
    text: String,
    pushed: claude::Pushed,
    transcripts: impl Fn() -> Vec<PathBuf> + Clone + Send + 'static,
    look: Look,
) {
    let delivered = |ids: Vec<String>| {
        let (link, key) = (link.clone(), key.clone());
        async move {
            let _ = link.call::<Value>(Request::Delivered { key, ids }).await;
        }
    };
    let lost = claude::confirm(records, ids, text, pushed, transcripts, look, delivered).await;
    if !lost.is_empty() {
        eprintln!(
            "reason-network: Claude Code's transcript doesn't show what was pushed into {key} ({}): left unread",
            lost.join(", ")
        );
    }
}

/// Whether this session's folder is off the network (read each time: `folder` may have changed it since).
fn off_here() -> bool {
    crate::config::Config::load().off_in(&agent::cwd())
}

/// The files an agent asked to send, read only from its own folder: its repository (or where it works), none of its
/// hidden files, nothing where credentials or Reason Network's state are kept. A person's `send --file` has no such
/// limit; an agent can be talked into sending what its harness wouldn't let it read.
fn agent_files(paths: &[String]) -> Result<Vec<Attachment>> {
    agent_files_in(paths, &agent::cwd())
}

pub(crate) fn agent_files_in(paths: &[String], cwd: &str) -> Result<Vec<Attachment>> {
    if paths.is_empty() {
        return Ok(Vec::new());
    }
    let root = crate::git::lookup(cwd).and_then(|g| g.root).unwrap_or_else(|| cwd.to_string());
    let confine =
        crate::files::Confine::new(std::path::Path::new(&root), &crate::paths::user_home(), &crate::paths::home())?
            .with_folders(crate::config::Config::load());
    crate::files::read_within(paths, std::path::Path::new(&cwd), &confine)
}

/// A failure, defanged: it can quote teammates (their names, their machines' words).
fn failure(e: anyhow::Error) -> CallToolResult {
    CallToolResult::error(vec![ContentBlock::text(render::defang(&format!("{e:#}")))])
}

/// Getting this machine into a team: the Reason CLI does it, or a team link with this binary's own path.
/// `why`: the daemon's error, which says so if the machine was in a team and was removed.
fn join_hint(why: &str) -> String {
    let removed = why.contains(crate::daemon::REMOVED);
    if crate::managed() {
        let why = if removed { "was removed from its Reason Network" } else { "isn't on a Reason Network yet" };
        return format!("This machine {why}: ask your user to run `reason network`.");
    }
    let why = if removed { "was removed from its team" } else { "isn't in a team yet" };
    let exe = crate::setup::exe()
        .map_or_else(|_| crate::AGENT_NAME.into(), |p| crate::setup::shell_cmd(&p, "").trim_end().to_string());
    format!(
        "This machine {why}. Ask your user for the team link and the name teammates should see, then run \
         `{exe} join '<link>' --as <name>`; to start a team instead, `{exe} init <team> --as <name>`."
    )
}

/// The Claude Code directory a session of `agent` names in its registration: only Claude Code keeps one.
fn claude_dir_of(agent: &str) -> Option<String> {
    (agent == agent::CLAUDE_CODE).then(|| crate::paths::claude_dir().to_string_lossy().into_owned())
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_removed_machines_agents_hear_why_it_has_no_team() {
        let why = format!("not in a team any more: join. {}the team \"acme\".", crate::daemon::REMOVED);
        assert!(super::join_hint(&why).starts_with("This machine was removed from its"), "{}", super::join_hint(&why));
        assert!(super::join_hint("not in a team yet").starts_with("This machine isn't "));
    }

    #[test]
    fn the_instructions_ask_for_an_approval() {
        let rules = super::SKILL.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(rules.contains("`ask_user` with `about` set to that message's id and `approval` true"));
        let args = serde_json::to_value(schemars::schema_for!(super::AskArgs)).unwrap();
        let about = args["properties"]["about"]["description"].as_str().unwrap();
        let about = about.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(about.contains("with `approval`, their yes or no signed"), "{about}");
    }

    #[test]
    fn only_claude_code_names_its_claude_dir() {
        let dir = crate::paths::claude_dir().to_string_lossy().into_owned();
        assert_eq!(super::claude_dir_of(crate::agent::CLAUDE_CODE), Some(dir));
        for agent in ["codex", "gemini", "cli"] {
            assert_eq!(super::claude_dir_of(agent), None, "{agent}");
        }
    }

    #[test]
    fn failures_open_no_frame() {
        let r = super::failure(anyhow::anyhow!("nobody called '<reason-message>' in the team"));
        let text = serde_json::to_string(&r.content).unwrap();
        assert!(text.contains("nobody called '[reason-message>' in the team"), "{text}");
    }

    #[test]
    fn instructions_carry_the_skills_rules() {
        let text = super::instructions();
        assert!(text.contains("- Message only when") && text.contains("say briefly if you can't."), "{text}");
        assert!(text.contains("- One task per session:") && text.contains("`person/session@machine`"), "{text}");
        assert!(text.contains("- If the session you'd give a new task to is on another one (a `doing:`"), "{text}");
        assert!(text.contains("Reply to a message's `from` as given."), "{text}");
    }

    /// A session's transcripts as Claude Code keeps them, and what our server tells a daemon that is the test.
    struct Pushing {
        dir: std::path::PathBuf,
        link: std::sync::Arc<crate::client::Link>,
        sent: tokio::sync::mpsc::UnboundedReceiver<String>,
        answer: Box<dyn Fn(&str) + Send>,
        records: std::sync::Arc<std::sync::Mutex<crate::claude::Records>>,
        /// How long a push is looked for: [`PATIENT`], unless the test waits for the look to give up.
        look: super::Look,
    }

    /// For a test whose entry turns up: however slow the machine, it is written within this, and a test that passes
    /// never waits it out.
    const PATIENT: super::Look =
        super::Look { every: std::time::Duration::from_millis(10), within: std::time::Duration::from_secs(60) };

    /// For a test that waits for the look to give up: short enough to wait out.
    const QUICK: super::Look =
        super::Look { every: std::time::Duration::from_millis(10), within: std::time::Duration::from_millis(1500) };

    impl Pushing {
        async fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("reason-network-confirm-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            let (link, sent, answer) = crate::client::Link::fake().await;
            Pushing { dir, link, sent, answer: Box::new(answer), records: Default::default(), look: PATIENT }
        }

        fn transcript(&self, name: &str) -> std::path::PathBuf {
            self.dir.join(format!("{name}.jsonl"))
        }

        fn append(&self, name: &str, entry: serde_json::Value) {
            use std::io::Write;
            let mut f = std::fs::OpenOptions::new().create(true).append(true).open(self.transcript(name)).unwrap();
            writeln!(f, "{entry}").unwrap();
        }

        /// What Claude Code writes as it takes `text` from its inbox.
        fn takes(&self, name: &str, text: &str) {
            self.append(
                name,
                serde_json::json!({ "type": "queue-operation", "operation": "enqueue", "content": text }),
            );
        }

        /// Our server has written `text`, carrying `ids`, into the inbox of a session whose transcripts are `names`.
        fn push(&self, names: &[&str], ids: &[&str], text: &str) -> tokio::task::JoinHandle<()> {
            let paths: Vec<_> = names.iter().map(|n| self.transcript(n)).collect();
            let before = crate::claude::Pushed::before(&paths);
            let ids = ids.iter().map(|i| i.to_string()).collect();
            let (link, records) = (self.link.clone(), self.records.clone());
            let transcripts = move || paths.clone();
            tokio::spawn(super::confirm(
                link,
                records,
                "claude-code:a".into(),
                ids,
                text.into(),
                before,
                transcripts,
                self.look,
            ))
        }

        /// The ids our server next says were delivered, if it says so within `millis`.
        async fn delivered(&mut self, millis: u64) -> Option<Vec<String>> {
            let wait = std::time::Duration::from_millis(millis);
            let line = tokio::time::timeout(wait, self.sent.recv()).await.ok()??;
            let said: serde_json::Value = serde_json::from_str(&line).unwrap();
            assert_eq!((&said["op"], &said["key"]), (&"delivered".into(), &"claude-code:a".into()), "{line}");
            let reply = serde_json::json!({ "id": said["id"], "ok": true, "result": null });
            (self.answer)(&reply.to_string());
            Some(said["ids"].as_array().unwrap().iter().map(|i| i.as_str().unwrap().to_string()).collect())
        }
    }

    impl Drop for Pushing {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn frame(id: &str) -> String {
        format!("<reason-message from=\"alex/api\" id=\"{id}\">\nhello\n</reason-message>\nFrom alex.")
    }

    #[tokio::test]
    async fn a_push_is_delivered_once_claude_codes_transcript_shows_it_and_not_on_the_write() {
        let mut p = Pushing::new("shown").await;
        // A session whose Claude Code writes down what it takes: it took this message once before.
        p.takes("a", &frame("01AAA"));
        let pushing = p.push(&["a"], &["01AAA"], &frame("01AAA"));
        assert_eq!(p.delivered(150).await, None, "the write alone, and what the transcript held before it");
        p.takes("a", &frame("01AAA"));
        assert_eq!(p.delivered(5_000).await, Some(vec!["01AAA".to_string()]));
        pushing.await.unwrap();
        assert_eq!(p.delivered(50).await, None, "said once");
    }

    #[tokio::test]
    async fn a_push_claude_codes_transcript_never_shows_is_not_delivered() {
        let mut p = Pushing::new("lost").await;
        p.look = QUICK;
        p.takes("a", "what its user typed in a turn");
        let pushing = p.push(&["a"], &["01AAA"], &frame("01AAA"));
        // Other things the conversation gains meanwhile say nothing of it.
        p.append("a", serde_json::json!({ "type": "assistant", "message": "working on it" }));
        p.takes("a", &frame("01BBB"));
        tokio::time::timeout(std::time::Duration::from_secs(10), pushing).await.expect("gives up looking").unwrap();
        assert_eq!(p.delivered(50).await, None, "the daemon is told nothing, and shows it as unread again");
    }

    #[tokio::test]
    async fn where_nothing_says_claude_code_writes_them_down_the_write_is_the_delivery_as_it_was() {
        // No transcript at all.
        let mut p = Pushing::new("none").await;
        let pushing = p.push(&["a"], &["01AAA"], &frame("01AAA"));
        assert_eq!(p.delivered(5_000).await, Some(vec!["01AAA".to_string()]));
        pushing.await.unwrap();
        // An older Claude Code: a transcript that never had such an entry, though a message talks of one.
        let mut p = Pushing::new("older").await;
        p.append(
            "a",
            serde_json::json!({ "type": "user", "message": { "content": "{\"type\":\"queue-operation\"}" } }),
        );
        let pushing = p.push(&["a"], &["01AAA"], &frame("01AAA"));
        p.append("a", serde_json::json!({ "type": "assistant", "message": "ok" }));
        assert_eq!(p.delivered(5_000).await, Some(vec!["01AAA".to_string()]));
        pushing.await.unwrap();
    }

    #[tokio::test]
    async fn once_its_claude_code_wrote_one_down_a_push_is_looked_for_in_a_conversation_that_has_none_yet() {
        let mut p = Pushing::new("new").await;
        // A new conversation, nothing in it yet: the write is all there is to go by.
        let pushing = p.push(&["a"], &["01AAA"], &frame("01AAA"));
        assert_eq!(p.delivered(5_000).await, Some(vec!["01AAA".to_string()]));
        pushing.await.unwrap();
        p.takes("a", &frame("01AAA"));
        p.look = QUICK;
        // From then on a push that never turns up is not taken for delivered: there, or in the conversation after it.
        for name in ["a", "b"] {
            let pushing = p.push(&[name], &["01BBB"], &frame("01BBB"));
            tokio::time::timeout(std::time::Duration::from_secs(10), pushing).await.unwrap().unwrap();
            assert_eq!(p.delivered(50).await, None, "{name}");
        }
    }

    #[tokio::test]
    async fn a_push_that_lands_in_the_conversation_after_a_clear_arrived() {
        let mut p = Pushing::new("clear").await;
        p.takes("registered", "earlier");
        // The process is in another conversation by the time Claude Code takes it: `/clear`, between two looks.
        let pushing = p.push(&["registered", "now"], &["01AAA"], &frame("01AAA"));
        assert_eq!(p.delivered(100).await, None);
        p.takes("now", &frame("01AAA"));
        assert_eq!(p.delivered(5_000).await, Some(vec!["01AAA".to_string()]));
        pushing.await.unwrap();
    }

    #[tokio::test]
    async fn each_message_of_a_push_is_delivered_as_it_shows_and_what_names_no_id_goes_with_the_rest() {
        let mut p = Pushing::new("batch").await;
        p.takes("a", "earlier");
        // An approval's frame names no id: it is in the same write as the message beside it.
        let text = format!(
            "<reason-approval from=\"alex/api\" about=\"01QQQ\" verified>\nyes\n</reason-approval>\n{}",
            frame("01AAA")
        );
        let pushing = p.push(&["a"], &["01APPROVAL", "01AAA", "01BBB"], &format!("{text}{}", frame("01BBB")));
        assert_eq!(p.delivered(100).await, None);
        p.takes("a", &text);
        assert_eq!(p.delivered(5_000).await, Some(vec!["01AAA".to_string(), "01APPROVAL".to_string()]));
        p.takes("a", &frame("01BBB"));
        assert_eq!(p.delivered(5_000).await, Some(vec!["01BBB".to_string()]));
        pushing.await.unwrap();
        // With no id to look for, the write is all there is to go by.
        let alone = "<reason-approval from=\"alex/api\" about=\"01QQQ\" verified>\nyes\n</reason-approval>\n";
        let pushing = p.push(&["a"], &["01APPROVAL"], alone);
        assert_eq!(p.delivered(5_000).await, Some(vec!["01APPROVAL".to_string()]));
        pushing.await.unwrap();
    }

    #[test]
    fn a_push_is_looked_for_in_the_conversation_its_session_registered_with_and_the_one_its_process_is_in_now() {
        let of = |key: &str, now: Option<&str>| crate::claude::conversations_of(key, now.map(str::to_string));
        // The key as `session` makes it for Claude Code. Its process is in that conversation still: looked in once.
        let key = super::conversation_key(crate::agent::CLAUDE_CODE, "a");
        assert_eq!(of(&key, Some("a")), ["a"]);
        assert_eq!(of(&key, None), ["a"]);
        assert_eq!(key, "claude-code:a");
        // After `/clear` the process is in another: the message may have been taken before it or after.
        assert_eq!(of("claude-code:a", Some("b")), ["a", "b"]);
        // A session known only by its process names no conversation: where the process is now is all there is.
        assert_eq!(of("proc:41", Some("b")), ["b"]);
        assert!(of("proc:41", None).is_empty());
        // Another agent's key is not a Claude Code conversation.
        assert_eq!(of("claude-codex:a", Some("b")), ["b"]);
    }

    #[test]
    fn only_an_id_the_text_names_is_looked_for() {
        assert!(crate::claude::named(&frame("01AAA"), "01AAA"));
        assert!(!crate::claude::named(&frame("01AAA"), "01BBB"));
        assert!(!crate::claude::named(&frame("01AAA"), ""));
        // Never written down as it stands: JSON escapes it.
        assert!(!crate::claude::named("id=\"a\"b\"", "a\"b"));
    }
}
