//! Time-based handoff of closed raw logs and archive transaction helpers.
use super::file_config::{FileLogConfig, RotationPolicy};
use jiff::{
    Timestamp, ZonedDateTime,
    civil::{Date, DateTime},
};
use serde::{Deserialize, Serialize};
use tracing_appender::rolling::{RollingFileAppender, Rotation};

use std::{
    fs::{self, File, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
    time::{Duration, Instant, SystemTime},
};

#[cfg(target_os = "linux")]
pub(super) mod linux;

#[derive(Clone, Serialize, Deserialize)]
struct ActiveState {
    id: String,
    #[serde(default = "first_sequence")]
    sequence: u64,
    started: SystemTime,
    deadline: Option<SystemTime>,
    date: String,
    stamp: String,
    #[serde(default)]
    pending: Option<String>,
    #[serde(default)]
    next: Option<Box<ActiveState>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    staged_inode: Option<u64>,
}

pub(super) fn state_path(config: &FileLogConfig) -> PathBuf {
    Path::new(&config.directory).join(format!(".{}.active.json", config.file_prefix))
}

pub(super) fn active_date(config: &FileLogConfig) -> io::Result<Option<String>> {
    let active = Path::new(&config.directory).join(&config.file_prefix);
    match fs::metadata(active) {
        Ok(metadata) if metadata.len() == 0 => return Ok(None),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
        _ => {}
    }
    match fs::read(state_path(config)) {
        Ok(bytes) => Ok(Some(serde_json::from_slice::<ActiveState>(&bytes)?.date)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

/// A pending rename belongs to the writer until its new active state is durable.
pub(super) fn pending_fragment(config: &FileLogConfig) -> io::Result<Option<String>> {
    match fs::read(state_path(config)) {
        Ok(bytes) => Ok(serde_json::from_slice::<ActiveState>(&bytes)?.pending),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

pub(super) fn sync_directory(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    File::open(path)?.sync_all()?;
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

pub(super) fn save_json(path: &Path, value: &impl Serialize) -> io::Result<()> {
    replace_json(path, value, true)
}

fn replace_json(path: &Path, value: &impl Serialize, durable: bool) -> io::Result<()> {
    let temporary = path.with_file_name(format!(
        "{}.tmp",
        path.file_name()
            .ok_or_else(|| io::Error::other("missing filename"))?
            .to_string_lossy()
    ));
    let mut file = OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .open(&temporary)?;
    serde_json::to_writer(&mut file, value)?;
    if durable {
        file.sync_all()?;
    }
    drop(file);
    fs::rename(&temporary, path)?;
    if durable {
        sync_directory(
            path.parent()
                .ok_or_else(|| io::Error::other("missing parent directory"))?,
        )?;
    }
    Ok(())
}

fn sampled_interval(base: Duration, jitter: f64) -> Duration {
    Duration::from_secs_f64(
        base.as_secs_f64() * (1.0 + (rand::random::<f64>() * 2.0 - 1.0) * jitter),
    )
    .max(Duration::from_nanos(1))
}

fn first_sequence() -> u64 {
    1
}

impl ActiveState {
    fn validate(&self) -> io::Result<()> {
        if self.id.is_empty()
            || self.sequence == 0
            || Date::strptime("%Y-%m-%d", &self.date).is_err()
            || DateTime::strptime("%Y-%m-%d-%H-%M-%S", &self.stamp).is_err()
            || self.pending.is_some() != self.next.is_some()
            || (self.staged_inode.is_some() && self.pending.is_none())
            || self.pending.as_ref().is_some_and(|name| {
                name.is_empty()
                    || name.contains(['/', '\\', ':', '\0'])
                    || name == "."
                    || name == ".."
            })
        {
            return Err(io::Error::other(
                "invalid active log state; original files retained",
            ));
        }
        if let Some(next) = &self.next {
            next.validate()?;
        }
        Ok(())
    }
    fn new(config: &FileLogConfig, now: SystemTime) -> io::Result<Self> {
        let local = ZonedDateTime::try_from(now).map_err(io::Error::other)?;
        let deadline = match config.rotation {
            RotationPolicy::Interval(base) => Some(
                now.checked_add(sampled_interval(base, config.rotation_jitter))
                    .ok_or_else(|| io::Error::other("rotation deadline overflow"))?,
            ),
            _ => None,
        };
        Ok(Self {
            id: uuid::Uuid::now_v7().to_string(),
            sequence: 1,
            started: now,
            deadline,
            date: local.strftime("%Y-%m-%d").to_string(),
            stamp: local.strftime("%Y-%m-%d-%H-%M-%S").to_string(),
            pending: None,
            next: None,
            staged_inode: None,
        })
    }
}

pub(super) fn closed_prefix(prefix: &str) -> String {
    format!(".{prefix}.closed.")
}

/// Owns the active pathname and hands closed files to the archive worker.
/// tracing-appender opens and writes the active file. Explicit handoff keeps
/// local calendar/interval policies and identifies exactly when it is closed.
pub(super) struct ActiveLogWriter {
    #[cfg(test)]
    pub(super) bench_flush_started: Option<Instant>,
    config: FileLogConfig,
    state: ActiveState,
    deadline: Option<Instant>,
    appender: Option<RollingFileAppender>,
    has_records: bool,
    state_dirty: bool,
    notifier: Option<Box<dyn Fn() + Send>>,
}

impl ActiveLogWriter {
    pub(super) fn new(config: &FileLogConfig) -> io::Result<Self> {
        Self::new_at(config, SystemTime::now())
    }

    pub(super) fn new_at(config: &FileLogConfig, now: SystemTime) -> io::Result<Self> {
        fs::create_dir_all(&config.directory)?;
        let path = Path::new(&config.directory).join(&config.file_prefix);
        let saved = match fs::read(state_path(config)) {
            Ok(json) => Some(serde_json::from_slice::<ActiveState>(&json)?),
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => return Err(error),
        };
        #[cfg(target_os = "linux")]
        let saved = saved.map(|state| linux::recover(config, state)).transpose()?;
        let (has_records, started) = match fs::metadata(&path) {
            Ok(metadata) if metadata.len() != 0 => (true, metadata.modified()?),
            Ok(_) => (false, now),
            Err(error) if error.kind() == io::ErrorKind::NotFound => (false, now),
            Err(error) => return Err(error),
        };
        let mut state = saved.map_or_else(|| ActiveState::new(config, started), Ok)?;
        state.validate()?;
        if state.staged_inode.is_some() {
            return Err(io::Error::other("pending Linux log rotation requires recovery on Linux"));
        }
        let state_dirty = state.pending.is_some() || !state_path(config).is_file();
        // Finish recovery of an existing writer's rotation journal if present.
        if let Some(target) = state.pending.take() {
            if Path::new(&config.directory).join(target).exists() {
                state = *state.next.take().expect("validated rotation journal");
            } else {
                state.next = None;
            }
        }
        if state.deadline.is_none() && matches!(config.rotation, RotationPolicy::Interval(_)) {
            state.deadline = ActiveState::new(config, state.started)?.deadline;
        }
        let deadline = Self::deadline(config, &state);
        let mut writer = Self {
            #[cfg(test)]
            bench_flush_started: None,
            config: config.clone(),
            state,
            deadline,
            appender: Some(Self::open(config)?),
            has_records,
            state_dirty,
            notifier: None,
        };
        writer.rotate_at(now)?;
        Ok(writer)
    }

    fn open(config: &FileLogConfig) -> io::Result<RollingFileAppender> {
        Self::open_named(config, &config.file_prefix)
    }

    fn open_named(config: &FileLogConfig, name: &str) -> io::Result<RollingFileAppender> {
        RollingFileAppender::builder()
            .rotation(Rotation::NEVER)
            .filename_prefix(name)
            .build(&config.directory)
            .map_err(io::Error::other)
    }

    fn deadline(config: &FileLogConfig, state: &ActiveState) -> Option<Instant> {
        let RotationPolicy::Interval(interval) = config.rotation else {
            return None;
        };
        let max = Duration::from_secs_f64(interval.as_secs_f64() * (1.0 + config.rotation_jitter));
        state.deadline.map(|deadline| {
            Instant::now()
                + deadline
                    .duration_since(SystemTime::now())
                    .unwrap_or_default()
                    .min(max)
        })
    }

    fn is_due(&self, now: SystemTime) -> io::Result<bool> {
        Ok(match self.config.rotation {
            RotationPolicy::Never => false,
            RotationPolicy::Interval(_) => self.deadline.is_some_and(|end| Instant::now() >= end),
            policy => {
                let current = ZonedDateTime::try_from(now).map_err(io::Error::other)?;
                let initial = Timestamp::try_from(self.state.started)
                    .map_err(io::Error::other)?
                    .to_zoned_datetime(current.time_zone().clone());
                current.date() > initial.date()
                    || (policy == RotationPolicy::Hourly
                        && current.date() == initial.date()
                        && current.hour() > initial.hour())
            }
        })
    }

    #[cfg(target_os = "linux")]
    pub(super) fn should_rotate(&self, buffered_records: u64) -> io::Result<bool> {
        if buffered_records == 0 && !self.has_records {
            return Ok(false);
        }
        self.is_due(SystemTime::now())
    }

    pub(super) fn rotate_if_due(&mut self) -> io::Result<()> {
        self.rotate_at(SystemTime::now())
    }

    pub(super) fn rotate_at(&mut self, now: SystemTime) -> io::Result<()> {
        let rotate = self.has_records && self.is_due(now)?;
        #[cfg(test)]
        let switch_started = self.bench_flush_started.take().unwrap_or_else(Instant::now);
        if rotate {
            let next = ActiveState::new(&self.config, now)?;
            let directory = Path::new(&self.config.directory);
            let target = directory.join(format!(
                "{}{}.{}",
                closed_prefix(&self.config.file_prefix),
                self.state.stamp,
                uuid::Uuid::now_v7()
            ));
            drop(self.appender.take());
            fs::rename(directory.join(&self.config.file_prefix), target)?;
            self.state = next;
            self.deadline = Self::deadline(&self.config, &self.state);
            self.has_records = false;
            self.state_dirty = true;
            if let Some(notify) = &self.notifier {
                notify();
            }
        }
        if self.appender.is_none() {
            self.appender = Some(Self::open(&self.config)?);
        }
        if self.state_dirty {
            replace_json(&state_path(&self.config), &self.state, false)?;
            self.state_dirty = false;
        }
        #[cfg(test)]
        if rotate {
            super::stress::rotation(switch_started.elapsed());
        }
        Ok(())
    }

    pub(super) fn set_rotation_notifier(&mut self, notifier: impl Fn() + Send + 'static) {
        self.notifier = Some(Box::new(notifier));
    }

    pub(super) fn sync_all(&self) -> io::Result<()> {
        OpenOptions::new()
            .write(true)
            .open(Path::new(&self.config.directory).join(&self.config.file_prefix))?
            .sync_all()
    }
}

impl Write for ActiveLogWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let count = self
            .appender
            .as_mut()
            .ok_or_else(|| io::Error::other("active log is unavailable"))?
            .write(bytes)?;
        self.has_records |= count != 0;
        Ok(count)
    }

    fn flush(&mut self) -> io::Result<()> {
        // BufWriter still owns data when it calls into Write; rotation is
        // invoked by the sink only after a complete-record flush.
        Ok(())
    }
}
