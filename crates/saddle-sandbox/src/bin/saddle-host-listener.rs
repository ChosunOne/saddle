#[cfg(target_os = "linux")]
use std::env;
#[cfg(target_os = "linux")]
use std::io;
#[cfg(target_os = "linux")]
use std::os::unix::process::CommandExt;
#[cfg(target_os = "linux")]
use std::path::PathBuf;
#[cfg(target_os = "linux")]
use std::process::Command;
use std::process::exit;

#[cfg(target_os = "linux")]
const CAP_SYS_ADMIN: u32 = 1 << 21;

#[cfg(target_os = "linux")]
#[repr(C)]
struct CapHeader {
    version: u32,
    pid: i32,
}

#[cfg(target_os = "linux")]
#[repr(C)]
#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct CapData {
    effective: u32,
    permitted: u32,
    inheritable: u32,
}

#[cfg(target_os = "linux")]
fn isolate() -> io::Result<()> {
    let header = CapHeader {
        version: 0x20080522,
        pid: 0,
    };
    let mut caps = [CapData::default(); 2];
    unsafe {
        if libc::getuid() == 0
            || libc::getuid() != libc::geteuid()
            || libc::getgid() != libc::getegid()
        {
            return Err(io::Error::other(
                "expected an unprivileged real and effective identity",
            ));
        }
        if libc::syscall(libc::SYS_capget, &header, caps.as_mut_ptr()) != 0 {
            return Err(io::Error::last_os_error());
        }
        if caps
            != [
                CapData {
                    effective: CAP_SYS_ADMIN,
                    permitted: CAP_SYS_ADMIN,
                    inheritable: 0,
                },
                CapData::default(),
            ]
        {
            return Err(io::Error::other(
                "expected only cap_sys_admin in the namespace setup helper",
            ));
        }
        if libc::unshare(libc::CLONE_NEWNET) != 0 {
            return Err(io::Error::last_os_error());
        }
        caps.fill(CapData::default());
        if libc::syscall(libc::SYS_capset, &header, caps.as_ptr()) != 0
            || libc::prctl(
                libc::PR_SET_NO_NEW_PRIVS,
                1 as libc::c_ulong,
                0 as libc::c_ulong,
                0 as libc::c_ulong,
                0 as libc::c_ulong,
            ) != 0
        {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn run() -> io::Result<()> {
    isolate()?;
    let mut args = env::args_os().skip(1);
    let Some(program) = args
        .next()
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
    else {
        return Err(io::Error::other("expected an absolute sandbox executable"));
    };
    if args.next().is_some() {
        return Err(io::Error::other("unexpected namespace setup arguments"));
    }
    Err(Command::new(program)
        .arg("__sandbox_host_listener")
        .env_clear()
        .exec())
}

#[cfg(target_os = "linux")]
fn main() {
    if let Err(error) = run() {
        eprintln!("saddle-host-listener: {error}");
    }
    exit(125);
}

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("saddle-host-listener: host identity listeners require linux");
    exit(125);
}
