//! `ask_user`: an agent asks its own person, with a pop-up on this machine, and gets the answer back as the tool's
//! result: their own words, not a message from anyone. An open question gets a reply box, and Yes and No are only for an
//! approval, so a reply never counts as one. A panel on macOS and Windows, a notification with buttons on Linux.

use super::{
    Daemon, MAX_WAIT, log,
    mail::{By, unregistered},
};
use crate::{
    files,
    proto::{Approval, Attachment, HookCall, Message, SeenImages, SendResult},
    render,
    team::Signed,
    util,
};
use anyhow::{Result, anyhow, bail};
use std::{
    path::{Path, PathBuf},
    process::Command,
    sync::Arc,
    time::Duration,
};
use ulid::Ulid;

/// A pop-up nobody answers closes after this.
const OPEN_SECS: u64 = 3600;
/// The most of a reply that is passed on, in characters.
pub(super) const MAX_REPLY: usize = 4000;

/// What came of a question.
#[derive(Clone)]
pub(super) enum Answer {
    Approved(String),
    Denied(String),
    /// What they wrote to an open question, and the image they picked: an answer, never an approval.
    Replied(String, Option<PathBuf>),
    /// They will answer in the session itself (Linux, whose notifications have no reply box).
    InSession,
    /// Closed, or not answered in time.
    Unanswered,
    /// It couldn't be shown.
    Failed(String),
}

/// A session's question while it is up.
pub(super) struct Asking {
    question: String,
    asked: Asked,
    /// Calls waiting for its answer now.
    waiting: usize,
    /// The answer, and what to add to it for the asking agent (whether a signed answer went to a teammate).
    answer: Option<(Answer, String)>,
    /// Whether a waiting call has returned the answer.
    taken: bool,
}

/// What makes a question the same one, asked again.
#[derive(PartialEq)]
struct Asked {
    question: String,
    about: Option<String>,
    reply: bool,
}

/// Whether an answer sent to the one session that asked went: a send that comes back can still be refused, here (a
/// reply past the loop limit, or an image the asker's engine can't take) or by the asker's machine (that session is
/// gone, or its person takes nothing from this one), with a note that says why.
fn went(sent: SendResult) -> Result<()> {
    match sent.recipients.into_iter().find(|r| r.state == "refused") {
        Some(r) => Err(anyhow!("{}", r.note.trim_end_matches('.'))),
        None => Ok(()),
    }
}

/// A teammate's request, as the pop-up shows it.
struct Shown {
    message: Message,
    text: String,
    /// Its images as they are saved here, with their hashes when it came up. One that is gone or damaged has none.
    images: Vec<(PathBuf, Option<String>)>,
}

impl Shown {
    fn of(message: Message) -> Shown {
        let text = clip(&util::one_line(&message.body, 2000), 500);
        // One let go since it was read has no path any more: it still counts as sent.
        let sent = message.files.iter().filter(|f| f.image).map(|f| Path::new(f.path.as_deref().unwrap_or("")));
        let images = sent.map(|p| (p.to_path_buf(), files::image_hash(p))).collect();
        Shown { message, text, images }
    }

    /// The images the panel is given: those that are still what was checked when they came.
    fn pictures(&self) -> Vec<&Path> {
        self.images.iter().filter(|(_, hash)| hash.is_some()).map(|(p, _)| p.as_path()).collect()
    }

    /// Which images the person saw, for the signed answer: of those given to the panel, the ones it says it drew
    /// (`drawn`, by position), and only if the file is still the same now.
    fn seen(&self, drawn: &[usize]) -> Option<SeenImages> {
        let given: Vec<_> = self.images.iter().filter(|(_, hash)| hash.is_some()).collect();
        let shown =
            given.iter().enumerate().filter(|(i, (path, hash))| drawn.contains(i) && files::image_hash(path) == *hash);
        (!self.images.is_empty())
            .then(|| SeenImages { sent: self.images.len(), shown: shown.filter_map(|(_, (_, h))| h.clone()).collect() })
    }
}

/// What a pop-up shows, and for how long.
#[derive(Clone, Copy, Default)]
pub(super) struct Popup<'a> {
    pub title: &'a str,
    /// A teammate's request, shown before the question.
    pub request: &'a str,
    pub question: &'a str,
    /// Who reads the reply, for an open question. None: a yes or no.
    pub hint: Option<&'a str>,
    /// Whether a yes or no can come with a note (a reply always has its box).
    pub note: bool,
    /// The request's images that can be shown, and how many came with it.
    pub images: &'a [&'a Path],
    pub sent: usize,
    pub secs: u64,
}

/// How much a panel says it showed: characters of the request and of the question, and which images.
#[derive(Debug, Default, PartialEq)]
pub(super) struct Extent {
    request: usize,
    question: usize,
    images: Vec<usize>,
}

impl Daemon {
    /// Asks this machine's person on behalf of the session `key`, and waits for the answer. A session has one
    /// question up at a time: asking it again waits for it, asking another is refused until it is answered. An answer
    /// that comes once no call waits for it reaches the session as a message from its person. `about`, a teammate's
    /// message to this session, is shown with the question, and its sender gets the answer too: signed by this machine
    /// when it is a yes or no, as an ordinary message when it is a `reply` to an open question.
    pub(super) async fn ask(
        self: &Arc<Self>,
        key: String,
        question: String,
        about: Option<String>,
        reply: bool,
    ) -> Result<String> {
        let same = Asked { question: question.clone(), about: about.clone(), reply };
        let (asker, stop, request) = {
            let g = self.inner.lock().unwrap();
            let l = g.live.get(&key).ok_or_else(unregistered)?;
            let asker = self.addr(&l.name);
            let request = match about {
                Some(id) => Some(
                    g.store
                        .message(&id)?
                        .filter(|m| m.to == asker && !m.from.starts_with(&format!("{}/", self.person)))
                        .ok_or_else(|| anyhow!("no message {id} from a teammate to this session"))?,
                ),
                None => None,
            };
            (asker, l.stop_gen, request)
        };
        // A teammate's request comes first, in their words (cut only where it ends in "…"), and the agent's question gets
        // the room left: the request the person sees is the one the signed answer says they saw.
        let request = request.map(Shown::of);
        let question = clip(&question, if request.is_some() { 400 } else { 900 });
        let asked = request.as_ref().map_or(String::new(), |r| format!("{} asked: {}", r.message.from, r.text));
        let shown = if asked.is_empty() { question.clone() } else { format!("{asked}\n\nYour agent asks: {question}") };
        {
            let mut asks = self.asks.lock().unwrap();
            match asks.get_mut(&key) {
                Some(up) if up.asked != same => bail!(
                    "your question \"{}\" is still up for {}: ask it again to keep waiting for its answer",
                    util::one_line(&up.question, 200),
                    self.person
                ),
                Some(up) => up.waiting += 1,
                None => {
                    let pictures = request.as_ref().map(Shown::pictures).unwrap_or_default();
                    // Says who reads it, before it is written.
                    let hint = reply.then(|| match &request {
                        Some(r) => format!("Reply to your agent and {}", r.message.from),
                        None => "Reply to your agent".to_string(),
                    });
                    let popup = Popup {
                        title: &format!("{asker} asks"),
                        request: &asked,
                        question: &question,
                        hint: hint.as_deref(),
                        note: true,
                        images: &pictures,
                        sent: request.as_ref().map_or(0, |r| r.images.len()),
                        secs: OPEN_SECS,
                    };
                    let cmd = dialog(&popup).ok_or_else(|| {
                        anyhow!(
                            "{} has no screen to ask {} on: ask them in your own session",
                            self.machine,
                            self.person
                        )
                    })?;
                    let up = Asking { question: shown, asked: same, waiting: 1, answer: None, taken: false };
                    asks.insert(key.clone(), up);
                    tokio::spawn(self.clone().pop_up(key.clone(), question, request, reply, cmd));
                }
            }
        }
        let waiting = Waiting { daemon: self, key: &key };
        let deadline = tokio::time::Instant::now() + Duration::from_secs(MAX_WAIT);
        loop {
            // The answer, and the client giving up on the call (`StopWaiting`), both wake `arrived`. Giving up is per
            // session: its other waits end too, and their answer comes as a message.
            let woke = self.arrived.notified();
            tokio::pin!(woke);
            woke.as_mut().enable();
            if let Some((answer, receipt)) = waiting.take() {
                return Ok(format!("{}{receipt}", self.said(&answer)?));
            }
            let gave_up = self.inner.lock().unwrap().live.get(&key).is_none_or(|l| l.stop_gen != stop);
            if gave_up || tokio::time::Instant::now() >= deadline {
                return Ok(format!(
                    "{} hasn't answered yet; the pop-up stays up. Ask again to keep waiting: an answer after that \
                     comes to you as a message from them.",
                    self.person
                ));
            }
            let _ = tokio::time::timeout_at(deadline, woke).await;
        }
    }

    /// The answer, as the asking agent reads it.
    fn said(&self, answer: &Answer) -> Result<String> {
        let note = |n: &str| if n.is_empty() { String::new() } else { format!(" Their note: {n}") };
        Ok(match answer {
            Answer::Approved(n) => format!("{} approved.{}", self.person, note(n)),
            Answer::Denied(n) => format!("{} said no.{}", self.person, note(n)),
            Answer::Replied(text, image) => {
                let image = image.as_ref().map_or(String::new(), |p| {
                    format!(" They attached an image: {}", util::one_line(&p.display().to_string(), 1000))
                });
                let text = if text.is_empty() { String::new() } else { format!(" {text}") };
                format!("{} replied (an answer, not an approval):{text}{image}", self.person)
            }
            Answer::InSession => format!(
                "{} will answer in your own session: ask them there. (For a yes or no, `approval` gives them buttons.)",
                self.person
            ),
            Answer::Unanswered => format!("{} didn't answer.", self.person),
            Answer::Failed(e) => {
                bail!("couldn't ask {} with a pop-up ({e}): ask them in your own session", self.person)
            }
        })
    }

    /// Shows the question until it is answered or closes, then hands the answer to the calls waiting for it (and, for
    /// a teammate's request, to its sender).
    async fn pop_up(self: Arc<Self>, key: String, question: String, request: Option<Shown>, reply: bool, cmd: Command) {
        let (answer, shown) = match tokio::time::timeout(Duration::from_secs(OPEN_SECS + 60), show(cmd)).await {
            Ok(Ok(out)) => parse(&out, reply),
            Ok(Err(e)) => (Answer::Failed(e), None),
            Err(_) => (Answer::Unanswered, None),
        };
        if let Answer::Failed(e) = &answer {
            log(&format!("pop-up failed: {e}"));
        }
        // The teammate's answer goes first, so the calls waiting can say whether it went.
        let receipt = match &request {
            Some(r) => match &answer {
                Answer::Replied(text, image) => {
                    self.send_reply(&key, &r.message, text, image.as_deref(), None).await.unwrap_or_else(|e| e)
                }
                _ => self.send_approval(&key, r, shown, &question, &answer).await,
            },
            None => String::new(),
        };
        let waited = {
            let mut asks = self.asks.lock().unwrap();
            let Some(up) = asks.get_mut(&key) else { return };
            let waited = up.waiting > 0;
            if waited {
                up.answer = Some((answer.clone(), receipt.clone()));
            } else {
                asks.remove(&key);
            }
            waited
        };
        if waited {
            self.arrived.notify_waiters();
        } else {
            self.answer_later(&key, &question, &answer, &receipt);
        }
    }

    /// The person's answer to a teammate's request, with what they saw, signed by this machine, to the session that sent
    /// the request: from the asking session, or this person's terminal if that has gone. Says whether it went.
    async fn send_approval(
        self: &Arc<Self>,
        key: &str,
        asked: &Shown,
        shown: Option<Extent>,
        question: &str,
        answer: &Answer,
    ) -> String {
        let (request, text) = (&asked.message, asked.text.as_str());
        let (approved, note) = match answer {
            Answer::Approved(n) => (true, n),
            Answer::Denied(n) => (false, n),
            Answer::InSession => return format!(" ({} hasn't been sent an answer.)", request.from),
            _ => return String::new(),
        };
        let (Some(team), Ok(said)) = (self.team_state(), self.said(answer)) else { return String::new() };
        // As much as the person was shown: a panel says how much of the request (after the "<from> asked: " it starts
        // with) and of the question; a notification shows what it shows.
        // Whether a notification drew an image, it doesn't say: none is signed for.
        let images = asked.seen(shown.as_ref().map_or(&[], |s| &s.images));
        let (seen, question) = match shown {
            Some(s) => {
                let before = format!("{} asked: ", request.from).chars().count();
                (clip(text, s.request.saturating_sub(before)), clip(question, s.question))
            }
            None => (text.to_string(), question.to_string()),
        };
        let approval = Approval { images, ..self.approval(request, approved, question, seen, note) };
        let signed = Box::new(Signed::new(approval, &self.key, team.name(), "approval"));
        let live = self.inner.lock().unwrap().live.contains_key(key);
        let from = if live { key.to_string() } else { self.terminal().await };
        let (to, about, by) = (&request.from, Some(request.id.clone()), By::Person { read: true });
        let sent = self
            .send_inner(from, to, &said, about, true, false, Some(signed), Vec::new(), None, by, &mut false)
            .await
            .and_then(went);
        match sent {
            Ok(()) => format!(" (Sent to {}, signed.)", request.from),
            Err(e) => {
                log(&format!("couldn't send {}'s answer to {}: {e:#}", self.person, request.from));
                format!(" (Couldn't send it to {}: {e:#}.)", request.from)
            }
        }
    }

    /// The person's answer to `request`, as signed for its sender.
    fn approval(&self, request: &Message, approved: bool, question: String, seen: String, note: &str) -> Approval {
        Approval {
            about: request.id.clone(),
            // Its address as its own machine knows it: one from another machine's terminal names that machine here.
            asker: render::without_machine(&request.from).to_string(),
            approver: self.person.clone(),
            approved,
            question,
            request: seen,
            note: clip(note, 500),
            at: util::now_ms(),
            images: None,
        }
    }

    /// What the person wrote to a teammate's request (in a question about it, or in the message's own window), to the
    /// session that sent it: an ordinary message that says it is no approval, and is signed as none. From the message's
    /// own window comes `unseen`, what that didn't show of it: the session `key` may not have read it yet. Says that it
    /// went, or why it didn't.
    pub(super) async fn send_reply(
        self: &Arc<Self>,
        key: &str,
        request: &Message,
        text: &str,
        image: Option<&Path>,
        unseen: Option<&str>,
    ) -> Result<String, String> {
        let (files, mut unsent) = match image.map(picked) {
            Some(Ok(f)) => (vec![f], String::new()),
            Some(Err(e)) => (Vec::new(), format!(" Their image wasn't sent: {e:#}.")),
            None => (Vec::new(), String::new()),
        };
        let live = self.inner.lock().unwrap().live.contains_key(key);
        let from = if live { key.to_string() } else { self.terminal().await };
        let by = By::Person { read: unseen.is_none() };
        let unseen = unseen.unwrap_or_default();
        let said = format!("{} replied in their pop-up{unseen} (an answer, not an approval):", self.person);
        let body = if text.is_empty() { format!("{said} the attached image.") } else { format!("{said} {text}") };
        let send = |body: String, files| {
            let from = from.clone();
            async move {
                let (to, about) = (&request.from, Some(request.id.clone()));
                self.send_inner(from, to, &body, about, true, false, None, files, None, by, &mut false)
                    .await
                    .and_then(went)
            }
        };
        let mut sent = send(body, files.clone()).await;
        // Their engine may take no images: the words still go.
        if let (Err(e), false, false) = (&sent, files.is_empty(), text.is_empty()) {
            unsent = format!(" Their image wasn't sent: {e:#}.");
            sent =
                send(format!("{said} {text}\n\n(They attached an image, which couldn't be sent.)"), Vec::new()).await;
        }
        match sent {
            Ok(()) => Ok(format!(" (Sent to {}.{unsent})", request.from)),
            Err(e) => {
                log(&format!("couldn't send {}'s reply to {}: {e:#}", self.person, request.from));
                Err(format!(" (Couldn't send it to {}: {e:#}.)", request.from))
            }
        }
    }

    /// This person's own session (`<person>/terminal`), registered the way the CLI registers it.
    pub(super) async fn terminal(self: &Arc<Self>) -> String {
        let call = HookCall {
            through_reason: Some(false),
            agent: "cli".into(),
            event: "stop".into(),
            session_id: "terminal".into(),
            cwd: None,
            pid: None,
            mail: false,
            transcript: None,
            doing: None,
            name: Some("terminal".into()),
            dirs: Vec::new(),
            keep: false,
            codex_home: None,
            no_transcript: false,
        };
        if let Err(e) = self.hook(call).await {
            log(&format!("couldn't register {}/terminal: {e:#}", self.person));
        }
        "cli:terminal".into()
    }

    /// An answer no call waited for any more: to the session, as a message from its person. `receipt`: whether it went
    /// to the teammate who asked.
    fn answer_later(self: &Arc<Self>, key: &str, question: &str, answer: &Answer, receipt: &str) {
        if matches!(answer, Answer::Unanswered | Answer::Failed(_)) {
            return;
        }
        let Ok(said) = self.said(answer) else { return };
        let mut g = self.inner.lock().unwrap();
        let Some(to) = g.live.get(key).map(|l| self.addr(&l.name)) else {
            return log(&format!("a session had gone before {} answered its question", self.person));
        };
        let mut msg = Message {
            id: Ulid::generate().to_string(),
            from: format!("{}/terminal", self.person),
            from_agent: None,
            from_repo: None,
            to,
            via: None,
            reply_to: None,
            body: format!("Your question \"{}\" (ask_user): {said}{receipt}", util::one_line(question, 200)),
            wake: true,
            notify: false,
            sent_at: util::now_ms(),
            approval: None,
            files: Vec::new(),
        };
        if let Err(e) = g.store.insert_sent(&mut msg, super::sessions::TERMINAL) {
            return log(&format!("couldn't keep a late answer: {e}"));
        }
        self.deliver(&mut g, key, vec![msg], true);
        drop(g);
        self.arrived.notify_waiters();
    }
}

/// A call waiting for its session's question, counted for as long as it waits: when the last one leaves without the
/// answer, the answer goes to the session as a message instead.
struct Waiting<'a> {
    daemon: &'a Arc<Daemon>,
    key: &'a str,
}

impl Waiting<'_> {
    fn take(&self) -> Option<(Answer, String)> {
        let mut asks = self.daemon.asks.lock().unwrap();
        let up = asks.get_mut(self.key)?;
        up.taken |= up.answer.is_some();
        up.answer.clone()
    }
}

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        let mut asks = self.daemon.asks.lock().unwrap();
        let Some(up) = asks.get_mut(self.key) else { return };
        up.waiting -= 1;
        if up.waiting > 0 || up.answer.is_none() {
            return;
        }
        let up = asks.remove(self.key).expect("just looked up");
        drop(asks);
        if !up.taken
            && let Some((answer, receipt)) = up.answer
        {
            self.daemon.answer_later(self.key, &up.asked.question, &answer, &receipt);
        }
    }
}

/// What notify-send says when it couldn't show the question: the first since libnotify 0.7.10, the second since
/// 0.8.8. It exits 1 then, but only once its expiry (an hour) is out. With no notification server, all say the first.
const NOT_SHOWN: [&str; 2] = ["Actions are not supported", "Failed to show notification"];

/// Runs the pop-up and returns what it printed, or why it couldn't be shown: at once when notify-send says so.
pub(super) async fn show(cmd: Command) -> Result<String, String> {
    use std::process::Stdio;
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
    let mut child = crate::util::no_window(tokio::process::Command::from(cmd))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| e.to_string())?;
    let mut stdout = child.stdout.take().expect("piped");
    let mut stderr = BufReader::new(child.stderr.take().expect("piped")).split(b'\n');
    let out = async {
        let mut out = Vec::new();
        stdout.read_to_end(&mut out).await.map_err(|e| e.to_string())?;
        Ok(out)
    };
    let said = async {
        let mut said = String::new();
        // Read on whatever it is: a line that isn't UTF-8 (PowerShell's errors on Windows needn't be) mustn't stop it.
        while let Ok(Some(line)) = stderr.next_segment().await {
            let line = String::from_utf8_lossy(&line);
            if NOT_SHOWN.iter().any(|s| line.starts_with(s)) {
                return Err(format!("{said}{line}").trim().to_string());
            }
            said += line.trim_end_matches('\r');
            said.push('\n');
        }
        Ok(said)
    };
    let (out, said) = tokio::try_join!(out, said)?;
    if !child.wait().await.map_err(|e| e.to_string())?.success() {
        return Err(said.trim().to_string());
    }
    Ok(String::from_utf8_lossy(&out).into_owned())
}

/// The image the person picked for their reply: from anywhere, as it is their own choice, but only an image.
fn picked(path: &Path) -> Result<Attachment> {
    let file = files::read(&[path.display().to_string()], Path::new(""))?.pop();
    file.filter(|f| f.image).ok_or_else(|| anyhow!("it isn't a PNG or JPEG image"))
}

/// The button on the first line (`approve`, `deny`, `reply` or `session`). A panel goes on with what it showed: how much
/// of the request and of the question (characters), and which images (positions, with commas), a line each; then the
/// path of the image the person picked, and what they wrote. Anything else is no answer, and so is a button the pop-up
/// didn't have: a `reply` box can't approve.
pub(super) fn parse(out: &str, reply: bool) -> (Answer, Option<Extent>) {
    // (Only the end is left off: a line that is empty counts.)
    let mut lines = out.trim_end().splitn(6, '\n').map(str::trim);
    let choice = lines.next().unwrap_or_default().to_lowercase();
    // A panel (macOS, Windows) that doesn't say how much it showed showed none of it.
    let mut count = || lines.next().and_then(|l| l.parse().ok()).unwrap_or(0);
    let (request, question) = (count(), count());
    let images = lines.next().unwrap_or_default().split(',').filter_map(|i| i.parse().ok()).collect();
    let shown = cfg!(any(target_os = "macos", windows)).then_some(Extent { request, question, images });
    let image = lines.next().filter(|p| !p.is_empty()).map(PathBuf::from);
    let text = lines.next().unwrap_or_default().to_string();
    let answer = match choice.as_str() {
        "approve" | "deny" if reply => Answer::Unanswered,
        "reply" | "session" if !reply => Answer::Unanswered,
        "approve" => Answer::Approved(text),
        "deny" => Answer::Denied(text),
        "reply" => match clip(&text, MAX_REPLY) {
            text if text.is_empty() && image.is_none() => Answer::Unanswered,
            text => Answer::Replied(text, image),
        },
        "session" => Answer::InSession,
        _ => Answer::Unanswered,
    };
    (answer, shown)
}

/// An Edit menu for a pop-up's process, run before its script. It is never seen, but it's what makes ⌘V, ⌘C, ⌘X, ⌘A and
/// ⌘Z work in the box.
#[cfg(target_os = "macos")]
pub(super) const EDIT_MENU: &str = r#"function editMenu(app) {
  const edit = $.NSMenu.alloc.init
  for (const [action, key] of [["undo:", "z"], ["redo:", "Z"], ["cut:", "x"], ["copy:", "c"], ["paste:", "v"], ["selectAll:", "a"]])
    edit.addItemWithTitleActionKeyEquivalent("", action, key)
  const menu = $.NSMenu.alloc.init
  menu.addItemWithTitleActionKeyEquivalent("", null, "").submenu = edit
  app.mainMenu = menu
}"#;

/// A floating panel. An open question (`hint` says who reads the reply) has a reply box, an image picker, Not now
/// (Escape) and Send (Return); an approval has No (Escape), Yes, which only a click presses, and a note box if the note
/// is read: a note that says "no", sent with Return, must not approve. It shows on top without taking the keyboard, so
/// nothing typed elsewhere reaches it; it gets keys once clicked, in the box. A teammate's request comes first: what
/// doesn't fit is cut from the question, and only then from the request. Its images show below, and open in the
/// person's own viewer on a click. Prints what `parse` reads; nothing if it closed unanswered.
#[cfg(target_os = "macos")]
const PANEL: &str = r#"ObjC.import("Cocoa")
function run([title, request, question, secs, icon, hint, noted, maxImage, sent, ...paths]) {
  const app = $.NSApplication.sharedApplication
  app.setActivationPolicy($.NSApplicationActivationPolicyAccessory)
  editMenu(app)
  let answer = null, picked = ""
  let closing = false
  // Fades out, unless the person asked their Mac for less motion. The first click counts: one while it fades doesn't.
  const close = () => {
    closing = true
    const fade = $.NSWorkspace.sharedWorkspace.accessibilityDisplayShouldReduceMotion ? 0 : 0.2
    $.NSAnimationContext.currentContext.duration = fade
    panel.animator.alphaValue = 0
    $.NSTimer.scheduledTimerWithTimeIntervalTargetSelectorUserInfoRepeats(fade, target, "end:", null, false)
  }
  const done = (choice) => { if (!closing) { answer = [choice, note.stringValue.js]; close() } }
  const on = (implementation) => ({ types: ["void", ["id"]], implementation })
  ObjC.registerSubclass({ name: "Answer", methods: {
    // Stopping takes effect with the next event, and a timer isn't one: without this it would wait for the mouse to move.
    "end:": on(() => {
      app.stop(null)
      app.postEventAtStart($.NSEvent.otherEventWithTypeLocationModifierFlagsTimestampWindowNumberContextSubtypeData1Data2(15, $.NSMakePoint(0, 0), 0, 0, 0, null, 0, 0, 0), true)
    }),
    "approve:": on(() => done("approve")),
    "deny:": on(() => done("deny")),
    "send:": on(() => { if (picked || note.stringValue.js.trim()) done("reply") }),
    "later:": on(() => { if (!closing) close() }),
    "open:": on((sender) => { $.NSWorkspace.sharedWorkspace.openURL($.NSURL.fileURLWithPath(paths[Number(sender.tag)])) }),
    "mouse:": on(() => { panel.ignoresMouseEvents = false }),
    "pick:": on((sender) => {
      const open = $.NSOpenPanel.openPanel
      open.allowedFileTypes = $(["png", "jpg", "jpeg"])
      if (Number(open.runModal) !== 1) return
      const path = open.URL.path.js
      const size = Number($.NSFileManager.defaultManager.attributesOfItemAtPathError(path, null).objectForKey("NSFileSize").js)
      const fits = size <= Number(maxImage) && !path.includes("\n")
      picked = fits ? path : ""
      const name = Array.from(path.split("/").pop())
      sender.title = fits ? (name.length > 18 ? name.slice(0, 17).join("") + "…" : name.join("")) : "Over 1 MB, pick another"
    }),
  } })
  const target = $.Answer.alloc.init
  const [rs, qs] = [Array.from(request), Array.from(question)]
  let [r, q] = [rs.length, qs.length]
  const cut = (s, n) => s.slice(0, n).join("").trimEnd() + (n < s.length ? "…" : "")
  const text = () => (request ? `${cut(rs, r)}\n\nYour agent asks: ` : "") + cut(qs, q)
  const label = $.NSTextField.wrappingLabelWithString(text())
  // Measured as it is drawn, in a frame 330 wide.
  const tall = () => label.cell.cellSizeForBounds($.NSMakeRect(0, 0, 330, 1e7)).height
  while (tall() > 320 && r + q > 0) {
    if (q > 0) q = Math.max(0, q - 20); else r = Math.max(0, r - 20)
    label.stringValue = text()
  }
  const h = Math.max(tall(), 48)
  const pictures = paths.map((p, i) => [i, $.NSImage.alloc.initWithContentsOfFile(p)])
    .filter(([, image]) => !image.isNil() && image.isValid)
  const rows = Math.ceil(pictures.length / 3)
  const boxed = hint ? 66 : noted ? 24 : 0
  // Said when some of the request's images aren't here to be seen.
  const missing = pictures.length < Number(sent) ? `${pictures.length} of ${sent} images shown` : ""
  const pics = 48 + boxed + 12 + (missing ? 24 : 0)
  const words = pics + rows * 108
  // Titled, non-activating: it doesn't take the keyboard from the app in front.
  const panel = $.NSPanel.alloc.initWithContentRectStyleMaskBackingDefer($.NSMakeRect(0, 0, 440, words + h + 12), 1 | 128, 2, false)
  panel.title = title
  panel.level = 8
  panel.becomesKeyOnlyIfNeeded = true
  panel.collectionBehavior = 1 | 256 // on every Space, and over full-screen apps
  const put = (view, x, y, w, vh) => { view.frame = $.NSMakeRect(x, y, w, vh); panel.contentView.addSubview(view) }
  put(label, 86, words, 330, h)
  const image = icon && $.NSImage.alloc.initWithContentsOfFile(icon)
  if (image && !image.isNil()) put($.NSImageView.imageViewWithImage(image), 20, words + h - 48, 48, 48)
  const across = Math.min(pictures.length, 3)
  const wide = (330 - 8 * (across - 1)) / across
  pictures.forEach(([i, image], n) => {
    const b = $.NSButton.buttonWithImageTargetAction(image, target, "open:")
    b.tag = i
    b.bordered = false
    b.imageScaling = 3 // to fit, keeping its shape
    b.toolTip = "Open larger"
    b.setAccessibilityLabel(`Image ${n + 1} of ${pictures.length}, open larger`)
    put(b, 86 + (n % 3) * (wide + 8), pics + (rows - 1 - Math.floor(n / 3)) * 108, wide, 96)
  })
  if (missing) {
    const said = $.NSTextField.labelWithString(missing)
    said.textColor = $.NSColor.systemRedColor
    put(said, 86, pics - 24, 330, 18)
  }
  const note = $.NSTextField.alloc.init
  note.placeholderString = hint || "Note (optional)"
  // Only Return sends it, not leaving the box.
  note.cell.sendsActionOnEndEditing = false
  if (hint) { note.target = target; note.action = "send:"; note.cell.wraps = true; note.cell.scrollable = false }
  if (boxed) {
    put(note, 86, 48, 330, boxed)
    panel.initialFirstResponder = note
  }
  const button = (name, x, w, action, key) => {
    const b = $.NSButton.buttonWithTitleTargetAction(name, target, action)
    if (key) b.keyEquivalent = key
    put(b, x, 10, w, 30)
  }
  if (hint) {
    button("Add image…", 80, 150, "pick:")
    button("Not now", 232, 92, "later:", "\u001b")
    button("Send", 324, 96, "send:", "\r")
  } else {
    button("No", 220, 96, "deny:", "\u001b")
    button("Yes", 320, 96, "approve:")
  }
  panel.center
  // Opening under the mouse pointer, a panel with a text box takes the keyboard after all, and what the person is typing
  // elsewhere is lost. Not if it gets the mouse only once it is up.
  panel.ignoresMouseEvents = true
  $.NSTimer.scheduledTimerWithTimeIntervalTargetSelectorUserInfoRepeats(0.5, target, "mouse:", null, false)
  panel.orderFrontRegardless
  $.NSTimer.scheduledTimerWithTimeIntervalTargetSelectorUserInfoRepeats(Number(secs), target, "end:", null, false)
  app.run
  return answer ? [answer[0], r, q, pictures.map(([i]) => i).join(","), picked, answer[1]].join("\n") : ""
}"#;

#[cfg(target_os = "macos")]
pub(super) fn dialog(popup: &Popup) -> Option<Command> {
    let Popup { title, request, question, hint, note, images, sent, secs } = *popup;
    let mut cmd = crate::util::no_window(Command::new(asker_bin("osascript", &["/usr/bin/osascript"])?));
    let icon = icon().map(|p| p.display().to_string()).unwrap_or_default();
    cmd.args(["-l", "JavaScript", "-e", EDIT_MENU, "-e", PANEL, title, request, question, &secs.to_string(), &icon]);
    cmd.args([hint.unwrap_or_default(), if note { "1" } else { "" }]);
    cmd.args([files::MAX_IMAGE.to_string(), sent.to_string()]).args(images);
    Some(cmd)
}

/// At most `max` characters of `text` as the person should see it (`util::printable`: what shows is what is there),
/// marked where it is cut.
pub(super) fn clip(text: &str, max: usize) -> String {
    let t = util::printable(text).trim().to_string();
    if t.chars().count() <= max { t } else { format!("{}…", t.chars().take(max).collect::<String>().trim_end()) }
}

/// The program that shows the question, or finds where to: in a release build only the system's own, so an agent can't
/// start this machine's engine with one that answers for its person. (Debug builds take `REASON_NETWORK_<NAME>_BIN`.)
pub(super) fn asker_bin(name: &str, system: &[&str]) -> Option<std::path::PathBuf> {
    if cfg!(debug_assertions) {
        return crate::agent::find_bin(name);
    }
    system.iter().map(std::path::PathBuf::from).find(|p| p.is_file())
}

/// Reason's icon for the panel, kept beside the network's database.
#[cfg(target_os = "macos")]
pub(super) fn icon() -> Option<std::path::PathBuf> {
    const ICON: &[u8] = include_bytes!("../../assets/reason.icns");
    let path = crate::paths::home().join("reason.icns");
    keep(&path, ICON).ok()?;
    Some(path)
}

/// Writes `bytes` at `path` unless that is what it holds: another logo can have the same size.
#[cfg(any(target_os = "macos", test))]
fn keep(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    if std::fs::read(path).ok().as_deref() == Some(bytes) { Ok(()) } else { std::fs::write(path, bytes) }
}

/// What a notification says. It takes one image of the `given` ones: the person is told when it isn't all that were `sent`.
#[cfg(any(all(unix, not(target_os = "macos")), test))]
fn body(request: &str, question: &str, given: usize, sent: usize) -> String {
    let shown = given.min(1);
    let missing = if shown < sent { format!("{shown} of {sent} images shown\n\n") } else { String::new() };
    if request.is_empty() { question.to_string() } else { format!("{missing}{request}\n\nYour agent asks: {question}") }
}

/// A notification with buttons: notify-send prints the one clicked, or nothing if it was closed or expired.
/// (`--wait` and `--action` need libnotify 0.7.10, from 2021; with an older one asking fails, and says so.) It has no
/// reply box: an open question offers to be answered in the session. It can carry one image, which many desktops draw.
#[cfg(all(unix, not(target_os = "macos")))]
pub(super) fn dialog(popup: &Popup) -> Option<Command> {
    let Popup { title, request, question, hint, note: _boxless, images, sent, secs } = *popup;
    use super::notify::{markup, notify_send_at};
    let body = body(request, question, images.len(), sent);
    let mut cmd =
        notify_send_at(asker_bin("notify-send", &["/usr/bin/notify-send", "/run/current-system/sw/bin/notify-send"])?)?;
    cmd.args(["--app-name=Reason Network", "--wait"]);
    match hint {
        Some(_) => cmd.arg("--action=session=Answer in the session"),
        None => cmd.args(["--action=approve=Yes", "--action=deny=No"]),
    };
    if let Some(image) = images.first() {
        cmd.arg(format!("--hint=string:image-path:{}", image.display()));
    }
    cmd.arg(format!("--expire-time={}", secs * 1000)).args(["--".into(), markup(title), markup(&body)]);
    Some(cmd)
}

/// The same panel as on macOS: shown on top without taking the keyboard (once clicked into, Return sends a reply but
/// never approves, and Escape says no or not now; without a box Return says no), the request first, then its images;
/// prints the same.
#[cfg(windows)]
const PANEL: &str = r#"$ErrorActionPreference = 'Stop'
[Console]::OutputEncoding = [Text.Encoding]::UTF8
Add-Type -AssemblyName System.Windows.Forms, System.Drawing
Add-Type -WarningAction SilentlyContinue -ReferencedAssemblies System.Windows.Forms -TypeDefinition 'public class AskPanel : System.Windows.Forms.Form { protected override bool ShowWithoutActivation { get { return true; } } }'
$f = New-Object AskPanel
$f.Text = $env:TINCAN_TITLE; $f.TopMost = $true; $f.StartPosition = 'CenterScreen'; $f.FormBorderStyle = 'FixedDialog'
$f.MinimizeBox = $false; $f.MaximizeBox = $false; $f.AutoSize = $true; $f.AutoSizeMode = 'GrowAndShrink'; $f.Padding = 12
$l = New-Object Windows.Forms.FlowLayoutPanel; $l.FlowDirection = 'TopDown'; $l.AutoSize = $true
$q = New-Object Windows.Forms.Label; $q.UseMnemonic = $false; $q.UseCompatibleTextRendering = $false; $q.AutoSize = $true; $q.MaximumSize = '420,320'
$req = [Globalization.StringInfo]::new([string]$env:TINCAN_REQUEST); $ask = [Globalization.StringInfo]::new([string]$env:TINCAN_QUESTION)
$reqShown = $req.LengthInTextElements; $askShown = $ask.LengthInTextElements
# Cut and shown by text elements, so a mark stays with its letter; counted in characters, as the engine counts.
$cut = { param($s, $k) if ($k -ge $s.LengthInTextElements) { $s.String } elseif ($k -le 0) { [string][char]0x2026 } else { $s.SubstringByTextElements(0, $k).TrimEnd() + [char]0x2026 } }
$chars = { param($s, $k) [string]$t = if ($k -ge $s.LengthInTextElements) { $s.String } elseif ($k -le 0) { '' } else { $s.SubstringByTextElements(0, $k) }; $t.Length - @($t.ToCharArray() | Where-Object { [char]::IsLowSurrogate($_) }).Count }
$text = { if ($req.String) { (& $cut $req $reqShown) + "`n`nYour agent asks: " + (& $cut $ask $askShown) } else { & $cut $ask $askShown } }
$q.Text = & $text
# Measured the way the label lays it out.
$fits = { $m = New-Object Windows.Forms.Label; $m.UseMnemonic = $false; $m.UseCompatibleTextRendering = $false; $m.Font = $q.Font; $m.Text = $q.Text; $m.GetPreferredSize('420,0').Height -le 320 }
while (-not (& $fits) -and ($reqShown + $askShown) -gt 0) {
  if ($askShown -gt 0) { $askShown = [Math]::Max(0, $askShown - 20) } else { $reqShown = [Math]::Max(0, $reqShown - 20) }
  $q.Text = & $text
}
$hint = [string]$env:TINCAN_HINT
$paths = @(([string]$env:TINCAN_IMAGES).Split([char]10) | Where-Object { $_ })
$pics = New-Object Windows.Forms.FlowLayoutPanel; $pics.AutoSize = $true; $pics.MaximumSize = '426,0'
$drawn = @()
for ($i = 0; $i -lt $paths.Count; $i++) {
  # From memory, so the file isn't held open. One that can't be drawn is left out, and not counted as shown.
  try { $drawing = [Drawing.Image]::FromStream((New-Object IO.MemoryStream (,[IO.File]::ReadAllBytes($paths[$i])))) } catch { continue }
  $p = New-Object Windows.Forms.PictureBox; $p.Image = $drawing; $p.SizeMode = 'Zoom'; $p.Cursor = 'Hand'; $p.Tag = $paths[$i]
  $p.Width = if ($paths.Count -gt 1) { 130 } else { 414 }; $p.Height = 110; $p.AccessibleName = 'Open image larger'
  $p.Add_Click({ param($from) try { Start-Process -FilePath $from.Tag } catch { } })
  $pics.Controls.Add($p); $drawn += $i
}
# Said when some of the request's images aren't here to be seen.
$missing = New-Object Windows.Forms.Label; $missing.AutoSize = $true; $missing.ForeColor = 'Firebrick'
if ($drawn.Count -lt [int]$env:TINCAN_SENT) { $missing.Text = "$($drawn.Count) of $env:TINCAN_SENT images shown" }
$note = New-Object Windows.Forms.TextBox; $note.Width = 420
# What it is for, above the box: Windows PowerShell's text box has no placeholder.
$for = New-Object Windows.Forms.Label; $for.UseMnemonic = $false; $for.AutoSize = $true; $for.MaximumSize = '420,0'
$for.Text = if ($hint) { $hint } else { 'Note (optional)' }
$b = New-Object Windows.Forms.FlowLayoutPanel; $b.FlowDirection = 'RightToLeft'; $b.Width = 420; $b.Height = 34
$yes = New-Object Windows.Forms.Button; $no = New-Object Windows.Forms.Button
$script:choice = ''; $script:picked = ''; $script:said = ''
# Fades out, unless animations are off in Windows. The first click counts: one while it fades doesn't.
$fade = New-Object Windows.Forms.Timer; $fade.Interval = 15
$fade.Add_Tick({ if ($f.Opacity -gt 0.1) { $f.Opacity -= 0.1 } else { $fade.Stop(); $f.Close() } })
$script:closing = $false
$close = { if ($script:closing) { return }; $script:closing = $true; $f.Enabled = $false; if ([Windows.Forms.SystemInformation]::IsMenuAnimationEnabled) { $fade.Start() } else { $f.Close() } }
$end = { param($choice) if ($script:closing) { return }; $script:choice = $choice; $script:said = $note.Text; & $close }
if ($hint) {
  $yes.Text = 'Send'; $no.Text = 'Not now'; $f.AcceptButton = $yes
  $add = New-Object Windows.Forms.Button; $add.Text = 'Add image...'; $add.Width = 180; $add.AutoEllipsis = $true; $add.UseMnemonic = $false
  $add.Add_Click({
    $open = New-Object Windows.Forms.OpenFileDialog; $open.Filter = 'Images|*.png;*.jpg;*.jpeg'
    if ($open.ShowDialog($f) -ne 'OK') { return }
    if ((Get-Item -LiteralPath $open.FileName).Length -le [int]$env:TINCAN_MAX_IMAGE) { $script:picked = $open.FileName; $add.Text = [IO.Path]::GetFileName($open.FileName) }
    else { $script:picked = ''; $add.Text = 'Over 1 MB, pick another' }
  })
  $yes.Add_Click({ if ($script:picked -or $note.Text.Trim()) { & $end 'reply' } }); $no.Add_Click({ & $close })
  $b.Controls.AddRange(@($yes, $no, $add))
} else {
  # Yes takes a click: a note that says "no", sent with Return, must not approve.
  $yes.Text = 'Yes'; $no.Text = 'No'
  $yes.Add_Click({ & $end 'approve' }); $no.Add_Click({ & $end 'deny' })
  $b.Controls.AddRange(@($yes, $no))
}
$l.Controls.Add($q); if ($drawn.Count) { $l.Controls.Add($pics) }; if ($missing.Text) { $l.Controls.Add($missing) }
# Without a box the keyboard starts on No: Return must not approve.
$boxed = $hint -or $env:TINCAN_NOTE
if ($boxed) { $l.Controls.AddRange(@($for, $note)) }
$l.Controls.Add($b); $f.Controls.Add($l)
$f.CancelButton = $no; $f.ActiveControl = if ($boxed) { $note } else { $no }
$t = New-Object Windows.Forms.Timer; $t.Interval = [int]$env:TINCAN_SECS * 1000; $t.Add_Tick({ $f.Close() }); $t.Start()
[Windows.Forms.Application]::Run($f)
if ($script:choice) { "$($script:choice)`n$(& $chars $req $reqShown)`n$(& $chars $ask $askShown)`n$($drawn -join ',')`n$($script:picked)`n$($script:said)" }"#;

#[cfg(windows)]
pub(super) fn dialog(popup: &Popup) -> Option<Command> {
    panel(PANEL, popup)
}

#[cfg(windows)]
fn panel(script: &str, popup: &Popup) -> Option<Command> {
    let Popup { title, request, question, hint, note, images, sent, secs } = *popup;
    let powershell = asker_bin("powershell", &[r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe"])?;
    let mut cmd = super::notify::powershell_at(powershell, script);
    cmd.env("TINCAN_TITLE", title).env("TINCAN_REQUEST", request).env("TINCAN_QUESTION", question);
    let images: Vec<String> = images.iter().map(|p| p.display().to_string()).collect();
    cmd.env("TINCAN_SENT", sent.to_string())
        .env("TINCAN_SECS", secs.to_string())
        .env("TINCAN_HINT", hint.unwrap_or_default())
        .env("TINCAN_NOTE", if note { "1" } else { "" });
    cmd.env("TINCAN_IMAGES", images.join("\n")).env("TINCAN_MAX_IMAGE", files::MAX_IMAGE.to_string());
    Some(cmd)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request() -> Message {
        Message {
            id: Ulid::generate().to_string(),
            from: "bob/terminal@laptop".into(),
            from_agent: Some("cli".into()),
            from_repo: None,
            to: "alex/api-claude".into(),
            via: None,
            reply_to: None,
            body: "may I deploy?".into(),
            wake: true,
            notify: false,
            sent_at: 0,
            approval: None,
            files: Vec::new(),
        }
    }

    #[test]
    fn an_answer_to_another_machines_terminal_verifies_there() {
        let cfg = crate::config::Config { person: Some("alex".into()), ..Default::default() };
        let d = super::super::test_daemon(cfg);
        let team = crate::team::TeamState::found("acme", &d.person, &d.machine, &d.key);
        // Bob typed it in his terminal on his laptop: here it is from `bob/terminal@laptop`.
        let request = request();
        let a = d.approval(&request, true, "deploy?".into(), "may I deploy?".into(), "");
        assert_eq!(a.asker, "bob/terminal");
        // Bob's machine checks it against its own address for the terminal.
        let signed = Signed::new(a, &d.key, team.name(), "approval");
        assert!(super::super::mail::approval_holds(&signed, team.name(), &d.key.public(), "alex", "bob/terminal"));
    }

    #[tokio::test]
    async fn a_question_asked_again() {
        let d = Arc::new(super::super::test_daemon(crate::config::Config::default()));
        let reg = crate::proto::SessionReg {
            key: "codex:1".into(),
            agent: "codex".into(),
            cwd: "/work/api".into(),
            agent_session_id: None,
            pid: None,
            tier: crate::proto::Tier::Pull,
            name: None,
            claude_dir: None,
        };
        let to = d.register(None, reg, crate::git::GitInfo::default()).unwrap().address;
        let (mut one, mut two) = (request(), request());
        for m in [&mut one, &mut two] {
            m.to = to.clone();
            m.from = "somebody/web".into();
            d.inner.lock().unwrap().store.insert(m, false).unwrap();
        }
        let long = "x".repeat(1000);
        let up = |question: &str, about: Option<&str>| Asking {
            question: String::new(),
            asked: Asked { question: question.into(), about: about.map(str::to_string), reply: false },
            waiting: 1,
            answer: Some((Answer::Approved(String::new()), String::new())),
            taken: false,
        };
        let ask = |question: &str, about: Option<&str>, reply: bool| {
            let (d, question, about) = (d.clone(), question.to_string(), about.map(str::to_string));
            async move { d.ask("codex:1".into(), question, about, reply).await }
        };
        d.asks.lock().unwrap().insert("codex:1".into(), up("ok?", Some(&one.id)));
        assert!(ask("ok?", Some(&one.id), false).await.unwrap().contains("approved"));
        for (question, about, reply) in [
            ("ok?", Some(&*two.id), false),
            ("ok?", None, false),
            ("ok?", Some(&*one.id), true),
            ("ok now?", Some(&*one.id), false),
        ] {
            assert!(ask(question, about, reply).await.unwrap_err().to_string().contains("still up"), "{question}");
        }
        d.asks.lock().unwrap().insert("codex:1".into(), up(&format!("{long}a"), None));
        assert!(ask(&format!("{long}a"), None, false).await.unwrap().contains("approved"));
        d.asks.lock().unwrap().insert("codex:1".into(), up(&format!("{long}a"), None));
        assert!(ask(&format!("{long}b"), None, false).await.unwrap_err().to_string().contains("still up"));
    }

    #[test]
    fn an_icon_an_earlier_version_saved_is_replaced() {
        let path = std::env::temp_dir().join(format!("reason-network-icon-{}", Ulid::generate()));
        // None yet, another of the same size, one cut short, and this one.
        for saved in [None, Some("old!"), Some("ne"), Some("new!")] {
            if let Some(saved) = saved {
                std::fs::write(&path, saved).unwrap();
            }
            keep(&path, b"new!").unwrap();
            assert_eq!(std::fs::read(&path).unwrap(), b"new!", "{saved:?}");
        }
        std::fs::remove_file(&path).unwrap();
    }

    #[tokio::test]
    async fn a_late_answer_reaches_the_session_but_isnt_counted_as_a_message() {
        let d = Arc::new(super::super::test_daemon(crate::config::Config::default()));
        let reg = crate::proto::SessionReg {
            key: "codex:1".into(),
            agent: "codex".into(),
            cwd: "/work/api".into(),
            agent_session_id: None,
            pid: None,
            tier: crate::proto::Tier::Pull,
            name: None,
            claude_dir: None,
        };
        let address = d.register(None, reg, crate::git::GitInfo::default()).unwrap().address;
        // It says as much as an answer in time: here, that the asker's machine refused it.
        d.answer_later("codex:1", "ship it?", &Answer::Approved(String::new()), " (Couldn't send it to bob/api: no.)");
        let g = d.inner.lock().unwrap();
        let body = g.store.unread(&address).unwrap()[0].body.clone();
        assert!(body.contains("ship it?") && body.ends_with("(Couldn't send it to bob/api: no.)"), "{body}");
        assert_eq!(g.store.counts(util::now_ms()).unwrap(), []);
    }

    #[tokio::test]
    async fn a_persons_answer_isnt_counted_as_the_agents_and_a_refused_one_says_so() {
        let cfg = crate::config::Config { person: Some("alex".into()), ..Default::default() };
        let d = Arc::new(super::super::test_daemon(cfg));
        let team = crate::team::TeamState::found("acme", &d.person, &d.machine, &d.key);
        d.inner.lock().unwrap().team = Some(team);
        let reg = |key: &str, cwd: &str| crate::proto::SessionReg {
            key: key.into(),
            agent: "codex".into(),
            cwd: cwd.into(),
            agent_session_id: None,
            pid: None,
            tier: crate::proto::Tier::Pull,
            name: None,
            claude_dir: None,
        };
        let git = crate::git::GitInfo::default;
        let worker = d.register(Some(1), reg("codex:1", "/work/api"), git()).unwrap().address;
        let asker = d.register(Some(2), reg("codex:2", "/work/web"), git()).unwrap().address;
        // The answer goes from the session that was asked, which has sent the asker as many as it may in ten minutes.
        for n in 0..super::super::mail::LOOP_LIMIT {
            d.send("codex:1".into(), &asker, &format!("{n}"), None, true, false, None, Vec::new()).await.unwrap();
        }
        let asked = Shown::of(Message { from: asker.clone(), to: worker, ..request() });
        let said = d.send_approval("codex:1", &asked, None, "deploy?", &Answer::Approved(String::new())).await;
        assert_eq!(said, format!(" (Sent to {asker}, signed.)"));
        let unread = d.inner.lock().unwrap().store.unread(&asker).unwrap();
        assert!(unread.last().is_some_and(|m| m.approval.is_some() && m.body.starts_with("alex approved.")));
        // A reply typed in the pop-up is counted (it is signed as no approval): refused, and says so in one sentence.
        let said = d.send_reply("codex:1", &asked.message, "not yet", None, None).await;
        let loop_note = super::super::mail::LOOP_NOTE.trim_end_matches('.');
        assert_eq!(said, Err(format!(" (Couldn't send it to {asker}: {loop_note}.)")));
    }

    #[test]
    fn what_shows_is_what_is_there() {
        // A direction override can't turn text around, nor a spacer or tag character hide in it; joiners stay.
        let family = "\u{1F468}\u{200D}\u{1F469}";
        assert_eq!(
            clip(&format!("rename \u{202E}dorp\u{202C} it\u{200B}\u{E0041} {family}"), 100),
            format!("rename dorp it {family}")
        );
        assert_eq!(clip("abcdef", 3), "abc…");
        assert_eq!(clip("abc", 3), "abc");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_pop_up_that_cant_show_fails_at_once() {
        let sh = |script: &str| {
            let mut cmd = Command::new("sh");
            cmd.args(["-c", script]);
            cmd
        };
        // notify-send with no notification server: it says so, then waits out its expiry.
        let started = std::time::Instant::now();
        let failed = show(sh("echo 'Failed to show notification: ServiceUnknown' >&2; sleep 30")).await;
        assert_eq!(failed, Err("Failed to show notification: ServiceUnknown".into()));
        assert!(started.elapsed() < Duration::from_secs(10));
        assert_eq!(show(sh("echo 'Wait timeout expired' >&2; echo approve")).await, Ok("approve\n".into()));
        assert_eq!(show(sh("echo 'no bus' >&2; exit 1")).await, Err("no bus".into()));
    }

    #[test]
    fn a_panel_says_how_much_it_showed() {
        let (answer, shown) = parse("approve\n12\n3\n0,2\n\nsend it\n", false);
        if cfg!(any(target_os = "macos", windows)) {
            assert!(matches!(answer, Answer::Approved(n) if n == "send it"));
            assert_eq!(shown, Some(Extent { request: 12, question: 3, images: vec![0, 2] }));
            // One that doesn't say showed nothing.
            assert_eq!(parse("deny\nabc", false).1, Some(Extent::default()));
        } else {
            assert!(matches!(parse("approve\n", false).0, Answer::Approved(n) if n.is_empty()));
            assert_eq!(shown, None);
        }
    }

    #[test]
    fn a_reply_is_never_an_approval() {
        let d = super::super::test_daemon(crate::config::Config::default());
        for text in ["approve", "yes", "Approved, go ahead", "approve\n1\n1"] {
            let (answer, _) = parse(&format!("reply\n0\n9\n\n\n{text}\n"), true);
            assert!(matches!(&answer, Answer::Replied(t, None) if t == text), "{text:?}");
            let said = d.said(&answer).unwrap();
            assert!(said.contains("replied (an answer, not an approval): ") && !said.contains(" approved."), "{said}");
        }
        assert!(
            matches!(parse("reply\n0\n9\n\n/tmp/a.png\n", true).0, Answer::Replied(t, Some(p)) if t.is_empty() && p.ends_with("a.png"))
        );
        // Nothing written and nothing picked is no answer; nor is a button there isn't.
        assert!(matches!(parse("reply\n0\n9\n\n\n \n", true).0, Answer::Unanswered));
        assert!(matches!(parse("", true).0, Answer::Unanswered));
        assert!(matches!(parse("session\n", true).0, Answer::InSession));
        // A reply box can't approve, whatever it prints, nor an approval's pop-up reply.
        for (choice, reply) in [("approve", true), ("deny", true), ("reply", false), ("session", false)] {
            let (answer, _) = parse(&format!("{choice}\n0\n9\n\n\nyes\n"), reply);
            assert!(matches!(answer, Answer::Unanswered), "{choice}");
        }
    }

    #[test]
    fn the_signed_answer_names_the_images_that_were_seen_and_no_others() {
        let top = std::env::temp_dir().join(format!("reason-network-ask-{}", Ulid::generate()));
        std::fs::create_dir_all(&top).unwrap();
        let dir = top.join("inbox").join("01FOLDER");
        let png = |n: &str, side: u32| Attachment {
            name: n.into(),
            content: files::tests::png(side, side),
            image: true,
            path: None,
        };
        let sent = files::check(vec![png("a.png", 1), png("b.png", 2), png("c.png", 3)]).unwrap();
        let saved = files::located(&dir, &files::save(&dir, &sent).unwrap());
        let hash = |i: usize| files::image_hash(Path::new(saved[i].path.as_ref().unwrap())).unwrap();
        let (a, b, c) = (hash(0), hash(1), hash(2));
        // One is gone before the pop-up: the panel is given the other two, and says it drew both.
        std::fs::remove_file(saved[0].path.as_ref().unwrap()).unwrap();
        let message = Message { files: saved.clone(), ..request() };
        let shown = Shown::of(message);
        assert_eq!(shown.pictures().len(), 2);
        let seen = shown.seen(&[0, 1]).unwrap();
        assert_eq!((seen.sent, &seen.shown), (3, &vec![b.clone(), c]));
        assert!(!seen.shown.contains(&a));
        // One it couldn't draw, and one changed while the pop-up was up, weren't seen.
        assert_eq!(shown.seen(&[0]).unwrap().shown, [b]);
        std::fs::write(saved[1].path.as_ref().unwrap(), "swapped").unwrap();
        assert!(shown.seen(&[0]).unwrap().shown.is_empty());
        // Images let go since the request was read are counted too: none of them was seen.
        let gone = vec![Attachment { image: true, ..Default::default() }];
        let shown = Shown::of(Message { files: gone, ..request() });
        assert!(shown.pictures().is_empty());
        assert_eq!(shown.seen(&[]), Some(SeenImages { sent: 1, shown: vec![] }));
        // A request without images is signed as it was before them.
        assert_eq!(Shown::of(request()).seen(&[]), None);
        std::fs::remove_dir_all(&top).unwrap();
    }

    #[test]
    fn a_notification_says_when_images_are_missing() {
        assert_eq!(body("bob asked: ok?", "Ok?", 1, 1), "bob asked: ok?\n\nYour agent asks: Ok?");
        assert!(body("bob asked: ok?", "Ok?", 3, 3).starts_with("1 of 3 images shown\n\nbob asked"));
        assert!(body("bob asked: ok?", "Ok?", 0, 1).starts_with("0 of 1 images shown\n\nbob asked"));
        assert_eq!(body("", "Ok?", 0, 0), "Ok?");
    }

    /// The panel itself, invisible, with its buttons pressed from inside: what it prints is what `parse` reads.
    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn the_mac_panel_says_when_images_are_missing_and_opens_without_the_mouse() {
        let icon = concat!(env!("CARGO_MANIFEST_DIR"), "/assets/reason.icns");
        let press = r#"
  ObjC.registerSubclass({ name: "Press", methods: { "press:": on(() => {
    const said = ObjC.deepUnwrap(panel.contentView.subviews.valueForKey("className"))
      .map((_, i) => panel.contentView.subviews.objectAtIndex(i))
      .filter((v) => v.isKindOfClass($.NSTextField.class)).map((v) => v.stringValue.js)
    const mouse = opened && !panel.ignoresMouseEvents ? "" : " (the mouse)"
    note.stringValue = (said.find((t) => t.includes("images shown")) || "none") + mouse
    target.performSelectorWithObject("send:", null)
  }) } })
  // It opens without the mouse, and has it by the time the button is pressed.
  const opened = panel.ignoresMouseEvents
  $.NSTimer.scheduledTimerWithTimeIntervalTargetSelectorUserInfoRepeats(1, $.Press.alloc.init, "press:", null, false)
  app.run
"#;
        let run = "\n  app.run\n";
        assert_eq!(PANEL.matches(run).count(), 1);
        let script = PANEL.replace(run, press).replace("  panel.orderFrontRegardless\n", "  panel.alphaValue = 0\n");
        // One image was drawn (the app's icon stands in for it) and one can't be.
        for (sent, want) in [("3", "1 of 3 images shown"), ("1", "none")] {
            let mut cmd = Command::new("/usr/bin/osascript");
            cmd.args([
                "-l",
                "JavaScript",
                "-e",
                EDIT_MENU,
                "-e",
                &script,
                "alex/api asks",
                "bob/web asked: which?",
                "Which?",
                "20",
                icon,
            ]);
            cmd.args(["Reply", "1", "1048576", sent, icon, "/nonexistent.png"]);
            let (answer, shown) = parse(&show(cmd).await.unwrap(), true);
            assert!(matches!(&answer, Answer::Replied(t, None) if t == want), "{sent}");
            assert_eq!(shown.unwrap().images, [0]);
        }
        // A yes or no has a note box only where the note is read.
        let send = "target.performSelectorWithObject(\"send:\", null)";
        assert_eq!(script.matches(send).count(), 1);
        let bare =
            script.replace(send, "if (note.superview.isNil()) target.performSelectorWithObject(\"approve:\", null)");
        for (noted, yes) in [("", true), ("1", false)] {
            let mut cmd = Command::new("/usr/bin/osascript");
            cmd.args(["-l", "JavaScript", "-e", EDIT_MENU, "-e", &bare, "Join request", "", "Let ann in?", "2", icon]);
            cmd.args(["", noted, "1048576", "0"]);
            let (answer, _) = parse(&show(cmd).await.unwrap(), false);
            assert_eq!(matches!(answer, Answer::Approved(_)), yes, "note {noted:?}");
        }
    }

    /// The panel itself, with its buttons pressed from inside: what it prints is what `parse` reads.
    #[cfg(windows)]
    #[tokio::test]
    async fn the_windows_panel_answers_only_what_was_pressed() {
        let dir = std::env::temp_dir().join(format!("reason-network-panel-{}", Ulid::generate()));
        std::fs::create_dir_all(&dir).unwrap();
        let (good, broken) = (dir.join("good.png"), dir.join("broken.png"));
        let png = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==";
        std::fs::write(&good, data_encoding::BASE64.decode(png.as_bytes()).unwrap()).unwrap();
        std::fs::write(&broken, "not an image").unwrap();
        let run = "[Windows.Forms.Application]::Run($f)";
        assert_eq!(PANEL.matches(run).count(), 1);
        let hint = Some("Reply to your agent and bob/web");
        let press_in = async |hint: Option<&str>, note: bool, act: &str| {
            let timer = "$d = New-Object Windows.Forms.Timer; $d.Interval = 1000; $d.Add_Tick({ $d.Stop(); ";
            let script = PANEL.replace(run, &format!("{timer}{act} }}); $d.Start()\n{run}"));
            let popup = Popup {
                title: "alex/api asks",
                request: "bob/web asked: which?",
                question: "Which?",
                hint,
                note,
                images: &[&broken, &good],
                sent: 3,
                secs: OPEN_SECS,
            };
            let cmd = panel(&script, &popup);
            parse(&show(cmd.unwrap()).await.unwrap(), hint.is_some())
        };
        let press = async |hint: Option<&str>, act: &str| press_in(hint, true, act).await;
        // The image that can't be drawn isn't counted as shown.
        let all = Some(Extent { request: 21, question: 6, images: vec![1] });
        let (answer, shown) = press(hint, "$note.Text = 'the blue one'; $yes.PerformClick()").await;
        assert!(matches!(answer, Answer::Replied(t, None) if t == "the blue one"));
        // And the person is told that images are missing.
        let (answer, _) =
            press(hint, "$note.Text = if ($missing.Visible) { $missing.Text }; $yes.PerformClick()").await;
        assert!(matches!(answer, Answer::Replied(t, None) if t == "1 of 3 images shown"));
        assert_eq!(shown, all);
        // The first button pressed counts, not one pressed while it fades.
        let (answer, shown) = press(None, "$note.Text = 'ok'; $yes.PerformClick(); $no.PerformClick()").await;
        assert!(matches!(answer, Answer::Approved(n) if n == "ok"));
        assert_eq!(shown, all);
        assert!(matches!(press(None, "$no.PerformClick()").await.0, Answer::Denied(_)));
        // Not now, whatever was typed; and Return never approves.
        assert!(matches!(press(hint, "$note.Text = 'draft'; $no.PerformClick()").await.0, Answer::Unanswered));
        let no_default = "if ($f.AcceptButton) { & $end 'approve' } else { $f.Close() }";
        assert!(matches!(press(None, no_default).await.0, Answer::Unanswered));
        // Without a note there is no box, and the keyboard starts on No.
        let bare = "if ($note.Parent -or $f.ActiveControl -ne $no) { $f.Close() } else { $yes.PerformClick() }";
        assert!(matches!(press_in(None, false, bare).await.0, Answer::Approved(n) if n.is_empty()));
        assert!(matches!(press_in(None, true, bare).await.0, Answer::Unanswered));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
