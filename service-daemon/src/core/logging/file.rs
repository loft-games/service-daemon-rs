use std::io::{self, BufWriter, Write};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::sync::mpsc::{Receiver, SyncSender, TrySendError, channel, sync_channel};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime};

use parking_lot::{Condvar, Mutex as ParkingMutex};
use tracing_appender::non_blocking::NonBlockingBuilder;

use crate::ServicePriority;
use crate::service;

use super::dispatch::{batch_limit, dispatcher};
use super::event::CapturedEvent;
use super::render::format_event_json;

use super::archive::ArchiveStore;

use super::file_config::{FileLogConfig, FileLogConfigError, RotationPolicy};

/// Global file log configuration, set once before the daemon starts.
/// When `None`, file logging is disabled even if the feature is compiled in.
static FILE_LOG_CONFIG: tokio::sync::OnceCell<FileLogConfig> = tokio::sync::OnceCell::const_new();

enum ArchiveCommand {
    Maintain { now: SystemTime },
}

struct ArchiveWorker {
    tx: SyncSender<ArchiveCommand>,
    cancel: Arc<AtomicBool>,
    stopping: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
}

impl ArchiveWorker {
    fn start(config: &FileLogConfig) -> io::Result<Self> {
        let store = ArchiveStore::new(config)?;
        let (tx, rx) = sync_channel(1);
        let cancel = Arc::new(AtomicBool::new(false));
        let thread_cancel = Arc::clone(&cancel);
        let stopping = Arc::new(AtomicBool::new(false));
        let thread_stopping = Arc::clone(&stopping);
        let join = thread::Builder::new()
            .name("service-daemon-log-archive".to_string())
            .spawn(move || run_archive_worker(store, rx, thread_cancel, thread_stopping))?;
        Ok(Self {
            tx,
            cancel,
            stopping,
            join: Some(join),
        })
    }

    fn request(&self) {
        let command = ArchiveCommand::Maintain {
            now: SystemTime::now(),
        };
        match self.tx.try_send(command) {
            Ok(()) => {}
            Err(TrySendError::Disconnected(_)) => {
                eprintln!(
                    "service-daemon log archive worker disconnected; closed logs remain on disk"
                );
            }
            Err(TrySendError::Full(_)) => {} // A pending scan covers this request.
        }
    }

    async fn shutdown(mut self) {
        self.stopping.store(true, Ordering::Release);
        // Wake an idle worker. If the slot is full its pending pass observes
        // `stopping` and performs the final scan using the current active file.
        self.request();
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let finished = self.join.as_ref().is_none_or(JoinHandle::is_finished);
            if finished || Instant::now() >= deadline {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        if self.join.as_ref().is_some_and(|join| !join.is_finished()) {
            self.cancel.store(true, Ordering::Release);
            eprintln!(
                "service-daemon log archive shutdown exceeded two seconds; unfinished work remains recoverable"
            );
            // Cancellation is checked between copy chunks and receive waits.
            // Detach only after signalling it so a cancelled service future
            // cannot leave a permanently live archive thread.
            self.join.take();
        }
        if let Some(join) = self.join.take()
            && join.join().is_err()
        {
            eprintln!("service-daemon log archive worker panicked during shutdown");
        }
    }
}

impl Drop for ArchiveWorker {
    fn drop(&mut self) {
        // A cancelled service future must also stop its archive thread. The
        // receiver uses a timeout, so it exits even when no wake-up is queued.
        self.cancel.store(true, Ordering::Release);
    }
}

fn run_archive_worker(
    mut store: ArchiveStore,
    rx: Receiver<ArchiveCommand>,
    cancel: Arc<AtomicBool>,
    stopping: Arc<AtomicBool>,
) {
    let mut busy = false;
    let mut last_error: Option<Instant> = None;
    loop {
        if cancel.load(Ordering::Acquire) {
            break;
        }
        let command = if busy {
            rx.try_recv().ok()
        } else {
            rx.recv_timeout(Duration::from_millis(100)).ok()
        };
        let mut now = SystemTime::now();
        if let Some(ArchiveCommand::Maintain { now: requested }) = command {
            now = requested;
            store.request();
        }
        if stopping.load(Ordering::Acquire) {
            now = SystemTime::now();
        }
        #[cfg(test)]
        super::stress::archive_step(busy);
        let step = store.step(now, &cancel);
        #[cfg(test)]
        super::stress::archive_step(false);
        match step {
            Ok(work) => busy = work,
            Err(error) => {
                if last_error.is_none_or(|last| last.elapsed() >= RETRY_INTERVAL) {
                    eprintln!("service-daemon log archive maintenance failed: {error}");
                    last_error = Some(Instant::now());
                }
                busy = false;
                if !stopping.load(Ordering::Acquire) {
                    thread::sleep(Duration::from_millis(100));
                }
            }
        }
        if !busy && stopping.load(Ordering::Acquire) {
            break;
        }
    }
}

use super::rotation::ActiveLogWriter;
#[cfg(target_os = "linux")]
use super::rotation::linux::LinuxRotation;

const RETRY_INTERVAL: Duration = Duration::from_secs(1);
pub(super) const FILE_WRITE_BUFFER: usize = 1024 * 1024;
const FINISH: &[u8] = b"\0"; // Cannot be a JSONL record.
#[cfg(target_os = "linux")]
const ROTATE: &[u8] = b"\0\x01";
static FILE_LOG_QUEUE: ParkingMutex<Option<Arc<FileLogQueue>>> = ParkingMutex::new(None);

/// Process-wide file logging status for the current or most recent writer.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct FileLogStatus {
    /// The file service is accepting events.
    pub accepting: bool,
    /// Estimated bytes awaiting forwarding, including the event being forwarded.
    pub pending_bytes: usize,
    /// Ingress capacity in bytes. Zero denotes the unbounded queue.
    pub capacity_bytes: usize,
    /// Producers waiting for queue space. Always zero for the unbounded queue.
    pub waiting_producers: usize,
    /// Cumulative failed attempts to open, write, rotate or sync the active log.
    pub io_errors: u64,
    /// Records refused when the writer exited unexpectedly.
    pub rejected_records: u64,
    /// Accepted records the writer could not confirm written when it stopped.
    pub unwritten_records: u64,
    /// Last active storage error, cleared when the affected operation succeeds.
    pub storage_error: Option<Arc<str>>,
    /// The writer drained the queue and synced the active log on shutdown.
    pub shutdown_synced: bool,
}

/// Returns file queue pressure and storage health after the file service starts.
///
/// The snapshot remains available after shutdown until another writer starts.
pub fn file_log_status() -> Option<FileLogStatus> {
    let queue = FILE_LOG_QUEUE.lock().clone()?;
    Some(queue.state.lock().status.clone())
}

pub(super) fn current_file_queue() -> Option<Arc<FileLogQueue>> {
    FILE_LOG_QUEUE.lock().clone()
}

enum QueuedEvent {
    Record(Arc<CapturedEvent>, usize),
    #[cfg(target_os = "linux")]
    Rotate,
}

struct FileQueueState {
    sender: Option<tokio::sync::mpsc::Sender<QueuedEvent>>,
    status: FileLogStatus,
    outstanding: u64,
    running: bool,
}

pub(super) struct FileLogQueue {
    state: ParkingMutex<FileQueueState>,
    shutdown: Condvar,
}

impl FileLogQueue {
    fn new(sender: tokio::sync::mpsc::Sender<QueuedEvent>) -> Self {
        Self {
            state: ParkingMutex::new(FileQueueState {
                sender: Some(sender),
                status: FileLogStatus {
                    accepting: true,
                    pending_bytes: 0,
                    capacity_bytes: 0,
                    waiting_producers: 0,
                    io_errors: 0,
                    rejected_records: 0,
                    unwritten_records: 0,
                    storage_error: None,
                    shutdown_synced: false,
                },
                outstanding: 0,
                running: true,
            }),
            shutdown: Condvar::new(),
        }
    }

    /// Enqueue the shared event while holding the admission boundary. A close
    /// followed by a dispatcher barrier includes every file event admitted here.
    pub(super) fn admit(&self, bytes: usize, enqueue: impl FnOnce(bool) -> bool) -> bool {
        let mut state = self.state.lock();
        let accepting = state.status.accepting;
        let accepted = enqueue(accepting);
        if accepting {
            if accepted {
                state.status.pending_bytes += bytes;
                state.outstanding += 1;
            } else {
                state.status.rejected_records += 1;
            }
        }
        accepted
    }

    pub(super) async fn forward(&self, event: Arc<CapturedEvent>, bytes: usize) {
        let sender = self.state.lock().sender.clone();
        if let Some(sender) = sender {
            let _ = sender.send(QueuedEvent::Record(event, bytes)).await;
        }
    }

    #[cfg(target_os = "linux")]
    pub(super) fn wake_rotation(&self) {
        if let Some(sender) = &self.state.lock().sender {
            // Queued records also wake the writer when this queue is full.
            let _ = sender.try_send(QueuedEvent::Rotate);
        }
    }

    fn stop_admitting(&self) {
        self.state.lock().status.accepting = false;
        self.shutdown.notify_all();
    }

    fn record_error(&self, error: &io::Error) {
        let mut state = self.state.lock();
        state.status.io_errors += 1;
        state.status.storage_error = Some(Arc::from(error.to_string()));
    }

    pub(super) fn retry_io<T>(&self, mut operation: impl FnMut() -> io::Result<T>) -> io::Result<T> {
        let mut retried = false;
        loop {
            match operation() {
                Ok(value) => {
                    if retried {
                        self.state.lock().status.storage_error = None;
                    }
                    return Ok(value);
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => {
                    self.record_error(&error);
                    retried = true;
                    let mut state = self.state.lock();
                    self.shutdown.wait_while_for(
                        &mut state,
                        |state| state.status.accepting,
                        RETRY_INTERVAL,
                    );
                    if !state.status.accepting {
                        return Err(error);
                    }
                }
            }
        }
    }

    pub(super) fn confirm_written(&self, records: u64) {
        self.state.lock().outstanding -= records;
    }

    fn close(&self) {
        let mut state = self.state.lock();
        state.status.accepting = false;
        state.sender.take();
        self.shutdown.notify_all();
    }
}

struct FileWriterGuard(Arc<FileLogQueue>);

impl Drop for FileWriterGuard {
    fn drop(&mut self) {
        self.0.close();
    }
}

struct FileWriterExit(Arc<FileLogQueue>);

impl Drop for FileWriterExit {
    fn drop(&mut self) {
        let mut state = self.0.state.lock();
        if thread::panicking() {
            state.status.storage_error = Some(Arc::from("file log forwarding thread panicked"));
        }
        state.status.accepting = false;
        state.status.unwritten_records = state.outstanding;
        state.sender.take();
        state.status.pending_bytes = 0;
        state.running = false;
    }
}

/// Runs on tracing-appender's thread. Flush errors are retried here because the
/// upstream worker cannot report them to the forwarding thread.
struct FileSink {
    writer: BufWriter<ActiveLogWriter>,
    queue: Arc<FileLogQueue>,
    buffered_records: u64,
    finished: Option<std::sync::mpsc::Sender<()>>,
    failed: bool,
    #[cfg(target_os = "linux")]
    rotation: Option<LinuxRotation>,
}

impl FileSink {
    fn flush_records(&mut self, rotate: bool) -> io::Result<()> {
        #[cfg(target_os = "linux")]
        if rotate
            && let Some(rotation) = &mut self.rotation
            && let Err(error) = rotation.poll(&mut self.writer, &mut self.buffered_records)
        {
            self.queue.record_error(&error);
            return Err(error);
        }

        #[cfg(test)]
        {
            self.writer.get_mut().bench_flush_started = Some(Instant::now());
        }
        self.queue.retry_io(|| self.writer.flush())?;
        self.queue
            .confirm_written(std::mem::take(&mut self.buffered_records));
        if rotate {
            #[cfg(target_os = "linux")]
            if self.rotation.is_some() {
                return Ok(());
            }
            self.queue.retry_io(|| self.writer.get_mut().rotate_if_due())?;
        }
        Ok(())
    }

    fn finish(&mut self) {
        #[cfg(target_os = "linux")]
        let rotate = self.rotation.is_none();
        #[cfg(not(target_os = "linux"))]
        let rotate = true;
        let flushed = !self.failed && self.flush_records(rotate).is_ok();
        #[cfg(target_os = "linux")]
        let retired = self.rotation.take().is_none_or(|rotation| {
            if let Err(error) = rotation.finish() {
                self.queue.record_error(&error);
                return false;
            }
            true
        });
        #[cfg(not(target_os = "linux"))]
        let retired = true;
        if flushed && retired {
            let synced = self.queue.retry_io(|| self.writer.get_ref().sync_all());
            self.queue.state.lock().status.shutdown_synced = synced.is_ok();
        }
        if let Some(finished) = self.finished.take() {
            let _ = finished.send(());
        }
    }
}

impl Write for FileSink {
    fn write(&mut self, mut bytes: &[u8]) -> io::Result<usize> {
        let length = bytes.len();
        if bytes == FINISH {
            self.finish();
            return Ok(length);
        }
        #[cfg(target_os = "linux")]
        if bytes == ROTATE {
            self.flush()?;
            return Ok(length);
        }
        if self.failed {
            return Ok(length);
        }
        // Check the buffer only before a complete record. A large write can
        // advance by fewer bytes, so keep the offset across an I/O retry.
        if bytes.len() > self.writer.capacity() - self.writer.buffer().len()
            && self.flush_records(true).is_err()
        {
            self.failed = true;
            return Ok(length);
        }
        while !bytes.is_empty() {
            match self.queue.retry_io(|| {
                self.writer.write(bytes).and_then(|count| {
                    if count == 0 {
                        return Err(io::ErrorKind::WriteZero.into());
                    }
                    Ok(count)
                })
            }) {
                Ok(count) => bytes = &bytes[count..],
                Err(_) => {
                    self.failed = true;
                    return Ok(length);
                }
            }
        }
        self.buffered_records += 1;
        Ok(length)
    }

    fn flush(&mut self) -> io::Result<()> {
        if !self.failed && self.finished.is_some() && self.flush_records(true).is_err() {
            self.failed = true;
        }
        Ok(())
    }
}

fn run_file_writer(
    queue: &Arc<FileLogQueue>,
    mut receiver: tokio::sync::mpsc::Receiver<QueuedEvent>,
    config: &FileLogConfig,
    archive_ready: tokio::sync::oneshot::Sender<Option<ArchiveWorker>>,
) {
    let Ok(mut writer) = queue.retry_io(|| ActiveLogWriter::new(config)) else {
        return;
    };
    let archive_worker = if config.rotation != RotationPolicy::Never {
        match ArchiveWorker::start(config) {
            Ok(worker) => {
                worker.request();
                let tx = worker.tx.clone();
                writer.set_rotation_notifier(move || {
                    let _ = tx.try_send(ArchiveCommand::Maintain {
                        now: SystemTime::now(),
                    });
                });
                Some(worker)
            }
            Err(error) => {
                eprintln!("service-daemon log archive worker disabled: {error}");
                None
            }
        }
    } else {
        None
    };
    #[cfg(target_os = "linux")]
    let rotation = if config.rotation != RotationPolicy::Never {
        let archive_tx = archive_worker.as_ref().map(|worker| worker.tx.clone());
        match LinuxRotation::start(config.clone(), Arc::clone(queue), move || {
            if let Some(tx) = &archive_tx {
                let _ = tx.try_send(ArchiveCommand::Maintain {
                    now: SystemTime::now(),
                });
            }
        }) {
            Ok(rotation) => Some(rotation),
            Err(error) => {
                queue.record_error(&error);
                None
            }
        }
    } else {
        None
    };
    let _ = archive_ready.send(archive_worker);

    let (finish_tx, finish_rx) = channel();
    let (mut appender, worker) = NonBlockingBuilder::default()
        .thread_name("service-daemon-file-write")
        .buffered_lines_limit(
            super::model::log_queue_capacity_for_batch_size(super::model::effective_batch_size())
                .expect("validated log batch size"),
        )
        .lossy(false)
        .finish(FileSink {
            writer: BufWriter::with_capacity(FILE_WRITE_BUFFER, writer),
            queue: Arc::clone(queue),
            buffered_records: 0,
            finished: Some(finish_tx),
            failed: false,
            #[cfg(target_os = "linux")]
            rotation,
        });

    while let Some(event) = receiver.blocking_recv() {
        let written = match event {
            QueuedEvent::Record(event, bytes) => {
                let mut line = format_event_json(&event.project());
                line.push('\n');
                let result = appender.write_all(line.as_bytes());
                if result.is_ok() {
                    queue.state.lock().status.pending_bytes -= bytes;
                }
                result
            }
            #[cfg(target_os = "linux")]
            QueuedEvent::Rotate => appender.write_all(ROTATE),
        };
        if let Err(error) = written {
            queue.record_error(&error);
            return;
        }
    }
    if let Err(error) = appender
        .write_all(FINISH)
        .and_then(|()| finish_rx.recv().map_err(io::Error::other))
    {
        queue.record_error(&error);
    }
    drop(worker);
}

#[derive(Default)]
struct FileLogHealthReporter {
    reported: (u64, u64, u64),
}

impl FileLogHealthReporter {
    fn report(&mut self, queue: &FileLogQueue) {
        let status = queue.state.lock().status.clone();
        let counts = (
            status.io_errors,
            status.rejected_records,
            status.unwritten_records,
        );
        if counts != self.reported {
            self.reported = counts;
            let _ = writeln!(
                io::stderr(),
                "service-daemon file logging health: dropped_lines={}, io_errors={}, unwritten_records={}, storage_error={}",
                status.rejected_records,
                status.io_errors,
                status.unwritten_records,
                status.storage_error.as_deref().unwrap_or("none"),
            );
        }
    }
}

/// Enables file-based log persistence with the given configuration.
///
/// Must be called **before** the daemon handle's `run()` to take effect.
/// If not called, the `log_service` will only output to stderr (console).
///
/// # Arguments
/// * `config` - File logging configuration specifying directory and prefix.
///
/// # Example
/// ```rust,ignore
/// use service_daemon::{FileLogConfig, enable_file_logging};
///
/// enable_file_logging(FileLogConfig::new("logs", "my-app"));
/// ```
pub fn enable_file_logging(config: FileLogConfig) {
    if let Err(error) = try_enable_file_logging(config) {
        eprintln!("service-daemon {error}");
    }
}

/// Configures file logging once, returning validation and duplicate-setup errors.
pub fn try_enable_file_logging(config: FileLogConfig) -> Result<(), FileLogConfigError> {
    config.validate()?;
    FILE_LOG_CONFIG
        .set(config)
        .map_err(|_| FileLogConfigError::AlreadyEnabled)
}

/// Dedicated file writer for the JSONL stream.
///
/// When file logging is configured, this SYSTEM service owns the file queue
/// and starts the writer and optional archive threads for its lifetime.
#[service(priority = ServicePriority::SYSTEM, tags = ["__file_log__"])]
pub async fn file_log_service() -> anyhow::Result<()> {
    let Some(config) = FILE_LOG_CONFIG.get() else {
        service_daemon::wait_shutdown().await;
        return Ok(());
    };

    let dispatcher = dispatcher().ok_or_else(|| anyhow::anyhow!("log dispatcher unavailable"))?;
    let (sender, receiver) = tokio::sync::mpsc::channel(batch_limit());
    let queue = Arc::new(FileLogQueue::new(sender));
    {
        let mut current = FILE_LOG_QUEUE.lock();
        if current
            .as_ref()
            .is_some_and(|queue| queue.state.lock().running)
        {
            return Err(anyhow::anyhow!("a file log writer is already running"));
        }
        *current = Some(Arc::clone(&queue));
    }
    let guard = FileWriterGuard(Arc::clone(&queue));
    let exit = FileWriterExit(Arc::clone(&queue));
    let (archive_ready, mut archive_started) = tokio::sync::oneshot::channel();
    let writer = thread::Builder::new()
        .name("service-daemon-file-forward".to_string())
        .spawn(move || {
            let exit = exit;
            run_file_writer(&exit.0, receiver, config, archive_ready);
        })?;

    let mut health = FileLogHealthReporter::default();
    let mut health_tick = tokio::time::interval(RETRY_INTERVAL);
    health_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    while !writer.is_finished() {
        tokio::select! {
            _ = service_daemon::wait_shutdown() => break,
            _ = health_tick.tick() => health.report(&queue),
        }
    }

    queue.stop_admitting();
    let _ = dispatcher.barrier().await;
    drop(guard);
    while !writer.is_finished() {
        tokio::select! {
            _ = health_tick.tick() => health.report(&queue),
            _ = tokio::time::sleep(Duration::from_millis(10)) => {}
        }
    }
    health.report(&queue);
    if let Ok(Some(worker)) = archive_started.try_recv() {
        worker.shutdown().await;
    }
    writer
        .join()
        .map_err(|_| anyhow::anyhow!("file log writer panicked"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, io::Read, path::PathBuf};

    struct TestDirectory(PathBuf);
    impl TestDirectory {
        fn path(&self) -> &std::path::Path {
            &self.0
        }
    }
    impl Drop for TestDirectory {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    fn fixture() -> (TestDirectory, FileLogConfig) {
        let directory = TestDirectory(
            std::env::temp_dir()
                .canonicalize()
                .unwrap()
                .join(format!("sd-worker-{}", uuid::Uuid::now_v7())),
        );
        fs::create_dir_all(directory.path()).unwrap();
        let mut config = FileLogConfig::new(directory.path().to_string_lossy(), "latest.log");
        config.archive.daily_start_jitter = Duration::ZERO;
        config.archive.monthly_start_jitter = Duration::ZERO;
        config.archive.monthly_volume_jitter = Duration::ZERO;
        (directory, config)
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn ready_rotation_wakes_an_idle_file_writer() -> anyhow::Result<()> {
        let (directory, mut config) = fixture();
        let period = Duration::from_millis(10);
        config.rotation = RotationPolicy::Interval(period);
        config.rotation_jitter = 0.0;
        let (sender, mut receiver) = tokio::sync::mpsc::channel(1);
        let queue = Arc::new(FileLogQueue::new(sender));
        let mut rotation = LinuxRotation::start(config.clone(), Arc::clone(&queue), || {})?;
        let mut writer = BufWriter::new(ActiveLogWriter::new(&config)?);
        writer.write_all(b"old\n")?;
        let mut records = 1;
        queue.state.lock().outstanding = records;
        thread::sleep(period);

        rotation.poll(&mut writer, &mut records)?;
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()?;
        let wake = runtime.block_on(async {
            tokio::time::timeout(Duration::from_secs(5), receiver.recv()).await
        })?;
        assert!(matches!(wake, Some(QueuedEvent::Rotate)));
        rotation.poll(&mut writer, &mut records)?;
        assert_eq!(records, 0);
        writer.write_all(b"new\n")?;
        writer.flush()?;
        rotation.finish()?;

        let files = fs::read_dir(directory.path())?
            .collect::<Result<Vec<_>, _>>()?;
        let closed = files
            .iter()
            .find(|entry| entry.file_name().to_string_lossy().starts_with(".latest.log.closed."))
            .expect("a closed log");
        assert_eq!(fs::read(closed.path())?, b"old\n");
        assert_eq!(fs::read(directory.path().join("latest.log"))?, b"new\n");
        assert_eq!(queue.state.lock().outstanding, 0);
        Ok(())
    }

    fn decompress(path: &std::path::Path) -> Vec<u8> {
        let mut bytes = Vec::new();
        flate2::read::MultiGzDecoder::new(fs::File::open(path).unwrap())
            .read_to_end(&mut bytes)
            .unwrap();
        bytes
    }

    #[tokio::test]
    async fn full_wakeup_queue_preserves_sources_and_shutdown_rescans() {
        let (directory, config) = fixture();
        let stamp = jiff::ZonedDateTime::now().strftime("%Y-%m-%d-%H-%M-%S");
        let name = format!("latest.segment.{stamp}.1.log");
        fs::write(directory.path().join(&name), b"closed\n").unwrap();
        fs::write(directory.path().join("latest.log"), b"active\n").unwrap();
        let (tx, rx) = sync_channel(1);
        let cancel = Arc::new(AtomicBool::new(false));
        let stopping = Arc::new(AtomicBool::new(false));
        let mut worker = ArchiveWorker {
            tx,
            cancel: cancel.clone(),
            stopping: stopping.clone(),
            join: None,
        };
        worker.request();
        worker.request();
        assert!(directory.path().join(&name).is_file());
        let store = ArchiveStore::new(&config).unwrap();
        worker.join = Some(thread::spawn(move || {
            run_archive_worker(store, rx, cancel, stopping)
        }));
        worker.shutdown().await;
        assert_eq!(
            decompress(&directory.path().join(format!("{name}.gz"))),
            b"closed\n"
        );
        assert_eq!(
            fs::read(directory.path().join("latest.log")).unwrap(),
            b"active\n"
        );
    }

    #[test]
    fn shutdown_refreshes_a_stale_queued_cutoff() {
        let (directory, config) = fixture();
        fs::write(directory.path().join("latest.2020-01-01.log"), b"closed\n").unwrap();
        let (tx, rx) = sync_channel(1);
        tx.send(ArchiveCommand::Maintain {
            now: SystemTime::UNIX_EPOCH,
        })
        .unwrap();
        let store = ArchiveStore::new(&config).unwrap();
        run_archive_worker(
            store,
            rx,
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(true)),
        );
        assert_eq!(
            decompress(
                &directory
                    .path()
                    .join("latest.monthly.2020-01.part0001.log.gz")
            ),
            b"closed\n"
        );
    }

    #[test]
    fn dropping_worker_cancels_the_idle_thread() {
        let (_directory, config) = fixture();
        let mut worker = ArchiveWorker::start(&config).unwrap();
        let cancel = worker.cancel.clone();
        let join = worker.join.take().unwrap();
        drop(worker);
        assert!(cancel.load(Ordering::Acquire));
        let deadline = Instant::now() + Duration::from_secs(2);
        while !join.is_finished() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(join.is_finished());
        join.join().unwrap();
    }

    #[tokio::test]
    async fn shutdown_retains_future_scheduled_archive_instead_of_bypassing_jitter() {
        let (directory, mut config) = fixture();
        config.archive.daily_start_jitter = Duration::from_secs(1800);
        let name = "latest.2020-01-01.log";
        fs::write(directory.path().join(name), b"closed\n").unwrap();
        let worker = ArchiveWorker::start(&config).unwrap();
        worker.shutdown().await;
        assert_eq!(
            decompress(&directory.path().join(format!("{name}.gz"))),
            b"closed\n"
        );
        assert!(
            !directory
                .path()
                .join("latest.monthly.2020-01.part0001.log.gz")
                .exists()
        );
        let mut store = ArchiveStore::new(&config).unwrap();
        assert!(
            !store
                .step(SystemTime::now(), &AtomicBool::new(false))
                .unwrap()
        );
        assert!(directory.path().join(format!("{name}.gz")).exists());
    }

    #[tokio::test]
    async fn shutdown_cancels_unfinished_work_after_the_two_second_window() {
        let (tx, rx) = sync_channel(1);
        let cancel = Arc::new(AtomicBool::new(false));
        let stopped = Arc::new(AtomicBool::new(false));
        let thread_cancel = cancel.clone();
        let thread_stopped = stopped.clone();
        let join = thread::spawn(move || {
            let _receiver = rx;
            while !thread_cancel.load(Ordering::Acquire) {
                thread::sleep(Duration::from_millis(5));
            }
            thread_stopped.store(true, Ordering::Release);
        });
        let worker = ArchiveWorker {
            tx,
            cancel: cancel.clone(),
            stopping: Arc::new(AtomicBool::new(false)),
            join: Some(join),
        };
        let start = Instant::now();
        worker.shutdown().await;
        assert!(start.elapsed() >= Duration::from_secs(2));
        assert!(start.elapsed() < Duration::from_secs(4));
        assert!(cancel.load(Ordering::Acquire));
        let deadline = Instant::now() + Duration::from_secs(1);
        while !stopped.load(Ordering::Acquire) && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(stopped.load(Ordering::Acquire));
    }
}
