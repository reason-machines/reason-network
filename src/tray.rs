//! `reason network tray`: the menu bar icon (macOS). The background service starts it and it exits with the daemon. It
//! shows who's around and what their sessions are doing, and the messages waiting for you.

#[cfg(not(target_os = "macos"))]
pub fn run() -> anyhow::Result<()> {
    anyhow::bail!("the menu bar icon is macOS-only for now")
}

#[cfg(target_os = "macos")]
pub use mac::run;

#[cfg(target_os = "macos")]
mod mac {
    use crate::{CLI, client::Link, config::Config, proto::*, util, wizard};
    use anyhow::{Result, anyhow};
    use objc2::{MainThreadMarker, rc::autoreleasepool};
    use objc2_app_kit::{NSApplication, NSApplicationActivationPolicy, NSCellImagePosition, NSEventMask, NSImage};
    use objc2_foundation::{NSDate, NSDefaultRunLoopMode, NSString};
    use std::{
        sync::mpsc,
        time::{Duration, Instant},
    };
    use tokio::sync::mpsc as amsc;
    use tray_icon::{
        TrayIcon, TrayIconBuilder, TrayIconEvent,
        menu::{IsMenuItem, Menu, MenuEvent, MenuItem, PredefinedMenuItem, Submenu},
    };

    /// What the daemon says, every couple of seconds.
    struct View {
        /// What the menu is made of, to rebuild it only when that changed. Not a machine's own line (see `lines`).
        key: String,
        /// Each machine's line. A connected machine's says how long a round trip takes, which differs every time we
        /// ask, so a line that changed is rewritten in the menu that is there.
        lines: Vec<String>,
        team: Option<String>,
        me: String,
        machines: Vec<(MachineInfo, Vec<SessionInfo>, usize)>,
    }

    /// A machine's line in the menu: plain, or opening onto its sessions.
    enum Line {
        Item(MenuItem),
        Sub(Submenu),
    }

    impl Line {
        fn set_text(&self, text: &str) {
            match self {
                Line::Item(i) => i.set_text(text),
                Line::Sub(s) => s.set_text(text),
            }
        }
    }

    enum Update {
        View(Box<View>),
        Flash(&'static str),
        /// The daemon is gone for good.
        Gone,
    }

    enum Action {
        Copy(String),
        CopyLink,
    }

    pub fn run() -> Result<()> {
        let mtm = MainThreadMarker::new().ok_or_else(|| anyhow!("the menu bar icon needs the main thread"))?;
        let (app, tray) = autoreleasepool(|_| -> Result<_> {
            let app = NSApplication::sharedApplication(mtm);
            // A menu bar item only: no Dock icon, no app menu.
            app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);
            app.finishLaunching();

            let tray = TrayIconBuilder::new()
                .with_tooltip("Reason")
                .with_autosave_name("com.reasonmachines.network.tray")
                .with_menu(Box::new(Menu::new()))
                .build()?;
            set_icon(&tray, false, None, mtm);
            Ok((app, tray))
        })?;
        // We read no clicks or pointer moves on the icon (the menu opens by itself): unread, they would pile up.
        TrayIconEvent::set_event_handler(Some(|_: TrayIconEvent| {}));

        let (tx, updates) = mpsc::channel();
        let (act, actions) = amsc::unbounded_channel();
        tokio::spawn(poll(tx, actions));

        let parent = util::parent_pid();
        let mut shown: Option<(Box<View>, Vec<Line>)> = None;
        let mut flash: Option<(&str, Instant)> = None;
        let mut icon = (false, None);
        loop {
            // Our manual event loop must drain AppKit's temporary images and menus each time around.
            autoreleasepool(|_| {
                let until = NSDate::dateWithTimeIntervalSinceNow(0.5);
                // SAFETY: the main thread's event loop, with AppKit's own run loop mode.
                let ev = unsafe {
                    app.nextEventMatchingMask_untilDate_inMode_dequeue(
                        NSEventMask::Any,
                        Some(&until),
                        NSDefaultRunLoopMode,
                        true,
                    )
                };
                if let Some(ev) = ev {
                    app.sendEvent(&ev);
                }
                while let Ok(ev) = MenuEvent::receiver().try_recv() {
                    match ev.id.as_ref() {
                        "link" => {
                            let _ = act.send(Action::CopyLink);
                        }
                        "hide" => hide(),
                        id => {
                            if let Some(addr) = id.strip_prefix("copy:") {
                                let _ = act.send(Action::Copy(addr.to_string()));
                            }
                        }
                    }
                }
                while let Ok(u) = updates.try_recv() {
                    match u {
                        Update::View(v) => match &mut shown {
                            // The same menu. A new one every two seconds, for a round-trip time, had AppKit draw a
                            // new menu and icon image each time: the memory a tray lost before it drained them (#260).
                            Some((was, lines)) if was.key == v.key => {
                                for ((line, old), new) in lines.iter().zip(&was.lines).zip(&v.lines) {
                                    if old != new {
                                        line.set_text(new);
                                    }
                                }
                                *was = v;
                            }
                            _ => {
                                let (menu, lines) = menu(&v);
                                tray.set_menu(Some(Box::new(menu)));
                                shown = Some((v, lines));
                            }
                        },
                        Update::Flash(text) => flash = Some((text, Instant::now())),
                        Update::Gone => std::process::exit(0),
                    }
                }
                if flash.is_some_and(|(_, at)| at.elapsed() > Duration::from_secs(2)) {
                    flash = None;
                }
                let online = shown.as_ref().is_some_and(|(v, _)| v.machines.iter().any(|(m, ..)| m.online && !m.is_me));
                let now = (online, flash.map(|(text, _)| text));
                if now != icon {
                    icon = now;
                    set_icon(&tray, online, icon.1, mtm);
                }
                // Our daemon exited (we were handed to launchd): go with it.
                if util::parent_pid() != parent {
                    std::process::exit(0);
                }
            });
        }
    }

    /// Two speech bubbles, filled while a teammate is connected, plus an optional title (a brief notice).
    fn set_icon(tray: &TrayIcon, online: bool, title: Option<&str>, mtm: MainThreadMarker) {
        let name = if online { "bubble.left.and.bubble.right.fill" } else { "bubble.left.and.bubble.right" };
        if let Some(button) = tray.ns_status_item().and_then(|i| i.button(mtm)) {
            let image = NSImage::imageWithSystemSymbolName_accessibilityDescription(
                &NSString::from_str(name),
                Some(&NSString::from_str("Reason")),
            );
            button.setImage(image.as_deref());
            button.setImagePosition(NSCellImagePosition::ImageLeft);
        }
        // Also resizes the clickable area to fit the new image and title.
        tray.set_title(title.map(|t| format!(" {t}")));
    }

    /// The menu, and each machine's line in it, in `v.lines`' order.
    fn menu(v: &View) -> (Menu, Vec<Line>) {
        let menu = Menu::new();
        let mut lines = Vec::new();
        let info = |text: &str| MenuItem::new(text, false, None);
        let sep = PredefinedMenuItem::separator;
        let mut items: Vec<Box<dyn IsMenuItem>> = Vec::new();
        match &v.team {
            Some(t) => items.push(Box::new(info(&format!("{t} · you're {}", v.me)))),
            None => {
                items.push(Box::new(info("Not in a team yet")));
                items.push(Box::new(info(&format!("Run `{CLI}` in a terminal to set up"))));
            }
        }
        items.push(Box::new(sep()));
        for ((_, sessions, without), label) in v.machines.iter().zip(&v.lines) {
            if sessions.is_empty() && *without == 0 {
                // Enabled (it does nothing): a greyed-out line would read as offline.
                let item = MenuItem::with_id("none", label, true, None);
                lines.push(Line::Item(item.clone()));
                items.push(Box::new(item));
                continue;
            }
            let sub = Submenu::new(label, true);
            lines.push(Line::Sub(sub.clone()));
            for s in sessions {
                let place = match (&s.repo, &s.branch) {
                    (Some(r), Some(b)) => format!("{r}@{b}"),
                    (Some(r), None) => r.clone(),
                    _ => s.cwd.clone(),
                };
                let _ = sub.append(&MenuItem::with_id(
                    format!("copy:{}", s.address),
                    format!("{} · {} · {} · {place}", s.name, s.agent, s.status),
                    true,
                    None,
                ));
                if let Some(doing) = &s.doing {
                    let doing: String = doing.chars().take(70).collect();
                    let _ = sub.append(&info(&format!("    {doing}")));
                }
            }
            if *without > 0 {
                let _ = sub.append(&info(&format!("+ {without} without Reason Network")));
            }
            let _ = sub.append(&sep());
            let _ = sub.append(&info("Click a session to copy its address"));
            items.push(Box::new(sub));
        }
        items.push(Box::new(sep()));
        if v.team.is_some() {
            items.push(Box::new(MenuItem::with_id("link", "Copy team link", true, None)));
        }
        items.push(Box::new(MenuItem::with_id("hide", "Hide menu bar icon", true, None)));
        let refs: Vec<&dyn IsMenuItem> = items.iter().map(|i| i.as_ref()).collect();
        let _ = menu.append_items(&refs);
        (menu, lines)
    }

    fn line(m: &MachineInfo) -> String {
        let dot = if m.online || m.is_me { "●" } else { "○" };
        format!("{dot} {} · {} · {}", m.person, m.machine, how(m))
    }

    fn how(m: &MachineInfo) -> String {
        if m.is_me {
            return "this Mac".into();
        }
        match (m.online, &m.link, m.rtt_ms, m.last_seen) {
            (true, Some(l), Some(r), _) => format!("{l} {r}ms"),
            (true, ..) => "connected".into(),
            (false, _, _, Some(t)) => format!("offline {}", util::ago(t, util::now_ms())),
            _ => "not seen yet".into(),
        }
    }

    /// Hidden for good: `reason network setup` brings it back.
    fn hide() -> ! {
        if let Ok(mut cfg) = Config::load_strict() {
            cfg.tray = false;
            let _ = cfg.save();
        }
        std::process::exit(0)
    }

    async fn poll(tx: mpsc::Sender<Update>, mut actions: amsc::UnboundedReceiver<Action>) {
        let link = Link::existing();
        let mut tick = tokio::time::interval(Duration::from_secs(2));
        let mut fails = 0;
        loop {
            let update = tokio::select! {
                _ = tick.tick() => match view(&link).await {
                    Ok(v) => {
                        fails = 0;
                        Update::View(Box::new(v))
                    }
                    Err(_) if fails >= 15 => Update::Gone,
                    Err(_) => {
                        fails += 1;
                        continue;
                    }
                },
                Some(a) = actions.recv() => match a {
                    Action::Copy(text) => Update::Flash(if wizard::copy(&text) { "copied" } else { "couldn't copy" }),
                    Action::CopyLink => match link.call::<LinkInfo>(Request::Link { new: false }).await {
                        Ok(l) if wizard::copy(&l.url) => Update::Flash("team link copied"),
                        _ => Update::Flash("couldn't copy"),
                    },
                },
            };
            if tx.send(update).is_err() {
                return;
            }
        }
    }

    async fn view(link: &std::sync::Arc<Link>) -> Result<View> {
        view_of(link.call(Request::Who { me: None, filter: None, all: false }).await?)
    }

    fn view_of(d: Directory) -> Result<View> {
        let machines: Vec<(MachineInfo, Vec<SessionInfo>, usize)> = d
            .machines
            .iter()
            .map(|m| {
                let mine = |s: &&SessionInfo| s.person == m.person && s.machine == m.machine;
                let on: Vec<SessionInfo> =
                    d.sessions.iter().filter(mine).filter(|s| s.tier != Tier::None).cloned().collect();
                let without = d.sessions.iter().filter(mine).filter(|s| s.tier == Tier::None).count();
                (m.clone(), on, without)
            })
            .collect();
        let me = format!("{} on {}", d.person, d.machine);
        let lines = machines.iter().map(|(m, ..)| line(m)).collect();
        // A round-trip time and a last-seen time are shown in the machine's line only.
        let steady: Vec<_> = machines
            .iter()
            .map(|(m, sessions, without)| {
                (MachineInfo { rtt_ms: None, last_seen: None, ..m.clone() }, sessions, without)
            })
            .collect();
        let key = serde_json::to_string(&(&d.team, &me, &steady))?;
        Ok(View { key, lines, team: d.team, me, machines })
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn directory(rtt_ms: u64, status: &str) -> Directory {
            let machine = |machine: &str, is_me: bool, rtt_ms| MachineInfo {
                person: "sam".into(),
                machine: machine.into(),
                endpoint: String::new(),
                is_me,
                online: true,
                link: (!is_me).then(|| "direct".into()),
                rtt_ms,
                last_seen: rtt_ms.map(|r| r as i64),
                verified: false,
                has_proof: false,
            };
            let session = SessionInfo {
                address: "sam/studio/s1".into(),
                name: "s1".into(),
                person: "sam".into(),
                machine: "studio".into(),
                agent: "claude".into(),
                cwd: "/repo".into(),
                repo: None,
                branch: None,
                status: status.into(),
                since: None,
                doing: None,
                tier: Tier::Push,
                unread: 0,
                is_me: false,
            };
            Directory {
                config_warning: None,
                team: Some("team".into()),
                person: "sam".into(),
                machine: "laptop".into(),
                machines: vec![machine("laptop", true, None), machine("studio", false, Some(rtt_ms))],
                sessions: vec![session],
            }
        }

        /// A connected teammate's round-trip time differs each time the daemon is asked: that must not make a new
        /// menu every two seconds (#260), only a new line.
        #[test]
        fn a_new_round_trip_time_is_a_new_line_not_a_new_menu() {
            let (a, b) = (view_of(directory(20, "idle")).unwrap(), view_of(directory(27, "idle")).unwrap());
            assert_eq!(a.key, b.key);
            assert_eq!(a.lines, ["● sam · laptop · this Mac", "● sam · studio · direct 20ms"]);
            assert_eq!(b.lines[1], "● sam · studio · direct 27ms");
            // What a session is doing is in the menu itself.
            assert_ne!(a.key, view_of(directory(20, "busy")).unwrap().key);
        }
    }
}
