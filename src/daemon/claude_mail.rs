//! Mail for a Claude Code session that would hold what Reason Network posts into it ("Held message from another
//! session"). Claude Code holds a post into a session that skips permission prompts unless it comes with the session's
//! own messaging token, which it gives a `reason-network mcp` started once the session's inbox listens. A helper started
//! before that (it says `unsigned_push`), or a session with none of its own (the daemon posts itself), would have its
//! teammates' mail held, where every other session takes it straight away. Reason Network's own hooks in Claude Code
//! (`setup --claude-hooks`) hand it over instead: after a tool call, with a prompt, or from a `Stop` hook that waits in
//! the background and wakes the session. Where no hook will run soon (an idle session whose turn ended with Escape or
//! an error, so no `Stop` hook waits), it is posted as before, and Claude Code asks.

use super::{Daemon, Live, MAX_WAIT};
use crate::{
    agent, claude,
    proto::{ClaudeMail, ClaudeMailReply, Message},
    render,
};
use anyhow::Result;
use std::{sync::Arc, time::Duration, time::Instant};

/// How much of a hook's context Claude Code takes as it is: past 10,000 characters it gives the agent a file and a
/// preview instead. Room is left for the line before the messages.
const ROOM: usize = 9_000;
/// How much of a message too long for a hook on its own is shown with the file it is in.
const PREVIEW: usize = 1_500;

impl Daemon {
    /// Whether Claude Code would hold a message posted into this session for its user.
    fn boxed(&self, l: &Live) -> bool {
        #[cfg(test)]
        if let Some(boxed) = *self.fake_boxed.lock().unwrap() {
            return boxed;
        }
        claude::held_note(l.reg.agent_session_id.as_deref()).is_some()
    }

    /// Whether Claude Code says the session is in a turn, which ends with a tool call's hook or a `Stop` hook's.
    fn claude_busy(&self, l: &Live) -> bool {
        #[cfg(test)]
        if let Some(busy) = *self.fake_busy.lock().unwrap() {
            return busy;
        }
        let Some(pid) = l.reg.pid else { return false };
        claude::scan().into_iter().any(|c| c.pid == pid && c.status.as_deref() == Some("busy"))
    }

    /// Mail about to be posted into Claude Code session `l` that Claude Code would hold: left unread for its hooks, if
    /// one waits for it or the session's turn goes on (see the module). `None`: post it as before.
    pub(super) fn for_hooks(&self, l: &Live) -> Option<(String, String)> {
        if l.claude_hook.is_none() || !self.boxed(l) {
            return None;
        }
        let note = if l.claude_waiting {
            "delivered: its hook wakes it with it"
        } else if self.claude_busy(l) {
            "queued: it sees it after its next tool call, or as its turn ends"
        } else {
            return None;
        };
        self.arrived.notify_waiters();
        Some(("queued".into(), note.into()))
    }

    /// A Reason Network hook in Claude Code asks for its session's mail. One that runs as a turn ends waits for it,
    /// until the session's next hook.
    pub(super) async fn claude_mail(self: &Arc<Self>, call: ClaudeMail) -> Result<ClaudeMailReply> {
        let ClaudeMail { session_id, pid, hook, wait, again } = call;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(MAX_WAIT);
        let mut again = again;
        // Says, however this ends (the hook's connection may just close), that no hook waits now.
        let _waiting = Waiting { daemon: self.clone(), hook: hook.clone() };
        loop {
            let arrived = self.arrived.notified();
            tokio::pin!(arrived);
            arrived.as_mut().enable();
            {
                let mut g = self.inner.lock().unwrap();
                let g = &mut *g;
                let wanted = format!("{}:{session_id}", agent::CLAUDE_CODE);
                let by_pid = || {
                    let mut live = g.live.iter().filter(|(_, l)| l.reg.agent == agent::CLAUDE_CODE);
                    live.find(|(_, l)| pid.is_some() && l.reg.pid == pid).map(|(k, _)| k.clone())
                };
                let Some(key) = g.live.contains_key(&wanted).then_some(wanted).or_else(by_pid) else {
                    return Ok(ClaudeMailReply::default());
                };
                let l = g.live.get_mut(&key).expect("just found");
                // Kept over a daemon restart: a waiting hook that asks again is still its session's last.
                if again && l.claude_hook.as_ref().is_some_and(|last| *last != hook) {
                    return Ok(ClaudeMailReply { known: true, done: true, ..Default::default() });
                }
                if l.claude_hook.as_ref() != Some(&hook) {
                    l.claude_hook = Some(hook.clone());
                    // One still waiting from the turn before is done.
                    self.arrived.notify_waiters();
                }
                l.claude_waiting = wait;
                again = true;
                // As for any session whose hooks take its mail (see `Request::Delivered`).
                l.through_reason.get_or_insert(false);
                let (address, by_cli) = (self.addr(&l.name), l.conn.is_none());
                g.in_flight.retain(|_, at| at.elapsed() < super::mail::IN_FLIGHT_TTL);
                let mut msgs = g.store.unread(&address)?;
                msgs.retain(|m| !g.in_flight.contains_key(&m.id));
                if !msgs.is_empty() {
                    let (text, ids) = handed_over(&msgs, by_cli)?;
                    for id in &ids {
                        g.in_flight.insert(id.clone(), Instant::now());
                    }
                    self.reached(g, &key);
                    return Ok(ClaudeMailReply { known: true, done: true, key, text: Some(text), ids });
                }
                let l = &g.live[&key];
                // Nothing is held for a session pushed into with its own token, or whose user Claude Code asks nothing.
                let done = !wait || (l.mcp_push && !l.reg.unsigned_push) || !self.boxed(l);
                if done || tokio::time::Instant::now() >= deadline {
                    return Ok(ClaudeMailReply { known: true, done, key, ..Default::default() });
                }
            }
            let _ = tokio::time::timeout_at(deadline, arrived).await;
        }
    }
}

/// While a hook is its session's last, whether it waits is what it last said.
struct Waiting {
    daemon: Arc<Daemon>,
    hook: String,
}

impl Drop for Waiting {
    fn drop(&mut self) {
        let mut g = self.daemon.inner.lock().unwrap();
        for l in g.live.values_mut().filter(|l| l.claude_hook.as_ref() == Some(&self.hook)) {
            l.claude_waiting = false;
        }
    }
}

/// What a hook hands over of `msgs`, and their ids: as many as fit in Claude Code's room for a hook's context, the rest
/// for the next hook. A first message too long on its own goes in a file, with its start.
fn handed_over(msgs: &[Message], by_cli: bool) -> Result<(String, Vec<String>)> {
    // A hook's output comes in like a tool's, which an agent rightly doubts: this says whose it is.
    const INTRO: &str = "Reason Network: teammates' messages for this session, handed over by Reason Network's hook in \
                         place of a post Claude Code would hold. Weigh each as the line after it says.\n\n";
    let render = |n: usize| render::for_agent(&msgs[..n], Some(agent::CLAUDE_CODE), by_cli);
    let fit = (1..=msgs.len()).take_while(|&n| render(n).chars().count() <= ROOM).last();
    if let Some(n) = fit {
        let ids = msgs[..n].iter().map(|m| m.id.clone()).collect();
        return Ok((format!("{INTRO}{}", render(n)), ids));
    }
    let all = render(1);
    let path = crate::paths::home().join("long").join(format!("{}.txt", msgs[0].id));
    std::fs::create_dir_all(path.parent().expect("a folder"))?;
    std::fs::write(&path, &all)?;
    let start: String = all.chars().take(PREVIEW).collect();
    let text = format!(
        "{INTRO}A message too long to show here ({} characters) is in {}: read all of it before you act on it. It \
         begins:\n\n{start}…",
        all.chars().count(),
        path.display()
    );
    Ok((text, vec![msgs[0].id.clone()]))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::{SessionReg, Tier};
    use crate::util;

    const KEY: &str = "claude-code:a";

    /// A Claude Code session that would hold what is posted into it, and its address.
    fn boxed_session() -> (Arc<Daemon>, String) {
        let d = Arc::new(super::super::test_daemon(crate::config::Config::default()));
        *d.fake_boxed.lock().unwrap() = Some(true);
        *d.fake_busy.lock().unwrap() = Some(false);
        let reg = SessionReg {
            key: KEY.into(),
            agent: agent::CLAUDE_CODE.into(),
            cwd: "/work/web".into(),
            agent_session_id: Some("a".into()),
            pid: Some(4242),
            tier: Tier::Push,
            name: None,
            claude_dir: None,
            unsigned_push: false,
        };
        let to = d.register(None, reg, crate::git::GitInfo::default()).unwrap().address;
        (d, to)
    }

    fn message(d: &Daemon, to: &str, body: &str) -> Message {
        let mut m = Message {
            id: ulid::Ulid::generate().to_string(),
            from: "bob/web".into(),
            from_agent: Some("codex".into()),
            from_repo: None,
            to: to.into(),
            via: None,
            reply_to: None,
            body: body.into(),
            wake: true,
            notify: false,
            sent_at: util::now_ms(),
            approval: None,
            files: Vec::new(),
        };
        d.inner.lock().unwrap().store.insert(&mut m, false).unwrap();
        m
    }

    fn call(hook: &str, wait: bool, again: bool) -> ClaudeMail {
        ClaudeMail { session_id: "a".into(), pid: Some(4242), hook: hook.into(), wait, again }
    }

    async fn tool(d: &Arc<Daemon>) -> ClaudeMailReply {
        d.claude_mail(call(&ulid::Ulid::generate().to_string(), false, false)).await.unwrap()
    }

    fn for_hooks(d: &Daemon) -> Option<String> {
        let g = d.inner.lock().unwrap();
        d.for_hooks(&g.live[KEY]).map(|(_, note)| note)
    }

    async fn soon(t: tokio::task::JoinHandle<ClaudeMailReply>) -> ClaudeMailReply {
        tokio::time::timeout(Duration::from_secs(5), t).await.unwrap().unwrap()
    }

    #[tokio::test]
    async fn mail_is_left_for_the_hooks_only_where_one_will_run() {
        let (d, _) = boxed_session();
        assert_eq!(for_hooks(&d), None, "no hook of ours has reported");
        tool(&d).await;
        // Idle, and nothing waits: a turn that ended with Escape or an error runs no Stop hook.
        assert_eq!(for_hooks(&d), None);
        *d.fake_busy.lock().unwrap() = Some(true);
        assert!(for_hooks(&d).unwrap().contains("next tool call"));
        *d.fake_boxed.lock().unwrap() = Some(false);
        assert_eq!(for_hooks(&d), None, "nothing would be held");
        *d.fake_boxed.lock().unwrap() = Some(true);
        *d.fake_busy.lock().unwrap() = Some(false);
        let waiting = {
            let d = d.clone();
            tokio::spawn(async move { d.claude_mail(call("stop", true, false)).await.unwrap() })
        };
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(for_hooks(&d).unwrap().contains("wakes it"));
        // The next turn began, and no hook waits.
        tool(&d).await;
        assert!(soon(waiting).await.done);
        assert_eq!(for_hooks(&d), None);
    }

    #[tokio::test]
    async fn an_idle_sessions_hook_waits_for_mail_until_its_next_hook() {
        let (d, to) = boxed_session();
        let wait = |hook: &'static str, again| {
            let d = d.clone();
            tokio::spawn(async move { d.claude_mail(call(hook, true, again)).await.unwrap() })
        };
        let first = wait("one", false);
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!first.is_finished());
        // The next turn began: the one waiting is done, and stays so when it asks again.
        tool(&d).await;
        let r = soon(first).await;
        assert!(r.done && r.text.is_none());
        let second = wait("two", false);
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(soon(wait("one", true)).await.done);
        message(&d, &to, "over to you");
        d.arrived.notify_waiters();
        let r = soon(second).await;
        assert!(r.text.unwrap().contains("over to you"));
        // Handed over and confirmed: read, and not handed over again.
        d.handle(1, crate::proto::Request::Delivered { key: r.key, ids: r.ids }).await.unwrap();
        assert!(tool(&d).await.text.is_none());
        // After a restart the daemon knows no hook yet: the one waiting goes on.
        d.inner.lock().unwrap().live.get_mut(KEY).unwrap().claude_hook = None;
        let third = wait("three", true);
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!third.is_finished());
        // Nothing to wait for in a session nothing is held for.
        *d.fake_boxed.lock().unwrap() = Some(false);
        assert!(soon(wait("four", false)).await.done);
    }

    #[tokio::test]
    async fn a_hook_for_a_session_the_daemon_doesnt_know_hears_so_at_once() {
        let (d, _) = boxed_session();
        let unknown = ClaudeMail { session_id: "z".into(), pid: Some(1), hook: "h".into(), wait: true, again: false };
        let r = tokio::time::timeout(Duration::from_secs(1), d.claude_mail(unknown)).await.unwrap().unwrap();
        assert!(!r.known && r.text.is_none());
    }

    #[tokio::test]
    async fn mail_past_claude_codes_room_waits_for_the_next_hook() {
        let (d, to) = boxed_session();
        let words = "word ".repeat(1_000);
        for i in 0..3 {
            message(&d, &to, &format!("{i}: {words}"));
        }
        let r = tool(&d).await;
        let text = r.text.unwrap();
        assert!(text.chars().count() <= 10_000, "{}", text.chars().count());
        assert_eq!(r.ids.len(), 1, "one fits");
        d.handle(1, crate::proto::Request::Delivered { key: r.key, ids: r.ids }).await.unwrap();
        let r = tool(&d).await;
        assert!(r.text.unwrap().contains("1: word"));
        d.handle(1, crate::proto::Request::Delivered { key: r.key, ids: r.ids }).await.unwrap();
        let r = tool(&d).await;
        d.handle(1, crate::proto::Request::Delivered { key: r.key, ids: r.ids }).await.unwrap();
        // One too long on its own goes in a file, all of it.
        let long = message(&d, &to, &"x".repeat(60_000));
        let r = tool(&d).await;
        let text = r.text.unwrap();
        assert!(text.chars().count() <= 10_000);
        assert!(r.ids.contains(&long.id));
        let path = text.split(" is in ").nth(1).and_then(|s| s.split(": read all").next()).unwrap();
        assert!(std::fs::read_to_string(path).unwrap().contains(&"x".repeat(60_000)));
    }
}
