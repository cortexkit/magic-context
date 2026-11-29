use std::fs::{self, File};
use std::io::{self, Write};
use std::os::fd::OwnedFd;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use nix::errno::Errno;
use nix::fcntl::{open, openat, AtFlags, OFlag};
use nix::sys::stat::{fstat, fstatat, mkdirat, FileStat, Mode, SFlag};

use crate::storage_paths::{CONTEXT_DB, SESSION_DB};

const CHILD: OFlag = OFlag::O_CLOEXEC.union(OFlag::O_NOFOLLOW);
const READ: OFlag = CHILD.union(OFlag::O_RDONLY).union(OFlag::O_NONBLOCK);
const READ_DIR: OFlag = READ.union(OFlag::O_DIRECTORY);
const NEW: OFlag = CHILD
    .union(OFlag::O_WRONLY)
    .union(OFlag::O_CREAT)
    .union(OFlag::O_EXCL);
const PRIVATE_DIR: Mode = Mode::S_IRWXU;
const PRIVATE_FILE: Mode = Mode::S_IRUSR.union(Mode::S_IWUSR);

pub(super) struct Paths {
    store: Directory,
    store_files: Vec<(&'static str, FileStat)>,
    output_parent: Directory,
    output_name: PathBuf,
    texts: Option<(Directory, PathBuf, FileStat)>,
    protected: Vec<PathBuf>,
}

impl Paths {
    pub(super) fn check(
        store: &Path,
        output: &Path,
        texts: Option<&Path>,
        roots: Vec<PathBuf>,
    ) -> Result<Self, String> {
        let protected = roots
            .iter()
            .map(|root| resolve_root(root))
            .collect::<Result<Vec<_>, _>>()?;
        let (output_parent, output_name) = Directory::parent_of(output, &protected)?;
        let output_path = output_parent.path.join(&output_name);
        match fstatat(
            &output_parent.fd,
            &output_name,
            AtFlags::AT_SYMLINK_NOFOLLOW,
        ) {
            Ok(_) => return Err(format!("{}: output already exists", output_path.display())),
            Err(Errno::ENOENT) => (),
            Err(error) => return Err(at(&output_path, error)),
        }
        let store = Directory::open(store, &protected)?;
        let mut store_files = Vec::new();
        for names in [
            [
                CONTEXT_DB,
                "context.db-wal",
                "context.db-shm",
                "context.db-journal",
            ],
            [
                SESSION_DB,
                "sessions.db-wal",
                "sessions.db-shm",
                "sessions.db-journal",
            ],
        ] {
            for name in names {
                match store.check_file(Path::new(name), &protected)? {
                    Some(stat) => store_files.push((name, stat)),
                    None if name == CONTEXT_DB => {
                        return Err(at(&store.path.join(name), Errno::ENOENT))
                    }
                    None => (),
                }
            }
        }
        let texts = texts
            .map(|path| {
                let (parent, name) = Directory::parent_of(path, &protected)?;
                let stat = parent
                    .check_file(&name, &protected)?
                    .ok_or_else(|| at(&parent.path.join(&name), Errno::ENOENT))?;
                Ok::<_, String>((parent, name, stat))
            })
            .transpose()?;
        Ok(Self {
            store,
            store_files,
            output_parent,
            output_name,
            texts,
            protected,
        })
    }

    pub(super) fn create_output(&self) -> Result<Directory, String> {
        self.output_parent.create_child(&self.output_name)
    }

    pub(super) fn copy_store(&self) -> Result<Scratch, String> {
        let scratch = Scratch::new(&self.protected)?;
        for (name, stat) in &self.store_files {
            let name = Path::new(name);
            let mut source = self.store.open_file(name, stat)?;
            let mut dest = scratch.0.new_file(name)?;
            io::copy(&mut source, &mut dest)
                .map_err(|error| at(&self.store.path.join(name), error))?;
        }
        Ok(scratch)
    }

    pub(super) fn open_texts(&self) -> Result<Option<File>, String> {
        self.texts
            .as_ref()
            .map(|(parent, name, stat)| parent.open_file(name, stat))
            .transpose()
    }
}

pub(super) struct Directory {
    pub(super) path: PathBuf,
    fd: OwnedFd,
}

impl Directory {
    fn parent_of(path: &Path, protected: &[PathBuf]) -> Result<(Self, PathBuf), String> {
        let name = path
            .file_name()
            .ok_or_else(|| at(path, "expected a file or directory name"))?;
        let parent = path.parent().expect("path with a file name has a parent");
        let parent = Self::open(parent, protected)?;
        outside(&parent.path.join(name), protected)?;
        Ok((parent, name.into()))
    }

    // Open directories relative to the validated parent descriptor. Checking a
    // canonical string and reopening it by name would follow a replacement link.
    fn open(path: &Path, protected: &[PathBuf]) -> Result<Self, String> {
        let path = if path.is_absolute() {
            path.to_owned()
        } else {
            std::env::current_dir()
                .map_err(|error| at(path, error))?
                .join(path)
        };
        let mut resolved = PathBuf::from("/");
        outside(&resolved, protected)?;
        let mut fds =
            vec![open(resolved.as_path(), READ_DIR, Mode::empty()).map_err(|e| at(&resolved, e))?];
        for component in path.components() {
            match component {
                Component::Normal(name) => {
                    resolved.push(name);
                    outside(&resolved, protected)?;
                    let parent = fds.last().expect("root descriptor is retained");
                    let fd =
                        openat(parent, name, READ_DIR, Mode::empty()).map_err(
                            |error| match fstatat(parent, name, AtFlags::AT_SYMLINK_NOFOLLOW) {
                                Ok(stat) if kind(&stat) == SFlag::S_IFLNK => {
                                    at(&resolved, "symbolic link refused")
                                }
                                _ => at(&resolved, error),
                            },
                        )?;
                    fds.push(fd);
                }
                Component::ParentDir if fds.len() > 1 => {
                    fds.pop();
                    resolved.pop();
                }
                _ => (),
            }
        }
        Ok(Self {
            path: resolved,
            fd: fds.pop().expect("root descriptor is retained"),
        })
    }

    fn check_file(&self, name: &Path, protected: &[PathBuf]) -> Result<Option<FileStat>, String> {
        let path = self.path.join(name);
        outside(&path, protected)?;
        match fstatat(&self.fd, name, AtFlags::AT_SYMLINK_NOFOLLOW) {
            Ok(stat) if kind(&stat) == SFlag::S_IFLNK => Err(at(&path, "symbolic link refused")),
            Ok(stat) if kind(&stat) != SFlag::S_IFREG => Err(at(&path, "expected a regular file")),
            Ok(stat) if stat.st_nlink != 1 => Err(at(&path, "hard link refused")),
            Ok(stat) => Ok(Some(stat)),
            Err(Errno::ENOENT) => Ok(None),
            Err(error) => Err(at(&path, error)),
        }
    }

    fn open_file(&self, name: &Path, seen: &FileStat) -> Result<File, String> {
        let path = self.path.join(name);
        let fd = openat(&self.fd, name, READ, Mode::empty()).map_err(|error| at(&path, error))?;
        let actual = fstat(&fd).map_err(|error| at(&path, error))?;
        if kind(&actual) != SFlag::S_IFREG
            || actual.st_nlink != 1
            || (actual.st_dev, actual.st_ino) != (seen.st_dev, seen.st_ino)
        {
            return Err(at(&path, "file changed after the safety check"));
        }
        Ok(fd.into())
    }

    pub(super) fn create_child(&self, name: &Path) -> Result<Self, String> {
        let path = self.path.join(name);
        mkdirat(&self.fd, name, PRIVATE_DIR).map_err(|error| at(&path, error))?;
        self.open_child(name, path)
    }

    fn open_child(&self, name: &Path, path: PathBuf) -> Result<Self, String> {
        let fd =
            openat(&self.fd, name, READ_DIR, Mode::empty()).map_err(|error| at(&path, error))?;
        Ok(Self { path, fd })
    }

    fn new_file(&self, name: &Path) -> Result<File, String> {
        openat(&self.fd, name, NEW, PRIVATE_FILE)
            .map(File::from)
            .map_err(|error| at(&self.path.join(name), error))
    }

    pub(super) fn write(&self, name: &str, bytes: &[u8]) -> Result<(), String> {
        self.new_file(Path::new(name))?
            .write_all(bytes)
            .map_err(|error| at(&self.path.join(name), error))
    }
}

pub(super) struct Scratch(Directory);

impl Scratch {
    fn new(protected: &[PathBuf]) -> Result<Self, String> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        // The system's temp root may itself be a link (for example /var on
        // macOS). The caller did not name it, so a link there is not refused:
        // use its physical path, and check that path like the others.
        let temp = std::env::temp_dir();
        let temp = temp.canonicalize().map_err(|error| at(&temp, error))?;
        let base = Directory::open(&temp, protected)?;
        for _ in 0..100 {
            let name = format!(
                "ck-mc-history-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            );
            let name = Path::new(&name);
            let path = base.path.join(name);
            outside(&path, protected)?;
            match mkdirat(&base.fd, name, PRIVATE_DIR) {
                Ok(()) => {
                    return match base.open_child(name, path.clone()) {
                        Ok(dir) => Ok(Self(dir)),
                        Err(error) => {
                            let _ = fs::remove_dir(&path);
                            Err(error)
                        }
                    };
                }
                Err(Errno::EEXIST) => (),
                Err(error) => return Err(at(&path, error)),
            }
        }
        Err(at(&temp, "could not claim a new scratch directory"))
    }

    pub(super) fn path(&self) -> &Path {
        &self.0.path
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0.path);
    }
}

fn resolve_root(path: &Path) -> Result<PathBuf, String> {
    match path.canonicalize() {
        Ok(path) => Ok(path),
        // Most fresh installations have no config dir yet. Protect the
        // not-yet-existing suffix as well, using its nearest existing parent.
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            let parent = path
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or(Path::new("."));
            let name = path.file_name().ok_or_else(|| at(path, error))?;
            Ok(resolve_root(parent)?.join(name))
        }
        Err(error) => Err(at(path, error)),
    }
}

fn outside(path: &Path, protected: &[PathBuf]) -> Result<(), String> {
    if protected.iter().any(|root| path.starts_with(root)) {
        return Err(at(
            path,
            "path is inside a protected live data or config folder",
        ));
    }
    Ok(())
}

fn kind(stat: &FileStat) -> SFlag {
    SFlag::from_bits_truncate(stat.st_mode) & SFlag::S_IFMT
}

fn at(path: &Path, message: impl std::fmt::Display) -> String {
    format!("{}: {message}", path.display())
}
