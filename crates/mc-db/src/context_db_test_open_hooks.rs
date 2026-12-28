//! Connection tracing registered for a rehearsal's exact store path.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use rusqlite::Connection;

type OpenHook = fn(Connection, &Path) -> Connection;

static HOOKS: Mutex<BTreeMap<PathBuf, OpenHook>> = Mutex::new(BTreeMap::new());

pub struct Registration(PathBuf);

impl Registration {
    pub fn new(path: &Path, hook: OpenHook) -> Self {
        assert!(HOOKS
            .lock()
            .unwrap()
            .insert(path.to_owned(), hook)
            .is_none());
        Self(path.to_owned())
    }
}

impl Drop for Registration {
    fn drop(&mut self) {
        HOOKS.lock().unwrap().remove(&self.0);
    }
}

pub(super) fn attach_on_open(connection: Connection, path: &Path) -> Connection {
    let hook = HOOKS.lock().unwrap().get(path).copied();
    match hook {
        Some(hook) => hook(connection, path),
        None => connection,
    }
}

#[cfg(test)]
#[test]
fn a_hook_runs_for_its_own_store_until_its_registration_ends() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    static OPENED: AtomicUsize = AtomicUsize::new(0);
    fn count(connection: Connection, _: &Path) -> Connection {
        OPENED.fetch_add(1, Ordering::Relaxed);
        connection
    }

    let folder = tempfile::tempdir().unwrap();
    let (traced, other) = (folder.path().join("mc.db"), folder.path().join("other.db"));
    for path in [&traced, &other] {
        drop(super::ContextDb::create_for_tests(path).unwrap());
    }
    let registration = Registration::new(&traced, count);
    drop(super::ContextDb::open(&other).unwrap());
    assert_eq!(OPENED.load(Ordering::Relaxed), 0);
    drop(super::ContextDb::open(&traced).unwrap());
    let opened = OPENED.load(Ordering::Relaxed);
    assert!(opened > 0);
    drop(registration);
    drop(super::ContextDb::open(&traced).unwrap());
    assert_eq!(OPENED.load(Ordering::Relaxed), opened);
}
