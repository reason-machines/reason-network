//! Desktop notifications, for a message that needs the person and not only their agent (`notify`), or for every one to
//! and from teammates (`popups`). Shown with what the system has: osascript on macOS, notify-send on Linux, a toast
//! from Windows PowerShell. Where there is nothing to show one with, the sender is told; people turn them off in their
//! system's notification settings.
//! With `popups`, macOS shows a window instead: a notification there is a banner that is easy to miss.

use super::{Daemon, log};
use crate::{agent, proto::Message, util};
#[cfg(target_os = "macos")]
use std::path::Path;
use std::{
    process::{Command, Stdio},
    time::{Duration, Instant},
};

/// At most one notification per person sending in this time: a looping agent can't flood the screen. With
/// `popups` the person asked for every message between sessions, so only one to the person alone (no session) counts.
const GAP: Duration = Duration::from_secs(60);
/// Older than this (it waited in an outbox while this machine was off), it no longer pops up.
const STALE_MS: i64 = 15 * 60 * 1000;

impl Daemon {
    /// Shows `msg` to this machine's person. Returns whether it was handed to the system's notifications (which may
    /// still hide it, say if the person turned them off), and a note for the sender.
    pub(super) fn notify(&self, msg: &Message) -> (bool, String) {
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
        if self.cfg.popups && window(&title, msg, &self.person) {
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
}

/// Tells this machine's person `body`, from Reason Network itself, where there is a desktop: for what is said only once,
/// so on macOS it is a window that stays until it is closed. Notifications there come from Script Editor, which shows none
/// until the person allows them in System Settings, and macOS doesn't ask.
pub(super) fn tell(body: String) {
    const TITLE: &str = "Reason Network";
    std::thread::spawn(move || {
        #[cfg(target_os = "macos")]
        let cmd = super::ask::asker_bin("osascript", &["/usr/bin/osascript"])
            .map(|bin| window_command(&bin, WINDOW, TITLE, &body, 0, 0, super::ask::icon().as_deref()));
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

/// Shows `msg` in a window of its own, if there is a place left.
#[cfg(target_os = "macos")]
fn window(title: &str, msg: &Message, person: &str) -> bool {
    let Some(bin) = super::ask::asker_bin("osascript", &["/usr/bin/osascript"]) else { return false };
    let mut open = WINDOWS.lock().unwrap();
    let Some(place) = open.iter().position(|taken| !taken) else { return false };
    open[place] = true;
    let (title, body, secs) = (title.to_string(), msg.body.clone(), stays(msg, person));
    std::thread::spawn(move || {
        let icon = super::ask::icon();
        show(&mut window_command(&bin, WINDOW, &title, &body, secs, place, icon.as_deref()));
        WINDOWS.lock().unwrap()[place] = false;
    });
    true
}

/// How many seconds the window of `msg` stays: an hour if its sender wanted this person (`notify`), else half a minute,
/// as for a `notify` that goes out from here to someone else.
#[cfg(target_os = "macos")]
fn stays(msg: &Message, person: &str) -> u32 {
    if msg.notify && msg.to.split('/').next() == Some(person) { 3600 } else { 30 }
}

#[cfg(target_os = "macos")]
fn window_command(
    bin: &Path,
    script: &str,
    title: &str,
    body: &str,
    secs: u32,
    place: usize,
    icon: Option<&Path>,
) -> Command {
    let body = super::ask::clip(body, 600);
    let icon = icon.map(|p| p.display().to_string()).unwrap_or_default();
    let mut cmd = util::no_window(Command::new(bin));
    cmd.args(["-l", "JavaScript", "-e", script, title, &body, &secs.to_string(), &place.to_string(), &icon]);
    cmd
}

/// A message in a floating window, top right, each a little below the one before. Like the panel of `ask_user` it
/// shows over every app without taking the keyboard, but below that panel, and its one button only closes it. With 0 for
/// `secs` it stays until then.
#[cfg(target_os = "macos")]
const WINDOW: &str = r#"ObjC.import("Cocoa"); ObjC.import("AudioToolbox")
function run([title, body, secs, place, icon]) {
  if (!Number($.NSScreen.screens.count)) return
  const app = $.NSApplication.sharedApplication
  app.setActivationPolicy($.NSApplicationActivationPolicyAccessory)
  ObjC.registerSubclass({ name: "Closer", methods: { "end:": { types: ["void", ["id"]], implementation: () => app.terminate(null) } } })
  const target = $.Closer.alloc.init
  const text = Array.from(body)
  const label = $.NSTextField.wrappingLabelWithString(body)
  const tall = () => label.cell.cellSizeForBounds($.NSMakeRect(0, 0, 290, 1e7)).height
  for (let n = text.length; tall() > 240 && n > 0;) {
    n = Math.max(0, n - 20)
    label.stringValue = text.slice(0, n).join("").trimEnd() + "…"
  }
  const h = Math.max(tall(), 48)
  // Titled and closable, non-activating: it doesn't take the keyboard from the app in front.
  const panel = $.NSPanel.alloc.initWithContentRectStyleMaskBackingDefer($.NSMakeRect(0, 0, 400, h + 64), 1 | 2 | 128, 2, false)
  panel.title = title
  panel.level = 3
  panel.becomesKeyOnlyIfNeeded = true
  panel.collectionBehavior = 1 | 256 // on every Space, and over full-screen apps
  const put = (view, x, y, w, vh) => { view.frame = $.NSMakeRect(x, y, w, vh); panel.contentView.addSubview(view) }
  put(label, 86, 52, 290, h)
  const image = icon && $.NSImage.alloc.initWithContentsOfFile(icon)
  if (image && !image.isNil()) put($.NSImageView.imageViewWithImage(image), 20, h + 4, 48, 48)
  const ok = $.NSButton.buttonWithTitleTargetAction("OK", target, "end:")
  put(ok, 296, 10, 84, 30)
  $.NSNotificationCenter.defaultCenter.addObserverSelectorNameObject(target, "end:", "NSWindowWillCloseNotification", panel)
  const area = $.NSScreen.mainScreen.visibleFrame
  const down = 16 + 36 * Number(place)
  panel.setFrameTopLeftPoint($.NSMakePoint(area.origin.x + area.size.width - 416, area.origin.y + area.size.height - down))
  panel.orderFrontRegardless
  // Not NSSound: under the login service that can ask for the microphone, and hold the window back until it's answered.
  const sound = Ref()
  $.AudioServicesCreateSystemSoundID($.NSURL.fileURLWithPath("/System/Library/Sounds/Glass.aiff"), sound)
  $.AudioServicesPlaySystemSound(sound[0])
  if (Number(secs)) $.NSTimer.scheduledTimerWithTimeIntervalTargetSelectorUserInfoRepeats(Number(secs), target, "end:", null, false)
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

    /// Runs the window, invisible and silent, up for `secs` seconds, with `press` run as it opens: how long it was up.
    fn shown_for(secs: u32, press: &str) -> Duration {
        let mut script = WINDOW.to_string();
        for (from, to) in [
            ("\n  app.run\n", format!("\n{press}  app.run\n").as_str()),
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
        let mut child = window_command(bin, &script, "bob/web → api", &body, secs, 1, Some(icon)).spawn().unwrap();
        while start.elapsed() < Duration::from_secs(50) {
            if let Some(ended) = child.try_wait().unwrap() {
                assert!(ended.success(), "{ended}");
                return start.elapsed();
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        child.kill().unwrap();
        child.wait().unwrap();
        panic!("the window didn't close");
    }

    #[test]
    fn the_window_closes_on_ok() {
        let press = "  ok.performSelectorWithObjectAfterDelay(\"performClick:\", null, 0.3)\n";
        shown_for(60, press);
    }

    #[test]
    fn the_window_closes_when_its_time_is_up() {
        assert!(shown_for(2, "") >= Duration::from_secs(2));
    }

    #[test]
    fn the_window_without_a_time_stays_until_ok() {
        let press = "  ok.performSelectorWithObjectAfterDelay(\"performClick:\", null, 3)\n";
        assert!(shown_for(0, press) >= Duration::from_secs(3));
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
