use std::sync::{Arc, OnceLock};
use std::{io, thread};

use tokio::sync::mpsc;
#[cfg(any(feature = "file-logging", test))]
use tokio::sync::oneshot;

use super::event::CapturedEvent;
use super::model::{effective_batch_size, get_log_queue, log_queue_capacity_for_batch_size};

#[cfg(feature = "file-logging")]
use super::file::FileLogQueue;

static DISPATCHER: OnceLock<Option<Dispatcher>> = OnceLock::new();

pub(super) struct Dispatcher {
    sender: mpsc::UnboundedSender<Command>,
    #[cfg(all(test, feature = "file-logging"))]
    stats: Arc<IngressStats>,
}

struct PendingEvent {
    event: Arc<CapturedEvent>,
    #[cfg(feature = "file-logging")]
    file: Option<Arc<FileLogQueue>>,
    #[cfg(feature = "file-logging")]
    bytes: usize,
}

enum Command {
    Event(PendingEvent),
    Console(Option<mpsc::Sender<Arc<CapturedEvent>>>),
    #[cfg(any(feature = "file-logging", test))]
    Barrier(oneshot::Sender<()>),
}

pub(super) fn batch_limit() -> usize {
    log_queue_capacity_for_batch_size(effective_batch_size())
        .unwrap_or(super::model::MAX_LOG_QUEUE_CAPACITY)
}

pub(super) fn dispatcher() -> Option<&'static Dispatcher> {
    DISPATCHER
        .get_or_init(|| match Dispatcher::start() {
            Ok(dispatcher) => Some(dispatcher),
            Err(error) => {
                eprintln!("service-daemon log dispatcher failed to start: {error}");
                None
            }
        })
        .as_ref()
}

impl Dispatcher {
    fn start() -> io::Result<Self> {
        let (sender, receiver) = mpsc::unbounded_channel();
        let runtime = tokio::runtime::Builder::new_current_thread().build()?;
        #[cfg(all(test, feature = "file-logging"))]
        let stats = Arc::new(IngressStats::default());
        #[cfg(all(test, feature = "file-logging"))]
        let worker_stats = Arc::clone(&stats);
        thread::Builder::new()
            .name("service-daemon-log-dispatch".into())
            .spawn(move || {
                runtime.block_on(run(
                    receiver,
                    #[cfg(all(test, feature = "file-logging"))]
                    worker_stats,
                ));
            })?;
        Ok(Self {
            sender,
            #[cfg(all(test, feature = "file-logging"))]
            stats,
        })
    }

    pub fn submit(&self, event: CapturedEvent) {
        #[cfg(feature = "file-logging")]
        let bytes = event.retained_bytes();
        let event = Arc::new(event);

        #[cfg(all(test, feature = "file-logging"))]
        self.stats.push(bytes);
        let enqueue = |#[cfg(feature = "file-logging")] file| {
            self.sender
                .send(Command::Event(PendingEvent {
                    event,
                    #[cfg(feature = "file-logging")]
                    file,
                    #[cfg(feature = "file-logging")]
                    bytes,
                }))
                .is_ok()
        };

        #[cfg(feature = "file-logging")]
        let accepted = match super::file::current_file_queue() {
            Some(file) => file.admit(bytes, |admitted| {
                enqueue(admitted.then(|| Arc::clone(&file)))
            }),
            None => enqueue(None),
        };
        #[cfg(not(feature = "file-logging"))]
        let accepted = enqueue();
        if !accepted {
            #[cfg(all(test, feature = "file-logging"))]
            self.stats.pop(bytes);
            eprintln!("service-daemon log dispatcher disconnected");
        }
    }

    pub fn console(&self, sender: Option<mpsc::Sender<Arc<CapturedEvent>>>) {
        let _ = self.sender.send(Command::Console(sender));
    }

    #[cfg(any(feature = "file-logging", test))]
    pub fn barrier(&self) -> oneshot::Receiver<()> {
        let (sender, receiver) = oneshot::channel();
        let _ = self.sender.send(Command::Barrier(sender));
        receiver
    }

    #[cfg(all(test, feature = "file-logging"))]
    pub fn peak_ingress_bytes(&self) -> usize {
        self.stats.peak.load(std::sync::atomic::Ordering::Relaxed)
    }
}

async fn run(
    mut receiver: mpsc::UnboundedReceiver<Command>,
    #[cfg(all(test, feature = "file-logging"))] stats: Arc<IngressStats>,
) {
    let mut console = None;
    let limit = batch_limit();
    let mut commands = Vec::with_capacity(limit.min(512));
    let mut events = Vec::with_capacity(limit.min(512));

    while receiver.recv_many(&mut commands, limit).await != 0 {
        #[cfg(all(test, feature = "file-logging"))]
        for command in &commands {
            if let Command::Event(pending) = command {
                stats.pop(pending.event.retained_bytes());
            }
        }
        for command in commands.drain(..) {
            match command {
                Command::Event(pending) => events.push(pending),
                control => {
                    forward(&mut events, console.as_ref()).await;
                    match control {
                        Command::Console(sender) => console = sender,
                        #[cfg(any(feature = "file-logging", test))]
                        Command::Barrier(done) => {
                            let _ = done.send(());
                        }
                        Command::Event(_) => unreachable!(),
                    }
                }
            }
        }
        forward(&mut events, console.as_ref()).await;
    }
}

async fn forward(
    events: &mut Vec<PendingEvent>,
    console: Option<&mpsc::Sender<Arc<CapturedEvent>>>,
) {
    for pending in events.iter() {
        let event = &pending.event;
        if event.console
            && let Some(console) = console
            && console.try_send(Arc::clone(event)).is_err()
        {
            super::services::record_console_drop();
        }

        if event.diagnostics {
            let diagnostics = get_log_queue();
            if diagnostics.tx.receiver_count() > 0 {
                let _ = diagnostics.tx.send(Arc::new(event.project()));
            }
        }
    }

    #[cfg(feature = "file-logging")]
    for pending in events.drain(..) {
        if let Some(file) = pending.file {
            file.forward(pending.event, pending.bytes).await;
        }
    }
    #[cfg(not(feature = "file-logging"))]
    events.clear();
}

#[cfg(all(test, feature = "file-logging"))]
#[derive(Default)]
struct IngressStats {
    bytes: std::sync::atomic::AtomicUsize,
    peak: std::sync::atomic::AtomicUsize,
}

#[cfg(all(test, feature = "file-logging"))]
impl IngressStats {
    fn push(&self, bytes: usize) {
        use std::sync::atomic::Ordering::Relaxed;
        self.peak
            .fetch_max(self.bytes.fetch_add(bytes, Relaxed) + bytes, Relaxed);
    }

    fn pop(&self, bytes: usize) {
        self.bytes
            .fetch_sub(bytes, std::sync::atomic::Ordering::Relaxed);
    }
}

pub(super) fn is_initialized() -> bool {
    DISPATCHER.get().is_some()
}
