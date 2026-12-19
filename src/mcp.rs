//! `reason-network mcp`: the stdio MCP server an agent spawns. A thin client of the daemon.

use crate::{
    agent::{self, ClaudeSocket},
    claude,
    client::Link,
    proto::*,
    render,
};
use anyhow::Result;
use rmcp::{
    ErrorData as McpError, Peer, RoleServer, ServerHandler, ServiceExt,
    handler::server::{router::tool::ToolRouter, wrapper::Parameters},
    model::{
        CallToolResult, ContentBlock, Implementation, InitializeRequestParams, InitializeResult, ListToolsResult,
        PaginatedRequestParams, ServerCapabilities, ServerConfig,
    },
    service::RequestContext,
    tool, tool_handler, tool_router,
    transport::stdio,
};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::Value;
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::sync::mpsc;

/// How agents should use Reason Network, kept once: in the skill, for agents with the tools and without.
const SKILL: &str = include_str!("skill.md");

/// The rule only a Claude Code session that confirms what is pushed into it follows (see
/// [`SessionReg::enqueue_ack`]).
const ACK_RULE: &str = "- A message pushed to you ends with a line naming `acknowledge_delivery` and its ids: call it \
                        with those ids, so the message counts as received. Until you do, it is pushed again under the \
                        same `id`: that is the same message, to acknowledge again and not to act on twice.";

fn instructions(confirms: bool) -> String {
    // Windows checkouts may have turned the file's line ends into \r\n.
    let rules = SKILL.split_once("## How to behave").map_or(String::new(), |(_, r)| r.trim().replace('\r', ""));
    let ack = if confirms { format!("\n{ACK_RULE}") } else { String::new() };
    format!("Reason Network connects you with your teammates' coding agents.\n\n{rules}{ack}")
}

/// The tool only a Claude Code session that confirms its pushes is shown: no other session's pushes wait for it.
const ACK_TOOL: &str = "acknowledge_delivery";

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ListArgs {
    /// Antigravity: the conversation id supplied by your Reason Network hook. Other agents omit it.
    #[serde(default)]
    pub session_id: Option<String>,
    /// Only sessions matching this text (person, session, agent, repo, branch, directory or what it's doing).
    #[serde(default)]
    pub filter: Option<String>,
    /// Also list sessions that went offline in the last day.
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
    /// Paths of text files in your working folder or repository to send with it (markdown, code, JSON, logs, config; no
    /// binaries, no hidden files): at most 10, 256 KB each, 512 KB in all. The recipient gets copies.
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
pub struct AckArgs {
    /// The ids named by the `acknowledge_delivery` line that ends the messages pushed into this conversation.
    pub ids: Vec<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct AskArgs {
    /// Antigravity: the conversation id supplied by your Reason Network hook. Other agents omit it.
    #[serde(default)]
    pub session_id: Option<String>,
    /// What they need to decide: who asks for what, and why.
    pub question: String,
    /// When it's about a teammate's message, its id (the `id="…"` of their `<reason-message>`): your user sees that
    /// request in the pop-up, and its sender gets the answer signed by this machine.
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
    /// Claude Code's settings let it call [`ACK_TOOL`] without asking, as `setup` leaves them (read once, as we
    /// start). Only then does a Claude Code session confirm what is pushed into it: one set up before the tool was
    /// there would be asked for a permission it never gave, in a terminal maybe nobody watches, so it is served as it
    /// always was until `setup` runs again.
    ack_allowed: bool,
    tool_router: ToolRouter<Self>,
}

pub async fn run() -> Result<()> {
    let (tx, mut events) = mpsc::unbounded_channel();
    let server = ReasonNetworkMcp {
        link: Link::new(Some(tx)),
        env_agent: agent::detect_env(),
        claude: Default::default(),
        client_agent: Default::default(),
        hooks_linked: Default::default(),
        ack_allowed: claude::allows(ACK_TOOL, &agent::cwd()),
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
        tokio::time::sleep(Duration::from_secs(3)).await;
        let agent = s.agent(&peer, None);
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
        description = "Check your outgoing messages without resending: queued, accepted, handed_to_agent, replied, rejected or expired. Remote agent handoff may be unobserved; accepted does not mean read. Any session on the sending machine can check a message; one another session sent names it as sentBy. Receipts become unknown after seven days.",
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
        Ok(self.finish(&key, result, true).await)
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
        let req = Request::Who { me: Some(key.clone()), filter: a.filter, all: a.all.unwrap_or(false) };
        let res = self.link.call::<Directory>(req).await.map(|d| render::directory_for_agent(&d));
        Ok(self.finish(&key, res, true).await)
    }

    #[tool(description = "Send a message to one teammate's agent session, optionally with small text files.")]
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
        let files = match agent_files(&a.files.unwrap_or_default()) {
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
        Ok(self.finish(&key, res, true).await)
    }

    #[tool(description = "Confirm that messages pushed into this conversation reached you: pass the ids the line \
                       after them names. Only for those: what check_inbox returned is received already. Acknowledging \
                       an id again is harmless.")]
    async fn acknowledge_delivery(
        &self,
        Parameters(a): Parameters<AckArgs>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        let key = match self.session_for(&ctx, None).await {
            Ok(k) => k,
            Err(e) => return Ok(failure(e)),
        };
        let res = self.acknowledge(&key, a.ids).await;
        Ok(self.finish(&key, res.map(|()| "Acknowledged.".to_string()), true).await)
    }

    #[tool(description = "Ask your own user, with a pop-up on their screen, and wait for their answer: approve or \
                          deny, maybe with a note. For when a teammate's agent asks you for something only your user \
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
        let req = Request::Ask { key: key.clone(), question: a.question, about: a.about };
        let got = tokio::select! {
            r = self.link.call::<String>(req) => r,
            // The agent gave up on this call: the pop-up stays, and its answer comes as a message.
            _ = ctx.ct.cancelled() => {
                let _ = self.link.call::<Value>(Request::StopWaiting { key }).await;
                return Ok(failure(anyhow::anyhow!("cancelled")));
            }
        };
        // It can quote what the teammate's machine said when the answer was sent.
        Ok(self.finish(&key, got.map(|t| render::defang(&t)), true).await)
    }

    #[tool(
        description = "Read messages sent to this session. Optionally wait for one to arrive. Text files sent with a \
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
        Ok(self.finish(&key, res, false).await)
    }
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for ReasonNetworkMcp {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new(crate::AGENT_NAME, env!("CARGO_PKG_VERSION")))
            .with_instructions(instructions(self.confirms(self.env_agent.unwrap_or("agent"))))
    }

    /// As the default, with the instructions for the agent the client says it is.
    async fn initialize(
        &self,
        request: InitializeRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<InitializeResult, McpError> {
        context.peer.set_peer_info(request.clone());
        let mut info = self.negotiate_initialize(&request)?;
        info.instructions = Some(instructions(self.confirms(self.agent(&context.peer, None))));
        Ok(info)
    }

    /// A session that gets its messages pushed never needs check_inbox, so it isn't shown one: fewer tokens. Unless it
    /// confirms its pushes itself: then it is shown the tool for that, which no other session is, and keeps
    /// check_inbox, where a push it never confirms is left for it.
    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, McpError> {
        let mut tools = self.tool_router.list_all();
        let agent = self.agent(&ctx.peer, None);
        let (confirms, pushed) = (self.confirms(agent), self.pushed(agent));
        tools.retain(|t| shown(&t.name, confirms, pushed));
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

    /// Whether this session confirms what is pushed into it itself ([`SessionReg::enqueue_ack`]): Claude Code, where
    /// its settings let it call the tool for that without asking.
    fn confirms(&self, agent: &str) -> bool {
        agent == agent::CLAUDE_CODE && self.ack_allowed
    }

    /// Tells the daemon that the pushed messages `ids` reached session `key`.
    async fn acknowledge(&self, key: &str, ids: Vec<String>) -> Result<()> {
        if !self.link.confirms_enqueue(key) {
            // The daemon doesn't wait for it (an older one knows no such request, and this session may not have
            // asked): it took the push itself for the delivery, and nothing is left to confirm.
            return Ok(());
        }
        self.link.call::<Value>(Request::Enqueued { key: key.to_string(), ids }).await.map(|_| ())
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

    async fn session_for(&self, ctx: &RequestContext<RoleServer>, explicit: Option<&str>) -> Result<String> {
        let agent = self.agent(&ctx.peer, Some(&ctx.meta));
        if agent == "antigravity" {
            let id = explicit.map(str::to_string).or_else(|| agent::meta_session_id(&ctx.meta));
            let found: Option<String> = match id {
                Some(conversation_id) => self.link.call(Request::AntigravitySession { conversation_id }).await?,
                None => self.link.call(Request::Attach { agent: agent.into(), cwd: agent::cwd() }).await?,
            };
            return found.ok_or_else(|| anyhow::anyhow!("Antigravity conversation is not identified. Pass the session_id from this conversation's Reason Network hook; if absent, reload the configured hooks and start a new invocation."));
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
        let key = match &id {
            Some(id) => format!("{agent}:{id}"),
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
            cwd: agent::cwd(),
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
            // Its pushes are attempts until the session confirms them with `acknowledge_delivery`, where it can.
            enqueue_ack: self.confirms(agent),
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
    async fn finish(&self, key: &str, res: Result<String>, notice: bool) -> CallToolResult {
        let join = match self.link.call::<TeamInfo>(Request::Team).await {
            Err(e) if e.to_string().contains("not in a team") => Some(join_hint()),
            _ => None,
        };
        match res {
            Ok(mut text) => {
                if notice
                    && let Ok(u) = self.link.call::<Unread>(Request::Unread { key: key.to_string() }).await
                    && let Some(n) = render::unread_notice(&u)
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
        let Event::Deliver { key, ids, text, enqueue_ack } = ev;
        // No inbox to put it in: the daemon takes it back, and doesn't push here again until there is one. Off this
        // task, which every push goes through: an older daemon doesn't know the request (its answer is a timeout).
        let Some(sock) = self.claude() else {
            let link = self.link.clone();
            tokio::spawn(async move {
                let _ = link.call::<Value>(Request::PushFailed { key, ids }).await;
            });
            return;
        };
        match tokio::task::spawn_blocking(move || agent::post_to_claude(&sock, &text)).await {
            // The daemon waits for the session to confirm this push itself (`acknowledge_delivery`): the write is
            // an attempt. Any other daemon (an older one) takes the write for the delivery, as before.
            Ok(Ok(())) if enqueue_ack => {}
            Ok(Ok(())) => {
                let _ = self.link.call::<Value>(Request::Delivered { key, ids }).await;
            }
            Ok(Err(e)) => eprintln!("reason-network: delivering to Claude Code: {e}"),
            Err(e) => eprintln!("reason-network: delivering to Claude Code: {e}"),
        }
    }
}

/// Whether a session is shown `tool`: one that `confirms` its pushes itself, or has its messages `pushed` into it.
fn shown(tool: &str, confirms: bool, pushed: bool) -> bool {
    match tool {
        ACK_TOOL => confirms,
        "check_inbox" => confirms || !pushed,
        _ => true,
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
    let root = crate::git::lookup(cwd).root.unwrap_or_else(|| cwd.to_string());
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
fn join_hint() -> String {
    if crate::managed() {
        return "This machine isn't on a Reason Network yet: ask your user to run `reason network`.".into();
    }
    let exe = crate::setup::exe()
        .map_or_else(|_| crate::AGENT_NAME.into(), |p| crate::setup::shell_cmd(&p, "").trim_end().to_string());
    format!(
        "This machine isn't in a team yet. Ask your user for the team link and the name teammates should see, then run \
         `{exe} join '<link>' --as <name>`; to start a team instead, `{exe} init <team> --as <name>`."
    )
}

/// The Claude Code directory a session of `agent` names in its registration: only Claude Code keeps one.
fn claude_dir_of(agent: &str) -> Option<String> {
    (agent == agent::CLAUDE_CODE).then(|| crate::paths::claude_dir().to_string_lossy().into_owned())
}

/// Claude Code's server as [`run`] builds it, for tests that join it to a daemon.
#[cfg(all(test, unix))]
impl ReasonNetworkMcp {
    /// One whose daemon is `link` and whose session's inbox is `inbox`, in a Claude Code whose user's settings are the
    /// file `settings`.
    pub(crate) fn for_claude_code(link: Arc<Link>, inbox: ClaudeSocket, settings: &std::path::Path) -> Self {
        ReasonNetworkMcp {
            link,
            env_agent: Some(agent::CLAUDE_CODE),
            claude: Arc::new(Mutex::new(Some(Arc::new(inbox)))),
            client_agent: Default::default(),
            hooks_linked: Default::default(),
            ack_allowed: claude::allows_in(settings, &[], ACK_TOOL),
            tool_router: ReasonNetworkMcp::tool_router(),
        }
    }

    /// Registers conversation `id`, as the server does on its own a moment after it starts. Returns its key.
    pub(crate) async fn register_conversation(&self, id: &str) -> Result<String> {
        self.session(agent::CLAUDE_CODE, Some(id.to_string())).await
    }

    /// Takes a push from the daemon.
    pub(crate) async fn take(&self, ev: Event) {
        self.on_event(ev).await
    }

    /// What the `acknowledge_delivery` tool does with `ids`.
    pub(crate) async fn acknowledge_pushed(&self, key: &str, ids: Vec<String>) -> Result<()> {
        self.acknowledge(key, ids).await
    }

    /// The tools Claude Code is shown, and the instructions it is given.
    pub(crate) fn shown_to_claude_code(&self) -> (Vec<String>, String) {
        let (confirms, pushed) = (self.confirms(agent::CLAUDE_CODE), self.pushed(agent::CLAUDE_CODE));
        let tools = self.tool_router.list_all().into_iter().map(|t| t.name.to_string());
        (tools.filter(|t| shown(t, confirms, pushed)).collect(), instructions(confirms))
    }
}

#[cfg(test)]
mod tests {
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
        let text = super::instructions(false);
        assert!(text.contains("- Message only when") && text.contains("say briefly if you can't."), "{text}");
        assert!(text.contains("- One task per session:") && text.contains("`person/session@machine`"), "{text}");
        assert!(text.contains("- If the session you'd give a new task to is on another one (a `doing:`"), "{text}");
        assert!(text.contains("Reply to a message's `from` as given."), "{text}");
    }

    /// What our server does with a push once it has written it into Claude Code's inbox: to a daemon that waits for
    /// the session to confirm it, nothing; to any other (an older one, whose event doesn't say), `delivered`, as before.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_write_into_claude_code_is_the_delivery_unless_the_daemon_waits_for_the_session_to_confirm_it() {
        use super::*;
        use std::io::Read;
        for (event, waits) in [
            (r#"{"event":"deliver","key":"claude-code:a","ids":["01M"],"text":"hello"}"#, false),
            (r#"{"event":"deliver","key":"claude-code:a","ids":["01M"],"text":"hello","enqueue_ack":true}"#, true),
        ] {
            let dir = std::env::temp_dir().join(format!("rn-mcp-{}", ulid::Ulid::generate()));
            std::fs::create_dir_all(&dir).unwrap();
            let path = dir.join("s");
            let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
            let posted = tokio::task::spawn_blocking(move || {
                let mut text = String::new();
                listener.accept().unwrap().0.read_to_string(&mut text).unwrap();
                text
            });
            let (link, mut sent, answer) = Link::fake().await;
            let server = ReasonNetworkMcp {
                link,
                env_agent: Some(agent::CLAUDE_CODE),
                claude: Arc::new(Mutex::new(Some(Arc::new(ClaudeSocket { path, token: None })))),
                client_agent: Default::default(),
                hooks_linked: Default::default(),
                ack_allowed: waits,
                tool_router: ReasonNetworkMcp::tool_router(),
            };
            let event: Event = serde_json::from_str(event).unwrap();
            let pushing = tokio::spawn(async move { server.on_event(event).await });
            assert!(posted.await.unwrap().contains("hello"));
            let _ = std::fs::remove_dir_all(dir);
            if waits {
                pushing.await.unwrap();
                assert!(sent.try_recv().is_err(), "the session confirms it, not the write");
                continue;
            }
            let line = tokio::time::timeout(Duration::from_secs(10), sent.recv()).await.unwrap().unwrap();
            let said: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(
                (&said["op"], &said["key"], &said["ids"][0]),
                (&"delivered".into(), &"claude-code:a".into(), &"01M".into())
            );
            answer(&serde_json::to_string(&Reply::ok(said["id"].as_u64().unwrap(), Value::Null)).unwrap());
            pushing.await.unwrap();
        }
    }

    #[test]
    fn only_a_claude_code_session_whose_settings_allow_it_is_told_to_confirm_its_pushes_and_shown_the_tool() {
        use super::{ACK_RULE, ACK_TOOL, ReasonNetworkMcp, instructions, shown};
        let claude = crate::agent::CLAUDE_CODE;
        assert!(ReasonNetworkMcp::tool_router().list_all().iter().any(|t| t.name == ACK_TOOL));
        let server = |ack_allowed| ReasonNetworkMcp {
            link: crate::client::Link::existing(),
            env_agent: None,
            claude: Default::default(),
            client_agent: Default::default(),
            hooks_linked: Default::default(),
            ack_allowed,
            tool_router: ReasonNetworkMcp::tool_router(),
        };
        // As on main: no rule about it, no tool for it, and no check_inbox where messages are pushed.
        let main = instructions(false);
        assert!(!main.contains(ACK_TOOL));
        assert_eq!(instructions(true), format!("{main}\n{ACK_RULE}"));
        assert!(ACK_RULE.contains(ACK_TOOL));
        for agent in [claude, "codex", "hermes", "antigravity", "gemini", "cursor", "agent"] {
            assert!(!server(false).confirms(agent), "{agent}: its settings don't allow the tool");
            assert_eq!(server(true).confirms(agent), agent == claude, "{agent}");
        }
        for pushed in [true, false] {
            assert!(!shown(ACK_TOOL, false, pushed));
            assert_eq!(shown("check_inbox", false, pushed), !pushed);
            // A push it never confirms waits in its inbox: it keeps the tool that reads it.
            assert!(shown(ACK_TOOL, true, pushed) && shown("check_inbox", true, pushed));
            for confirms in [true, false] {
                assert!(shown("send_message", confirms, pushed) && shown("list_team", confirms, pushed));
            }
        }
    }
}
