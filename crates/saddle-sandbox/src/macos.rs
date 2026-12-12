use std::convert::Infallible;
use std::env;
use std::ffi::{CStr, CString};
use std::fs;
use std::io;
use std::net::{Ipv4Addr, TcpListener};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::ptr;
use std::sync::OnceLock;

use saddle_cap::sandbox::SandboxSpec;

use crate::macos_launch;
use crate::relay;
use crate::{FIRST_LISTEN_FD, Sandbox, SandboxError, TRANSFER_LISTEN_FD, dup_to_targets};

#[link(name = "sandbox")]
unsafe extern "C" {
    fn sandbox_init(
        profile: *const libc::c_char,
        flags: u64,
        errorbuf: *mut *mut libc::c_char,
    ) -> libc::c_int;
    fn sandbox_free_error(errorbuf: *mut libc::c_char);
}

const PROBE_PROFILE: &str = r#"(version 1)
(deny default)
(import "system.sb")
(deny network-outbound)
(deny network-inbound)
(deny network-bind)
(allow network-outbound (remote tcp "localhost:3128"))
(allow signal (target self) (target children))
(allow file-read* (subpath "/usr"))
"#;

pub(crate) fn availability() -> Result<Sandbox, String> {
    static AVAILABLE: OnceLock<Result<Sandbox, String>> = OnceLock::new();
    AVAILABLE.get_or_init(probe).clone()
}

fn probe() -> Result<Sandbox, String> {
    let profile = CString::new(PROBE_PROFILE).map_err(|error| error.to_string())?;
    let mut channel = [0 as libc::c_int; 2];
    if unsafe { libc::pipe(channel.as_mut_ptr()) } != 0 {
        return Err(format!(
            "seatbelt probe pipe: {}",
            io::Error::last_os_error()
        ));
    }
    let (read_end, write_end) = (channel[0], channel[1]);
    match unsafe { libc::fork() } {
        -1 => {
            let error = io::Error::last_os_error();
            unsafe {
                libc::close(read_end);
                libc::close(write_end);
            }
            Err(format!("seatbelt probe fork: {error}"))
        }
        0 => {
            unsafe { libc::close(read_end) };
            let status = apply_raw(&profile).map(|()| 0).unwrap_or_else(|message| {
                let bytes = message.as_bytes();
                let mut written = 0;
                while written < bytes.len() {
                    let result = unsafe {
                        libc::write(
                            write_end,
                            bytes[written..].as_ptr().cast(),
                            bytes.len() - written,
                        )
                    };
                    if result <= 0 {
                        break;
                    }
                    written += result as usize;
                }
                1
            });
            unsafe {
                libc::close(write_end);
                libc::_exit(status)
            }
        }
        child => {
            unsafe { libc::close(write_end) };
            let mut message = Vec::new();
            let mut buffer = [0u8; 512];
            loop {
                let count =
                    unsafe { libc::read(read_end, buffer.as_mut_ptr().cast(), buffer.len()) };
                if count <= 0 {
                    break;
                }
                message.extend_from_slice(&buffer[..count as usize]);
            }
            unsafe { libc::close(read_end) };
            let mut status = 0;
            if unsafe { libc::waitpid(child, &mut status, 0) } < 0 {
                return Err(format!(
                    "seatbelt probe wait: {}",
                    io::Error::last_os_error()
                ));
            }
            if status == 0 {
                Ok(Sandbox::Seatbelt)
            } else {
                let message = String::from_utf8_lossy(&message);
                let message = message.trim();
                Err(if message.is_empty() {
                    "the seatbelt profile could not be applied".into()
                } else {
                    format!("seatbelt is unavailable: {message}")
                })
            }
        }
    }
}

fn apply_raw(profile: &CStr) -> Result<(), String> {
    let mut error = ptr::null_mut();
    let result = unsafe { sandbox_init(profile.as_ptr(), 0, &mut error) };
    if result == 0 {
        return Ok(());
    }
    let message = if error.is_null() {
        "sandbox_init failed".to_owned()
    } else {
        let message = unsafe { CStr::from_ptr(error) }
            .to_string_lossy()
            .into_owned();
        unsafe { sandbox_free_error(error) };
        message
    };
    Err(message)
}

pub(crate) fn network_availability() -> Result<String, String> {
    availability()?;
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .map_err(|error| format!("loopback is unavailable: {error}"))?;
    drop(listener);
    Ok(
        "a policy-checked loopback proxy; direct network and host loopback are blocked \
         (macOS has no network namespace)"
            .into(),
    )
}

pub(crate) struct Network {
    pub(crate) proxy_port: u16,
}

pub(crate) fn enter(spec: &SandboxSpec) -> Result<Infallible, SandboxError> {
    if let Some(guard) = &spec.named_launch {
        return macos_launch::enter(spec, guard);
    }
    let network = match start_network(spec) {
        Ok(network) => network,
        Err(why) => {
            eprintln!("saddle-sandbox: no network for this command: {why}");
            None
        }
    };
    let mut env = spec.env.clone();
    if let Some(network) = &network {
        set_proxy_environment(&mut env, network.proxy_port);
    }
    let listeners = listener_environment(spec)?;
    env::set_current_dir(&spec.cwd)?;
    let program = crate::resolve_program(&spec.argv[0], &env)?;
    let mut profile = Profile::new();
    profile.read_paths(&spec.read, true)?;
    profile.write_paths(&spec.write, true)?;
    if let Some(network) = &network {
        profile.network_proxy(network.proxy_port);
    }
    profile.apply()?;
    let error = Command::new(&program)
        .arg0(&spec.argv[0])
        .args(&spec.argv[1..])
        .env_clear()
        .envs(env)
        .envs(listeners)
        .exec();
    Err(SandboxError::Exec {
        program,
        source: error,
    })
}

pub(crate) fn listener_environment(
    spec: &SandboxSpec,
) -> Result<Vec<(String, String)>, SandboxError> {
    if spec.listen.is_empty() {
        return Ok(Vec::new());
    }
    let mut scratch = Vec::with_capacity(spec.listen.len());
    for (index, name) in spec.listen.iter().enumerate() {
        let index =
            i32::try_from(index).map_err(|_| SandboxError::Spec("too many listeners".into()))?;
        let from = TRANSFER_LISTEN_FD + index;
        let to = FIRST_LISTEN_FD + index;
        dup_to_targets(&[from], to, &mut scratch).map_err(|error| {
            SandboxError::Spec(format!("listener {name} did not arrive: {error}"))
        })?;
        unsafe { libc::close(from) };
    }
    Ok(vec![
        ("LISTEN_FDS".into(), spec.listen.len().to_string()),
        ("LISTEN_PID".into(), unsafe { libc::getpid() }.to_string()),
        ("LISTEN_FDNAMES".into(), spec.listen.join(":")),
    ])
}

pub(crate) fn start_network(spec: &SandboxSpec) -> Result<Option<Network>, String> {
    let Some(bridge) = spec.net.as_ref() else {
        return Ok(None);
    };
    relay::spawn_loopback(bridge).map(|proxy_port| Some(Network { proxy_port }))
}

pub(crate) fn set_proxy_environment(env: &mut Vec<(String, String)>, port: u16) {
    let proxy = format!("http://127.0.0.1:{port}");
    for name in [
        "http_proxy",
        "https_proxy",
        "all_proxy",
        "HTTP_PROXY",
        "HTTPS_PROXY",
        "ALL_PROXY",
    ] {
        set_environment(env, name, &proxy);
    }
    for name in ["no_proxy", "NO_PROXY"] {
        set_environment(env, name, "");
    }
}

fn set_environment(env: &mut Vec<(String, String)>, name: &str, value: &str) {
    match env.iter_mut().find(|(key, _)| key == name) {
        Some((_, current)) => *current = value.to_owned(),
        None => env.push((name.to_owned(), value.to_owned())),
    }
}

pub(crate) struct Profile {
    text: String,
}

impl Profile {
    pub(crate) fn new() -> Self {
        let mut profile = Self {
            text: String::new(),
        };
        profile.text.push_str(
            r#"(version 1)
(deny default)
(import "system.sb")
(deny file-read* (subpath "/"))
(deny file-write* (subpath "/"))
(deny file-map-executable (subpath "/"))
(deny process-exec (subpath "/"))
(deny network-outbound)
(deny network-inbound)
(deny network-bind)
(deny mach-lookup)
(deny mach-register)
(deny file-write-create (prefix "/cores/"))
(deny file-write* (literal "/dev/dtracehelper"))
(allow file-read* file-test-existence (literal "/"))
(allow file-read-metadata file-test-existence)
(allow file-read-xattr file-write-xattr)
(allow file-write-mode file-write-owner file-write-times file-write-flags file-write-setugid)
(allow file-ioctl)
(allow process-fork)
(allow process-info* (target self) (target children))
(allow signal (target self) (target children))
(allow pseudo-tty)
"#,
        );
        profile
    }

    pub(crate) fn read_paths(
        &mut self,
        paths: &[PathBuf],
        executable: bool,
    ) -> Result<(), SandboxError> {
        for path in canonical_existing(paths) {
            let filter = filter(&path)?;
            self.text.push_str("(allow file-read* file-test-existence");
            if executable {
                self.text.push_str(" file-map-executable process-exec");
            }
            self.text.push(' ');
            self.text.push_str(&filter);
            self.text.push_str(")\n");
        }
        Ok(())
    }

    pub(crate) fn write_paths(
        &mut self,
        paths: &[PathBuf],
        executable: bool,
    ) -> Result<(), SandboxError> {
        for path in canonical_existing(paths) {
            let filter = filter(&path)?;
            self.text
                .push_str("(allow file-read* file-write* file-test-existence");
            if executable {
                self.text.push_str(" file-map-executable process-exec");
            }
            self.text.push(' ');
            self.text.push_str(&filter);
            self.text.push_str(")\n");
        }
        Ok(())
    }

    pub(crate) fn library_paths(&mut self, paths: &[PathBuf]) -> Result<(), SandboxError> {
        for path in canonical_existing(paths) {
            let filter = filter(&path)?;
            self.text
                .push_str("(allow file-read* file-test-existence file-map-executable ");
            self.text.push_str(&filter);
            self.text.push_str(")\n");
        }
        Ok(())
    }

    pub(crate) fn execute_files(&mut self, paths: &[PathBuf]) -> Result<(), SandboxError> {
        for path in canonical_existing(paths) {
            let filter = filter(&path)?;
            self.text
                .push_str("(allow file-read* file-map-executable process-exec ");
            self.text.push_str(&filter);
            self.text.push_str(")\n");
        }
        Ok(())
    }

    pub(crate) fn network_proxy(&mut self, port: u16) {
        self.text.push_str(&format!(
            "(allow network-outbound (remote tcp \"localhost:{port}\"))\n"
        ));
    }

    pub(crate) fn unix_listeners(&mut self, paths: &[PathBuf]) -> Result<(), SandboxError> {
        for path in paths {
            let path = fs::canonicalize(path).map_err(|error| {
                SandboxError::Spec(format!("unix-listen path {}: {error}", path.display()))
            })?;
            if !path.is_dir() {
                return Err(SandboxError::Spec(format!(
                    "unix-listen path must be a directory: {}",
                    path.display()
                )));
            }
            let filter = filter(&path)?;
            self.text.push_str("(allow file-write-create (require-all ");
            self.text.push_str(&filter);
            self.text.push_str(" (vnode-type SOCKET)))\n");
            self.text.push_str("(allow network-bind network-inbound ");
            self.text.push_str(&filter);
            self.text.push_str(")\n");
        }
        Ok(())
    }

    pub(crate) fn apply(self) -> Result<(), SandboxError> {
        let profile = CString::new(self.text).map_err(|error| {
            SandboxError::Seatbelt(format!("profile contains a NUL byte: {error}"))
        })?;
        apply_raw(&profile).map_err(SandboxError::Seatbelt)
    }
}

fn canonical_existing(paths: &[PathBuf]) -> Vec<PathBuf> {
    let mut canonical = paths
        .iter()
        .filter(|path| path.exists())
        .filter_map(|path| fs::canonicalize(path).ok())
        .collect::<Vec<_>>();
    canonical.sort();
    canonical.dedup();
    canonical
}

fn filter(path: &Path) -> Result<String, SandboxError> {
    let text = path
        .to_str()
        .ok_or_else(|| SandboxError::Spec(format!("path is not UTF-8: {}", path.display())))?;
    if text.chars().any(char::is_control) {
        return Err(SandboxError::Spec(format!(
            "path contains a control character: {path:?}"
        )));
    }
    let mut quoted = String::from("\"");
    for character in text.chars() {
        match character {
            '\\' => quoted.push_str("\\\\"),
            '"' => quoted.push_str("\\\""),
            _ => quoted.push(character),
        }
    }
    quoted.push('"');
    let kind = if path.is_dir() { "subpath" } else { "literal" };
    Ok(format!("({kind} {quoted})"))
}

#[cfg(test)]
mod tests {
    use super::filter;
    use std::path::Path;

    #[test]
    fn a_path_is_a_quoted_sbpl_literal_or_subpath() {
        assert_eq!(
            filter(Path::new("/private/tmp")).unwrap(),
            "(subpath \"/private/tmp\")"
        );
        assert_eq!(
            filter(Path::new("/tmp/a b")).unwrap(),
            "(literal \"/tmp/a b\")"
        );
        assert_eq!(
            filter(Path::new("/tmp/a\"b")).unwrap(),
            "(literal \"/tmp/a\\\"b\")"
        );
    }

    #[test]
    fn control_characters_are_refused() {
        assert!(filter(Path::new("/tmp/a\nb")).is_err());
    }
}
