//! Disposable reader input and whole-file evidence for keeper sessions.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, Metadata};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use cortexkit_paths::{env_absolute_path, EnvSource, SystemEnv};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::lines::{collides, relative, split_ref, Line};
use crate::dreamer::checkout::run_git_bytes;
use crate::dreamer::git_path::git_compatible;

const MAX_FILE_BYTES: u64 = 4 * 1024 * 1024;

pub(crate) struct Mirror {
    root: PathBuf,
    shown: Vec<Line>,
    files: BTreeMap<String, BTreeSet<PathBuf>>,
}

impl Mirror {
    /// The caller serializes refreshes with every session that uses this
    /// project's reader root. Benchmark runs can supply pinned worktrees.
    pub(crate) fn refresh(project: &str, shown: &[Line]) -> Result<Self, String> {
        // A test never writes into the person's cache folder (the Windows CI
        // home audit fails on any folder a test leaves in the profile), so
        // tests that run a whole keeper pass mirror into the temp folder.
        let cache = if cfg!(any(test, feature = "test-support")) {
            crate::dreamer::git_path::canonicalize_for_git(&std::env::temp_dir())
                .map_err(|error| format!("the temp folder: {error}"))?
                .join("mc-keeper-mirror-tests")
        } else {
            platform_cache(&SystemEnv, std::env::home_dir)
                .ok_or("could not find the platform cache folder")?
        };
        Self::refresh_under(&cache, project, shown)
    }

    pub(super) fn refresh_under(
        cache: &Path,
        project: &str,
        shown: &[Line],
    ) -> Result<Self, String> {
        let root = project_root(cache, project)?;
        fs::create_dir_all(cache).map_err(|error| at(cache, error))?;
        for parent in [
            cache.join("magic-context"),
            cache.join("magic-context").join("keeper"),
        ] {
            ensure_directory(&parent).map_err(|error| at(&parent, error))?;
        }
        Self::refresh_at(&root, shown)
    }

    fn refresh_at(root: &Path, shown: &[Line]) -> Result<Self, String> {
        let mut layout = Layout::default();
        for (index, line) in shown.iter().enumerate() {
            let path = Path::new(&line.name);
            if !relative(path)
                || line
                    .name
                    .split('/')
                    .any(|part| matches!(part, "" | "." | ".."))
                || (cfg!(windows) && line.name.contains('\\'))
                || shown[..index]
                    .iter()
                    .any(|other| collides(&other.name, &line.name))
            {
                return Err(format!(
                    "invalid or overlapping keeper line {:?}",
                    line.name
                ));
            }
            layout.keep_subtrees.insert(path.to_owned());
            layout.keep_parents(path);
        }
        ensure_directory(root).map_err(|error| at(root, error))?;
        layout.prune(root).map_err(|error| at(root, error))?;
        let mut files = BTreeMap::new();
        for line in shown {
            let target = root.join(&line.name);
            ensure_below(root, Path::new(&line.name)).map_err(|error| at(&target, error))?;
            files.insert(line.name.clone(), refresh_line(&target, &line.worktree)?);
        }
        Ok(Self {
            root: root.to_owned(),
            shown: shown.to_vec(),
            files,
        })
    }

    pub(crate) fn root(&self) -> &Path {
        &self.root
    }

    /// `current` comes from a fresh `Refs` lookup, or the benchmark's fixed
    /// worktrees.
    /// The live checkout must still hold a regular file, but the bytes the
    /// keeper saw came from the mirror, not this new version of the checkout.
    pub(crate) fn watch(&self, current: &[Line], reference: &str) -> Result<WatchedFile, String> {
        let refuse = |reason: &str| format!("file ref {reference:?}: {reason}");
        let (shown, path) = split_ref(&self.shown, reference)
            .ok_or_else(|| refuse("expected a shown line and a relative file path"))?;
        if !self
            .files
            .get(&shown.name)
            .is_some_and(|files| files.contains(path))
        {
            return Err(refuse("not in the keeper mirror"));
        }
        let line = find_line(current, &shown.name).ok_or_else(|| refuse("line has no worktree"))?;
        if regular_file(&line.worktree, path)
            .map_err(|error| refuse(&error.to_string()))?
            .is_none()
        {
            return Err(refuse("worktree path is missing or is not a regular file"));
        }
        let bytes = read_small(&self.root, &Path::new(&line.name).join(path))
            .map_err(|error| refuse(&error.to_string()))?
            .ok_or_else(|| refuse("not in the keeper mirror"))?;
        Ok(WatchedFile {
            line: line.name.clone(),
            path: path.to_owned(),
            sha256: hash(&bytes),
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WatchedFile {
    pub(crate) line: String,
    pub(crate) path: PathBuf,
    pub(crate) sha256: String,
}

impl WatchedFile {
    #[cfg(feature = "test-support")]
    pub fn for_test(line: &str, path: &str, sha256: String) -> Self {
        Self {
            line: line.into(),
            path: path.into(),
            sha256,
        }
    }

    /// Missing lines and files, links, and files over the size cap all count
    /// as changes. The caller treats a failed project lookup as no lines.
    pub fn unchanged(&self, current: &[Line]) -> bool {
        #[cfg(any(test, feature = "test-support"))]
        before_check();
        relative(&self.path)
            && find_line(current, &self.line)
                .and_then(|line| read_small(&line.worktree, &self.path).ok().flatten())
                .is_some_and(|bytes| hash(&bytes) == self.sha256)
    }
}

#[cfg(any(test, feature = "test-support"))]
thread_local! {
    /// What a test does each time this thread is about to check a watched
    /// file: whatever another part of the module could do at that moment.
    pub static BEFORE_CHECK: std::cell::RefCell<Option<Box<dyn FnMut()>>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(any(test, feature = "test-support"))]
fn before_check() {
    // Taken out while it runs, so it may check files itself.
    if let Some(mut act) = BEFORE_CHECK.take() {
        act();
        BEFORE_CHECK.set(Some(act));
    }
}

fn find_line<'a>(lines: &'a [Line], name: &str) -> Option<&'a Line> {
    lines.iter().find(|line| line.name == name)
}

fn hash(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn platform_cache(env: &impl EnvSource, home: impl FnOnce() -> Option<PathBuf>) -> Option<PathBuf> {
    if cfg!(target_os = "macos") {
        home().map(|home| home.join("Library/Caches"))
    } else if cfg!(windows) {
        env_absolute_path(env, "LOCALAPPDATA").ok().flatten()
    } else {
        env_absolute_path(env, "XDG_CACHE_HOME")
            .ok()
            .flatten()
            .or_else(|| home().map(|home| home.join(".cache")))
    }
}

fn project_root(cache: &Path, project: &str) -> Result<PathBuf, String> {
    let path = Path::new(project);
    if !cache.is_absolute() || !relative(path) || path.file_name() != Some(path.as_os_str()) {
        return Err("expected an absolute cache and a single project directory name".into());
    }
    // One component per join: a "/" inside a component stays in the path text on
    // Windows, and the keeper compares that text with the scope's normalized workdir.
    Ok(cache.join("magic-context").join("keeper").join(project))
}

fn at(path: &Path, error: impl std::fmt::Display) -> String {
    format!("{}: {error}", path.display())
}

fn refresh_line(target: &Path, worktree: &Path) -> Result<BTreeSet<PathBuf>, String> {
    let listed = run_git_bytes(
        &git_compatible(worktree),
        &["ls-files", "--recurse-submodules", "-z"],
    )
    .map_err(|error| at(worktree, error))?;
    let mut layout = Layout::default();
    for path in listed
        .split(|byte| *byte == 0)
        .filter(|path| !path.is_empty())
    {
        let path = git_path(path).map_err(|error| at(worktree, error))?;
        if !relative(path) {
            return Err(at(path, "git listed an invalid relative path"));
        }
        layout.keep_parents(path);
        layout.files.insert(path.to_owned());
    }
    // Drop old names before writing new ones, including case-only renames on
    // filesystems where the new name would otherwise open the old file.
    layout.prune(target).map_err(|error| at(target, error))?;
    let mut copied = Layout::default();
    for path in &layout.files {
        let bytes = read_small(worktree, path).map_err(|error| at(&worktree.join(path), error))?;
        if let Some(bytes) = bytes {
            copy_if_changed(target, path, &bytes).map_err(|error| at(&target.join(path), error))?;
            copied.keep_parents(path);
            copied.files.insert(path.clone());
        }
    }
    if copied.files.len() != layout.files.len() {
        // A path can still be in the index after it disappears or stops being
        // a regular file. Only paths we could copy belong in the reader root.
        copied.prune(target).map_err(|error| at(target, error))?;
    }
    Ok(copied.files)
}

#[cfg(unix)]
fn git_path(bytes: &[u8]) -> Result<&Path, std::str::Utf8Error> {
    use std::os::unix::ffi::OsStrExt;
    Ok(Path::new(std::ffi::OsStr::from_bytes(bytes)))
}

#[cfg(not(unix))]
fn git_path(bytes: &[u8]) -> Result<&Path, std::str::Utf8Error> {
    std::str::from_utf8(bytes).map(Path::new)
}

#[derive(Default)]
struct Layout {
    dirs: BTreeSet<PathBuf>,
    files: BTreeSet<PathBuf>,
    // Pruning the project root leaves each shown line's contents for its own
    // refresh. Branch-name folders shared by several lines are walked.
    keep_subtrees: BTreeSet<PathBuf>,
}

impl Layout {
    fn keep_parents(&mut self, path: &Path) {
        self.dirs
            .extend(path.ancestors().skip(1).map(Path::to_owned));
    }

    fn prune(&self, root: &Path) -> io::Result<()> {
        self.prune_below(root, Path::new(""))
    }

    fn prune_below(&self, root: &Path, relative: &Path) -> io::Result<()> {
        for entry in fs::read_dir(root.join(relative))? {
            let entry = entry?;
            let path = relative.join(entry.file_name());
            let metadata = entry.metadata()?;
            if !is_link(&metadata) {
                if metadata.is_dir() {
                    if self.keep_subtrees.contains(&path) {
                        continue;
                    }
                    if self.dirs.contains(&path) {
                        self.prune_below(root, &path)?;
                        continue;
                    }
                } else if metadata.is_file() && self.files.contains(&path) {
                    continue;
                }
            }
            remove(&entry.path(), &metadata)?;
        }
        Ok(())
    }
}

fn copy_if_changed(root: &Path, path: &Path, bytes: &[u8]) -> io::Result<()> {
    if read_small(root, path)?.is_some_and(|present| present == bytes) {
        return Ok(());
    }
    let folder = path.parent().expect("relative file has a parent");
    ensure_below(root, folder)?;
    let target = root.join(path);
    if let Some(metadata) = allow_absent(target.symlink_metadata())? {
        if !metadata.is_file() || is_link(&metadata) {
            remove(&target, &metadata)?;
        }
    }
    // Rename a new private file into place rather than writing through an
    // existing cache entry, which could be a hard link to another file.
    let mut temp = tempfile::NamedTempFile::new_in(root.join(folder))?;
    temp.write_all(bytes)?;
    temp.persist(target).map_err(|error| error.error)?;
    Ok(())
}

fn ensure_below(root: &Path, relative: &Path) -> io::Result<()> {
    let mut folder = root.to_owned();
    for part in relative {
        folder.push(part);
        if let Some(metadata) = allow_absent(folder.symlink_metadata())? {
            if !metadata.is_dir() || is_link(&metadata) {
                remove(&folder, &metadata)?;
            }
        }
        ensure_directory(&folder)?;
    }
    Ok(())
}

fn ensure_directory(path: &Path) -> io::Result<()> {
    if let Some(metadata) = allow_absent(path.symlink_metadata())? {
        return if metadata.is_dir() && !is_link(&metadata) {
            Ok(())
        } else {
            Err(io::Error::other(
                "keeper cache directory is not a real directory",
            ))
        };
    }
    #[cfg(unix)]
    let builder = {
        use std::os::unix::fs::DirBuilderExt;
        let mut builder = fs::DirBuilder::new();
        builder.mode(0o700);
        builder
    };
    #[cfg(not(unix))]
    let builder = fs::DirBuilder::new();
    match builder.create(path) {
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => ensure_directory(path),
        result => result,
    }
}

fn remove(path: &Path, metadata: &Metadata) -> io::Result<()> {
    #[cfg(windows)]
    if is_link(metadata) {
        use std::os::windows::fs::MetadataExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_DIRECTORY;
        if metadata.file_attributes() & FILE_ATTRIBUTE_DIRECTORY != 0 {
            return fs::remove_dir(path);
        }
    }
    if metadata.is_dir() && !is_link(metadata) {
        fs::remove_dir_all(path)
    } else {
        fs::remove_file(path)
    }
}

#[cfg(not(windows))]
fn is_link(metadata: &Metadata) -> bool {
    metadata.is_symlink()
}

#[cfg(windows)]
fn is_link(metadata: &Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
    metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
}

fn allow_absent<T>(result: io::Result<T>) -> io::Result<Option<T>> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

fn read_small(root: &Path, path: &Path) -> io::Result<Option<Vec<u8>>> {
    let Some(file) = regular_file(root, path)? else {
        return Ok(None);
    };
    if file.metadata()?.len() > MAX_FILE_BYTES {
        return Ok(None);
    }
    let mut bytes = Vec::new();
    file.take(MAX_FILE_BYTES + 1).read_to_end(&mut bytes)?;
    Ok((bytes.len() as u64 <= MAX_FILE_BYTES).then_some(bytes))
}

#[cfg(unix)]
fn regular_file(root: &Path, path: &Path) -> io::Result<Option<File>> {
    use nix::errno::Errno;
    use nix::fcntl::{open, openat, AtFlags, OFlag};
    use nix::sys::stat::{fstatat, Mode, SFlag};

    fn existing<T>(result: Result<T, Errno>) -> io::Result<Option<T>> {
        match result {
            Ok(value) => Ok(Some(value)),
            Err(Errno::ENOENT | Errno::ENOTDIR | Errno::ELOOP) => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    let read = OFlag::O_RDONLY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC | OFlag::O_NONBLOCK;
    let directory = read | OFlag::O_DIRECTORY;
    let Some(mut parent) = existing(open(root, directory, Mode::empty()))? else {
        return Ok(None);
    };
    // Walk from open directory handles, so replacing a parent with a link
    // between lookup and open cannot redirect a read outside the checkout.
    for part in path.parent().expect("relative file has a parent") {
        let Some(child) = existing(openat(&parent, part, directory, Mode::empty()))? else {
            return Ok(None);
        };
        parent = child;
    }
    let name = path.file_name().expect("relative file has a name");
    let Some(stat) = existing(fstatat(&parent, name, AtFlags::AT_SYMLINK_NOFOLLOW))? else {
        return Ok(None);
    };
    if SFlag::from_bits_truncate(stat.st_mode) & SFlag::S_IFMT != SFlag::S_IFREG {
        return Ok(None);
    }
    let Some(fd) = existing(openat(&parent, name, read, Mode::empty()))? else {
        return Ok(None);
    };
    let file = File::from(fd);
    Ok(file.metadata()?.is_file().then_some(file))
}

#[cfg(windows)]
fn regular_file(root: &Path, path: &Path) -> io::Result<Option<File>> {
    use std::fs::OpenOptions;
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES,
        FILE_SHARE_READ, FILE_SHARE_WRITE,
    };

    let folder = path.parent().expect("relative file has a parent");
    // Omit share-delete on parent handles so a directory cannot be replaced
    // while resolving a child, and refuse links and junctions on the way.
    let parents = folder.ancestors().collect::<Vec<_>>();
    let mut guards = Vec::with_capacity(parents.len());
    for parent in parents.into_iter().rev() {
        let full = if parent.as_os_str().is_empty() {
            root.to_owned()
        } else {
            root.join(parent)
        };
        let Some(handle) = allow_absent(
            OpenOptions::new()
                .access_mode(FILE_READ_ATTRIBUTES)
                .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
                .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
                .open(full),
        )?
        else {
            return Ok(None);
        };
        let meta = handle.metadata()?;
        if !meta.is_dir() || is_link(&meta) {
            return Ok(None);
        }
        guards.push(handle);
    }
    let full = root.join(path);
    let Some(meta) = allow_absent(full.symlink_metadata())? else {
        return Ok(None);
    };
    if !meta.is_file() || is_link(&meta) {
        return Ok(None);
    }
    let Some(file) = allow_absent(
        OpenOptions::new()
            .read(true)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(full),
    )?
    else {
        return Ok(None);
    };
    Ok(crate::windows_file::information(&file)?
        .is_regular()
        .then_some(file))
}

#[cfg(test)]
#[path = "mirror_tests.rs"]
mod tests;
