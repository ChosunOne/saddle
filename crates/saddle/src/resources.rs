use std::io;

pub const HEADROOM: libc::rlim_t = 65_536;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OpenFiles {
    pub soft: libc::rlim_t,
    pub hard: libc::rlim_t,
}

pub fn open_files() -> io::Result<OpenFiles> {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(OpenFiles {
        soft: limit.rlim_cur,
        hard: limit.rlim_max,
    })
}

pub fn raise_open_files() -> Option<(OpenFiles, OpenFiles)> {
    let before = open_files().ok()?;
    let target = before.hard.min(HEADROOM);
    if target <= before.soft {
        return None;
    }
    let limit = libc::rlimit {
        rlim_cur: target,
        rlim_max: before.hard,
    };
    if unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &limit) } != 0 {
        return None;
    }
    let after = open_files().ok()?;
    Some((before, after))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn raising_the_ceiling_stops_at_the_hard_limit_and_the_headroom() {
        let raised = raise_open_files();
        let now = open_files().unwrap();
        assert!(now.soft <= now.hard);
        assert!(now.soft >= now.hard.min(HEADROOM));
        if let Some((before, after)) = raised {
            assert!(before.soft < after.soft);
            assert_eq!(before.hard, after.hard);
        }
        assert!(raise_open_files().is_none());
    }
}
