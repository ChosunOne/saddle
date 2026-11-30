use std::io;
use std::os::unix::net::UnixStream;

#[cfg(target_os = "linux")]
use saddle_cap::validate_unix_socket_path;

#[cfg(target_os = "linux")]
use std::ffi::CString;
#[cfg(target_os = "linux")]
use std::fs::File;
#[cfg(target_os = "linux")]
use std::mem::{offset_of, size_of, zeroed};
#[cfg(target_os = "linux")]
use std::os::fd::{AsRawFd, FromRawFd};
#[cfg(target_os = "linux")]
use std::os::unix::fs::FileTypeExt;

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

#[cfg(not(target_os = "linux"))]
pub(super) struct PinnedSocket;

#[cfg(not(target_os = "linux"))]
impl PinnedSocket {
    pub(super) fn open(_path: &str) -> io::Result<Self> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "pinned Unix socket connects require Linux",
        ))
    }

    pub(super) fn connect(self) -> io::Result<UnixStream> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "pinned Unix socket connects require Linux",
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
