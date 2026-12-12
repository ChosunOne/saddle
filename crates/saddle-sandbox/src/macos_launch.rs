use std::convert::Infallible;
use std::env;
use std::ffi::{CStr, CString};
use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::os::unix::process::CommandExt;
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::slice::from_ref;

use saddle_cap::sandbox::NamedLaunch;
use sha2::{Digest, Sha256};

use crate::macos::{self, Profile};
use crate::{SandboxError, SandboxSpec};

const RUNTIME_READ: &[&str] = &[
    "/usr/lib",
    "/usr/share",
    "/System",
    "/Library/Apple",
    "/Library/Developer",
    "/Applications/Xcode.app",
    "/private/etc",
    "/private/var/db/dyld",
    "/private/var/db/timezone",
    "/private/var/select",
    "/opt/homebrew",
    "/usr/local",
    "/nix/store",
    "/nix/var",
    "/run/current-system",
    "/dev/null",
    "/dev/zero",
    "/dev/random",
    "/dev/urandom",
];
const RUNTIME_WRITE: &[&str] = &["/dev/null"];

pub(crate) fn enter(spec: &SandboxSpec, guard: &NamedLaunch) -> Result<Infallible, SandboxError> {
    let executable_path = Path::new(&spec.argv[0]);
    let _ = verified_executable(executable_path, guard.executable_sha256.as_ref(), guard)?;
    if guard.host_execution {
        return host_enter(spec, guard);
    }
    let helpers = guard
        .helpers
        .iter()
        .map(|(path, expected)| {
            verified_executable(path, expected.as_ref(), guard)?;
            fs::canonicalize(path).map_err(SandboxError::from)
        })
        .collect::<Result<Vec<_>, _>>()?;
    let executable = fs::canonicalize(executable_path)?;
    let network = if guard.unix_listen.is_empty() {
        spec.net
            .as_ref()
            .and_then(|_| match macos::start_network(spec) {
                Ok(network) => network,
                Err(why) => {
                    eprintln!("saddle-sandbox: no network for this launch: {why}");
                    None
                }
            })
    } else {
        if spec.net.is_some() {
            return Err(SandboxError::Spec(
                "unix-listen cannot use an outbound proxy".into(),
            ));
        }
        None
    };
    let mut env = spec.env.clone();
    if let Some(network) = &network {
        macos::set_proxy_environment(&mut env, network.proxy_port);
    }
    let runtime_read = runtime_paths(RUNTIME_READ);
    let runtime_write = runtime_paths(RUNTIME_WRITE);
    for path in runtime_read.iter().chain(&runtime_write) {
        reject_overlap(path, &guard.protected)?;
        reject_overlap(path, &guard.agent_write)?;
        if let Ok(canonical) = fs::canonicalize(path) {
            reject_overlap(&canonical, &guard.protected)?;
            reject_overlap(&canonical, &guard.agent_write)?;
        }
    }
    for path in spec.read.iter().chain(&spec.write) {
        reject_overlap(path, &guard.protected)?;
        if let Ok(canonical) = fs::canonicalize(path) {
            reject_overlap(&canonical, &guard.protected)?;
        }
    }
    let mut profile = Profile::new();
    profile.library_paths(&runtime_read)?;
    profile.write_paths(&runtime_write, false)?;
    profile.execute_files(from_ref(&executable))?;
    profile.execute_files(&helpers)?;
    profile.read_paths(&spec.read, false)?;
    profile.write_paths(&spec.write, false)?;
    if !spec
        .read
        .iter()
        .chain(&spec.write)
        .any(|path| spec.cwd.starts_with(path))
    {
        profile.read_paths(from_ref(&spec.cwd), false)?;
    }
    let mut unix_listen = Vec::with_capacity(guard.unix_listen.len());
    for path in &guard.unix_listen {
        reject_overlap(path, &guard.protected)?;
        let path = pinned_directory(path)?;
        reject_overlap(&path, &guard.protected)?;
        unix_listen.push(path);
    }
    profile.unix_listeners(&unix_listen)?;
    if let Some(network) = &network {
        profile.network_proxy(network.proxy_port);
    }
    env::set_current_dir(&spec.cwd)?;
    profile.apply()?;
    let error = Command::new(&executable)
        .arg0(&spec.argv[0])
        .args(&spec.argv[1..])
        .env_clear()
        .envs(env)
        .exec();
    Err(SandboxError::Exec {
        program: executable,
        source: error,
    })
}

fn host_enter(spec: &SandboxSpec, guard: &NamedLaunch) -> Result<Infallible, SandboxError> {
    if spec.net.is_some()
        || !spec.read.is_empty()
        || !spec.write.is_empty()
        || !guard.helpers.is_empty()
        || !guard.unix_listen.is_empty()
        || guard.preserve_primary_gid
    {
        return Err(SandboxError::Spec(
            "host execution cannot use sandbox claims or helpers".into(),
        ));
    }
    let executable = fs::canonicalize(&spec.argv[0])?;
    env::set_current_dir(&spec.cwd)?;
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) } != 0 {
        return Err(SandboxError::Io(io::Error::last_os_error()));
    }
    let last = limit.rlim_cur.min(1024 * 1024) as libc::c_int;
    let mut command = Command::new(&executable);
    command
        .arg0(&spec.argv[0])
        .args(&spec.argv[1..])
        .env_clear()
        .envs(spec.env.iter().cloned());
    unsafe {
        command.pre_exec(move || {
            for fd in 3..=last {
                libc::close(fd);
            }
            Ok(())
        });
    }
    let error = command.exec();
    Err(SandboxError::Exec {
        program: executable,
        source: error,
    })
}

fn runtime_paths(paths: &[&str]) -> Vec<PathBuf> {
    paths.iter().map(PathBuf::from).collect()
}

pub(crate) fn digest(path: &Path) -> Result<[u8; 32], SandboxError> {
    hash_native(path, &mut open_pinned(path, true)?)
}

fn verified_executable(
    path: &Path,
    expected: Option<&[u8; 32]>,
    guard: &NamedLaunch,
) -> Result<File, SandboxError> {
    reject_overlap(path, &guard.protected)?;
    reject_overlap(path, &guard.agent_write)?;
    let mut executable = open_pinned(path, true)?;
    let actual = hash_native(path, &mut executable)?;
    if let Some(expected) = expected
        && actual != *expected
    {
        return Err(SandboxError::Spec(format!(
            "launch binary SHA-256 does not match the session baseline: {} (restart Saddle after verifying the update)",
            path.display()
        )));
    }
    Ok(executable)
}

fn reject_overlap(path: &Path, forbidden: &[PathBuf]) -> Result<(), SandboxError> {
    let canonical = fs::canonicalize(path).ok();
    let overlaps = forbidden.iter().any(|claim| {
        let claim_canonical = fs::canonicalize(claim).ok();
        path.starts_with(claim)
            || claim.starts_with(path)
            || canonical
                .as_ref()
                .is_some_and(|path| path.starts_with(claim) || claim.starts_with(path))
            || claim_canonical
                .as_ref()
                .is_some_and(|claim| path.starts_with(claim) || claim.starts_with(path))
            || canonical.as_ref().is_some_and(|path| {
                claim_canonical
                    .as_ref()
                    .is_some_and(|claim| path.starts_with(claim) || claim.starts_with(path))
            })
    });
    if overlaps {
        return Err(SandboxError::Spec(format!(
            "launch path overlaps protected or agent-writable paths: {}",
            path.display()
        )));
    }
    Ok(())
}

fn open_pinned(path: &Path, executable: bool) -> Result<File, SandboxError> {
    let path = platform_path(path);
    let mut parts = path.components().peekable();
    if parts.next() != Some(Component::RootDir) || parts.peek().is_none() {
        return Err(SandboxError::Spec(format!(
            "invalid launch path: {}",
            path.display()
        )));
    }
    let mut directory = open_at(libc::AT_FDCWD, c"/", libc::O_SEARCH)?;
    while let Some(Component::Normal(part)) = parts.next() {
        let part = CString::new(part.as_bytes()).map_err(|_| {
            SandboxError::Spec(format!("launch path contains NUL: {}", path.display()))
        })?;
        let last = parts.peek().is_none();
        let flags = if !last {
            libc::O_SEARCH
        } else if executable {
            libc::O_RDONLY | libc::O_NONBLOCK
        } else {
            libc::O_RDONLY
        };
        let file = open_at(directory.as_raw_fd(), &part, flags)?;
        if last {
            let metadata = file.metadata()?;
            if executable && (!metadata.is_file() || metadata.mode() & 0o111 == 0) {
                return Err(SandboxError::Spec(format!(
                    "invalid launch path (expected a regular executable file): {}",
                    path.display()
                )));
            }
            return Ok(file);
        }
        directory = file;
    }
    Err(SandboxError::Spec(format!(
        "invalid launch path: {}",
        path.display()
    )))
}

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

fn pinned_directory(path: &Path) -> Result<PathBuf, SandboxError> {
    let path = platform_path(path);
    let mut parts = path.components().peekable();
    if parts.next() != Some(Component::RootDir) || parts.peek().is_none() {
        return Err(SandboxError::Spec(format!(
            "invalid unix-listen path: {}",
            path.display()
        )));
    }
    let mut directory = open_at(libc::AT_FDCWD, c"/", libc::O_SEARCH)?;
    for component in parts {
        let Component::Normal(part) = component else {
            return Err(SandboxError::Spec(format!(
                "invalid unix-listen path: {}",
                path.display()
            )));
        };
        let part = CString::new(part.as_bytes()).map_err(|_| {
            SandboxError::Spec(format!("unix-listen path contains NUL: {}", path.display()))
        })?;
        directory = open_at(directory.as_raw_fd(), &part, libc::O_SEARCH)?;
    }
    if !directory.metadata()?.is_dir() {
        return Err(SandboxError::Spec(format!(
            "unix-listen path must be a directory: {}",
            path.display()
        )));
    }
    fs::canonicalize(path).map_err(SandboxError::from)
}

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

fn hash_native(path: &Path, executable: &mut File) -> Result<[u8; 32], SandboxError> {
    let before = executable.metadata()?;
    executable.seek(SeekFrom::Start(0))?;
    let mut magic = [0u8; 4];
    executable.read_exact(&mut magic)?;
    if !is_mach_o(magic) {
        return Err(SandboxError::Spec(format!(
            "launch executable must be a native Mach-O binary, not a script: {}",
            path.display()
        )));
    }
    let mut digest = Sha256::new();
    digest.update(magic);
    let remaining = before.len().saturating_sub(magic.len() as u64);
    let mut buffer = vec![0u8; 64 * 1024];
    let mut copied = 0u64;
    while copied < remaining {
        let want = (remaining - copied).min(buffer.len() as u64) as usize;
        let read = executable.read(&mut buffer[..want])?;
        if read == 0 {
            break;
        }
        digest.update(&buffer[..read]);
        copied += read as u64;
    }
    let after = executable.metadata()?;
    if before.len() < magic.len() as u64
        || copied != remaining
        || (before.len(), before.ctime(), before.ctime_nsec())
            != (after.len(), after.ctime(), after.ctime_nsec())
    {
        return Err(SandboxError::Spec(format!(
            "launch binary changed while hashing: {}",
            path.display()
        )));
    }
    Ok(digest.finalize().into())
}

fn is_mach_o(magic: [u8; 4]) -> bool {
    const MAGICS: &[[u8; 4]] = &[
        [0xfe, 0xed, 0xfa, 0xce],
        [0xce, 0xfa, 0xed, 0xfe],
        [0xfe, 0xed, 0xfa, 0xcf],
        [0xcf, 0xfa, 0xed, 0xfe],
        [0xca, 0xfe, 0xba, 0xbe],
        [0xbe, 0xba, 0xfe, 0xca],
        [0xca, 0xfe, 0xba, 0xbf],
        [0xbf, 0xba, 0xfe, 0xca],
    ];
    MAGICS.contains(&magic)
}

#[cfg(test)]
mod tests {
    use super::is_mach_o;

    #[test]
    fn native_executables_are_recognized_in_either_byte_order() {
        assert!(is_mach_o([0xfe, 0xed, 0xfa, 0xce]));
        assert!(is_mach_o([0xce, 0xfa, 0xed, 0xfe]));
        assert!(is_mach_o([0xca, 0xfe, 0xba, 0xbe]));
        assert!(!is_mach_o(*b"\x7fELF"));
        assert!(!is_mach_o(*b"#!/b"));
    }
}
