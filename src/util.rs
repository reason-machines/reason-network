use std::{fs::File, path::Path};

pub fn now_ms() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as i64)
}

/// Short machine name: `Sams-MacBook-Pro.local` -> `sams-macbook-pro`. `REASON_NETWORK_MACHINE` overrides it, then
/// `configured` (the config file's `machine`).
pub fn hostname(configured: Option<&str>) -> String {
    let given = crate::paths::env_var("MACHINE").ok().map(|n| slug(&n)).filter(|n| !n.is_empty());
    if let Some(name) = given.or_else(|| configured.map(slug).filter(|n| !n.is_empty())) {
        return name;
    }
    let raw = system_hostname();
    let short = raw.split('.').next().unwrap_or_default();
    let s = slug(short);
    if s.is_empty() { "machine".into() } else { s }
}

#[cfg(unix)]
fn system_hostname() -> String {
    let mut buf = [0u8; 256];
    let rc = unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) };
    if rc == 0 {
        let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
        String::from_utf8_lossy(&buf[..end]).into_owned()
    } else {
        String::new()
    }
}

#[cfg(windows)]
fn system_hostname() -> String {
    std::env::var("COMPUTERNAME").unwrap_or_default()
}

#[cfg(unix)]
pub fn pid_alive(pid: u32) -> bool {
    let rc = unsafe { libc::kill(pid as libc::pid_t, 0) };
    rc == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

#[cfg(windows)]
pub fn pid_alive(pid: u32) -> bool {
    use windows_sys::Win32::{Foundation::*, System::Threading::*};
    // SAFETY: a handle we open, look at without waiting, and close.
    unsafe {
        let h = OpenProcess(PROCESS_SYNCHRONIZE, 0, pid);
        if h.is_null() {
            return GetLastError() == ERROR_ACCESS_DENIED;
        }
        let alive = WaitForSingleObject(h, 0) == WAIT_TIMEOUT;
        CloseHandle(h);
        alive
    }
}

#[cfg(unix)]
pub fn parent_pid() -> u32 {
    unsafe { libc::getppid() as u32 }
}

#[cfg(windows)]
pub fn parent_pid() -> u32 {
    process(std::process::id()).map_or(0, |(ppid, _)| ppid)
}

/// A running process's parent and program name (`zsh`, `cmd`).
#[cfg(unix)]
pub fn process(pid: u32) -> Option<(u32, String)> {
    let out = std::process::Command::new("ps").args(["-o", "ppid=,comm=", "-p", &pid.to_string()]).output().ok()?;
    let line = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let (ppid, comm) = line.split_once(' ')?;
    let name = comm.trim().rsplit('/').next().unwrap_or_default().trim_start_matches('-');
    Some((ppid.trim().parse().ok()?, name.to_string()))
}

#[cfg(windows)]
pub fn process(pid: u32) -> Option<(u32, String)> {
    use windows_sys::Win32::{Foundation::*, System::Diagnostics::ToolHelp::*};
    // SAFETY: walks a snapshot we take and close; the entry is sized as the API asks.
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snap == INVALID_HANDLE_VALUE {
            return None;
        }
        let mut e: PROCESSENTRY32W = std::mem::zeroed();
        e.dwSize = size_of::<PROCESSENTRY32W>() as u32;
        let mut found = None;
        let mut more = Process32FirstW(snap, &mut e) != 0;
        while more && found.is_none() {
            if e.th32ProcessID == pid {
                let exe = &e.szExeFile[..e.szExeFile.iter().position(|&c| c == 0).unwrap_or(e.szExeFile.len())];
                let name = String::from_utf16_lossy(exe).to_lowercase();
                found = Some((e.th32ParentProcessID, name.strip_suffix(".exe").unwrap_or(&name).to_string()));
            }
            more = Process32NextW(snap, &mut e) != 0;
        }
        CloseHandle(snap);
        found
    }
}

/// Lowercase letters, digits and single dashes: a name that is safe in an address. Letters of other scripts are
/// transliterated first (`José` -> `jose`, `代码` -> `dai-ma`), so the address stays plain ASCII, which every version
/// accepts. A character it can't transliterate (unassigned, private use) is a separator, like punctuation and control
/// characters, so only a name without a letter or digit in any script it knows comes out empty.
pub fn slug(s: &str) -> String {
    let mut out = String::new();
    // One character at a time, so a long name (teammates' names arrive up to megabytes long) costs no more than what is
    // kept: one character can become up to 41. (deunicode maps control characters to nothing, which would run the
    // words on either side together, so they are told apart first.)
    for c in
        s.chars().flat_map(|c| if c.is_control() { " " } else { deunicode::deunicode_char(c).unwrap_or(" ") }.chars())
    {
        if out.len() > 40 {
            break;
        }
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
        } else if !out.is_empty() && !out.ends_with('-') {
            out.push('-');
        }
    }
    // `out` is ASCII, so this cuts between characters; a dash left at the cut goes too.
    out.truncate(40);
    out.trim_end_matches('-').to_string()
}

/// `<base>-<suffix>` as a slug of at most 40 characters: both are slugged and the base is cut to make room, so the name
/// is whole as written and teammates, who slug every name they receive, see the same one.
pub fn joined(base: &str, suffix: &str) -> String {
    let (base, suffix) = (slug(base), slug(suffix));
    // A slug is ASCII, so this cuts between characters.
    let base = base[..base.len().min(39usize.saturating_sub(suffix.len()))].trim_end_matches('-');
    match (base.is_empty(), suffix.is_empty()) {
        (true, _) => suffix,
        (_, true) => base.to_string(),
        _ => format!("{base}-{suffix}"),
    }
}

/// Compact age: `45s`, `12m`, `3h`, `2d`.
pub fn ago(then_ms: i64, now_ms: i64) -> String {
    let s = ((now_ms - then_ms) / 1000).max(0);
    match s {
        0..60 => format!("{s}s"),
        60..3600 => format!("{}m", s / 60),
        3600..86400 => format!("{}h", s / 3600),
        _ => format!("{}d", s / 86400),
    }
}

/// A time in UTC, to the minute: `2026-10-25 03:04 UTC`.
pub fn utc(ms: i64) -> String {
    let (days, mins) = (ms.div_euclid(86_400_000), ms.rem_euclid(86_400_000) / 60_000);
    // The date from days since 1970-01-01, by Howard Hinnant's `civil_from_days`.
    let z = days + 719_468;
    let (era, doe) = (z.div_euclid(146_097), z.rem_euclid(146_097));
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!("{year}-{month:02}-{day:02} {:02}:{:02} UTC", mins / 60, mins % 60)
}

/// The time an RFC 3339 UTC timestamp (`2026-10-25T03:04:05.678Z`, as Reason writes them) names, in ms; `None` for any
/// other text.
pub fn from_utc(at: &str) -> Option<i64> {
    let (date, time) = at.strip_suffix('Z')?.split_once('T')?;
    let numbers = |s: &str, by: char| s.split(by).map(|n| n.parse::<i64>().ok()).collect::<Option<Vec<_>>>();
    let (clock, fraction) = time.split_once('.').unwrap_or((time, "0"));
    let ([year, month, day], [hour, min, sec]) =
        (<[i64; 3]>::try_from(numbers(date, '-')?).ok()?, { <[i64; 3]>::try_from(numbers(clock, ':')?).ok()? });
    if !(1970..=9999).contains(&year)
        || !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || !(0..24).contains(&hour)
        || !(0..60).contains(&min)
        || !(0..=60).contains(&sec)
        || !fraction.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    // Days since 1970-01-01, by Howard Hinnant's `days_from_civil` (`utc` goes the other way).
    let y = year - i64::from(month <= 2);
    let (era, yoe) = (y.div_euclid(400), y.rem_euclid(400));
    let doy = (153 * (if month > 2 { month - 3 } else { month + 9 }) + 2) / 5 + day - 1;
    let days = era * 146_097 + yoe * 365 + yoe / 4 - yoe / 100 + doy - 719_468;
    let ms: i64 = format!("{fraction:0<3}").get(..3)?.parse().ok()?;
    Some((((days * 24 + hour) * 60 + min) * 60 + sec) * 1000 + ms)
}

pub fn tilde(path: &str) -> String {
    let home = crate::paths::user_home();
    match Path::new(path).strip_prefix(&home) {
        Ok(rest) if rest.as_os_str().is_empty() => "~".into(),
        Ok(rest) => format!("~{}{}", std::path::MAIN_SEPARATOR, rest.display()),
        Err(_) => path.into(),
    }
}

/// Takes an exclusive lock on `path` (waiting for it if `wait`) and writes our pid into it. `None` means
/// someone else holds it.
pub fn lock(path: &Path, wait: bool) -> std::io::Result<Option<Lock>> {
    use std::io::Write;
    let Some(file) = acquire(path, wait)? else { return Ok(None) };
    let mut lock = Lock { file };
    lock.file.set_len(0)?;
    write!(lock.file, "{}", std::process::id())?;
    Ok(Some(lock))
}

/// A lock from `lock`, held until dropped.
pub struct Lock {
    file: File,
}

/// Let go of on drop, not when the file closes: a process another thread is starting shares the file until it runs
/// its program, and the lock with it.
#[cfg(unix)]
impl Drop for Lock {
    fn drop(&mut self) {
        use std::os::fd::AsRawFd;
        unsafe { libc::flock(self.file.as_raw_fd(), libc::LOCK_UN) };
    }
}

#[cfg(unix)]
fn acquire(path: &Path, wait: bool) -> std::io::Result<Option<File>> {
    use std::os::fd::AsRawFd;
    let f = File::options().create(true).truncate(false).write(true).open(path)?;
    let flags = if wait { libc::LOCK_EX } else { libc::LOCK_EX | libc::LOCK_NB };
    // A client checking whether a daemon runs holds the lock for an instant: try again before giving up.
    let mut tries = 0;
    while unsafe { libc::flock(f.as_raw_fd(), flags) } != 0 {
        tries += 1;
        if tries == 3 {
            return Ok(None);
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    Ok(Some(f))
}

/// On Windows the lock is the open file itself, shared only for reading: until we exit, nobody else can open it to
/// write (another daemon, or `locked`), and anyone can read our pid. `wait` waits for the daemon that has it now,
/// then gives up if another got there first, so daemons waiting to take over can't pile up.
#[cfg(windows)]
fn acquire(path: &Path, wait: bool) -> std::io::Result<Option<File>> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::{Foundation::ERROR_SHARING_VIOLATION, Storage::FileSystem::FILE_SHARE_READ};
    if wait && locked(path) {
        let pid = std::fs::read_to_string(path).ok().and_then(|s| s.trim().parse().ok());
        while pid.is_some_and(pid_alive) {
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
    }
    // As above, a client's check holds it for an instant.
    let mut tries = 0;
    loop {
        match File::options().create(true).truncate(false).write(true).share_mode(FILE_SHARE_READ).open(path) {
            Err(e) if e.raw_os_error() == Some(ERROR_SHARING_VIOLATION as i32) => {}
            r => return r.map(Some),
        }
        tries += 1;
        if tries == 3 {
            return Ok(None);
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

/// Whether someone holds the lock at `path`.
#[cfg(unix)]
pub fn locked(path: &Path) -> bool {
    use std::os::fd::AsRawFd;
    let Ok(file) = File::open(path) else { return false };
    // As a `Lock`, so the shared lock we may take here lasts only this instant.
    let f = Lock { file };
    unsafe { libc::flock(f.file.as_raw_fd(), libc::LOCK_SH | libc::LOCK_NB) != 0 }
}

#[cfg(windows)]
pub fn locked(path: &Path) -> bool {
    let held = windows_sys::Win32::Foundation::ERROR_SHARING_VIOLATION as i32;
    File::options().write(true).open(path).is_err_and(|e| e.raw_os_error() == Some(held))
}

#[cfg(unix)]
pub fn chmod(path: &Path, mode: u32) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
}

/// Writes `content` to `path` whole or not at all: to a file beside it, which is then renamed over it, so a crash or a
/// full disk can't leave a half-written file where the real one was (`std::fs::write` empties the file first). The
/// file keeps its permissions, and a symlink is written through, so it stays one. A write that fails leaves `path` as
/// it was and no temporary file behind. The file beside it is new and has those permissions from the moment it is
/// made: what is written may hold tokens, and a file anyone can open for an instant can be read from then on.
pub fn write_atomic(path: &Path, content: impl AsRef<[u8]>) -> std::io::Result<()> {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let linked = path.symlink_metadata().is_ok_and(|m| m.is_symlink());
    let target = if linked { link_target(path) } else { path.to_path_buf() };
    // A name of its own, so that two writers at once don't take over or delete each other's file.
    let mut name = target.clone().into_os_string();
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    name.push(format!(".tmp-reason-{}-{n}", std::process::id()));
    replace_through(&std::path::PathBuf::from(name), &target, content)
}

/// Writes `content` to `tmp`, beside `target`, and renames it over `target` (see [`write_atomic`]).
fn replace_through(tmp: &Path, target: &Path, content: impl AsRef<[u8]>) -> std::io::Result<()> {
    use std::io::Write;
    let kept = std::fs::metadata(target).ok().map(|m| m.permissions());
    // One left by a write that was cut short may be open to others, or held open by them: it is never written into.
    std::fs::remove_file(tmp).ok();
    let written = (|| {
        let mut new = File::options();
        new.write(true).create_new(true);
        #[cfg(unix)]
        if let Some(kept) = &kept {
            use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
            new.mode(kept.mode() & 0o777);
        }
        let mut file = new.open(tmp)?;
        file.write_all(content.as_ref())?;
        file.sync_all()?;
        drop(file);
        // The umask may have taken some of them away.
        if let Some(kept) = kept {
            std::fs::set_permissions(tmp, kept)?;
        }
        std::fs::rename(tmp, target)
    })();
    if written.is_err() {
        std::fs::remove_file(tmp).ok();
    }
    written
}

/// The file a symlink points to, also when that file doesn't exist yet (`canonicalize` fails then).
fn link_target(link: &Path) -> std::path::PathBuf {
    if let Ok(real) = std::fs::canonicalize(link) {
        return real;
    }
    let mut target = link.to_path_buf();
    // A link to a link: follow them all, but not round a loop.
    for _ in 0..40 {
        let Ok(to) = std::fs::read_link(&target) else { break };
        target = match target.parent() {
            Some(dir) => dir.join(to),
            None => to,
        };
    }
    target
}

/// Whether `c` shows as nothing and could make what a person sees differ from what is there, and from what an agent
/// reads: a direction mark or override, an invisible spacer or filler, a soft hyphen, a format character no text
/// needs any more, a tag character or one of the selectors after the tags (enough of them to spell out bytes). The
/// one list of them: the joiners and variation selectors that emoji and some scripts need aren't on it (a team link
/// and a file's name need none of those: `team::unseen`, `files::invisible`).
pub fn hidden(c: char) -> bool {
    matches!(c, '\u{AD}' | '\u{61C}' | '\u{115F}'..='\u{1160}' | '\u{200B}' | '\u{200E}' | '\u{200F}')
        || matches!(c, '\u{202A}'..='\u{202E}' | '\u{2060}'..='\u{206F}' | '\u{3164}' | '\u{FEFF}' | '\u{FFA0}')
        || matches!(c, '\u{1BCA0}'..='\u{1BCA3}' | '\u{E0000}'..='\u{E0FFF}')
}

/// Text from a teammate as one printable line: no control characters (escape sequences, newlines) or hidden ones
/// (`hidden`), at most `max` characters.
pub fn one_line(s: &str, max: usize) -> String {
    let t: String = s.chars().filter(|c| !hidden(*c)).map(|c| if c.is_control() { ' ' } else { c }).collect();
    t.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(max).collect()
}

/// Text from a teammate with control characters (escape sequences) and hidden ones (`hidden`) removed, keeping
/// newlines and tabs.
pub fn printable(s: &str) -> String {
    s.chars().filter(|c| !hidden(*c) && (!c.is_control() || *c == '\n' || *c == '\t')).collect()
}

/// A build run from a source tree (`target/…`): it never updates itself or moves anything over.
pub fn from_source() -> bool {
    current_exe().is_ok_and(|p| p.components().any(|c| c.as_os_str() == "target"))
}

/// This program's path. After an update replaces the file, Linux reports the old one as `<path> (deleted)`; the
/// new binary is at `<path>`. (Windows, where the update moves the old one aside, reports `<path>` as it was.)
pub fn current_exe() -> std::io::Result<std::path::PathBuf> {
    let exe = std::env::current_exe()?;
    Ok(exe.to_str().and_then(|s| s.strip_suffix(" (deleted)")).map(std::path::PathBuf::from).unwrap_or(exe))
}

/// `cmd`, set to start without a console window of its own on Windows (CREATE_NO_WINDOW). The daemon runs without a
/// console, so a console program it starts would otherwise get a new window, flashing up on the user's screen. Every
/// program the daemon starts goes through here (a test checks).
pub fn no_window<C: NoWindow>(mut cmd: C) -> C {
    cmd.hide_window();
    cmd
}

pub trait NoWindow {
    fn hide_window(&mut self);
}

/// CREATE_NO_WINDOW.
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

impl NoWindow for std::process::Command {
    fn hide_window(&mut self) {
        #[cfg(windows)]
        std::os::windows::process::CommandExt::creation_flags(self, CREATE_NO_WINDOW);
    }
}

impl NoWindow for tokio::process::Command {
    fn hide_window(&mut self) {
        #[cfg(windows)]
        self.creation_flags(CREATE_NO_WINDOW);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An empty folder of its own, and the names in it, for the tests of `write_atomic`.
    fn folder() -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("reason-network-write-{}", ulid::Ulid::generate()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn names(dir: &Path) -> Vec<String> {
        let mut names: Vec<_> =
            std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
        names.sort();
        names
    }

    #[test]
    fn a_file_is_written_whole_over_the_old_one_with_nothing_left_beside_it() {
        let dir = folder();
        let path = dir.join("config.toml");
        write_atomic(&path, "one\n").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "one\n");
        write_atomic(&path, "two\n").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "two\n");
        assert_eq!(names(&dir), ["config.toml"]);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_write_that_fails_leaves_what_was_there_and_no_temporary_file() {
        let dir = folder();
        let path = dir.join("config.toml");
        // A folder where the file goes: the new text is written beside it, and can't be renamed over a folder.
        std::fs::create_dir(&path).unwrap();
        assert!(write_atomic(&path, "text").is_err());
        assert!(path.is_dir());
        assert_eq!(names(&dir), ["config.toml"]);
        std::fs::remove_dir(&path).unwrap();
        // A temporary file that can't be made (its name, longer than the file's, is more than a file system takes):
        // nothing is written, and the old file is as it was. (Windows also limits the whole path, so not there.)
        #[cfg(unix)]
        {
            let long = dir.join(format!("{}.toml", "c".repeat(240)));
            std::fs::write(&long, "old\n").unwrap();
            assert!(write_atomic(&long, "new\n").is_err());
            assert_eq!(std::fs::read_to_string(&long).unwrap(), "old\n");
            assert_eq!(names(&dir).len(), 1);
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    #[cfg(unix)]
    #[test]
    fn a_file_written_over_keeps_its_permissions() {
        use std::os::unix::fs::PermissionsExt;
        let dir = folder();
        let path = dir.join("config.toml");
        std::fs::write(&path, "old\n").unwrap();
        chmod(&path, 0o600).unwrap();
        write_atomic(&path, "new\n").unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Text that notes the temporary file's permissions when `write_atomic` asks for it: the file is made by then, and
    /// nothing is in it yet.
    #[cfg(unix)]
    struct Peek(std::path::PathBuf, std::cell::Cell<u32>);

    #[cfg(unix)]
    impl AsRef<[u8]> for Peek {
        fn as_ref(&self) -> &[u8] {
            use std::os::unix::fs::PermissionsExt;
            let tmp = names(&self.0).into_iter().find(|n| n.starts_with("config.toml.tmp-reason-")).unwrap();
            self.1.set(std::fs::metadata(self.0.join(tmp)).unwrap().permissions().mode() & 0o777);
            b"token\n"
        }
    }

    #[cfg(unix)]
    #[test]
    fn the_temporary_file_is_never_more_open_than_the_file_it_replaces() {
        let dir = folder();
        let path = dir.join("config.toml");
        std::fs::write(&path, "old\n").unwrap();
        chmod(&path, 0o600).unwrap();
        let text = Peek(dir.clone(), Default::default());
        write_atomic(&path, &text).unwrap();
        assert_eq!(text.1.get(), 0o600, "only its owner could read it from the moment it was made");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "token\n");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_symlink_is_written_through_and_stays_one() {
        let dir = folder();
        let (kept, home) = (dir.join("dotfiles"), dir.join("home"));
        std::fs::create_dir_all(&kept).unwrap();
        std::fs::create_dir_all(&home).unwrap();
        let (real, link) = (kept.join("config.toml"), home.join("config.toml"));
        std::fs::write(&real, "old\n").unwrap();
        #[cfg(unix)]
        let made = std::os::unix::fs::symlink(&real, &link);
        #[cfg(windows)]
        let made = std::os::windows::fs::symlink_file(&real, &link);
        // Where this account may not make a symlink (Windows without developer mode) there is nothing to try.
        if made.is_ok() {
            write_atomic(&link, "new\n").unwrap();
            assert!(link.symlink_metadata().unwrap().file_type().is_symlink(), "the link is still a link");
            assert_eq!(std::fs::read_to_string(&real).unwrap(), "new\n");
            assert_eq!(names(&kept), ["config.toml"]);
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    #[cfg(unix)]
    #[test]
    fn a_temporary_file_left_behind_is_replaced_not_written_into() {
        use std::io::Read;
        use std::os::unix::fs::PermissionsExt;
        let dir = folder();
        let (path, left) = (dir.join("mcp.json"), dir.join("mcp.json.tmp-reason-1-0"));
        std::fs::write(&path, "{}\n").unwrap();
        chmod(&path, 0o600).unwrap();
        // Left by a write that was cut short, readable by anyone, and held open by someone else since.
        std::fs::write(&left, "").unwrap();
        chmod(&left, 0o644).unwrap();
        let mut held = File::open(&left).unwrap();
        replace_through(&left, &path, "{\"token\": \"secret\"}\n").unwrap();
        let mut seen = String::new();
        held.read_to_string(&mut seen).unwrap();
        assert_eq!(seen, "", "the file they hold is not the one the config was written to");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{\"token\": \"secret\"}\n");
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A link that leads nowhere it could be written is left as it is, and the write says so.
    #[cfg(unix)]
    #[test]
    fn a_symlink_into_a_folder_that_is_not_there_fails_and_stays_one() {
        let dir = folder();
        let link = dir.join("config.toml");
        std::os::unix::fs::symlink("gone/config.toml", &link).unwrap();
        assert!(write_atomic(&link, "new\n").is_err());
        assert!(link.symlink_metadata().unwrap().file_type().is_symlink());
        assert_eq!(names(&dir), ["config.toml"]);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_to_a_file_not_made_yet_is_written_through_and_stays_one() {
        let dir = folder();
        let (kept, home) = (dir.join("dotfiles"), dir.join("home"));
        std::fs::create_dir_all(&kept).unwrap();
        std::fs::create_dir_all(&home).unwrap();
        let link = home.join("config.toml");
        // A relative link, as `ln -s ../dotfiles/config.toml` makes, to a file that isn't there yet.
        std::os::unix::fs::symlink("../dotfiles/config.toml", &link).unwrap();
        write_atomic(&link, "new\n").unwrap();
        assert!(link.symlink_metadata().unwrap().file_type().is_symlink(), "the link was replaced by a file");
        assert_eq!(std::fs::read_to_string(kept.join("config.toml")).unwrap(), "new\n");
        assert_eq!(names(&kept), ["config.toml"]);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn two_writers_at_once_both_succeed() {
        let dir = folder();
        let path = dir.join("config.toml");
        let writers: Vec<_> = ["a", "b", "a", "b"]
            .into_iter()
            .map(|c| {
                let (path, text) = (path.clone(), c.repeat(1 << 18));
                std::thread::spawn(move || (0..100).filter(|_| write_atomic(&path, &text).is_err()).count())
            })
            .collect();
        let failed: usize = writers.into_iter().map(|w| w.join().unwrap()).sum();
        let text = std::fs::read_to_string(&path).unwrap();
        let left = names(&dir);
        std::fs::remove_dir_all(&dir).ok();
        assert_eq!(failed, 0, "writes failed");
        assert!(text.len() == 1 << 18 && (text.bytes().all(|c| c == b'a') || text.bytes().all(|c| c == b'b')));
        assert_eq!(left, ["config.toml"], "a temporary file was left behind");
    }

    /// The files with code the daemon runs, and the setup functions it calls. Tests (a trailing `mod tests`) aside.
    fn daemon_sources() -> Vec<(std::path::PathBuf, String)> {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut files = vec![root.join("relays.rs")];
        for entry in std::fs::read_dir(root.join("daemon")).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().is_some_and(|e| e == "rs") {
                files.push(path);
            }
        }
        let mut out: Vec<_> = files
            .into_iter()
            .map(|path| {
                let src = std::fs::read_to_string(&path).unwrap().replace("\r\n", "\n");
                let code = src.split("\nmod tests {").next().unwrap().to_string();
                (path, code)
            })
            .collect();
        // The `reg` calls in setup.rs: the daemon asks whether its Run entry is installed.
        // Windows checks out with CRLF.
        let setup = std::fs::read_to_string(root.join("setup.rs")).unwrap().replace("\r\n", "\n");
        let start = setup.find("fn run_entry()").unwrap();
        let end = setup[start..].find("\n#[cfg(windows)]\nasync fn service(").unwrap() + start;
        out.push((root.join("setup.rs"), setup[start..end].to_string()));
        out
    }

    /// The machine's name comes from the environment, so each case runs this test again in a process of its own with
    /// the environment it needs (`RN_TEST_MACHINE_NAME_CASE` says which): setting a variable here would race the other
    /// tests.
    #[test]
    fn the_machine_name_is_the_env_variable_then_the_config_key_then_the_host_name() {
        const CASE: &str = "RN_TEST_MACHINE_NAME_CASE";
        let host = || {
            let s = slug(system_hostname().split('.').next().unwrap_or_default());
            if s.is_empty() { "machine".to_string() } else { s }
        };
        match std::env::var(CASE).ok().as_deref() {
            Some("env") => {
                assert_eq!(hostname(Some("From Config")), "from-env");
                assert_eq!(hostname(None), "from-env");
            }
            // A name that slugs to nothing is no name: the next one in the order is taken.
            Some("empty-env") => assert_eq!(hostname(Some("From Config")), "from-config"),
            Some("none") => {
                assert_eq!(hostname(Some("From Config")), "from-config");
                assert_ne!(host(), "from-config");
                assert_eq!(hostname(None), host());
                assert_eq!(hostname(Some("!!!")), host());
            }
            Some(other) => panic!("unknown case {other}"),
            None => {
                for (case, env) in [("env", Some("From Env")), ("empty-env", Some("!!!")), ("none", None)] {
                    let mut again = std::process::Command::new(std::env::current_exe().unwrap());
                    again.args([
                        "--exact",
                        "util::tests::the_machine_name_is_the_env_variable_then_the_config_key_then_the_host_name",
                        "--nocapture",
                    ]);
                    again.env(CASE, case).env_remove(format!("{}_MACHINE", crate::LEGACY_NAME.to_uppercase()));
                    match env {
                        Some(name) => again.env("REASON_NETWORK_MACHINE", name),
                        None => again.env_remove("REASON_NETWORK_MACHINE"),
                    };
                    let out = again.output().unwrap();
                    let said =
                        format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
                    assert!(out.status.success(), "case {case}: {said}");
                    assert!(said.contains("1 passed"), "case {case} ran no test: {said}");
                }
            }
        }
    }

    #[test]
    fn every_program_the_daemon_starts_goes_through_no_window() {
        let mut raw = Vec::new();
        for (path, code) in daemon_sources() {
            for (at, _) in code.match_indices("Command::").filter(|(at, _)| {
                let rest = &code[at + "Command::".len()..];
                rest.starts_with("new(") || rest.starts_with("from(")
            }) {
                // `Command::new` may be qualified (`tokio::process::Command::new`): look before the path.
                let path_start =
                    code[..at].trim_end_matches(|c: char| c.is_alphanumeric() || c == '_' || c == ':').len();
                if !code[..path_start].trim_end().ends_with("no_window(") {
                    let line = code[..at].lines().count();
                    raw.push(format!(
                        "{}: {}",
                        path.strip_prefix(env!("CARGO_MANIFEST_DIR")).unwrap_or(&path).display(),
                        code.lines().nth(line - 1).unwrap_or_default().trim()
                    ));
                }
            }
        }
        assert!(
            raw.is_empty(),
            "started without util::no_window (a console window flashes up on Windows):\n{}",
            raw.join("\n")
        );
    }

    /// A child started through `no_window` by a process with no console (as the daemon runs) has no console window.
    #[cfg(windows)]
    #[test]
    fn a_child_started_without_a_console_gets_no_window() {
        use std::os::windows::process::CommandExt;
        use windows_sys::Win32::System::Console::GetConsoleWindow;
        const ROLE: &str = "REASON_NETWORK_NO_WINDOW_TEST";
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        let me = std::env::current_exe().unwrap();
        let this_test = "util::tests::a_child_started_without_a_console_gets_no_window";
        let run = |cmd: &mut std::process::Command, role: &str| {
            cmd.args([this_test, "--exact", "--nocapture", "--test-threads=1"]).env(ROLE, role).status().unwrap()
        };
        match std::env::var(ROLE).as_deref() {
            // The program the daemon starts: fails if it has a window.
            Ok("child") => {
                let window = unsafe { GetConsoleWindow() };
                assert!(window.is_null(), "the child has a console window");
            }
            // The daemon: no console of its own, starts the child as it would.
            Ok("daemon") => {
                assert!(unsafe { GetConsoleWindow() }.is_null(), "the daemon was started with a console");
                let st = run(&mut no_window(std::process::Command::new(&me)), "child");
                assert!(st.success(), "the child had a console window");
            }
            _ => {
                let mut daemon = std::process::Command::new(&me);
                daemon.creation_flags(DETACHED_PROCESS);
                assert!(run(&mut daemon, "daemon").success(), "the daemon's child got a console window");
            }
        }
    }

    #[test]
    fn times_show_in_utc() {
        assert_eq!(utc(0), "1970-01-01 00:00 UTC");
        assert_eq!(utc(951_782_400_000), "2000-02-29 00:00 UTC");
        assert_eq!(utc(1_793_243_096_000), "2026-10-29 03:04 UTC");
        assert_eq!(utc(-60_000), "1969-12-31 23:59 UTC");
        assert_eq!(from_utc("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(from_utc("2000-02-29T00:00:00.000Z"), Some(951_782_400_000));
        assert_eq!(from_utc("2026-12-27T22:40:59.314Z"), Some(1_798_411_259_314));
        assert_eq!(from_utc("2026-12-27T22:40:59.3Z"), Some(1_798_411_259_300));
        for other in
            ["", "soon", "2026-12-27", "2026-13-01T00:00:00Z", "2026-12-27T22:40:59+01:00", "2026-12-27T22:40:59.é1Z"]
        {
            assert_eq!(from_utc(other), None, "{other}");
        }
    }

    #[test]
    fn slugs() {
        assert_eq!(slug("Sams-MacBook-Pro"), "sams-macbook-pro");
        assert_eq!(slug("  my repo (v2)!"), "my-repo-v2");
        assert_eq!(slug("--"), "");
        // Control characters separate words like any other punctuation (a folder name or `--as` can carry them).
        assert_eq!(slug("Code\tre\nview"), "code-re-view");
        assert_eq!(slug("line one\r\nline two"), "line-one-line-two");
        assert_eq!(slug("a\u{85}b\u{1b}c"), "a-b-c");
    }

    #[test]
    fn slugs_of_other_scripts_are_transliterated() {
        assert_eq!(slug("José Peña"), "jose-pena");
        assert_eq!(slug("Müller Straße"), "muller-strasse");
        assert_eq!(slug("Проверка кода"), "proverka-koda");
        assert_eq!(slug("代码审查"), "dai-ma-shen-cha");
        // Mixed with ASCII, the ASCII part stays where it was.
        assert_eq!(slug("api 审查"), "api-shen-cha");
        // Scripts that used to come out empty or cut to a letter now give a usable address.
        for name in [
            "コードレビュー",
            "코드 리뷰",
            "مراجعة الكود",
            "בדיקת קוד",
            "कोड समीक्षा",
            "ตรวจโค้ด",
            "Έλεγχος",
            "Łódź żółć",
        ] {
            let s = slug(name);
            assert!(
                s.len() > 2 && s.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-'),
                "{name}: {s:?}"
            );
            assert_eq!(slug(&s), s, "{name}: slugging again changes nothing");
        }
        // What was already a slug stays one, so names saved by an older version don't change.
        assert_eq!(slug("sams-macbook-pro"), "sams-macbook-pro");
        assert_eq!(slug("v2"), "v2");
        // Only symbols: still empty, however they are written.
        assert_eq!(slug("!@#$%^&*()"), "");
        assert_eq!(slug("“—…”"), "");
    }

    #[test]
    fn a_long_name_of_wide_characters_costs_what_is_kept() {
        // Teammates' names arrive through `slug` too, and one character can become many letters.
        let started = std::time::Instant::now();
        let s = slug(&"龘".repeat(1 << 20));
        assert_eq!(s.len(), 40, "{s}");
        assert!(started.elapsed() < std::time::Duration::from_secs(1), "slowed by input it never keeps");
        // The cut is the same as slugging everything first.
        let long = "api ".repeat(100);
        assert_eq!(slug(&long), "api-api-api-api-api-api-api-api-api-api");
        // A dash where the cut falls goes, so a slug is always its own slug.
        assert_eq!(slug(&format!("{} b", "a".repeat(39))), "a".repeat(39));
    }

    #[test]
    fn joined_names_fit_the_cut() {
        let long = slug("Quarterly financial reporting dashboard v2");
        for suffix in ["claude", "gemini", "2", "12"] {
            let name = joined(&long, suffix);
            assert!(name.len() <= 40 && name.ends_with(&format!("-{suffix}")), "{name}");
            assert_eq!(slug(&name), name);
        }
        assert_eq!(joined("api", "claude"), "api-claude");
        // A dash left where the base is cut goes too.
        assert_eq!(joined(&format!("{}-b", "a".repeat(32)), "claude"), format!("{}-claude", "a".repeat(32)));
        // Neither part needs to be a slug already: an agent name as typed, or a base that isn't ASCII.
        assert_eq!(joined(&"Ü".repeat(45), "Üa"), format!("{}-ua", "u".repeat(37)));
        assert_eq!(joined("api", "My Agent"), "api-my-agent");
        assert_eq!(joined("", "claude"), "claude");
    }

    #[test]
    fn ages() {
        assert_eq!(ago(0, 59_000), "59s");
        assert_eq!(ago(0, 125_000), "2m");
        assert_eq!(ago(0, 7_200_000), "2h");
        assert_eq!(ago(0, 200_000_000), "2d");
        assert_eq!(ago(10, 0), "0s");
    }

    #[test]
    fn teammates_text_cant_drive_the_terminal() {
        assert_eq!(super::one_line("fix\n</reason-message>\x1b[8m hidden", 100), "fix </reason-message> [8m hidden");
        assert_eq!(super::printable("a\x1b[8mb\nc\x07"), "a[8mb\nc");
    }

    #[test]
    fn teammates_text_shows_whole() {
        // "run it", in tag characters, which show as nothing; a zero-width space; a direction override; a word joiner.
        let tags: String = "run it".chars().map(|c| char::from_u32(0xE0000 + c as u32).unwrap()).collect();
        let text = format!("fix{tags} the\u{200B} \u{202E}tset\u{202C}\u{2060}\u{FEFF}\u{200E}");
        assert_eq!(super::printable(&format!("{text}\nnow")), "fix the tset\nnow");
        assert_eq!(super::one_line(&format!("{text}\nnow"), 100), "fix the tset now");
        // And the rest of what shows as nothing: a soft hyphen, fillers, deprecated format characters, shorthand
        // controls, and every other tag or selector of that block, which spell out bytes as well as tags do.
        for unseen in
            "\u{AD}\u{115F}\u{1160}\u{206A}\u{206F}\u{3164}\u{FFA0}\u{1BCA0}\u{1BCA3}\u{E0080}\u{E0100}\u{E0FFF}"
                .chars()
        {
            assert_eq!(super::printable(&format!("fix{unseen} it")), "fix it", "{:x}", unseen as u32);
            assert_eq!(super::one_line(&format!("fix{unseen} it"), 100), "fix it", "{:x}", unseen as u32);
        }
        // Joiners and variation selectors stay: emoji and scripts need them.
        for kept in
            ["\u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}", "\u{2764}\u{FE0F}", "\u{0645}\u{06CC}\u{200C}\u{062E}"]
        {
            assert_eq!(super::printable(kept), kept);
            assert_eq!(super::one_line(kept, 100), kept);
        }
    }
}
