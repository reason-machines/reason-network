//! Keeps a standalone install up to date. Every few hours the daemon looks for a newer release. When it finds one,
//! it uses the installer it shipped with (`install.sh` or `install.ps1` on Windows) to verify the archive's checksum
//! (from the release's signed manifest where this build can check one, see [`crate::release`]) and replace its own
//! binary. The daemon asks the new binary to refresh what `setup` wrote into the agents where it is
//! still as this one writes it (a person's own change to it stays), then restarts on the new binary.
//! Off with `auto_update = false`. A folder set by `REASON_NETWORK_HOME` (or `TINCAN_HOME`) also needs a `config.toml`
//! or team membership. Never for builds run from a source tree, nor for the build the Reason CLI pins (in
//! `~/.reason/bin`), which updates with the CLI.

use super::{Daemon, log};
use crate::paths;
use anyhow::{Result, bail};
use std::{
    path::{Path, PathBuf},
    process::Stdio,
    sync::Arc,
    time::Duration,
};

const EVERY: Duration = Duration::from_secs(6 * 3600);

impl Daemon {
    pub(super) async fn update_loop(self: Arc<Self>) {
        tokio::time::sleep(Duration::from_secs(90)).await;
        loop {
            match update().await {
                Ok(Some((exe, v, agents))) => {
                    finish_update(&exe, &v, &agents, log, || self.restart_soon()).await;
                    return;
                }
                Ok(None) => {}
                Err(e) => log(&format!("checking for updates: {e:#}")),
            }
            tokio::time::sleep(EVERY).await;
        }
    }
}

/// Whether this binary may replace itself.
pub(super) fn allowed(enabled: bool, in_team: bool) -> bool {
    let enabled =
        enabled && !crate::util::from_source() && !crate::managed() && paths::env_var_os("NO_UPDATE").is_none();
    let default_home = paths::env_var_os("HOME").is_none();
    let wanted = wanted(enabled, default_home, in_team, &paths::config());
    if enabled && !wanted {
        log("skipping auto-update for folder set by REASON_NETWORK_HOME or TINCAN_HOME (no config.toml and no team)");
    }
    wanted
}

/// Non-interactive setup can leave the default folder without a `config.toml`. An override set by
/// `REASON_NETWORK_HOME` (or `TINCAN_HOME`) needs a config or team membership to replace the shared binary.
fn wanted(enabled: bool, default_home: bool, in_team: bool, config: &Path) -> bool {
    enabled && (default_home || in_team || config.exists())
}

fn installed_exe() -> Result<PathBuf> {
    let dir = crate::util::current_exe()?.parent().map(|d| d.to_path_buf()).unwrap_or_default();
    Ok(dir.join(format!("{}{}", crate::AGENT_NAME, std::env::consts::EXE_SUFFIX)))
}

async fn finish_update(exe: &Path, version: &str, agents: &[String], log: impl Fn(&str), restart: impl FnOnce()) {
    if !agents.is_empty()
        && let Err(e) = wiring(exe, agents, Stdio::null()).await
    {
        log(&format!("agent wiring: refresh failed: {e:#}"));
    }
    log(&format!("updated to {version}; restarting on it"));
    restart();
}

/// Runs `refresh-wiring` of the binary at `exe` with `args` and returns what it printed, if `stdout` is a pipe. Its stderr
/// goes to the daemon log.
async fn wiring(exe: &Path, args: &[String], stdout: Stdio) -> Result<String> {
    let mut cmd = crate::util::no_window(tokio::process::Command::new(exe));
    cmd.arg("refresh-wiring").args(args).stdin(Stdio::null()).stdout(stdout);
    cmd.kill_on_drop(true);
    #[cfg(unix)]
    cmd.process_group(0);
    let child = cmd.spawn()?;
    #[cfg(unix)]
    let group = child.id();
    let out = match tokio::time::timeout(Duration::from_secs(30), child.wait_with_output()).await {
        Ok(out) => out?,
        Err(_) => {
            #[cfg(unix)]
            if let Some(pgid) = group {
                // SAFETY: signals the process group just created for the refresh and any agent CLIs it started.
                unsafe { libc::killpg(pgid as libc::pid_t, libc::SIGKILL) };
            }
            bail!("refresh timed out");
        }
    };
    if !out.status.success() {
        bail!("refresh exited with {}", out.status);
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Installs the latest release if it is newer than this one; returns the installed path, its version and the agents
/// whose wiring it may refresh.
async fn update() -> Result<Option<(PathBuf, String, Vec<String>)>> {
    let latest = latest_version().await?;
    if !newer(&latest, env!("CARGO_PKG_VERSION")) {
        return Ok(None);
    }
    // The release's signed manifest, where this build can check one: it settles what the archives must be, and a
    // release that isn't what it is signed to be is not installed. Before anything is downloaded.
    let checked = crate::release::check_release(&latest, env!("CARGO_PKG_VERSION")).await?;
    let exe = installed_exe()?;
    // Asked of this build, before the new one takes its place: only it knows what it writes.
    let agents = match wiring(&exe, &["--unchanged".into()], Stdio::piped()).await {
        Ok(ids) => ids.lines().map(str::to_string).collect(),
        Err(e) => {
            log(&format!("agent wiring: not refreshed: {e:#}"));
            Vec::new()
        }
    };
    let waiting = crate::migrate::waiting(&exe);
    let dir = exe.parent().map(|d| d.to_path_buf()).unwrap_or_default();
    let mut cmd = crate::util::no_window(tokio::process::Command::from(crate::installer(&dir)));
    // The install script then leaves this binary in place unless the release's is newer. (`upgrade`, run by hand,
    // may put the same version back.)
    cmd.env("REASON_NETWORK_NEWER_THAN", env!("CARGO_PKG_VERSION"))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    match checked {
        // That release's files, whichever release is the latest by the time the script downloads them, and the
        // checksums from the manifest: the script takes none from the `.sha256` files next to the archives.
        crate::release::Checked::Signed(sums) => {
            cmd.env("REASON_NETWORK_VERSION", format!("v{latest}")).env("REASON_NETWORK_SHA256SUMS", sums);
        }
        crate::release::Checked::Unchecked(why) => {
            log(&format!("installing {latest} without its signed manifest: {why}"));
            cmd.env_remove("REASON_NETWORK_SHA256SUMS");
        }
    }
    // In its own process group, so a timeout kills the whole install (its curls too). (On Windows the installer is
    // one PowerShell, which `kill_on_drop` ends.)
    #[cfg(unix)]
    cmd.process_group(0);
    let child = cmd.spawn()?;
    #[cfg(unix)]
    let group = child.id();
    let out = match tokio::time::timeout(Duration::from_secs(300), child.wait_with_output()).await {
        Ok(out) => out?,
        Err(_) => {
            #[cfg(unix)]
            if let Some(pgid) = group {
                // SAFETY: signals the process group we just created.
                unsafe { libc::killpg(pgid as libc::pid_t, libc::SIGKILL) };
            }
            bail!("install timed out");
        }
    };
    if !out.status.success() {
        bail!("install failed: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    if waiting {
        crate::migrate::keep_waiting_copy(&exe);
    }
    // Restart only on a binary that really is newer: the install script refused any other, and should one be there
    // all the same, a release tagged without bumping its version must not loop.
    let installed =
        crate::util::no_window(tokio::process::Command::new(&exe)).arg("--version").kill_on_drop(true).output();
    let installed = tokio::time::timeout(Duration::from_secs(30), installed).await??;
    let installed =
        String::from_utf8_lossy(&installed.stdout).trim().rsplit(' ').next().unwrap_or_default().to_string();
    if !newer(&installed, env!("CARGO_PKG_VERSION")) {
        bail!("the latest release installed as {installed:?}, which is not newer than this one; not restarting");
    }
    Ok(Some((exe, installed, agents)))
}

/// The newest release's version, from where GitHub's "latest release" link redirects.
async fn latest_version() -> Result<String> {
    let repo = crate::REPO;
    let null = if cfg!(windows) { "NUL" } else { "/dev/null" };
    let out = crate::util::no_window(tokio::process::Command::new("curl"))
        .args([
            "-fsSLI",
            "--max-time",
            "50",
            "-o",
            null,
            "-w",
            "%{url_effective}",
            &format!("https://github.com/{repo}/releases/latest"),
        ])
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .output();
    let out = tokio::time::timeout(Duration::from_secs(60), out).await??;
    let url = String::from_utf8_lossy(&out.stdout).to_string();
    match url.rsplit_once("/tag/v") {
        Some((_, v)) if out.status.success() && !v.is_empty() => Ok(v.trim().to_string()),
        _ => bail!("no release found at {url}"),
    }
}

/// `a` is a later version than `b` (`major.minor.patch`).
pub(crate) fn newer(a: &str, b: &str) -> bool {
    let parse = |v: &str| -> Vec<u64> { v.split('.').map(|p| p.parse().unwrap_or(0)).collect() };
    parse(a) > parse(b)
}

#[cfg(test)]
mod tests {
    #[test]
    fn versions_compare_by_number() {
        assert!(super::newer("0.10.0", "0.9.3"));
        assert!(super::newer("1.0.0", "0.99.99"));
        assert!(!super::newer("0.6.3", "0.6.3"));
        assert!(!super::newer("0.6.2", "0.6.10"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_refresh_process_failure_is_logged_before_restart() {
        use std::{cell::RefCell, fs, os::unix::fs::PermissionsExt};

        let dir = std::env::temp_dir().join(format!("rn-update-{}", ulid::Ulid::generate()));
        fs::create_dir(&dir).unwrap();
        let exe = dir.join("reason-network");
        fs::write(&exe, "#!/bin/sh\n[ \"$*\" = \"refresh-wiring codex\" ] || exit 2\nexit 7\n").unwrap();
        fs::set_permissions(&exe, fs::Permissions::from_mode(0o700)).unwrap();
        let events = RefCell::new(Vec::new());
        super::finish_update(
            &exe,
            "42.0.0",
            &["codex".into()],
            |line| events.borrow_mut().push(line.to_string()),
            || events.borrow_mut().push("restart".into()),
        )
        .await;
        let _ = fs::remove_dir_all(dir);
        let events = events.into_inner();
        assert_eq!(events.len(), 3, "{events:?}");
        assert_eq!(events[0], "agent wiring: refresh failed: refresh exited with exit status: 7");
        assert_eq!(&events[1..], ["updated to 42.0.0; restarting on it", "restart"]);
    }

    #[test]
    fn only_a_set_up_folder_updates() {
        let home = std::env::temp_dir().join(format!("reason-network-update-{}", ulid::Ulid::generate()));
        std::fs::create_dir_all(&home).unwrap();
        let config = home.join("config.toml");
        // Non-interactive setup can leave the default folder without a config or a team.
        assert!(super::wanted(true, true, false, &config));
        assert!(!super::wanted(false, true, false, &config));
        // An override with neither skips updates (#171).
        assert!(!super::wanted(true, false, false, &config));
        // A restored team folder can still update without its config.
        assert!(super::wanted(true, false, true, &config));
        assert!(!super::wanted(false, false, true, &config));
        // Set up, with `auto_update` at its default.
        std::fs::write(&config, "").unwrap();
        assert!(super::wanted(true, false, false, &config));
        assert!(!super::wanted(false, false, false, &config));
        std::fs::remove_dir_all(&home).unwrap();
    }
}
