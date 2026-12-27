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
