//! On macOS the login service takes a new name once the Reason app is there, and setup moves it. Runs `setup` in a
//! throwaway home whose PATH holds only a stand-in `launchctl`, so no real login item is touched.
#![cfg(target_os = "macos")]

use std::{fs, path::PathBuf, process::Command};

struct Home(PathBuf);

impl Home {
    fn new() -> Self {
        let root = PathBuf::from("/tmp").join(format!("rn-svc-{}", ulid::Ulid::generate()));
        fs::create_dir_all(root.join("bin")).unwrap();
        fs::create_dir_all(root.join("Library/LaunchAgents")).unwrap();
        // Records what it is asked; `print` says nothing is loaded.
        let launchctl = root.join("bin/launchctl");
        fs::write(
            &launchctl,
            format!(
                "#!/bin/sh\necho \"$@\" >> '{}'\n[ \"$1\" = print ] && exit 1\nexit 0\n",
                root.join("calls").display()
            ),
        )
        .unwrap();
        fs::set_permissions(&launchctl, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        Self(root)
    }

    fn run(&self, args: &[&str]) -> String {
        let out = Command::new(env!("CARGO_BIN_EXE_reason-network"))
            .args(args)
            .env_clear()
            .env("HOME", &self.0)
            .env("REASON_NETWORK_HOME", self.0.join("state"))
            .env("PATH", self.0.join("bin"))
            .env("REASON_NETWORK_CLAUDE_BIN", self.0.join("no-claude"))
            .env("REASON_NETWORK_HERMES_BIN", self.0.join("no-hermes"))
            .env("REASON_NETWORK_NO_UPDATE", "1")
            .env("REASON_NETWORK_NO_TRAY", "1")
            .env("REASON_NETWORK_NO_MDNS", "1")
            .output()
            .unwrap();
        assert!(out.status.success(), "{args:?}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    /// The label for `base` in this home (a non-default network home gets its own).
    fn label(&self, base: &str) -> String {
        let home = self.0.join("state");
        format!("{base}.{}", &blake3::hash(home.to_str().unwrap().as_bytes()).to_hex()[..8])
    }

    fn plist(&self, base: &str) -> PathBuf {
        self.0.join(format!("Library/LaunchAgents/{}.plist", self.label(base)))
    }

    fn plists(&self) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(self.0.join("Library/LaunchAgents"))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    /// What it asked launchctl to change (`print` only looks).
    fn calls(&self) -> String {
        let calls = fs::read_to_string(self.0.join("calls")).unwrap_or_default();
        calls.lines().filter(|l| !l.starts_with("print ")).map(|l| format!("{l}\n")).collect()
    }

    fn reason_app(&self) -> PathBuf {
        self.0.join("Library/Application Support/Reason/Background/Reason.app")
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn uid() -> u32 {
    unsafe { libc::getuid() }
}

const OLD: &str = "com.reasonmachines.network";
const NEW: &str = "com.reasonmachines.reason-network";

#[test]
fn the_service_moves_to_its_new_name_once_the_reason_app_is_there() {
    let home = Home::new();
    let installed = |h: &Home| h.run(&["doctor"]).contains("✓ login service: installed");
    // Someone's own tincan, running another binary: never ours to move.
    let tincan = home.plist("dev.tincan.daemon");
    let tincan_plist = "<plist><string>/opt/tincan/tincan</string></plist>\n";
    fs::write(&tincan, tincan_plist).unwrap();

    // 1. No Reason app: as before, under the old name, and no app named.
    home.run(&["setup"]);
    let old = fs::read_to_string(home.plist(OLD)).unwrap();
    assert!(!old.contains("AssociatedBundleIdentifiers"), "{old}");
    assert!(!home.plist(NEW).exists());
    assert!(installed(&home));

    // 2. The app arrives; the old plist runs another path (the Reason CLI taking over a standalone install).
    fs::create_dir_all(home.reason_app()).unwrap();
    let exe = fs::canonicalize(env!("CARGO_BIN_EXE_reason-network")).unwrap();
    let elsewhere = old.replace(exe.to_str().unwrap(), "/elsewhere/reason-network");
    assert_ne!(elsewhere, old);
    fs::write(home.plist(OLD), elsewhere).unwrap();
    assert!(installed(&home), "still installed under the old name until it moves");
    let (before, calls) = (home.plists(), home.calls());
    home.run(&["setup", "--dry-run"]);
    assert_eq!((home.plists(), home.calls()), (before, calls), "a dry run changes nothing");
    let earlier = home.calls().len();
    home.run(&["setup"]);
    assert!(!home.plist(OLD).exists(), "the old name is taken away whatever path it ran");
    let new = fs::read_to_string(home.plist(NEW)).unwrap();
    assert!(new.contains(&format!("<key>Label</key><string>{}</string>", home.label(NEW))), "{new}");
    assert!(
        new.contains(
            "<key>AssociatedBundleIdentifiers</key><array><string>so.ara.cli</string><string>com.reasonmachines.cli</string></array>"
        ),
        "{new}"
    );
    assert!(new.contains("<key>REASON_NETWORK_HOME</key>"), "{new}");
    let calls = home.calls()[earlier..].to_string();
    assert!(calls.contains(&format!("bootout gui/{}/{}\n", uid(), home.label(OLD))), "{calls}");
    assert!(calls.contains(&format!("{}.plist", home.label(NEW))) && calls.contains("bootstrap gui/"), "{calls}");
    assert!(installed(&home));

    // 3. The app goes again: the service keeps its new name; nothing moves back.
    fs::remove_dir_all(home.reason_app()).unwrap();
    home.run(&["setup"]);
    assert!(home.plist(NEW).exists() && !home.plist(OLD).exists(), "{:?}", home.plists());

    // 4. Both names present: removing takes both away.
    fs::write(home.plist(OLD), &old).unwrap();
    home.run(&["setup", "--remove"]);
    assert!(!home.plist(NEW).exists() && !home.plist(OLD).exists(), "{:?}", home.plists());

    // 5. The tincan of someone's own was left alone throughout: its plist, and its service never stopped.
    assert_eq!(fs::read_to_string(&tincan).unwrap(), tincan_plist);
    assert!(!home.calls().contains("dev.tincan.daemon"), "{}", home.calls());
}
