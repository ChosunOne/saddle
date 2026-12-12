use super::{AttachInput, FRAME, Response, RunnerCommand, Size, read_frame, write_frame};
use anyhow::{Context, Result, bail, ensure};
use serde::Serialize;
use std::fs::File;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::Shutdown;
use std::os::fd::AsRawFd;
#[cfg(not(target_vendor = "apple"))]
use std::os::fd::FromRawFd;
use std::os::unix::net::UnixStream;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TryRecvError};
use std::thread;
use std::time::{Duration, Instant};

const TICK: Duration = Duration::from_millis(10);
const STALL: Duration = Duration::from_millis(250);
const CHUNK: usize = 8192;

pub(super) struct Hub {
    requests: SyncSender<Admission>,
    busy: Arc<AtomicBool>,
}

struct Admission {
    stream: UnixStream,
    size: Size,
    control: UnixStream,
    transcripts: bool,
}

pub(super) fn open() -> Result<(Hub, File)> {
    let master = open_master().context("opening managed PTY master")?;
    let fd = master.as_raw_fd();
    check(unsafe { libc::grantpt(fd) }).context("granting managed PTY access")?;
    check(unsafe { libc::unlockpt(fd) }).context("unlocking managed PTY")?;
    let slave = open_slave(&master).context("opening managed PTY slave")?;

    let (requests, pending) = mpsc::sync_channel(1);
    let busy = Arc::new(AtomicBool::new(false));
    let occupied = busy.clone();
    thread::Builder::new()
        .name("manager-pty".into())
        .spawn(move || drain(master, pending, &occupied))?;
    Ok((Hub { requests, busy }, slave))
}

#[cfg(target_vendor = "apple")]
fn open_master() -> io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt;

    File::options()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOCTTY | libc::O_NONBLOCK)
        .open("/dev/ptmx")
}

#[cfg(not(target_vendor = "apple"))]
fn open_master() -> io::Result<File> {
    let flags = libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC | libc::O_NONBLOCK;
    let fd = check(unsafe { libc::posix_openpt(flags) })?;
    Ok(unsafe { File::from_raw_fd(fd) })
}

#[cfg(target_os = "linux")]
fn open_slave(master: &File) -> io::Result<File> {
    let flags = libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC;
    let fd = check(unsafe { libc::ioctl(master.as_raw_fd(), libc::TIOCGPTPEER, flags) })?;
    Ok(unsafe { File::from_raw_fd(fd) })
}

#[cfg(not(target_os = "linux"))]
fn open_slave(master: &File) -> io::Result<File> {
    use std::ffi::{CStr, OsStr};
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::OpenOptionsExt;
    use std::sync::Mutex;

    static PTSNAME: Mutex<()> = Mutex::new(());
    let _guard = PTSNAME
        .lock()
        .map_err(|_| io::Error::other("ptsname lock poisoned"))?;
    let name = unsafe { libc::ptsname(master.as_raw_fd()) };
    if name.is_null() {
        return Err(io::Error::last_os_error());
    }
    let name = OsStr::from_bytes(unsafe { CStr::from_ptr(name) }.to_bytes());
    File::options()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOCTTY)
        .open(name)
}

fn check(ret: libc::c_int) -> io::Result<libc::c_int> {
    if ret < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(ret)
    }
}

impl Hub {
    pub(super) fn attach(
        &self,
        stream: UnixStream,
        size: Size,
        control: UnixStream,
        transcripts: bool,
    ) -> Result<()> {
        ensure!(
            !self.busy.swap(true, Ordering::AcqRel),
            "this session already has an attached client"
        );
        if self
            .requests
            .try_send(Admission {
                stream,
                size,
                control,
                transcripts,
            })
            .is_err()
        {
            self.busy.store(false, Ordering::Release);
            bail!("the session PTY is closed");
        }
        Ok(())
    }
}

fn drain(mut master: File, requests: Receiver<Admission>, busy: &AtomicBool) {
    let mut client: Option<Client> = None;
    let mut pending = None;
    let mut bytes = [0; CHUNK];
    loop {
        let request = match pending.take() {
            Some(request) => Some(request),
            None => match requests.try_recv() {
                Ok(request) => Some(request),
                Err(TryRecvError::Empty) => None,
                Err(TryRecvError::Disconnected) => break,
            },
        };
        if let Some(request) = request {
            let mut next = Client::new(request.stream, request.control, request.transcripts);
            if next
                .prepare(&mut master, &request.size, &mut bytes)
                .is_err()
            {
                next.close(busy);
            } else {
                client = Some(next);
            }
        }
        let progress = if let Some(current) = &mut client {
            match current.pump(&mut master, &mut bytes) {
                Ok(progress) => progress,
                Err(_) => {
                    if let Some(current) = client.take() {
                        current.close(busy);
                    }
                    true
                }
            }
        } else {
            match master.read(&mut bytes) {
                Ok(n) => n != 0,
                Err(error) if transient(&error) || error.raw_os_error() == Some(libc::EIO) => false,
                Err(_) => break,
            }
        };
        if !progress {
            match requests.recv_timeout(TICK) {
                Ok(request) => pending = Some(request),
                Err(mpsc::RecvTimeoutError::Timeout) => (),
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
    }
    if let Some(current) = client {
        current.close(busy);
    }
}

struct Client {
    input: BufReader<UnixStream>,
    control: UnixStream,
    attached: bool,
    transcripts: bool,
    frame: Vec<u8>,
    to_master: Pending,
    to_client: Pending,
}

impl Client {
    fn new(stream: UnixStream, control: UnixStream, transcripts: bool) -> Self {
        Self {
            input: BufReader::new(stream),
            control,
            attached: false,
            transcripts,
            frame: Vec::new(),
            to_master: Pending::default(),
            to_client: Pending::default(),
        }
    }

    fn prepare(&mut self, master: &mut File, size: &Size, scratch: &mut [u8]) -> Result<()> {
        self.input.get_ref().set_nonblocking(true)?;
        let slave = open_slave(master)?;
        check(unsafe { libc::tcflush(slave.as_raw_fd(), libc::TCIFLUSH) })?;
        drop(slave);
        for _ in 0..32 {
            match master.read(scratch) {
                Ok(0) => break,
                Ok(_) => (),
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                Err(error) => return Err(error.into()),
            }
        }
        resize(master, size)?;
        let mut ack = Vec::new();
        write_frame(&mut ack, &Response::Ok)?;
        self.to_client.set(&ack);
        Ok(())
    }

    fn pump(&mut self, master: &mut File, scratch: &mut [u8]) -> Result<bool> {
        let mut progress = self.to_client.flush(self.input.get_mut())?;
        if !self.attached {
            if !self.to_client.is_empty() {
                return Ok(progress);
            }
            let command = if self.transcripts {
                RunnerCommand::AttachWithTranscripts
            } else {
                RunnerCommand::Attach
            };
            send_frame(&self.control, &command)?;
            self.attached = true;
        }

        progress |= self.to_master.flush(master)?;
        if self.to_master.is_empty() {
            progress |= self.read_input(master)?;
        }
        if self.to_client.is_empty() {
            match master.read(scratch) {
                Ok(0) => bail!("managed PTY closed"),
                Ok(n) => {
                    self.to_client.set(&scratch[..n]);
                    progress = true;
                }
                Err(error) if transient(&error) => (),
                Err(error) => return Err(error.into()),
            }
        }
        Ok(progress)
    }

    fn read_input(&mut self, master: &File) -> Result<bool> {
        let available = match self.input.fill_buf() {
            Ok(available) => available,
            Err(error) if transient(&error) => return Ok(false),
            Err(error) => return Err(error.into()),
        };
        ensure!(!available.is_empty(), "attach client disconnected");
        let newline = available.iter().position(|&byte| byte == b'\n');
        let count = newline.map_or(available.len(), |end| end + 1);
        ensure!(
            self.frame.len() + count <= FRAME,
            "invalid attach input frame length"
        );
        self.frame.extend_from_slice(&available[..count]);
        self.input.consume(count);
        if newline.is_some() {
            let input = read_frame(&mut self.frame.as_slice())?.context("missing attach input")?;
            self.frame.clear();
            match input {
                AttachInput::Resize(size) => {
                    resize(master, &size)?;
                    send_frame(&self.control, &RunnerCommand::Resize)?;
                }
                AttachInput::Input(bytes) => self.to_master.set(&bytes),
            }
        }
        Ok(true)
    }

    fn close(self, busy: &AtomicBool) {
        if self.attached {
            let _ = send_frame(&self.control, &RunnerCommand::Detach);
        }
        busy.store(false, Ordering::Release);
        let _ = self.input.get_ref().shutdown(Shutdown::Both);
    }
}

fn resize(master: &File, size: &Size) -> io::Result<()> {
    let size = libc::winsize {
        ws_row: size.rows,
        ws_col: size.cols,
        ws_xpixel: size.xpixel,
        ws_ypixel: size.ypixel,
    };
    check(unsafe { libc::ioctl(master.as_raw_fd(), libc::TIOCSWINSZ, &size) })?;
    Ok(())
}

fn send_frame(stream: &UnixStream, message: &impl Serialize) -> Result<()> {
    let mut frame = Vec::new();
    write_frame(&mut frame, message)?;
    let sent = loop {
        let count = unsafe {
            libc::send(
                stream.as_raw_fd(),
                frame.as_ptr().cast(),
                frame.len(),
                libc::MSG_DONTWAIT | libc::MSG_NOSIGNAL,
            )
        };
        if count >= 0 {
            break count as usize;
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error.into());
        }
    };
    ensure!(sent == frame.len(), "short write to attach socket");
    Ok(())
}

fn transient(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
    )
}

#[derive(Default)]
struct Pending {
    bytes: Vec<u8>,
    offset: usize,
    deadline: Option<Instant>,
}

impl Pending {
    fn is_empty(&self) -> bool {
        self.offset == self.bytes.len()
    }

    fn set(&mut self, bytes: &[u8]) {
        self.bytes.clear();
        self.bytes.extend_from_slice(bytes);
        self.offset = 0;
        self.deadline = Some(Instant::now() + STALL);
    }

    fn flush(&mut self, output: &mut impl Write) -> Result<bool> {
        if self.is_empty() {
            return Ok(false);
        }
        match output.write(&self.bytes[self.offset..]) {
            Ok(0) => bail!("attach channel closed"),
            Ok(n) => {
                self.offset += n;
                self.deadline = Some(Instant::now() + STALL);
                Ok(true)
            }
            Err(error) if transient(&error) => {
                ensure!(
                    self.deadline
                        .is_some_and(|deadline| Instant::now() < deadline),
                    "attach channel stalled"
                );
                Ok(false)
            }
            Err(error) => Err(error.into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Client, Pending, check, open};
    use crate::manager::{AttachInput, Response, RunnerCommand, Size, read_frame, write_frame};
    use anyhow::Result;
    use std::fs::File;
    use std::io::{self, BufReader, Read, Write};
    use std::os::fd::{AsRawFd, OwnedFd};
    use std::os::unix::net::UnixStream;
    use std::time::{Duration, Instant};

    #[test]
    fn input_frames_can_span_reads_or_share_a_read() -> Result<()> {
        let (stream, mut peer) = UnixStream::pair()?;
        let (control, _) = UnixStream::pair()?;
        let (master, mut slave) = UnixStream::pair()?;
        slave.set_read_timeout(Some(Duration::from_secs(2)))?;
        let mut master = File::from(OwnedFd::from(master));
        stream.set_nonblocking(true)?;
        let mut client = Client::new(stream, control, false);
        let mut frames = Vec::new();
        write_frame(&mut frames, &AttachInput::Input(vec![0, 255]))?;
        write_frame(&mut frames, &AttachInput::Input(vec![42]))?;

        peer.write_all(&frames[..2])?;
        assert!(client.read_input(&master)?);
        assert!(client.to_master.is_empty());
        assert!(!client.read_input(&master)?);
        peer.write_all(&frames[2..])?;
        for _ in 0..2 {
            assert!(client.read_input(&master)?);
            assert!(client.to_master.flush(&mut master)?);
        }
        let mut bytes = [0; 3];
        slave.read_exact(&mut bytes)?;
        assert_eq!(bytes, [0, 255, 42]);
        assert!(!client.read_input(&master)?);
        Ok(())
    }

    struct Blocked;

    impl Write for Blocked {
        fn write(&mut self, _: &[u8]) -> io::Result<usize> {
            Err(io::ErrorKind::WouldBlock.into())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn pending_write_preserves_partial_bytes_and_expires_on_stall() -> Result<()> {
        let mut pending = Pending::default();
        pending.set(b"test");
        let mut first = [0; 2];
        assert!(pending.flush(&mut first.as_mut_slice())?);
        assert_eq!(&first, b"te");
        assert!(!pending.is_empty());
        let mut rest = Vec::new();
        assert!(pending.flush(&mut rest)?);
        assert_eq!(rest, b"st");
        assert!(pending.is_empty());

        pending.set(b"blocked");
        assert!(!pending.flush(&mut Blocked)?);
        pending.deadline = Some(Instant::now());
        assert!(pending.flush(&mut Blocked).is_err());
        Ok(())
    }

    #[test]
    fn attach_is_exclusive_and_drop_disconnects_the_client() -> Result<()> {
        check_attachment(false)
    }

    #[test]
    fn attach_can_route_a_request_for_the_transcript_picker() -> Result<()> {
        check_attachment(true)
    }

    fn check_attachment(transcripts: bool) -> Result<()> {
        let (hub, mut slave) = match open() {
            Ok(pair) => pair,
            Err(error)
                if error.downcast_ref::<io::Error>().is_some_and(|error| {
                    matches!(
                        error.kind(),
                        io::ErrorKind::PermissionDenied | io::ErrorKind::NotFound
                    )
                }) =>
            {
                return Ok(());
            }
            Err(error) => return Err(error),
        };
        assert_ne!(
            check(unsafe { libc::fcntl(slave.as_raw_fd(), libc::F_GETFD) })? & libc::FD_CLOEXEC,
            0
        );
        let size = Size {
            rows: 24,
            cols: 80,
            xpixel: 0,
            ypixel: 0,
        };
        let (stream, peer) = UnixStream::pair()?;
        let (control, runner) = UnixStream::pair()?;
        let timeout = Some(Duration::from_secs(2));
        peer.set_read_timeout(timeout)?;
        runner.set_read_timeout(timeout)?;
        slave.write_all(b"old")?;
        hub.attach(stream, size, control.try_clone()?, transcripts)?;

        let (other, _other_peer) = UnixStream::pair()?;
        assert!(hub.attach(other, size, control, !transcripts).is_err());
        let mut peer = BufReader::new(peer);
        let mut runner = BufReader::new(runner);
        assert!(matches!(read_frame(&mut peer)?, Some(Response::Ok)));
        assert!(matches!(
            (read_frame(&mut runner)?, transcripts),
            (Some(RunnerCommand::Attach), false)
                | (Some(RunnerCommand::AttachWithTranscripts), true)
        ));
        slave.write_all(b"new")?;
        let mut bytes = [0; 3];
        peer.read_exact(&mut bytes)?;
        assert_eq!(&bytes, b"new");
        drop(hub);
        assert!(matches!(
            read_frame(&mut runner)?,
            Some(RunnerCommand::Detach)
        ));
        assert_eq!(peer.read(&mut bytes)?, 0);
        Ok(())
    }
}
