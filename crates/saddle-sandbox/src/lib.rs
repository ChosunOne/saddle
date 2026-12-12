use std::convert::Infallible;
use std::fmt;
#[cfg(target_os = "linux")]
use std::fs;
use std::fs::File;
use std::io::{self, Read, Write};
use std::mem::ManuallyDrop;
use std::net::TcpListener;
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

pub use saddle_cap::sandbox::SandboxSpec;

#[cfg(target_os = "linux")]
mod dns;
#[cfg(target_os = "linux")]
mod launch;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
mod macos_launch;
#[cfg(target_os = "linux")]
mod namespaces;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod relay;

pub const REQUIRED_LANDLOCK_ABI: i32 = 3;

pub const EXIT_SETUP_FAILED: i32 = 125;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Sandbox {
    Landlock(i32),
    Seatbelt,
}

impl fmt::Display for Sandbox {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Sandbox::Landlock(abi) => write!(formatter, "landlock ABI {abi}"),
            Sandbox::Seatbelt => formatter.write_str("seatbelt"),
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum SandboxError {
    #[error("exec is unavailable: {0}")]
    Unavailable(String),
    #[error("landlock: {0}")]
    Landlock(String),
    #[error("seatbelt: {0}")]
    Seatbelt(String),
    #[error("seccomp: {0}")]
    Seccomp(String),
    #[error("bad sandbox spec: {0}")]
    Spec(String),
    #[error("{0}: not found in PATH")]
    NotFound(String),
    #[error("{program}: {source}")]
    Exec { program: PathBuf, source: io::Error },
    #[error(transparent)]
    Io(#[from] io::Error),
}

impl SandboxError {
    fn exit_code(&self) -> i32 {
        match self {
            SandboxError::NotFound(_) => 127,
            SandboxError::Exec { source, .. } if source.kind() == io::ErrorKind::NotFound => 127,
            SandboxError::Exec { .. } => 126,
            _ => EXIT_SETUP_FAILED,
        }
    }
}

pub fn landlock_abi() -> Option<i32> {
    #[cfg(target_os = "linux")]
    {
        linux::landlock_abi()
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

pub fn availability() -> Result<Sandbox, String> {
    #[cfg(target_os = "linux")]
    {
        match landlock_abi() {
            Some(abi) if abi >= REQUIRED_LANDLOCK_ABI => Ok(Sandbox::Landlock(abi)),
            Some(abi) => Err(format!(
                "landlock ABI {abi} is below the required {REQUIRED_LANDLOCK_ABI} (Linux 6.2)"
            )),
            None => Err("landlock is not enabled in this kernel".into()),
        }
    }
    #[cfg(target_os = "macos")]
    {
        macos::availability()
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        Err("the exec sandbox supports Linux and macOS only".into())
    }
}

pub fn launch_availability() -> Result<(), String> {
    #[cfg(target_os = "linux")]
    {
        match landlock_abi() {
            Some(abi) if abi >= 6 => Ok(()),
            _ => Err("named launches require Linux with Landlock ABI 6 for signal and abstract socket isolation".into()),
        }
    }
    #[cfg(target_os = "macos")]
    {
        availability().map(|_| ())
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        Err("named launches support Linux and macOS only".into())
    }
}

pub fn launch_digest(path: &Path) -> Result<[u8; 32], SandboxError> {
    #[cfg(target_os = "linux")]
    {
        launch::digest(path)
    }
    #[cfg(target_os = "macos")]
    {
        macos_launch::digest(path)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = path;
        Err(SandboxError::Unavailable(
            "named launches support Linux and macOS only".into(),
        ))
    }
}

pub fn network_availability() -> Result<String, String> {
    #[cfg(target_os = "linux")]
    {
        if let Ok(value) = fs::read_to_string("/proc/sys/kernel/unprivileged_userns_clone")
            && value.trim() == "0"
        {
            return Err("unprivileged user namespaces are disabled".into());
        }
        let resolvers = namespaces::system_resolvers();
        if resolvers.is_empty() {
            return Ok(
                "its own namespace; no resolver on loopback, so only the proxy variables work"
                    .into(),
            );
        }
        Ok(format!(
            "its own namespace, and DNS answered for {} resolver(s) on loopback",
            resolvers.len()
        ))
    }
    #[cfg(target_os = "macos")]
    {
        macos::network_availability()
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        Err("a command's network supports Linux and macOS only".into())
    }
}

pub fn helper_main() -> ! {
    let err = match helper() {
        Ok(never) => match never {},
        Err(err) => err,
    };
    eprintln!("saddle-sandbox: {err}");
    process::exit(err.exit_code())
}

const SPEC_FD: i32 = 3;

pub const FIRST_LISTEN_FD: i32 = 3;

pub const TRANSFER_LISTEN_FD: i32 = 200;

fn dup_to_targets(sources: &[i32], first_target: i32, scratch: &mut Vec<i32>) -> io::Result<()> {
    scratch.clear();
    let base = first_target.saturating_add(sources.len() as i32);
    for source in sources {
        let duplicated = unsafe { libc::fcntl(*source, libc::F_DUPFD_CLOEXEC, base) };
        if duplicated < 0 {
            return Err(io::Error::last_os_error());
        }
        scratch.push(duplicated);
    }
    for (index, source) in scratch.iter().enumerate() {
        if unsafe { libc::dup2(*source, first_target + index as i32) } < 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

fn helper() -> Result<Infallible, SandboxError> {
    let (spec, spec_was_on_stdin) = match spec_from_fd3() {
        Some(bytes) => (parse_spec(bytes)?, false),
        None => {
            let mut buf = Vec::new();
            io::stdin().read_to_end(&mut buf)?;
            (parse_spec(buf)?, true)
        }
    };
    if spec_was_on_stdin {
        reopen_stdin_null()?;
    }
    enter(&spec)
}

fn parse_spec(bytes: Vec<u8>) -> Result<SandboxSpec, SandboxError> {
    serde_json::from_slice(&bytes).map_err(|e| SandboxError::Spec(e.to_string()))
}

fn spec_from_fd3() -> Option<Vec<u8>> {
    let mut file = ManuallyDrop::new(unsafe { File::from_raw_fd(SPEC_FD) });
    let mut buf = Vec::new();
    match file.read_to_end(&mut buf) {
        Ok(_) if !buf.is_empty() => Some(buf),
        _ => None,
    }
}

pub fn spawn(helper: &Path, helper_args: &[&str], spec: &SandboxSpec) -> io::Result<Child> {
    let payload = serde_json::to_vec(spec).map_err(io::Error::other)?;
    let (mut ours, theirs) = UnixStream::pair()?;
    let sources = [theirs.as_raw_fd()];
    let mut scratch = Vec::with_capacity(1);
    let mut command = Command::new(helper);
    command
        .args(helper_args)
        .env_clear()
        .process_group(0)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    unsafe {
        command.pre_exec(move || dup_to_targets(&sources, SPEC_FD, &mut scratch));
    }
    let child = command.spawn()?;
    let _ = ours.write_all(&payload);
    drop(ours);
    drop(theirs);
    Ok(child)
}

fn reopen_stdin_null() -> io::Result<()> {
    let null = File::open("/dev/null")?;
    if unsafe { libc::dup2(null.as_raw_fd(), 0) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

pub fn enter(spec: &SandboxSpec) -> Result<Infallible, SandboxError> {
    if spec.argv.is_empty() {
        return Err(SandboxError::Spec("empty argv".into()));
    }
    let host_execution = spec
        .named_launch
        .as_ref()
        .is_some_and(|guard| guard.host_execution);
    if !host_execution {
        apply_open_files(spec)?;
    }
    #[cfg(target_os = "linux")]
    {
        linux::enter(spec)
    }
    #[cfg(target_os = "macos")]
    {
        macos::enter(spec)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = spec;
        Err(SandboxError::Unavailable(
            "the exec sandbox supports Linux and macOS only".into(),
        ))
    }
}

fn apply_open_files(spec: &SandboxSpec) -> Result<(), SandboxError> {
    let Some(limit) = spec.open_files else {
        return Ok(());
    };
    let mut inherited = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut inherited) } != 0 {
        return Err(io::Error::last_os_error().into());
    }
    let limit = limit.min(inherited.rlim_max);
    if limit < 256 {
        return Err(SandboxError::Spec(format!(
            "the open-file hard limit {limit} is below 256, which a sandboxed command needs"
        )));
    }
    let rlimit = libc::rlimit {
        rlim_cur: limit,
        rlim_max: limit,
    };
    if unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &rlimit) } != 0 {
        return Err(io::Error::last_os_error().into());
    }
    Ok(())
}

fn resolve_program(program: &str, env: &[(String, String)]) -> Result<PathBuf, SandboxError> {
    if program.contains('/') {
        return Ok(PathBuf::from(program));
    }
    let path = env
        .iter()
        .find(|(k, _)| k == "PATH")
        .map(|(_, v)| v.as_str())
        .unwrap_or("");
    for dir in path.split(':').filter(|d| !d.is_empty()) {
        let candidate = Path::new(dir).join(program);
        if is_executable(&candidate) {
            return Ok(candidate);
        }
    }
    Err(SandboxError::NotFound(program.to_owned()))
}

fn is_executable(path: &Path) -> bool {
    path.metadata()
        .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Output {
    pub code: Option<i32>,
    pub signal: Option<i32>,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub timed_out: bool,
    pub cancelled: bool,
    pub truncated: bool,
}

pub fn run(
    helper: &Path,
    helper_args: &[&str],
    spec: &SandboxSpec,
    timeout: Duration,
    output_limit: usize,
    cancel: &AtomicBool,
    service: &mut dyn FnMut(),
) -> io::Result<Output> {
    run_observed(
        helper,
        helper_args,
        spec,
        Some(timeout),
        output_limit,
        cancel,
        service,
        None,
        &[],
    )
}

#[derive(Default, Clone, Debug)]
pub struct Capture {
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub truncated: bool,
}

#[allow(clippy::too_many_arguments)]
pub fn run_observed(
    helper: &Path,
    helper_args: &[&str],
    spec: &SandboxSpec,
    timeout: Option<Duration>,
    output_limit: usize,
    cancel: &AtomicBool,
    service: &mut dyn FnMut(),
    capture: Option<Arc<Mutex<Capture>>>,
    listeners: &[TcpListener],
) -> io::Result<Output> {
    let mut command = Command::new(helper);
    command
        .args(helper_args)
        .env_clear()
        .process_group(0)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if !listeners.is_empty() {
        let fds: Vec<i32> = listeners.iter().map(AsRawFd::as_raw_fd).collect();
        let mut scratch = Vec::with_capacity(fds.len());
        unsafe {
            command.pre_exec(move || dup_to_targets(&fds, TRANSFER_LISTEN_FD, &mut scratch));
        }
    }
    let mut child = command.spawn()?;
    let pgid = child.id() as libc::pid_t;

    let payload = serde_json::to_vec(spec).map_err(io::Error::other)?;
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(&payload);
    }

    let (tx, rx) = mpsc::channel();
    for (stream, is_err) in [
        (
            child
                .stdout
                .take()
                .map(|s| Box::new(s) as Box<dyn Read + Send>),
            false,
        ),
        (
            child
                .stderr
                .take()
                .map(|s| Box::new(s) as Box<dyn Read + Send>),
            true,
        ),
    ] {
        let Some(stream) = stream else { continue };
        let tx = tx.clone();
        let capture = capture.clone();
        thread::spawn(move || {
            let _ = tx.send((is_err, read_limited(stream, output_limit, capture, is_err)));
        });
    }
    drop(tx);

    let deadline = timeout.map(|timeout| Instant::now() + timeout);
    let mut timed_out = false;
    let mut cancelled = false;
    let host_execution = spec
        .named_launch
        .as_ref()
        .is_some_and(|guard| guard.host_execution);
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break Some(status);
        }
        if cancel.load(Ordering::SeqCst) {
            cancelled = true;
            break stop_child(&mut child, pgid, host_execution)?;
        }
        if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
            timed_out = true;
            break stop_child(&mut child, pgid, host_execution)?;
        }
        service();
        thread::sleep(Duration::from_millis(10));
    };
    kill_group(pgid);
    if status.is_none() {
        thread::spawn(move || {
            let _ = child.wait();
        });
    }

    let mut out = Output {
        code: status.and_then(|status| status.code()),
        signal: status.and_then(|status| status.signal()),
        stdout: Vec::new(),
        stderr: Vec::new(),
        timed_out,
        cancelled,
        truncated: false,
    };
    let grace = Instant::now() + Duration::from_secs(1);
    for _ in 0..2 {
        let left = grace.saturating_duration_since(Instant::now());
        let Ok((is_err, (bytes, truncated))) = rx.recv_timeout(left) else {
            break;
        };
        out.truncated |= truncated;
        if is_err {
            out.stderr = bytes
        } else {
            out.stdout = bytes
        }
    }
    Ok(out)
}

fn stop_child(
    child: &mut Child,
    pgid: libc::pid_t,
    host_execution: bool,
) -> io::Result<Option<ExitStatus>> {
    kill_group(pgid);
    if !host_execution {
        return child.wait().map(Some);
    }
    let _ = child.kill();
    let until = Instant::now() + Duration::from_millis(100);
    loop {
        let status = child.try_wait()?;
        if status.is_some() || Instant::now() >= until {
            return Ok(status);
        }
        thread::sleep(Duration::from_millis(10));
    }
}

fn kill_group(pgid: libc::pid_t) {
    unsafe {
        libc::kill(-pgid, libc::SIGKILL);
    }
}

fn read_limited(
    mut stream: impl Read,
    limit: usize,
    capture: Option<Arc<Mutex<Capture>>>,
    is_err: bool,
) -> (Vec<u8>, bool) {
    let mut out = Vec::new();
    let mut buf = [0u8; 8192];
    let mut truncated = false;
    loop {
        match stream.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                let room = limit.saturating_sub(out.len());
                out.extend_from_slice(&buf[..n.min(room)]);
                truncated |= n > room;
                if let Some(capture) = &capture
                    && let Ok(mut capture) = capture.lock()
                {
                    let bytes = if is_err {
                        &mut capture.stderr
                    } else {
                        &mut capture.stdout
                    };
                    let room = limit.saturating_sub(bytes.len());
                    bytes.extend_from_slice(&buf[..n.min(room)]);
                    capture.truncated |= n > room;
                }
            }
        }
    }
    (out, truncated)
}

#[cfg(test)]
mod tests {
    use std::mem::zeroed;

    use super::*;

    fn identity(fd: i32) -> (u64, u64) {
        let mut stat = unsafe { zeroed::<libc::stat>() };
        assert_eq!(unsafe { libc::fstat(fd, &mut stat) }, 0);
        (stat.st_dev as u64, stat.st_ino as u64)
    }

    fn cloexec(fd: i32) -> bool {
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
        assert!(flags >= 0);
        flags & libc::FD_CLOEXEC != 0
    }

    #[test]
    fn descriptor_passing_survives_sources_that_are_also_targets() {
        let (first, _first_peer) = UnixStream::pair().unwrap();
        let (second, _second_peer) = UnixStream::pair().unwrap();
        let first_target = unsafe { libc::fcntl(first.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 300) };
        assert!(first_target >= 300);
        let second_target = first_target + 1;
        assert_eq!(
            unsafe { libc::dup2(second.as_raw_fd(), second_target) },
            second_target
        );
        let mut scratch = Vec::with_capacity(2);
        dup_to_targets(&[first_target, second_target], first_target, &mut scratch).unwrap();
        assert!(!cloexec(first_target));
        assert!(!cloexec(second_target));
        assert_eq!(identity(first_target), identity(first.as_raw_fd()));
        assert_eq!(identity(second_target), identity(second.as_raw_fd()));

        dup_to_targets(&[second_target, first_target], first_target, &mut scratch).unwrap();
        assert_eq!(identity(first_target), identity(second.as_raw_fd()));
        assert_eq!(identity(second_target), identity(first.as_raw_fd()));
        unsafe {
            libc::close(first_target);
            libc::close(second_target);
        }
    }
}
