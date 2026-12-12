use crate::fs_access;
use crate::session::Session;
use crate::tools::ToolOutput;
use anyhow::Result;
use cap_std::fs::{Dir, Metadata};
use saddle_cap::{Location, Principal, RelPath, Scope};
use saddle_policy::Request;
use std::io;
use std::path::{Component, Path, PathBuf};

pub fn gate_read(session: &mut Session, path: &str) -> Result<Result<Location, ToolOutput>> {
    gate(session, "read", Scope::FsRead, path)
}

pub fn read_text(session: &mut Session, path: &str) -> Result<Result<String, ToolOutput>> {
    let loc = match gate_read(session, path)? {
        Ok(loc) => loc,
        Err(out) => return Ok(Err(out)),
    };
    Ok(open_root(session, &loc)
        .and_then(|dir| dir.read(loc.rel.to_path()))
        .map_err(|e| ToolOutput::err(format!("{path}: {e}")))
        .and_then(|bytes| text_of(path, bytes)))
}

pub fn read_at(session: &Session, loc: &Location) -> Result<Vec<u8>, ToolOutput> {
    match open_root(session, loc).and_then(|dir| dir.read(loc.rel.to_path())) {
        Ok(bytes) => Ok(bytes),
        Err(e) => Err(ToolOutput::err(format!("{}: {e}", display(session, loc)))),
    }
}

fn display(session: &Session, loc: &Location) -> String {
    match session.base_of(&loc.root) {
        Some(base) if loc.rel.is_root() => base.display().to_string(),
        Some(base) => base.join(loc.rel.to_path()).display().to_string(),
        None => loc.to_string(),
    }
}

pub fn text_of(path: &str, bytes: Vec<u8>) -> Result<String, ToolOutput> {
    String::from_utf8(bytes).map_err(|e| {
        ToolOutput::err(format!(
            "{path} is not UTF-8 ({} bytes)",
            e.as_bytes().len()
        ))
    })
}

pub fn looks_like_image(bytes: &[u8]) -> bool {
    bytes.starts_with(b"\x89PNG\r\n\x1a\n")
        || bytes.starts_with(&[0xff, 0xd8, 0xff])
        || bytes.starts_with(b"GIF87a")
        || bytes.starts_with(b"GIF89a")
        || (bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP"))
}

pub(crate) fn gate(
    session: &mut Session,
    tool: &str,
    scope: Scope,
    raw: &str,
) -> Result<Result<Location, ToolOutput>> {
    let who = Principal::Agent;
    let loc = match session.locate(&who, tool, scope, raw)? {
        Ok(loc) => loc,
        Err(why) => return Ok(Err(ToolOutput::denied(&why))),
    };
    if session.is_tool_root(&loc.root) {
        return Ok(session
            .resolve_tool(&loc)
            .map_err(|e| ToolOutput::err(format!("{raw}: {e}"))));
    }
    let real = match open_root(session, &loc).and_then(|dir| resolve_beneath(&dir, &loc.rel)) {
        Ok(rel) => Location::new(loc.root.clone(), rel),
        Err(e) => return Ok(Err(ToolOutput::err(format!("{raw}: {e}")))),
    };
    for target in [&loc, &real] {
        let req = match scope {
            Scope::FsRead => Request::FsRead { loc: target },
            _ => Request::FsWrite { loc: target },
        };
        let d = session.decide(&who, &req)?;
        if !d.allow {
            return Ok(Err(ToolOutput::denied(&d.explanation)));
        }
        if real == loc {
            break;
        }
    }
    Ok(Ok(loc))
}

pub(crate) fn open_root(session: &Session, loc: &Location) -> io::Result<Dir> {
    if let Some(dir) = session.file_roots.get(&loc.root) {
        return dir.try_clone();
    }
    let path = session.base_of(&loc.root).ok_or_else(|| {
        io::Error::new(io::ErrorKind::NotFound, format!("no root `{}`", loc.root))
    })?;
    Dir::open_ambient_dir(path, cap_std::ambient_authority())
}

pub(crate) fn resolve_beneath(dir: &Dir, rel: &RelPath) -> io::Result<RelPath> {
    const MAX_HOPS: usize = 40;
    let mut pending: Vec<String> = Vec::new();
    push_components(&mut pending, &rel.to_path())?;
    let mut resolved = PathBuf::new();
    let mut hops = 0;
    while let Some(part) = pending.pop() {
        match part.as_str() {
            "." => continue,
            ".." => {
                if !resolved.pop() {
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        "symlink leads out of the root",
                    ));
                }
                continue;
            }
            _ => {}
        }
        resolved.push(&part);
        match symlink_metadata_beneath(dir, &resolved) {
            Ok(meta) if meta.file_type().is_symlink() => {
                hops += 1;
                if hops > MAX_HOPS {
                    return Err(io::Error::other("too many levels of symlinks"));
                }
                let target = read_link_beneath(dir, &resolved)?;
                resolved.pop();
                if target.is_absolute() {
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        "symlink to an absolute path",
                    ));
                }
                push_components(&mut pending, &target)?;
            }
            Ok(_) => {}
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                ) => {}
            Err(e) => return Err(e),
        }
    }
    RelPath::new(resolved).map_err(io::Error::other)
}

fn parent_beneath(root: &Dir, path: &Path) -> io::Result<(Dir, String)> {
    let mut parts = path.components();
    let name = parts
        .next_back()
        .and_then(|part| match part {
            Component::Normal(name) => name.to_str().map(str::to_owned),
            _ => None,
        })
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "invalid path"))?;
    let mut dir = root.try_clone()?;
    for part in parts {
        if let Component::Normal(part) = part {
            let rel = RelPath::new(part).map_err(io::Error::other)?;
            dir = fs_access::directory(&dir, &rel)?;
        }
    }
    Ok((dir, name))
}

pub(crate) fn symlink_metadata_beneath(root: &Dir, path: &Path) -> io::Result<Metadata> {
    let (parent, name) = parent_beneath(root, path)?;
    parent.symlink_metadata(name)
}

pub(crate) fn exists_beneath(root: &Dir, path: &Path) -> io::Result<bool> {
    match symlink_metadata_beneath(root, path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

fn read_link_beneath(root: &Dir, path: &Path) -> io::Result<PathBuf> {
    let (parent, name) = parent_beneath(root, path)?;
    parent.read_link_contents(name)
}

fn push_components(stack: &mut Vec<String>, path: &Path) -> io::Result<()> {
    for component in path.components().rev() {
        let part = component
            .as_os_str()
            .to_str()
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "path is not UTF-8"))?;
        stack.push(part.to_owned());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::resolve_beneath;
    use cap_std::ambient_authority;
    use cap_std::fs::Dir;
    use saddle_cap::RelPath;
    use std::fs;
    use std::io::ErrorKind;
    use std::os::unix::fs::symlink;

    #[test]
    fn a_relative_link_can_resolve_to_a_missing_leaf_within_the_root() {
        let temp = tempfile::tempdir().unwrap();
        fs::create_dir(temp.path().join("nested")).unwrap();
        symlink("../target", temp.path().join("nested/link")).unwrap();
        let root = Dir::open_ambient_dir(temp.path(), ambient_authority()).unwrap();
        let path = RelPath::new("nested/link/missing").unwrap();
        assert_eq!(
            resolve_beneath(&root, &path).unwrap(),
            RelPath::new("target/missing").unwrap()
        );
    }

    #[test]
    fn resolution_still_refuses_paths_outside_the_root() {
        let temp = tempfile::tempdir().unwrap();
        let root = Dir::open_ambient_dir(temp.path(), ambient_authority()).unwrap();
        for target in ["../outside", "/outside"] {
            symlink(target, temp.path().join("link")).unwrap();
            let path = RelPath::new("link").unwrap();
            assert_eq!(
                resolve_beneath(&root, &path).unwrap_err().kind(),
                ErrorKind::PermissionDenied
            );
            fs::remove_file(temp.path().join("link")).unwrap();
        }
    }
}
