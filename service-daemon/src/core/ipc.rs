//! Unified local IPC stream types used by provider templates.

use std::pin::Pin;
use std::task::{Context, Poll};

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

/// Resolve the private Unix socket directory used by LocalIpc providers.
#[cfg(unix)]
pub fn unix_local_ipc_runtime_dir() -> std::io::Result<std::path::PathBuf> {
    let runtime_dir = std::env::var_os("XDG_RUNTIME_DIR").filter(|dir| !dir.is_empty());
    let (base, require_private_base) = match runtime_dir {
        Some(dir) => (std::path::PathBuf::from(dir), true),
        None => {
            let temp = std::env::temp_dir();
            if !temp.is_absolute() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "the temporary directory must be absolute",
                ));
            }
            // Resolve system aliases such as /var on macOS. The resulting
            // pathname is checked from its root before we create anything.
            (temp.canonicalize()?, false)
        }
    };
    private_runtime_dir(&base, require_private_base)
}

#[cfg(unix)]
fn private_runtime_dir(
    base: &std::path::Path,
    require_private_base: bool,
) -> std::io::Result<std::path::PathBuf> {
    use rustix::fs::{Mode, OFlags, fstat, mkdirat, open, openat};
    use rustix::io::Errno;
    use rustix::process::geteuid;
    use std::io::{Error, ErrorKind};
    use std::path::Component;

    if !base.is_absolute() {
        return Err(Error::new(ErrorKind::InvalidInput, "XDG_RUNTIME_DIR must be absolute"));
    }

    let uid = geteuid().as_raw();
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let mut parent = open("/", flags, Mode::empty())?;
    let mut components = base.components();
    let mut path = std::path::PathBuf::from("/");
    // The absolute path starts with RootDir. Each validated parent then
    // protects the pathname of its root- or service-owned children.
    components.next();
    loop {
        let stat = fstat(&parent)?;
        if (stat.st_uid != uid && stat.st_uid != 0)
            || (stat.st_mode & 0o022 != 0 && stat.st_mode & 0o1000 == 0)
        {
            return Err(Error::new(
                ErrorKind::PermissionDenied,
                format!("untrusted local IPC parent directory {}", path.display()),
            ));
        }

        match components.next() {
            Some(Component::Normal(name)) => {
                path.push(name);
                parent = openat(&parent, name, flags, Mode::empty()).map_err(|error| {
                    Error::new(Error::from(error).kind(), format!("cannot open local IPC directory {}: {error}", path.display()))
                })?;
            }
            None => {
                if require_private_base {
                    validate_private_directory(&path, stat.st_uid, Mode::from_raw_mode(stat.st_mode), uid)?;
                }
                break;
            }
            _ => {
                return Err(Error::new(
                    ErrorKind::InvalidInput,
                    "local IPC runtime directory contains a parent component",
                ));
            }
        }
    }

    let name = if require_private_base {
        "service-daemon-rs".to_owned()
    } else {
        format!("sd-rs-{uid}")
    };
    path.push(&name);
    match mkdirat(&parent, name.as_str(), Mode::RWXU) {
        Ok(()) | Err(Errno::EXIST) => {}
        Err(error) => return Err(error.into()),
    }
    let dir = openat(&parent, name.as_str(), flags, Mode::empty()).map_err(|error| {
        Error::new(Error::from(error).kind(), format!("cannot open local IPC directory {}: {error}", path.display()))
    })?;
    let stat = fstat(&dir)?;
    validate_private_directory(&path, stat.st_uid, Mode::from_raw_mode(stat.st_mode), uid)?;
    Ok(path)
}

#[cfg(unix)]
fn validate_private_directory(
    path: &std::path::Path,
    owner: u32,
    mode: rustix::fs::Mode,
    uid: u32,
) -> std::io::Result<()> {
    if owner != uid || mode != rustix::fs::Mode::RWXU {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            format!("local IPC directory {} must be owned by UID {uid} with mode 0700", path.display()),
        ));
    }
    Ok(())
}

#[cfg(all(test, unix))]
#[test]
fn private_runtime_directory_rejects_another_owner() {
    let error = validate_private_directory(
        std::path::Path::new("/runtime"),
        1001,
        rustix::fs::Mode::RWXU,
        1000,
    )
    .unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied);
}

#[cfg(all(test, unix))]
#[test]
fn local_ipc_requires_a_private_directory_chain() -> std::io::Result<()> {
    use std::fs::{self, DirBuilder, Permissions};
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt, symlink};

    let root = std::env::temp_dir()
        .canonicalize()?
        .join(format!("sd-ipc-dir-{}", std::process::id()));
    DirBuilder::new().mode(0o700).create(&root)?;
    let result = (|| {
        let uid = rustix::process::geteuid().as_raw();
        let fallback = private_runtime_dir(&root, false)?;
        assert_eq!(fallback, root.join(format!("sd-rs-{uid}")));
        let metadata = fs::symlink_metadata(&fallback)?;
        assert_eq!(metadata.uid(), uid);
        assert_eq!(metadata.mode() & 0o777, 0o700);

        fs::set_permissions(&fallback, Permissions::from_mode(0o755))?;
        assert_eq!(
            private_runtime_dir(&root, false).unwrap_err().kind(),
            std::io::ErrorKind::PermissionDenied
        );
        fs::remove_dir(&fallback)?;
        symlink(&root, &fallback)?;
        assert!(private_runtime_dir(&root, false).is_err());
        fs::remove_file(&fallback)?;

        let configured = private_runtime_dir(&root, true)?;
        assert_eq!(configured, root.join("service-daemon-rs"));
        fs::set_permissions(&root, Permissions::from_mode(0o777))?;
        assert_eq!(
            private_runtime_dir(&root, true).unwrap_err().kind(),
            std::io::ErrorKind::PermissionDenied
        );
        assert_eq!(
            private_runtime_dir(&root, false).unwrap_err().kind(),
            std::io::ErrorKind::PermissionDenied
        );
        Ok(())
    })();
    fs::remove_dir_all(root)?;
    result
}

/// A connected local IPC byte stream.
///
/// Provider templates return this type when callers want a platform-neutral
/// connection instead of the underlying OS-specific Tokio stream.
#[derive(Debug)]
pub enum IpcStream {
    #[cfg(unix)]
    Unix(tokio::net::UnixStream),
    #[cfg(windows)]
    NamedPipeServer(tokio::net::windows::named_pipe::NamedPipeServer),
    #[cfg(windows)]
    NamedPipeClient(tokio::net::windows::named_pipe::NamedPipeClient),
}

impl AsyncRead for IpcStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            #[cfg(unix)]
            Self::Unix(stream) => Pin::new(stream).poll_read(cx, buf),
            #[cfg(windows)]
            Self::NamedPipeServer(stream) => Pin::new(stream).poll_read(cx, buf),
            #[cfg(windows)]
            Self::NamedPipeClient(stream) => Pin::new(stream).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for IpcStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        data: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        match self.get_mut() {
            #[cfg(unix)]
            Self::Unix(stream) => Pin::new(stream).poll_write(cx, data),
            #[cfg(windows)]
            Self::NamedPipeServer(stream) => Pin::new(stream).poll_write(cx, data),
            #[cfg(windows)]
            Self::NamedPipeClient(stream) => Pin::new(stream).poll_write(cx, data),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            #[cfg(unix)]
            Self::Unix(stream) => Pin::new(stream).poll_flush(cx),
            #[cfg(windows)]
            Self::NamedPipeServer(stream) => Pin::new(stream).poll_flush(cx),
            #[cfg(windows)]
            Self::NamedPipeClient(stream) => Pin::new(stream).poll_flush(cx),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            #[cfg(unix)]
            Self::Unix(stream) => Pin::new(stream).poll_shutdown(cx),
            #[cfg(windows)]
            Self::NamedPipeServer(stream) => Pin::new(stream).poll_shutdown(cx),
            #[cfg(windows)]
            Self::NamedPipeClient(stream) => Pin::new(stream).poll_shutdown(cx),
        }
    }
}
