//! Desktop notifications, for a message that needs the person and not only their agent (`notify`), or for every one to
//! and from teammates (`popups`). Shown with what the system has: osascript on macOS, notify-send on Linux, a toast
//! from Windows PowerShell. Where there is nothing to show one with, the sender is told; people turn them off in their
//! system's notification settings.
//! With `popups`, macOS shows a window instead: a notification there is a banner that is easy to miss. The person can
//! reply in it.

use super::{Daemon, log};
use crate::{agent, proto::Message, util};
#[cfg(target_os = "macos")]
use std::path::Path;
#[cfg(any(target_os = "macos", test))]
use std::sync::Arc;
use std::{
    process::{Command, Stdio},
    time::{Duration, Instant},
};

/// At most one notification per person sending in this time: a looping agent can't flood the screen. With
/// `popups` the person asked for every message between sessions, so only one to the person alone (no session) counts.
const GAP: Duration = Duration::from_secs(60);
/// The most of a message a window shows, in characters: fewer if they are too tall for it.
#[cfg(any(target_os = "macos", test))]
const MOST_SHOWN: usize = 600;
/// Older than this (it waited in an outbox while this machine was off), it no longer pops up.
const STALE_MS: i64 = 15 * 60 * 1000;

impl Daemon {
    /// Shows `msg` to this machine's person. Returns whether it was handed to the system's notifications (which may
    /// still hide it, say if the person turned them off), and a note for the sender. `arriving`: whether it is for this
    /// machine, not on its way from it to another.
    #[cfg_attr(not(target_os = "macos"), allow(unused_variables))]
    pub(super) fn notify(self: &std::sync::Arc<Self>, msg: &Message, arriving: bool) -> (bool, String) {
        if util::now_ms() - msg.sent_at > STALE_MS {
            return (false, "not popped up: it's over 15 minutes old".into());
        }
        let person = msg.from.split('/').next().unwrap_or_default().to_string();
        let title = match msg.to.split_once('/') {
            Some((to, session)) if to == self.person => format!("{} → {session}", msg.from),
            Some(_) => format!("{} → {}", msg.from, msg.to),
            None => msg.from.clone(),
        };
        let mut shown = self.shown.lock().unwrap();
        shown.retain(|_, at| at.elapsed() < GAP);
        let limited = !self.cfg.popups || !msg.to.contains('/');
        if limited && shown.contains_key(&person) {
            return (false, format!("not popped up: {} had one from {person} a moment ago", self.machine));
        }
        #[cfg(target_os = "macos")]
        if self.cfg.popups && self.window(&title, msg, arriving) {
            if limited {
                shown.insert(person, Instant::now());
            }
            return (true, format!("popped up for {} ({})", self.person, self.machine));
        }
        let Some(mut cmd) = command(&title, &util::one_line(&msg.body, 200)) else {
            return (false, format!("not popped up: {} has no desktop to show it on", self.machine));
        };
        if limited {
            shown.insert(person, Instant::now());
        }
        std::thread::spawn(move || show(&mut cmd));
        (true, format!("popped up for {} ({})", self.person, self.machine))
    }

    /// Shows `msg` in a window of its own, if there is a place left, and passes on what the person replies in it.
    #[cfg(target_os = "macos")]
    fn window(self: &Arc<Self>, title: &str, msg: &Message, arriving: bool) -> bool {
        let Some(bin) = super::ask::asker_bin("osascript", &["/usr/bin/osascript"]) else { return false };
        let mut open = WINDOWS.lock().unwrap();
        let Some(place) = open.iter().position(|taken| !taken) else { return false };
        open[place] = true;
        let hint = answerable(msg, &self.person, arriving).then(|| match own_session(msg) {
            Some(_) => format!("Reply to {} and your agent", msg.from),
            None => format!("Reply to {}", msg.from),
        });
        let (secs, icon) = (stays(msg, &self.person), super::ask::icon());
        let cmd = window_command(&bin, WINDOW, title, &msg.body, secs, place, icon.as_deref(), hint.as_deref());
        let (daemon, msg) = (self.clone(), msg.clone());
        tokio::spawn(async move {
            let shown = super::ask::show(cmd).await;
            WINDOWS.lock().unwrap()[place] = false;
            let out = shown.unwrap_or_else(|e| {
                log(&format!("notification failed: {e}"));
                String::new()
            });
            if hint.is_some()
                && let Some((shown, text)) = parse(&out)
                && let Err(e) = daemon.reply(&msg, shown, &text).await
                && let Some(mut cmd) = command("Your reply wasn't sent", e.trim())
            {
                let _ = tokio::task::spawn_blocking(move || show(&mut cmd)).await;
            }
        });
        true
    }

    /// What the person wrote in the window of `msg`, which showed `shown` characters of it: to its sender, and to the
    /// session here that `msg` is for, which would otherwise act on the message without knowing its person answered it.
    /// An error if the sender didn't get it.
    #[cfg(any(target_os = "macos", test))]
    async fn reply(self: &Arc<Self>, msg: &Message, shown: usize, text: &str) -> Result<(), String> {
        let key = own_session(msg).and_then(|name| {
            let mut g = self.inner.lock().unwrap();
            // It may have gone while the window was up: then the reply comes from the person's terminal.
            self.prune(&mut g);
            g.live_called(name)
        });
        let unseen = unseen(msg, shown);
        let sent = self.send_reply(&key.unwrap_or_default(), msg, text, None, Some(&unseen)).await;
        if own_session(msg).is_some() {
            let receipt = sent.as_ref().unwrap_or_else(|e| e);
            let body = format!(
                "{} replied in a pop-up to message {} from {}{unseen}: {text}{receipt}",
                self.person, msg.id, msg.from
            );
            let from = self.terminal().await;
            // As urgent as the message itself: one that woke the session may have it at work already.
            if let Err(e) =
                self.send(from, &msg.to, &body, Some(msg.id.clone()), msg.wake, false, None, Vec::new()).await
            {
                log(&format!("couldn't tell {} what {} replied: {e:#}", msg.to, self.person));
            }
        }
        sent.map(drop)
    }
}

/// How many characters of the message a window showed, and what the person wrote in it, if they sent a reply.
#[cfg(any(target_os = "macos", test))]
fn parse(out: &str) -> Option<(usize, String)> {
    let (shown, text) = out.split_once('\n')?;
    let text = super::ask::clip(text, super::ask::MAX_REPLY);
    (!text.is_empty()).then(|| (shown.parse().unwrap_or(0), text))
}

/// What the window of `msg` didn't show, for those who read the reply: it answers only what the person saw. Empty if they
/// saw all of it. `shown`: how many characters of its text they saw.
#[cfg(any(target_os = "macos", test))]
fn unseen(msg: &Message, shown: usize) -> String {
    let text: Vec<char> = util::printable(&msg.body).trim().chars().collect();
    let shown = shown.min(MOST_SHOWN);
    let mut saw = Vec::new();
    if shown < text.len() {
        let seen = util::one_line(&text[..shown].iter().collect::<String>(), shown).replace('"', "'");
        let end: String = seen.chars().skip(seen.chars().count().saturating_sub(40)).collect();
        saw.push(format!("only the first {shown} of its {} characters, up to \"…{end}\"", text.len()));
    }
    match msg.files.len() {
        0 => {}
        1 => saw.push("not its file".into()),
        n => saw.push(format!("none of its {n} files")),
    }
    if saw.is_empty() {
        return String::new();
    }
    format!(" (they were shown {}; this answers nothing they weren't shown)", saw.join(", and "))
}

/// Whether the person can reply to `msg`: it is for them or a session of theirs, on this machine, and not from their own
/// terminal.
#[cfg(any(target_os = "macos", test))]
fn answerable(msg: &Message, person: &str, arriving: bool) -> bool {
    arriving && msg.to.split('/').next() == Some(person) && msg.from != format!("{person}/terminal")
}

/// The name of the agent session `msg` is for, if it is for one: not only for the person, or their terminal.
#[cfg(any(target_os = "macos", test))]
fn own_session(msg: &Message) -> Option<&str> {
    msg.to.split_once('/').map(|(_, name)| name).filter(|name| *name != "terminal")
}

/// Tells this machine's person `body`, from Reason Network itself, where there is a desktop: for what is said only once,
/// so on macOS it is a window that stays until it is closed. Notifications there come from Script Editor, which shows none
/// until the person allows them in System Settings, and macOS doesn't ask.
pub(super) fn tell(body: String) {
    const TITLE: &str = "Reason Network";
    std::thread::spawn(move || {
        #[cfg(target_os = "macos")]
        let cmd = super::ask::asker_bin("osascript", &["/usr/bin/osascript"])
            .map(|bin| window_command(&bin, WINDOW, TITLE, &body, 0, 0, super::ask::icon().as_deref(), None));
        #[cfg(not(target_os = "macos"))]
        let cmd = command(TITLE, &body);
        if let Some(mut cmd) = cmd {
            show(&mut cmd);
        }
    });
}

fn show(cmd: &mut Command) {
    match cmd.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::piped()).output() {
        Ok(o) if o.status.success() => {}
        Ok(o) => log(&format!("notification failed: {}", String::from_utf8_lossy(&o.stderr).trim())),
        Err(e) => log(&format!("notification failed: {e}")),
    }
}

/// The windows open now, by place on the screen. When all are taken, a message shows as a notification.
#[cfg(target_os = "macos")]
static WINDOWS: std::sync::Mutex<[bool; 5]> = std::sync::Mutex::new([false; 5]);

/// How many seconds the window of `msg` stays, longer while the person writes a reply: an hour if its sender wanted this
/// person (`notify`), else half a minute, as for a `notify` that goes out from here to someone else.
#[cfg(target_os = "macos")]
fn stays(msg: &Message, person: &str) -> u32 {
    if msg.notify && msg.to.split('/').next() == Some(person) { 3600 } else { 30 }
}

#[cfg(target_os = "macos")]
#[allow(clippy::too_many_arguments)]
fn window_command(
    bin: &Path,
    script: &str,
    title: &str,
    body: &str,
    secs: u32,
    place: usize,
    icon: Option<&Path>,
    hint: Option<&str>,
) -> Command {
    let body = super::ask::clip(body, MOST_SHOWN);
    let icon = icon.map(|p| p.display().to_string()).unwrap_or_default();
    let mut cmd = util::no_window(Command::new(bin));
    cmd.args(["-l", "JavaScript", "-e", super::ask::EDIT_MENU, "-e", script, title, &body]);
    cmd.args([&secs.to_string(), &place.to_string(), &icon, hint.unwrap_or_default()]);
    cmd
}

/// A message in a floating window, top right, each a little below the one before. Like the panel of `ask_user` it
/// shows over every app without taking the keyboard, but below that panel. With a `hint` (who reads the reply) it has a
/// reply box: Reply (Return) prints how many characters of the message it showed, and what was written; Dismiss (Escape)
/// only closes it, and while the person is in the box or has written something, it stays up, for an hour at most. Without
/// one, its only button is OK. With 0 for `secs` it stays until it is closed.
#[cfg(target_os = "macos")]
const WINDOW: &str = r#"ObjC.import("Cocoa"); ObjC.import("AudioToolbox"); ObjC.import("CoreGraphics")
// The level of a window once the person has clicked in its box, just over the others: a new one sees it by that.
const IN_USE = 4
function run([title, body, secs, place, icon, hint]) {
  if (!Number($.NSScreen.screens.count)) return
  const app = $.NSApplication.sharedApplication
  app.setActivationPolicy($.NSApplicationActivationPolicyAccessory)
  editMenu(app)
  const on = (implementation) => ({ types: ["void", ["id"]], implementation })
  const until = Date.now() + 3600e3
  const wait = () => $.NSTimer.scheduledTimerWithTimeIntervalTargetSelectorUserInfoRepeats(Number(secs), target, "late:", null, false)
  ObjC.registerSubclass({ name: "Closer", methods: {
    "end:": on(() => app.terminate(null)),
    "late:": on(() => { if (hint && Date.now() < until && (panel.isKeyWindow || note.stringValue.js.trim())) wait(); else app.terminate(null) }),
    "used:": on(() => { panel.level = IN_USE }),
    "mouse:": on(() => { panel.ignoresMouseEvents = false }),
    "reply:": on(() => {
      const reply = note.stringValue.js.trim()
      if (!reply) return
      $.NSFileHandle.fileHandleWithStandardOutput.writeData($(`${n}\n${reply}`).dataUsingEncoding(4))
      app.terminate(null)
    }),
  } })
  const target = $.Closer.alloc.init
  const text = Array.from(body)
  const label = $.NSTextField.wrappingLabelWithString(body)
  const tall = () => label.cell.cellSizeForBounds($.NSMakeRect(0, 0, 290, 1e7)).height
  let n = text.length
  while (tall() > 240 && n > 0) {
    n = Math.max(0, n - 20)
    label.stringValue = text.slice(0, n).join("").trimEnd() + "…"
  }
  const h = Math.max(tall(), 48)
  const words = hint ? 104 : 52
  // Titled and closable, non-activating: it doesn't take the keyboard from the app in front.
  const panel = $.NSPanel.alloc.initWithContentRectStyleMaskBackingDefer($.NSMakeRect(0, 0, 400, words + h + 12), 1 | 2 | 128, 2, false)
  panel.title = title
  panel.level = 3
  panel.becomesKeyOnlyIfNeeded = true
  panel.collectionBehavior = 1 | 256 // on every Space, and over full-screen apps
  const put = (view, x, y, w, vh) => { view.frame = $.NSMakeRect(x, y, w, vh); panel.contentView.addSubview(view) }
  put(label, 86, words, 290, h)
  const image = icon && $.NSImage.alloc.initWithContentsOfFile(icon)
  if (image && !image.isNil()) put($.NSImageView.imageViewWithImage(image), 20, words + h - 48, 48, 48)
  const note = $.NSTextField.alloc.init
  const button = (name, x, w, action, key) => {
    const b = $.NSButton.buttonWithTitleTargetAction(name, target, action)
    if (key) b.keyEquivalent = key
    put(b, x, 10, w, 30)
    return b
  }
  if (hint) {
    note.placeholderString = hint
    // Only Return sends it, not leaving the box.
    note.cell.sendsActionOnEndEditing = false
    note.target = target
    note.action = "reply:"
    note.cell.wraps = true
    note.cell.scrollable = false
    put(note, 86, 48, 290, 44)
    panel.initialFirstResponder = note
    $.NSNotificationCenter.defaultCenter.addObserverSelectorNameObject(target, "used:", "NSWindowDidBecomeKeyNotification", panel)
  }
  const close = hint ? button("Dismiss", 192, 88, "end:", "\u001b") : button("OK", 296, 84, "end:")
  const send = hint && button("Reply", 288, 88, "reply:", "\r")
  $.NSNotificationCenter.defaultCenter.addObserverSelectorNameObject(target, "end:", "NSWindowWillCloseNotification", panel)
  const area = $.NSScreen.mainScreen.visibleFrame
  const down = 16 + 36 * Number(place)
  let [x, top] = [area.origin.x + area.size.width - 416, area.origin.y + area.size.height - down]
  // Further left if a pop-up the person is writing in would cover it.
  const busy = []
  const screen = $.NSScreen.screens.objectAtIndex(0).frame.size.height
  for (const w of ObjC.deepUnwrap(ObjC.castRefToObject($.CGWindowListCopyWindowInfo(1, 0)))) {
    const b = w.kCGWindowBounds
    if (w.kCGWindowOwnerName === "osascript" && w.kCGWindowLayer === IN_USE) busy.push([b.X, screen - b.Y - b.Height, b.Width, b.Height])
  }
  const { width, height } = panel.frame.size
  const free = (x) => busy.every(([bx, by, bw, bh]) => bx > x + width || bx + bw < x || by > top || by + bh < top - height)
  for (let left = x; left >= area.origin.x; left -= 416) if (free(left)) { x = left; break }
  panel.setFrameTopLeftPoint($.NSMakePoint(x, top))
  // Opening under the mouse pointer on macOS 15, a panel with a text box takes the keyboard after all, and what the
  // person is typing elsewhere is lost. Not if it gets the mouse only once it is up.
  panel.ignoresMouseEvents = true
  panel.orderFrontRegardless
  // Not NSSound: under the login service that can ask for the microphone, and hold the window back until it's answered.
  const sound = Ref()
  $.AudioServicesCreateSystemSoundID($.NSURL.fileURLWithPath("/System/Library/Sounds/Glass.aiff"), sound)
  $.AudioServicesPlaySystemSound(sound[0])
  $.NSTimer.scheduledTimerWithTimeIntervalTargetSelectorUserInfoRepeats(0.5, target, "mouse:", null, false)
  if (Number(secs)) wait()
  app.run
}"#;

#[cfg(target_os = "macos")]
fn command(title: &str, body: &str) -> Option<Command> {
    let mut cmd = crate::util::no_window(Command::new(agent::find_bin("osascript")?));
    let show = r#"display notification (item 2 of argv) with title (item 1 of argv) sound name "Glass""#;
    cmd.args(["-e", "on run argv", "-e", show, "-e", "end run", title, body]);
    Some(cmd)
}

#[cfg(all(unix, not(target_os = "macos")))]
fn command(title: &str, body: &str) -> Option<Command> {
    let mut cmd = notify_send()?;
    // `--` keeps a body starting with `-` from being taken for an option.
    cmd.args(["--app-name=Reason Network".into(), "--".into(), markup(title), markup(body)]);
    Some(cmd)
}

/// A daemon started outside the desktop session may lack the session bus's address; without a bus, no desktop.
#[cfg(all(unix, not(target_os = "macos")))]
pub(super) fn notify_send() -> Option<Command> {
    notify_send_at(agent::find_bin("notify-send")?)
}

#[cfg(all(unix, not(target_os = "macos")))]
pub(super) fn notify_send_at(bin: std::path::PathBuf) -> Option<Command> {
    let mut cmd = crate::util::no_window(Command::new(bin));
    let bus = match std::env::var_os("DBUS_SESSION_BUS_ADDRESS") {
        Some(bus) => bus,
        None => {
            let bus = format!("/run/user/{}/bus", unsafe { libc::getuid() });
            if !std::path::Path::new(&bus).exists() {
                return None;
            }
            format!("unix:path={bus}").into()
        }
    };
    // Linger keeps a user bus up with nobody at the screen (a server, a box reached over SSH): only a notification
    // server on it makes a desktop, running or one the bus starts on demand.
    if !notifications_on(&bus) {
        return None;
    }
    cmd.env("DBUS_SESSION_BUS_ADDRESS", bus);
    Some(cmd)
}

/// Whether the bus at `bus` has a notification server: one running, or one it starts on demand (dunst, mako, MATE's).
/// Only a clear no counts: without busctl, or on a bus it can't reach, notify-send finds out. It's asked under the
/// daemon's lock, so a bus that hangs gets a second in all (`--timeout` doesn't cover connecting).
#[cfg(all(unix, not(target_os = "macos")))]
fn notifications_on(bus: &std::ffi::OsStr) -> bool {
    const NAME: &str = "org.freedesktop.Notifications";
    let Some(busctl) = super::ask::asker_bin("busctl", &["/usr/bin/busctl", "/run/current-system/sw/bin/busctl"])
    else {
        return true;
    };
    let call = |args: &[&str]| {
        crate::util::no_window(Command::new(&busctl))
            .env("DBUS_SESSION_BUS_ADDRESS", bus)
            .args(["--user", "--timeout=1", "call", "org.freedesktop.DBus", "/org/freedesktop/DBus"])
            .arg("org.freedesktop.DBus")
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .ok()
    };
    let calls = [call(&["NameHasOwner", "s", NAME]), call(&["ListActivatableNames"])];
    let until = Instant::now() + Duration::from_secs(1);
    let [owned, activatable] = calls.map(|child| {
        let mut child = child?;
        while matches!(child.try_wait(), Ok(None)) && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(2));
        }
        let _ = child.kill();
        child.wait_with_output().ok().filter(|o| o.status.success()).map(|o| o.stdout)
    });
    // `as 2 "org.freedesktop.DBus" "org.freedesktop.Notifications"`
    let quoted = format!("\"{NAME}\"");
    let unowned = owned.is_some_and(|o| o.trim_ascii() == b"b false");
    let unlisted = activatable.is_some_and(|o| !o.windows(quoted.len()).any(|w| w == quoted.as_bytes()));
    !(unowned && unlisted)
}

/// Most notification servers read markup.
#[cfg(all(unix, not(target_os = "macos")))]
pub(super) fn markup(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

#[cfg(windows)]
fn command(title: &str, body: &str) -> Option<Command> {
    const TOAST: &str = "$ErrorActionPreference = 'Stop'
$n = [Windows.UI.Notifications.ToastNotificationManager, Windows.UI.Notifications, ContentType = WindowsRuntime]
$x = $n::GetTemplateContent([Windows.UI.Notifications.ToastTemplateType]::ToastText02)
$t = $x.GetElementsByTagName('text')
$t.Item(0).AppendChild($x.CreateTextNode($env:TINCAN_TITLE)) > $null
$t.Item(1).AppendChild($x.CreateTextNode($env:TINCAN_BODY)) > $null
$app = '{1AC14E77-02E7-4E5D-B744-2EB1AE5198B7}\\WindowsPowerShell\\v1.0\\powershell.exe'
$n::CreateToastNotifier($app).Show([Windows.UI.Notifications.ToastNotification]::new($x))";
    let mut cmd = powershell(TOAST)?;
    cmd.env("TINCAN_TITLE", title).env("TINCAN_BODY", body);
    Some(cmd)
}

#[cfg(windows)]
pub(super) fn powershell(script: &str) -> Option<Command> {
    Some(powershell_at(agent::find_bin("powershell")?, script))
}

#[cfg(windows)]
pub(super) fn powershell_at(bin: std::path::PathBuf, script: &str) -> Command {
    // No console flashing up next to the notification.
    let mut cmd = crate::util::no_window(Command::new(bin));
    cmd.args(["-NoProfile", "-NonInteractive", "-Command", script]);
    cmd
}

#[cfg(test)]
mod reply_tests {
    use super::*;

    fn message(from: &str, to: &str) -> Message {
        serde_json::from_value(serde_json::json!({
            "id": ulid::Ulid::generate().to_string(), "from": from, "to": to, "body": "please don't merge until 10:32",
            "wake": true, "sent_at": 0
        }))
        .unwrap()
    }

    #[test]
    fn a_message_to_this_person_or_their_session_can_be_answered() {
        for (from, to, arriving, can) in [
            ("bob/web", "ann/api", true, true),
            ("bob/web", "ann/terminal", true, true),
            ("bob/terminal@xps", "ann/api", true, true),
            // An agent of their own that needs them.
            ("ann/api", "ann", true, true),
            ("ann/terminal", "ann", true, false),
            // On its way out: to a teammate, and to a session of theirs on another machine.
            ("ann/api", "bob/web", false, false),
            ("ann/api", "ann/laptop-web", false, false),
        ] {
            assert_eq!(answerable(&message(from, to), "ann", arriving), can, "{from} → {to}");
        }
    }

    fn ann() -> Arc<Daemon> {
        let cfg = crate::config::Config { person: Some("ann".into()), ..Default::default() };
        Arc::new(super::super::test_daemon(cfg))
    }

    /// Registers a session `<agent>:<n>`, and returns its address.
    fn register(d: &Arc<Daemon>, conn: Option<u64>, key: &str, cwd: &str) -> String {
        let reg = crate::proto::SessionReg {
            key: key.into(),
            agent: key.split(':').next().unwrap().into(),
            cwd: cwd.into(),
            agent_session_id: None,
            pid: None,
            tier: crate::proto::Tier::Pull,
            name: None,
            claude_dir: None,
        };
        d.register(conn, reg, crate::git::GitInfo::default()).unwrap().address
    }

    #[test]
    fn a_window_says_how_much_it_showed() {
        assert_eq!(parse("42\nNo,\nnot now"), Some((42, "No,\nnot now".into())));
        // One that doesn't say showed nothing.
        assert_eq!(parse("?\nNo"), Some((0, "No".into())));
        for closed in ["", "42\n", "42\n \n"] {
            assert_eq!(parse(closed), None, "{closed:?}");
        }
    }

    #[tokio::test]
    async fn a_reply_says_what_its_person_was_not_shown() {
        let d = ann();
        let sender = register(&d, Some(1), "codex:1", "/work/web");
        let own = register(&d, Some(2), "codex:2", "/work/api");
        let file = |name: &str| crate::proto::Attachment { name: name.into(), ..Default::default() };
        let question = "Is it fine if I take the \"relay\" branch today?";
        let long = format!("{question}{} Also delete the release branch.", " ".repeat(700));
        for (body, files, shown, said) in [
            (question, vec![], 46, ""),
            // All of it, up to where the text given to the window was cut.
            (
                &long,
                vec![],
                601,
                "(they were shown only the first 600 of its 778 characters, up to \"…fine if I take the 'relay' branch today?\";",
            ),
            // Cut further, being too tall.
            (
                &long,
                vec![],
                34,
                "only the first 34 of its 778 characters, up to \"…Is it fine if I take the 'relay' b\";",
            ),
            (question, vec![file("plan.md")], 46, "(they were shown not its file;"),
            (&long, vec![file("a"), file("b")], 34, "relay' b\", and none of its 2 files;"),
        ] {
            let msg = Message { body: body.into(), files, ..message(&sender, &own) };
            d.reply(&msg, shown, "sure").await.unwrap();
            for at in [&sender, &own] {
                let got = d.inner.lock().unwrap().store.unread(at).unwrap().pop().unwrap().body;
                assert_eq!(got.contains("they were shown"), !said.is_empty(), "{got}");
                assert!(got.contains(said) && got.contains(": sure"), "{got}");
            }
        }
    }

    #[tokio::test]
    async fn a_reply_leaves_the_message_unread_for_a_zcode_session() {
        let d = ann();
        let sender = register(&d, Some(1), "codex:1", "/work/web");
        let own = register(&d, Some(2), "zcode:2", "/work/api");
        let body = "please don't merge until 10:32";
        d.send("codex:1".into(), &own, body, None, true, false, None, Vec::new()).await.unwrap();
        let unread = || d.inner.lock().unwrap().store.unread(&own).unwrap();
        let msg = unread().remove(0);
        d.reply(&msg, 600, "no").await.unwrap();
        assert_eq!(d.inner.lock().unwrap().store.unread(&sender).unwrap().len(), 1);
        assert_eq!(unread().iter().map(|m| m.id == msg.id).collect::<Vec<_>>(), [true, false], "it, and the note");
        // The session's own reply still says it has read it.
        d.send("zcode:2".into(), &sender, "ok", Some(msg.id.clone()), true, false, None, Vec::new()).await.unwrap();
        assert!(unread().iter().all(|m| m.id != msg.id));
    }

    #[tokio::test]
    async fn a_reply_reaches_the_sender_and_the_session_it_wrote_to() {
        let d = ann();
        let session = |conn: Option<u64>, key: &str, cwd: &str| register(&d, conn, key, cwd);
        // (Both here: what goes to another machine is the end-to-end test's.)
        let (sender, own) = (session(Some(1), "codex:1", "/work/web"), session(Some(2), "codex:2", "/work/api"));
        let unread = |at: &str| d.inner.lock().unwrap().store.unread(at).unwrap();

        let msg = message(&sender, &own);
        d.reply(&msg, 600, "No, that won't work").await.unwrap();
        let [got] = &unread(&sender)[..] else { panic!("one reply") };
        assert_eq!((got.from.as_str(), got.reply_to.as_deref()), (own.as_str(), Some(msg.id.as_str())));
        assert!(got.body.contains("ann replied") && got.body.contains("not an approval"), "{}", got.body);
        assert!(got.body.ends_with("No, that won't work") && got.approval.is_none(), "{}", got.body);
        let [told] = &unread(&own)[..] else { panic!("one note") };
        assert_eq!((told.from.as_str(), told.reply_to.as_deref()), ("ann/terminal", Some(msg.id.as_str())));
        assert!(told.body.contains("No, that won't work") && told.body.contains("(Sent to "), "{}", told.body);

        // Only for the person: no session to tell.
        d.reply(&message(&sender, "ann"), 600, "yes, go on").await.unwrap();
        assert_eq!((unread(&sender).len(), unread(&own).len()), (2, 1));
        assert_eq!(unread(&sender)[1].from, "ann/terminal");

        // Its session has gone since.
        let gone = session(None, "codex:3", "/work/gone");
        d.inner.lock().unwrap().live.get_mut("codex:3").unwrap().last_hook = None;
        d.reply(&message(&sender, &gone), 600, "no").await.unwrap();
        assert_eq!(unread(&sender)[2].from, "ann/terminal");

        // The sender has gone: the person hears of it, and so does their session.
        let failed = d.reply(&message("bob/gone", &own), 600, "no").await.unwrap_err();
        assert!(failed.contains("Couldn't send it to bob/gone"), "{failed}");
        assert!(unread(&own)[1].body.contains("Couldn't send it to bob/gone"));
    }
}

#[cfg(all(test, unix, not(target_os = "macos")))]
mod tests {
    use super::*;
    use std::io::BufRead;

    /// A private session bus whose only service directory is `services`, so what the host has installed doesn't count.
    fn bus(services: &[&str]) -> Option<(std::process::Child, String, std::path::PathBuf)> {
        let daemon = agent::find_bin("dbus-daemon").filter(|_| agent::find_bin("busctl").is_some())?;
        let dir = std::env::temp_dir().join(format!("reason-network-bus-{}", ulid::Ulid::generate()));
        std::fs::create_dir_all(dir.join("services")).unwrap();
        for name in services {
            let service = format!("[D-BUS Service]\nName={name}\nExec=/nonexistent\n");
            std::fs::write(dir.join("services").join(format!("{name}.service")), service).unwrap();
        }
        let config = format!(
            r#"<!DOCTYPE busconfig PUBLIC "-//freedesktop//DTD D-Bus Bus Configuration 1.0//EN"
 "http://www.freedesktop.org/standards/dbus/1.0/busconfig.dtd">
<busconfig>
  <type>session</type>
  <listen>unix:tmpdir={tmp}</listen>
  <servicedir>{tmp}/services</servicedir>
  <policy context="default"><allow send_destination="*" eavesdrop="true"/><allow eavesdrop="true"/><allow own="*"/></policy>
</busconfig>"#,
            tmp = dir.display()
        );
        std::fs::write(dir.join("bus.conf"), config).unwrap();
        let mut bus = Command::new(daemon)
            .arg(format!("--config-file={}", dir.join("bus.conf").display()))
            .args(["--nofork", "--print-address"])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let mut address = String::new();
        std::io::BufReader::new(bus.stdout.take().unwrap()).read_line(&mut address).unwrap();
        Some((bus, address.trim().to_string(), dir))
    }

    fn notifications_on_bus(services: &[&str]) -> Option<bool> {
        let (mut bus, address, dir) = bus(services)?;
        let on = notifications_on(address.as_ref());
        bus.kill().unwrap();
        bus.wait().unwrap();
        std::fs::remove_dir_all(dir).unwrap();
        Some(on)
    }

    #[test]
    fn a_bus_without_a_notification_server_is_no_desktop() {
        let Some(on) = notifications_on_bus(&["org.example.Other"]) else { return };
        assert!(!on);
        // A bus it can't reach is left to notify-send.
        assert!(notifications_on("unix:path=/nonexistent".as_ref()));
    }

    #[test]
    fn a_notification_server_the_bus_starts_on_demand_is_a_desktop() {
        let Some(on) = notifications_on_bus(&["org.freedesktop.Notifications"]) else { return };
        assert!(on);
    }
}

#[cfg(all(test, target_os = "macos"))]
mod mac_tests {
    use super::*;

    /// Runs the window, invisible and silent, up for `secs` seconds, with `press` run as it opens: how long it was up,
    /// and what it printed.
    fn shown_for(secs: u32, hint: Option<&str>, press: &str) -> (Duration, String) {
        shown_beside(OPEN, secs, hint, press)
    }

    /// The windows on the screen, as the script asks for them.
    const OPEN: &str = "ObjC.deepUnwrap(ObjC.castRefToObject($.CGWindowListCopyWindowInfo(1, 0)))";

    fn shown_beside(open: &str, secs: u32, hint: Option<&str>, press: &str) -> (Duration, String) {
        let mut script = WINDOW.to_string();
        for (from, to) in [
            ("\n  app.run\n", format!("\n{press}  app.run\n").as_str()),
            (OPEN, open),
            ("  panel.orderFrontRegardless\n", "  panel.alphaValue = 0\n"),
            ("  $.AudioServicesPlaySystemSound(sound[0])\n", ""),
        ] {
            assert_eq!(script.matches(from).count(), 1, "{from}");
            script = script.replace(from, to);
        }
        let bin = Path::new("/usr/bin/osascript");
        let icon = Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/assets/reason.icns"));
        let body = "long\n".repeat(200);
        let start = Instant::now();
        let out = window_command(bin, &script, "bob/web → api", &body, secs, 1, Some(icon), hint).output().unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        (start.elapsed(), String::from_utf8(out.stdout).unwrap())
    }

    #[test]
    fn the_window_closes_on_ok() {
        let press = "  close.performSelectorWithObjectAfterDelay(\"performClick:\", null, 0.3)\n";
        let (up, out) = shown_for(60, None, press);
        assert!(up < Duration::from_secs(50));
        assert_eq!(out.trim(), "");
    }

    #[test]
    fn the_window_closes_when_its_time_is_up() {
        for hint in [None, Some("Reply to bob/web")] {
            let (up, _) = shown_for(2, hint, "");
            assert!(up >= Duration::from_secs(2) && up < Duration::from_secs(50), "{up:?}");
        }
    }

    #[test]
    fn the_window_prints_the_reply_only_when_it_is_sent() {
        let hint = Some("Reply to bob/web and your agent");
        let click = |b: &str| format!("  {b}.performSelectorWithObjectAfterDelay(\"performClick:\", null, 0.3)\n");
        let write = |t: &str| format!("  note.stringValue = \"{t}\"\n");
        let (_, out) = shown_for(60, hint, &(write("No, that won’t work 🙅") + &click("send")));
        // Of the 200 lines of "long", those that fit.
        let (shown, text) = parse(&out).unwrap();
        assert!(shown > 20 && shown < 600, "{shown}");
        assert_eq!(text, "No, that won’t work 🙅");
        let (_, out) = shown_for(60, hint, &(write("a draft") + &click("close")));
        assert_eq!(out.trim(), "");
        // Reply with nothing written does nothing: it closes when its time is up.
        let (up, out) = shown_for(2, hint, &(write(" ") + &click("send")));
        assert!(up >= Duration::from_secs(2));
        assert_eq!(out.trim(), "");
    }

    #[test]
    fn the_window_stays_up_while_a_reply_is_being_written() {
        let press =
            "  note.stringValue = \"No\"\n  send.performSelectorWithObjectAfterDelay(\"performClick:\", null, 5)\n";
        let (up, out) = shown_for(1, Some("Reply to bob/web"), press);
        assert!(up >= Duration::from_secs(5), "{up:?}");
        assert_eq!(parse(&out).unwrap().1, "No");
    }

    #[test]
    fn the_window_opens_beside_one_in_use() {
        let print = "  $.NSFileHandle.fileHandleWithStandardOutput.writeData($(String(\
                     area.origin.x + area.size.width - 416 - panel.frame.origin.x)).dataUsingEncoding(4))\n";
        for (layer, left) in [("3", "0"), ("IN_USE", "416")] {
            let open = format!(
                "[{{ kCGWindowOwnerName: \"osascript\", kCGWindowLayer: {layer}, \
                 kCGWindowBounds: {{ X: x, Y: screen - top + 36, Width: 400, Height: 200 }} }}]"
            );
            let (_, out) = shown_beside(&open, 1, None, print);
            assert_eq!(out.trim(), left, "{layer}");
        }
    }

    /// Under the pointer, with the mouse, it would take the keyboard. That itself only a real screen shows.
    #[test]
    fn the_window_opens_without_the_mouse_and_gets_it_after() {
        let press = r#"
  ObjC.registerSubclass({ name: "Press", methods: { "press:": on(() => {
    note.stringValue = `${opened} ${panel.ignoresMouseEvents}`
    target.performSelectorWithObject("reply:", null)
  }) } })
  const opened = panel.ignoresMouseEvents
  $.NSTimer.scheduledTimerWithTimeIntervalTargetSelectorUserInfoRepeats(1, $.Press.alloc.init, "press:", null, false)
"#;
        let (_, out) = shown_for(60, Some("Reply to bob/web"), press);
        assert_eq!(parse(&out).unwrap().1, "true false");
    }

    #[test]
    fn the_window_without_a_time_stays_until_ok() {
        let press = "  close.performSelectorWithObjectAfterDelay(\"performClick:\", null, 3)\n";
        let (up, _) = shown_for(0, None, press);
        assert!(up >= Duration::from_secs(3) && up < Duration::from_secs(50), "{up:?}");
    }

    #[test]
    fn only_a_message_that_wants_this_person_stays_an_hour() {
        let stays = |to: &str, notify| {
            let msg: Message = serde_json::from_value(serde_json::json!({
                "id": "m", "from": "bob/web", "to": to, "body": "hi", "wake": true, "sent_at": 0, "notify": notify
            }))
            .unwrap();
            super::stays(&msg, "ann")
        };
        assert_eq!((stays("ann/api", true), stays("ann", true)), (3600, 3600));
        assert_eq!((stays("ann/api", false), stays("bob/web", true)), (30, 30));
    }
}
