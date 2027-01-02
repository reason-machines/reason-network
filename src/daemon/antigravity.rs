use super::{Daemon, Inner, Live, log, sessions::HOOK_TTL_MS};
use crate::{
    antigravity::{Route, cli_transcript},
    git::GitInfo,
    proto::{SessionReg, Tier},
    util,
};
use anyhow::{Result, bail};
use std::{sync::Arc, time::Instant};

/// Turns teammates' agents may start in a CLI conversation until its person starts one again. Agents waking each other,
/// in a ring of any size, stop there.
const WAKE_BUDGET: u32 = 6;
/// How long a turn started here may take to show up in the hooks. Mail meanwhile waits for that turn.
const STARTING_MS: i64 = 90_000;

/// The way into a conversation of Antigravity's CLI, which has no sidecar, and the turns started through it.
#[derive(Default)]
pub(super) struct Cli {
    /// From `reason-network wake` in its shell. Kept in memory only.
    route: Option<Route>,
    /// Its agent has been asked to run that, since there was last a route.
    asked: bool,
    /// Turns teammates' agents started in it since its person last did.
    woken: u32,
    /// Turns started in it (or carried on by a Stop hook with mail) that its hooks haven't shown starting yet, and when
    /// the last one was.
    owed: u32,
    woke_at: i64,
    /// When its person last started a turn.
    human_at: i64,
}

impl Cli {
    /// The route mail may start a turn through now. Else why it waits, when the hooks' own note doesn't say.
    pub(super) fn way_in(&self, busy: bool, by_agent: bool, now: i64) -> Result<Route, Option<&'static str>> {
        let route = self.route.clone().filter(|_| !busy).ok_or(None)?;
        if self.owed > 0 && now - self.woke_at < STARTING_MS {
            return Err(Some("queued: a turn started for an earlier message is on its way; it sees this in that turn"));
        }
        if by_agent && self.woken >= WAKE_BUDGET {
            return Err(Some(
                "queued: teammates' agents have woken this session a lot since its user last used it; it sees this in \
                 its next turn, once its user prompts it",
            ));
        }
        Ok(route)
    }

    /// A turn starts in it with mail.
    pub(super) fn started(&mut self, by_agent: bool, now: i64) {
        self.woken += u32::from(by_agent);
        self.owed += 1;
        self.woke_at = now;
    }

    /// Its hooks show a turn starting: one started here while any is owed, however late its first hook. Else its person's.
    pub(super) fn turn(&mut self, now: i64) {
        if self.owed > 0 {
            self.owed -= 1;
        } else {
            self.woken = 0;
            self.human_at = now;
        }
    }

    /// Its route didn't take a message, so the turn counted for it never started.
    pub(super) fn failed(&mut self, by_agent: bool) {
        self.woken = self.woken.saturating_sub(u32::from(by_agent));
        self.owed = self.owed.saturating_sub(1);
        self.route = None;
        self.asked = false;
    }
}

impl Live {
    /// Whether it is a conversation of Antigravity's CLI.
    pub(super) fn is_cli(&self) -> bool {
        self.reg.agent == "antigravity"
            && self.transcript.as_ref().is_some_and(|t| cli_transcript(&t.to_string_lossy()))
    }

    /// Drops a route whose person has started no turn for as long as a session with quiet hooks is kept: nobody would
    /// see a woken turn. Or with `gone`, one of a process that is.
    pub(super) fn lapse(&mut self, gone: bool, now: i64) {
        if self.cli.route.is_some() && (gone || now - self.cli.human_at > HOOK_TTL_MS) {
            self.cli.route = None;
            self.cli.asked = false;
            self.reg.tier = Tier::Turn;
        }
    }
}

impl Daemon {
    pub(super) fn attach_antigravity(self: &Arc<Self>, conn: u64) -> Result<usize> {
        // Native hooks mark canonical session rows as App conversations. Restore those bindings after restarts
        // without asking an idle agent to run again; arbitrary MCP registrations cannot create an App binding.
        let bindings = {
            let mut g = self.inner.lock().unwrap();
            self.prune(&mut g);
            let candidates = g.store.native_app_sessions(util::now_ms() - super::sessions::FORGET_MS)?;
            let mut allowed = Vec::new();
            for candidate in candidates {
                if g.store
                    .native_app_roots(&candidate.0.key)?
                    .is_some_and(|roots| roots.iter().all(|root| !self.cfg.off_in(root)))
                {
                    allowed.push(candidate);
                }
            }
            allowed
        };
        for (known, hook_at) in &bindings {
            if self.inner.lock().unwrap().live.contains_key(&known.key) {
                continue;
            }
            let Some(id) = known.key.strip_prefix("antigravity:") else { continue };
            let reg = SessionReg {
                key: known.key.clone(),
                agent: "antigravity".into(),
                cwd: known.cwd.clone(),
                agent_session_id: Some(id.into()),
                pid: None,
                tier: Tier::Push,
                name: Some(known.name.clone()),
                claude_dir: None,
            };
            let git = GitInfo { root: None, repo: known.repo.clone(), branch: known.branch.clone() };
            if self.register(Some(conn), reg, git).is_err() {
                continue;
            }
            if let Some(l) = self.inner.lock().unwrap().live.get_mut(&known.key) {
                l.last_hook = Some(*hook_at);
            }
        }
        let mut g = self.inner.lock().unwrap();
        self.prune(&mut g);
        // It hung up while this was under way (see `register_quiet`): mail would go to a sidecar that is gone.
        if conn <= g.next_conn && !g.conns.contains_key(&conn) {
            bail!("the sidecar's connection has closed");
        }
        g.antigravity_conn = Some(conn);
        let keys: Vec<String> = g
            .live
            .iter()
            .filter(|(_, l)| {
                // CLI conversations have no verified App binding and retain hook delivery.
                l.reg.agent == "antigravity"
                    && l.last_hook.is_some()
                    && bindings.iter().any(|(known, _)| known.key == l.reg.key)
                    && l.retry.is_none_or(|(at, _)| Instant::now() >= at)
            })
            .map(|(key, _)| key.clone())
            .collect();
        let mut changed = false;
        for key in &keys {
            let l = g.live.get_mut(key).expect("selected above");
            changed |= l.conn != Some(conn) || !l.mcp_push || l.reg.tier != Tier::Push || !l.attached;
            l.conn = Some(conn);
            l.mcp_push = true;
            l.reg.tier = Tier::Push;
            l.attached = true;
            let address = self.addr(&l.name);
            let waiting = g.pending(&address)?.into_iter().filter(|m| m.wake).collect::<Vec<_>>();
            if !waiting.is_empty() {
                self.deliver(&mut g, key, waiting, true);
            }
        }
        if changed {
            self.presence_changed();
        }
        Ok(keys.len())
    }
}

impl Daemon {
    /// The way into a CLI conversation, from its own shell. Returns its address. Never for any other session, whose mail
    /// would go to an address the caller chose, nor the App's, which its sidecar wakes.
    pub(super) fn route_antigravity(&self, conversation: &str, route: Route) -> Result<String> {
        if !route.local() {
            bail!("the language server it names is not on this machine");
        }
        let mut g = self.inner.lock().unwrap();
        self.prune(&mut g);
        let Some(l) = g.live.get_mut(&format!("antigravity:{conversation}")).filter(|l| l.is_cli()) else {
            bail!(
                "Reason Network knows no such conversation of Antigravity's CLI: its hooks register one as a turn starts"
            )
        };
        let address = self.addr(&l.name);
        log(&format!("session {address} can be woken ({route:?})"));
        l.cli.route = Some(route);
        l.cli.human_at = l.cli.human_at.max(l.since);
        l.push_failed = false;
        l.reg.tier = Tier::Push;
        self.presence_changed();
        Ok(address)
    }

    /// Whether a hook asks the agent of the CLI conversation `key` for a route: once, each time it has none. Only if
    /// mail went to or from it (before a restart too), and not in a turn so long that the route would lapse at once.
    pub(super) fn ask_route(&self, g: &mut Inner, key: &str, now: i64) -> Result<bool> {
        let Some(l) = g
            .live
            .get_mut(key)
            .filter(|l| l.is_cli() && l.cli.route.is_none() && !l.cli.asked && now - l.cli.human_at <= HOOK_TTL_MS)
        else {
            return Ok(false);
        };
        l.cli.asked = l.attached || g.store.session_by_key(key)?.is_some_and(|r| r.attached);
        Ok(l.cli.asked)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::HookCall;

    #[test]
    fn a_sidecar_that_hung_up_while_it_attached_is_not_attached() {
        let d = Arc::new(super::super::test_daemon(Default::default()));
        // Connection 1 has come and gone.
        d.inner.lock().unwrap().next_conn = 1;
        assert!(d.attach_antigravity(1).is_err());
        assert_eq!(d.inner.lock().unwrap().antigravity_conn, None);
        // One that is there is.
        d.attach_antigravity(2).unwrap();
        assert_eq!(d.inner.lock().unwrap().antigravity_conn, Some(2));
    }

    fn route() -> Route {
        Route { address: "127.0.0.1:1".into(), token: "secret".into() }
    }

    fn hook(agent: &str, event: &str, app: &str, pid: Option<u32>) -> HookCall {
        HookCall {
            through_reason: Some(false),
            agent: agent.into(),
            event: event.into(),
            session_id: "c1".into(),
            cwd: Some("/work/api".into()),
            pid,
            mail: true,
            transcript: Some(format!("/home/alex/.gemini/{app}/brain/c1/transcript.jsonl")),
            doing: None,
            name: None,
            codex_home: None,
            no_transcript: false,
            dirs: Vec::new(),
            keep: false,
        }
    }

    #[test]
    fn one_turn_is_started_at_a_time_and_agents_start_only_so_many() {
        let mut cli = Cli { route: Some(route()), ..Default::default() };
        let waits = |cli: &Cli, by_agent, now| cli.way_in(false, by_agent, now).unwrap_err().unwrap_or("its hooks");
        cli.turn(0);
        assert!(cli.way_in(false, true, 0).is_ok());
        assert_eq!(cli.way_in(true, true, 0), Err(None), "a turn runs: its hooks show mail in it");
        // One is on its way: more mail waits for it, but not for good.
        cli.started(true, 0);
        assert!(waits(&cli, true, STARTING_MS - 1).contains("on its way"));
        assert!(cli.way_in(false, true, STARTING_MS).is_ok());
        // However late it shows up, it isn't the person's: the agents' turns are still counted.
        cli.turn(STARTING_MS * 10);
        assert_eq!((cli.woken, cli.owed, cli.human_at), (1, 0, 0));
        for _ in 1..WAKE_BUDGET {
            assert!(cli.way_in(false, true, 0).is_ok());
            cli.started(true, 0);
            cli.turn(0);
        }
        assert!(waits(&cli, true, 0).contains("woken this session a lot"));
        assert!(cli.way_in(false, false, 0).is_ok(), "a person's own message still wakes it");
        // Nor is a turn a Stop hook carried on with mail. The next one is.
        cli.started(false, 0);
        cli.turn(0);
        assert!(cli.way_in(false, true, 0).is_err());
        cli.turn(7);
        assert!(cli.way_in(false, true, 7).is_ok());
        assert_eq!(cli.human_at, 7);
        // One whose send failed never started: it doesn't count.
        for by_agent in [true, false] {
            cli.started(true, 7);
            cli.turn(7);
            cli.started(by_agent, 7);
            cli.failed(by_agent);
            assert_eq!((cli.woken, cli.owed, cli.route.is_none()), (1, 0, true));
            cli.turn(7);
        }
    }

    /// Another agent writes to the session at `to`.
    async fn write(d: &Arc<Daemon>, to: &str) {
        d.hook(hook("cursor", "start", "", None)).await.unwrap();
        d.send("cursor:c1".into(), to, "hi", None, true, false, None, Vec::new()).await.unwrap();
    }

    #[tokio::test]
    async fn only_a_conversation_mail_went_to_or_from_is_asked_for_a_route() {
        let d = Arc::new(super::super::test_daemon(Default::default()));
        let prompt = || d.hook(hook("antigravity", "prompt", "antigravity-cli", None));
        let first = prompt().await.unwrap();
        assert!(!first.ask_wake && !prompt().await.unwrap().ask_wake, "it never used the network");
        write(&d, &first.address.unwrap()).await;
        let shown = prompt().await.unwrap();
        assert!(shown.text.is_some() && shown.ask_wake);
        assert!(!prompt().await.unwrap().ask_wake, "asked once");
        // The route went with the daemon, or its process. That it had mail is remembered.
        d.inner.lock().unwrap().live.remove("antigravity:c1");
        assert!(prompt().await.unwrap().ask_wake);

        let d = Arc::new(super::super::test_daemon(Default::default()));
        let prompt = || d.hook(hook("antigravity", "prompt", "antigravity-cli", None));
        assert!(!prompt().await.unwrap().ask_wake);
        let to = d.hook(hook("cursor", "start", "", None)).await.unwrap().address.unwrap();
        d.send("antigravity:c1".into(), &to, "hi", None, true, false, None, Vec::new()).await.unwrap();
        assert!(prompt().await.unwrap().ask_wake, "it sent some");
    }

    #[tokio::test]
    async fn a_linked_conversation_keeps_its_name_and_mail_once_its_process_is_gone() {
        let d = Arc::new(super::super::test_daemon(Default::default()));
        let prompt = |id: &str| {
            d.hook(HookCall { session_id: id.into(), ..hook("antigravity", "prompt", "antigravity-cli", None) })
        };
        let first = prompt("c1").await.unwrap().address.unwrap();
        d.route_antigravity("c1", route()).unwrap();
        write(&d, &first).await;
        let mut exited = std::process::Command::new(std::env::current_exe().unwrap())
            .arg("--list")
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        exited.wait().unwrap();
        d.inner.lock().unwrap().live.get_mut("antigravity:c1").unwrap().reg.pid = Some(exited.id());
        d.prune(&mut d.inner.lock().unwrap());
        assert!(!d.inner.lock().unwrap().live.contains_key("antigravity:c1"));
        let next = prompt("c2").await.unwrap();
        assert!(next.address.as_ref() != Some(&first) && next.text.is_none(), "{next:?}");
        let back = prompt("c1").await.unwrap();
        assert!(back.address == Some(first) && back.text.is_some(), "{back:?}");
    }

    #[tokio::test]
    async fn only_a_conversation_of_the_cli_takes_a_route() {
        for (agent, app) in [("cursor", "antigravity-cli"), ("antigravity", "antigravity")] {
            let d = Arc::new(super::super::test_daemon(Default::default()));
            let address = d.hook(hook(agent, "prompt", app, None)).await.unwrap().address.unwrap();
            d.hook(hook("copilot", "start", "", None)).await.unwrap();
            d.send("copilot:c1".into(), &address, "hi", None, true, false, None, Vec::new()).await.unwrap();
            assert!(!d.hook(hook(agent, "prompt", app, None)).await.unwrap().ask_wake, "{agent} in {app}");
            assert!(d.route_antigravity("c1", route()).is_err(), "{agent} in {app}");
            assert!(d.inner.lock().unwrap().live.values().all(|l| l.cli.route.is_none()));
        }
        let d = Arc::new(super::super::test_daemon(Default::default()));
        assert!(d.route_antigravity("c1", route()).is_err(), "its hooks haven't registered it");
        d.hook(hook("antigravity", "prompt", "antigravity-cli", None)).await.unwrap();
        for address in
            ["192.0.2.1:80", "example.com:80", "localhost:1@example.com:80", "localhost.example.com:80", "localhost"]
        {
            let route = Route { address: address.into(), ..route() };
            assert!(d.route_antigravity("c1", route).is_err(), "{address} is not on this machine");
        }
        for address in ["[::1]:80", "127.0.0.1:80", "localhost:80"] {
            d.route_antigravity("c1", Route { address: address.into(), ..route() }).unwrap();
        }
        assert!(d.inner.lock().unwrap().live["antigravity:c1"].reg.tier == Tier::Push);
        assert!(!format!("{:?}", route()).contains("secret"));
    }

    #[tokio::test]
    async fn a_route_goes_with_its_process_or_when_its_person_is_away_and_is_asked_for_again() {
        let d = Arc::new(super::super::test_daemon(Default::default()));
        let me = std::process::id();
        let call = |event, pid| d.hook(hook("antigravity", event, "antigravity-cli", Some(pid)));
        write(&d, &call("prompt", me).await.unwrap().address.unwrap()).await;
        assert!(call("prompt", me).await.unwrap().ask_wake);
        let has_route = || d.inner.lock().unwrap().live["antigravity:c1"].cli.route.is_some();
        d.route_antigravity("c1", route()).unwrap();
        d.prune(&mut d.inner.lock().unwrap());
        assert!(has_route(), "its person was just here");
        d.inner.lock().unwrap().live.get_mut("antigravity:c1").unwrap().cli.human_at -= HOOK_TTL_MS + 1;
        d.prune(&mut d.inner.lock().unwrap());
        assert!(!has_route());
        assert!(d.inner.lock().unwrap().live["antigravity:c1"].reg.tier == Tier::Turn);
        assert!(!call("prompt", me).await.unwrap().ask_wake, "in the same long turn a new route would lapse at once");
        assert!(!call("stop", me).await.unwrap().ask_wake, "asking at a stop would carry the turn on");
        assert!(call("prompt", me).await.unwrap().ask_wake, "its person is back");
        d.route_antigravity("c1", route()).unwrap();
        call("stop", me).await.unwrap();
        assert!(has_route());
        call("start", me + 1).await.unwrap();
        assert!(!has_route());
        assert!(call("prompt", me + 1).await.unwrap().ask_wake);
    }
}
