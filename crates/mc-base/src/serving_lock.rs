//! The serving lock: one module process serves a store pair at a time.
//!
//! A retire decides whether a chat is wholly a retired agent's and then
//! deletes it, holding the chat id in this process's memory meanwhile
//! ([`crate::agent_data::gate`]). A second process serving the same stores
//! has a hold of its own and could start the chat again between the
//! decision and the delete, so the serving process takes this lock before
//! it opens either store and keeps it for its lifetime. The operating
//! system releases it when the process ends, however it ends, so no stale
//! lock is left to clean up.
//!
//! The lock is a file of its own beside `mc.db`; the shared and
//! exclusive meanings of `sessions.db.lock` (offline tools such as
//! `rekey-runner`) are unchanged. Only serving takes it: the offline
//! commands, the lab, doctor and the print flags do not.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// How long a starting process waits for the serving lock before it gives
/// up. A restart by the daemon stops the old process before it starts the
/// new one; the old process may still spend its drain (30 s by default),
/// its own shutdown work and the daemon's TERM-to-KILL grace before the
/// operating system releases the lock. Sixty seconds covers that with
/// margin and stays inside the two minutes a placement waits for the new
/// build to declare itself.
pub const WAIT_BOUND: Duration = Duration::from_secs(60);

/// How often a waiting process tries the lock again.
const RETRY: Duration = Duration::from_millis(250);

/// The held serving lock; dropping it releases the lock.
#[derive(Debug)]
pub struct ServingLock {
    file: File,
}

impl Drop for ServingLock {
    fn drop(&mut self) {
        // On Unix a forked child can keep the same locked file open until
        // exec, even with close-on-exec set. Unlock now rather than waiting
        // for the last descriptor to close.
        let _ = self.file.unlock();
    }
}

/// The serving lock's file for the store pair whose `mc.db` is at
/// `context_db`, beside the store's real file: a symbolic link to the store,
/// or to a folder on its path, names the same lock as the real path does,
/// so two processes that reach one store by different paths take one lock.
/// The file itself is resolved when it exists, otherwise its folder. A
/// symbolic link whose target does not exist yet (a new store reached
/// through a link) is followed to its target first: the store will be
/// created there, and a process starting on the target's own path must
/// find the same lock.
pub fn path(context_db: &Path) -> Result<PathBuf, String> {
    let real = real_path(context_db, 0)?;
    let mut name = real.into_os_string();
    name.push(".serving.lock");
    Ok(PathBuf::from(name))
}

/// How many symbolic links [`real_path`] follows before giving up.
const MAX_LINKS: usize = 40;

/// The real path of `path`, which need not exist: when it does not, a
/// symbolic link at it is followed to its target, and otherwise its folder
/// is resolved and its name kept.
fn real_path(path: &Path, links: usize) -> Result<PathBuf, String> {
    if let Ok(real) = path.canonicalize() {
        return Ok(real);
    }
    let name = path
        .file_name()
        .ok_or_else(|| format!("serving_lock: {} names no file", path.display()))?;
    let folder = match path.parent() {
        Some(folder) if !folder.as_os_str().is_empty() => folder,
        _ => Path::new("."),
    };
    let folder = folder
        .canonicalize()
        .map_err(|error| format!("serving_lock: {}: {error}", folder.display()))?;
    let at = folder.join(name);
    match std::fs::read_link(&at) {
        Ok(target) if links < MAX_LINKS => real_path(&folder.join(target), links + 1),
        Ok(_) => Err(format!(
            "serving_lock: {}: too many symbolic links",
            path.display()
        )),
        Err(_) => Ok(at),
    }
}

/// Take the serving lock for `context_db`, waiting up to `bound` while
/// another process holds it (logging once, with that process's pid when
/// the file names one). `Err` names the lock and the holder when the bound
/// passes.
pub async fn acquire(context_db: &Path, bound: Duration) -> Result<ServingLock, String> {
    // On a new machine the data folder does not exist yet; the store would
    // create it when it opens, which comes after the lock.
    if let Some(folder) = context_db
        .parent()
        .filter(|folder| !folder.as_os_str().is_empty())
    {
        std::fs::create_dir_all(folder)
            .map_err(|error| format!("serving_lock: {}: {error}", folder.display()))?;
    }
    let path = path(context_db)?;
    let mut file = open(&path)?;
    let started = tokio::time::Instant::now();
    let mut logged = false;
    loop {
        match file.try_lock() {
            Ok(()) if !same_file(&file, &path) => {
                // The file was removed or replaced after it was opened: a
                // lock on it guards nothing another process would see.
                // Open the file at the path again and lock that.
                file = open(&path)?;
                continue;
            }
            Ok(()) => {
                // Record this process's pid for a process that waits next.
                let _ = file.set_len(0);
                let _ = file.seek(SeekFrom::Start(0));
                let _ = write!(file, "{}", std::process::id());
                let _ = file.flush();
                return Ok(ServingLock { file });
            }
            Err(std::fs::TryLockError::WouldBlock) => {}
            Err(std::fs::TryLockError::Error(error)) => {
                return Err(format!("serving_lock: {}: {error}", path.display()));
            }
        }
        let holder = holder(&mut file);
        if started.elapsed() >= bound {
            return Err(held(
                &path,
                holder,
                "it serves these stores, so this one does not; stop that ck-mc to serve them from here",
            ));
        }
        if !logged {
            logged = true;
            tracing::info!(
                lock = %path.display(),
                holder = holder.as_deref().unwrap_or("unknown"),
                bound_s = bound.as_secs(),
                "ck-mc: another ck-mc process holds the serving lock of these stores; waiting for it to end"
            );
        }
        tokio::time::sleep(RETRY).await;
        // Reopen, in case the file was replaced while waiting.
        file = open(&path)?;
    }
}

/// Take the serving lock for `context_db` now, or fail naming its holder:
/// for an offline command that changes the store's schema and must not run
/// under a ck-mc that serves it, which would go on using tables it removed.
pub fn try_acquire(context_db: &Path) -> Result<ServingLock, String> {
    let path = path(context_db)?;
    let mut file = open(&path)?;
    match file.try_lock() {
        Ok(()) => Ok(ServingLock { file }),
        Err(std::fs::TryLockError::WouldBlock) => Err(held(
            &path,
            holder(&mut file),
            "stop the ck-mc that serves these stores first",
        )),
        Err(std::fs::TryLockError::Error(error)) => {
            Err(format!("serving_lock: {}: {error}", path.display()))
        }
    }
}

fn open(path: &Path) -> Result<File, String> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options
        .open(path)
        .map_err(|error| format!("serving_lock: {}: {error}", path.display()))
}

/// Whether the open `file` is still the file at `path`.
fn same_file(file: &File, path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        match (file.metadata(), std::fs::metadata(path)) {
            (Ok(open), Ok(named)) => open.dev() == named.dev() && open.ino() == named.ino(),
            _ => false,
        }
    }
    #[cfg(not(unix))]
    {
        let _ = (file, path);
        true
    }
}

/// The refusal when another process holds the lock at `path`: what to do,
/// with the holder's pid when it could be read. On Windows it never can:
/// the lock covers the file's bytes, so no other process reads them while
/// it is held.
fn held(path: &Path, holder: Option<String>, then: &str) -> String {
    format!(
        "serving_lock_held: {} is held by another ck-mc process{}; {then}",
        path.display(),
        holder.map_or_else(String::new, |pid| format!(" (pid {pid})"))
    )
}

/// The pid the holder wrote, when it can be read.
fn holder(file: &mut File) -> Option<String> {
    let mut text = String::new();
    file.seek(SeekFrom::Start(0)).ok()?;
    file.read_to_string(&mut text).ok()?;
    let pid = text.trim();
    (!pid.is_empty() && pid.bytes().all(|byte| byte.is_ascii_digit())).then(|| pid.to_owned())
}

#[cfg(any(test, feature = "test-support"))]
#[path = "serving_lock_tests.rs"]
pub mod tests;
