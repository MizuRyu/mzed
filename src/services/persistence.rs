use anyhow::{Context, Result};
use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::Duration;

static TEMP_FILE_COUNTER: AtomicU64 = AtomicU64::new(0);
static WRITE_QUEUE: OnceLock<WriteQueue> = OnceLock::new();
/// How many unheard failures the writer keeps; past this only a count.
const KEPT_FAILURES: usize = 16;
/// Time [`flush_before_exit`] grants `report` on top of the flush timeout.
const REPORT_GRACE: Duration = Duration::from_millis(250);

enum Job {
    Write(WriteRequest),
    /// Answered once every job queued before it is done.
    Flush(std::sync::mpsc::Sender<()>),
    /// Holds the writer until the sender side is dropped or sends.
    #[cfg(test)]
    Stall(std::sync::mpsc::Receiver<()>),
}

/// The outcome of [`WriteQueue::flush`].
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Flushed {
    /// Every write queued before the flush landed.
    Done,
    /// The queue drained, but these writes failed and no caller took the error:
    /// detached writes, and any write once exiting has begun.
    Failed(Vec<String>),
    /// The timeout passed with writes still queued. Carries the failures
    /// recorded before then, as [`Flushed::Failed`] would.
    TimedOut(Vec<String>),
}

struct WriteRequest {
    path: PathBuf,
    contents: Vec<u8>,
    done: tokio::sync::oneshot::Sender<Result<()>>,
}

/// A writer thread and the jobs queued for it, run in order. The app uses the
/// one in [`WRITE_QUEUE`]; tests make their own so none shares another's
/// queue, failures or exiting state. Clones feed the same writer.
#[derive(Clone)]
struct WriteQueue {
    jobs: std::sync::mpsc::Sender<Job>,
    shared: Arc<Shared>,
}

#[derive(Default)]
struct Shared {
    /// Set once exiting begins. From then on the UI that shows an awaited
    /// write's error no longer runs, so every failure is kept for the flush
    /// to report.
    exiting: AtomicBool,
    /// Kept outside the writer so a flush that times out behind a stalled
    /// write still has the failures recorded before it.
    unheard: Mutex<Unheard>,
}

/// Failures no caller took the error of, up to [`KEPT_FAILURES`].
#[derive(Default)]
struct Unheard {
    kept: Vec<String>,
    dropped: usize,
}

impl Shared {
    fn unheard(&self) -> std::sync::MutexGuard<'_, Unheard> {
        self.unheard.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Unheard {
    fn record(&mut self, failure: String) {
        if self.kept.len() == KEPT_FAILURES {
            self.dropped += 1;
        } else {
            self.kept.push(failure);
        }
    }

    fn take(&mut self) -> Vec<String> {
        let mut failures = std::mem::take(&mut self.kept);
        if self.dropped > 0 {
            failures.push(format!("{} more failed writes", self.dropped));
            self.dropped = 0;
        }
        failures
    }
}

struct TemporaryFile {
    path: Option<PathBuf>,
}

impl TemporaryFile {
    fn path(&self) -> &Path {
        self.path.as_deref().expect("temporary path is present")
    }

    fn disarm(mut self) {
        self.path = None;
    }
}

impl Drop for TemporaryFile {
    fn drop(&mut self) {
        if let Some(path) = &self.path {
            let _ = fs::remove_file(path);
        }
    }
}

pub(crate) fn atomic_write(path: &Path, contents: &[u8]) -> Result<()> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)
        .with_context(|| format!("failed to create parent directory for {}", path.display()))?;

    let (mut file, temporary) = create_temporary_file(path, parent)?;
    file.write_all(contents)
        .with_context(|| format!("failed to write temporary file for {}", path.display()))?;
    file.flush()
        .with_context(|| format!("failed to flush temporary file for {}", path.display()))?;
    file.sync_all()
        .with_context(|| format!("failed to sync temporary file for {}", path.display()))?;
    drop(file);

    fs::rename(temporary.path(), path)
        .with_context(|| format!("failed to atomically replace {}", path.display()))?;
    sync_parent_directory(parent, path)?;
    temporary.disarm();
    Ok(())
}

fn sync_parent_directory(parent: &Path, target: &Path) -> Result<()> {
    File::open(parent)
        .with_context(|| format!("failed to open parent directory for {}", target.display()))?
        .sync_all()
        .with_context(|| {
            format!(
                "failed to sync parent directory after replacing {}",
                target.display()
            )
        })
}

pub(crate) async fn atomic_write_queued(path: PathBuf, contents: Vec<u8>) -> Result<()> {
    global().write(path, contents).await
}

/// Queue a write behind every earlier one without waiting for it. For callers
/// that must not block and order writes by enqueueing under their own lock.
pub(crate) fn atomic_write_detached(path: PathBuf, contents: Vec<u8>) {
    global().write_detached(path, contents);
}

/// For the quit path: the process exits right after, taking the writer thread
/// and anything still queued. See [`WriteQueue::flush_before_exit`].
pub(crate) fn flush_before_exit(timeout: Duration, report: impl FnOnce(Flushed) + Send + 'static) {
    let Some(queue) = WRITE_QUEUE.get() else {
        return;
    };
    queue.flush_before_exit(timeout, report, |work| {
        // A failed spawn drops `work`, which flush_before_exit detects.
        let _ = std::thread::Builder::new()
            .name("mzed-exit-flush".into())
            .spawn(work);
    });
}

fn global() -> &'static WriteQueue {
    WRITE_QUEUE.get_or_init(WriteQueue::spawn)
}

impl WriteQueue {
    fn spawn() -> Self {
        let (jobs, rx) = std::sync::mpsc::channel::<Job>();
        let shared = Arc::new(Shared::default());
        let writer = Arc::clone(&shared);
        std::thread::Builder::new()
            .name("mzed-persistence-writer".into())
            .spawn(move || {
                for job in rx {
                    match job {
                        Job::Write(request) => {
                            let result = atomic_write(&request.path, &request.contents);
                            let error = result.as_ref().err().map(|e| format!("{e:#}"));
                            let heard = request.done.send(result).is_ok();
                            if let Some(error) = error {
                                if !heard || writer.exiting.load(Ordering::Relaxed) {
                                    writer.unheard().record(error);
                                }
                            }
                        }
                        Job::Flush(done) => {
                            let _ = done.send(());
                        }
                        #[cfg(test)]
                        Job::Stall(release) => {
                            let _ = release.recv();
                        }
                    }
                }
            })
            .expect("spawn persistence writer");
        Self { jobs, shared }
    }

    async fn write(&self, path: PathBuf, contents: Vec<u8>) -> Result<()> {
        let (done, result) = tokio::sync::oneshot::channel();
        let request = WriteRequest {
            path,
            contents,
            done,
        };
        self.jobs
            .send(Job::Write(request))
            .ok()
            .context("failed to enqueue persistence write")?;
        result
            .await
            .context("persistence write worker stopped before completing request")?
    }

    fn write_detached(&self, path: PathBuf, contents: Vec<u8>) {
        let (done, _) = tokio::sync::oneshot::channel();
        let request = WriteRequest {
            path,
            contents,
            done,
        };
        if self.jobs.send(Job::Write(request)).is_err() {
            crate::logging::app("persistence: write worker gone, dropped a write");
        }
    }

    /// Block until every write queued so far has reached disk, or `timeout`
    /// passes.
    fn flush(&self, timeout: Duration) -> Flushed {
        use std::sync::mpsc::RecvTimeoutError;
        self.shared.exiting.store(true, Ordering::Relaxed);
        let (done, drained) = std::sync::mpsc::channel();
        let drained = match self.jobs.send(Job::Flush(done)) {
            Ok(()) => drained.recv_timeout(timeout),
            Err(_) => Err(RecvTimeoutError::Disconnected),
        };
        let mut failures = self.shared.unheard().take();
        match drained {
            Ok(()) if failures.is_empty() => Flushed::Done,
            Ok(()) => Flushed::Failed(failures),
            Err(RecvTimeoutError::Timeout) => Flushed::TimedOut(failures),
            Err(RecvTimeoutError::Disconnected) => {
                failures.push("persistence write worker stopped".into());
                Flushed::Failed(failures)
            }
        }
    }

    /// [`Self::flush`] on a helper thread started by `spawn`, then hand the
    /// outcome to `report`, returning within `timeout` plus [`REPORT_GRACE`]
    /// however long `report` takes. Reporting (logging to disk) has no time
    /// limit of its own, and a stalled disk must not hang quit.
    fn flush_before_exit<R: FnOnce(Flushed) + Send + 'static>(
        &self,
        timeout: Duration,
        report: R,
        spawn: impl FnOnce(Box<dyn FnOnce() + Send>),
    ) {
        // why: set before the helper exists. A save failing while it starts
        // would otherwise count as heard by a UI task that never runs again.
        self.shared.exiting.store(true, Ordering::Relaxed);
        let (handoff, handed) = std::sync::mpsc::channel::<R>();
        let (finished, returned) = std::sync::mpsc::channel();
        let queue = self.clone();
        // A helper that failed to start was dropped with `handed`, so the
        // send below hands `report` back instead.
        spawn(Box::new(move || {
            if let Ok(report) = handed.recv() {
                report(queue.flush(timeout));
                let _ = finished.send(());
            }
        }));
        match handoff.send(report) {
            Ok(()) => {
                let _ = returned.recv_timeout(timeout + REPORT_GRACE);
            }
            // why not bound it: with no thread to wait on, reporting here
            // unbounded beats losing the outcome.
            Err(std::sync::mpsc::SendError(report)) => report(self.flush(timeout)),
        }
    }
}

fn create_temporary_file(path: &Path, parent: &Path) -> Result<(File, TemporaryFile)> {
    let file_name = path
        .file_name()
        .with_context(|| format!("target path has no file name: {}", path.display()))?;

    loop {
        let counter = TEMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed);
        let mut temporary_name = OsString::from(".");
        temporary_name.push(file_name);
        temporary_name.push(format!(".{}.{}.tmp", std::process::id(), counter));
        let temporary_path = parent.join(temporary_name);

        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary_path)
        {
            Ok(file) => {
                return Ok((
                    file,
                    TemporaryFile {
                        path: Some(temporary_path),
                    },
                ));
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => {
                return Err(error).with_context(|| {
                    format!("failed to create temporary file for {}", path.display())
                });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::fs;
    use std::sync::{Arc, Barrier};
    use std::thread;
    use tempfile::tempdir;

    #[test]
    fn saves_contents_to_requested_path() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("data.json");

        atomic_write(&path, br#"{"saved":true}"#).unwrap();

        assert_eq!(fs::read(&path).unwrap(), br#"{"saved":true}"#);
    }

    #[test]
    fn replaces_existing_file() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("data.json");
        fs::write(&path, b"old contents").unwrap();

        atomic_write(&path, br#"{"new":true}"#).unwrap();

        assert_eq!(fs::read(&path).unwrap(), br#"{"new":true}"#);
    }

    #[test]
    fn failure_includes_target_path() {
        let dir = tempdir().unwrap();
        let parent_file = dir.path().join("not-a-directory");
        fs::write(&parent_file, b"blocker").unwrap();
        let path = parent_file.join("data.json");

        let error = atomic_write(&path, b"contents").unwrap_err();

        assert!(error.to_string().contains(&path.display().to_string()));
    }

    #[test]
    fn failed_rename_leaves_no_temporary_file() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("data.json");
        fs::create_dir(&path).unwrap();

        atomic_write(&path, b"contents").unwrap_err();

        let entries = fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect::<Vec<_>>();
        assert_eq!(entries, vec![path.file_name().unwrap()]);
    }

    #[test]
    fn concurrent_saves_leave_complete_json() {
        let dir = tempdir().unwrap();
        let path = Arc::new(dir.path().join("data.json"));
        let barrier = Arc::new(Barrier::new(8));
        let mut workers = Vec::new();

        for worker in 0..8 {
            let path = Arc::clone(&path);
            let barrier = Arc::clone(&barrier);
            workers.push(thread::spawn(move || {
                barrier.wait();
                for iteration in 0..25 {
                    let value = json!({
                        "worker": worker,
                        "iteration": iteration,
                        "payload": "x".repeat((worker + 1) * 257),
                    });
                    atomic_write(&path, value.to_string().as_bytes()).unwrap();
                }
            }));
        }

        for worker in workers {
            worker.join().unwrap();
        }

        let contents = fs::read_to_string(path.as_ref()).unwrap();
        let value: serde_json::Value = serde_json::from_str(&contents).unwrap();
        assert!(value["worker"].as_u64().unwrap() < 8);
        assert_eq!(value["iteration"], 24);
    }

    #[test]
    fn parent_directory_can_be_synced_after_replace() {
        let dir = tempdir().unwrap();

        sync_parent_directory(dir.path(), dir.path().join("data.json").as_path()).unwrap();
    }

    #[test]
    fn queued_writes_are_persisted_in_enqueue_order() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let queue = WriteQueue::spawn();
        runtime.block_on(async {
            let dir = tempdir().unwrap();
            let path = dir.path().join("data.json");

            for value in 0..20u32 {
                queue
                    .write(path.clone(), format!(r#"{{"value":{value}}}"#).into_bytes())
                    .await
                    .unwrap();
            }

            let contents = fs::read_to_string(path).unwrap();
            assert_eq!(contents, r#"{"value":19}"#);
        });
    }

    /// Runs `scenario` in a child copy of this test binary that flushes the
    /// app's queue and then exits, the way mzed's quit hook runs right before
    /// NSApp's terminate ends the process, and returns the directory it wrote
    /// into.
    fn run_then_exit(test_name: &str, scenario: fn(&Path)) -> tempfile::TempDir {
        const CHILD_DIR: &str = "MZED_PERSISTENCE_EXIT_DIR";
        if let Some(dir) = std::env::var_os(CHILD_DIR) {
            scenario(Path::new(&dir));
            global().flush(Duration::from_secs(30));
            std::process::exit(0);
        }
        let dir = tempdir().unwrap();
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([test_name, "--exact", "--test-threads=1"])
            .env(CHILD_DIR, dir.path())
            .stdout(std::process::Stdio::null())
            .status()
            .unwrap();
        assert!(status.success());
        dir
    }

    #[test]
    fn detached_writes_land_before_exit() {
        let dir = run_then_exit(
            "services::persistence::tests::detached_writes_land_before_exit",
            |dir| {
                for value in 0..20u32 {
                    atomic_write_detached(
                        dir.join("pins.json"),
                        format!(r#"{{"value":{value}}}"#).into_bytes(),
                    );
                }
            },
        );
        let contents = fs::read_to_string(dir.path().join("pins.json")).unwrap_or_default();
        assert_eq!(contents, r#"{"value":19}"#);
    }

    #[test]
    fn slow_write_lands_before_exit() {
        let dir = run_then_exit(
            "services::persistence::tests::slow_write_lands_before_exit",
            |dir| atomic_write_detached(dir.join("state.json"), vec![b'x'; 64 << 20]),
        );
        let len = fs::metadata(dir.path().join("state.json")).map_or(0, |m| m.len());
        assert_eq!(len, 64 << 20);
    }

    #[test]
    fn write_after_a_failed_write_lands_before_exit() {
        let dir = run_then_exit(
            "services::persistence::tests::write_after_a_failed_write_lands_before_exit",
            |dir| {
                fs::write(dir.join("blocker"), b"not a directory").unwrap();
                atomic_write_detached(dir.join("blocker").join("pins.json"), b"lost".to_vec());
                atomic_write_detached(dir.join("pins.json"), b"kept".to_vec());
            },
        );
        let contents = fs::read_to_string(dir.path().join("pins.json")).unwrap_or_default();
        assert_eq!(contents, "kept");
    }

    /// Hold the writer until the returned sender is dropped.
    fn stall_writer(queue: &WriteQueue) -> std::sync::mpsc::Sender<()> {
        let (release, held) = std::sync::mpsc::channel();
        queue.jobs.send(Job::Stall(held)).unwrap();
        release
    }

    /// A path whose write fails: its parent is a file.
    fn unwritable(dir: &Path, name: &str) -> PathBuf {
        fs::write(dir.join("blocker"), b"not a directory").unwrap();
        dir.join("blocker").join(name)
    }

    /// Wait for a detached write of `path` to land on disk, failing the test
    /// once `limit` passes.
    fn wait_for_landed(path: &Path, limit: Duration) {
        let deadline = std::time::Instant::now() + limit;
        while !path.exists() {
            assert!(
                std::time::Instant::now() < deadline,
                "{} did not land within {limit:?}",
                path.display()
            );
            thread::yield_now();
        }
    }

    // A write that never lands (a full temp disk) must fail the test, not
    // spin it forever short of the checks that follow.
    #[test]
    fn waiting_for_a_write_that_never_lands_fails_instead_of_hanging() {
        let dir = tempdir().unwrap();
        let missing = dir.path().join("never");
        let (done, finished) = std::sync::mpsc::channel();
        thread::spawn(move || {
            let waited = std::panic::catch_unwind(|| {
                wait_for_landed(&missing, Duration::from_millis(50));
            });
            let _ = done.send(waited.is_err());
        });
        assert_eq!(finished.recv_timeout(Duration::from_secs(5)), Ok(true));
    }

    fn spawn_thread(work: Box<dyn FnOnce() + Send>) {
        thread::spawn(work);
    }

    #[test]
    fn flush_gives_up_after_its_timeout() {
        let queue = WriteQueue::spawn();
        let release = stall_writer(&queue);

        let started = std::time::Instant::now();
        let outcome = queue.flush(Duration::from_millis(50));

        assert_eq!(outcome, Flushed::TimedOut(Vec::new()));
        assert!(started.elapsed() < Duration::from_millis(500));
        drop(release);
        assert_eq!(queue.flush(Duration::from_secs(30)), Flushed::Done);
    }

    #[test]
    fn flush_reports_a_detached_write_that_failed() {
        let queue = WriteQueue::spawn();
        let dir = tempdir().unwrap();
        queue.write_detached(unwritable(dir.path(), "pins.json"), b"lost".to_vec());

        let Flushed::Failed(failures) = queue.flush(Duration::from_secs(30)) else {
            panic!("the failed write went unreported");
        };
        assert_eq!(failures.len(), 1);
        assert!(failures[0].contains("pins.json"), "{failures:?}");
        assert_eq!(queue.flush(Duration::from_secs(30)), Flushed::Done);
    }

    #[test]
    fn flush_reports_an_awaited_write_that_failed_while_exiting() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let queue = WriteQueue::spawn();
        let dir = tempdir().unwrap();
        let release = stall_writer(&queue);
        let target = unwritable(dir.path(), "state.json");
        // The UI task awaiting this never runs again once quitting starts.
        let writer = queue.clone();
        let pending = runtime.spawn(async move { writer.write(target, b"lost".to_vec()).await });
        runtime.block_on(tokio::task::yield_now());

        let flusher = queue.clone();
        let outcome = thread::spawn(move || flusher.flush(Duration::from_secs(30)));
        while !queue.shared.exiting.load(Ordering::Relaxed) {
            thread::yield_now();
        }
        drop(release);

        assert!(matches!(outcome.join().unwrap(), Flushed::Failed(f) if f.len() == 1));
        drop(pending);
    }

    #[test]
    fn flush_before_exit_returns_even_if_reporting_hangs() {
        let queue = WriteQueue::spawn();
        let (returned, watchdog) = std::sync::mpsc::channel();
        let (unblock, blocked) = std::sync::mpsc::channel::<()>();
        let release = stall_writer(&queue);
        let flusher = queue.clone();
        thread::spawn(move || {
            flusher.flush_before_exit(
                Duration::from_millis(100),
                move |_| {
                    let _ = blocked.recv();
                },
                spawn_thread,
            );
            let _ = returned.send(());
        });

        assert!(watchdog.recv_timeout(Duration::from_secs(2)).is_ok());
        drop(release);
        drop(unblock);
    }

    #[test]
    fn flush_before_exit_reports_a_write_that_failed_before_its_helper_started() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let queue = WriteQueue::spawn();
        let dir = tempdir().unwrap();
        let target = unwritable(dir.path(), "state.json");
        let landed = dir.path().join("landed");
        let (reported, outcome) = std::sync::mpsc::channel();

        queue.flush_before_exit(
            Duration::from_secs(30),
            move |flushed| {
                let _ = reported.send(flushed);
            },
            |work| {
                // Quitting has begun, so the UI task awaiting this save never
                // runs again; the save fails before the helper thread starts.
                let writer = queue.clone();
                let _pending =
                    runtime.spawn(async move { writer.write(target, b"lost".to_vec()).await });
                runtime.block_on(tokio::task::yield_now());
                queue.write_detached(landed.clone(), Vec::new());
                wait_for_landed(&landed, Duration::from_secs(10));
                spawn_thread(work)
            },
        );

        let flushed = outcome.recv_timeout(Duration::from_secs(30)).unwrap();
        assert!(
            matches!(&flushed, Flushed::Failed(f) if f.len() == 1),
            "{flushed:?}"
        );
    }

    #[test]
    fn flush_before_exit_reports_even_if_its_helper_cannot_start() {
        let queue = WriteQueue::spawn();
        let dir = tempdir().unwrap();
        queue.write_detached(unwritable(dir.path(), "pins.json"), b"lost".to_vec());
        let (reported, outcome) = std::sync::mpsc::channel();

        queue.flush_before_exit(
            Duration::from_secs(30),
            move |flushed| {
                let _ = reported.send(flushed);
            },
            // Dropping the work is what a failed thread spawn does.
            drop,
        );

        let flushed = outcome.try_recv();
        assert!(
            matches!(&flushed, Ok(Flushed::Failed(f)) if f.len() == 1),
            "{flushed:?}"
        );
    }

    #[test]
    fn flush_that_times_out_still_reports_earlier_failures() {
        let queue = WriteQueue::spawn();
        let dir = tempdir().unwrap();
        queue.write_detached(unwritable(dir.path(), "pins.json"), b"lost".to_vec());
        let landed = dir.path().join("landed");
        queue.write_detached(landed.clone(), Vec::new());
        wait_for_landed(&landed, Duration::from_secs(10));
        let release = stall_writer(&queue);

        let flushed = queue.flush(Duration::from_millis(50));

        assert!(
            matches!(&flushed, Flushed::TimedOut(f) if f.len() == 1 && f[0].contains("pins.json")),
            "{flushed:?}"
        );
        drop(release);
        assert_eq!(queue.flush(Duration::from_secs(30)), Flushed::Done);
    }
}
