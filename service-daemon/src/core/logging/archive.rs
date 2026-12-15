//! Incremental archive scheduler and durable provenance for recompressed output.
use super::{
    file_config::{FileLogCompression, FileLogConfig},
    rotation::{active_date, closed_prefix, pending_fragment, save_json, sync_directory},
};
use self::input::{FileIdentity, InputDirectory, SourceBytes};
use flate2::{Compression, read::MultiGzDecoder, write::GzEncoder};
use jiff::{
    ZonedDateTime,
    civil::{Date, DateTime},
    tz::{AmbiguousOffset, TimeZone},
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs::{self, File, OpenOptions},
    io::{self, BufRead, BufReader, Read, Write},
    path::{Path, PathBuf},
    sync::{Arc, atomic::{AtomicBool, Ordering}},
    time::{Duration, Instant, SystemTime},
};

const BLOCK: usize = 64 * 1024;
pub(super) const SCAN_INTERVAL: Duration = Duration::from_secs(60);

fn local_day_end(day: Date) -> Option<SystemTime> {
    let midnight = day.tomorrow().ok()?.at(0, 0, 0, 0);
    let timezone = TimeZone::system();
    let ambiguous = timezone.to_ambiguous_timestamp(midnight);
    let end = if matches!(ambiguous.offset(), AmbiguousOffset::Gap { .. }) {
        // The transition ends the gap, even when its offset change skips a
        // whole date or includes seconds. Do not round it to a clock minute.
        timezone
            .following(ambiguous.earlier().ok()?)
            .next()?
            .timestamp()
    } else {
        // Preserve the later instant when the next midnight occurs twice.
        ambiguous.later().ok()?
    };
    end.try_into().ok()
}

pub(super) fn rotated_log_name(prefix: &str, period: &str, sequence: Option<u32>) -> String {
    let (stem, extension) = split_extension(prefix);
    match sequence {
        Some(sequence) => format!("{stem}.{period}.{sequence}{extension}"),
        None => format!("{stem}.{period}{extension}"),
    }
}
fn closed_segment<'a>(prefix: &str, name: &'a str) -> Option<(&'a str, &'a str)> {
    let (stamp, id) = name.strip_prefix(&closed_prefix(prefix))?.split_once('.')?;
    DateTime::strptime("%Y-%m-%d-%H-%M-%S", stamp).ok()?;
    uuid::Uuid::parse_str(id).ok()?;
    Some((stamp, id))
}

fn split_extension(prefix: &str) -> (&str, &str) {
    match prefix.rfind('.') {
        Some(index) if index > 0 && index + 1 < prefix.len() => prefix.split_at(index),
        _ => (prefix, ""),
    }
}
fn component(name: &str) -> bool {
    !name.is_empty() && name != "." && name != ".." && !name.contains(['/', '\\', ':', '\0'])
}
fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}
fn decode(value: &str) -> io::Result<String> {
    if !value.is_ascii() || !value.len().is_multiple_of(2) {
        return Err(io::Error::other("invalid legacy filename encoding"));
    }
    let bytes = (0..value.len())
        .step_by(2)
        .map(|at| u8::from_str_radix(&value[at..at + 2], 16).map_err(io::Error::other))
        .collect::<io::Result<Vec<_>>>()?;
    let name = String::from_utf8(bytes).map_err(io::Error::other)?;
    if !component(&name) {
        return Err(io::Error::other("invalid legacy filename"));
    }
    Ok(name)
}

fn salvage_strings(bytes: &[u8], key: &str) -> Vec<String> {
    let text = String::from_utf8_lossy(bytes);
    let marker = format!("\"{key}\":");
    text.match_indices(&marker)
        .filter_map(|(position, _)| {
            serde_json::Deserializer::from_str(&text[position + marker.len()..])
                .into_iter::<String>()
                .next()
                .and_then(Result::ok)
        })
        .collect()
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
enum Stage {
    Fragment,
    Daily,
    Monthly,
}
impl Stage {
    fn index(self) -> usize {
        match self {
            Self::Fragment => 0,
            Self::Daily => 1,
            Self::Monthly => 2,
        }
    }
}
#[derive(Clone, Debug, Serialize, Deserialize)]
struct Source {
    name: String,
    gzip: bool,
    length: u64,
    modified: SystemTime,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    identity: Option<FileIdentity>,
}
impl Source {
    fn open(&self, directory: &InputDirectory) -> io::Result<(File, FileIdentity)> {
        let (file, metadata, identity) = directory.open(&self.name)?;
        if metadata.len() != self.length
            || metadata.modified()? != self.modified
            || self.identity.is_some_and(|expected| expected != identity)
        {
            return Err(io::Error::other("archive input identity changed"));
        }
        Ok((file, identity))
    }
}
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
struct Cursor {
    source: usize,
    offset: u64,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
struct Output {
    name: String,
    sha256: String,
    length: u64,
    end: Cursor,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
struct ArchiveWait {
    until: SystemTime,
    limit: Duration,
}
impl ArchiveWait {
    fn sample(limit: Duration) -> io::Result<Self> {
        let nanos = rand::random_range(0..=limit.as_nanos());
        let delay = Duration::new(
            (nanos / 1_000_000_000) as u64,
            (nanos % 1_000_000_000) as u32,
        );
        Ok(Self {
            until: SystemTime::now()
                .checked_add(delay)
                .ok_or_else(|| io::Error::other("archive jitter deadline overflow"))?,
            limit,
        })
    }
    fn deadline(&self) -> io::Result<Instant> {
        let remaining = self
            .until
            .duration_since(SystemTime::now())
            .unwrap_or_default();
        Instant::now()
            .checked_add(remaining.min(self.limit))
            .ok_or_else(|| io::Error::other("archive jitter exceeds the monotonic clock range"))
    }
}
#[derive(Clone, Debug, Serialize, Deserialize)]
struct Manifest {
    version: u32,
    id: String,
    stage: Stage,
    date: String,
    sources: Vec<Source>,
    outputs: Vec<Output>,
    cursor: Cursor,
    pending: Option<Output>,
    complete: bool,
    cleaned: bool,
    #[serde(default)]
    cleaned_sources: usize,
    level: u32,
    volume_size: u64,
    #[serde(default)]
    split_raw: bool,
    #[serde(default)]
    plain: bool,
    #[serde(default)]
    wait: Option<ArchiveWait>,
    #[serde(default)]
    volume_jitter: Duration,
}
impl Manifest {
    fn validate(&self) -> io::Result<()> {
        let valid_cursor = |cursor: Cursor| {
            cursor.source <= self.sources.len()
                && (cursor.source < self.sources.len() || cursor.offset == 0)
        };
        let mut previous = Cursor::default();
        let mut names = HashSet::new();
        let ranges_valid = self
            .outputs
            .iter()
            .chain(self.pending.iter())
            .all(|output| {
                let valid = valid_cursor(output.end)
                    && output.end >= previous
                    && names.insert(&output.name)
                    && !self.sources.iter().any(|source| source.name == output.name);
                previous = output.end;
                valid
            });
        let date_valid = match self.stage {
            Stage::Monthly => Date::strptime("%Y-%m-%d", format!("{}-01", self.date)).is_ok(),
            _ => Date::strptime("%Y-%m-%d", &self.date).is_ok(),
        };
        if self.version != 2
            || !component(&self.id)
            || (self.split_raw && (self.stage != Stage::Fragment || self.sources.len() != 1))
            || (self.plain && !self.split_raw)
            || self.level > 9
            || self.volume_size == 0
            || Instant::now().checked_add(self.volume_jitter).is_none()
            || SystemTime::now().checked_add(self.volume_jitter).is_none()
            || self.wait.as_ref().is_some_and(|wait| {
                Instant::now().checked_add(wait.limit).is_none()
                    || SystemTime::now().checked_add(wait.limit).is_none()
            })
            || self.sources.is_empty()
            || !valid_cursor(self.cursor)
            || !ranges_valid
            || !date_valid
            || self
                .outputs
                .last()
                .map_or(Cursor::default(), |output| output.end)
                != self.cursor
            || self.cleaned_sources > self.cursor.source
            || (self.complete && self.pending.is_some())
            || (self.complete && self.cursor.source != self.sources.len())
            || (self.cleaned && (!self.complete || self.cleaned_sources != self.sources.len()))
            || self
                .sources
                .iter()
                .map(|source| &source.name)
                .collect::<HashSet<_>>()
                .len()
                != self.sources.len()
            || self.sources.iter().any(|source| !component(&source.name))
            || self
                .outputs
                .iter()
                .chain(self.pending.iter())
                .any(|output| {
                    !component(&output.name)
                        || output.sha256.len() != 64
                        || !output.sha256.bytes().all(|byte| byte.is_ascii_hexdigit())
                        || output.end.source > self.sources.len()
                })
        {
            return Err(io::Error::other("invalid archive manifest"));
        }
        Ok(())
    }
}

struct HashedWriter {
    file: File,
    hash: Sha256,
    bytes: u64,
}
impl Write for HashedWriter {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        let written = self.file.write(data)?;
        self.hash.update(&data[..written]);
        self.bytes += written as u64;
        Ok(written)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}
enum ArchiveEncoder {
    Gzip(GzEncoder<HashedWriter>),
    Plain(HashedWriter),
}

impl ArchiveEncoder {
    fn output(&self) -> &HashedWriter {
        match self {
            Self::Gzip(encoder) => encoder.get_ref(),
            Self::Plain(writer) => writer,
        }
    }

    fn finish(self) -> io::Result<HashedWriter> {
        match self {
            Self::Gzip(encoder) => encoder.finish(),
            Self::Plain(writer) => Ok(writer),
        }
    }

    fn write_all(&mut self, bytes: &[u8]) -> io::Result<()> {
        match self {
            Self::Gzip(encoder) => encoder.write_all(bytes),
            Self::Plain(writer) => writer.write_all(bytes),
        }
    }
}

struct Reader {
    stream: Box<dyn BufRead + Send>,
    skip: u64,
}
struct Verify {
    next: usize,
    file: Option<File>,
    hash: Sha256,
    bytes: u64,
}
struct Job {
    manifest: Manifest,
    path: PathBuf,
    directory: PathBuf,
    inputs: Arc<InputDirectory>,
    cursor: Cursor,
    reader: Option<Reader>,
    encoder: Option<ArchiveEncoder>,
    verify: Option<Verify>,
    cleanup: usize,
    reserved: HashSet<String>,
    wake: Instant,
    waiting: bool,
}
impl Job {
    fn load(store: &ArchiveStore, path: PathBuf) -> io::Result<Self> {
        let manifest: Manifest = serde_json::from_slice(&fs::read(&path)?)?;
        manifest.validate()?;
        if path.file_stem().and_then(|name| name.to_str()) != Some(&manifest.id) {
            return Err(io::Error::other(
                "archive manifest identity differs from filename",
            ));
        }
        let cursor = manifest.cursor;
        let cleanup = manifest.cleaned_sources;
        let wake = manifest
            .wait
            .as_ref()
            .map(ArchiveWait::deadline)
            .transpose()?
            .unwrap_or_else(Instant::now);
        let mut reserved = HashSet::new();
        for entry in fs::read_dir(
            path.parent()
                .ok_or_else(|| io::Error::other("missing transaction directory"))?,
        )? {
            let entry = entry?;
            if entry
                .path()
                .extension()
                .is_some_and(|extension| extension == "json")
            {
                let bytes = fs::read(entry.path())?;
                if let Ok(other) = serde_json::from_slice::<Manifest>(&bytes) {
                    reserved.extend(
                        other
                            .outputs
                            .iter()
                            .chain(other.pending.iter())
                            .map(|output| output.name.clone()),
                    );
                    reserved.extend(other.sources.iter().map(|source| source.name.clone()));
                } else {
                    reserved.extend(
                        salvage_strings(&bytes, "name")
                            .into_iter()
                            .filter(|name| component(name)),
                    );
                }
            }
        }

        Ok(Self {
            manifest,
            path,
            directory: store.directory.clone(),
            inputs: Arc::clone(&store.inputs),
            cursor,
            reader: None,
            encoder: None,
            verify: Some(Verify {
                next: 0,
                file: None,
                hash: Sha256::new(),
                bytes: 0,
            }),
            cleanup,
            reserved,
            wake,
            waiting: false,
        })
    }
    fn temporary(&self) -> PathBuf {
        self.path.with_extension("gz.tmp")
    }
    fn persist(&self) -> io::Result<()> {
        save_json(&self.path, &self.manifest)
    }
    fn verify_step(&mut self) -> io::Result<bool> {
        let Some(verify) = self.verify.as_mut() else {
            return Ok(false);
        };
        let output = self.manifest.outputs.get(verify.next).or(
            if verify.next == self.manifest.outputs.len() {
                self.manifest.pending.as_ref()
            } else {
                None
            },
        );
        let Some(output) = output else {
            self.verify = None;
            return Ok(false);
        };
        if verify.file.is_none() {
            let final_path = self.directory.join(&output.name);
            let path = if final_path.exists() {
                final_path
            } else if verify.next == self.manifest.outputs.len() {
                self.path.with_extension("gz.tmp")
            } else {
                final_path
            };
            verify.file = Some(File::open(path)?);
        }
        let mut buffer = [0; BLOCK];
        let count = verify
            .file
            .as_mut()
            .ok_or_else(|| io::Error::other("verification file missing"))?
            .read(&mut buffer)?;
        if count > 0 {
            verify.hash.update(&buffer[..count]);
            verify.bytes += count as u64;
            return Ok(true);
        }
        if verify.bytes != output.length || hex(&verify.hash.clone().finalize()) != output.sha256 {
            return Err(io::Error::other(format!(
                "archive content mismatch: {}",
                output.name
            )));
        }
        verify.file = None;
        verify.hash = Sha256::new();
        verify.bytes = 0;
        verify.next += 1;
        Ok(true)
    }
    fn recover_pending(&mut self) -> io::Result<()> {
        if let Some(output) = self.manifest.pending.take() {
            let target = self.directory.join(&output.name);
            if !target.exists() {
                fs::rename(self.temporary(), &target)?;
                sync_directory(&self.directory)?;
            }
            self.manifest.cursor = output.end;
            self.cursor = output.end;
            self.manifest.outputs.push(output);
            self.persist()?;
        }
        Ok(())
    }
    fn output_name(&self) -> io::Result<String> {
        let prefix = self
            .path
            .parent()
            .and_then(|path| path.file_name())
            .and_then(|name| name.to_str())
            .ok_or_else(|| io::Error::other("archive namespace missing"))?;
        let prefix = decode(prefix)?;
        if self.manifest.split_raw {
            let (stamp, id) = closed_segment(&prefix, &self.manifest.sources[0].name)
                .ok_or_else(|| io::Error::other("invalid closed raw log name"))?;
            let part = self.manifest.outputs.len() + 1;
            let marker = format!("segment.{stamp}-{id}.{part}");
            let mut name = rotated_log_name(&prefix, &marker, None);
            if !self.manifest.plain {
                name.push_str(".gz");
            }
            if self.directory.join(&name).exists() || self.reserved.contains(&name) {
                return Err(io::Error::other("existing raw-log volume has no transaction proof"));
            }
            return Ok(name);
        }
        let mut sequence = 1_u32;
        loop {
            let marker = match self.manifest.stage {
                Stage::Fragment => {
                    let name = format!("{}.gz", self.manifest.sources[0].name);
                    if self.directory.join(&name).exists() {
                        return Err(io::Error::other(
                            "existing fragment archive has no matching transaction proof",
                        ));
                    }
                    return Ok(name);
                }
                Stage::Daily => format!("daily.{}.{sequence}", self.manifest.date),
                Stage::Monthly => format!("monthly.{}.part{sequence:04}", self.manifest.date),
            };
            let name = format!("{}.gz", rotated_log_name(&prefix, &marker, None));
            if !self.directory.join(&name).exists()
                && !self.reserved.contains(&name)
                && !self
                    .manifest
                    .outputs
                    .iter()
                    .any(|output| output.name == name)
            {
                return Ok(name);
            }
            sequence = sequence
                .checked_add(1)
                .ok_or_else(|| io::Error::other("archive sequence exhausted"))?;
        }
    }
    fn ensure_encoder(&mut self) -> io::Result<()> {
        if self.encoder.is_none() {
            let file = OpenOptions::new()
                .create(true)
                .truncate(true)
                .write(true)
                .open(self.temporary())?;
            let writer = HashedWriter {
                file,
                hash: Sha256::new(),
                bytes: 0,
            };
            self.encoder = Some(if self.manifest.plain {
                ArchiveEncoder::Plain(writer)
            } else {
                ArchiveEncoder::Gzip(GzEncoder::new(writer, Compression::new(self.manifest.level)))
            });
        }
        Ok(())
    }
    fn seal(&mut self) -> io::Result<()> {
        let Some(encoder) = self.encoder.take() else {
            return Ok(());
        };
        let output = encoder.finish()?;
        output.file.sync_all()?;
        let entry = Output {
            name: self.output_name()?,
            sha256: hex(&output.hash.finalize()),
            length: output.bytes,
            end: self.cursor,
        };
        drop(output.file);
        if self.manifest.stage == Stage::Monthly {
            let wait = ArchiveWait::sample(self.manifest.volume_jitter)?;
            self.wake = wait.deadline()?;
            self.manifest.wait = Some(wait);
        }
        self.manifest.pending = Some(entry);
        self.persist()?;
        self.recover_pending()
    }
    /// Performs one bounded read/encode/verification block or one cleanup action.
    fn step(&mut self) -> io::Result<bool> {
        if self.verify_step()? {
            return Ok(false);
        }
        self.recover_pending()?;
        if self.cleanup < self.manifest.cursor.source {
            let source = &self.manifest.sources[self.cleanup];
            // A directory writable by other users cannot safely support the
            // identity check followed by unlink on Unix.
            self.inputs.validate_permissions()?;
            match source.open(&self.inputs) {
                Ok((_file, _identity)) => self.inputs.remove(&source.name)?,
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
            let marker = format!("{}.needs-repack", source.name);
            match self.inputs.remove(&marker) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
            self.cleanup += 1;
            self.manifest.cleaned_sources = self.cleanup;
            sync_directory(&self.directory)?;
            self.persist()?;
            return Ok(false);
        }
        if self.manifest.complete {
            sync_directory(&self.directory)?;
            self.manifest.cleaned = true;
            self.persist()?;
            return Ok(true);
        }
        if self.cursor.source == self.manifest.sources.len() {
            if self.manifest.outputs.is_empty() {
                self.ensure_encoder()?;
            }
            self.seal()?;
            self.manifest.complete = true;
            self.persist()?;
            return Ok(false);
        }
        if self.reader.is_none() {
            let source = &mut self.manifest.sources[self.cursor.source];
            let (file, identity) = source.open(&self.inputs)?;
            let bytes = SourceBytes(file.take(source.length));
            let gzip = source.gzip;
            if source.identity.is_none() {
                // Capture a stable identity before resuming a pre-identity manifest.
                source.identity = Some(identity);
                self.persist()?;
            }
            let stream: Box<dyn BufRead + Send> = if gzip {
                Box::new(BufReader::with_capacity(
                    BLOCK,
                    MultiGzDecoder::new(BufReader::new(bytes)),
                ))
            } else {
                Box::new(BufReader::with_capacity(BLOCK, bytes))
            };
            self.reader = Some(Reader {
                stream,
                skip: self.cursor.offset,
            });
        }
        let reader = self
            .reader
            .as_mut()
            .ok_or_else(|| io::Error::other("archive input missing"))?;
        let data = reader.stream.fill_buf()?;
        if data.is_empty() {
            if reader.skip > 0 {
                return Err(io::Error::other("archive resume offset past end of source"));
            }
            self.cursor.source += 1;
            self.cursor.offset = 0;
            self.reader = None;
            // The last published volume can end exactly at this EOF. Advance
            // its proven range across EOF (and empty sources) without emitting
            // an empty additional volume or leaving a covered input behind.
            if self.encoder.is_none()
                && let Some(output) = self.manifest.outputs.last_mut()
            {
                output.end = self.cursor;
                self.manifest.cursor = self.cursor;
                self.persist()?;
            }
            return Ok(false);
        }
        if reader.skip > 0 {
            let count = (data.len().min(BLOCK) as u64).min(reader.skip) as usize;
            reader.skip -= count as u64;
            reader.stream.consume(count);
            return Ok(false);
        }
        // Release the input borrow while creating the output stream.
        if self.encoder.is_none() && Instant::now() < self.wake {
            self.waiting = true;
            return Ok(false);
        }
        self.ensure_encoder()?;
        let reader = self
            .reader
            .as_mut()
            .ok_or_else(|| io::Error::other("archive input missing"))?;
        let data = reader.stream.fill_buf()?;
        let encoder = self
            .encoder
            .as_mut()
            .ok_or_else(|| io::Error::other("archive encoder missing"))?;
        let limit = self.manifest.volume_size;
        let split = self.manifest.stage == Stage::Monthly && encoder.output().bytes >= limit;
        let data = &data[..data.len().min(BLOCK)];
        let count = if self.manifest.split_raw {
            // Seal at the first record boundary at or beyond the soft limit.
            // Bound each read even when a single record spans many blocks.
            let start = self.cursor.offset - self.manifest.cursor.offset;
            let search_start = limit.saturating_sub(start).saturating_sub(1);
            data.get(usize::try_from(search_start).unwrap_or(usize::MAX)..)
                .and_then(|tail| tail.iter().position(|byte| *byte == b'\n'))
                .map_or(data.len(), |at| search_start as usize + at + 1)
        } else if split {
            data.iter()
                .position(|byte| *byte == b'\n')
                .map_or(data.len(), |at| at + 1)
        } else {
            data.len()
        };
        let at_record_boundary = data[count - 1] == b'\n';
        encoder.write_all(&data[..count])?;
        reader.stream.consume(count);
        self.cursor.offset += count as u64;
        if at_record_boundary
            && (split || (self.manifest.split_raw && self.cursor.offset - self.manifest.cursor.offset >= limit))
        {
            self.seal()?;
        }
        Ok(false)
    }
}

#[derive(Clone)]
struct Candidate {
    name: String,
    day: Date,
    stage: Stage,
    gzip: bool,
    order: (String, u64),
}

pub(super) struct ArchiveStore {
    config: FileLogConfig,
    directory: PathBuf,
    inputs: Arc<InputDirectory>,
    transactions: PathBuf,
    jobs: [Option<Job>; 3],
    legacy_job: Option<legacy::LegacyJob>,
    retry: HashMap<PathBuf, Instant>,
    refresh: Instant,
    scheduled: HashMap<PathBuf, Instant>,
    paused: Vec<Job>,
}
impl ArchiveStore {
    pub(super) fn new(config: &FileLogConfig) -> io::Result<Self> {
        let directory = PathBuf::from(&config.directory);
        let inputs = Arc::new(InputDirectory::new(&directory)?);
        let transactions = directory
            .join(".service-daemon-archive-v2")
            .join(hex(config.file_prefix.as_bytes()));
        fs::create_dir_all(&transactions)?;
        Ok(Self {
            config: config.clone(),
            directory,
            inputs,
            transactions,
            jobs: [None, None, None],
            legacy_job: None,
            retry: HashMap::new(),
            refresh: Instant::now(),
            scheduled: HashMap::new(),
            paused: Vec::new(),
        })
    }
    pub(super) fn request(&mut self) {
        self.refresh = Instant::now();
    }
    fn start_jitter(&self, stage: Stage) -> Duration {
        match stage {
            Stage::Fragment => Duration::ZERO,
            Stage::Daily => self.config.archive.daily_start_jitter,
            Stage::Monthly => self.config.archive.monthly_start_jitter,
        }
    }
    fn parse(&self, name: &str) -> Option<Candidate> {
        if let Some((stamp, id)) = closed_segment(&self.config.file_prefix, name) {
            return Some(Candidate {
                name: name.into(),
                day: Date::strptime("%Y-%m-%d", stamp.get(..10)?).ok()?,
                stage: Stage::Fragment,
                gzip: false,
                order: (format!("{stamp}-{id}"), 0),
            });
        }
        if self.config.compression == FileLogCompression::None {
            return None;
        }
        let gzip = name.ends_with(".gz");
        let bare = name.strip_suffix(".gz").unwrap_or(name);
        let (stem, extension) = split_extension(&self.config.file_prefix);
        let suffix = bare
            .strip_prefix(stem)?
            .strip_prefix('.')?
            .strip_suffix(extension);
        let suffix =
            suffix.or_else(|| bare.strip_prefix(&format!("{}.", self.config.file_prefix)))?;
        if suffix.starts_with("monthly.") {
            return None;
        }
        let (stage, period, segment, daily) = if let Some(period) = suffix.strip_prefix("daily.") {
            (Stage::Monthly, period, false, true)
        } else if let Some(period) = suffix.strip_prefix("segment.") {
            (
                if gzip { Stage::Daily } else { Stage::Fragment },
                period,
                true,
                false,
            )
        } else {
            (
                if gzip { Stage::Daily } else { Stage::Fragment },
                suffix,
                false,
                false,
            )
        };
        let day = Date::strptime("%Y-%m-%d", period.get(..10)?).ok()?;
        let period = period.strip_suffix(".merged").unwrap_or(period);
        let (order, sequence) = match period.rsplit_once('.') {
            Some((head, value)) => (head, value.parse::<u64>().ok().filter(|value| *value > 0)?),
            None => (period, 0),
        };
        if segment {
            DateTime::strptime("%Y-%m-%d-%H-%M-%S", order.get(..19)?).ok()?;
            if let Some(id) = order.get(19..) && !id.is_empty() {
                uuid::Uuid::parse_str(id.strip_prefix('-')?).ok()?;
            }
            if sequence == 0 {
                return None;
            }
        } else if daily {
            if order.len() != 10 || sequence == 0 || !gzip {
                return None;
            }
        } else if order.len() != 10 {
            DateTime::strptime("%Y-%m-%d-%H:%M", format!("{order}:00")).ok()?;
        }
        let order = order.to_owned();
        Some(Candidate {
            name: name.into(),
            day,
            stage,
            gzip,
            order: (order, sequence),
        })
    }
    fn create(&self, stage: Stage, date: String, sources: &[Source]) -> io::Result<PathBuf> {
        let id = uuid::Uuid::now_v7().to_string();
        let path = self.transactions.join(format!("{id}.json"));
        let level = match stage {
            Stage::Fragment => self.config.archive.fragment_compression_level,
            Stage::Daily => self.config.archive.daily_compression_level,
            Stage::Monthly => self.config.archive.monthly_compression_level,
        };
        let split_raw = stage == Stage::Fragment
            && closed_segment(&self.config.file_prefix, &sources[0].name).is_some();
        let manifest = Manifest {
            version: 2,
            id,
            stage,
            date,
            sources: sources.to_vec(),
            outputs: Vec::new(),
            cursor: Cursor::default(),
            pending: None,
            complete: false,
            cleaned: false,
            cleaned_sources: 0,
            level,
            volume_size: if split_raw {
                self.config.max_file_size.unwrap_or(u64::MAX)
            } else {
                self.config.archive.monthly_volume_size
            },
            split_raw,
            plain: split_raw && self.config.compression == FileLogCompression::None,
            wait: if stage == Stage::Fragment {
                None
            } else {
                Some(ArchiveWait::sample(self.start_jitter(stage))?)
            },
            volume_jitter: self.config.archive.monthly_volume_jitter,
        };
        save_json(&path, &manifest)?;
        Ok(path)
    }
    fn discover(&mut self, now: SystemTime) -> io::Result<()> {
        self.inputs.validate_permissions()?;
        let (mut blocked, legacy_paths) = if self.config.compression == FileLogCompression::Gzip {
            legacy::discover(&self.directory, &self.config.file_prefix)?
        } else {
            (HashSet::new(), Vec::new())
        };
        if self.legacy_job.is_none() {
            for path in legacy_paths {
                if self
                    .retry
                    .get(&path)
                    .is_some_and(|retry| Instant::now() < *retry)
                {
                    continue;
                }
                match legacy::LegacyJob::load(
                    &self.directory,
                    &self.config.file_prefix,
                    path.clone(),
                ) {
                    Ok(job) => {
                        self.legacy_job = Some(job);
                        break;
                    }
                    Err(error) => {
                        eprintln!(
                            "service-daemon legacy transaction {} retained: {error}",
                            path.display()
                        );
                        self.retry
                            .insert(path, Instant::now() + Duration::from_secs(5));
                    }
                }
            }
        }
        blocked.extend(pending_fragment(&self.config)?);
        let mut claimed = HashSet::new();
        let mut hidden = HashSet::new();
        let mut manifests = Vec::new();
        let mut quarantined = HashSet::<String>::new();
        for entry in fs::read_dir(&self.transactions)? {
            let entry = entry?;
            if entry
                .path()
                .extension()
                .is_none_or(|extension| extension != "json")
            {
                continue;
            }
            let bytes = fs::read(entry.path())?;
            match serde_json::from_slice::<Manifest>(&bytes)
                .map_err(io::Error::other)
                .and_then(|manifest| {
                    manifest.validate()?;
                    if entry.path().file_stem().and_then(|name| name.to_str()) != Some(&manifest.id)
                    {
                        return Err(io::Error::other(
                            "archive manifest identity differs from filename",
                        ));
                    }
                    Ok(manifest)
                }) {
                Ok(manifest) => {
                    claimed.extend(manifest.sources.iter().map(|source| source.name.clone()));
                    if !manifest.cleaned {
                        hidden.extend(
                            manifest
                                .outputs
                                .iter()
                                .chain(manifest.pending.iter())
                                .map(|output| output.name.clone()),
                        );
                    }
                    manifests.push((entry.path(), manifest));
                }
                Err(error) => {
                    blocked.extend(
                        salvage_strings(&bytes, "name")
                            .into_iter()
                            .filter(|name| component(name)),
                    );
                    let dates = salvage_strings(&bytes, "date");
                    if dates.is_empty() {
                        return Err(io::Error::other(format!(
                            "cannot identify damaged transaction ownership: {}: {error}",
                            entry.path().display()
                        )));
                    }
                    quarantined.extend(dates);
                    eprintln!(
                        "service-daemon damaged archive transaction retained: {}: {error}",
                        entry.path().display()
                    );
                }
            }
        }
        for (path, manifest) in &mut manifests {
            let index = manifest.stage.index();
            if self
                .jobs
                .iter()
                .flatten()
                .chain(self.paused.iter())
                .any(|job| job.path == *path)
            {
                continue;
            }
            if !manifest.cleaned && !manifest.complete && manifest.stage != Stage::Fragment {
                if manifest.wait.is_none() {
                    // Adopt pre-jitter v2 transactions once, including startup backlog.
                    manifest.wait = Some(ArchiveWait::sample(self.start_jitter(manifest.stage))?);
                    manifest.volume_jitter = self.config.archive.monthly_volume_jitter;
                    save_json(path, manifest)?;
                }
                if let Some(wait) = &manifest.wait {
                    let deadline = if let Some(deadline) = self.scheduled.get(path) {
                        *deadline
                    } else {
                        let deadline = wait.deadline()?;
                        self.scheduled.insert(path.clone(), deadline);
                        deadline
                    };
                    if Instant::now() < deadline {
                        self.refresh = self.refresh.min(deadline);
                        continue;
                    }
                }
            }
            if !manifest.cleaned
                && self.jobs[index].is_none()
                && self
                    .retry
                    .get(path)
                    .is_none_or(|retry| Instant::now() >= *retry)
            {
                let mut job = Job::load(self, path.clone())?;
                if let Some(deadline) = self.scheduled.remove(path) {
                    job.wake = deadline;
                }
                self.jobs[index] = Some(job);
            }
        }
        let active_day =
            active_date(&self.config)?.and_then(|date| Date::strptime("%Y-%m-%d", date).ok());
        let mut candidates = Vec::new();
        for entry in fs::read_dir(&self.directory)? {
            let entry = entry?;
            if !entry.file_type()?.is_file() {
                continue;
            }
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            if claimed.contains(&name) || hidden.contains(&name) || blocked.contains(&name) {
                continue;
            }
            if let Some(candidate) = self.parse(&name) {
                if quarantined
                    .iter()
                    .any(|date| candidate.day.to_string().starts_with(date))
                {
                    continue;
                }
                match self.inputs.select(&candidate, &entry) {
                    Ok(source) => candidates.push((candidate, source)),
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {
                        blocked.insert(name);
                    }
                    Err(error) => {
                        eprintln!("service-daemon archive input {name} retained: {error}");
                        blocked.insert(name);
                    }
                }
            }
        }
        candidates.sort_by_key(|(item, _)| (item.day, item.order.clone()));
        if self.jobs[0].is_none()
            && let Some((item, source)) = candidates.iter().find(|(item, _)| {
                item.stage == Stage::Fragment
                    && pending_fragment(&self.config)
                        .is_ok_and(|pending| pending.as_deref() != Some(&item.name))
            })
        {
            let path = self.create(
                Stage::Fragment,
                item.day.to_string(),
                std::slice::from_ref(source),
            )?;
            self.jobs[0] = Some(Job::load(self, path)?);
        }
        let local = ZonedDateTime::try_from(now).map_err(io::Error::other)?;
        let mut days = BTreeMap::<Date, Vec<Source>>::new();
        for (item, source) in &candidates {
            if item.stage == Stage::Daily {
                days.entry(item.day).or_default().push(source.clone());
            }
        }
        if self.jobs[1].is_none() {
            for (day, group) in days {
                let Some(end) = local_day_end(day) else {
                    continue;
                };
                let ready = now
                    .duration_since(end)
                    .is_ok_and(|age| age >= self.config.archive.daily_archive_delay);
                if !ready
                    || quarantined
                        .iter()
                        .any(|date| day.to_string().starts_with(date))
                    || active_day == Some(day)
                    || blocked
                        .iter()
                        .filter_map(|name| self.parse(name))
                        .any(|item| item.day == day)
                    || candidates
                        .iter()
                        .any(|(item, _)| item.day == day && item.stage == Stage::Fragment)
                    || manifests.iter().any(|(_, manifest)| {
                        !manifest.cleaned
                            && manifest.stage <= Stage::Daily
                            && manifest.date == day.to_string()
                    })
                {
                    continue;
                }
                let path = self.create(Stage::Daily, day.to_string(), &group)?;
                if self.start_jitter(Stage::Daily).is_zero() {
                    self.jobs[1] = Some(Job::load(self, path)?);
                } else {
                    self.request();
                }
                break;
            }
        }
        let mut months = BTreeMap::<String, Vec<Source>>::new();
        for (item, source) in &candidates {
            if item.stage == Stage::Monthly {
                months
                    .entry(item.day.strftime("%Y-%m").to_string())
                    .or_default()
                    .push(source.clone());
            }
        }
        if self.jobs[2].is_none() {
            for (month, group) in months {
                if quarantined
                    .iter()
                    .any(|date| date.starts_with(&month) || month.starts_with(date))
                    || blocked
                        .iter()
                        .filter_map(|name| self.parse(name))
                        .any(|item| item.day.strftime("%Y-%m").to_string() == month)
                    || month >= local.strftime("%Y-%m").to_string()
                    || active_day.is_some_and(|day| day.strftime("%Y-%m").to_string() == month)
                    || candidates.iter().any(|(item, _)| {
                        item.day.strftime("%Y-%m").to_string() == month
                            && item.stage != Stage::Monthly
                    })
                    || manifests
                        .iter()
                        .any(|(_, manifest)| !manifest.cleaned && manifest.date.starts_with(&month))
                {
                    continue;
                }
                let path = self.create(Stage::Monthly, month, &group)?;
                if self.start_jitter(Stage::Monthly).is_zero() {
                    self.jobs[2] = Some(Job::load(self, path)?);
                } else {
                    self.request();
                }
                break;
            }
        }
        Ok(())
    }
    /// Returns whether work remains. One call processes at most one data block.
    pub(super) fn step(&mut self, now: SystemTime, cancel: &AtomicBool) -> io::Result<bool> {
        if cancel.load(Ordering::Acquire) {
            return Ok(false);
        }
        // Park a waiting monthly reader without blocking another month or stage.
        if let Some(index) = self.paused.iter().position(|job| {
            Instant::now() >= job.wake && self.jobs[job.manifest.stage.index()].is_none()
        }) {
            let mut job = self.paused.swap_remove(index);
            job.waiting = false;
            let stage = job.manifest.stage.index();
            self.jobs[stage] = Some(job);
        }
        for job in &self.paused {
            if job.wake > Instant::now() {
                self.refresh = self.refresh.min(job.wake);
            }
        }
        if Instant::now() >= self.refresh {
            self.refresh = Instant::now() + SCAN_INTERVAL;
            self.discover(now)?;
            if let Some(retry) = self
                .retry
                .values()
                .filter(|retry| **retry > Instant::now())
                .min()
            {
                self.refresh = self.refresh.min(*retry);
            }
        }
        if self.jobs[0].is_none()
            && let Some(job) = self.legacy_job.as_mut()
        {
            match job.step() {
                Ok(true) => {
                    self.legacy_job = None;
                    self.request();
                }
                Ok(false) => {}
                Err(error) => {
                    let path = job.path.clone();
                    self.retry
                        .insert(path.clone(), Instant::now() + Duration::from_secs(5));
                    self.legacy_job = None;
                    self.request();
                    return Err(io::Error::other(format!(
                        "legacy archive transaction {}: {error}",
                        path.display()
                    )));
                }
            }
            return Ok(true);
        }
        let Some(index) = self.jobs.iter().position(Option::is_some) else {
            return Ok(self.refresh <= Instant::now());
        };
        let job = self.jobs[index]
            .as_mut()
            .ok_or_else(|| io::Error::other("archive job missing"))?;
        match job.step() {
            Ok(true) => {
                self.jobs[index] = None;
                self.request();
            }
            Ok(false) if job.waiting => {
                if let Some(job) = self.jobs[index].take() {
                    self.paused.push(job);
                }
                self.request();
            }
            Ok(false) => {}
            Err(error) => {
                let path = job.path.clone();
                self.retry
                    .insert(path.clone(), Instant::now() + Duration::from_secs(5));
                self.jobs[index] = None;
                self.request();
                return Err(io::Error::other(format!(
                    "archive transaction {}: {error}",
                    path.display()
                )));
            }
        }
        Ok(true)
    }
}

mod input;
mod legacy;

#[cfg(test)]
fn recover_legacy(directory: &Path, prefix: &str) -> io::Result<HashSet<String>> {
    let (blocked, paths) = legacy::discover(directory, prefix)?;
    for path in paths {
        if let Ok(mut job) = legacy::LegacyJob::load(directory, prefix, path) {
            while !job.step()? {}
        }
    }
    Ok(blocked)
}

#[cfg(test)]
mod tests;
