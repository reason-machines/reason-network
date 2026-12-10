//! The runtime the commands run on, and the daemon's exit when it dies.
//!
//! tokio catches a panic in a task: the task ends and everything else runs on. It doesn't catch one in the runtime
//! itself. When the I/O driver panics (a poll that fails: `epoll_wait` gave ENOSYS under PRoot on Android), the
//! worker thread that was waiting in it is gone for good, with the tasks it held, and nothing wakes the others. The
//! process stays up, holds the daemon's lock and answers nobody. A daemon exits instead, so the service manager or the
//! next client starts a new one.

use std::cell::Cell;

/// What the daemon exits with then: what a Rust program that panicked ends with.
const DIED: i32 = 101;

thread_local! {
    /// Whether this thread is a worker waiting in the runtime's driver: no task runs on it there, and a panic there
    /// is one tokio doesn't catch.
    static IDLE: Cell<bool> = const { Cell::new(false) };
}

/// The runtime `#[tokio::main]` builds, with each worker noting when it is idle.
pub fn build() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .on_thread_park(|| IDLE.set(true))
        .on_thread_unpark(|| IDLE.set(false))
        .build()
        .expect("Failed building the Runtime")
}

/// From here on, a panic on an idle worker ends the process, once it has been shown as any panic is. Every other
/// panic is left as it was.
pub fn exit_when_it_dies() {
    let shown = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        shown(info);
        if IDLE.get() {
            super::log(
                "the runtime lost a worker thread to the panic above and can't recover: exiting, so a new daemon starts",
            );
            std::process::exit(DIED);
        }
    }));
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
            build().block_on(async {
                exit_when_it_dies();
                daemon().await
            });
            std::process::exit(0);
        }
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", &format!("daemon::runtime::tests::{name}"), "--nocapture"])
            .env(CHILD, "1")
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

    /// What happens under PRoot, made here by putting another file where the runtime's epoll descriptor was: the
    /// next `epoll_wait` fails.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_poll_that_fails_in_the_io_driver_ends_the_daemon() {
        let (code, said) = in_a_daemon("a_poll_that_fails_in_the_io_driver_ends_the_daemon", || async {
            use std::os::fd::AsRawFd;
            // Until a worker waits in the driver.
            tokio::time::sleep(Duration::from_millis(100)).await;
            let null = std::fs::File::open("/dev/null").unwrap();
            let mut replaced = 0;
            for fd in std::fs::read_dir("/proc/self/fd").unwrap().flatten() {
                if std::fs::read_link(fd.path()).is_ok_and(|to| to.as_os_str() == "anon_inode:[eventpoll]") {
                    let fd = fd.file_name().to_str().unwrap().parse().unwrap();
                    // SAFETY: both are open descriptors of this process, which ends here.
                    assert_eq!(unsafe { libc::dup2(null.as_raw_fd(), fd) }, fd);
                    replaced += 1;
                }
            }
            assert!(replaced > 0, "no epoll descriptor found");
            // A new timer wakes the worker that waits in the driver, and its next wait fails.
            tokio::time::sleep(Duration::from_secs(5)).await;
            println!("still running");
        });
        assert_eq!(code, Some(DIED), "{said}");
        assert!(said.contains("unexpected error when polling the I/O driver") && said.contains(EXITING), "{said}");
        assert!(!said.contains("still running"), "{said}");
    }
}
