//! The runtime the commands run on, and how each ends when it dies.
//!
//! tokio catches a panic in a task: the task ends and everything else runs on. It doesn't catch one in the runtime
//! itself. When the I/O driver panics (a poll that fails: `epoll_wait` gave ENOSYS under PRoot on Android), the
//! worker thread that was waiting in it is gone for good, with the tasks it held, and nothing wakes the others. A
//! daemon stays up then, holds its lock and answers nobody, so it exits instead, and the service manager or the next
//! client starts a new one. Any other command waits for good, so it says so and exits, but only once it does wait:
//! what needs no I/O (`setup`, `endpoint`) still finishes.

use std::{
    cell::Cell,
    future::{Future, poll_fn},
    panic::PanicHookInfo,
    pin::pin,
    sync::{Condvar, Mutex},
};
use tokio::runtime::Runtime;

/// What the daemon exits with then: what a Rust program that panicked ends with.
const DIED: i32 = 101;

thread_local! {
    /// Whether this thread is a worker waiting in the runtime's driver: no task runs on it there, and a panic there
    /// is one tokio doesn't catch.
    static IDLE: Cell<bool> = const { Cell::new(false) };
}

/// What the main thread is doing with a command other than the daemon.
#[derive(Clone, Copy, PartialEq)]
enum Main {
    Running,
    /// Waiting for the runtime to wake it.
    Waiting,
    Done,
}

static MAIN: Mutex<Main> = Mutex::new(Main::Running);
static MOVED: Condvar = Condvar::new();

fn main_is(now: Main) {
    *MAIN.lock().unwrap() = now;
    MOVED.notify_all();
}

/// The daemon's runtime: ends the process when it loses a worker, once the panic has been shown as any panic is.
pub fn daemon() -> Runtime {
    build(|shown, info| {
        shown(info);
        super::log(
            "the runtime lost a worker thread to the panic above and can't recover: exiting, so a new daemon starts",
        );
        std::process::exit(DIED);
    })
}

/// Runs any other command. When the runtime loses a worker and the command is waiting, or comes to wait, `died` is
/// told why, says so, and gives what the process then exits with.
pub fn run<T>(died: impl Fn(&str) -> i32 + Send + Sync + 'static, command: impl Future<Output = T>) -> T {
    /// However the command ends: dropping the runtime waits for the worker that waits for this.
    struct Finished;
    impl Drop for Finished {
        fn drop(&mut self) {
            main_is(Main::Done);
        }
    }

    let runtime = build(move |shown, info| {
        // Held until the process ends, so the command does nothing more, and one worker speaks for all.
        let main = MOVED.wait_while(MAIN.lock().unwrap(), |main| *main == Main::Running).unwrap();
        if *main == Main::Done {
            return shown(info);
        }
        let payload = info.payload();
        let why = payload.downcast_ref::<String>().map(String::as_str).or(payload.downcast_ref::<&str>().copied());
        let why = why.unwrap_or("it panicked").replace('\n', " ");
        std::process::exit(died(&format!("this can't finish, as its runtime died: {why}")));
    });
    let mut command = pin!(command);
    let _finished = Finished;
    runtime.block_on(poll_fn(|cx| {
        main_is(Main::Running);
        let polled = command.as_mut().poll(cx);
        if polled.is_pending() {
            main_is(Main::Waiting);
        }
        polled
    }))
}

/// For a command that keeps the main thread to itself from here on, and leaves the rest to the workers.
#[cfg(target_os = "macos")]
pub fn left_to_workers() {
    main_is(Main::Waiting);
}

type Shown = dyn Fn(&PanicHookInfo) + Send + Sync;

/// The runtime `#[tokio::main]` builds. `lost` is called when it loses a worker, on that worker, with what shows a
/// panic. That is set up before the runtime is built: its workers wait in the driver from their first moment.
fn build(lost: impl Fn(&Shown, &PanicHookInfo) + Send + Sync + 'static) -> Runtime {
    let shown = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| if IDLE.get() { lost(&*shown, info) } else { shown(info) }));
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .on_thread_park(|| IDLE.set(true))
        .on_thread_unpark(|| IDLE.set(false))
        .build()
        .expect("Failed building the Runtime")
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

    /// Runs the test `name` again in a process of its own, where `daemon` runs on the daemon's runtime.
    fn in_a_daemon<F: Future<Output = ()>>(name: &str, daemon: impl FnOnce() -> F) -> (Option<i32>, String) {
        in_a_process(name, || super::daemon().block_on(daemon()))
    }

    /// The same, where `command` runs as any other command does.
    fn in_a_command<F: Future<Output = ()>>(name: &str, command: impl FnOnce() -> F) -> (Option<i32>, String) {
        let died = |why: &str| {
            eprintln!("Error: {why}");
            3
        };
        in_a_process(name, || run(died, async { command().await }))
    }

    /// What that process exited with and what it wrote; a process still there after a minute is stopped, and has no
    /// exit code.
    fn in_a_process(name: &str, it: impl FnOnce()) -> (Option<i32>, String) {
        if std::env::var_os(CHILD).is_some() {
            it();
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

    async fn tasks_that_panic() {
        assert!(tokio::spawn(async { panic!("in a task") }).await.unwrap_err().is_panic());
        assert!(tokio::task::spawn_blocking(|| panic!("in a blocking call")).await.unwrap_err().is_panic());
        // The workers have gone idle and come back in between, and still run tasks and timers.
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(tokio::spawn(async { panic!("in a later task") }).await.unwrap_err().is_panic());
        tokio::spawn(tokio::time::sleep(Duration::from_millis(100))).await.unwrap();
        println!("still running");
    }

    #[test]
    fn a_panic_in_a_task_leaves_the_daemon_running() {
        let (code, said) = in_a_daemon("a_panic_in_a_task_leaves_the_daemon_running", tasks_that_panic);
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

    const CANT_FINISH: &str = "Error: this can't finish, as its runtime died: woken";

    #[test]
    fn a_panic_in_a_task_leaves_a_command_running() {
        let (code, said) = in_a_command("a_panic_in_a_task_leaves_a_command_running", tasks_that_panic);
        assert_eq!(code, Some(0), "{said}");
        assert!(
            said.contains("in a later task") && said.contains("still running") && !said.contains("can't finish"),
            "{said}"
        );
    }

    #[test]
    fn a_panic_in_the_runtimes_driver_ends_a_command_once_it_waits() {
        let (code, said) = in_a_command("a_panic_in_the_runtimes_driver_ends_a_command_once_it_waits", || async {
            tokio::spawn(WokenByTheDriver(Box::pin(tokio::time::sleep(Duration::from_millis(100)))));
            std::thread::sleep(Duration::from_secs(1));
            println!("did what needs no runtime");
            tokio::time::sleep(Duration::from_secs(5)).await;
            println!("still running");
        });
        assert_eq!(code, Some(3), "{said}");
        assert!(said.contains("did what needs no runtime") && !said.contains("still running"), "{said}");
        assert!(said.lines().filter(|l| *l == CANT_FINISH).count() == 1 && !said.contains("panicked at"), "{said}");
    }
}
