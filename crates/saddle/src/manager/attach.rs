use std::io::{self, Error, ErrorKind, IsTerminal, Read, Write, stdin, stdout};
use std::mem::{take, zeroed};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use libc::{
    F_GETFL, F_SETFL, O_NONBLOCK, POLLERR, POLLHUP, POLLIN, POLLNVAL, POLLOUT, TIOCGWINSZ, fcntl,
    ioctl, poll, pollfd, read, winsize, write,
};
use ratatui::crossterm::terminal::{disable_raw_mode, enable_raw_mode};

use super::{AttachInput, Request, Response, Size, connect, write_frame};
use crate::paths::Paths;

const TICK: Duration = Duration::from_millis(100);
const KEY_WAIT: Duration = Duration::from_millis(40);
const STALL: Duration = Duration::from_secs(2);
const RESET_WAIT: Duration = Duration::from_millis(200);
const DETACH: u8 = 0x1d;
const DETACH_CSI: &[u8] = b"\x1b[93;5u";
const RESET: &[u8] = b"\x1b[?1006l\x1b[?1015l\x1b[?1003l\x1b[?1002l\x1b[?1000l\x1b[?1004l\x1b[?2004l\x1b[?1l\x1b>\x1b[0m\x1b[?1049l\x1b[?25h";

pub(super) fn run(paths: &Paths, id: String, transcripts: bool) -> Result<()> {
    let input = stdin();
    let mut output = stdout();
    ensure!(
        input.is_terminal() && output.is_terminal(),
        "attach needs a terminal on stdin and stdout"
    );
    let (input, output_fd) = (input.as_raw_fd(), output.as_raw_fd());
    let dimensions = tty_size(output_fd).context("reading the terminal size")?;
    let (mut stream, response) = connect(
        paths,
        Request::Attach {
            id,
            size: size(dimensions),
            transcripts,
        },
    )?;
    match response {
        Response::Ok => (),
        Response::Error(error) => bail!("{error}"),
        _ => bail!("unexpected manager response to attach"),
    }
    stream.set_nonblocking(true)?;
    output.flush()?;
    let _input_flags = Nonblocking::set(input).context("setting terminal input nonblocking")?;
    let _output_flags =
        Nonblocking::set(output_fd).context("setting terminal output nonblocking")?;
    enable_raw_mode().context("entering raw terminal mode for attach")?;
    let _screen = Screen(output_fd);
    let result = relay(&mut stream, input, output_fd, dimensions);
    drop(stream);
    result
}

struct Nonblocking {
    fd: RawFd,
    flags: i32,
}

impl Nonblocking {
    fn set(fd: RawFd) -> Result<Self> {
        let flags = unsafe { fcntl(fd, F_GETFL) };
        if flags < 0 || unsafe { fcntl(fd, F_SETFL, flags | O_NONBLOCK) } < 0 {
            return Err(Error::last_os_error().into());
        }
        Ok(Self { fd, flags })
    }
}

impl Drop for Nonblocking {
    fn drop(&mut self) {
        unsafe { fcntl(self.fd, F_SETFL, self.flags) };
    }
}

struct Screen(RawFd);

impl Drop for Screen {
    fn drop(&mut self) {
        let deadline = Instant::now() + RESET_WAIT;
        let mut bytes = RESET;
        while !bytes.is_empty() && Instant::now() < deadline {
            match write_tty(self.0, bytes) {
                Ok(n) if n > 0 => bytes = &bytes[n..],
                Ok(_) => break,
                Err(error) if retryable(&error) => {
                    let mut fd = [watch(self.0, POLLOUT)];
                    if wait(&mut fd, deadline.saturating_duration_since(Instant::now())).is_err()
                        || fd[0].revents & (POLLERR | POLLHUP | POLLNVAL) != 0
                    {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
        let _ = disable_raw_mode();
    }
}

fn tty_size(fd: RawFd) -> Result<[u16; 4]> {
    let mut ws: winsize = unsafe { zeroed() };
    if unsafe { ioctl(fd, TIOCGWINSZ, &mut ws) } < 0 {
        return Err(Error::last_os_error().into());
    }
    Ok([ws.ws_row, ws.ws_col, ws.ws_xpixel, ws.ws_ypixel])
}

fn size([rows, cols, xpixel, ypixel]: [u16; 4]) -> Size {
    Size {
        rows,
        cols,
        xpixel,
        ypixel,
    }
}

fn read_tty(fd: RawFd, bytes: &mut [u8]) -> io::Result<usize> {
    count(unsafe { read(fd, bytes.as_mut_ptr().cast(), bytes.len()) })
}

fn write_tty(fd: RawFd, bytes: &[u8]) -> io::Result<usize> {
    count(unsafe { write(fd, bytes.as_ptr().cast(), bytes.len()) })
}

fn count(n: isize) -> io::Result<usize> {
    if n < 0 {
        Err(Error::last_os_error())
    } else {
        Ok(n as usize)
    }
}

fn retryable(error: &Error) -> bool {
    matches!(error.kind(), ErrorKind::Interrupted | ErrorKind::WouldBlock)
}

fn watch(fd: RawFd, events: i16) -> pollfd {
    pollfd {
        fd: if events == 0 { -1 } else { fd },
        events,
        revents: 0,
    }
}

fn wait(fds: &mut [pollfd], timeout: Duration) -> Result<()> {
    if unsafe { poll(fds.as_mut_ptr(), fds.len() as _, timeout.as_millis() as i32) } < 0 {
        let error = Error::last_os_error();
        if error.kind() != ErrorKind::Interrupted {
            return Err(error.into());
        }
        for fd in fds {
            fd.revents = 0;
        }
    }
    Ok(())
}

fn relay(
    stream: &mut UnixStream,
    input: RawFd,
    output: RawFd,
    mut dimensions: [u16; 4],
) -> Result<()> {
    let mut resized = Instant::now();
    let mut received = [0; 8192];
    let mut to_tty = 0..0;
    let mut typed = [0; 4096];
    let mut keys = Vec::new();
    let mut key_at = Instant::now();
    let mut frame = Vec::new();
    let mut sent = 0;
    let mut socket_progress = Instant::now();
    let mut tty_progress = Instant::now();
    let mut detach = false;
    let mut peer_closed = false;
    loop {
        if sent == frame.len() {
            if detach {
                return Ok(());
            }
            frame.clear();
            sent = 0;
            if !peer_closed && !keys.is_empty() && key_at.elapsed() >= KEY_WAIT {
                write_frame(&mut frame, &AttachInput::Input(take(&mut keys)))?;
                socket_progress = Instant::now();
            } else if !peer_closed && resized.elapsed() >= TICK {
                resized = Instant::now();
                let next = tty_size(output).context("reading the terminal size")?;
                if next != dimensions {
                    write_frame(&mut frame, &AttachInput::Resize(size(next)))?;
                    dimensions = next;
                    socket_progress = Instant::now();
                }
            }
        }
        ensure!(
            frame.len() == sent || socket_progress.elapsed() < STALL,
            "manager stopped reading terminal input"
        );
        ensure!(
            to_tty.is_empty() || tty_progress.elapsed() < STALL,
            "terminal stopped accepting output"
        );
        let mut fds = [
            watch(
                input,
                if frame.is_empty() && !peer_closed {
                    POLLIN
                } else {
                    0
                },
            ),
            watch(
                stream.as_raw_fd(),
                if to_tty.is_empty() { POLLIN } else { 0 }
                    | if sent < frame.len() { POLLOUT } else { 0 },
            ),
            watch(output, if to_tty.is_empty() { 0 } else { POLLOUT }),
        ];
        let timeout = if keys.is_empty() || !frame.is_empty() || peer_closed {
            TICK
        } else {
            KEY_WAIT.saturating_sub(key_at.elapsed())
        };
        wait(&mut fds, timeout).context("waiting for attached terminal I/O")?;
        let [terminal_in, socket, terminal_out] = fds.map(|fd| fd.revents);
        ensure!(
            (terminal_in | terminal_out | socket) & POLLNVAL == 0,
            "attached terminal descriptor closed"
        );
        if socket & (POLLERR | POLLHUP) != 0 {
            peer_closed = true;
            sent = frame.len();
        }
        if socket & (POLLIN | POLLHUP | POLLERR) != 0 && to_tty.is_empty() {
            match stream.read(&mut received) {
                Ok(0) => return Ok(()),
                Ok(n) => {
                    to_tty = 0..n;
                    tty_progress = Instant::now();
                }
                Err(error) if retryable(&error) => (),
                Err(error) => return Err(error).context("reading attached terminal output"),
            }
        }
        if terminal_out & (POLLOUT | POLLERR | POLLHUP) != 0 {
            match write_tty(output, &received[to_tty.clone()]) {
                Ok(0) => bail!("terminal stopped accepting output"),
                Ok(n) => {
                    to_tty.start += n;
                    tty_progress = Instant::now();
                }
                Err(error) if retryable(&error) => (),
                Err(error) => return Err(error).context("writing attached terminal output"),
            }
        }
        if socket & POLLOUT != 0 && sent < frame.len() {
            match stream.write(&frame[sent..]) {
                Ok(0) => bail!("manager stopped reading terminal input"),
                Ok(n) => {
                    sent += n;
                    socket_progress = Instant::now();
                }
                Err(error) if retryable(&error) => (),
                Err(error) if error.kind() == ErrorKind::BrokenPipe => {
                    peer_closed = true;
                    sent = frame.len();
                }
                Err(error) => return Err(error).context("sending attached terminal input"),
            }
        }
        if terminal_in & (POLLIN | POLLERR | POLLHUP) != 0 && !peer_closed {
            match read_tty(input, &mut typed) {
                Ok(0) => return Ok(()),
                Ok(n) => {
                    keys.extend_from_slice(&typed[..n]);
                    let (forward, detaching) = input_prefix(&keys);
                    detach = detaching;
                    if forward != 0 {
                        write_frame(&mut frame, &AttachInput::Input(keys[..forward].to_vec()))?;
                        keys.drain(..forward);
                        socket_progress = Instant::now();
                    }
                    key_at = Instant::now();
                }
                Err(error) if retryable(&error) => (),
                Err(error) => return Err(error).context("reading attached terminal input"),
            }
        }
    }
}

fn input_prefix(bytes: &[u8]) -> (usize, bool) {
    let raw = bytes.iter().position(|&byte| byte == DETACH);
    let enhanced = bytes
        .windows(DETACH_CSI.len())
        .position(|w| w == DETACH_CSI);
    if let Some(first) = raw.into_iter().chain(enhanced).min() {
        return (first, true);
    }
    let held = (1..DETACH_CSI.len())
        .rev()
        .find(|&n| bytes.ends_with(&DETACH_CSI[..n]))
        .unwrap_or(0);
    (bytes.len() - held, false)
}

#[cfg(test)]
mod tests {
    use super::{DETACH_CSI, input_prefix};

    #[test]
    fn forwards_non_detach_bytes_unchanged() {
        for bytes in [
            b"\xff\x00\x03\x1b[<0;1;1M".as_slice(),
            b"\x1b[93;6u",
            b"\x1b[I",
        ] {
            assert_eq!(input_prefix(bytes), (bytes.len(), false));
        }
    }

    #[test]
    fn consumes_detach_and_following_bytes() {
        assert_eq!(input_prefix(b"before\x1dafter"), (6, true));
        assert_eq!(input_prefix(b"before\x1b[93;5uafter"), (6, true));
    }

    #[test]
    fn retains_incomplete_enhanced_detach_prefix() {
        for split in 1..DETACH_CSI.len() {
            let mut bytes = b"before".to_vec();
            bytes.extend_from_slice(&DETACH_CSI[..split]);
            let (forward, detach) = input_prefix(&bytes);
            assert_eq!((forward, detach), (6, false));
            bytes.drain(..forward);
            bytes.extend_from_slice(&DETACH_CSI[split..]);
            assert_eq!(input_prefix(&bytes), (0, true));
        }
    }
}
