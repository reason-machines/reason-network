//! Who is where: this machine's sessions, teammates' sessions (from their presence), and resolving an address
//! like `alice/api-cursor`, `repo:api` or `*` to recipients.

use super::Daemon;
use crate::{
    CLI, agent,
    claude::{self, ClaudeSession},
    doing,
    git::GitInfo,
    net::{Presence, Remote},
    proto::*,
    store::Remembered,
    util,
};
use anyhow::{Result, bail};
use iroh::EndpointId;
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

/// How many offline names (`known`, and `kept`) presence carries: what teammates' machines take.
const PRESENCE_NAMES: usize = 100;

/// A resolved recipient.
pub(super) enum Target {
    /// A session on this machine; `key` is set when it is running.
    Session { address: String, key: Option<String> },
    /// A session or person on a teammate's machine.
    Remote { address: String, machine: EndpointId, machine_name: String, online: bool },
}

impl Target {
    pub(super) fn address(&self) -> String {
        match self {
            Target::Session { address, .. } | Target::Remote { address, .. } => address.clone(),
        }
    }

    /// Its address as a message from it shows here, which a receipt names: a teammate's terminal with its machine.
    pub(super) fn shown_address(&self) -> String {
        match self {
            Target::Session { address, .. } => address.clone(),
            Target::Remote { address, machine_name, .. } => crate::render::shown_from(address, machine_name),
        }
    }
}

/// Something an address can match.
struct Cand {
    person: String,
    name: String,
    machine: String,
    live: bool,
    repo: Option<String>,
    place: Place,
    /// For the default name a session here went by before its title named it, the name it goes by now: it reaches that
    /// session by name only.
    former: Option<String>,
    /// A session here that is in no directory (`mcp --no-register`): in no group, reached by its name only.
    unlisted: bool,
}

enum Place {
    Local(Option<String>),
    Remote(EndpointId, bool),
}

impl Daemon {
    /// This machine's sessions: running ones, plus (if `unmanaged`) Claude Code sessions without Reason Network. Finished
    /// Reason sessions (see `Live::finished`) only where `me`, a session here, asks: without one the rows may be for a
    /// teammate, as presence is, and the `who` with which the CLI's relay answers Reason's cloud agents.
    pub(super) async fn local_rows(self: &Arc<Self>, me: Option<&str>, unmanaged: bool) -> Result<Vec<SessionInfo>> {
        // Sessions of Claude Code run with another `CLAUDE_CONFIG_DIR` than ours are listed in that directory.
        let dirs: Vec<std::path::PathBuf> = {
            let g = self.inner.lock().unwrap();
            g.live.values().filter_map(|l| l.reg.claude_dir.as_ref().map(std::path::PathBuf::from)).collect()
        };
        let claude = self.shared(tokio::task::spawn_blocking(move || claude::scan_in(&dirs)).await?);
        let mut cwds: Vec<String> = self.inner.lock().unwrap().live.values().map(|l| l.reg.cwd.clone()).collect();
        cwds.extend(claude.iter().filter_map(|c| c.cwd.clone()));
        cwds.sort();
        cwds.dedup();
        // All at once: each lookup has a deadline, and one slow folder mustn't add up with the others.
        let lookups: Vec<_> = cwds
            .into_iter()
            .map(|cwd| {
                let this = self.clone();
                tokio::spawn(async move {
                    let info = this.git(&cwd).await;
                    (cwd, info)
                })
            })
            .collect();
        let mut gits: HashMap<String, GitInfo> = HashMap::new();
        for lookup in lookups {
            if let Ok((cwd, info)) = lookup.await {
                gits.insert(cwd, info);
            }
        }

        // With Claude Code on Reason Network, every open Claude session is on it: sessions started before Reason Network was set
        // up have no Reason Network tools, but take messages through their own socket and reply with the CLI.
        if claude::wired() {
            self.claude_scanned(&claude, &gits, util::now_ms());
        }
        // A Claude Code session someone renamed goes by that name here too, and a title never renames it.
        let renames: Vec<(String, String)> = {
            let g = self.inner.lock().unwrap();
            let chosen: Vec<(String, String)> = g
                .live
                .iter()
                .filter_map(|(k, l)| {
                    let name = util::slug(claude.iter().find(|c| claude_match(c, &l.reg))?.chosen_name()?);
                    (!name.is_empty()).then(|| (k.clone(), name))
                })
                .collect();
            for (key, name) in &chosen {
                if g.live[key].name == *name {
                    let _ = g.store.settle_name(key);
                }
            }
            chosen.into_iter().filter(|(k, n)| g.live[k].name != *n).collect()
        };
        for (key, name) in renames {
            let _ = self.set_status(&key, None, Some(name), super::sessions::Rename::Automatic);
        }
        // What each session is doing, from what its agent records anyway (title, task in progress).
        let sources: Vec<(String, doing::Source)> = {
            let g = self.inner.lock().unwrap();
            let live = g.live.iter().map(|(k, l)| {
                let session = claude.iter().find(|c| claude_match(c, &l.reg)).and_then(|c| c.session_id.clone());
                let session = session.or_else(|| l.reg.agent_session_id.clone());
                let source = doing::Source {
                    agent: l.reg.agent.clone(),
                    session,
                    transcript: l.transcript.clone(),
                    codex_home: l.codex_home.clone().map(Into::into),
                };
                (k.clone(), source)
            });
            let unmanaged = claude.iter().map(|c| {
                let source = doing::Source {
                    agent: agent::CLAUDE_CODE.into(),
                    session: c.session_id.clone(),
                    transcript: None,
                    codex_home: None,
                };
                (format!("pid:{}", c.pid), source)
            });
            live.chain(unmanaged).collect()
        };
        let (doings, titles): (HashMap<String, String>, HashMap<String, String>) =
            tokio::task::spawn_blocking(move || {
                let mut doings = HashMap::new();
                let mut titles = HashMap::new();
                for (k, s) in sources {
                    if let Some(t) = doing::title(&s) {
                        titles.insert(k.clone(), t);
                    }
                    if let Some(d) = doing::of(&s) {
                        doings.insert(k, d);
                    }
                }
                (doings, titles)
            })
            .await?;
        self.name_after_titles(&titles);
        self.end_codex_turns().await?;

        let mut g = self.inner.lock().unwrap();
        self.prune(&mut g);
        for l in g.live.values_mut() {
            if let Some(info) = gits.get(&l.reg.cwd) {
                l.git = info.clone();
            }
        }
        let mut rows = Vec::new();
        // Claude Code processes with a session here; and those a `mcp --no-register` server serves, which have none
        // yet and are not to be shown as sessions without Reason Network either.
        let mut matched: HashSet<u32> = g.unlisted_conns.values().flatten().copied().collect();
        for l in g.live.values() {
            let mut row = self.row(&l.name, &l.reg.agent, &l.reg.cwd, Some(&l.git));
            row.since = Some(l.since);
            if let Some((st, at)) = &l.status {
                row.status = st.clone();
                row.since = Some(*at);
            }
            // Claude Code's registry knows whether the session is busy or idle.
            let in_registry = claude.iter().find(|c| claude_match(c, &l.reg));
            matched.extend(in_registry.map(|c| c.pid));
            // In no directory (`mcp --no-register`): no row, nor one for its Claude Code process.
            if l.unlisted || (l.finished && me.is_none()) {
                continue;
            }
            if let Some(c) = in_registry
                && let Some(st) = &c.status
            {
                row.status = st.clone();
                row.since = c.status_updated_at.or(row.since);
            }
            row.doing = l.doing.clone().or_else(|| doings.get(&l.reg.key).cloned());
            row.tier = l.reg.tier;
            row.unread = g.store.unread_count(&row.address)?;
            row.is_me = me == Some(l.reg.key.as_str());
            row.reason_session = l.reg.agent_session_id.clone().filter(|_| l.reg.agent == "reason");
            rows.push(row);
        }
        if unmanaged {
            for c in claude.iter().filter(|c| !c.elsewhere && !matched.contains(&c.pid)) {
                let cwd = c.cwd.clone().unwrap_or_default();
                let name = c.label().unwrap_or_else(|| format!("claude-{}", c.pid));
                let mut row = self.row(&name, agent::CLAUDE_CODE, &cwd, gits.get(&cwd));
                row.status = c.status.clone().unwrap_or_else(|| "live".into());
                row.since = c.status_updated_at.or(c.started_at);
                row.doing = doings.get(&format!("pid:{}", c.pid)).cloned();
                rows.push(row);
            }
        }
        Ok(rows)
    }

    /// A session still on the name it got for asking none (`api-claude`, `api-claude-3`) goes by its folder and what
    /// its conversation is about once its agent has titled it (`api-fix-the-login-bug`), so the chats in one folder can
    /// be told apart, by the person and by the agents they ask to message one. Claude Code's only, which titles each
    /// conversation. Once: a name from a title, or one someone chose (`/rename`, `set_name`), stays. Its mail comes
    /// along, as for any rename, and while it is live the default name stays its own too: mail to the name it was told
    /// at its start still reaches it, and its next hook tells it the new one (see `Live::former`). `-2`, `-3`, … when the
    /// name is taken, and the default name is kept when none of those is free. Not one that mail went to or from: a
    /// reply goes to the name the mail had (see `title_may_name`, checked again under the rename's lock).
    fn name_after_titles(&self, titles: &HashMap<String, String>) {
        let renames: Vec<(String, String)> = {
            let g = self.inner.lock().unwrap();
            g.live
                .iter()
                .filter(|(k, l)| super::sessions::title_may_name(&g, k, l).unwrap_or(false))
                .filter_map(|(k, l)| Some((k.clone(), agent::titled_name(&l.reg.cwd, &l.git, titles.get(k)?)?)))
                .collect()
        };
        for (key, base) in renames {
            let names = std::iter::once(base.clone()).chain((2..10).map(|i| util::joined(&base, &i.to_string())));
            for name in names {
                // Renamed, or no longer to be (named meanwhile): either way, done with it.
                if self.name_from_title(&key, name).is_ok() {
                    break;
                }
            }
        }
    }

    /// Every session of a scan of Claude Code's registries, each `claude_seen`.
    fn claude_scanned(self: &Arc<Self>, claude: &[ClaudeSession], gits: &HashMap<String, GitInfo>, now: i64) {
        // Only our own profile's: the daemon can't post into another's sessions, so it neither lists one there that
        // has no MCP server of its own nor ends one its server registered (`/clear`); those just go by their names
        // there.
        for c in claude.iter().filter(|c| !c.elsewhere) {
            let git = c.cwd.as_ref().and_then(|cwd| gits.get(cwd)).cloned().unwrap_or_default();
            self.claude_seen(c, git, now);
        }
    }

    /// A live Claude Code session in Claude Code's own registry: on the team, and the conversation its process is in.
    fn claude_seen(self: &Arc<Self>, c: &ClaudeSession, git: GitInfo, now: i64) {
        let Some(id) = &c.session_id else { return };
        let key = format!("{}:{id}", agent::CLAUDE_CODE);
        // Its process is in this conversation now: after `/clear`, the one it was in has ended, though its MCP server
        // (which the registration names by this process) hasn't said so; until then mail for it would go to this one.
        {
            let mut g = self.inner.lock().unwrap();
            let before: Vec<String> = g
                .live
                .iter()
                .filter(|(k, l)| l.reg.agent == agent::CLAUDE_CODE && l.reg.pid == Some(c.pid) && **k != key)
                .map(|(k, _)| k.clone())
                .collect();
            self.moved_on(&mut g, before, now);
        }
        if !self.inner.lock().unwrap().live.contains_key(&key) {
            let named = matches!(c.name_source.as_deref(), Some("user" | "peer" | "hook" | "auto"));
            let reg = SessionReg {
                key: key.clone(),
                agent: agent::CLAUDE_CODE.into(),
                cwd: c.cwd.clone().unwrap_or_else(|| "/".into()),
                agent_session_id: Some(id.clone()),
                pid: Some(c.pid),
                tier: Tier::Push,
                name: if named { c.label() } else { None },
                claude_dir: None,
            };
            if let Err(e) = self.register(None, reg, git) {
                super::log(&format!("adding the Claude session of process {}: {e:#}", c.pid));
            }
        }
        // Seen alive just now (it goes when its process does), and its inbox listed: it can be pushed into.
        if let Some(l) = self.inner.lock().unwrap().live.get_mut(&key) {
            l.last_hook = Some(now);
            if c.messaging_socket_path.is_some() && !l.push_failed {
                l.reg.tier = Tier::Push;
            }
        }
    }

    pub(super) fn row(&self, name: &str, agent: &str, cwd: &str, git: Option<&GitInfo>) -> SessionInfo {
        SessionInfo {
            address: self.addr(name),
            name: name.to_string(),
            person: self.person.clone(),
            machine: self.machine.clone(),
            agent: agent.to_string(),
            cwd: util::tilde(cwd),
            repo: git.and_then(|g| g.repo.clone()),
            branch: git.and_then(|g| g.branch.clone()),
            status: "live".into(),
            since: None,
            doing: None,
            tier: Tier::None,
            unread: 0,
            is_me: false,
            reason_session: None,
        }
    }

    /// Claude Code sessions outside the folders that are off.
    fn shared(&self, mut claude: Vec<ClaudeSession>) -> Vec<ClaudeSession> {
        claude.retain(|c| !self.cfg.off_in(c.cwd.as_deref().unwrap_or("/")));
        claude
    }

    /// Sessions this machine remembers (gone for now), but none from a folder that is off.
    fn remembered(&self, g: &super::Inner) -> Vec<Remembered> {
        let live: HashSet<&str> =
            g.live.values().flat_map(|l| std::iter::once(l.name.as_str()).chain(l.former.as_deref())).collect();
        let mut known = g.store.sessions().unwrap_or_default();
        known.retain(|r| !live.contains(r.name.as_str()) && !self.off_remembered(r));
        // The terminal, last used in a folder that is off now: it goes by no folder, as when it is back.
        for r in known.iter_mut().filter(|r| self.cfg.off_in(&r.cwd)) {
            (r.cwd, r.repo, r.branch) = ("/".into(), None, None);
        }
        known
    }

    /// What this machine tells teammates about itself.
    pub async fn presence(self: &Arc<Self>) -> Presence {
        let sessions = self.local_rows(None, self.cfg.share_unmanaged).await.unwrap_or_default();
        self.presence_of(sessions)
    }

    pub(super) fn presence_of(&self, mut sessions: Vec<SessionInfo>) -> Presence {
        if !self.cfg.share_paths {
            for s in &mut sessions {
                s.cwd =
                    std::path::Path::new(&s.cwd).file_name().map_or("~".into(), |n| n.to_string_lossy().into_owned());
            }
        }
        let g = self.inner.lock().unwrap();
        let mut known = self.remembered(&g);
        known.sort_by_key(|r| -r.last_seen);
        // Not the person's own mailboxes: each machine has its own (`terminal`).
        let now = util::now_ms();
        // A session's former default name (see `Live::former`) reaches it from teammates' machines too, and stays its
        // own on the person's other machines: a live one's, and an offline one's while its name is kept.
        let offline_formers = g.store.formers().unwrap_or_default();
        // So does the name of a live session that is in no directory (`mcp --no-register`), and of a finished Reason
        // session, neither of which is among `sessions`: teammates' machines hear it as they do an offline session's, so
        // a reply to what it sent reaches it and nobody is shown it.
        let unlisted = g.live.values().filter(|l| l.unlisted || l.finished).map(|l| l.name.clone());
        let formers: Vec<String> = g.live.values().filter_map(|l| l.former.clone()).chain(unlisted).collect();
        let kept: Vec<String> = formers
            .iter()
            .cloned()
            .chain(
                known
                    .iter()
                    .filter(|r| r.agent != "cli" && self.holds(r, now))
                    .flat_map(|r| std::iter::once(r.name.clone()).chain(offline_formers.get(&r.name).cloned())),
            )
            .collect();
        let known: Vec<String> = known
            .into_iter()
            .flat_map(|r| {
                let former = offline_formers.get(&r.name).cloned();
                std::iter::once(r.name).chain(former)
            })
            .collect();
        // Teammates' machines take 100 of each, so only the most recent go; the rest are named only here.
        if kept.len() > PRESENCE_NAMES && !self.capped.swap(true, std::sync::atomic::Ordering::Relaxed) {
            super::log(&format!(
                "{} names are kept for offline sessions here: other machines hear of the {PRESENCE_NAMES} most recent",
                kept.len()
            ));
        }
        let mailboxes = g
            .store
            .sessions()
            .unwrap_or_default()
            .into_iter()
            .filter(|r| r.mailbox && !self.cfg.off_in(&r.cwd))
            .map(|r| r.name)
            .collect();
        let mut features = vec![
            crate::files::FEATURE.into(),
            crate::files::IMAGES.into(),
            super::sessions::TERMINALS.into(),
            super::anchor::FEATURE.into(),
            super::anchor::RECEIPTS.into(),
        ];
        if self.cfg.anchor || g.store.anchor_holds_mail().unwrap_or(false) {
            features.push("anchor".into());
        }
        Presence {
            sessions,
            known: formers.into_iter().chain(known).take(PRESENCE_NAMES).collect(),
            kept: kept.into_iter().take(PRESENCE_NAMES).collect(),
            features,
            mailboxes,
            anchor_routes: self.saved_mailboxes(&g),
        }
    }

    pub(super) async fn who(
        self: &Arc<Self>,
        me: Option<String>,
        filter: Option<String>,
        all: bool,
    ) -> Result<Directory> {
        let mut rows = self.local_rows(me.as_deref(), true).await?;
        if all {
            let g = self.inner.lock().unwrap();
            let unlisted = g.store.unlisted()?;
            for r in self.remembered(&g).into_iter().filter(|r| !unlisted.contains(&r.key)) {
                let git = GitInfo { root: None, repo: r.repo.clone(), branch: r.branch.clone() };
                let mut row = self.row(&r.name, &r.agent, &r.cwd, Some(&git));
                row.status = "offline".into();
                row.since = Some(r.last_seen);
                // Kept by a build that left team links in.
                row.doing = r.doing.as_deref().map(crate::team::without_tickets);
                row.tier = r.tier;
                row.unread = g.store.unread_count(&row.address)?;
                rows.push(row);
            }
        }
        let machines = self.machines();
        if let (Some(net), Some(team)) = (self.net(), self.team_state()) {
            let active: HashMap<_, _> = team.active().map(|m| (m.endpoint, m)).collect();
            for (id, rem) in net.remotes() {
                let Some(m) = active.get(&id) else { continue };
                if !rem.online && !all {
                    continue;
                }
                for mut s in rem.presence.sessions {
                    // Trust the roster, not the peer, for who and where.
                    s.person = m.person.clone();
                    s.machine = m.machine.clone();
                    s.address = format!("{}/{}", m.person, s.name);
                    s.is_me = false;
                    if !rem.online {
                        s.status = "offline".into();
                        s.since = Some(rem.last_seen);
                    }
                    rows.push(s);
                }
            }
            let remotes = net.remotes();
            let routes = {
                let g = self.inner.lock().unwrap();
                self.learned_routes(&g, &remotes)
            };
            for route in routes {
                let Some(m) = team.member(&route.machine).filter(|m| m.active) else { continue };
                for name in route.names {
                    if rows.iter().any(|r| r.person == m.person && r.machine == m.machine && r.name == name) {
                        continue;
                    }
                    let mut row = self.row(&name, "cli", "", None);
                    row.person = m.person.clone();
                    row.address = format!("{}/{name}", m.person);
                    row.machine = m.machine.clone();
                    row.status = "offline".into();
                    row.tier = Tier::Pull;
                    rows.push(row);
                }
            }
        }
        if let Some(f) = filter.map(|f| f.to_lowercase()).filter(|f| !f.is_empty()) {
            rows.retain(|r| {
                [&r.address, &r.agent, &r.cwd, &r.machine]
                    .into_iter()
                    .chain([&r.repo, &r.branch, &r.doing].into_iter().flatten())
                    .any(|s| s.to_lowercase().contains(&f))
            });
        }
        // Me first, then teammates; on Reason Network before not; live before offline.
        let rank = |r: &SessionInfo| {
            (
                r.person != self.person,
                r.person.clone(),
                r.machine.clone(),
                r.tier == Tier::None,
                r.status == "offline",
                r.name.clone(),
            )
        };
        rows.sort_by_key(rank);
        Ok(Directory {
            config_warning: self.cfg.warning(),
            team: self.team_state().map(|t| t.shown_name()),
            person: self.person.clone(),
            machine: self.machine.clone(),
            machines,
            sessions: rows,
        })
    }

    /// Every address target we know about, here and on teammates' machines.
    fn candidates(&self, g: &super::Inner, remotes: &HashMap<EndpointId, Remote>) -> Vec<Cand> {
        let mut out = Vec::new();
        for l in g.live.values() {
            for (name, former) in std::iter::once((&l.name, None)).chain(l.former.iter().map(|f| (f, Some(&l.name)))) {
                out.push(Cand {
                    person: self.person.clone(),
                    name: name.clone(),
                    machine: self.machine.clone(),
                    live: true,
                    repo: l.git.repo.clone(),
                    place: Place::Local(Some(l.reg.key.clone())),
                    former: former.cloned(),
                    unlisted: l.unlisted,
                });
            }
        }
        let offline_formers = g.store.formers().unwrap_or_default();
        for r in self.remembered(g) {
            let former = offline_formers.get(&r.name).cloned();
            let now = r.name.clone();
            for (name, is_former) in std::iter::once((r.name, None)).chain(former.map(|f| (f, Some(now)))) {
                out.push(Cand {
                    person: self.person.clone(),
                    name,
                    machine: self.machine.clone(),
                    live: false,
                    repo: r.repo.clone(),
                    place: Place::Local(None),
                    former: is_former,
                    unlisted: false,
                });
            }
        }
        let Some(team) = &g.team else { return out };
        let active: HashMap<_, _> = team.active().map(|m| (m.endpoint, m)).collect();
        for (id, rem) in remotes {
            let Some(m) = active.get(id) else { continue };
            let names: HashSet<&str> = rem.presence.sessions.iter().map(|s| s.name.as_str()).collect();
            for s in &rem.presence.sessions {
                out.push(Cand {
                    person: m.person.clone(),
                    name: s.name.clone(),
                    machine: m.machine.clone(),
                    live: rem.online && s.tier != Tier::None,
                    repo: s.repo.clone(),
                    place: Place::Remote(*id, rem.online),
                    former: None,
                    unlisted: false,
                });
            }
            for n in rem.presence.known.iter().filter(|n| !names.contains(n.as_str())) {
                out.push(Cand {
                    person: m.person.clone(),
                    name: n.clone(),
                    machine: m.machine.clone(),
                    live: false,
                    repo: None,
                    place: Place::Remote(*id, rem.online),
                    former: None,
                    unlisted: false,
                });
            }
        }
        for route in self.learned_routes(g, remotes) {
            let Some(m) = team.member(&route.machine).filter(|m| m.active) else { continue };
            for name in route.names {
                if out.iter().any(|c| c.name == name && matches!(c.place, Place::Remote(id, _) if id == route.machine))
                {
                    continue;
                }
                out.push(Cand {
                    person: m.person.clone(),
                    name,
                    machine: m.machine.clone(),
                    live: false,
                    repo: None,
                    place: Place::Remote(route.machine, false),
                    former: None,
                    unlisted: false,
                });
            }
        }
        out
    }

    /// Resolves an address. `exclude` is the sender's session key (not messaged by its own broadcasts).
    pub(super) fn resolve(
        &self,
        g: &super::Inner,
        remotes: &HashMap<EndpointId, Remote>,
        to: &str,
        exclude: Option<&str>,
    ) -> Result<Vec<Target>> {
        let all = self.candidates(g, remotes);
        let (spec, at) = match to.rsplit_once('@') {
            Some((s, m)) if !s.is_empty() && !m.is_empty() => (s, Some(m)),
            _ => (to, None),
        };
        let cands: Vec<&Cand> = all
            .iter()
            .filter(|c| at.is_none_or(|m| c.machine == m))
            .filter(|c| !matches!(&c.place, Place::Local(Some(k)) if Some(k.as_str()) == exclude))
            .filter(|c| !(c.person == self.person && c.name == "*"))
            .collect();
        let mut people: Vec<String> = g.team.as_ref().map(|t| t.people()).unwrap_or_default();
        if !people.contains(&self.person) {
            people.push(self.person.clone());
        }
        let target = |c: &Cand| match &c.place {
            // A session at the name it goes by now, as its mail is kept.
            Place::Local(key) => Target::Session {
                address: self.addr(
                    key.as_ref().and_then(|k| g.live.get(k)).map_or(c.former.as_ref().unwrap_or(&c.name), |l| &l.name),
                ),
                key: key.clone(),
            },
            Place::Remote(id, online) => Target::Remote {
                address: format!("{}/{}", c.person, c.name),
                machine: *id,
                machine_name: c.machine.clone(),
                online: *online,
            },
        };
        let live_matching = |f: &dyn Fn(&Cand) -> bool| -> Vec<Target> {
            cands.iter().filter(|c| c.live && c.former.is_none() && !c.unlisted && f(c)).map(|c| target(c)).collect()
        };

        let targets = if spec == "*" {
            live_matching(&|_| true)
        } else if let Some(repo) = spec.strip_prefix("repo:") {
            let repo = repo.to_lowercase();
            live_matching(&|c| {
                c.repo.as_deref().is_some_and(|r| {
                    let r = r.to_lowercase();
                    r == repo || r.ends_with(&format!("/{repo}"))
                })
            })
        } else if let Some((person, name)) = spec.split_once('/') {
            if !people.iter().any(|p| p == person) {
                bail!("nobody called '{person}' in the team (people: {})", people.join(", "));
            }
            if name == "*" {
                live_matching(&|c| c.person == person)
            } else {
                self.pick(
                    cands.iter().copied().filter(|c| c.person == person && c.name == name).collect(),
                    spec,
                    &target,
                )?
            }
        } else if people.iter().any(|p| p == spec) && !cands.iter().any(|c| c.name == spec) {
            // Messages go to agents, never to a person.
            let mut theirs: Vec<String> = cands
                .iter()
                .filter(|c| c.person == spec && c.live && !c.unlisted)
                .map(|c| format!("{}/{}", c.person, c.name))
                .collect();
            theirs.sort();
            theirs.dedup();
            if theirs.is_empty() {
                bail!("messages go to agent sessions, and {spec} has none on Reason Network right now");
            }
            bail!("messages go to agent sessions; {spec}'s are: {}", theirs.join(", "));
        } else {
            self.pick(cands.iter().copied().filter(|c| c.name == spec).collect(), spec, &target)?
        };
        if targets.is_empty() {
            bail!("nobody matches '{to}' right now; run list_team (or `{CLI} who`) to see who is around");
        }
        Ok(targets)
    }

    /// One session among same-named candidates: the live one, else an offline one to queue for.
    fn pick(&self, found: Vec<&Cand>, spec: &str, target: &dyn Fn(&Cand) -> Target) -> Result<Vec<Target>> {
        let live: Vec<&&Cand> = found.iter().filter(|c| c.live).collect();
        let mut pool: Vec<&&Cand> = if live.is_empty() { found.iter().collect() } else { live };
        // Each machine has its own `<you>/terminal`: unnamed on one that has its own, it is that one (another is
        // `…@<machine>`). Anywhere else, two are ambiguous, as two sessions of any one name are.
        let local = |c: &&&Cand| matches!(c.place, Place::Local(_));
        if pool.len() > 1
            && pool.iter().all(|c| c.name == "terminal" && c.person == pool[0].person)
            && pool.iter().any(local)
        {
            pool.retain(local);
        }
        match pool.as_slice() {
            [] => bail!(
                "no session called '{spec}'. Run list_team (or `{CLI} who`) to see who is around (sessions without Reason Network can't \
                 receive)."
            ),
            [one] => Ok(vec![target(one)]),
            many => {
                let opts: Vec<String> = many.iter().map(|c| format!("{}/{}@{}", c.person, c.name, c.machine)).collect();
                bail!("'{spec}' is ambiguous: {}", opts.join(", "))
            }
        }
    }
}

fn claude_match(c: &ClaudeSession, reg: &SessionReg) -> bool {
    (reg.agent_session_id.is_some() && c.session_id == reg.agent_session_id) || reg.pid == Some(c.pid)
}

#[cfg(test)]
mod tests {
    use super::super::sessions::Rename;
    use super::*;

    #[tokio::test]
    async fn after_clear_the_registry_ends_the_cleared_conversation_before_any_tool_call() {
        let d = Arc::new(super::super::test_daemon(crate::config::Config::default()));
        // A live process, standing in for Claude Code's.
        let pid = std::process::id();
        let reg = |key: &str, agent: &str, cwd: &str, conn: u64| {
            let reg = SessionReg {
                key: key.into(),
                agent: agent.into(),
                cwd: cwd.into(),
                agent_session_id: None,
                pid: Some(pid),
                tier: Tier::Push,
                name: None,
                claude_dir: None,
            };
            d.register(Some(conn), reg, GitInfo::default()).unwrap().name
        };
        // A Claude Code session, registered by its MCP server under its process; and another agent run from it.
        assert_eq!(reg("claude-code:before", agent::CLAUDE_CODE, "/work/api", 1), "api-claude");
        reg("codex:1", "codex", "/work/web", 2);
        // `/clear`: Claude Code's registry names the new conversation; its MCP server hasn't made a call since.
        let entry: ClaudeSession = serde_json::from_value(serde_json::json!({
            "pid": pid, "sessionId": "after", "cwd": "/work/api", "kind": "interactive"
        }))
        .unwrap();
        d.claude_seen(&entry, GitInfo::default(), util::now_ms());
        let mut live: Vec<String> = d.inner.lock().unwrap().live.keys().cloned().collect();
        live.sort();
        // Another agent's session from that process stays.
        assert_eq!(live, ["claude-code:after", "codex:1"]);
        // Mail for the cleared conversation waits for it; the new one, api-claude-2, gets none of it.
        let res = d
            .send("codex:1".into(), "api-claude", "for the old one", None, true, false, None, Vec::new())
            .await
            .unwrap();
        assert_eq!(res.recipients[0].state, "queued");
        assert!(
            res.recipients[0].note.ends_with("unless another session here explicitly takes its name"),
            "{}",
            res.recipients[0].note
        );
        let g = d.inner.lock().unwrap();
        assert_eq!(g.live["claude-code:after"].name, "api-claude-2");
        assert_eq!(g.store.unread_count(&d.addr("api-claude-2")).unwrap(), 0);
    }

    #[tokio::test]
    async fn a_claude_session_in_another_claude_config_dir_goes_by_the_name_given_there() {
        let d = Arc::new(super::super::test_daemon(crate::config::Config::default()));
        // `CLAUDE_CONFIG_DIR=~/.claude-b claude --name my-session`: its registry is in that profile, not the daemon's.
        let profile = std::env::temp_dir().join(format!("reason-network-claude-b-{}", std::process::id()));
        std::fs::create_dir_all(profile.join("sessions")).unwrap();
        let pid = std::process::id();
        let entry = serde_json::json!({
            "pid": pid, "sessionId": "b", "cwd": "/work/api", "name": "my-session", "nameSource": "user"
        });
        std::fs::write(profile.join("sessions").join(format!("{pid}.json")), entry.to_string()).unwrap();
        let reg = SessionReg {
            key: "claude-code:b".into(),
            agent: agent::CLAUDE_CODE.into(),
            cwd: "/work/api".into(),
            agent_session_id: Some("b".into()),
            pid: Some(pid),
            tier: Tier::Push,
            name: None,
            claude_dir: Some(profile.to_string_lossy().into_owned()),
        };
        assert_eq!(d.register(Some(1), reg, GitInfo::default()).unwrap().name, "api-claude");
        let rows = d.local_rows(None, false).await.unwrap();
        let _ = std::fs::remove_dir_all(&profile);
        let names: Vec<&str> = rows.iter().map(|r| r.address.as_str()).collect();
        assert!(names.iter().any(|a| a.ends_with("/my-session")), "{names:?}");
    }

    /// An entry of another profile's registry (`CLAUDE_CONFIG_DIR=~/.claude-b`), as `claude::scan_in` reads it.
    fn elsewhere(entry: serde_json::Value) -> ClaudeSession {
        ClaudeSession { elsewhere: true, ..serde_json::from_value(entry).unwrap() }
    }

    #[tokio::test]
    async fn a_clear_in_another_claude_config_dir_keeps_its_session_pushed() {
        let d = Arc::new(super::super::test_daemon(crate::config::Config::default()));
        let pid = std::process::id();
        // Its MCP server registered it, with its connection, from the other profile.
        let reg = SessionReg {
            key: "claude-code:before".into(),
            agent: agent::CLAUDE_CODE.into(),
            cwd: "/work/api".into(),
            agent_session_id: Some("before".into()),
            pid: Some(pid),
            tier: Tier::Push,
            name: None,
            claude_dir: Some("/home/u/.claude-b".into()),
        };
        assert_eq!(d.register(Some(1), reg, GitInfo::default()).unwrap().name, "api-claude");
        // `/clear` there: that profile's registry names the new conversation; the daemon can't post into it.
        let entry = elsewhere(serde_json::json!({
            "pid": pid, "sessionId": "after", "cwd": "/work/api", "messagingSocketPath": "/tmp/b.sock"
        }));
        d.claude_scanned(&[entry], &HashMap::new(), util::now_ms());
        let g = d.inner.lock().unwrap();
        let live: Vec<&String> = g.live.keys().collect();
        assert_eq!(live, ["claude-code:before"]);
        assert_eq!(g.live["claude-code:before"].reg.tier, Tier::Push);
        assert!(g.live["claude-code:before"].conn.is_some());
    }

    #[tokio::test]
    async fn a_claude_session_in_another_claude_config_dir_without_reason_network_is_not_listed() {
        let d = Arc::new(super::super::test_daemon(crate::config::Config::default()));
        let codex = SessionReg {
            key: "codex:1".into(),
            agent: "codex".into(),
            cwd: "/work/web".into(),
            agent_session_id: None,
            pid: None,
            tier: Tier::Pull,
            name: None,
            claude_dir: None,
        };
        d.register(Some(1), codex, GitInfo::default()).unwrap();
        // A session in the other profile with no MCP server of ours: only its registry entry knows of it.
        let entry = elsewhere(serde_json::json!({
            "pid": std::process::id(), "sessionId": "b", "cwd": "/work/api", "name": "unmanaged-b",
            "nameSource": "user", "messagingSocketPath": "/tmp/b.sock"
        }));
        d.claude_scanned(&[entry], &HashMap::new(), util::now_ms());
        let live: Vec<String> = d.inner.lock().unwrap().live.keys().cloned().collect();
        assert_eq!(live, ["codex:1"]);
        let err = d.send("codex:1".into(), "unmanaged-b", "hi", None, true, false, None, Vec::new()).await.unwrap_err();
        assert!(err.to_string().starts_with("no session called 'unmanaged-b'"), "{err:#}");
    }

    #[tokio::test]
    async fn the_directory_lists_no_session_of_another_claude_config_dir_that_no_mcp_server_registered() {
        let d = Arc::new(super::super::test_daemon(crate::config::Config::default()));
        let profile = std::env::temp_dir().join(format!("reason-network-claude-b-unmanaged-{}", std::process::id()));
        std::fs::create_dir_all(profile.join("sessions")).unwrap();
        let pid = std::process::id();
        // Another session of that profile registered it (no process of its own, so nothing matches it by pid).
        let reg = SessionReg {
            key: "claude-code:managed".into(),
            agent: agent::CLAUDE_CODE.into(),
            cwd: "/work/web".into(),
            agent_session_id: Some("managed".into()),
            pid: None,
            tier: Tier::Push,
            name: None,
            claude_dir: Some(profile.to_string_lossy().into_owned()),
        };
        d.register(Some(1), reg, GitInfo::default()).unwrap();
        // A session there with no MCP server of ours: only that profile's registry knows of it.
        let entry = serde_json::json!({
            "pid": pid, "sessionId": "unmanaged", "cwd": "/work/api", "name": "unmanaged-b", "nameSource": "user"
        });
        std::fs::write(profile.join("sessions").join(format!("{pid}.json")), entry.to_string()).unwrap();
        let rows = d.local_rows(None, true).await.unwrap();
        let _ = std::fs::remove_dir_all(&profile);
        let names: Vec<&str> = rows.iter().map(|r| r.address.as_str()).collect();
        assert!(!names.iter().any(|a| a.ends_with("/unmanaged-b")), "{names:?}");
        assert!(names.iter().any(|a| a.ends_with("/web-claude")), "{names:?}");
    }

    #[tokio::test]
    async fn a_headless_claude_run_from_an_interactive_ones_shell_is_a_session_of_its_own() {
        let d = Arc::new(super::super::test_daemon(crate::config::Config::default()));
        // The interactive Claude, in `outer`, in Claude Code's registry.
        let pid = std::process::id();
        let entry: ClaudeSession = serde_json::from_value(serde_json::json!({
            "pid": pid, "sessionId": "outer", "cwd": "/work/api", "kind": "interactive"
        }))
        .unwrap();
        d.claude_seen(&entry, GitInfo::default(), util::now_ms());
        // A headless Claude it ran, in `inner`, with no entry: its MCP server registers it with no process.
        let reg = SessionReg {
            key: "claude-code:inner".into(),
            agent: agent::CLAUDE_CODE.into(),
            cwd: "/work/api".into(),
            agent_session_id: Some("inner".into()),
            pid: None,
            tier: Tier::Pull,
            name: None,
            claude_dir: None,
        };
        assert_eq!(d.register(Some(1), reg, GitInfo::default()).unwrap().name, "api-claude-2");
        // The scan, again and again, leaves it alone.
        for _ in 0..3 {
            d.claude_seen(&entry, GitInfo::default(), util::now_ms());
        }
        let mut live: Vec<String> = d.inner.lock().unwrap().live.keys().cloned().collect();
        live.sort();
        assert_eq!(live, ["claude-code:inner", "claude-code:outer"]);
    }

    #[tokio::test]
    async fn chats_in_one_folder_go_by_what_they_are_about_once_titled() {
        let d = Arc::new(super::super::test_daemon(crate::config::Config::default()));
        let dir = std::env::temp_dir().join(format!("reason-network-titles-{}", ulid::Ulid::generate()));
        std::fs::create_dir_all(&dir).unwrap();
        let reg = |id: &str, conn: u64| {
            let reg = SessionReg {
                key: format!("claude-code:{id}"),
                agent: agent::CLAUDE_CODE.into(),
                cwd: "/work/api".into(),
                agent_session_id: Some(id.into()),
                pid: None,
                tier: Tier::Pull,
                name: None,
                claude_dir: None,
            };
            d.register(Some(conn), reg, GitInfo::default()).unwrap().name
        };
        let titled = |id: &str, title: &str| {
            let path = dir.join(format!("{id}.jsonl"));
            let line = serde_json::json!({"type": "ai-title", "aiTitle": title, "sessionId": id});
            std::fs::write(&path, format!("{line}\n")).unwrap();
            d.inner.lock().unwrap().live.get_mut(&format!("claude-code:{id}")).unwrap().transcript = Some(path);
        };
        // Four chats in one folder: what they are called before Claude Code titles them.
        assert_eq!(reg("a", 1), "api-claude");
        assert_eq!(reg("b", 2), "api-claude-2");
        assert_eq!(reg("c", 3), "api-claude-3");
        assert_eq!(reg("d", 4), "api-claude-4");
        // The person named one themselves; two get the same title.
        d.set_status("claude-code:c", None, Some("review".into()), Rename::Explicit).unwrap();
        titled("a", "Fix the login bug on Safari");
        titled("b", "Add CSV export to reports");
        titled("c", "Something else entirely");
        titled("d", "Fix the login bug on Safari");
        let rows = d.local_rows(None, false).await.unwrap();
        let name = |id: &str| d.inner.lock().unwrap().live[&format!("claude-code:{id}")].name.clone();
        let mut same = [name("a"), name("d")];
        same.sort();
        assert_eq!(same, ["api-fix-the-login-bug", "api-fix-the-login-bug-2"]);
        assert_eq!(name("b"), "api-add-csv-export-to");
        assert_eq!(name("c"), "review");
        // The directory (list_team, `who`) shows the new names.
        let mut shown: Vec<&str> = rows.iter().map(|r| r.name.as_str()).collect();
        shown.sort();
        assert_eq!(shown, ["api-add-csv-export-to", "api-fix-the-login-bug", "api-fix-the-login-bug-2", "review"]);
        // A later title leaves a titled name alone.
        titled("b", "Something new");
        d.local_rows(None, false).await.unwrap();
        assert_eq!(name("b"), "api-add-csv-export-to");
        let is_default = |n: &str| agent::is_default_name(n, agent::CLAUDE_CODE, "/work/api", &GitInfo::default());
        // A title that reads like a default name (`Claude 7`) is still a title: the next one leaves it alone.
        assert!(is_default(&reg("e", 5)));
        titled("e", "Claude 7");
        d.local_rows(None, false).await.unwrap();
        assert_eq!(name("e"), "api-claude-7");
        titled("e", "Something new");
        d.local_rows(None, false).await.unwrap();
        assert_eq!(name("e"), "api-claude-7");
        // A name someone chose stays, even one that reads like a default. (Not `api-claude-3`: the chat titled
        // `Claude 7` went by that, and keeps it while it is live.)
        reg("f", 6);
        assert!(d.set_status("claude-code:f", None, Some("api-claude-3".into()), Rename::Explicit).is_err());
        d.set_status("claude-code:f", None, Some("api-claude-8".into()), Rename::Explicit).unwrap();
        titled("f", "Rename me please");
        d.local_rows(None, false).await.unwrap();
        assert_eq!(name("f"), "api-claude-8");
        // So does one its MCP server asks for, after its hooks registered it under that name.
        let first = reg("i", 9);
        let asked = SessionReg {
            key: "claude-code:i".into(),
            agent: agent::CLAUDE_CODE.into(),
            cwd: "/work/api".into(),
            agent_session_id: Some("i".into()),
            pid: None,
            tier: Tier::Pull,
            name: Some(first.clone()),
            claude_dir: None,
        };
        d.register(Some(10), asked, GitInfo::default()).unwrap();
        titled("i", "Rename me too");
        d.local_rows(None, false).await.unwrap();
        assert_eq!(name("i"), first);
        // And the name of one that mail went from or to: a reply goes to the name the mail had.
        let sender = reg("g", 7);
        d.send("claude-code:g".into(), "review", "done?", None, true, false, None, Vec::new()).await.unwrap();
        let receiver = reg("j", 11);
        d.send("claude-code:c".into(), &receiver, "how is it going?", None, true, false, None, Vec::new())
            .await
            .unwrap();
        titled("g", "Ship the release notes");
        titled("j", "Write the changelog");
        d.local_rows(None, false).await.unwrap();
        assert_eq!(name("g"), sender);
        assert_eq!(name("j"), receiver);
        assert_eq!(d.inner.lock().unwrap().store.unread_count(&d.addr(&receiver)).unwrap(), 1);
        // A title decided before someone named the session never overrides that name (checked under the rename's lock).
        reg("h", 8);
        d.set_status("claude-code:h", None, Some("mine".into()), Rename::Explicit).unwrap();
        assert!(d.name_from_title("claude-code:h", "api-stale-title".into()).unwrap().is_none());
        assert_eq!(name("h"), "mine");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_chat_its_title_named_keeps_the_address_it_was_told() {
        let d = Arc::new(super::super::test_daemon(crate::config::Config::default()));
        let dir = std::env::temp_dir().join(format!("reason-network-former-{}", ulid::Ulid::generate()));
        std::fs::create_dir_all(&dir).unwrap();
        let reg = |agent: &str, id: &str, conn: u64, name: Option<&str>| {
            let reg = SessionReg {
                key: format!("{agent}:{id}"),
                agent: agent.into(),
                cwd: "/work/api".into(),
                agent_session_id: Some(id.into()),
                pid: None,
                tier: Tier::Pull,
                name: name.map(str::to_string),
                claude_dir: None,
            };
            d.register(Some(conn), reg, GitInfo::default()).unwrap().name
        };
        let titled = |key: &str, title: &str| {
            let path = dir.join(format!("{}.jsonl", key.replace(':', "-")));
            let line = serde_json::json!({"type": "ai-title", "aiTitle": title});
            std::fs::write(&path, format!("{line}\n")).unwrap();
            d.inner.lock().unwrap().live.get_mut(key).unwrap().transcript = Some(path);
        };
        let name = |key: &str| d.inner.lock().unwrap().live[key].name.clone();
        let hook = |event: &str| crate::proto::HookCall {
            through_reason: Some(false),
            agent: agent::CLAUDE_CODE.into(),
            event: event.into(),
            session_id: "a".into(),
            cwd: Some("/work/api".into()),
            pid: None,
            mail: false,
            transcript: None,
            doing: None,
            name: None,
            dirs: Vec::new(),
            keep: false,
            codex_home: None,
            no_transcript: false,
        };
        reg("claude-code", "sender", 1, Some("sender"));
        // Told at its start who it is: `api-claude`.
        assert_eq!(reg(agent::CLAUDE_CODE, "a", 2, None), "api-claude");
        assert_eq!(d.hook(hook("start")).await.unwrap().address.as_deref(), Some(d.addr("api-claude").as_str()));
        titled("claude-code:a", "Fix the login bug on Safari");
        d.local_rows(None, false).await.unwrap();
        let now = d.addr("api-fix-the-login-bug");
        assert_eq!(name("claude-code:a"), "api-fix-the-login-bug");
        // The name it was told stays its own while it is live: a new chat in the folder gets another, nobody can take
        // it, and the person's other machines hear it is taken.
        assert_eq!(reg(agent::CLAUDE_CODE, "z", 3, None), "api-claude-2");
        assert!(d.set_status("claude-code:z", None, Some("api-claude".into()), Rename::Explicit).is_err());
        let presence = d.presence_of(Vec::new());
        assert!(
            presence.known.contains(&"api-claude".to_string()) && presence.kept.contains(&"api-claude".to_string())
        );
        // Mail to the address it was told reaches it, at its name now, not the new chat.
        let sent =
            d.send("claude-code:sender".into(), "api-claude", "still there?", None, true, false, None, Vec::new());
        let sent = sent.await.unwrap();
        assert_eq!(sent.recipients[0].address, now);
        {
            let g = d.inner.lock().unwrap();
            assert_eq!(g.store.unread_count(&now).unwrap(), 1);
            assert_eq!(g.store.unread_count(&d.addr("api-claude-2")).unwrap(), 0);
            assert_eq!(g.store.unread_count(&d.addr("api-claude")).unwrap(), 0);
        }
        // A list of everyone (`*`) reaches it once, by its name now.
        {
            let g = d.inner.lock().unwrap();
            let all = d.resolve(&g, &HashMap::new(), "*", Some("claude-code:sender")).unwrap();
            let mut all: Vec<String> = all.iter().map(|t| t.address()).collect();
            all.sort();
            assert_eq!(all, [d.addr("api-claude-2"), now.clone()]);
        }
        // Its next turn's hook tells it its new address, once.
        let told = d.hook(hook("prompt")).await.unwrap();
        let text = told.text.unwrap();
        assert!(text.contains(&format!("you are {now} now")) && text.contains(&d.addr("api-claude")), "{text}");
        assert_eq!(told.address.as_deref(), Some(now.as_str()));
        assert_eq!(d.hook(hook("prompt")).await.unwrap().text, None);
        // Gone, it keeps that name too, as it keeps its own (until it is forgotten).
        d.inner.lock().unwrap().live.remove("claude-code:a");
        assert_eq!(reg(agent::CLAUDE_CODE, "y", 4, None), "api-claude-3");
        // Only Claude Code's chats go by their titles.
        let codex = reg("codex", "x", 5, None);
        titled("codex:x", "Fix the login bug on Safari");
        d.local_rows(None, false).await.unwrap();
        assert_eq!(name("codex:x"), codex);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Four Codex chats, each in its own folder and held by its own connection (as the Codex app holds them), whose
    /// last turns ended three hours ago.
    fn long_idle_chats(d: &Arc<Daemon>) {
        for (conn, folder) in ["api", "docs", "site", "web"].into_iter().enumerate() {
            let reg = SessionReg {
                key: format!("codex:{folder}"),
                agent: "codex".into(),
                cwd: format!("/work/{folder}"),
                agent_session_id: Some(folder.into()),
                pid: None,
                tier: Tier::Turn,
                name: None,
                claude_dir: None,
            };
            d.register(Some(conn as u64 + 1), reg, GitInfo::default()).unwrap();
        }
        let ended = util::now_ms() - 3 * 3_600_000;
        d.inner.lock().unwrap().live.values_mut().for_each(|l| l.status = Some(("idle".into(), ended)));
    }

    /// `list_team` as an agent asking this way gets it, and whether `name` has a row of its own in it.
    async fn list_team(d: &Arc<Daemon>, filter: Option<&str>, all: bool) -> String {
        let dir = d.who(None, filter.map(str::to_string), all).await.unwrap();
        crate::render::directory_for_agent(&dir, crate::render::folds(filter, all))
    }

    fn has_row(text: &str, name: &str) -> bool {
        text.lines().any(|l| l.starts_with(&format!("  {name} ")))
    }

    #[tokio::test]
    async fn a_folded_session_is_messaged_by_the_name_in_its_line_and_has_its_row_again_at_its_next_turn() {
        let d = Arc::new(super::super::test_daemon(crate::config::Config::default()));
        long_idle_chats(&d);
        let folded = |text: &str| {
            let line = text.lines().find(|l| l.contains("idle for over 2h")).unwrap_or_else(|| panic!("{text}"));
            let (said, names) = line.split_once("): ").unwrap();
            assert!(said.ends_with("(still reachable; all=true shows them"), "{line}");
            names.split(", ").map(str::to_string).collect::<Vec<_>>()
        };
        let text = list_team(&d, None, false).await;
        assert!(text.contains("  + 4 idle for over 2h "), "{text}");
        let names = folded(&text);
        assert_eq!(names, ["api-codex", "docs-codex", "site-codex", "web-codex"]);
        assert!(names.iter().all(|n| !has_row(&text, n)), "{text}");

        // Folded, each is as registered and as online as it was: a message to the name in the line is taken.
        let sent = d.send("codex:api".into(), &names[1], "are you there?", None, true, false, None, Vec::new());
        let sent = sent.await.unwrap();
        assert_eq!(
            (sent.recipients[0].address.clone(), sent.recipients[0].state.as_str()),
            (d.addr("docs-codex"), "queued")
        );
        // With mail to read it has its row, which says so.
        let text = list_team(&d, None, false).await;
        assert_eq!(folded(&text), ["api-codex", "site-codex", "web-codex"]);
        assert!(text.lines().any(|l| l.starts_with("  docs-codex ") && l.ends_with(" · 1 unread")), "{text}");

        // Its next prompt starts a turn: it is busy, and has its row.
        let prompt = crate::proto::HookCall {
            through_reason: Some(false),
            agent: "codex".into(),
            event: "prompt".into(),
            session_id: "site".into(),
            cwd: Some("/work/site".into()),
            pid: None,
            mail: true,
            transcript: None,
            doing: None,
            name: None,
            dirs: Vec::new(),
            keep: false,
            codex_home: None,
            no_transcript: false,
        };
        assert_eq!(d.hook(prompt).await.unwrap().address, Some(d.addr("site-codex")));
        let text = list_team(&d, None, false).await;
        assert_eq!(folded(&text), ["api-codex", "web-codex"]);
        assert!(text.lines().any(|l| l.starts_with("  site-codex ") && l.contains(" busy ")), "{text}");
        // Nothing went offline or changed hands for being folded.
        let g = d.inner.lock().unwrap();
        let held: Vec<Option<u64>> = ["api", "docs", "site", "web"].map(|f| g.live[&format!("codex:{f}")].conn).into();
        assert_eq!(held, [Some(1), Some(2), Some(3), Some(4)]);
    }

    #[tokio::test]
    async fn a_filter_all_and_json_give_every_long_idle_session_its_row() {
        let d = Arc::new(super::super::test_daemon(crate::config::Config::default()));
        long_idle_chats(&d);
        let names = ["api-codex", "docs-codex", "site-codex", "web-codex"];
        assert!(list_team(&d, None, false).await.contains("  + 4 idle for over 2h "));
        for (filter, all) in [(Some("codex"), false), (None, true), (Some("codex"), true)] {
            let text = list_team(&d, filter, all).await;
            assert!(!text.contains("idle for over 2h"), "{text}");
            assert!(names.iter().all(|n| has_row(&text, n)), "{filter:?} {all}: {text}");
        }
        // A filter that matches one of them shows that one.
        let text = list_team(&d, Some("docs"), false).await;
        assert!(has_row(&text, "docs-codex") && !text.contains("api-codex"), "{text}");
        // `who` in a terminal, and `who --all`.
        let dir = d.who(None, None, false).await.unwrap();
        let person = crate::render::directory(&dir, false, true, crate::render::Paint::PLAIN);
        assert!(person.contains("  + 4 idle for over 2h (still reachable; --all shows them): api-codex, "), "{person}");
        let unfolded = crate::render::directory(&dir, false, false, crate::render::Paint::PLAIN);
        assert!(names.iter().all(|n| unfolded.lines().any(|l| l.starts_with(&format!("  {n} ")))), "{unfolded}");
        // `who --json` is the directory itself, which is as it was: every session, its status and since when.
        let json: serde_json::Value = serde_json::to_value(&dir).unwrap();
        let rows: Vec<(&str, &str)> = json["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|s| s["agent"] == "codex")
            .map(|s| (s["name"].as_str().unwrap(), s["status"].as_str().unwrap()))
            .collect();
        assert_eq!(rows, names.map(|n| (n, "idle")));
        assert!(json["sessions"].as_array().unwrap().iter().all(|s| s["since"].is_i64()), "{json}");
    }

    #[tokio::test]
    async fn chats_that_came_back_after_a_restart_with_no_status_fold_a_day_later() {
        let d = Arc::new(super::super::test_daemon(crate::config::Config::default()));
        long_idle_chats(&d);
        // The daemon restarted and the Codex app's MCP server registered them again: no hook has said what they do.
        let at = |ago_hours: i64| {
            let since = util::now_ms() - ago_hours * 3_600_000;
            d.inner.lock().unwrap().live.values_mut().for_each(|l| (l.status, l.since) = (None, since));
        };
        at(23);
        let text = list_team(&d, None, false).await;
        assert!(!text.contains("idle for over 2h") && has_row(&text, "api-codex"), "{text}");
        assert!(text.lines().any(|l| l.starts_with("  api-codex ") && l.contains(" up 23h ")), "{text}");
        at(25);
        let text = list_team(&d, None, false).await;
        assert!(
            text.contains("  + 4 idle for over 2h (still reachable; all=true shows them): api-codex, docs-codex, "),
            "{text}"
        );
    }

    #[tokio::test]
    async fn the_directory_never_carries_the_team_link() {
        let cfg = crate::config::Config { person: Some("alex".into()), ..Default::default() };
        let d = Arc::new(super::super::test_daemon(cfg));
        let mut team = crate::team::TeamState::found("acme", &d.person, &d.machine, &d.key);
        team.new_link(&d.key);
        let secret = team.link_secret().expect("a team link").to_string();
        d.inner.lock().unwrap().team = Some(team);
        let ticket = d.link(false).await.unwrap().ticket;
        let dir = d.who(None, None, false).await.unwrap();
        // `list_team`; `who --json` (an agent's shell, and the Reason CLI's relay for hosted assistants); `who`.
        let json = serde_json::to_string(&dir).unwrap();
        let agent = crate::render::directory_for_agent(&dir, true);
        let person = crate::render::directory(&dir, false, true, crate::render::Paint::PLAIN);
        for out in [&json, &agent, &person] {
            assert!(!out.contains("rn1-") && !out.contains(&ticket) && !out.contains(&secret), "{out}");
        }
        assert!(agent.contains("your user runs `reason-network invite`"), "{agent}");
    }

    #[tokio::test]
    async fn a_long_team_name_is_shown_cut_and_given_whole_to_the_reason_cli() {
        let cfg = crate::config::Config { person: Some("alex".into()), ..Default::default() };
        let d = Arc::new(super::super::test_daemon(cfg));
        let long = format!("acme {}", "y".repeat(200));
        let mut team = crate::team::TeamState::found(&long, &d.person, &d.machine, &d.key);
        team.new_link(&d.key);
        d.inner.lock().unwrap().team = Some(team);
        let dir = d.who(None, None, false).await.unwrap();
        let shown = dir.team.clone().unwrap();
        assert!(shown.chars().count() == 60 && shown.starts_with("acme yyy") && shown.ends_with('…'), "{shown}");
        let agent = crate::render::directory_for_agent(&dir, true);
        let t = d.team_info().unwrap();
        let person = crate::render::team(&t);
        for out in [&agent, &person] {
            assert!(out.contains(&shown) && !out.contains(&"y".repeat(60)), "{out}");
        }
        // The Reason CLI compares the name with the ones it kept: it gets it whole, as before.
        assert_eq!((t.name.as_str(), t.team_name.as_str()), (long.as_str(), long.as_str()));
        assert_eq!(d.link(false).await.unwrap().team, long);
    }

    #[test]
    fn each_machine_answers_for_its_own_terminal() {
        let cfg = crate::config::Config { person: Some("alex".into()), ..Default::default() };
        let d = Arc::new(super::super::test_daemon(cfg));
        let desk = iroh::SecretKey::generate();
        let mut team = crate::team::TeamState::found("acme", &d.person, &d.machine, &d.key);
        team.put_member(&d.key, desk.public(), "alex", "desk", true);
        d.inner.lock().unwrap().team = Some(team);
        let reg = SessionReg {
            key: "cli:terminal".into(),
            agent: "cli".into(),
            cwd: "/".into(),
            agent_session_id: None,
            pid: None,
            tier: Tier::Pull,
            name: Some("terminal".into()),
            claude_dir: None,
        };
        assert_eq!(d.register(Some(1), reg, GitInfo::default()).unwrap().name, "terminal");
        let mut theirs = d.row("terminal", "cli", "/", None);
        theirs.tier = Tier::Pull;
        let remotes = HashMap::from([(
            desk.public(),
            Remote {
                presence: Presence { sessions: vec![theirs], ..Default::default() },
                last_seen: util::now_ms(),
                online: true,
            },
        )]);
        let g = d.inner.lock().unwrap();
        let to = |spec: &str| {
            d.resolve(&g, &remotes, spec, None).unwrap().into_iter().map(|t| match t {
                Target::Session { .. } => "here".to_string(),
                Target::Remote { machine_name, .. } => machine_name,
            })
        };
        assert_eq!(to("alex/terminal").collect::<Vec<_>>(), ["here"]);
        assert_eq!(to("alex/terminal@desk").collect::<Vec<_>>(), ["desk"]);
    }

    #[test]
    fn on_a_teammates_machine_two_terminals_of_one_person_are_ambiguous_and_one_is_found() {
        let cfg = crate::config::Config { person: Some("bob".into()), ..Default::default() };
        let d = super::super::test_daemon(cfg);
        let (laptop, desk) = (iroh::SecretKey::generate(), iroh::SecretKey::generate());
        let mut team = crate::team::TeamState::found("acme", &d.person, &d.machine, &d.key);
        team.put_member(&d.key, laptop.public(), "alex", "laptop", true);
        team.put_member(&d.key, desk.public(), "alex", "desk", true);
        d.inner.lock().unwrap().team = Some(team);
        let mut terminal = d.row("terminal", "cli", "/", None);
        terminal.tier = Tier::Pull;
        let remote = |sessions: Vec<SessionInfo>| Remote {
            presence: Presence { sessions, ..Default::default() },
            last_seen: util::now_ms(),
            online: true,
        };
        let g = d.inner.lock().unwrap();
        // Only one of alex's machines has a terminal on: it is the one, as before.
        let remotes =
            HashMap::from([(laptop.public(), remote(vec![terminal.clone()])), (desk.public(), remote(vec![]))]);
        let found = d.resolve(&g, &remotes, "alex/terminal", None).unwrap();
        assert!(matches!(&found[..], [Target::Remote { machine_name, .. }] if machine_name == "laptop"));
        // Both: which one, by machine (a reply to a message from one names it).
        let remotes =
            HashMap::from([(laptop.public(), remote(vec![terminal.clone()])), (desk.public(), remote(vec![terminal]))]);
        let e = d.resolve(&g, &remotes, "alex/terminal", None).err().unwrap().to_string();
        assert!(
            e.contains("is ambiguous") && e.contains("alex/terminal@laptop") && e.contains("alex/terminal@desk"),
            "{e}"
        );
        assert_eq!(d.resolve(&g, &remotes, "alex/terminal@desk", None).unwrap().len(), 1);
    }

    /// A hook of the Codex thread `t`, naming its rollout as Codex's hooks do.
    fn codex_hook(event: &str, rollout: Option<&std::path::Path>) -> HookCall {
        HookCall {
            through_reason: Some(false),
            agent: "codex".into(),
            event: event.into(),
            session_id: "t".into(),
            cwd: Some("/work/web".into()),
            pid: None,
            mail: false,
            transcript: rollout.map(|p| p.to_string_lossy().into_owned()),
            doing: None,
            name: None,
            dirs: Vec::new(),
            keep: false,
            codex_home: None,
            no_transcript: false,
        }
    }

    /// Adds a turn event to a rollout, as Codex records it.
    fn record(rollout: &std::path::Path, kind: &str) {
        use std::io::Write;
        let line =
            serde_json::json!({"timestamp": "t", "type": "event_msg", "payload": {"type": kind, "turn_id": "1"}});
        let mut file = std::fs::OpenOptions::new().create(true).append(true).open(rollout).unwrap();
        writeln!(file, "{line}").unwrap();
    }

    fn rollout_dir(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("reason-network-{name}-{}", ulid::Ulid::generate()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// The session here that the hooks made (Claude Code's own registry on this machine is listed too).
    fn hooked(rows: Vec<SessionInfo>) -> SessionInfo {
        rows.into_iter().find(|r| r.agent != agent::CLAUDE_CODE).unwrap()
    }

    /// What the directory, and the presence teammates' machines get, say that session is.
    async fn shown(d: &Arc<Daemon>) -> (String, String) {
        let here = hooked(d.local_rows(None, false).await.unwrap()).status;
        (here, hooked(d.presence().await.sessions).status)
    }

    fn both(status: &str) -> (String, String) {
        (status.into(), status.into())
    }

    // #274: Codex runs no Stop hook when a turn fails or is interrupted.
    #[tokio::test]
    async fn a_codex_turn_that_ends_without_a_stop_hook_is_idle_once_its_rollout_records_the_end() {
        let dir = rollout_dir("codex-ended");
        // A failed turn ends as a finished one does (`task_complete`); an interrupted one with `turn_aborted`.
        for (hook, end) in [("prompt", "task_complete"), ("tool", "task_complete"), ("tool", "turn_aborted")] {
            let d = Arc::new(super::super::test_daemon(crate::config::Config::default()));
            let rollout = dir.join(format!("{hook}-{end}.jsonl"));
            record(&rollout, "task_started");
            d.hook(codex_hook(hook, Some(&rollout))).await.unwrap();
            assert_eq!(shown(&d).await, both("busy"), "{hook}: its turn runs");
            let since = hooked(d.local_rows(None, false).await.unwrap()).since;
            record(&rollout, end);
            assert_eq!(shown(&d).await, both("idle"), "{hook}, then {end} and no Stop hook");
            assert!(hooked(d.local_rows(None, false).await.unwrap()).since >= since, "idle since it was found so");
            // Its next turn is busy again, and ends the same way.
            record(&rollout, "task_started");
            d.hook(codex_hook("prompt", Some(&rollout))).await.unwrap();
            assert_eq!(shown(&d).await, both("busy"), "the next turn");
            record(&rollout, end);
            assert_eq!(shown(&d).await, both("idle"), "the next turn, ended by {end}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_codex_turn_that_still_runs_stays_busy_however_long_it_is_silent() {
        let d = Arc::new(super::super::test_daemon(crate::config::Config::default()));
        let dir = rollout_dir("codex-silent");
        let rollout = dir.join("rollout.jsonl");
        record(&rollout, "task_started");
        d.hook(codex_hook("tool", Some(&rollout))).await.unwrap();
        // Five hours without a hook: one long tool call.
        let then = util::now_ms() - 5 * 3_600_000;
        {
            let mut g = d.inner.lock().unwrap();
            let l = g.live.get_mut("codex:t").unwrap();
            (l.status, l.last_hook) = (Some(("busy".into(), then)), Some(then));
        }
        assert_eq!(shown(&d).await, both("busy"));
        // What a turn writes besides its start and end doesn't end it.
        record(&rollout, "token_count");
        record(&rollout, "agent_message");
        assert_eq!(shown(&d).await, both("busy"));
        assert_eq!(hooked(d.local_rows(None, false).await.unwrap()).since, Some(then), "busy since the hook said so");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_codex_session_stays_busy_between_its_prompt_hook_and_the_turns_start_in_its_rollout() {
        let dir = rollout_dir("codex-starting");
        // The turn before ended as usual: Stop, then its end in the rollout.
        let d = Arc::new(super::super::test_daemon(crate::config::Config::default()));
        let rollout = dir.join("known.jsonl");
        record(&rollout, "task_started");
        d.hook(codex_hook("prompt", Some(&rollout))).await.unwrap();
        d.hook(codex_hook("stop", Some(&rollout))).await.unwrap();
        record(&rollout, "task_complete");
        assert_eq!(shown(&d).await, both("idle"));
        // The next prompt's hook, before Codex has written that turn's start: the end is the turn before's.
        d.hook(codex_hook("prompt", Some(&rollout))).await.unwrap();
        assert_eq!(shown(&d).await, both("busy"), "the rollout's last turn is the one before");
        assert_eq!(shown(&d).await, both("busy"), "…however often it is looked at");
        record(&rollout, "task_started");
        assert_eq!(shown(&d).await, both("busy"), "the turn's start is written");
        record(&rollout, "turn_aborted");
        assert_eq!(shown(&d).await, both("idle"), "this turn's end");

        // The same with a rollout this daemon reads for the first time at that hook (it restarted), and a turn that
        // fails at once: its start and its end are both written before anyone looks.
        let d = Arc::new(super::super::test_daemon(crate::config::Config::default()));
        let rollout = dir.join("new.jsonl");
        record(&rollout, "task_started");
        record(&rollout, "task_complete");
        d.hook(codex_hook("prompt", Some(&rollout))).await.unwrap();
        assert_eq!(shown(&d).await, both("busy"), "the rollout's last turn is the one before");
        record(&rollout, "task_started");
        record(&rollout, "task_complete");
        assert_eq!(shown(&d).await, both("idle"), "this turn's end");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_codex_session_without_a_rollout_that_can_be_read_keeps_what_its_hooks_said() {
        let dir = rollout_dir("codex-unreadable");
        let busy_after = |rollout: Option<std::path::PathBuf>| async move {
            let d = Arc::new(super::super::test_daemon(crate::config::Config::default()));
            d.hook(codex_hook("prompt", rollout.as_deref())).await.unwrap();
            (shown(&d).await, d)
        };
        // Its hooks name no rollout (Codex has none for a remote thread store).
        assert_eq!(busy_after(None).await.0, both("busy"), "no rollout");
        // They name one that isn't there, or isn't a file.
        let missing = dir.join("missing.jsonl");
        let (said, d) = busy_after(Some(missing.clone())).await;
        assert_eq!(said, both("busy"), "a rollout that isn't there");
        // Written since, it still says nothing of where that hook was in it: the hook stands until the next one.
        record(&missing, "task_complete");
        assert_eq!(shown(&d).await, both("busy"), "a rollout that wasn't there at the hook");
        d.hook(codex_hook("stop", Some(&missing))).await.unwrap();
        assert_eq!(shown(&d).await, both("idle"), "its hooks still say when it is idle");
        assert_eq!(busy_after(Some(dir.clone())).await.0, both("busy"), "a folder");
        // One that could be read at the hook and can't be now.
        #[cfg(unix)]
        {
            let locked = dir.join("locked.jsonl");
            record(&locked, "task_started");
            let (said, d) = busy_after(Some(locked.clone())).await;
            assert_eq!(said, both("busy"));
            record(&locked, "task_complete");
            crate::util::chmod(&locked, 0o000).unwrap();
            // Root reads it anyway.
            if std::fs::File::open(&locked).is_err() {
                assert_eq!(shown(&d).await, both("busy"), "a rollout that can't be read");
            }
            crate::util::chmod(&locked, 0o600).unwrap();
            assert_eq!(shown(&d).await, both("idle"), "readable again, it records the end");
        }
        // Another agent's transcript is not a Codex rollout, whatever is in it.
        let d = Arc::new(super::super::test_daemon(crate::config::Config::default()));
        let other = dir.join("cursor.jsonl");
        record(&other, "task_started");
        d.hook(HookCall { agent: "cursor".into(), ..codex_hook("prompt", Some(&other)) }).await.unwrap();
        record(&other, "task_complete");
        assert_eq!(shown(&d).await, both("busy"), "another agent");
        let _ = std::fs::remove_dir_all(&dir);
    }

    // A subagent's hooks run under its root thread's session id and name the subagent's own rollout.
    #[tokio::test]
    async fn a_codex_session_is_idle_once_every_rollout_its_hooks_named_records_its_turns_end() {
        let dir = rollout_dir("codex-subagent");
        let (own, sub) = (dir.join("own.jsonl"), dir.join("subagent.jsonl"));
        let d = Arc::new(super::super::test_daemon(crate::config::Config::default()));
        record(&own, "task_started");
        d.hook(codex_hook("prompt", Some(&own))).await.unwrap();
        record(&sub, "task_started");
        d.hook(codex_hook("tool", Some(&sub))).await.unwrap();
        // The subagent is done, with no hook to say so; the turn that started it goes on.
        record(&sub, "task_complete");
        assert_eq!(shown(&d).await, both("busy"), "its own turn still runs");
        record(&own, "turn_aborted");
        assert_eq!(shown(&d).await, both("idle"), "both have ended");

        // An internal subagent still at work after the session's own turn stopped: no Stop hook runs for it.
        record(&own, "task_started");
        d.hook(codex_hook("prompt", Some(&own))).await.unwrap();
        d.hook(codex_hook("stop", Some(&own))).await.unwrap();
        record(&own, "task_complete");
        record(&sub, "task_started");
        d.hook(codex_hook("tool", Some(&sub))).await.unwrap();
        assert_eq!(shown(&d).await, both("busy"), "the subagent's turn runs");
        record(&sub, "task_complete");
        assert_eq!(shown(&d).await, both("idle"), "the subagent's turn has ended");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_codex_rollout_is_read_for_the_directory_only_while_the_daemons_lock_is_free() {
        let d = Arc::new(super::super::test_daemon(crate::config::Config::default()));
        let dir = rollout_dir("codex-lock");
        // A large one, new to this daemon: over a megabyte of a turn's output.
        let rollout = dir.join("large.jsonl");
        record(&rollout, "task_started");
        let output = serde_json::json!({"type": "response_item", "payload": {"output": "x".repeat(100_000)}});
        std::fs::write(&rollout, std::fs::read_to_string(&rollout).unwrap() + &format!("{output}\n").repeat(12))
            .unwrap();
        // Whether the lock was free at each read of it.
        let free = Arc::new(std::sync::Mutex::new(Vec::new()));
        let probe = {
            let (d, free, rollout) = (d.clone(), free.clone(), rollout.clone());
            move |path: &std::path::Path| {
                if path == rollout {
                    free.lock().unwrap().push(d.inner.try_lock().is_ok());
                }
            }
        };
        *crate::codex::BEFORE_READ.lock().unwrap() = Some(Box::new(probe));
        d.hook(codex_hook("prompt", Some(&rollout))).await.unwrap();
        assert_eq!(*free.lock().unwrap(), [true], "its hook reads it first, before taking the lock");
        let busy = shown(&d).await;
        record(&rollout, "task_complete");
        let idle = shown(&d).await;
        *crate::codex::BEFORE_READ.lock().unwrap() = None;
        assert_eq!((busy, idle), (both("busy"), both("idle")));
        let free = free.lock().unwrap();
        assert!(free.len() > 2 && free.iter().all(|free| *free), "{free:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn an_unlisted_session_is_in_no_directory_and_mail_to_its_name_still_reaches_it() {
        let cfg = crate::config::Config { person: Some("alex".into()), ..Default::default() };
        let d = Arc::new(super::super::test_daemon(cfg));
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
        // Connection 1 is a `mcp --no-register` server's; connection 2 an MCP server's like any other.
        d.unlist(1, None).unwrap();
        assert_eq!(
            d.register(Some(1), reg("codex:task", "/work/nightly"), GitInfo::default()).unwrap().name,
            "nightly-codex"
        );
        d.register(Some(2), reg("codex:api", "/work/api"), GitInfo::default()).unwrap();
        let names = |rows: Vec<SessionInfo>| {
            let mut names: Vec<String> = rows.into_iter().map(|r| r.name).collect();
            names.sort();
            names
        };
        // Not here, live or (once it has left) offline; and not among the sessions teammates' machines are told of,
        // which hear its name as an offline session's, kept for it.
        assert_eq!(names(d.who(Some("codex:task".into()), None, true).await.unwrap().sessions), ["api-codex"]);
        let presence = d.presence().await;
        assert_eq!(names(presence.sessions), ["api-codex"]);
        assert_eq!(
            (presence.known, presence.kept),
            (vec!["nightly-codex".to_string()], vec!["nightly-codex".to_string()])
        );
        {
            let g = d.inner.lock().unwrap();
            let to = |spec: &str| {
                let found = d.resolve(&g, &HashMap::new(), spec, None).map_err(|e| e.to_string())?;
                Ok::<_, String>(found.iter().map(Target::address).collect::<Vec<_>>())
            };
            // In no group, and not offered as one of the person's sessions; by its name, it is found.
            assert_eq!(to("*").unwrap(), ["alex/api-codex"]);
            assert_eq!(to("alex/*").unwrap(), ["alex/api-codex"]);
            assert!(to("alex").unwrap_err().ends_with("alex's are: alex/api-codex"));
            assert_eq!(to("alex/nightly-codex").unwrap(), ["alex/nightly-codex"]);
        }
        // Everything else is as for any session: it sends as itself, and mail to its name is its own.
        let sent =
            d.send("codex:task".into(), "api-codex", "hello", None, true, false, None, Vec::new()).await.unwrap();
        assert_eq!(sent.recipients[0].address, "alex/api-codex");
        d.send("codex:api".into(), "nightly-codex", "the reply", None, true, false, None, Vec::new()).await.unwrap();
        assert_eq!(d.unread("codex:task").unwrap().from, ["alex/api-codex"]);
        // The mark is the session's: gone offline it is not listed, and its hooks bring it back unlisted. A server
        // without the flag lists it.
        d.drop_conn(1);
        assert_eq!(names(d.who(None, None, true).await.unwrap().sessions), ["api-codex"]);
        d.register(None, reg("codex:task", "/work/nightly"), GitInfo::default()).unwrap();
        assert_eq!(names(d.presence().await.sessions), ["api-codex"]);
        d.register(Some(2), reg("codex:task", "/work/nightly"), GitInfo::default()).unwrap();
        assert_eq!(names(d.presence().await.sessions), ["api-codex", "nightly-codex"]);
        // Sessions of the agent process such a server serves are unlisted however they become known: those its hooks
        // made known before it said so, and after.
        let hooked = |key: &str, pid: u32| SessionReg { pid: Some(pid), ..reg(key, "/work/web") };
        d.register(None, hooked("codex:before", 7), GitInfo::default()).unwrap();
        d.register(None, hooked("codex:other", 8), GitInfo::default()).unwrap();
        d.unlist(3, Some(7)).unwrap();
        d.register(None, hooked("codex:after", 7), GitInfo::default()).unwrap();
        let g = d.inner.lock().unwrap();
        let unlisted = |key: &str| g.live[key].unlisted;
        assert_eq!((unlisted("codex:before"), unlisted("codex:after"), unlisted("codex:other")), (true, true, false));
    }

    /// A server whose client names no session takes its agent's only busy one, which may be another server's. One
    /// without the flag that finds a session a connected `mcp --no-register` server holds must not list it.
    #[tokio::test]
    async fn a_server_without_the_flag_leaves_unlisted_what_a_connected_no_register_server_holds() {
        let d = Arc::new(super::super::test_daemon(Default::default()));
        let reg = |key: &str, pid: Option<u32>| SessionReg {
            key: key.into(),
            agent: "codex".into(),
            cwd: "/work/nightly".into(),
            agent_session_id: None,
            pid,
            tier: Tier::Pull,
            name: None,
            claude_dir: None,
        };
        let unlisted = |key: &str| d.inner.lock().unwrap().live[key].unlisted;
        // Connection 1 is a `mcp --no-register` server's, serving agent process 7, whose hooks made `task` known.
        // Connection 2 is a `mcp --no-register` server's that registered `own` itself. Connection 3 has no flag.
        d.unlist(1, Some(7)).unwrap();
        d.register(None, reg("codex:task", Some(7)), GitInfo::default()).unwrap();
        d.unlist(2, None).unwrap();
        d.register(Some(2), reg("codex:own", None), GitInfo::default()).unwrap();
        assert!(unlisted("codex:task") && unlisted("codex:own"));
        d.mark_attached(3, Some("codex:task")).unwrap();
        d.mark_attached(3, Some("codex:own")).unwrap();
        assert_eq!((unlisted("codex:task"), unlisted("codex:own")), (true, true));
        // Once that server has gone, one without the flag that finds the session lists it, as before.
        d.drop_conn(1);
        d.mark_attached(3, Some("codex:task")).unwrap();
        assert!(!unlisted("codex:task"));
        // The other way: a `mcp --no-register` server (connection 4, serving process 9) that finds another agent
        // process's session leaves it listed. Its own process's, or one whose process isn't known, it unlists.
        d.unlist(4, Some(9)).unwrap();
        d.register(None, reg("codex:desk", Some(8)), GitInfo::default()).unwrap();
        d.register(None, reg("codex:anon", None), GitInfo::default()).unwrap();
        for key in ["codex:desk", "codex:task", "codex:anon"] {
            d.mark_attached(4, Some(key)).unwrap();
        }
        assert_eq!((unlisted("codex:desk"), unlisted("codex:task"), unlisted("codex:anon")), (false, false, true));
        // A session the client names is its own, whatever process its hooks ran from.
        d.mark_found(4, Some("codex:task")).unwrap();
        assert!(unlisted("codex:task"));
        d.unlist(5, Some(8)).unwrap();
        assert!(unlisted("codex:desk"));
    }

    /// A `mcp --no-register` server registers a session while one without the flag finds it: whichever is first, it
    /// ends unlisted.
    #[tokio::test]
    async fn a_session_registered_unlisted_while_another_server_finds_it_stays_unlisted() {
        use std::{
            sync::atomic::{AtomicBool, Ordering},
            time::{Duration, Instant},
        };
        let d = Arc::new(super::super::test_daemon(Default::default()));
        let reg = SessionReg {
            key: "codex:task".into(),
            agent: "codex".into(),
            cwd: "/work/nightly".into(),
            agent_session_id: None,
            pid: None,
            tier: Tier::Pull,
            name: None,
            claude_dir: None,
        };
        // Connection 1 is the `mcp --no-register` server's. Connection 2 has no flag.
        d.unlist(1, None).unwrap();
        d.register(None, reg.clone(), GitInfo::default()).unwrap();
        let (done, mut listed, mut rounds) = (AtomicBool::new(false), 0, 0);
        std::thread::scope(|s| {
            for _ in 0..2 {
                s.spawn(|| {
                    while !done.load(Ordering::Relaxed) {
                        let _ = d.mark_attached(2, Some("codex:task"));
                    }
                });
            }
            let started = Instant::now();
            while started.elapsed() < Duration::from_millis(500) {
                let _ = d.register(Some(1), reg.clone(), GitInfo::default());
                std::thread::yield_now();
                // As it was before that, for the next round.
                let mut g = d.inner.lock().unwrap();
                let l = g.live.get_mut("codex:task").unwrap();
                listed += usize::from(!l.unlisted);
                (l.conn, l.unlisted, rounds) = (None, false, rounds + 1);
            }
            done.store(true, Ordering::Relaxed);
        });
        assert_eq!(listed, 0, "of {rounds}");
    }

    /// A `mcp --no-register` server that has hung up before the daemon reads what it said.
    #[test]
    fn a_no_register_server_that_has_gone_leaves_nothing_behind() {
        let d = Arc::new(super::super::test_daemon(Default::default()));
        // Connection 1 was handed out and has hung up since.
        d.inner.lock().unwrap().next_conn = 1;
        d.unlist(1, Some(7)).unwrap();
        assert!(d.inner.lock().unwrap().unlisted_conns.is_empty());
        let hooked = SessionReg {
            key: "codex:next".into(),
            agent: "codex".into(),
            cwd: "/work/web".into(),
            agent_session_id: None,
            pid: Some(7),
            tier: Tier::Pull,
            name: None,
            claude_dir: None,
        };
        d.register(None, hooked, GitInfo::default()).unwrap();
        assert!(!d.inner.lock().unwrap().live["codex:next"].unlisted);
    }

    #[test]
    fn with_every_folder_off_only_what_is_known_to_be_in_one_that_is_on_is_shown() {
        let cfg = crate::config::Config {
            folders: [("/".to_string(), "off".to_string()), ("/work/api".to_string(), "on".to_string())].into(),
            share_unmanaged: true,
            ..Default::default()
        };
        let d = super::super::test_daemon(cfg);
        // Remembered: the person's terminal, last used in a folder that is off now, and an agent's session at `/`.
        for (key, name, cwd) in [
            (super::super::sessions::TERMINAL, "terminal", "/work/private"),
            ("codex:1", "codex", "/"),
            ("codex:2", "api-codex", "/work/api"),
        ] {
            let r = Remembered {
                name: name.into(),
                key: key.into(),
                agent: key.split(':').next().unwrap().into(),
                cwd: cwd.into(),
                repo: Some("acme/repo".into()),
                branch: Some("main".into()),
                doing: None,
                tier: Tier::Pull,
                last_seen: util::now_ms(),
                attached: true,
                mailbox: key == super::super::sessions::TERMINAL,
            };
            d.inner.lock().unwrap().store.upsert_session(&r, &d.person).unwrap();
        }
        let g = d.inner.lock().unwrap();
        let mut names: Vec<String> = d.candidates(&g, &HashMap::new()).into_iter().map(|c| c.name).collect();
        names.sort();
        assert_eq!(names, ["api-codex", "terminal"]);
        // Nor is it said, here, where the terminal was.
        let terminal = d.remembered(&g).into_iter().find(|r| r.name == "terminal").unwrap();
        assert_eq!((terminal.cwd.as_str(), terminal.repo, terminal.branch), ("/", None, None));
        // Claude Code's own list may not say where a session works.
        let claude = |v: serde_json::Value| -> ClaudeSession { serde_json::from_value(v).unwrap() };
        let list =
            vec![claude(serde_json::json!({ "pid": 1 })), claude(serde_json::json!({ "pid": 2, "cwd": "/work/api" }))];
        assert_eq!(d.shared(list).iter().map(|c| c.pid).collect::<Vec<_>>(), [2]);
    }

    #[test]
    fn presence_leaves_out_sessions_in_a_folder_that_is_off() {
        let cfg = crate::config::Config {
            folders: [("/work/private".to_string(), "off".to_string())].into(),
            share_unmanaged: true,
            ..Default::default()
        };
        let d = super::super::test_daemon(cfg);
        // Remembered from before the folder was off, and one that wasn't in it.
        for (name, cwd) in [("taxes-claude", "/work/private/taxes"), ("api-claude", "/work/api")] {
            let r = Remembered {
                name: name.into(),
                key: format!("claude-code:{name}"),
                agent: agent::CLAUDE_CODE.into(),
                cwd: cwd.into(),
                repo: None,
                branch: None,
                doing: None,
                tier: Tier::Push,
                last_seen: util::now_ms(),
                attached: true,
                mailbox: false,
            };
            d.inner.lock().unwrap().store.upsert_session(&r, &d.person).unwrap();
        }
        assert_eq!(d.presence_of(Vec::new()).known, ["api-claude"]);
        // Claude Code's own list: neither registered nor shown without Reason Network.
        let claude = |pid: u32, cwd: &str| -> ClaudeSession {
            serde_json::from_value(serde_json::json!({ "pid": pid, "cwd": cwd })).unwrap()
        };
        let shown = d.shared(vec![claude(1, "/work/private"), claude(2, "/work/api"), claude(3, "/work/private/x")]);
        assert_eq!(shown.iter().map(|c| c.pid).collect::<Vec<_>>(), [2]);
        // Nor can a message reach the remembered one.
        let g = d.inner.lock().unwrap();
        let names: Vec<String> = d.candidates(&g, &HashMap::new()).into_iter().map(|c| c.name).collect();
        assert_eq!(names, ["api-claude"]);
    }
}
