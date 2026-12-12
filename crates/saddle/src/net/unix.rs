use std::io;
use std::os::unix::net::UnixStream;

#[cfg(target_os = "linux")]
use saddle_cap::validate_unix_socket_path;

#[cfg(target_os = "linux")]
use std::ffi::CString;
#[cfg(target_os = "macos")]
use std::ffi::{CStr, OsStr};
#[cfg(target_os = "linux")]
use std::fs::File;
#[cfg(target_os = "macos")]
use std::mem::zeroed;
#[cfg(target_os = "linux")]
use std::mem::{offset_of, size_of, zeroed};
#[cfg(target_os = "linux")]
use std::os::fd::{AsRawFd, FromRawFd};
#[cfg(target_os = "linux")]
use std::os::unix::fs::FileTypeExt;
#[cfg(target_os = "macos")]
use std::path::Component;

#[cfg(target_os = "linux")]
#[repr(C)]
struct OpenHow {
    flags: u64,
    mode: u64,
    resolve: u64,
}

#[cfg(target_os = "linux")]
pub(super) struct PinnedSocket(File);

#[cfg(target_os = "linux")]
impl PinnedSocket {
    pub(super) fn open(path: &str) -> io::Result<Self> {
        const RESOLVE_NO_MAGICLINKS: u64 = 0x02;
        const RESOLVE_NO_SYMLINKS: u64 = 0x04;
        validate_unix_socket_path(path).map_err(io::Error::other)?;
        let path = CString::new(path)?;
        let how = OpenHow {
            flags: (libc::O_PATH | libc::O_CLOEXEC) as u64,
            mode: 0,
            resolve: RESOLVE_NO_SYMLINKS | RESOLVE_NO_MAGICLINKS,
        };
        let fd = unsafe {
            libc::syscall(
                libc::SYS_openat2,
                libc::AT_FDCWD,
                path.as_ptr(),
                &how,
                size_of::<OpenHow>(),
            )
        };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        let file = unsafe { File::from_raw_fd(fd as libc::c_int) };
        if !file.metadata()?.file_type().is_socket() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "not a Unix socket",
            ));
        }
        Ok(Self(file))
    }

    pub(super) fn connect(self) -> io::Result<UnixStream> {
        let fd = unsafe {
            libc::socket(
                libc::AF_UNIX,
                libc::SOCK_STREAM | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC,
                0,
            )
        };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        let stream = unsafe { UnixStream::from_raw_fd(fd) };
        let mut addr: libc::sockaddr_un = unsafe { zeroed() };
        addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
        let proc = format!("/proc/self/fd/{}", self.0.as_raw_fd());
        for (slot, byte) in addr.sun_path.iter_mut().zip(proc.bytes()) {
            *slot = byte as libc::c_char;
        }
        let len = offset_of!(libc::sockaddr_un, sun_path) + proc.len() + 1;
        if unsafe { libc::connect(fd, (&raw const addr).cast(), len as libc::socklen_t) } != 0 {
            return Err(io::Error::last_os_error());
        }
        stream.set_nonblocking(false)?;
        Ok(stream)
    }
}

#[cfg(target_os = "macos")]
use saddle_cap::validate_unix_socket_path;
#[cfg(target_os = "macos")]
use std::ffi::CString;
#[cfg(target_os = "macos")]
use std::fs::File;
#[cfg(target_os = "macos")]
use std::os::fd::{AsRawFd, FromRawFd};
#[cfg(target_os = "macos")]
use std::os::unix::ffi::OsStrExt;
#[cfg(target_os = "macos")]
use std::path::{Path, PathBuf};

#[cfg(target_os = "macos")]
pub(super) struct PinnedSocket {
    path: PathBuf,
    device: u64,
    inode: u64,
}

#[cfg(target_os = "macos")]
impl PinnedSocket {
    pub(super) fn open(path: &str) -> io::Result<Self> {
        validate_unix_socket_path(path).map_err(io::Error::other)?;
        let path = platform_path(Path::new(path));
        let path = path.as_path();
        let (directory, name) = socket_directory(path)?;
        let directory = open_directory(directory)?;
        let name = CString::new(name.as_bytes())?;
        let metadata = socket_metadata(directory.as_raw_fd(), &name)?;
        Ok(Self {
            path: path.to_path_buf(),
            device: metadata.st_dev as u64,
            inode: metadata.st_ino as u64,
        })
    }

    pub(super) fn connect(self) -> io::Result<UnixStream> {
        let stream = UnixStream::connect(&self.path)?;
        let (directory, name) = socket_directory(&self.path)?;
        let directory = open_directory(directory)?;
        let name = CString::new(name.as_bytes())?;
        let metadata = socket_metadata(directory.as_raw_fd(), &name)?;
        if (metadata.st_dev as u64, metadata.st_ino as u64) != (self.device, self.inode) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "Unix socket changed while connecting",
            ));
        }
        Ok(stream)
    }
}

#[cfg(target_os = "macos")]
fn platform_path(path: &Path) -> PathBuf {
    for (alias, target) in [
        ("/var", "/private/var"),
        ("/tmp", "/private/tmp"),
        ("/etc", "/private/etc"),
    ] {
        if let Ok(rest) = path.strip_prefix(alias) {
            return Path::new(target).join(rest);
        }
    }
    path.to_path_buf()
}

#[cfg(target_os = "macos")]
fn socket_directory(path: &Path) -> io::Result<(&Path, &OsStr)> {
    let directory = path.parent().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "Unix socket has no parent directory",
        )
    })?;
    let name = path
        .file_name()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "invalid Unix socket path"))?;
    Ok((directory, name))
}

#[cfg(target_os = "macos")]
fn open_directory(path: &Path) -> io::Result<File> {
    let mut directory = open_at(libc::AT_FDCWD, c"/", libc::O_SEARCH)?;
    for component in path.components() {
        if let Component::Normal(part) = component {
            let part = CString::new(part.as_bytes())?;
            directory = open_at(directory.as_raw_fd(), &part, libc::O_SEARCH)?;
        }
    }
    Ok(directory)
}

#[cfg(target_os = "macos")]
fn open_at(directory: libc::c_int, name: &CStr, flags: libc::c_int) -> io::Result<File> {
    let fd = unsafe {
        libc::openat(
            directory,
            name.as_ptr(),
            flags | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(unsafe { File::from_raw_fd(fd) })
    }
}

#[cfg(target_os = "macos")]
fn socket_metadata(directory: libc::c_int, name: &CStr) -> io::Result<libc::stat> {
    let mut metadata = unsafe { zeroed::<libc::stat>() };
    if unsafe {
        libc::fstatat(
            directory,
            name.as_ptr(),
            &mut metadata,
            libc::AT_SYMLINK_NOFOLLOW,
        )
    } != 0
    {
        return Err(io::Error::last_os_error());
    }
    if metadata.st_mode & libc::S_IFMT != libc::S_IFSOCK {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "not a Unix socket",
        ));
    }
    Ok(metadata)
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub(super) struct PinnedSocket;

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
impl PinnedSocket {
    pub(super) fn open(_path: &str) -> io::Result<Self> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "pinned Unix socket connects require Linux or macOS",
        ))
    }

    pub(super) fn connect(self) -> io::Result<UnixStream> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "pinned Unix socket connects require Linux or macOS",
        ))
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::PinnedSocket;
    use std::fs;
    use std::io::{ErrorKind, Read, Write};
    use std::os::unix::fs::symlink;
    use std::os::unix::net::UnixListener;

    use tempfile::tempdir;

    #[test]
    fn pins_a_socket_and_refuses_symlinks_and_non_sockets() {
        let dir = tempdir().unwrap();
        let dir = dir.path().canonicalize().unwrap();
        let real = dir.join("d");
        fs::create_dir(&real).unwrap();
        let path = real.join("s");
        let original = match UnixListener::bind(&path) {
            Err(e) if e.kind() == ErrorKind::PermissionDenied => return,
            other => other.unwrap(),
        };
        let link = dir.join("link");
        symlink(&real, &link).unwrap();
        let leaf_link = real.join("leaf");
        symlink(&path, &leaf_link).unwrap();
        let regular = real.join("regular");
        fs::write(&regular, []).unwrap();
        for invalid in [link.join("s"), leaf_link, real.clone(), regular] {
            assert!(
                PinnedSocket::open(invalid.to_str().unwrap()).is_err(),
                "{invalid:?}"
            );
        }
        let pinned = PinnedSocket::open(path.to_str().unwrap()).unwrap();
        fs::rename(&real, dir.join("moved")).unwrap();
        fs::create_dir(&real).unwrap();
        let replacement = UnixListener::bind(&path).unwrap();
        original.set_nonblocking(true).unwrap();
        replacement.set_nonblocking(true).unwrap();
        let mut client = pinned.connect().unwrap();
        let (mut service, _) = original.accept().unwrap();
        assert_eq!(
            replacement.accept().unwrap_err().kind(),
            ErrorKind::WouldBlock
        );
        client.write_all(b"ping").unwrap();
        let mut data = [0; 4];
        service.read_exact(&mut data).unwrap();
        assert_eq!(&data, b"ping");
    }
}

#[cfg(all(test, target_os = "macos"))]
mod macos_tests {
    use super::PinnedSocket;
    use std::os::unix::net::UnixListener;

    #[test]
    fn a_pinned_unix_socket_connects() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("socket");
        let _listener = UnixListener::bind(&path).unwrap();
        let socket = PinnedSocket::open(path.to_str().unwrap()).unwrap();
        let _client = socket.connect().unwrap();
    }

    #[test]
    fn links_and_non_sockets_are_refused() {
        use std::fs;
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real");
        fs::create_dir(&real).unwrap();
        let path = real.join("socket");
        let _listener = UnixListener::bind(&path).unwrap();
        let link = dir.path().join("link");
        symlink(&real, &link).unwrap();
        assert!(PinnedSocket::open(link.join("socket").to_str().unwrap()).is_err());
        let leaf = dir.path().join("leaf");
        symlink(&path, &leaf).unwrap();
        assert!(PinnedSocket::open(leaf.to_str().unwrap()).is_err());
        let regular = dir.path().join("regular");
        fs::write(&regular, []).unwrap();
        assert!(PinnedSocket::open(regular.to_str().unwrap()).is_err());
    }
}
