//! The runtime the commands run on, and their exit when it dies.
//!
//! tokio catches a panic in a task: the task ends and everything else runs on. It doesn't catch one in the runtime
//! itself. When the I/O driver panics (a poll that fails: `epoll_wait` gave ENOSYS under PRoot on Android), the
//! worker thread that was waiting in it is gone for good, with the tasks it held, and nothing wakes the others. A
//! daemon would stay up, hold its lock and answer nobody: it exits instead, so the service manager or the next client
//! starts a new one. Any other command would wait for good: it exits too.

use std::cell::Cell;

/// What the daemon exits with then: what a Rust program that panicked ends with.
pub const DIED: i32 = 101;

thread_local! {
    /// Whether this thread is a worker waiting in the runtime's driver: no task runs on it there, and a panic there
    /// is one tokio doesn't catch.
    static IDLE: Cell<bool> = const { Cell::new(false) };
}

/// The runtime `#[tokio::main]` builds, which also ends the process with `code` when it loses a worker, once the panic
/// has been shown as any panic is. That is set up before the runtime is built: its workers wait in the driver from
/// their first moment.
pub fn build(code: i32) -> tokio::runtime::Runtime {
    let mut runtime = tokio::runtime::Builder::new_multi_thread();
    runtime.enable_all();
    let shown = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        shown(info);
        if IDLE.get() {
            let lost = "the runtime lost a worker thread to the panic above and can't recover";
            match code {
                DIED => super::log(&format!("{lost}: exiting, so a new daemon starts")),
                _ => eprintln!("Error: {lost}"),
            }
            std::process::exit(code);
        }
    }));
    runtime.on_thread_park(|| IDLE.set(true)).on_thread_unpark(|| IDLE.set(false));
    runtime.build().expect("Failed building the Runtime")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        future::Future,
        pin::Pin,
        process::{Command, Stdio},
        sync::Arc,
        task::{Context, Poll, Wake, Waker},
        time::{Duration, Instant},
    };

    const CHILD: &str = "REASON_NETWORK_RUNTIME_TEST_CHILD";
    const EXITING: &str = "the runtime lost a worker thread to the panic above";

    /// Runs the test `name` again in a process of its own, where `daemon` runs on the daemon's runtime. What that
    /// process exited with and what it wrote; a process still there after a minute is stopped, and has no exit code.
    fn in_a_daemon<F: Future<Output = ()>>(name: &str, daemon: impl FnOnce() -> F) -> (Option<i32>, String) {
        if std::env::var_os(CHILD).is_some() {
            build(DIED).block_on(daemon());
            std::process::exit(0);
        }
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", &format!("daemon::runtime::tests::{name}"), "--nocapture"])
            .env(CHILD, "1")
            // A daemon that restarts removes its socket: never the one of whoever runs the tests.
            .env("REASON_NETWORK_HOME", std::env::temp_dir().join(format!("rn-{}", std::process::id())))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let begun = Instant::now();
        while child.try_wait().unwrap().is_none() && begun.elapsed() < Duration::from_secs(60) {
            std::thread::sleep(Duration::from_millis(20));
        }
        let _ = child.kill();
        let out = child.wait_with_output().unwrap();
        (out.status.code(), format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr)))
    }

    /// A waker that panics where it is woken.
    struct Panics;

    impl Wake for Panics {
        fn wake(self: Arc<Self>) {
            panic!("woken");
        }
    }

    /// Polls a timer once, so that the runtime's driver wakes `Panics` when the time is up.
    struct WokenByTheDriver(Pin<Box<tokio::time::Sleep>>);

    impl Future for WokenByTheDriver {
        type Output = ();

        fn poll(mut self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<()> {
            let _ = self.0.as_mut().poll(&mut Context::from_waker(&Waker::from(Arc::new(Panics))));
            Poll::Pending
        }
    }

    #[test]
    fn a_panic_in_a_task_leaves_the_daemon_running() {
        let (code, said) = in_a_daemon("a_panic_in_a_task_leaves_the_daemon_running", || async {
            assert!(tokio::spawn(async { panic!("in a task") }).await.unwrap_err().is_panic());
            assert!(tokio::task::spawn_blocking(|| panic!("in a blocking call")).await.unwrap_err().is_panic());
            // The workers have gone idle and come back in between, and still run tasks and timers.
            tokio::time::sleep(Duration::from_millis(100)).await;
            assert!(tokio::spawn(async { panic!("in a later task") }).await.unwrap_err().is_panic());
            tokio::spawn(tokio::time::sleep(Duration::from_millis(100))).await.unwrap();
            println!("still running");
        });
        assert_eq!(code, Some(0), "{said}");
        assert!(
            said.contains("in a later task") && said.contains("still running") && !said.contains(EXITING),
            "{said}"
        );
    }

    #[test]
    fn a_panic_in_the_runtimes_driver_ends_the_daemon() {
        let (code, said) = in_a_daemon("a_panic_in_the_runtimes_driver_ends_the_daemon", || async {
            tokio::spawn(WokenByTheDriver(Box::pin(tokio::time::sleep(Duration::from_millis(100)))));
            tokio::time::sleep(Duration::from_secs(5)).await;
            println!("still running");
        });
        assert_eq!(code, Some(DIED), "{said}");
        let exiting: Vec<&str> = said.lines().filter(|l| l.contains(EXITING)).collect();
        assert!(said.contains("woken") && exiting.len() == 1 && exiting[0].starts_with('['), "{said}");
        assert!(!said.contains("still running"), "{said}");
    }

    #[cfg(unix)]
    #[test]
    fn a_restart_lets_a_slow_reply_out_first() {
        use std::{io::Write, os::fd::OwnedFd, os::unix::net::UnixStream};
        let (code, said) = in_a_daemon("a_restart_lets_a_slow_reply_out_first", || async {
            let d = Arc::new(super::super::test_daemon(Default::default()));
            let (mut client, server) = UnixStream::pair().unwrap();
            server.set_nonblocking(true).unwrap();
            tokio::spawn(d.clone().serve(tokio::net::UnixStream::from_std(server).unwrap()));
            // Read by a process that outlives this one, which exits as soon as the reply is written: nobody waits for it.
            #[allow(clippy::zombie_processes)]
            let _reader = Command::new("cat").stdin(OwnedFd::from(client.try_clone().unwrap())).spawn().unwrap();
            // An invite waits for the network's lock, so its reply is still owed when the restart is asked for.
            let busy = d.net_lock.lock().await;
            client.write_all(b"{\"id\":1,\"op\":\"invite\"}\n").unwrap();
            while Arc::strong_count(&d.replies) == 1 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            d.restart_soon();
            tokio::time::sleep(Duration::from_millis(400)).await;
            drop(busy);
            tokio::time::sleep(Duration::from_secs(10)).await;
            println!("still running");
        });
        assert_eq!(code, Some(0), "{said}");
        assert!(said.contains("\"id\":1") && !said.contains("still running"), "{said}");
    }
}
