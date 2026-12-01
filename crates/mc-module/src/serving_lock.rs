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
//! The lock is a file of its own beside `context.db`; the shared and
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
    _file: File,
}

/// The serving lock's file for the store pair whose `context.db` is at
/// `context_db`.
pub fn path(context_db: &Path) -> PathBuf {
    let mut name = context_db.as_os_str().to_owned();
    name.push(".serving.lock");
    PathBuf::from(name)
}

/// Take the serving lock for `context_db`, waiting up to `bound` while
/// another process holds it (logging once, with that process's pid when
/// the file names one). `Err` names the lock and the holder when the bound
/// passes.
pub async fn acquire(context_db: &Path, bound: Duration) -> Result<ServingLock, String> {
    let path = path(context_db);
    let mut file = open(&path)?;
    let started = tokio::time::Instant::now();
    let mut logged = false;
    loop {
        match file.try_lock() {
            Ok(()) => {
                // Record this process's pid for a process that waits next.
                let _ = file.set_len(0);
                let _ = file.seek(SeekFrom::Start(0));
                let _ = write!(file, "{}", std::process::id());
                let _ = file.flush();
                return Ok(ServingLock { _file: file });
            }
            Err(std::fs::TryLockError::WouldBlock) => {}
            Err(std::fs::TryLockError::Error(error)) => {
                return Err(format!("serving_lock: {}: {error}", path.display()));
            }
        }
        let holder = holder(&mut file);
        if started.elapsed() >= bound {
            return Err(format!(
                "serving_lock_held: {} is held by {}; another ck-mc serves these stores, so this one does not",
                path.display(),
                holder.map_or_else(|| "another process".to_owned(), |pid| format!("pid {pid}"))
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

/// The pid the holder wrote, when it can be read.
fn holder(file: &mut File) -> Option<String> {
    let mut text = String::new();
    file.seek(SeekFrom::Start(0)).ok()?;
    file.read_to_string(&mut text).ok()?;
    let pid = text.trim();
    (!pid.is_empty() && pid.bytes().all(|byte| byte.is_ascii_digit())).then(|| pid.to_owned())
}

#[cfg(test)]
#[path = "serving_lock_tests.rs"]
mod tests;
