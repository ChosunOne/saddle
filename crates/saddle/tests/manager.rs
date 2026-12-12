#![cfg(unix)]

use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::net::UnixListener;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::ptr;
use std::thread;
use std::time::{Duration, Instant};
use tempfile::TempDir;

struct ManagerTest(TempDir);

impl ManagerTest {
    fn control(&self) -> PathBuf {
        self.0.path().join("s/saddle/manager/control.sock")
    }

    fn command(&self, workspace: &Path, args: &[&str]) -> Command {
        let base = self.0.path();
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_saddle"));
        cmd.arg("-C")
            .arg(workspace)
            .arg("manage")
            .args(args)
            .env("HOME", base.join("h"))
            .env("XDG_STATE_HOME", base.join("s"))
            .env("XDG_CONFIG_HOME", base.join("c"))
            .env("XDG_CACHE_HOME", base.join("cache"))
            .env("SADDLE_MANAGER_TEST_KEY", "dummy");
        cmd
    }

    fn run(&self, workspace: &Path, args: &[&str]) -> String {
        let result = self.command(workspace, args).output().unwrap();
        assert!(
            result.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&result.stderr)
        );
        String::from_utf8(result.stdout).unwrap()
    }

    fn wait_idle(&self, workspace: &Path, id: &str) {
        until(|| {
            let view = self.run(workspace, &["show", id]);
            let phase = view.split_whitespace().nth(1);
            assert!(
                !matches!(phase, Some("Failed" | "Stopped" | "Interrupted")),
                "{view}"
            );
            phase == Some("Idle")
        });
    }

    fn shutdown(&self) {
        self.run(self.0.path(), &["shutdown"]);
        until(|| !self.control().exists());
    }
}

impl Drop for ManagerTest {
    fn drop(&mut self) {
        if self.control().exists() {
            let _ = self.command(self.0.path(), &["shutdown"]).output();
            let deadline = Instant::now() + Duration::from_secs(5);
            while self.control().exists() && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(20));
            }
        }
    }
}

#[track_caller]
fn until(mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(15);
    while !done() {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for the manager"
        );
        thread::sleep(Duration::from_millis(30));
    }
}

struct Attached(Child);

impl Drop for Attached {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn open_pty() -> io::Result<(File, File)> {
    let (mut master, mut slave) = (-1, -1);
    let mut size = libc::winsize {
        ws_row: 24,
        ws_col: 96,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    if unsafe {
        libc::openpty(
            &mut master,
            &mut slave,
            ptr::null_mut(),
            ptr::null_mut(),
            &raw mut size,
        )
    } != 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { (File::from_raw_fd(master), File::from_raw_fd(slave)) })
}

#[derive(Default)]
struct FrameLog {
    bytes: Vec<u8>,
    cursor_replies: usize,
}

impl FrameLog {
    fn pump(&mut self, master: &mut File, wait_ms: i32) -> bool {
        let mut poll = libc::pollfd {
            fd: master.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let count = unsafe { libc::poll(&mut poll, 1, wait_ms) };
        if count <= 0 || poll.revents & libc::POLLIN == 0 {
            return false;
        }
        let mut chunk = [0; 8192];
        let read = master.read(&mut chunk).unwrap();
        if read == 0 {
            return false;
        }
        self.bytes.extend_from_slice(&chunk[..read]);
        let queries = self
            .bytes
            .windows(4)
            .filter(|window| *window == b"\x1b[6n")
            .count();
        while self.cursor_replies < queries {
            master.write_all(b"\x1b[1;1R").unwrap();
            self.cursor_replies += 1;
        }
        true
    }

    fn drain(&mut self, master: &mut File) {
        while self.pump(master, 20) {}
    }

    fn wait(&mut self, child: &mut Attached, master: &mut File, text: &str) {
        let deadline = Instant::now() + Duration::from_secs(15);
        let start = self.bytes.len();
        loop {
            assert!(
                Instant::now() < deadline,
                "waiting for {text:?}: {}",
                String::from_utf8_lossy(&self.bytes)
            );
            self.pump(master, 30);
            assert!(
                child.0.try_wait().unwrap().is_none(),
                "dashboard exited early: {}",
                String::from_utf8_lossy(&self.bytes)
            );
            let needle = text.as_bytes();
            if self.bytes[start..]
                .windows(needle.len())
                .any(|window| window == needle)
            {
                return;
            }
        }
    }
}

fn switch_and_detach(mut command: Command, mut master: File, slave: File) {
    command
        .stdin(slave.try_clone().unwrap())
        .stdout(slave.try_clone().unwrap())
        .stderr(slave);
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = Attached(command.spawn().unwrap());
    let mut frames = FrameLog::default();
    frames.wait(&mut child, &mut master, "Saddle sessions");
    for (input, expected) in [
        (&b"\r"[..], "ctrl+]"),
        (&b"preserved-native-draft"[..], "preserved-native-draft"),
        (&b"\x1d"[..], "Saddle sessions"),
        (&b"\r"[..], "preserved-native-draft"),
        (&b"\x1d"[..], "Saddle sessions"),
    ] {
        frames.drain(&mut master);
        master.write_all(input).unwrap();
        frames.wait(&mut child, &mut master, expected);
    }
    let mut next_quit = Instant::now();
    until(|| {
        frames.pump(&mut master, 0);
        if Instant::now() >= next_quit {
            master.write_all(b"q").unwrap();
            next_quit = Instant::now() + Duration::from_millis(500);
        }
        child.0.try_wait().unwrap().is_some_and(|status| {
            assert!(status.success(), "dashboard failed to detach: {status}");
            true
        })
    });
}

#[test]
fn manager_lists_multiple_workspaces_and_resumes_after_restart() {
    let test = ManagerTest(tempfile::Builder::new().prefix("sm").tempdir().unwrap());
    let base = test.0.path();
    let control = test.control();
    let manager_dir = control.parent().unwrap();
    fs::create_dir_all(manager_dir).unwrap();
    match UnixListener::bind(&control) {
        Ok(socket) => {
            drop(socket);
            fs::remove_file(&control).unwrap();
            fs::remove_dir(manager_dir).unwrap();
        }
        Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
            eprintln!("skipping manager lifecycle: execution sandbox denies Unix sockets");
            return;
        }
        Err(error) => panic!("Unix socket probe failed: {error}"),
    }
    let (one, two) = (base.join("one"), base.join("two"));
    fs::create_dir_all(one.join(".git")).unwrap();
    fs::create_dir_all(two.join(".git")).unwrap();
    fs::create_dir(base.join("h")).unwrap();
    let config = base.join("c/saddle");
    fs::create_dir_all(&config).unwrap();
    fs::write(
        config.join("config.toml"),
        r#"
provider = "test"
[providers.test]
api = "openai"
base-url = "http://127.0.0.1:1/v1"
model = "test-model"
api-key-env = "SADDLE_MANAGER_TEST_KEY"
"#,
    )
    .unwrap();

    assert!(test.run(&one, &["list"]).is_empty());
    let id_one = test.run(&one, &["start", "first"]);
    let id_two = test.run(&two, &["start", "second", "--project", "other"]);
    let (id_one, id_two) = (id_one.trim(), id_two.trim());
    assert_ne!(id_one, id_two);
    test.wait_idle(&one, id_one);
    test.wait_idle(&two, id_two);
    let list = test.run(&one, &["list"]);
    assert!(
        list.contains(&format!(
            "{id_one}  Idle  -  first  {}",
            one.canonicalize().unwrap().display()
        )),
        "{list}"
    );
    assert!(
        list.contains(&format!(
            "{id_two}  Idle  other  second  {}",
            two.canonicalize().unwrap().display()
        )),
        "{list}"
    );

    match open_pty() {
        Ok((master, slave)) => switch_and_detach(test.command(&one, &[]), master, slave),
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::PermissionDenied | io::ErrorKind::NotFound
            ) =>
        {
            eprintln!("skipping dashboard detach check: PTY unavailable: {error}");
        }
        Err(error) => panic!("PTY setup failed: {error}"),
    }
    assert_eq!(
        test.run(&two, &["list"]),
        list,
        "detach must leave both workers running"
    );

    test.run(&two, &["rename", id_one, "release check"]);
    test.run(&two, &["group", id_one, "ship work"]);
    test.run(&two, &["group", id_two, "--clear"]);
    let updated = test.run(&two, &["list"]);
    assert!(
        updated.contains(&format!("{id_one}  Idle  ship work  release check")),
        "{updated}"
    );
    assert!(
        updated.contains(&format!("{id_two}  Idle  -  second")),
        "{updated}"
    );

    test.shutdown();
    let stopped = test.run(&two, &["list"]);
    assert!(
        stopped.contains(&format!("{id_one}  Stopped  ship work  release check")),
        "{stopped}"
    );
    assert!(stopped.contains(&format!("{id_two}  Stopped")), "{stopped}");
    assert_eq!(test.run(&two, &["resume", id_one]).trim(), id_one);
    test.wait_idle(&two, id_one);
    assert!(
        test.run(&two, &["list"])
            .contains(&format!("{id_two}  Stopped"))
    );
    test.shutdown();
}
