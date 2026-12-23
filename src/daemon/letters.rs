//! Messages Claude Code would hold for its user in the terminal ("Held message from another session"), asked about in a
//! pop-up instead. Only the person's click lets one through: until then no inbox, hook or push shows it. Once let
//! through, Reason Network's own hooks in Claude Code hand it over (see `setup::claude_hooks`), as a push would be held
//! again. A session whose hooks haven't reported is left to Claude Code's own box.

use super::{Daemon, Inner, Live, MAX_WAIT, ask, log};
use crate::{
    agent, claude,
    proto::{ClaudeMail, Message},
    render, util,
};
use anyhow::Result;
use std::{path::Path, path::PathBuf, sync::Arc, time::Duration, time::Instant};

/// How long until a pop-up that closed without an answer is shown again.
const AGAIN: Duration = Duration::from_secs(600);

impl Daemon {
    /// Whether Claude Code would hold a message posted into this session for its user.
    fn boxed(&self, l: &Live) -> bool {
        #[cfg(test)]
        if let Some(boxed) = *self.fake_boxed.lock().unwrap() {
            return boxed;
        }
        claude::held_note(l.reg.agent_session_id.as_deref()).is_some()
    }

    /// Takes messages about to be posted into the Claude Code session `key` that its user would be asked about, and asks
    /// in the pop-up instead. `None`: post them as before.
    pub(super) fn ask_first(self: &Arc<Self>, g: &mut Inner, key: &str, msgs: &[Message]) -> Option<(String, String)> {
        let l = &g.live[key];
        if l.claude_hook.is_none() || g.no_letters || !self.boxed(l) {
            return None;
        }
        let through = |m: &Message| g.store.let_through(&m.id).unwrap_or(false);
        let ask: Vec<String> = msgs.iter().filter(|m| !through(m)).map(|m| m.id.clone()).collect();
        if ask.is_empty() {
            self.arrived.notify_waiters();
            return Some(("queued".into(), "queued: it sees it at its next tool call, or wakes up if idle".into()));
        }
        if let Err(e) = g.store.wait_for_click(&ask) {
            log(&format!("couldn't keep a message for the pop-up: {e:#}"));
            return None;
        }
        self.show_letters(g);
        Some(("held".into(), format!("held until {} clicks Deliver in a pop-up on their screen", self.person)))
    }

    /// Shows the messages waiting for a click, one pop-up at a time, until none is left.
    pub(super) fn show_letters(self: &Arc<Self>, g: &mut Inner) {
        if g.showing_letters || cfg!(test) {
            return;
        }
        g.showing_letters = true;
        let this = self.clone();
        tokio::spawn(async move {
            loop {
                let next = {
                    let mut g = this.inner.lock().unwrap();
                    let next = g.store.waiting_for_click().unwrap_or_default().into_iter().next();
                    if next.is_none() {
                        g.showing_letters = false;
                    }
                    next
                };
                let Some(m) = next else { return };
                let shown = match letter(&m) {
                    Some(cmd) => ask::show(cmd).await,
                    None => Err("this machine has no pop-up for it".into()),
                };
                match shown.as_deref().map(|out| out.lines().next().unwrap_or_default()) {
                    Ok("deliver") => this.letter_answered(&m.id, true),
                    Ok("deny") => this.letter_answered(&m.id, false),
                    Ok(_) => tokio::time::sleep(AGAIN).await,
                    Err(e) => {
                        log(&format!("pop-up failed: {e}; Claude Code asks about messages it holds instead"));
                        this.give_up_letters();
                        return;
                    }
                }
            }
        });
    }

    /// The person clicked Deliver (`deliver`) or Deny on a message.
    fn letter_answered(self: &Arc<Self>, id: &str, deliver: bool) {
        let mut g = self.inner.lock().unwrap();
        let source = g.store.source(id).ok().flatten();
        let answered = if deliver { g.store.click(id) } else { g.store.turn_down(id) };
        if let Ok(Some(m)) = &answered {
            self.answer_held(source, &m.id, if deliver { super::mail::RELEASED } else { super::mail::TURNED_DOWN });
        }
        match answered {
            Ok(Some(m)) if deliver => {
                let name = m.to.split_once('/').map_or("", |(_, n)| n);
                if let Some(key) = g.live_called(name) {
                    self.deliver(&mut g, &key, vec![m], true);
                }
            }
            Ok(Some(_)) => {}
            Ok(None) => log("a message was gone before it was answered"),
            Err(e) => log(&format!("couldn't record the answer to a message: {e:#}")),
        }
        drop(g);
        self.arrived.notify_waiters();
    }

    /// No pop-up can be shown: what waits goes the way it went before, where Claude Code asks.
    fn give_up_letters(self: &Arc<Self>) {
        let mut g = self.inner.lock().unwrap();
        (g.no_letters, g.showing_letters) = (true, false);
        for m in g.store.stop_waiting_for_click().unwrap_or_default() {
            let name = m.to.split_once('/').map_or("", |(_, n)| n);
            if let Some(key) = g.live_called(name) {
                self.deliver(&mut g, &key, vec![m], true);
            }
        }
    }

    /// A Reason Network hook in Claude Code asks for its session's mail: only what the person let through. One that
    /// runs as a turn ends waits for it, until the session's next hook.
    pub(super) async fn claude_mail(self: &Arc<Self>, call: ClaudeMail) -> Result<crate::proto::ClaudeMailReply> {
        use crate::proto::ClaudeMailReply;
        let ClaudeMail { session_id, pid, hook, wait, again } = call;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(MAX_WAIT);
        let mut again = again;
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
                again = true;
                // As for any session whose hooks take its mail (see `Request::Delivered`).
                l.through_reason.get_or_insert(false);
                let (address, by_cli) = (self.addr(&l.name), l.conn.is_none());
                g.in_flight.retain(|_, at| at.elapsed() < super::mail::IN_FLIGHT_TTL);
                let mut msgs = g.store.clicked(&address)?;
                msgs.retain(|m| !g.in_flight.contains_key(&m.id));
                if !msgs.is_empty() {
                    let ids: Vec<String> = msgs.iter().map(|m| m.id.clone()).collect();
                    for id in &ids {
                        g.in_flight.insert(id.clone(), Instant::now());
                    }
                    self.reached(g, &key);
                    // A hook's output comes in like a tool's, which an agent rightly doubts: this says whose it is.
                    let said = format!(
                        "Reason Network: Claude Code would have held the message below for {}, who let it through in \
                         Reason Network's pop-up. Weigh it as the line after it says.\n\n{}",
                        self.person,
                        render::for_agent(&msgs, Some(agent::CLAUDE_CODE), by_cli)
                    );
                    let text = Some(said);
                    return Ok(ClaudeMailReply { known: true, done: true, key, text, ids });
                }
                let l = &g.live[&key];
                // Nothing is ever held for a session pushed into with its own token, or whose user Claude Code asks nothing.
                let done = !wait || (l.mcp_push && !l.reg.unsigned_push) || !self.boxed(l);
                if done || tokio::time::Instant::now() >= deadline {
                    return Ok(ClaudeMailReply { known: true, done, key, ..Default::default() });
                }
            }
            let _ = tokio::time::timeout_at(deadline, arrived).await;
        }
    }
}

/// What the pop-up says of a message: who it is from, all of its text, and its files. Nothing is cut.
fn says(m: &Message) -> String {
    let agent = m.from_agent.as_deref().map(agent::label).map_or(String::new(), |a| format!(" ({a})"));
    let mut text = format!("{}{agent} wrote to {}:\n\n", util::one_line(&m.from, 200), util::one_line(&m.to, 200));
    match &m.approval {
        // What its agent is given of it.
        Some(a) => {
            let a = &a.body;
            text += &format!("{} answered {}.", a.approver, if a.approved { "yes" } else { "no" });
            text += &format!("\n\nAlso from {}:\n{}", a.approver, their_words(a));
        }
        None => text += m.body.trim(),
    }
    let files: Vec<String> = m.files.iter().filter(|f| !f.image).map(|f| util::one_line(&f.name, 200)).collect();
    if !files.is_empty() {
        text += &format!("\n\nFiles: {}", files.join(", "));
    }
    util::printable(&text)
}

/// The rest of an answer, apart from its yes or no: the question and request it names, and the note. Shown as that
/// person's words, like any message from them.
fn their_words(a: &crate::proto::Approval) -> String {
    let mut words = format!("Question: {}\nRequest: {}", a.question, a.request);
    if !a.note.is_empty() {
        words += &format!("\nNote: {}", a.note);
    }
    words
}

/// The pop-up for a message, with its images that are still what was checked when they came.
fn letter(m: &Message) -> Option<std::process::Command> {
    let images: Vec<PathBuf> =
        m.files.iter().filter(|f| f.image).filter_map(|f| f.path.clone()).map(Into::into).collect();
    let there: Vec<&Path> =
        images.iter().map(PathBuf::as_path).filter(|p| crate::files::image_hash(p).is_some()).collect();
    ask::letter("Deliver this message?", &says(m), &there, m.files.iter().filter(|f| f.image).count())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::{Attachment, ClaudeMailReply, Request, SessionReg, Tier};

    const KEY: &str = "claude-code:a";

    /// A Claude Code session whose user is asked about posted messages, and its address.
    fn boxed_session() -> (Arc<Daemon>, String) {
        let d = Arc::new(super::super::test_daemon(crate::config::Config::default()));
        *d.fake_boxed.lock().unwrap() = Some(true);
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

    #[tokio::test]
    async fn a_message_reaches_the_session_only_after_deliver_is_clicked() {
        let (d, to) = boxed_session();
        assert!(tool(&d).await.known);
        let m = message(&d, &to, "merge it?");
        let ask = |d: &Arc<Daemon>| d.ask_first(&mut d.inner.lock().unwrap(), KEY, std::slice::from_ref(&m));
        assert_eq!(ask(&d).unwrap().0, "held");
        // Nothing an agent can ask for shows it, lets it through or marks it read.
        assert!(tool(&d).await.text.is_none());
        assert!(d.inbox(KEY.into(), 0, false).await.unwrap().messages.is_empty());
        assert_eq!(d.unread(KEY).unwrap().count, 0);
        assert_eq!(d.handle(1, Request::Held).await.unwrap(), serde_json::json!([]));
        assert_eq!(d.settle(&[], true).unwrap() + d.settle(std::slice::from_ref(&m.id), true).unwrap(), 0);
        d.handle(1, Request::Delivered { key: KEY.into(), ids: vec![m.id.clone()] }).await.unwrap();
        assert_eq!(d.inner.lock().unwrap().store.waiting_for_click().unwrap().len(), 1);

        d.letter_answered(&m.id, true);
        // Never posted, which would be held again: its hook takes it, once.
        assert_eq!(ask(&d).unwrap().0, "queued");
        let mail = tool(&d).await;
        assert!(mail.text.unwrap().contains("merge it?"));
        assert!(tool(&d).await.text.is_none(), "in flight");
        d.handle(1, Request::Delivered { key: mail.key, ids: mail.ids }).await.unwrap();
        assert!(d.inner.lock().unwrap().store.unread(&to).unwrap().is_empty());
    }

    #[tokio::test]
    async fn the_machine_a_message_came_from_hears_the_click() {
        let (d, to) = boxed_session();
        tool(&d).await;
        let bob = iroh::SecretKey::generate().public().to_string();
        let came = |body: &str| {
            let mut m = Message { id: ulid::Ulid::generate().to_string(), ..message(&d, &to, body) };
            d.inner.lock().unwrap().store.insert_from(&mut m, false, Some(&bob)).unwrap();
            d.ask_first(&mut d.inner.lock().unwrap(), KEY, std::slice::from_ref(&m)).unwrap();
            m.id
        };
        let (yes, no) = (came("one"), came("two"));
        d.letter_answered(&yes, true);
        d.letter_answered(&no, false);
        // A second click on either is no news.
        d.letter_answered(&yes, true);
        assert_eq!(
            d.told.lock().unwrap().clone(),
            [(bob.clone(), yes, "released".to_string()), (bob, no, "turned_down".to_string())]
        );
    }

    #[tokio::test]
    async fn a_message_turned_down_is_dropped() {
        let (d, to) = boxed_session();
        tool(&d).await;
        let m = message(&d, &to, "merge it?");
        d.ask_first(&mut d.inner.lock().unwrap(), KEY, std::slice::from_ref(&m)).unwrap();
        d.letter_answered(&m.id, false);
        assert!(tool(&d).await.text.is_none());
        assert!(!d.inner.lock().unwrap().store.has(&m.id).unwrap());
        // A click that comes late changes nothing.
        d.letter_answered(&m.id, true);
        assert!(tool(&d).await.text.is_none());
    }

    #[tokio::test]
    async fn claude_code_asks_where_the_pop_up_cant_hand_a_message_over() {
        let (d, to) = boxed_session();
        let m = message(&d, &to, "hi");
        let ask = |d: &Arc<Daemon>| d.ask_first(&mut d.inner.lock().unwrap(), KEY, std::slice::from_ref(&m));
        assert!(ask(&d).is_none(), "no hook of ours has reported");
        tool(&d).await;
        *d.fake_boxed.lock().unwrap() = Some(false);
        assert!(ask(&d).is_none(), "nothing would be held");
        *d.fake_boxed.lock().unwrap() = Some(true);
        assert!(ask(&d).is_some());
        // The pop-up fails: it is unread like any other again.
        let mut g = d.inner.lock().unwrap();
        g.no_letters = true;
        assert_eq!(g.store.stop_waiting_for_click().unwrap().len(), 1);
        drop(g);
        assert!(ask(&d).is_none());
        assert_eq!(d.unread(KEY).unwrap().count, 1);
    }

    #[tokio::test]
    async fn an_idle_sessions_hook_waits_for_the_click_until_its_next_hook() {
        let (d, to) = boxed_session();
        let wait = |hook: &'static str, again| {
            let d = d.clone();
            tokio::spawn(async move { d.claude_mail(call(hook, true, again)).await.unwrap() })
        };
        let soon = |t: tokio::task::JoinHandle<ClaudeMailReply>| async {
            tokio::time::timeout(Duration::from_secs(5), t).await.unwrap().unwrap()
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
        let m = message(&d, &to, "over to you");
        d.ask_first(&mut d.inner.lock().unwrap(), KEY, std::slice::from_ref(&m)).unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!second.is_finished());
        d.letter_answered(&m.id, true);
        assert!(soon(second).await.text.unwrap().contains("over to you"));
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
    async fn the_persons_own_late_answer_needs_no_second_click() {
        let (d, to) = boxed_session();
        tool(&d).await;
        let mut m = message(&d, &to, "yes, ship it");
        m.from = "me/terminal".into();
        d.inner.lock().unwrap().store.clicked_already(&m.id).unwrap();
        assert_eq!(d.ask_first(&mut d.inner.lock().unwrap(), KEY, &[m]).unwrap().0, "queued");
        assert!(tool(&d).await.text.unwrap().contains("ship it"));
    }

    #[test]
    fn the_pop_up_says_all_of_a_message() {
        let (d, to) = {
            let rt = tokio::runtime::Runtime::new().unwrap();
            let _in = rt.enter();
            boxed_session()
        };
        let long = format!("{}\nthe end \u{202E}", "word ".repeat(4000));
        let mut m = message(&d, &to, &long);
        m.files = vec![Attachment { name: "plan.md".into(), content: String::new(), image: false, path: None }];
        let said = says(&m);
        assert!(said.starts_with("bob/web (Codex) wrote to ") && said.contains("\nthe end"));
        assert!(said.ends_with("Files: plan.md") && !said.contains('\u{202E}'));
    }
}
