use std::env;
#[cfg(target_os = "linux")]
use std::ffi::CString;
use std::fs;
use std::fs::OpenOptions;
use std::io;
use std::io::Read;
use std::io::Result;
use std::io::{BufRead, BufReader, Write};
#[cfg(target_os = "linux")]
use std::mem::size_of_val;
use std::net::TcpStream;
#[cfg(target_os = "linux")]
use std::os::fd::AsRawFd;
#[cfg(target_os = "linux")]
use std::os::linux::net::SocketAddrExt;
#[cfg(target_os = "linux")]
use std::os::unix::ffi::OsStrExt;
#[cfg(target_os = "linux")]
use std::os::unix::fs::{MetadataExt, PermissionsExt};
#[cfg(target_os = "linux")]
use std::os::unix::net::SocketAddr;
use std::os::unix::net::UnixListener;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process;
#[cfg(target_os = "linux")]
use std::ptr::null_mut;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;
use std::time::Instant;

#[cfg(target_os = "linux")]
use saddle_cap::sandbox::NamedLaunch;
use saddle_cap::sandbox::{SYSTEM_READ, SYSTEM_WRITE};
#[cfg(target_os = "linux")]
use saddle_sandbox::{EXIT_SETUP_FAILED, launch_availability};
use saddle_sandbox::{SandboxSpec, availability, run, spawn};

const PROBE: &str = "SADDLE_SANDBOX_PROBE";
#[cfg(target_os = "linux")]
const LISTENER_GID: &str = "SADDLE_LISTENER_GID";
const MARK: &str = "probe-result:";
static NEVER: AtomicBool = AtomicBool::new(false);

#[test]
fn probe() {
    let Ok(action) = env::var(PROBE) else {
        return;
    };
    let (verb, arg) = action.split_once(':').unwrap_or((action.as_str(), ""));
    if verb == "chat" {
        let mut out = io::stdout();
        for line in io::stdin().lines() {
            writeln!(out, "{MARK}echo {}", line.unwrap()).unwrap();
            out.flush().unwrap();
        }
        process::exit(0);
    }
    #[cfg(target_os = "linux")]
    if verb == "unix-listen" {
        let expected = env::var(LISTENER_GID).unwrap().parse::<u32>().unwrap();
        assert_eq!(unsafe { libc::getgid() }, expected);
        let root = Path::new(arg);
        let in_dir = root.join("listen");
        assert_eq!(
            UnixStream::connect(root.join("host.sock"))
                .unwrap_err()
                .raw_os_error(),
            Some(libc::EPERM)
        );
        assert_eq!(
            UnixListener::bind(root.join("write/outside.sock"))
                .unwrap_err()
                .raw_os_error(),
            Some(libc::EACCES)
        );
        assert_eq!(
            fs::write(in_dir.join("file"), b"no")
                .unwrap_err()
                .raw_os_error(),
            Some(libc::EACCES)
        );
        let abstract_addr = abstract_addr(root);
        let _abstract_listener = UnixListener::bind_addr(&abstract_addr).unwrap();
        let listener = UnixListener::bind(in_dir.join("reply.sock")).unwrap();
        let (mut client, _) = listener.accept().unwrap();
        let mut byte = [0; 1];
        client.read_exact(&mut byte).unwrap();
        assert_eq!(byte, [b'?']);
        client.write_all(b"!").unwrap();
        process::exit(0);
    }
    #[cfg(target_os = "linux")]
    if verb == "host-listener" {
        let mut ids = env::var(LISTENER_GID)
            .unwrap()
            .split(' ')
            .map(|number| number.parse::<u32>().unwrap())
            .collect::<Vec<_>>()
            .into_iter();
        let requester = ids.next().unwrap();
        let primary_gid = ids.next().unwrap();
        let group = ids.next().unwrap();
        let peer = ids.next().unwrap();
        assert_ne!(peer, requester);
        assert_ne!(primary_gid, group);
        assert_eq!(unsafe { libc::getuid() }, requester);
        assert_eq!(unsafe { libc::getgid() }, primary_gid);
        let mut groups = vec![0; unsafe { libc::getgroups(0, null_mut()) } as usize];
        assert_eq!(
            unsafe { libc::getgroups(groups.len() as i32, groups.as_mut_ptr()) },
            groups.len() as i32
        );
        assert!(!groups.contains(&group));
        let sock = Path::new(arg).join("host-listener-test.sock");
        let listener = UnixListener::bind(&sock).unwrap();
        assert_eq!(fs::symlink_metadata(&sock).unwrap().gid(), group);
        let cpath = CString::new(sock.as_os_str().as_bytes()).unwrap();
        assert_eq!(
            unsafe { libc::chown(cpath.as_ptr(), requester, group) },
            0,
            "{}",
            io::Error::last_os_error()
        );
        fs::set_permissions(&sock, fs::Permissions::from_mode(0o660)).unwrap();
        let (mut client, _) = listener.accept().unwrap();
        let mut cred = libc::ucred {
            pid: 0,
            uid: 0,
            gid: 0,
        };
        let mut len = size_of_val(&cred) as libc::socklen_t;
        assert_eq!(
            unsafe {
                libc::getsockopt(
                    client.as_raw_fd(),
                    libc::SOL_SOCKET,
                    libc::SO_PEERCRED,
                    (&mut cred as *mut libc::ucred).cast(),
                    &mut len,
                )
            },
            0
        );
        assert_eq!(cred.uid, peer);
        client.write_all(b"host listener ok\n").unwrap();
        process::exit(0);
    }
    let result: Result<String> = match verb {
        "read" => fs::read(arg).map(|b| format!("{} bytes", b.len())),
        "write" => fs::write(arg, b"x").map(|_| "written".into()),
        "truncate" => OpenOptions::new()
            .write(true)
            .open(arg)
            .and_then(|f| f.set_len(0))
            .map(|_| "truncated".into()),
        "tcp" => TcpStream::connect(arg).map(|_| "connected".into()),
        "unix" => UnixStream::connect(arg).map(|_| "connected".into()),
        "env" => Ok(env::vars().map(|(k, _)| k).collect::<Vec<_>>().join(",")),
        _ => panic!("unknown probe {verb}"),
    };
    let line = match result {
        Ok(s) => format!("{MARK}ok {s}"),
        Err(e) => format!("{MARK}err {}", e.raw_os_error().unwrap_or(-1)),
    };
    println!("{line}");
    io::stdout().flush().unwrap();
    process::exit(0);
}

struct Fixture {
    granted: tempfile::TempDir,
    writable: tempfile::TempDir,
    secret: tempfile::TempDir,
}

impl Fixture {
    fn new() -> Self {
        let f = Self {
            granted: tempfile::tempdir().unwrap(),
            writable: tempfile::tempdir().unwrap(),
            secret: tempfile::tempdir().unwrap(),
        };
        fs::write(f.granted.path().join("file"), b"granted").unwrap();
        fs::write(f.secret.path().join("file"), b"secret").unwrap();
        f
    }

    fn spec(&self, action: &str) -> SandboxSpec {
        let exe = env::current_exe().unwrap();
        let mut read: Vec<PathBuf> = SYSTEM_READ.iter().map(PathBuf::from).collect();
        read.push(exe.parent().unwrap().to_path_buf());
        read.push(self.granted.path().to_path_buf());
        let mut write: Vec<PathBuf> = SYSTEM_WRITE.iter().map(PathBuf::from).collect();
        write.push(self.writable.path().to_path_buf());
        SandboxSpec {
            argv: vec![
                exe.to_string_lossy().into_owned(),
                "--exact".into(),
                "probe".into(),
                "--nocapture".into(),
                "--test-threads=1".into(),
            ],
            cwd: self.granted.path().to_path_buf(),
            env: vec![
                (PROBE.into(), action.into()),
                ("PATH".into(), "/usr/bin:/bin".into()),
            ],
            read,
            write,
            net: None,
            named_launch: None,
        }
    }

    fn probe(&self, action: &str) -> String {
        let helper = Path::new(env!("CARGO_BIN_EXE_saddle-sandbox"));
        let out = run(
            helper,
            &[],
            &self.spec(action),
            Duration::from_secs(30),
            1 << 20,
            &NEVER,
            &mut || {},
        )
        .unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        stdout
            .lines()
            .find_map(|l| l.split_once(MARK).map(|(_, r)| r))
            .unwrap_or_else(|| {
                panic!(
                    "no probe result for {action}: {out:?}\nstderr: {}",
                    String::from_utf8_lossy(&out.stderr)
                )
            })
            .to_owned()
    }
}

#[test]
fn a_spawned_command_keeps_its_own_stdin_and_stdout() {
    if !sandbox_available() {
        return;
    }
    let fixture = Fixture::new();
    let helper = Path::new(env!("CARGO_BIN_EXE_saddle-sandbox"));
    let mut child = spawn(helper, &[], &fixture.spec("chat")).unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut stderr = child.stderr.take().unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    for word in ["one", "two"] {
        writeln!(stdin, "{word}").unwrap();
        stdin.flush().unwrap();
        let mut answer = None;
        for line in lines.by_ref() {
            if let Some((_, said)) = line.unwrap().split_once(MARK) {
                answer = Some(said.to_owned());
                break;
            }
        }
        let Some(answer) = answer else {
            let mut why = String::new();
            Read::read_to_string(&mut stderr, &mut why).unwrap();
            panic!("no answer to {word}: {why}");
        };
        assert_eq!(answer, format!("echo {word}"));
    }
    drop(stdin);
    let status = child.wait().unwrap();
    assert!(status.success(), "{status:?}");
}

fn sandbox_available() -> bool {
    match availability() {
        Ok(_) => true,
        Err(reason) => {
            eprintln!("skipping: {reason}");
            false
        }
    }
}

const EACCES: &str = "err 13";
const EPERM: &str = "err 1";

#[test]
fn reads_only_granted_paths() {
    if !sandbox_available() {
        return;
    }
    let f = Fixture::new();
    let p = |p: &Path| format!("read:{}", p.join("file").display());
    assert_eq!(f.probe(&p(f.granted.path())), "ok 7 bytes");
    assert_eq!(f.probe(&p(f.secret.path())), EACCES);
}

#[test]
fn writes_only_writable_paths() {
    if !sandbox_available() {
        return;
    }
    let f = Fixture::new();
    assert_eq!(
        f.probe(&format!(
            "write:{}",
            f.writable.path().join("new").display()
        )),
        "ok written"
    );
    assert_eq!(
        f.probe(&format!("write:{}", f.granted.path().join("new").display())),
        EACCES
    );
    assert_eq!(
        f.probe(&format!(
            "truncate:{}",
            f.granted.path().join("file").display()
        )),
        EACCES
    );
    assert_eq!(fs::read(f.granted.path().join("file")).unwrap(), b"granted");
}

#[test]
fn no_network_of_any_family() {
    if !sandbox_available() {
        return;
    }
    let f = Fixture::new();
    let sock = f.writable.path().join("agent.sock");
    let listener = match UnixListener::bind(&sock) {
        Ok(l) => Some(l),
        Err(e) if e.raw_os_error() == Some(libc::EPERM) => None,
        Err(e) => panic!("binding {}: {e}", sock.display()),
    };
    assert_eq!(f.probe("tcp:127.0.0.1:9"), EPERM);
    assert_eq!(f.probe("tcp:[::1]:9"), EPERM);
    if listener.is_some() {
        assert_eq!(f.probe(&format!("unix:{}", sock.display())), EPERM);
    }
}

#[test]
fn environment_is_exactly_the_spec() {
    if !sandbox_available() {
        return;
    }
    unsafe { env::set_var("SADDLE_TEST_SECRET", "hunter2") };
    let f = Fixture::new();
    let mut names: Vec<String> = f
        .probe("env")
        .trim_start_matches("ok ")
        .split(',')
        .map(str::to_owned)
        .collect();
    names.sort();
    names.retain(|n| !n.starts_with("RUST_"));
    assert_eq!(names, ["PATH", PROBE]);
}

#[test]
fn timeout_kills_the_command() {
    if !sandbox_available() {
        return;
    }
    let f = Fixture::new();
    let mut spec = f.spec("unused");
    spec.argv = vec!["sh".into(), "-c".into(), "sleep 30".into()];
    let helper = Path::new(env!("CARGO_BIN_EXE_saddle-sandbox"));
    let start = Instant::now();
    let out = run(
        helper,
        &[],
        &spec,
        Duration::from_millis(300),
        1024,
        &NEVER,
        &mut || {},
    )
    .unwrap();
    assert!(out.timed_out);
    assert_eq!(out.signal, Some(libc::SIGKILL));
    assert!(start.elapsed() < Duration::from_secs(5));
}

#[test]
fn missing_program_exits_127() {
    if !sandbox_available() {
        return;
    }
    let f = Fixture::new();
    let mut spec = f.spec("unused");
    spec.argv = vec!["definitely-not-a-program".into()];
    let helper = Path::new(env!("CARGO_BIN_EXE_saddle-sandbox"));
    let out = run(
        helper,
        &[],
        &spec,
        Duration::from_secs(5),
        1024,
        &NEVER,
        &mut || {},
    )
    .unwrap();
    assert_eq!(
        out.code,
        Some(127),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn cancel_kills_the_command_and_its_children() {
    static CANCEL: AtomicBool = AtomicBool::new(false);

    if !sandbox_available() {
        return;
    }
    let f = Fixture::new();
    let mut spec = f.spec("unused");
    spec.argv = vec!["sh".into(), "-c".into(), "sleep 30 & sleep 30".into()];
    let helper = Path::new(env!("CARGO_BIN_EXE_saddle-sandbox"));
    let setter = thread::spawn(|| {
        thread::sleep(Duration::from_millis(200));
        CANCEL.store(true, Ordering::SeqCst);
    });
    let start = Instant::now();
    let out = run(
        helper,
        &[],
        &spec,
        Duration::from_secs(30),
        1024,
        &CANCEL,
        &mut || {},
    )
    .unwrap();
    setter.join().unwrap();
    assert!(out.cancelled && !out.timed_out);
    assert_eq!(out.signal, Some(libc::SIGKILL));
    assert!(
        start.elapsed() < Duration::from_secs(3),
        "{:?}",
        start.elapsed()
    );
}

#[cfg(target_os = "linux")]
fn abstract_addr(root: &Path) -> SocketAddr {
    SocketAddr::from_abstract_name(root.as_os_str().as_bytes()).unwrap()
}

#[cfg(target_os = "linux")]
#[test]
fn named_unix_listener_is_reachable_from_host_only_at_its_allowed_path() {
    if launch_availability().is_err() {
        return;
    }
    let f = Fixture::new();
    let dir = f.granted.path().canonicalize().unwrap();
    let listen = dir.join("listen");
    let write = dir.join("write");
    fs::create_dir(&listen).unwrap();
    fs::create_dir(&write).unwrap();
    let _host = match UnixListener::bind(dir.join("host.sock")) {
        Ok(host) => host,
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
            eprintln!(
                "unix-listen runtime test skipped: outer sandbox blocks host socket creation"
            );
            return;
        }
        Err(e) => panic!("could not create host fixture socket: {e}"),
    };
    let mut spec = f.spec(&format!("unix-listen:{}", dir.display()));
    spec.read.clear();
    spec.write = vec![write];
    spec.named_launch = Some(NamedLaunch {
        protected: Vec::new(),
        agent_write: Vec::new(),
        executable_sha256: None,
        helpers: Vec::new(),
        unix_listen: vec![listen.clone()],
        preserve_primary_gid: true,
        unix_listen_host_gid: None,
    });
    let helper = Path::new(env!("CARGO_BIN_EXE_saddle-sandbox"));
    spec.env
        .push((LISTENER_GID.into(), unsafe { libc::getgid() }.to_string()));
    let socket = listen.join("reply.sock");
    let mut replied = false;
    let output = run(
        helper,
        &[],
        &spec,
        Duration::from_secs(5),
        8192,
        &NEVER,
        &mut || {
            if !replied && let Ok(mut client) = UnixStream::connect(&socket) {
                assert_eq!(
                    UnixStream::connect_addr(&abstract_addr(&dir))
                        .unwrap_err()
                        .kind(),
                    io::ErrorKind::ConnectionRefused,
                );
                client
                    .set_read_timeout(Some(Duration::from_secs(1)))
                    .unwrap();
                client.write_all(b"?").unwrap();
                let mut byte = [0; 1];
                client.read_exact(&mut byte).unwrap();
                assert_eq!(byte, [b'!']);
                replied = true;
            }
        },
    )
    .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    if stderr.contains("unix-listen needs a private network namespace:") {
        assert_eq!(output.code, Some(EXIT_SETUP_FAILED), "{output:?}");
        assert!(!socket.exists());
        eprintln!("unix-listen runtime test skipped: {stderr}");
        return;
    }
    assert!(replied && output.code == Some(0), "{output:?}");

    let guard = spec.named_launch.as_mut().unwrap();
    guard.unix_listen.clear();
    guard.preserve_primary_gid = false;
    spec.env[0].1 = format!("unix:{}", dir.join("host.sock").display());
    let output = run(
        helper,
        &[],
        &spec,
        Duration::from_secs(5),
        8192,
        &NEVER,
        &mut || {},
    )
    .unwrap();
    assert!(
        String::from_utf8_lossy(&output.stdout).contains("probe-result:err 1"),
        "{output:?}"
    );
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires an admin-provisioned host listener directory and a separate host peer"]
fn host_identity_listener_inherits_group_and_sees_the_real_peer() {
    let listen = PathBuf::from(env::var("SADDLE_HOST_LISTENER_TEST_DIR").unwrap());
    let gid = env::var("SADDLE_HOST_LISTENER_TEST_GID")
        .unwrap()
        .parse::<u32>()
        .unwrap();
    let peer = env::var("SADDLE_HOST_LISTENER_TEST_PEER_UID")
        .unwrap()
        .parse::<u32>()
        .unwrap();
    let f = Fixture::new();
    let mut spec = f.spec(&format!("host-listener:{}", listen.display()));
    spec.read.clear();
    spec.write.clear();
    spec.env.push((
        LISTENER_GID.into(),
        format!("{} {} {gid} {peer}", unsafe { libc::getuid() }, unsafe {
            libc::getgid()
        }),
    ));
    spec.named_launch = Some(NamedLaunch {
        protected: Vec::new(),
        agent_write: Vec::new(),
        executable_sha256: None,
        helpers: Vec::new(),
        unix_listen: vec![listen.clone()],
        preserve_primary_gid: false,
        unix_listen_host_gid: Some(gid),
    });
    let socket = listen.join("host-listener-test.sock");
    assert!(!socket.exists());
    let result = run(
        Path::new(env!("CARGO_BIN_EXE_saddle-sandbox")),
        &[],
        &spec,
        Duration::from_secs(45),
        8192,
        &NEVER,
        &mut || {},
    );
    if socket.exists() {
        fs::remove_file(socket).unwrap();
    }
    let output = result.unwrap();
    assert_eq!(output.code, Some(0), "{output:?}");
}
