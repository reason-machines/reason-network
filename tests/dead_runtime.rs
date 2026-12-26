//! A daemon whose runtime can't wait for I/O exits instead of staying up dead, and the next one starts. Any other
//! command says so and exits instead of waiting for good.
#![cfg(target_os = "linux")]
use std::{
    io::{BufRead, BufReader, Read},
    os::unix::process::CommandExt,
    path::Path,
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

/// The binary, keeping its state in `home` and starting no service, updater, tray or mDNS.
fn reason_network(home: &Path) -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_reason-network"));
    c.env("HOME", home)
        .env("REASON_NETWORK_HOME", home)
        .env("REASON_NETWORK_NO_UPDATE", "1")
        .env("REASON_NETWORK_NO_TRAY", "1")
        .env("REASON_NETWORK_NO_MDNS", "1")
        .env("REASON_NETWORK_NO_SERVICE", "1");
    c
}

/// In the process `cmd` starts, `epoll_wait` fails with ENOSYS, as it did under PRoot on Android: a seccomp filter,
/// which a process may put on itself and the program it then runs keeps.
fn without_epoll_wait(cmd: &mut Command) {
    use libc::{BPF_ABS, BPF_JEQ, BPF_JMP, BPF_K, BPF_LD, BPF_RET, BPF_W, sock_filter, sock_fprog};
    let step = |code: u32, jf: u8, k: u32| sock_filter { code: code as u16, jt: 0, jf, k };
    // The system call's number; for each of these, ENOSYS; for any other, as ever.
    let mut filter = vec![step(BPF_LD | BPF_W | BPF_ABS, 0, 0)];
    let waits = [
        #[cfg(target_arch = "x86_64")]
        libc::SYS_epoll_wait,
        libc::SYS_epoll_pwait,
        libc::SYS_epoll_pwait2,
    ];
    for call in waits {
        filter.push(step(BPF_JMP | BPF_JEQ | BPF_K, 1, call as u32));
        filter.push(step(BPF_RET | BPF_K, 0, libc::SECCOMP_RET_ERRNO | libc::ENOSYS as u32));
    }
    filter.push(step(BPF_RET | BPF_K, 0, libc::SECCOMP_RET_ALLOW));
    // SAFETY: only system calls between fork and exec, on memory made before.
    unsafe {
        cmd.pre_exec(move || {
            let program = sock_fprog { len: filter.len() as u16, filter: filter.as_ptr().cast_mut() };
            if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0
                || libc::prctl(libc::PR_SET_SECCOMP, libc::SECCOMP_MODE_FILTER, &program) != 0
            {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        })
    };
}

/// A daemon in `home`, once it listens (or has ended), what it logged until then, and the rest of its log.
fn daemon(home: &Path) -> (Child, String, impl BufRead) {
    let mut daemon = reason_network(home).arg("daemon").stdout(Stdio::null()).stderr(Stdio::piped()).spawn().unwrap();
    let mut log = BufReader::new(daemon.stderr.take().unwrap());
    let mut line = String::new();
    while !line.contains("listening on") && log.read_line(&mut line).unwrap() > 0 {}
    (daemon, line, log)
}

#[test]
fn a_daemon_that_cant_wait_for_io_exits_and_the_next_one_starts() {
    let home = std::env::temp_dir().join(format!("rn-dead-runtime-{}", std::process::id()));
    std::fs::create_dir_all(&home).unwrap();
    let mut dead = reason_network(&home);
    without_epoll_wait(dead.arg("daemon").stdout(Stdio::null()).stderr(Stdio::piped()));
    let mut dead = dead.spawn().expect("a seccomp filter can be put on the daemon here");
    let begun = Instant::now();
    while dead.try_wait().unwrap().is_none() && begun.elapsed() < Duration::from_secs(30) {
        std::thread::sleep(Duration::from_millis(20));
    }
    let still_up = dead.try_wait().unwrap().is_none();
    let _ = dead.kill();
    let status = dead.wait().unwrap();
    let mut said = String::new();
    dead.stderr.take().unwrap().read_to_string(&mut said).unwrap();
    assert!(!still_up, "the daemon stayed up, serving nobody:\n{said}");
    assert_eq!(status.code(), Some(101), "{status}\n{said}");
    assert!(said.contains("unexpected error when polling the I/O driver"), "{said}");
    let exiting: Vec<&str> = said.lines().filter(|l| l.contains("the runtime lost a worker thread")).collect();
    assert!(exiting.len() == 1 && exiting[0].starts_with('['), "{said}");

    // Nothing of it is in the way of the next daemon.
    let (mut next, line, _log) = daemon(&home);
    let who = reason_network(&home).arg("who").output().unwrap();
    let _ = next.kill();
    let _ = next.wait();
    let _ = std::fs::remove_dir_all(&home);
    assert!(line.contains("listening on"), "{line}");
    assert!(who.status.success(), "{}", String::from_utf8_lossy(&who.stderr));
}

#[test]
fn a_command_that_cant_wait_for_io_says_so_and_exits() {
    let home = std::env::temp_dir().join(format!("rn-dead-command-{}", std::process::id()));
    std::fs::create_dir_all(&home).unwrap();
    // They all have a daemon to talk to: what is broken is their own.
    let (mut serving, line, _log) = daemon(&home);
    let commands: [(&[&str], i32); 9] = [
        (&["who"], 1),
        (&["send", "--from", "me/terminal", "someone/there", "hello"], 1),
        (&["team", "--json"], 1),
        (&["listen", "--wait", "60"], 1),
        (&["listen", "--exec", "cat"], 1),
        (&["mcp"], 1),
        (&["bridge"], 1),
        // A hook never fails its agent.
        (&["hook", "claude-code", "session-start", "--session", "s"], 0),
        // This one waits for nothing, and says what it always did.
        (&["approve"], 1),
    ];
    let mut ended = Vec::new();
    for (args, code) in commands {
        let mut cmd = reason_network(&home);
        without_epoll_wait(cmd.args(args).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()));
        let mut cmd = cmd.spawn().unwrap();
        // Open for as long as it runs, as an agent keeps it.
        let _stdin = cmd.stdin.take();
        let begun = Instant::now();
        while cmd.try_wait().unwrap().is_none() && begun.elapsed() < Duration::from_secs(30) {
            std::thread::sleep(Duration::from_millis(20));
        }
        let still_up = cmd.try_wait().unwrap().is_none();
        let _ = cmd.kill();
        ended.push((args, code, still_up, cmd.wait_with_output().unwrap()));
    }
    let _ = serving.kill();
    let _ = serving.wait();
    let _ = std::fs::remove_dir_all(&home);
    assert!(line.contains("listening on"), "{line}");
    for (args, code, still_up, out) in ended {
        let (stdout, stderr) = (String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
        assert!(!still_up, "{args:?} waited for good:\n{stderr}");
        assert_eq!(out.status.code(), Some(code), "{args:?}: {}\n{stderr}", out.status);
        let died = "this can't finish, as its runtime died: unexpected error when polling the I/O driver";
        match args[0] {
            "approve" => assert_eq!(stderr, "Error: give message ids, or --all\n"),
            "team" => assert!(stdout.starts_with("{\"error\":") && stdout.contains(died), "{stdout}{stderr}"),
            _ => {
                assert!(
                    stderr.starts_with(&format!("Error: {died}")) && stderr.lines().count() == 1,
                    "{args:?}: {stderr}"
                )
            }
        }
    }
}
