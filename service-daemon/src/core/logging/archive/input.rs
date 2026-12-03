//! Open archive inputs without following links and identify the opened files.

use super::{Candidate, Source, component};
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File},
    io::{self, Read},
    path::Path,
};
#[cfg(windows)]
use std::{fs::OpenOptions, path::PathBuf};

#[cfg(windows)]
const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(super) struct FileIdentity {
    volume: u64,
    file: u64,
}

pub(super) struct InputDirectory {
    #[cfg(unix)]
    handle: File,
    #[cfg(windows)]
    path: PathBuf,
}

impl InputDirectory {
    #[cfg(unix)]
    pub(super) fn new(path: &Path) -> io::Result<Self> {
        use rustix::fs::{Mode, OFlags, open, openat};
        use std::path::Component;

        let flags = OFlags::RDONLY | OFlags::CLOEXEC | OFlags::DIRECTORY | OFlags::NOFOLLOW;
        let mut handle = open(if path.is_absolute() { "/" } else { "." }, flags, Mode::empty())?;
        for part in path.components() {
            match part {
                Component::RootDir | Component::CurDir => {}
                Component::Normal(name) => handle = openat(&handle, name, flags, Mode::empty())?,
                _ => return Err(io::Error::other("invalid archive directory path")),
            }
        }
        let directory = Self { handle: handle.into() };
        directory.validate_permissions()?;
        Ok(directory)
    }

    #[cfg(windows)]
    pub(super) fn new(path: &Path) -> io::Result<Self> {
        use std::os::windows::fs::MetadataExt;

        let path = std::path::absolute(path)?;
        for ancestor in path.ancestors() {
            let metadata = fs::symlink_metadata(ancestor)?;
            if !metadata.is_dir() || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
                return Err(io::Error::other("archive directory contains a reparse point"));
            }
        }
        Ok(Self { path })
    }

    #[cfg(not(any(unix, windows)))]
    pub(super) fn new(_path: &Path) -> io::Result<Self> {
        Err(io::Error::new(io::ErrorKind::Unsupported, "secure archive input is unavailable"))
    }

    pub(super) fn validate_permissions(&self) -> io::Result<()> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let metadata = self.handle.metadata()?;
            if metadata.uid() != rustix::process::geteuid().as_raw() || metadata.mode() & 0o022 != 0 {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "archive directory must be owned by the daemon user and writable only by its owner",
                ));
            }
        }
        Ok(())
    }

    pub(super) fn open(&self, name: &str) -> io::Result<(File, fs::Metadata, FileIdentity)> {
        if !component(name) {
            return Err(io::Error::other("invalid archive input name"));
        }
        #[cfg(unix)]
        let file: File = {
            use rustix::fs::{AtFlags, FileType, Mode, OFlags, fstat, openat, statat};
            let entry = statat(&self.handle, name, AtFlags::SYMLINK_NOFOLLOW)?;
            if FileType::from_raw_mode(entry.st_mode) != FileType::RegularFile {
                return Err(io::Error::other("archive input is not a regular file"));
            }
            let flags = OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK;
            let file = openat(&self.handle, name, flags, Mode::empty())?;
            let opened = fstat(&file)?;
            if (entry.st_dev, entry.st_ino) != (opened.st_dev, opened.st_ino) {
                return Err(io::Error::other("archive input changed while opening"));
            }
            file.into()
        };
        #[cfg(windows)]
        let file = {
            use std::os::windows::fs::OpenOptionsExt;
            const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
            OpenOptions::new()
                .read(true)
                .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
                .open(self.path.join(name))?
        };
        #[cfg(any(unix, windows))]
        {
            let metadata = file.metadata()?;
            if !metadata.is_file() {
                return Err(io::Error::other("archive input is not a regular file"));
            }
            #[cfg(unix)]
            let identity = {
                use std::os::unix::fs::MetadataExt;
                FileIdentity { volume: metadata.dev(), file: metadata.ino() }
            };
            #[cfg(windows)]
            let identity = {
                if !winapi_util::file::typ(&file)?.is_disk() {
                    return Err(io::Error::other("archive input is not a disk file"));
                }
                let info = winapi_util::file::information(&file)?;
                if info.file_attributes() & u64::from(FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
                    return Err(io::Error::other("archive input is a reparse point"));
                }
                FileIdentity { volume: info.volume_serial_number(), file: info.file_index() }
            };
            Ok((file, metadata, identity))
        }
        #[cfg(not(any(unix, windows)))]
        Err(io::Error::new(io::ErrorKind::Unsupported, "secure archive input is unavailable"))
    }

    pub(super) fn select(&self, candidate: &Candidate, entry: &fs::DirEntry) -> io::Result<Source> {
        let (_, metadata, identity) = self.open(&candidate.name)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirEntryExt;
            if identity.file != entry.ino() {
                return Err(io::Error::other("archive input changed during discovery"));
            }
        }
        #[cfg(not(unix))]
        let _ = entry;
        Ok(Source {
            name: candidate.name.clone(),
            gzip: candidate.gzip,
            length: metadata.len(),
            modified: metadata.modified()?,
            identity: Some(identity),
        })
    }

    pub(super) fn remove(&self, name: &str) -> io::Result<()> {
        #[cfg(unix)]
        {
            rustix::fs::unlinkat(&self.handle, name, rustix::fs::AtFlags::empty())?;
            self.handle.sync_all()
        }
        #[cfg(windows)]
        return fs::remove_file(self.path.join(name));
        #[cfg(not(any(unix, windows)))]
        {
            let _ = name;
            Err(io::Error::new(io::ErrorKind::Unsupported, "secure archive input is unavailable"))
        }
    }
}

// Treat a short source as an error. Take itself returns EOF on truncation, which
// could otherwise look like a complete plain file or a complete gzip member.
pub(super) struct SourceBytes(pub(super) io::Take<File>);

impl Read for SourceBytes {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let count = self.0.read(buffer)?;
        if count == 0 && !buffer.is_empty() && self.0.limit() != 0 {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "archive input was truncated"));
        }
        Ok(count)
    }
}
