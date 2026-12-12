use std::borrow::Cow;
use std::fs::{File, OpenOptions as StdOpenOptions};
use std::io::{self, ErrorKind};
use std::os::unix::fs::OpenOptionsExt as StdOpenOptionsExt;
use std::path::{Component, Path};

use cap_fs_ext::{FollowSymlinks, OpenOptionsFollowExt};
use cap_std::fs::{Dir, OpenOptions, OpenOptionsExt};
#[cfg(target_os = "linux")]
use libc::O_PATH;
use libc::{O_DIRECTORY, O_NOFOLLOW, O_NONBLOCK};
use saddle_cap::RelPath;

#[cfg(target_os = "linux")]
const PATH_HANDLE: i32 = O_PATH;
#[cfg(target_os = "macos")]
const PATH_HANDLE: i32 = libc::O_SEARCH;
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
const PATH_HANDLE: i32 = 0;

fn options(directory: bool) -> OpenOptions {
    let mut options = OpenOptions::new();
    options.read(true).follow(FollowSymlinks::No).custom_flags(
        O_NOFOLLOW
            | if directory {
                O_DIRECTORY | PATH_HANDLE
            } else {
                O_NONBLOCK
            },
    );
    options
}

pub fn root(path: &Path) -> io::Result<Dir> {
    if !path.is_absolute() {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "root is not absolute",
        ));
    }
    let path = platform_path(path);
    let anchor = StdOpenOptions::new()
        .read(true)
        .custom_flags(PATH_HANDLE | O_DIRECTORY | O_NOFOLLOW)
        .open("/")?;
    let mut dir = Dir::from_std_file(anchor);
    for part in path.components() {
        match part {
            Component::RootDir => {}
            Component::Normal(part) => {
                dir = Dir::from_std_file(dir.open_with(part, &options(true))?.into_std());
            }
            _ => {
                return Err(io::Error::new(
                    ErrorKind::InvalidInput,
                    "root is not canonical",
                ));
            }
        }
    }
    Ok(dir)
}

#[cfg(target_os = "macos")]
fn platform_path(path: &Path) -> Cow<'_, Path> {
    for (alias, target) in [
        ("/var", "/private/var"),
        ("/tmp", "/private/tmp"),
        ("/etc", "/private/etc"),
    ] {
        if let Ok(rest) = path.strip_prefix(alias) {
            return Cow::Owned(Path::new(target).join(rest));
        }
    }
    Cow::Borrowed(path)
}

#[cfg(not(target_os = "macos"))]
fn platform_path(path: &Path) -> Cow<'_, Path> {
    Cow::Borrowed(path)
}

pub fn file(root: &Dir, rel: &RelPath) -> io::Result<File> {
    let path = rel.to_path();
    let mut parts = path.components().peekable();
    let mut dir = root.try_clone()?;
    while let Some(Component::Normal(part)) = parts.next() {
        let directory = parts.peek().is_some();
        let file = dir.open_with(part, &options(directory))?;
        if !directory {
            if !file.metadata()?.is_file() {
                return Err(io::Error::new(
                    ErrorKind::PermissionDenied,
                    "only regular files may be read",
                ));
            }
            return Ok(file.into_std());
        }
        dir = Dir::from_std_file(file.into_std());
    }
    Err(io::Error::new(
        ErrorKind::InvalidInput,
        "not a regular file path",
    ))
}

pub fn directory(root: &Dir, rel: &RelPath) -> io::Result<Dir> {
    let mut dir = root.try_clone()?;
    for part in rel.to_path().components() {
        if let Component::Normal(part) = part {
            dir = Dir::from_std_file(dir.open_with(part, &options(true))?.into_std());
        }
    }
    Ok(dir)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::io::Read;
    use std::os::unix::fs::symlink;

    #[test]
    fn a_write_only_directory_can_be_traversed_without_being_read() {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir().unwrap();
        fs::create_dir(temp.path().join("nested")).unwrap();
        fs::set_permissions(
            temp.path().join("nested"),
            fs::Permissions::from_mode(0o300),
        )
        .unwrap();
        let root = root(temp.path()).unwrap();
        let nested = directory(&root, &RelPath::new("nested").unwrap()).unwrap();
        nested.create_dir("created").unwrap();
        let _created = directory(&nested, &RelPath::new("created").unwrap()).unwrap();
        fs::set_permissions(
            temp.path().join("nested"),
            fs::Permissions::from_mode(0o700),
        )
        .unwrap();
    }

    #[test]
    fn pinning_rejects_a_replaced_final_or_intermediate_link() {
        let temp = tempfile::tempdir().unwrap();
        fs::create_dir(temp.path().join("dir")).unwrap();
        fs::write(temp.path().join("dir/file"), "hello").unwrap();
        symlink("dir/file", temp.path().join("link")).unwrap();
        symlink("dir", temp.path().join("alias")).unwrap();
        let dir = root(temp.path()).unwrap();
        assert!(file(&dir, &RelPath::new("link").unwrap()).is_err());
        assert!(file(&dir, &RelPath::new("alias/file").unwrap()).is_err());
        assert!(file(&dir, &RelPath::new("dir/file").unwrap()).is_ok());
        assert!(directory(&dir, &RelPath::new("alias").unwrap()).is_err());
        assert!(directory(&dir, &RelPath::new("dir/file").unwrap()).is_err());
        let child = directory(&dir, &RelPath::new("dir").unwrap()).unwrap();
        assert_eq!(child.entries().unwrap().count(), 1);
    }

    #[test]
    fn a_root_descriptor_cannot_be_retargeted_by_renaming_its_path() {
        let temp = tempfile::tempdir().unwrap();
        fs::create_dir(temp.path().join("root")).unwrap();
        fs::create_dir(temp.path().join("other")).unwrap();
        fs::write(temp.path().join("root/file"), "original").unwrap();
        fs::write(temp.path().join("other/file"), "outside").unwrap();
        let pinned = root(&temp.path().join("root")).unwrap();
        fs::rename(temp.path().join("root"), temp.path().join("old")).unwrap();
        symlink("other", temp.path().join("root")).unwrap();
        assert!(root(&temp.path().join("root")).is_err());
        let mut text = String::new();
        file(&pinned, &RelPath::new("file").unwrap())
            .unwrap()
            .read_to_string(&mut text)
            .unwrap();
        assert_eq!(text, "original");
    }
}
