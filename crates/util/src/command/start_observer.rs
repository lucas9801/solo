use std::ffi::OsStr;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::{self, ThreadId};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy)]
pub(crate) enum ProcessStart {
    /// The system is asked to start the process next.
    Starting,
    Started {
        pid: u32,
    },
}

/// Watches the processes that the code under test starts, and makes starting
/// them slow, as it can be when a virus scanner reads the program first.
pub struct ProcessStarts(Arc<Watcher>);

struct Watcher {
    marker: String,
    delay: Duration,
    ui_thread: ThreadId,
    is_ui_thread: Box<dyn Fn() -> bool + Send + Sync>,
    started: Mutex<Started>,
}

#[derive(Default)]
struct Started {
    on_ui_thread: Vec<bool>,
    pids: Vec<u32>,
}

static WATCHERS: Mutex<Vec<Arc<Watcher>>> = Mutex::new(Vec::new());

/// A test that failed while it held a lock shouldn't fail the others.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl ProcessStarts {
    /// Until the result is dropped, starting a process that has `marker` in its
    /// program or arguments takes `delay` longer.
    ///
    /// Every test needs its own marker, since tests can run at the same time.
    /// Call this on the UI thread. A test's background tasks can run on that
    /// thread too, `is_ui_thread` tells them apart.
    #[must_use]
    pub fn watch(
        marker: impl Into<String>,
        delay: Duration,
        is_ui_thread: impl Fn() -> bool + Send + Sync + 'static,
    ) -> Self {
        let watcher = Arc::new(Watcher {
            marker: marker.into(),
            delay,
            ui_thread: thread::current().id(),
            is_ui_thread: Box::new(is_ui_thread),
            started: Mutex::default(),
        });
        lock(&WATCHERS).push(watcher.clone());
        Self(watcher)
    }

    /// How often the system was asked to start a process.
    pub fn count(&self) -> usize {
        lock(&self.0.started).on_ui_thread.len()
    }

    /// The processes that were started, except by the functions that also wait
    /// for the process to end.
    pub fn pids(&self) -> Vec<u32> {
        lock(&self.0.started).pids.clone()
    }

    #[track_caller]
    pub fn assert_off_ui_thread(&self) {
        let on_ui_thread = lock(&self.0.started).on_ui_thread.clone();
        assert!(!on_ui_thread.is_empty(), "nothing was started");
        assert!(
            !on_ui_thread.contains(&true),
            "the UI thread stood still for {:?} to start a process: {on_ui_thread:?}",
            self.0.delay
        );
    }

    /// Lets the app go on with `tick`, which returns whether there was anything
    /// to do, until right after a process was started.
    ///
    /// The test scheduler runs background work on the test's own thread, so by
    /// the time a test can stop what asked for the process, the process has
    /// started. What asked for it may not have received it yet.
    #[track_caller]
    pub fn wait_until_started(&self, tick: impl Fn() -> bool) {
        self.wait_until("nothing was started", tick, || !self.pids().is_empty());
    }

    /// Lets the app go on with `tick` until every process that it asked for was
    /// started and has exited.
    #[track_caller]
    pub fn wait_until_exited(&self, tick: impl Fn() -> bool) {
        self.wait_until("a process is still running", tick, || {
            let pids = self.pids();
            pids.len() == self.count() && !pids.into_iter().any(process_is_alive)
        });
    }

    #[track_caller]
    fn wait_until(&self, failure: &str, tick: impl Fn() -> bool, is_done: impl Fn() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(30);
        while !is_done() {
            assert!(Instant::now() < deadline, "{failure}");
            if !tick() {
                thread::sleep(Duration::from_millis(1));
            }
        }
    }
}

impl Drop for ProcessStarts {
    fn drop(&mut self) {
        lock(&WATCHERS).retain(|watcher| !Arc::ptr_eq(watcher, &self.0));
    }
}

pub(crate) fn notify<'a>(
    program: &'a OsStr,
    arguments: impl IntoIterator<Item = &'a OsStr>,
    start: ProcessStart,
) {
    let words = std::iter::once(program)
        .chain(arguments)
        .map(|word| word.to_string_lossy())
        .collect::<Vec<_>>();
    let watchers = lock(&WATCHERS)
        .iter()
        .filter(|watcher| words.iter().any(|word| word.contains(&watcher.marker)))
        .cloned()
        .collect::<Vec<_>>();
    for watcher in watchers {
        match start {
            ProcessStart::Starting => {
                let is_ui_thread =
                    thread::current().id() == watcher.ui_thread && (watcher.is_ui_thread)();
                lock(&watcher.started).on_ui_thread.push(is_ui_thread);
                thread::sleep(watcher.delay);
            }
            ProcessStart::Started { pid } => lock(&watcher.started).pids.push(pid),
        }
    }
}

#[cfg(windows)]
pub(crate) fn process_is_alive(pid: u32) -> bool {
    use windows::Win32::{
        Foundation::{CloseHandle, STILL_ACTIVE},
        System::Threading::{GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION},
    };

    // SAFETY: the handle is valid until it is closed here, and the exit code is
    // writable for the whole call.
    unsafe {
        let Ok(handle) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
            return false;
        };
        let mut exit_code = 0u32;
        let alive = GetExitCodeProcess(handle, &mut exit_code).is_ok()
            && exit_code == STILL_ACTIVE.0 as u32;
        CloseHandle(handle).expect("failed to close process handle");
        alive
    }
}

#[cfg(unix)]
pub(crate) fn process_is_alive(pid: u32) -> bool {
    // SAFETY: signal 0 only checks whether the process exists.
    unsafe { libc::kill(pid as i32, 0) == 0 }
}
