use std::collections::BTreeMap;
use std::convert::Infallible;
use std::env::{self, consts};
use std::ffi::{CStr, CString};
use std::fs::{self, File};
use std::io::{self, ErrorKind, Read};
use std::mem;
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::{Component, Path, PathBuf};
use std::ptr;
use std::sync::mpsc;
use std::thread;

#[cfg(target_arch = "x86_64")]
use seccompiler::sock_filter as SockFilter;

use landlock::{
    ABI, Access, AccessFs, CompatLevel, Compatible, PathBeneath, Ruleset, RulesetAttr,
    RulesetCreatedAttr, RulesetStatus, Scope,
};
use seccompiler::{
    BpfProgram, SeccompAction, SeccompCmpArgLen, SeccompCmpOp, SeccompCondition, SeccompFilter,
    SeccompRule, TargetArch,
};

use saddle_cap::sandbox::NamedLaunch;
use sha2::{Digest, Sha256};

use crate::linux::start_network;
use crate::namespaces::isolate;

const HOST_LISTENER_BOOTSTRAP: &str = "/usr/libexec/saddle-host-listener";
const HOST_LISTENER_POLICY: &str = "/etc/saddle/unix-listen-host";
const HOST_LISTENER_POLICY_MAX: u64 = 64 * 1024;

use crate::{SandboxError, SandboxSpec, launch_availability};

const SOCK_TYPE_MASK: u64 = 0xf;

const LIB_DIRS: &[&str] = &[
    "/lib",
    "/lib32",
    "/lib64",
    "/usr/lib",
    "/usr/lib32",
    "/usr/lib64",
];
const RUNTIME_READ: &[&str] = &[
    "/etc/ca-certificates",
    "/etc/hosts",
    "/etc/ld.so.cache",
    "/etc/nsswitch.conf",
    "/etc/pki/ca-trust",
    "/etc/pki/tls/certs",
    "/etc/resolv.conf",
    "/etc/ssl/cert.pem",
    "/etc/ssl/certs",
    "/etc/ssl/openssl.cnf",
    "/usr/share/ca-certificates",
    "/usr/share/crypto-policies",
    "/dev/null",
    "/dev/urandom",
];

pub(crate) fn host_listener_bootstrap(
    spec: &SandboxSpec,
    guard: &NamedLaunch,
    gid: u32,
) -> Result<&'static Path, SandboxError> {
    authorize_host_listener(spec, guard, gid)?;
    let path = Path::new(HOST_LISTENER_BOOTSTRAP);
    let helper = open_pinned_mode(path, true, true).map_err(|error| {
        SandboxError::Unavailable(format!(
            "opening host listener setup helper {}: {error}",
            path.display()
        ))
    })?;
    require_admin_owned(&helper)?;
    if helper.metadata()?.mode() & 0o6000 != 0 {
        return Err(SandboxError::Spec(
            "host listener setup helper must not be setuid or setgid".into(),
        ));
    }
    Ok(path)
}

fn host_listener_policy_matches(policy: &str, uid: u32, gid: u32, dir: &Path) -> bool {
    policy.lines().any(|line| {
        let mut fields = line.split_ascii_whitespace();
        match (fields.next(), fields.next(), fields.next(), fields.next()) {
            (Some(user), Some(group), Some(path), None) => {
                user.parse() == Ok(uid) && group.parse() == Ok(gid) && Path::new(path) == dir
            }
            _ => false,
        }
    })
}

fn authorize_host_listener(
    spec: &SandboxSpec,
    guard: &NamedLaunch,
    gid: u32,
) -> Result<(), SandboxError> {
    let [dir] = guard.unix_listen.as_slice() else {
        return Err(SandboxError::Spec(
            "host identity requires exactly one unix-listen directory".into(),
        ));
    };
    let uid = unsafe { libc::getuid() };
    if uid == 0 || guard.preserve_primary_gid || spec.net.is_some() || gid == u32::MAX {
        return Err(SandboxError::Spec(
            "invalid host-identity listener setup".into(),
        ));
    }
    let policy =
        open_pinned_mode(Path::new(HOST_LISTENER_POLICY), true, true).map_err(|error| {
            SandboxError::Unavailable(format!(
                "opening host listener policy {HOST_LISTENER_POLICY}: {error}"
            ))
        })?;
    require_admin_owned(&policy)?;
    let mut contents = String::new();
    policy
        .take(HOST_LISTENER_POLICY_MAX + 1)
        .read_to_string(&mut contents)?;
    if contents.len() as u64 > HOST_LISTENER_POLICY_MAX
        || !host_listener_policy_matches(&contents, uid, gid, dir)
    {
        return Err(SandboxError::Spec(format!(
            "host listener policy does not authorize uid {uid}, gid {gid}, directory {}",
            dir.display()
        )));
    }
    Ok(())
}

pub(crate) fn enter(
    spec: &SandboxSpec,
    guard: &NamedLaunch,
    host_listener: bool,
) -> Result<Infallible, SandboxError> {
    launch_availability().map_err(SandboxError::Unavailable)?;
    let path = Path::new(&spec.argv[0]);
    let executable = verified_executable(path, guard.executable_sha256.as_ref(), guard)?;
    let argv = strings(spec.argv.iter().map(String::as_str))?;
    let environment: Vec<_> = spec.env.iter().map(|(k, v)| format!("{k}={v}")).collect();
    let envp = strings(environment.iter().map(String::as_str))?;
    let argv = pointers(&argv);
    let envp = pointers(&envp);

    let fd = executable.as_raw_fd();
    for (first, last) in [(3, fd as u32 - 1), (fd as u32 + 1, u32::MAX)] {
        if first <= last && unsafe { libc::syscall(libc::SYS_close_range, first, last, 0u32) } < 0 {
            return Err(io::Error::last_os_error().into());
        }
    }
    env::set_current_dir(&spec.cwd)?;
    if host_listener != guard.unix_listen_host_gid.is_some() {
        return Err(SandboxError::Spec(
            "host identity requires the host listener setup helper".into(),
        ));
    }
    if let Some(gid) = guard.unix_listen_host_gid {
        if unsafe {
            libc::prctl(
                libc::PR_GET_NO_NEW_PRIVS,
                0 as libc::c_ulong,
                0 as libc::c_ulong,
                0 as libc::c_ulong,
                0 as libc::c_ulong,
            )
        } != 1
        {
            return Err(SandboxError::Spec(
                "host listener bootstrap did not set no_new_privs".into(),
            ));
        }
        authorize_host_listener(spec, guard, gid)?;
    }
    let listening = !guard.unix_listen.is_empty();
    if guard.preserve_primary_gid && !listening {
        return Err(SandboxError::Spec(
            "preserve-primary-gid requires unix-listen".into(),
        ));
    }
    let networked = if listening {
        if spec.net.is_some() {
            return Err(SandboxError::Spec(
                "unix-listen cannot use an outbound proxy".into(),
            ));
        }
        if !host_listener {
            isolate(guard.preserve_primary_gid).map_err(|why| {
                SandboxError::Unavailable(format!(
                    "unix-listen needs a private network namespace: {why}"
                ))
            })?;
        }
        false
    } else {
        start_network(spec)
    };
    let helpers = guard
        .helpers
        .iter()
        .map(|(path, expected)| verified_executable(path, expected.as_ref(), guard))
        .collect::<Result<Vec<_>, _>>()?;
    confine_files(spec, guard, &executable, &helpers)?;
    confine_syscalls(networked, listening)?;
    if !helpers.is_empty() {
        seal_filters()?;
        return exec(path, &executable, &argv, &envp);
    }
    let (send, receive) = mpsc::sync_channel::<File>(0);
    let tid = unsafe { libc::syscall(libc::SYS_gettid) } as u32;
    thread::Builder::new()
        .name("launch-once".into())
        .spawn(move || {
            if let Ok(listener) = receive.recv()
                && let Err(error) = allow_initial_exec(&listener, tid)
            {
                eprintln!("saddle-sandbox: cannot release initial exec: {error}");
            }
        })?;
    let listener = exec_listener()?;
    seal_filters()?;
    send.send(listener)
        .map_err(|_| SandboxError::Spec("launch monitor stopped".into()))?;
    exec(path, &executable, &argv, &envp)
}

fn exec(
    path: &Path,
    executable: &File,
    argv: &[*const libc::c_char],
    envp: &[*const libc::c_char],
) -> Result<Infallible, SandboxError> {
    unsafe {
        libc::syscall(
            libc::SYS_execveat,
            executable.as_raw_fd(),
            c"".as_ptr(),
            argv.as_ptr(),
            envp.as_ptr(),
            libc::AT_EMPTY_PATH,
        )
    };
    Err(SandboxError::Exec {
        program: path.to_path_buf(),
        source: io::Error::last_os_error(),
    })
}

fn strings<'a>(items: impl Iterator<Item = &'a str>) -> Result<Vec<CString>, SandboxError> {
    items
        .map(|s| {
            CString::new(s)
                .map_err(|_| SandboxError::Spec("NUL in launch arguments or environment".into()))
        })
        .collect()
}

fn pointers(items: &[CString]) -> Vec<*const libc::c_char> {
    items
        .iter()
        .map(|s| s.as_ptr())
        .chain([ptr::null()])
        .collect()
}

fn verified_executable(
    path: &Path,
    expected: Option<&[u8; 32]>,
    guard: &NamedLaunch,
) -> Result<File, SandboxError> {
    reject_overlap(path, &guard.protected)?;
    reject_overlap(path, &guard.agent_write)?;
    let mut executable = open_pinned(path, true)?;
    if let Some(expected) = expected {
        if hash_elf(path, &mut executable)? != *expected {
            return Err(SandboxError::Spec(format!(
                "launch binary SHA-256 does not match the session baseline: {} (restart Saddle after verifying the update)",
                path.display()
            )));
        }
    } else {
        check_elf(path, &mut executable)?;
    }
    Ok(executable)
}

pub(crate) fn digest(path: &Path) -> Result<[u8; 32], SandboxError> {
    hash_elf(path, &mut open_pinned(path, true)?)
}

fn check_elf(path: &Path, executable: &mut File) -> Result<[u8; 4], SandboxError> {
    let mut magic = [0; 4];
    executable.read_exact(&mut magic)?;
    if &magic != b"\x7fELF" {
        return Err(SandboxError::Spec(format!(
            "launch executable must be a native ELF binary, not a script: {}",
            path.display()
        )));
    }
    Ok(magic)
}

fn hash_elf(path: &Path, executable: &mut File) -> Result<[u8; 32], SandboxError> {
    let before = executable.metadata()?;
    let magic = check_elf(path, executable)?;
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

fn open_pinned(path: &Path, executable: bool) -> Result<File, SandboxError> {
    open_pinned_mode(path, executable, false)
}

fn require_admin_owned(file: &File) -> Result<(), SandboxError> {
    let metadata = file.metadata()?;
    if metadata.uid() != 0 || metadata.mode() & 0o022 != 0 {
        return Err(SandboxError::Spec(
            "host listener setup paths must be root-owned and not writable by group or others"
                .into(),
        ));
    }
    Ok(())
}

fn open_pinned_mode(
    path: &Path,
    executable: bool,
    admin_parents: bool,
) -> Result<File, SandboxError> {
    let mut parts = path.components().peekable();
    if parts.next() != Some(Component::RootDir) || parts.peek().is_none() {
        return Err(SandboxError::Spec(format!(
            "invalid launch path: {}",
            path.display()
        )));
    }
    let mut file = open_at(libc::AT_FDCWD, c"/", libc::O_PATH | libc::O_DIRECTORY)?;
    while let Some(Component::Normal(part)) = parts.next() {
        if admin_parents {
            require_admin_owned(&file)?;
        }
        let part = CString::new(part.as_bytes())
            .map_err(|_| SandboxError::Spec("NUL in launch path".into()))?;
        let flags = if parts.peek().is_some() {
            libc::O_PATH | libc::O_DIRECTORY
        } else if executable {
            libc::O_RDONLY | libc::O_NONBLOCK
        } else {
            libc::O_PATH
        };
        file = open_at(file.as_raw_fd(), &part, flags)?;
        let typ = file.metadata()?.file_type();
        if typ.is_symlink() || (parts.peek().is_none() && executable && !typ.is_file()) {
            return Err(SandboxError::Spec(format!(
                "invalid launch path (expected no symlinks and a regular executable file): {}",
                path.display()
            )));
        }
        if parts.peek().is_none() {
            return Ok(file);
        }
    }
    Err(SandboxError::Spec(format!(
        "invalid launch path: {}",
        path.display()
    )))
}

fn open_at(dir: libc::c_int, name: &CStr, flags: libc::c_int) -> io::Result<File> {
    let fd = unsafe {
        libc::openat(
            dir,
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

fn system_owned(file: &File, owner: u32) -> io::Result<bool> {
    let metadata = file.metadata()?;
    Ok(metadata.uid() == owner && metadata.mode() & 0o022 == 0)
}

fn confine_files(
    spec: &SandboxSpec,
    guard: &NamedLaunch,
    executable: &File,
    helpers: &[File],
) -> Result<(), SandboxError> {
    let ll = |error: landlock::RulesetError| SandboxError::Landlock(error.to_string());
    let abi = ABI::V6;
    let mut rules = Ruleset::default()
        .set_compatibility(CompatLevel::HardRequirement)
        .handle_access(AccessFs::from_all(abi))
        .map_err(ll)?
        .scope(Scope::Signal | Scope::AbstractUnixSocket)
        .map_err(ll)?
        .create()
        .map_err(ll)?
        .add_rule(PathBeneath::new(
            executable.try_clone()?,
            AccessFs::ReadFile | AccessFs::Execute,
        ))
        .map_err(ll)?;
    for helper in helpers {
        rules = rules
            .add_rule(PathBeneath::new(
                helper.try_clone()?,
                AccessFs::ReadFile | AccessFs::Execute,
            ))
            .map_err(ll)?;
    }
    let owner = fs::metadata("/")?.uid();
    for (written, access) in LIB_DIRS
        .iter()
        .map(|p| (p, AccessFs::from_read(abi)))
        .chain(
            RUNTIME_READ
                .iter()
                .map(|p| (p, AccessFs::ReadFile | AccessFs::ReadDir)),
        )
    {
        let path = match fs::canonicalize(written) {
            Ok(path) => path,
            Err(error) if error.kind() == ErrorKind::NotFound => continue,
            Err(error) => return Err(error.into()),
        };
        reject_overlap(&path, &guard.protected)?;
        reject_overlap(&path, &guard.agent_write)?;
        let file = open_pinned(&path, false)?;
        let device = matches!(*written, "/dev/null" | "/dev/urandom");
        let metadata = file.metadata()?;
        if if device {
            !metadata.file_type().is_char_device()
        } else {
            !system_owned(&file, owner)?
        } {
            return Err(SandboxError::Spec(format!(
                "untrusted system runtime path: {}",
                path.display()
            )));
        }
        let mut access = if metadata.is_dir() {
            access
        } else {
            access & !AccessFs::ReadDir
        };
        if *written == "/dev/null" {
            if metadata.rdev() != libc::makedev(1, 3) {
                return Err(SandboxError::Spec("unexpected /dev/null device".into()));
            }
            access |= AccessFs::WriteFile;
        }
        rules = rules.add_rule(PathBeneath::new(file, access)).map_err(ll)?;
    }
    for path in &spec.read {
        reject_overlap(path, &guard.protected)?;
        let file = open_pinned(path, false).map_err(|error| {
            SandboxError::Spec(format!(
                "opening launch read path {}: {error}",
                path.display()
            ))
        })?;
        let metadata = file.metadata()?;
        let access = if metadata.is_dir() {
            AccessFs::ReadFile | AccessFs::ReadDir
        } else if metadata.is_file() {
            AccessFs::ReadFile.into()
        } else {
            return Err(SandboxError::Spec(format!(
                "launch read path must be a regular file or directory: {}",
                path.display()
            )));
        };
        rules = rules.add_rule(PathBeneath::new(file, access)).map_err(ll)?;
    }
    for path in &spec.write {
        reject_overlap(path, &guard.protected)?;
        let pinned = open_pinned(path, false).map_err(|error| {
            SandboxError::Spec(format!(
                "opening launch write path {}: {error}",
                path.display()
            ))
        })?;
        let metadata = pinned.metadata()?;
        let write = if metadata.is_dir() {
            AccessFs::from_all(abi)
        } else if metadata.is_file() {
            AccessFs::from_file(abi)
        } else {
            return Err(SandboxError::Spec(format!(
                "launch write path must be a regular file or directory: {}",
                path.display()
            )));
        };
        let mut write = write & !AccessFs::Execute;
        if !guard.unix_listen.is_empty() {
            write &= !AccessFs::MakeSock;
        }
        rules = rules
            .add_rule(PathBeneath::new(pinned, write))
            .map_err(ll)?;
    }
    for path in &guard.unix_listen {
        reject_overlap(path, &guard.protected)?;
        let pinned = open_pinned_mode(path, false, guard.unix_listen_host_gid.is_some()).map_err(
            |error| {
                SandboxError::Spec(format!(
                    "opening unix-listen directory {}: {error}",
                    path.display()
                ))
            },
        )?;
        let metadata = pinned.metadata()?;
        if !metadata.is_dir() {
            return Err(SandboxError::Spec(format!(
                "unix-listen path must be a directory: {}",
                path.display()
            )));
        }
        if let Some(gid) = guard.unix_listen_host_gid
            && (metadata.uid() != 0 || metadata.gid() != gid || metadata.mode() & 0o3007 != 0o3000)
        {
            return Err(SandboxError::Spec(format!(
                "host listener directory must be root-owned, setgid, sticky, owned by group {gid}, and inaccessible to others: {}",
                path.display()
            )));
        }
        rules = rules
            .add_rule(PathBeneath::new(pinned, AccessFs::MakeSock))
            .map_err(ll)?;
    }
    let status = rules.restrict_self().map_err(ll)?;
    if status.ruleset != RulesetStatus::FullyEnforced || !status.no_new_privs {
        return Err(SandboxError::Landlock(
            "named launch rules were not fully enforced".into(),
        ));
    }
    Ok(())
}

fn reject_overlap(path: &Path, forbidden: &[PathBuf]) -> Result<(), SandboxError> {
    if forbidden
        .iter()
        .any(|claim| path.starts_with(claim) || claim.starts_with(path))
    {
        return Err(SandboxError::Spec(format!(
            "launch path overlaps protected or agent-writable paths: {}",
            path.display()
        )));
    }
    Ok(())
}

fn confine_syscalls(networked: bool, listening: bool) -> Result<(), SandboxError> {
    let sc = |error: seccompiler::BackendError| SandboxError::Seccomp(error.to_string());
    let mut rules = BTreeMap::new();
    let non_unix = SeccompCondition::new(
        0,
        SeccompCmpArgLen::Dword,
        SeccompCmpOp::Ne,
        libc::AF_UNIX as u64,
    )
    .map_err(sc)?;
    let mut socketpair = vec![SeccompRule::new(vec![non_unix]).map_err(sc)?];
    let socket = if listening {
        for syscall in [
            libc::SYS_connect,
            libc::SYS_recvmsg,
            libc::SYS_recvmmsg,
            libc::SYS_sendmsg,
            libc::SYS_sendmmsg,
        ] {
            rules.insert(syscall, Vec::new());
        }
        let addressed_send =
            SeccompCondition::new(4, SeccompCmpArgLen::Qword, SeccompCmpOp::Ne, 0).map_err(sc)?;
        rules.insert(
            libc::SYS_sendto,
            vec![SeccompRule::new(vec![addressed_send]).map_err(sc)?],
        );
        for kind in 0..=SOCK_TYPE_MASK {
            if kind == libc::SOCK_STREAM as u64 || kind == libc::SOCK_SEQPACKET as u64 {
                continue;
            }
            let other_type = SeccompCondition::new(
                1,
                SeccompCmpArgLen::Dword,
                SeccompCmpOp::MaskedEq(SOCK_TYPE_MASK),
                kind,
            )
            .map_err(sc)?;
            socketpair.push(SeccompRule::new(vec![other_type]).map_err(sc)?);
        }
        socketpair.clone()
    } else if networked {
        vec![
            SeccompRule::new(vec![
                SeccompCondition::new(
                    0,
                    SeccompCmpArgLen::Dword,
                    SeccompCmpOp::Ne,
                    libc::AF_INET as u64,
                )
                .map_err(sc)?,
                SeccompCondition::new(
                    0,
                    SeccompCmpArgLen::Dword,
                    SeccompCmpOp::Ne,
                    libc::AF_INET6 as u64,
                )
                .map_err(sc)?,
            ])
            .map_err(sc)?,
        ]
    } else {
        Vec::new()
    };
    rules.insert(libc::SYS_socket, socket);
    rules.insert(libc::SYS_socketpair, socketpair);
    for syscall in [
        libc::SYS_io_uring_setup,
        libc::SYS_io_uring_enter,
        libc::SYS_io_uring_register,
        libc::SYS_setns,
        libc::SYS_unshare,
        libc::SYS_setsid,
        libc::SYS_setpgid,
        libc::SYS_keyctl,
        libc::SYS_add_key,
        libc::SYS_request_key,
        libc::SYS_ptrace,
        libc::SYS_pidfd_getfd,
        libc::SYS_process_vm_readv,
        libc::SYS_process_vm_writev,
    ] {
        rules.insert(syscall, Vec::new());
    }
    let arch = TargetArch::try_from(consts::ARCH).map_err(sc)?;
    let program: BpfProgram = SeccompFilter::new(
        rules,
        SeccompAction::Allow,
        SeccompAction::Errno(libc::EPERM as u32),
        arch,
    )
    .map_err(sc)?
    .try_into()
    .map_err(sc)?;
    #[cfg(target_arch = "x86_64")]
    let program = {
        let mut program = program;
        program.splice(
            0..0,
            [
                SockFilter {
                    code: 0x20,
                    jt: 0,
                    jf: 0,
                    k: 0,
                },
                SockFilter {
                    code: 0x35,
                    jt: 0,
                    jf: 1,
                    k: 0x4000_0000,
                },
                SockFilter {
                    code: 0x06,
                    jt: 0,
                    jf: 0,
                    k: libc::SECCOMP_RET_KILL_PROCESS,
                },
            ],
        );
        program
    };
    seccompiler::apply_filter(&program).map_err(|error| SandboxError::Seccomp(error.to_string()))
}

fn seal_filters() -> Result<(), SandboxError> {
    let sc = |error: seccompiler::BackendError| SandboxError::Seccomp(error.to_string());
    let set_filter = SeccompRule::new(vec![
        SeccompCondition::new(
            0,
            SeccompCmpArgLen::Dword,
            SeccompCmpOp::Eq,
            libc::PR_SET_SECCOMP as u64,
        )
        .map_err(sc)?,
    ])
    .map_err(sc)?;
    let rules = BTreeMap::from([
        (libc::SYS_seccomp, Vec::new()),
        (libc::SYS_prctl, vec![set_filter]),
    ]);
    let arch = TargetArch::try_from(consts::ARCH).map_err(sc)?;
    let program: BpfProgram = SeccompFilter::new(
        rules,
        SeccompAction::Allow,
        SeccompAction::Errno(libc::EPERM as u32),
        arch,
    )
    .map_err(sc)?
    .try_into()
    .map_err(sc)?;
    seccompiler::apply_filter(&program).map_err(|error| SandboxError::Seccomp(error.to_string()))
}

fn exec_listener() -> Result<File, SandboxError> {
    let sc = |error: seccompiler::BackendError| SandboxError::Seccomp(error.to_string());
    let arch = TargetArch::try_from(consts::ARCH).map_err(sc)?;
    let rules = BTreeMap::from([
        (libc::SYS_execve, Vec::new()),
        (libc::SYS_execveat, Vec::new()),
    ]);
    let mut program: BpfProgram =
        SeccompFilter::new(rules, SeccompAction::Allow, SeccompAction::Trace(0), arch)
            .map_err(sc)?
            .try_into()
            .map_err(sc)?;
    let mut rewritten = false;
    for op in &mut program {
        if op.code == 0x06 && op.k == libc::SECCOMP_RET_TRACE {
            op.k = libc::SECCOMP_RET_USER_NOTIF;
            rewritten = true;
        }
    }
    if !rewritten {
        return Err(SandboxError::Seccomp(
            "missing launch notification action".into(),
        ));
    }
    let prog = libc::sock_fprog {
        len: program.len() as u16,
        filter: program.as_mut_ptr().cast(),
    };
    let fd = unsafe {
        libc::syscall(
            libc::SYS_seccomp,
            libc::SECCOMP_SET_MODE_FILTER,
            libc::SECCOMP_FILTER_FLAG_NEW_LISTENER,
            &prog,
        )
    };
    if fd < 0 {
        return Err(SandboxError::Seccomp(
            io::Error::last_os_error().to_string(),
        ));
    }
    Ok(unsafe { File::from_raw_fd(fd as libc::c_int) })
}

fn allow_initial_exec(listener: &File, tid: u32) -> io::Result<()> {
    let mut request: libc::seccomp_notif = unsafe { mem::zeroed() };
    loop {
        if unsafe {
            libc::ioctl(
                listener.as_raw_fd(),
                libc::SECCOMP_IOCTL_NOTIF_RECV,
                &mut request,
            )
        } == 0
        {
            break;
        }
        let error = io::Error::last_os_error();
        if error.kind() != ErrorKind::Interrupted {
            return Err(error);
        }
    }
    if request.pid != tid || i64::from(request.data.nr) != libc::SYS_execveat {
        return Err(io::Error::other("unexpected launch notification"));
    }
    let response = libc::seccomp_notif_resp {
        id: request.id,
        val: 0,
        error: 0,
        flags: libc::SECCOMP_USER_NOTIF_FLAG_CONTINUE as u32,
    };
    if unsafe {
        libc::ioctl(
            listener.as_raw_fd(),
            libc::SECCOMP_IOCTL_NOTIF_SEND,
            &response,
        )
    } < 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{NamedLaunch, digest, fs, host_listener_policy_matches, verified_executable};
    use std::path::Path;
    use tempfile::tempdir;

    #[test]
    fn host_listener_policy_requires_the_exact_requester_group_and_directory() {
        let policy = "# uid gid path\n1001 941 /run/one\n1003 941 /run/two\n1003 942 /run/one\n1003 941 /run/invalid extra\n";
        assert!(host_listener_policy_matches(
            policy,
            1003,
            941,
            Path::new("/run/two")
        ));
        assert!(!host_listener_policy_matches(
            policy,
            1003,
            941,
            Path::new("/run/one")
        ));
        assert!(!host_listener_policy_matches(
            policy,
            1003,
            941,
            Path::new("/run/two/child")
        ));
        assert!(!host_listener_policy_matches(
            policy,
            1003,
            941,
            Path::new("/run/invalid")
        ));
    }

    #[test]
    fn launch_digest_verification_rejects_changed_bytes_only_when_enabled() {
        let temp = tempdir().unwrap();
        let path = temp.path().join("binary");
        fs::write(&path, b"\x7fELF-original").unwrap();
        let expected = digest(&path).unwrap();
        let guard = NamedLaunch {
            protected: vec![],
            agent_write: vec![],
            executable_sha256: Some(expected),
            helpers: vec![],
            unix_listen: vec![],
            preserve_primary_gid: false,
            unix_listen_host_gid: None,
        };
        verified_executable(&path, Some(&expected), &guard).unwrap();
        fs::write(&path, b"\x7fELF-modified").unwrap();
        let err = verified_executable(&path, Some(&expected), &guard).unwrap_err();
        assert!(
            err.to_string()
                .contains("does not match the session baseline")
        );
        verified_executable(&path, None, &guard).unwrap();
    }
}
