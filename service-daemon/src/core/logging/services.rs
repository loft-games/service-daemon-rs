use std::cell::Cell;
use std::io::{self, IsTerminal, stderr};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread::{self, JoinHandle};

use jiff::Timestamp;
use parking_lot::Mutex;
use tokio::sync::mpsc;
use tracing_appender::non_blocking::NonBlockingBuilder;
use tracing_subscriber::{fmt, prelude::*};

use crate::{ServicePriority, service};

use super::dispatch::{batch_limit, dispatcher};
use super::event::CapturedEvent;

static CONSOLE: Mutex<Option<ConsoleWorker>> = Mutex::new(None);
static CONSOLE_DROPPED: AtomicU64 = AtomicU64::new(0);

thread_local! {
    static RECORD_TIME: Cell<Timestamp> = const { Cell::new(Timestamp::UNIX_EPOCH) };
}

struct RecordTime;

impl fmt::time::FormatTime for RecordTime {
    fn format_time(&self, writer: &mut fmt::format::Writer<'_>) -> std::fmt::Result {
        write!(writer, "{}", RECORD_TIME.get())
    }
}

pub(super) fn record_console_drop() {
    CONSOLE_DROPPED.fetch_add(1, Ordering::Relaxed);
}

struct ConsoleWorker {
    thread: JoinHandle<()>,
}

impl ConsoleWorker {
    fn start() -> io::Result<Self> {
        let (sender, mut receiver) = mpsc::channel::<Arc<CapturedEvent>>(batch_limit());
        let dispatch =
            dispatcher().ok_or_else(|| io::Error::other("log dispatcher unavailable"))?;
        let thread = thread::Builder::new()
            .name("service-daemon-console-format".into())
            .spawn(move || {
                let (writer, guard) = NonBlockingBuilder::default()
                    .thread_name("service-daemon-console")
                    .buffered_lines_limit(batch_limit())
                    .finish(stderr());
                let dropped = writer.error_counter();
                let subscriber = tracing_subscriber::registry().with(
                    fmt::layer()
                        .with_ansi(stderr().is_terminal())
                        .with_timer(RecordTime)
                        .with_writer(writer),
                );
                // Registry parent release looks up the current dispatcher.
                let subscriber = tracing::Dispatch::new(subscriber);
                tracing::dispatcher::with_default(&subscriber, || {
                    while let Some(event) = receiver.blocking_recv() {
                        RECORD_TIME.set(event.timestamp);
                        event.render(&subscriber);
                    }
                });
                CONSOLE_DROPPED.fetch_add(dropped.dropped_lines() as u64, Ordering::Relaxed);
                drop(guard);
            })?;
        dispatch.console(Some(sender));
        Ok(Self { thread })
    }
}

pub(super) fn init_with_console<T, E>(init: impl FnOnce() -> Result<T, E>) -> Result<T, E> {
    let mut console = CONSOLE.lock();
    let started = console.is_none();
    if started {
        match ConsoleWorker::start() {
            Ok(worker) => *console = Some(worker),
            Err(error) => eprintln!("service-daemon console failed to start: {error}"),
        }
    }

    let result = init();
    if started
        && result.is_err()
        && console.take().is_some()
        && let Some(dispatch) = dispatcher()
    {
        dispatch.console(None);
    }
    result
}

#[service(priority = ServicePriority::SYSTEM, tags = ["__log__"])]
pub async fn log_service() -> anyhow::Result<()> {
    {
        let mut console = CONSOLE.lock();
        if console.is_none() {
            *console = Some(ConsoleWorker::start()?);
        }
    }
    service_daemon::wait_shutdown().await;
    let worker = {
        let mut console = CONSOLE.lock();
        let worker = console.take();
        if worker.is_some()
            && let Some(dispatch) = dispatcher()
        {
            dispatch.console(None);
        }
        worker
    };
    if let Some(worker) = worker {
        tokio::task::spawn_blocking(move || worker.thread.join())
            .await?
            .map_err(|_| anyhow::anyhow!("console log worker panicked"))?;
    }
    Ok(())
}

#[cfg(all(test, feature = "file-logging"))]
pub(super) fn console_drops() -> u64 {
    CONSOLE_DROPPED.load(Ordering::Relaxed)
}
