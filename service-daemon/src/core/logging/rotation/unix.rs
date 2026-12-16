use std::io::BufWriter;
use std::os::unix::fs::MetadataExt;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, Sender, TryRecvError, channel};
use std::thread::{self, JoinHandle};

use super::*;
use crate::core::logging::file::FileLogQueue;

type LogBuffer = BufWriter<ActiveLogWriter>;

enum Command {
    Prepare(Box<ActiveState>),
    Retire {
        writer: Box<LogBuffer>,
        records: u64,
    },
}

/// Prepares and retires one file at a time. The appender can continue writing
/// its current file while preparation or retirement is waiting on the disk.
pub(in crate::core::logging) struct UnixRotation {
    commands: Sender<Command>,
    prepared: Receiver<LogBuffer>,
    preparing: bool,
    worker: JoinHandle<io::Result<()>>,
}

impl UnixRotation {
    pub fn start(
        config: FileLogConfig,
        queue: Arc<FileLogQueue>,
        notify: impl Fn() + Send + 'static,
    ) -> io::Result<Self> {
        let (commands, requests) = channel();
        let (ready, prepared) = channel();
        let worker = thread::Builder::new()
            .name("service-daemon-log-rotation".into())
            .spawn(move || run(config, &queue, requests, ready, notify))?;
        Ok(Self {
            commands,
            prepared,
            preparing: false,
            worker,
        })
    }

    pub fn poll(&mut self, writer: &mut LogBuffer, records: &mut u64) -> io::Result<()> {
        match self.prepared.try_recv() {
            Ok(next) => {
                #[cfg(test)]
                let start = Instant::now();
                let previous = std::mem::replace(writer, next);
                let retire = Command::Retire {
                    writer: Box::new(previous),
                    records: *records,
                };
                if let Err(error) = self.commands.send(retire) {
                    if let Command::Retire { writer: previous, .. } = error.0 {
                        *writer = *previous;
                    }
                    return Err(worker_disconnected());
                }
                *records = 0;
                self.preparing = false;
                #[cfg(test)]
                super::super::stress::rotation(start.elapsed());
            }
            Err(TryRecvError::Empty) => {
                if !self.preparing && writer.get_ref().should_rotate(*records)? {
                    self.commands
                        .send(Command::Prepare(Box::new(writer.get_ref().state.clone())))
                        .map_err(|_| worker_disconnected())?;
                    self.preparing = true;
                }
            }
            Err(TryRecvError::Disconnected) => return Err(worker_disconnected()),
        }
        Ok(())
    }

    pub fn finish(self) -> io::Result<()> {
        drop(self.commands);
        drop(self.prepared);
        self.worker
            .join()
            .map_err(|_| io::Error::other("log rotation worker panicked"))?
    }
}

fn worker_disconnected() -> io::Error {
    io::Error::other("log rotation worker disconnected")
}

fn run(
    config: FileLogConfig,
    queue: &FileLogQueue,
    requests: Receiver<Command>,
    ready: Sender<LogBuffer>,
    notify: impl Fn(),
) -> io::Result<()> {
    let mut handoff = None;
    while let Ok(command) = requests.recv() {
        match command {
            Command::Prepare(previous) => {
                let now = SystemTime::now();
                let mut journal = (*previous).clone();
                let target = format!(
                    "{}{}.{}",
                    closed_prefix(&config.file_prefix),
                    previous.stamp,
                    uuid::Uuid::now_v7()
                );
                let next = ActiveState::new(&config, now)?;
                journal.pending = Some(target);
                journal.next = Some(Box::new(next.clone()));
                let paths = HandoffPaths::new(&config, &journal)?;
                let appender = queue.retry_io(|| {
                    let appender = ActiveLogWriter::open_named(&config, &paths.staged_name)?;
                    journal.staged_inode = Some(fs::metadata(&paths.staged)?.ino());
                    replace_json(&state_path(&config), &journal, false)?;
                    Ok(appender)
                })?;
                let writer = ActiveLogWriter {
                    #[cfg(test)]
                    bench_flush_started: None,
                    config: config.clone(),
                    deadline: ActiveLogWriter::deadline(&config, &next),
                    state: next,
                    appender: Some(appender),
                    has_records: false,
                    state_dirty: false,
                    notifier: None,
                };
                handoff = Some((*previous, journal, paths));
                if ready
                    .send(BufWriter::with_capacity(super::super::file::FILE_WRITE_BUFFER, writer))
                    .is_err()
                {
                    break;
                }
                queue.wake_rotation();
            }
            Command::Retire { mut writer, records } => {
                let (_, journal, paths) = handoff
                    .take()
                    .ok_or_else(|| io::Error::other("missing log rotation journal"))?;
                #[cfg(test)]
                let start = Instant::now();
                queue.retry_io(|| writer.flush())?;
                queue.confirm_written(records);
                drop(writer);
                queue.retry_io(|| publish(&config, &journal, &paths, exchange_paths))?;
                notify();
                #[cfg(test)]
                super::super::stress::retirement(start.elapsed());
            }
        }
    }
    // Shutdown can race with preparation. Without a Retire command the
    // staged file was never written, and the original writer is still active.
    if let Some((previous, _, paths)) = handoff {
        replace_json(&state_path(&config), &previous, false)?;
        fs::remove_file(paths.staged)?;
    }
    Ok(())
}

struct HandoffPaths {
    active: PathBuf,
    closed: PathBuf,
    staged: PathBuf,
    staged_name: String,
}

impl HandoffPaths {
    fn new(config: &FileLogConfig, journal: &ActiveState) -> io::Result<Self> {
        let name = journal
            .pending
            .as_deref()
            .ok_or_else(|| io::Error::other("missing closed log name"))?;
        let prefix = closed_prefix(&config.file_prefix);
        let suffix = name
            .strip_prefix(&prefix)
            .ok_or_else(|| io::Error::other("invalid closed log name"))?;
        let staged_name = format!(".{}.staged.{suffix}", config.file_prefix);
        let directory = Path::new(&config.directory);
        Ok(Self {
            active: directory.join(&config.file_prefix),
            closed: directory.join(name),
            staged: directory.join(&staged_name),
            staged_name,
        })
    }
}

fn inode(path: &Path) -> io::Result<Option<u64>> {
    match fs::metadata(path) {
        Ok(metadata) => Ok(Some(metadata.ino())),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

#[cfg(any(target_os = "linux", target_vendor = "apple"))]
fn exchange_paths(active: &Path, staged: &Path) -> io::Result<bool> {
    use rustix::fs::{CWD, RenameFlags, renameat_with};
    use rustix::io::Errno;

    match renameat_with(CWD, active, CWD, staged, RenameFlags::EXCHANGE) {
        Ok(()) => Ok(true),
        Err(Errno::INVAL | Errno::OPNOTSUPP | Errno::NOSYS) => Ok(false),
        // Darwin distinguishes ENOTSUP from EOPNOTSUPP.
        #[cfg(target_vendor = "apple")]
        Err(Errno::NOTSUP) => Ok(false),
        Err(error) => Err(error.into()),
    }
}

#[cfg(not(any(target_os = "linux", target_vendor = "apple")))]
fn exchange_paths(_: &Path, _: &Path) -> io::Result<bool> {
    Ok(false)
}

fn publish(
    config: &FileLogConfig,
    journal: &ActiveState,
    paths: &HandoffPaths,
    exchange: impl FnOnce(&Path, &Path) -> io::Result<bool>,
) -> io::Result<()> {
    let staged_inode = journal
        .staged_inode
        .ok_or_else(|| io::Error::other("missing staged log inode"))?;
    let next = journal
        .next
        .as_deref()
        .ok_or_else(|| io::Error::other("missing new active log state"))?;
    if inode(&paths.active)? == Some(staged_inode) {
        if inode(&paths.staged)?.is_some() {
            fs::rename(&paths.staged, &paths.closed)?;
        }
    } else if inode(&paths.staged)? == Some(staged_inode) {
        if inode(&paths.closed)?.is_some() {
            // A previous attempt used the two-rename fallback.
            if inode(&paths.active)?.is_some() {
                return Err(io::Error::other("active and retired logs both exist before publication"));
            }
            fs::rename(&paths.staged, &paths.active)?;
        } else if exchange(&paths.active, &paths.staged)? {
            fs::rename(&paths.staged, &paths.closed)?;
        } else {
            fs::rename(&paths.active, &paths.closed)?;
            fs::rename(&paths.staged, &paths.active)?;
        }
    } else {
        return Err(io::Error::other("staged log inode is missing"));
    }
    if inode(&paths.closed)?.is_none() {
        return Err(io::Error::other("retired log is missing"));
    }
    replace_json(&state_path(config), next, false)
}

pub(super) fn recover(config: &FileLogConfig, mut state: ActiveState) -> io::Result<ActiveState> {
    state.validate()?;
    if state.staged_inode.is_some() {
        publish(config, &state, &HandoffPaths::new(config, &state)?, exchange_paths)?;
        state = *state.next.take().ok_or_else(|| io::Error::other("missing new active log state"))?;
    }
    Ok(state)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TestDirectory(PathBuf);

    impl Drop for TestDirectory {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn recovers_both_files_at_each_publication_step() -> anyhow::Result<()> {
        #[derive(Clone, Copy, Debug)]
        enum Publication {
            Pending,
            WithoutExchange,
            Exchanged,
            BetweenRenames,
            Published,
        }

        for step in [
            Publication::Pending,
            Publication::WithoutExchange,
            Publication::Exchanged,
            Publication::BetweenRenames,
            Publication::Published,
        ] {
            let folder = TestDirectory(std::env::temp_dir().join(uuid::Uuid::now_v7().to_string()));
            fs::create_dir(&folder.0)?;
            let config = FileLogConfig::new(folder.0.to_string_lossy(), "latest.log");
            let now = SystemTime::now();
            let mut journal = ActiveState::new(&config, now)?;
            let next = ActiveState::new(&config, now)?;
            journal.pending = Some(format!("{}fragment", closed_prefix(&config.file_prefix)));
            journal.next = Some(Box::new(next.clone()));
            let paths = HandoffPaths::new(&config, &journal)?;
            fs::write(&paths.active, b"old\n")?;
            fs::write(&paths.staged, b"new\n")?;
            journal.staged_inode = inode(&paths.staged)?;
            replace_json(&state_path(&config), &journal, false)?;

            match step {
                Publication::Pending => {}
                Publication::WithoutExchange => {
                    publish(&config, &journal, &paths, |_, _| Ok(false))?;
                    assert!(super::super::pending_fragment(&config)?.is_none());
                }
                Publication::Exchanged => {
                    // Construct the post-exchange state even on filesystems
                    // that cannot perform an atomic exchange.
                    let previous = folder.0.join("previous");
                    fs::rename(&paths.active, &previous)?;
                    fs::rename(&paths.staged, &paths.active)?;
                    fs::rename(previous, &paths.staged)?;
                }
                Publication::BetweenRenames => fs::rename(&paths.active, &paths.closed)?,
                Publication::Published => {
                    fs::rename(&paths.active, &paths.closed)?;
                    fs::rename(&paths.staged, &paths.active)?;
                }
            }
            let active = recover(&config, journal.clone())?;
            assert_eq!(active.id, next.id, "{step:?}");
            assert_eq!(recover(&config, journal)?.id, next.id);
            assert_eq!(fs::read(&paths.active)?, b"new\n");
            assert_eq!(fs::read(&paths.closed)?, b"old\n");
            assert!(!paths.staged.exists());
            assert!(super::super::pending_fragment(&config)?.is_none());
        }
        Ok(())
    }
}
