use super::Dir;
use rustix::{
    fs::{FileType, Mode, OFlags},
    io::Errno,
};
use std::{
    collections::VecDeque,
    ffi::OsString,
    io,
    os::wasi::ffi::{OsStrExt, OsStringExt},
    path::{Component, Path, PathBuf},
};

enum Part {
    Root,
    Parent,
    Name(OsString),
    /// A trailing `/` or `/.`, which only a directory may have.
    Directory,
}

/// Resolves a configured root to its physical guest path and opens it, as
/// native targets do with `canonicalize` followed by opening the result.
pub(super) fn open(path: &Path) -> io::Result<(Dir, PathBuf)> {
    let (resolved, _) = resolve(path)?;
    let directory = rustix::fs::open(&resolved, OFlags::RDONLY | OFlags::DIRECTORY, Mode::empty())?;
    Ok((Dir(directory), resolved))
}

/// Resolves an existing path to its physical guest path, as
/// `std::fs::canonicalize` does where the guest can see every ancestor.
pub(super) fn canonicalize(path: &Path) -> io::Result<PathBuf> {
    let (resolved, confirmed) = resolve(path)?;
    if !confirmed {
        rustix::fs::stat(&resolved)?;
    }
    Ok(resolved)
}

/// Expands `path` to a physical guest path, and says whether the walk saw
/// its final component exist.
///
/// wasi-libc's `realpath` fails when an ancestor of a preopen is not itself
/// accessible, as with `/scripts/app` under a `/scripts/app` preopen. Until
/// the walk reaches a directory the host exposes, unreachable components are
/// treated as such virtual ancestors, and the caller decides whether the
/// result exists. After that every component must exist, and links are
/// expanded before `..` is applied. Only the last component may be a file.
fn resolve(path: &Path) -> io::Result<(PathBuf, bool)> {
    if path.as_os_str().is_empty() {
        return Err(Errno::NOENT.into());
    }
    let mut pending = VecDeque::new();
    prepend(&mut pending, path);
    if !path.is_absolute() {
        prepend(&mut pending, &std::env::current_dir()?);
    }
    let mut resolved = PathBuf::from("/");
    // Leading components of `resolved` the host could not reach, and the
    // confirmed directories that follow them.
    let (mut unreached, mut reached) = (0_usize, 0_usize);
    let mut links = 0;
    while let Some(part) = pending.pop_front() {
        let name = match part {
            Part::Root => {
                resolved = PathBuf::from("/");
                (unreached, reached) = (0, 0);
                continue;
            }
            Part::Parent if reached > 0 => {
                resolved.pop();
                reached -= 1;
                continue;
            }
            Part::Parent if unreached > 0 => return Err(Errno::NOENT.into()),
            Part::Parent | Part::Directory => continue,
            Part::Name(name) => name,
        };
        let candidate = resolved.join(&name);
        // Call wasi-libc through rustix rather than std::fs: Rust 1.88..1.93
        // checks ENOMEM instead of ERANGE on a 512-byte preopen lookup buffer.
        let stat = match rustix::fs::lstat(&candidate) {
            Ok(stat) => stat,
            Err(error) if reached == 0 && error != Errno::INVAL => {
                resolved = candidate;
                unreached += 1;
                continue;
            }
            Err(error) => return Err(error.into()),
        };
        let file_type = FileType::from_raw_mode(stat.st_mode);
        if file_type == FileType::Symlink {
            if links == 40 {
                return Err(Errno::LOOP.into());
            }
            links += 1;
            prepend(&mut pending, &read_link(&candidate, stat.st_size)?);
        } else if file_type == FileType::Directory {
            resolved = candidate;
            reached += 1;
        } else if pending.is_empty() {
            return Ok((candidate, true));
        } else {
            return Err(Errno::NOTDIR.into());
        }
    }
    Ok((resolved, reached > 0))
}

fn read_link(path: &Path, size_hint: i64) -> io::Result<PathBuf> {
    let mut size = usize::try_from(size_hint)
        .unwrap_or(0)
        .saturating_add(1)
        .clamp(super::super::platform::PATH_WORKSPACE, 1 << 20);
    loop {
        match rustix::fs::readlink(path, Vec::with_capacity(size)) {
            Ok(target) => {
                return Ok(PathBuf::from(OsString::from_vec(target.into_bytes())));
            }
            // Node returns ENOBUFS instead of truncating when the target exceeds the buffer.
            Err(Errno::NOBUFS) => {
                if size >= 1 << 20 {
                    return Err(Errno::NAMETOOLONG.into());
                }
                size = size.saturating_mul(2);
            }
            Err(error) => return Err(error.into()),
        }
    }
}

fn prepend(pending: &mut VecDeque<Part>, path: &Path) {
    // Components drop a trailing `/` or `/.`, which `realpath` refuses after
    // a file.
    let bytes = path.as_os_str().as_bytes();
    if bytes.ends_with(b"/") || bytes.ends_with(b"/.") {
        pending.push_front(Part::Directory);
    }
    for part in path.components().rev() {
        pending.push_front(match part {
            Component::Prefix(_) | Component::RootDir => Part::Root,
            Component::CurDir => continue,
            Component::ParentDir => Part::Parent,
            Component::Normal(name) => Part::Name(name.to_owned()),
        });
    }
}
