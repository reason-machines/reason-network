//! install.sh on macOS never replaces a reason-network signed by a developer team with a build that team didn't sign:
//! macOS would take it for a new program and ask again whether it may reach the local network. And a build it refuses,
//! for its signature or its checksum, is never run. Run with stand-ins for `uname` (a Mac) and `codesign` (which reads
//! a `# team:` line from the file, and finds a file with a `# changed` line changed since it was signed), and a local
//! release.
#![cfg(unix)]

use std::{fs, os::unix::fs::PermissionsExt, path::Path, process::Command};

/// Two developer teams, by their ids as Apple gives them out: ten capitals and digits.
const TEAM1: &str = "TEAM000001";
const TEAM2: &str = "TEAM000002";

fn script(path: &Path, body: &str) {
    fs::write(path, format!("#!/bin/sh\n{body}\n")).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

/// A reason-network stand-in at `version`, signed by `team` (None: ad hoc), which does `first` whenever it runs.
fn engine(path: &Path, version: &str, team: Option<&str>, first: &str) {
    let team = team.map(|t| format!("# team: {t}\n")).unwrap_or_default();
    script(path, &format!("{team}{first}\necho 'reason-network {version}'"));
}

/// A release, 1.0.1 unless `version` says otherwise.
#[derive(Default)]
struct Release<'a> {
    /// The team that signed it (None: ad hoc).
    team: Option<&'a str>,
    version: Option<&'a str>,
    /// Its build was changed after it was signed.
    changed: bool,
    /// Its checksum file is another archive's.
    wrong_sum: bool,
    /// The version the update says is running (`REASON_NETWORK_NEWER_THAN`), as the daemon's updates do.
    newer_than: Option<&'a str>,
    /// The checksums the update takes from the release's signed manifest (`REASON_NETWORK_SHA256SUMS`).
    signed: Option<Signed>,
    /// The release has no checksum file next to its archive.
    no_sum_file: bool,
}

/// What the signed checksums say.
#[derive(Clone, Copy)]
enum Signed {
    /// The archive's checksum.
    Right,
    /// Another one.
    Wrong,
    /// Right, among those of other archives (and none for any other of this name).
    Among,
    /// Those of other archives only.
    OtherArchives,
}

/// Installs `release` over a 1.0.0 signed by `old`; returns whether it succeeded, whether the release's build was ever
/// run, and the version left.
fn install(name: &str, old: Option<&str>, release: Release) -> (bool, bool, String) {
    let root = std::env::temp_dir().join(format!("rn-install-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    let (fake, files, bin) = (root.join("fake"), root.join("release"), root.join("bin"));
    for d in [&fake, &files, &bin] {
        fs::create_dir_all(d).unwrap();
    }
    script(&fake.join("uname"), r#"case "$1" in -s) echo Darwin ;; -m) echo arm64 ;; esac"#);
    script(
        &fake.join("codesign"),
        r#"for f; do :; done
t="$(sed -n 's/^# team: //p' "$f")"
case "$*" in
  *--verify*)
    if grep -q '^# changed' "$f"; then exit 1; fi
    case "$*" in *"subject.OU] = \"${t:-none}\""*) exit 0 ;; esac
    exit 3 ;;
esac
echo "TeamIdentifier=${t:-not set}" >&2"#,
    );
    // Not every machine has awk (a small container, say): an install needs none.
    script(&fake.join("awk"), "exit 127");
    engine(&bin.join("reason-network"), "1.0.0", old, "");
    let ran = root.join("ran");
    let first = format!("{}echo ran >> '{}'", if release.changed { "# changed\n" } else { "" }, ran.display());
    engine(&files.join("reason-network"), release.version.unwrap_or("1.0.1"), release.team, &first);
    let archive = "reason-network-aarch64-apple-darwin.tar.gz";
    let pack = format!(
        "tar -czf {archive} reason-network && rm reason-network && \
         {{ shasum -a 256 {archive} 2>/dev/null || sha256sum {archive}; }} > {archive}.sha256"
    );
    assert!(Command::new("sh").arg("-c").arg(pack).current_dir(&files).status().unwrap().success());
    let sum = files.join(format!("{archive}.sha256"));
    let right = fs::read_to_string(&sum).unwrap().split(' ').next().unwrap().to_string();
    if release.wrong_sum {
        fs::write(&sum, format!("{}  {archive}\n", "0".repeat(64))).unwrap();
    }
    if release.no_sum_file {
        fs::remove_file(&sum).unwrap();
    }

    let path = format!("{}:{}", fake.display(), std::env::var("PATH").unwrap());
    let mut cmd = Command::new("sh");
    cmd.arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("install.sh"))
        .env("PATH", path)
        .env("HOME", &root)
        .env("REASON_NETWORK_BIN_DIR", &bin)
        .env("REASON_NETWORK_DOWNLOAD_BASE", format!("file://{}", files.display()))
        .env("REASON_NETWORK_NO_PROMPT", "1")
        .env_remove("REASON_NETWORK_NEWER_THAN")
        .env_remove("REASON_NETWORK_SHA256SUMS");
    if let Some(running) = release.newer_than {
        cmd.env("REASON_NETWORK_NEWER_THAN", running);
    }
    if let Some(signed) = release.signed {
        let other = "1".repeat(64);
        let line = |sum: &str, name: &str| format!("{sum}  {name}\n");
        let sums = match signed {
            Signed::Right => line(&right, archive),
            Signed::Wrong => line(&other, archive),
            Signed::Among => {
                line(&other, "reason-network-x86_64-apple-darwin.tar.gz")
                    + &line(&right, archive)
                    + &line(&other, "reason-network-x86_64-pc-windows-msvc.zip")
            }
            Signed::OtherArchives => line(&right, "reason-network-x86_64-apple-darwin.tar.gz"),
        };
        cmd.env("REASON_NETWORK_SHA256SUMS", sums);
    }
    let out = cmd.output().unwrap();
    let ran = ran.exists();
    let left = Command::new(bin.join("reason-network")).output().unwrap();
    let _ = fs::remove_dir_all(&root);
    (out.status.success(), ran, String::from_utf8_lossy(&left.stdout).trim().to_string())
}

/// Installs a release signed by `new` over one signed by `old`.
fn update(name: &str, old: Option<&str>, new: Option<&str>) -> (bool, bool, String) {
    install(name, old, Release { team: new, ..Default::default() })
}

fn installed() -> (bool, bool, String) {
    (true, true, "reason-network 1.0.1".into())
}

/// Not installed, and never run.
fn refused() -> (bool, bool, String) {
    (false, false, "reason-network 1.0.0".into())
}

#[test]
fn a_signed_install_takes_only_its_teams_builds_and_runs_no_other() {
    assert_eq!(update("same-team", Some(TEAM1), Some(TEAM1)), installed());
    assert_eq!(update("unsigned", Some(TEAM1), None), refused());
    assert_eq!(update("other-team", Some(TEAM1), Some(TEAM2)), refused());
}

#[test]
fn a_build_changed_after_its_team_signed_it_is_not_that_teams_build() {
    let changed = Release { team: Some(TEAM1), changed: true, ..Default::default() };
    assert_eq!(install("changed", Some(TEAM1), changed), refused());
}

#[test]
fn an_unsigned_install_takes_any_build() {
    assert_eq!(update("was-unsigned", None, None), installed());
    assert_eq!(update("now-signed", None, Some(TEAM1)), installed());
}

/// What the installed build's signature gives as its team goes into what the new build's signature must meet. Text
/// that is no team id could say something else there (`" or …`): it names no team, and the install is as an unsigned
/// one.
#[test]
fn an_install_whose_team_is_no_team_id_is_taken_as_unsigned() {
    for (name, odd) in [
        ("quoted", "TEAM000001\" or anchor apple or \"x"),
        ("short", "TEAM1"),
        ("long", "TEAM0000011"),
        ("small", "team000001"),
        ("spaced", "TEAM 00001"),
    ] {
        assert_eq!(update(&format!("odd-{name}"), Some(odd), None), installed(), "{odd}");
        assert_eq!(update(&format!("odd-{name}-signed"), Some(odd), Some(TEAM1)), installed(), "{odd}");
    }
}

#[test]
fn a_build_whose_checksum_is_wrong_is_never_run() {
    assert_eq!(install("wrong-sum", None, Release { wrong_sum: true, ..Default::default() }), refused());
    let signed = Release { team: Some(TEAM1), wrong_sum: true, ..Default::default() };
    assert_eq!(install("wrong-sum-signed", Some(TEAM1), signed), refused());
}

/// An update to a release with a signed manifest has the script check the archive against the manifest's checksums: the
/// file next to the archive is not downloaded, and not looked at if it is there. Whoever can change a release's files
/// can change that file to match.
#[test]
fn signed_checksums_stand_in_for_the_checksum_file() {
    let with = |name, signed, wrong_sum, no_sum_file| {
        let release = Release { signed: Some(signed), wrong_sum, no_sum_file, ..Default::default() };
        install(name, None, release)
    };
    assert_eq!(with("signed", Signed::Right, false, false), installed());
    assert_eq!(with("signed-among", Signed::Among, false, false), installed());
    // There is no file to download, and it isn't asked for; a wrong one isn't minded.
    assert_eq!(with("signed-no-file", Signed::Right, false, true), installed());
    assert_eq!(with("signed-file-wrong", Signed::Right, true, false), installed());
    // The signed checksums are the ones that count: a right file doesn't make them right.
    assert_eq!(with("signed-wrong", Signed::Wrong, false, false), refused());
    assert_eq!(with("signed-wrong-no-file", Signed::Wrong, false, true), refused());
    // Nor does it supply one for an archive they leave out.
    assert_eq!(with("signed-other-archives", Signed::OtherArchives, false, false), refused());
    // As before without them: the file next to the archive, which has to be there.
    assert_eq!(install("no-sum-file", None, Release { no_sum_file: true, ..Default::default() }), refused());
}

#[test]
fn an_update_installs_only_a_later_version() {
    let running = |name, version, running| {
        install(name, None, Release { version: Some(version), newer_than: Some(running), ..Default::default() })
    };
    assert_eq!(running("later", "1.0.1", "1.0.0"), installed());
    // By number, not by letter.
    assert_eq!(running("later-by-number", "1.0.10", "1.0.9"), (true, true, "reason-network 1.0.10".into()));
    // It is run to ask its version, and not installed.
    assert_eq!(running("same", "1.0.1", "1.0.1"), (false, true, "reason-network 1.0.0".into()));
    assert_eq!(running("older", "0.9.9", "1.0.0"), (false, true, "reason-network 1.0.0".into()));
    // By the numbers alone: what follows them makes a version neither later nor earlier, and a number left out is 0.
    assert_eq!(running("later-rc", "1.0.2-rc1", "1.0.1"), (true, true, "reason-network 1.0.2-rc1".into()));
    assert_eq!(running("same-rc", "1.0.1-rc1", "1.0.1"), (false, true, "reason-network 1.0.0".into()));
    assert_eq!(running("same-short", "1.1", "1.1.0"), (false, true, "reason-network 1.0.0".into()));
    assert_eq!(running("later-short", "1.1", "1.0.9"), (true, true, "reason-network 1.1".into()));
    // On a signed install an older build is still only run if the team signed it.
    let other = Release { team: Some(TEAM2), version: Some("0.9.9"), newer_than: Some("1.0.0"), ..Default::default() };
    assert_eq!(install("older-other-team", Some(TEAM1), other), refused());
}
