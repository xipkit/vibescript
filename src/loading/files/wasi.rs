use rustix::{
    fd::OwnedFd,
    fs::{AtFlags, FileType, Mode, OFlags},
    io::Errno,
};
use std::{
    ffi::OsStr,
    fs::File,
    io,
    path::{Path, PathBuf},
};

mod root;

#[derive(Debug)]
pub(super) struct Dir(OwnedFd);

impl Dir {
    pub(super) fn symlink_metadata(&self, name: &OsStr) -> io::Result<Metadata> {
        // Wasmtime rejects names that are not UTF-8, which no file there can
        // have. Report them missing, as native targets and Node do, so a
        // search continues with the next root.
        let stat =
            rustix::fs::statat(&self.0, name, AtFlags::SYMLINK_NOFOLLOW).map_err(|error| {
                if error == Errno::ILSEQ {
                    Errno::NOENT
                } else {
                    error
                }
            })?;
        Ok(Metadata(FileType::from_raw_mode(stat.st_mode)))
    }

    pub(super) fn read_link_contents(&self, name: &OsStr) -> io::Result<PathBuf> {
        // The caller reserves twice PATH_WORKSPACE before following a link.
        // Keep reads bounded even when a WASI host accepts unusually long targets.
        let mut target = vec![0; super::platform::PATH_WORKSPACE];
        let count = rustix::fs::readlinkat_raw(&self.0, name, &mut target[..])?;
        if count == target.len() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "module symlink target is too long",
            ));
        }
        target.truncate(count);
        link_path(target)
    }

    pub(super) fn open_dir_nofollow(&self, name: &OsStr) -> io::Result<Self> {
        rustix::fs::openat(
            &self.0,
            name,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW,
            Mode::empty(),
        )
        .map(Self)
        .map_err(Into::into)
    }

    pub(super) fn open_file(&self, name: &OsStr) -> io::Result<File> {
        // Rust 1.88's Preview 2 adapter can return zero bytes on the first
        // nonblocking read of a regular file, indistinguishable from EOF.
        let flags = OFlags::RDONLY | OFlags::NOFOLLOW;
        #[cfg(target_env = "p1")]
        let flags = flags | OFlags::NONBLOCK;
        rustix::fs::openat(&self.0, name, flags, Mode::empty())
            .map(File::from)
            .map_err(Into::into)
    }

    pub(super) fn entries(&self) -> io::Result<ReadDir> {
        // Dir::read_from reopens "." with F_GETFL flags. Node 26 returns
        // 0x8000, which wasi-libc interprets as O_TRUNC on the new open.
        let directory = self.open_dir_nofollow(OsStr::new("."))?;
        Ok(ReadDir(rustix::fs::Dir::new(directory.0)?))
    }
}

#[derive(Clone, Copy)]
pub(super) struct Metadata(FileType);

impl Metadata {
    pub(super) fn file_type(&self) -> Self {
        *self
    }
    pub(super) fn is_symlink(&self) -> bool {
        self.0 == FileType::Symlink
    }
    pub(super) fn is_dir(&self) -> bool {
        self.0 == FileType::Directory
    }
    pub(super) fn is_file(&self) -> bool {
        self.0 == FileType::RegularFile
    }
}

pub(super) struct ReadDir(rustix::fs::Dir);

impl Iterator for ReadDir {
    type Item = io::Result<rustix::fs::DirEntry>;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            let entry = self.0.next()?;
            // Match std::fs::ReadDir even when the WASI host includes dots.
            if entry
                .as_ref()
                .is_ok_and(|entry| matches!(entry.file_name().to_bytes(), b"." | b".."))
            {
                continue;
            }
            return Some(entry.map_err(Into::into));
        }
    }
}

fn link_path(bytes: Vec<u8>) -> io::Result<PathBuf> {
    #[cfg(target_env = "p1")]
    {
        use std::{ffi::OsString, os::wasi::ffi::OsStringExt};
        Ok(PathBuf::from(OsString::from_vec(bytes)))
    }
    #[cfg(target_env = "p2")]
    {
        let target = String::from_utf8(bytes)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        Ok(PathBuf::from(target))
    }
}

pub(super) fn open_root(path: &Path) -> io::Result<(Dir, PathBuf)> {
    root::open(path)
}

pub(super) fn canonicalize(path: &Path) -> io::Result<PathBuf> {
    root::canonicalize(path)
}
