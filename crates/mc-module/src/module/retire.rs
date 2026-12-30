//! Retire rounds and the module host hooks that stop and erase retired agents' chats.

use super::*;

impl<C: RunnerClient + Router + Send + Sync + 'static> Module<C> {
    /// Delete retired agents' chat data ([`crate::retire`]): a round at
    /// start and whenever Entorhinal's agent-identity marker on `bus`
    /// changes. Without `mc.db` nothing runs. Keep the returned handle
    /// until shutdown to keep following the marker.
    pub fn spawn_retire(&self, bus: Arc<crate::bus::Bus>) -> Option<MarkerTask> {
        let retire = self.retire()?;
        tokio::spawn(Arc::clone(&retire).run());
        Some(entorhinal_changes::spawn_marker(
            bus,
            Arc::new(entorhinal_changes::WatchState::for_marker(
                "retired agents' chat data is looked for again",
            )),
            crate::retire::AGENTS_MARKER,
            move || retire.marker_changed(),
        ))
    }

    /// Hold in the move Gate every chat id a retire closed (being deleted
    /// or deleted), so none is served. Read at start, before any request is
    /// served; `Err` when the list can't be read, and then the module must
    /// not serve, since an unread list may name any chat.
    pub fn hold_closed_chats(&self) -> Result<usize, String> {
        self.hold_closed_chats_for_start()
            .map_err(|error| error.to_string())
    }

    pub(crate) fn hold_closed_chats_for_start(
        &self,
    ) -> Result<usize, mc_db::startup_error::StartupError> {
        let Some(db) = self.inner.db.as_deref() else {
            return Ok(0);
        };
        Self::load_closed_chats(db, &self.inner.journal)
    }

    pub(super) fn load_closed_chats(
        db: &ContextDb,
        journal: &crate::agent_data::Journal,
    ) -> Result<usize, mc_db::startup_error::StartupError> {
        use mc_db::startup_error::StoreFile;
        let closed = db
            .with_connection(|conn| crate::retire::rows::closed(conn))
            .map_err(|error| {
                StoreFile::Context.sqlite(error, |error| {
                    format!("the chats a retire closed could not be read: {error}")
                })
            })?;
        let gate = journal.gate();
        for (session, state) in &closed {
            let state = if state == "deleting" {
                crate::agent_data::gate::Retired::Deleting
            } else {
                crate::agent_data::gate::Retired::Deleted
            };
            gate.hold_retired(session, state);
        }
        let project_started = db
            .with_connection(|conn| {
                conn.prepare("SELECT session FROM project_removal_chats WHERE state = 'started'")?
                    .query_map([], |row| row.get::<_, String>(0))?
                    .collect::<rusqlite::Result<Vec<_>>>()
            })
            .map_err(|error| {
                StoreFile::Context.sqlite(error, |error| {
                    format!("the project removal's started chats could not be read: {error}")
                })
            })?;
        for session in &project_started {
            if !gate.try_hold_erasing(session) {
                return Err("a started project removal conflicts with another chat hold".into());
            }
        }
        Ok(closed.len() + project_started.len())
    }

    /// Stop every loaded chat with id `session` whose data a retire may
    /// delete: drop it from memory, stop its worker and wait until the
    /// worker and every summary or filing run it started have ended, and
    /// drop its pending search work.
    fn stop_retired(&self, session: &str) -> crate::retire::Stopped {
        let mut keys: Vec<SessionRef> = self
            .inner
            .workers
            .lock()
            .expect("worker map")
            .keys()
            .filter(|key| key.session == session)
            .cloned()
            .collect();
        keys.extend(
            self.inner
                .set_up
                .lock()
                .expect("setup sessions")
                .keys()
                .filter(|key| key.session == session)
                .cloned(),
        );
        keys.sort_by(|a, b| (&a.runner, &a.harness).cmp(&(&b.runner, &b.harness)));
        keys.dedup();
        let workers: Vec<_> = {
            let map = self.inner.workers.lock().expect("worker map");
            keys.iter()
                .filter_map(|key| match map.get(key) {
                    Some(Slot::Running(worker)) => Some(worker.clone()),
                    _ => None,
                })
                .collect()
        };
        for key in &keys {
            self.drop_session(key, "", Dropped::Retired);
            if let Some(search) = &self.inner.search {
                search.forget(key);
            }
        }
        let runs = Arc::clone(&self.inner.runs);
        let module = self.clone();
        Box::pin(async move {
            for worker in workers {
                worker.closed().await;
            }
            // A summary or filing run keeps its own guard until it ends; its
            // late writes meet the store's fence meanwhile.
            while keys.iter().any(|key| runs.running(key)) {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            // A job that was running when the chat was dropped may have
            // published it to the app reads or queued search work again.
            for key in &keys {
                module.drop_session(key, "", Dropped::Retired);
                if let Some(search) = &module.inner.search {
                    search.forget(key);
                }
            }
        })
    }

    /// What a retire reaches of this module: its background writer, its
    /// `sessions.db`, the move Gate and its workers.
    pub(crate) fn retire_host(&self) -> Option<crate::retire::ModuleHost> {
        let writer = self.inner.search.as_ref()?.context_writer();
        let context_db = self.inner.db.as_ref()?.path.clone();
        let module = self.clone();
        Some(crate::retire::ModuleHost {
            writer,
            context_db,
            store: self.inner.store.clone(),
            gate: Arc::clone(self.inner.journal.gate()),
            stop: Box::new(move |session| module.stop_retired(session)),
            journal: Arc::clone(&self.inner.journal),
            discard: {
                let client = Arc::clone(&self.inner.client);
                Box::new(move |session_ref| {
                    let client = Arc::clone(&client);
                    Box::pin(async move {
                        client
                            .door_call(
                                "session.discard",
                                serde_json::json!({"sessionRef": session_ref}),
                                Duration::from_secs(10),
                            )
                            .await
                    })
                })
            },
        })
    }

    /// The retire over this module's stores and workers.
    pub(crate) fn retire(
        &self,
    ) -> Option<
        Arc<crate::retire::Retire<crate::retire::wire::Entorhinal<C>, crate::retire::ModuleHost>>,
    > {
        let host = self.retire_host()?;
        Some(crate::retire::Retire::new(
            crate::retire::wire::Entorhinal {
                client: Arc::clone(&self.inner.client),
            },
            host,
        ))
    }
}
