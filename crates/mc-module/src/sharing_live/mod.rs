//! Runs the small-hub engine after a store has changed over.

// The change-over owns activation. Keep this task unreferenced until it can
// hand over a converted store and a login for the new streams.
#![allow(dead_code)]

mod checkpoint;
mod export;
mod login;
pub(crate) mod report;
mod runner;
mod schedule;
mod session;
#[cfg(test)]
mod tests;
mod timed_store;
mod vault;
mod wakes;

use std::{io, sync::Arc, thread};

use mc_db::shared_store::{SqliteStore, TableProjection};
use tokio::{
    runtime::Handle,
    sync::{oneshot, watch},
};

use crate::{
    context_db::ContextDb,
    entorhinal_changes::{self, MarkerTask, WatchState},
    replica::{
        epochs::{EntorhinalEpochs, EPOCH_MARKER},
        hub_gate::HubGate,
        join_history::EntorhinalJoinHistory,
        join_status::EntorhinalJoinStatus,
        live::{registry_marker_with, STOP_WAIT},
        move_status::EntorhinalStatus,
        publish::project_may_share,
        seal::Claustrum,
        sharing::Sharing,
        wire,
    },
};

use checkpoint::Checkpoint;
use export::Export;
use login::{NatsLogin, UnavailableLogin};
use report::Health;
use runner::{Clock, Live};
use vault::VaultSeal;
use wakes::{Marker, Wakes};

pub(crate) struct SharingTask {
    stop: watch::Sender<bool>,
    thread: Option<thread::JoinHandle<()>>,
    stopped: oneshot::Receiver<()>,
    markers: Vec<MarkerTask>,
    project_marks: Marker,
    pub(crate) health: Arc<Health>,
    checkpoint: Arc<Checkpoint>,
}

impl SharingTask {
    pub(crate) async fn stop(mut self) {
        self.markers.clear();
        self.checkpoint.stop();
        self.stop.send_replace(true);
        if tokio::time::timeout(STOP_WAIT, &mut self.stopped)
            .await
            .is_ok()
        {
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
        } else {
            tracing::warn!("ck-mc: shared memories: the sharing thread did not stop in time");
        }
    }

    pub(crate) fn project_marks_changed(&self) {
        self.project_marks.notify_one();
    }
}

impl Drop for SharingTask {
    fn drop(&mut self) {
        self.checkpoint.stop();
        self.stop.send_replace(true);
    }
}

/// The change-over calls this after conversion and after stopping the old
/// replica. The current module startup does not activate the new engine.
pub(crate) fn start(
    runtime: Handle,
    db: Arc<ContextDb>,
    computer_id: String,
    consumer: crate::transport::SharedConsumer,
    bus: Arc<crate::bus::Bus>,
    sharing: Arc<Sharing>,
) -> io::Result<SharingTask> {
    let gate = Arc::new(HubGate::with_join(
        Arc::new(EntorhinalStatus::new(consumer.clone())),
        Arc::new(EntorhinalJoinStatus(consumer.clone())),
        Arc::new(EntorhinalJoinHistory(consumer.clone())),
        db.clone(),
    ));
    let local = db.replica_wake();
    let key = Marker::new();
    let registry = Marker::new();
    let health = Arc::new(Health::default());
    let (stop, stop_rx) = watch::channel(false);
    let seal = VaultSeal::new(Claustrum::over(consumer.clone()));
    let epochs = EntorhinalEpochs::over(consumer);
    let login = NatsLogin {
        login: Arc::new(UnavailableLogin::default()),
        runtime: runtime.clone(),
    };
    let key_wake = key.clone();
    let registry_wake = registry.clone();
    let eligibility_gate = gate.clone();
    let eligibility: Arc<mc_db::shared_changes::ProjectEligibility> =
        Arc::new(move |conn, project| {
            if wire::subject("memory", Some("project"), project).is_err() {
                return Ok(false);
            }
            project_may_share(conn, &eligibility_gate.old_projects(), project)
        });
    let store_eligibility = eligibility.clone();
    let export = Arc::new(Export::new(db.clone(), eligibility));
    let checkpoint = Arc::new(Checkpoint::default());
    let after_write = checkpoint.clone();
    let store = SqliteStore::new(db.clone())
        .with_winner_hook(TableProjection::new(computer_id))
        .with_display_build(env!("CARGO_PKG_VERSION"))
        .with_write_checkpoint(move |sample| after_write.after_write(sample.work + sample.commit))
        .with_project_eligibility(move |conn, project| store_eligibility(conn, project));
    let live = Live {
        db,
        gate: gate.clone(),
        store,
        seal,
        epochs,
        health: health.clone(),
        sharing,
        wakes: Wakes {
            stop: stop_rx,
            login: None,
            registry,
            key,
            local,
            local_due: None,
        },
        export,
        checkpoint: checkpoint.clone(),
        #[cfg(test)]
        trace: Arc::new(runner::Trace::default()),
    };
    let (thread, stopped) = spawn_owner(live, login, runtime.clone())?;
    let _runtime = runtime.enter();
    let key_marker = entorhinal_changes::spawn_marker(
        bus.clone(),
        Arc::new(WatchState::for_marker(
            "a shared memory waiting for its fleet epoch is read again",
        )),
        EPOCH_MARKER,
        move || key_wake.notify_one(),
    );
    let marks = registry_wake.clone();
    let (marker, state, changed) = registry_marker_with(move || marks.notify_one(), gate);
    let registry_marker = entorhinal_changes::spawn_marker(bus, state, marker, changed);
    Ok(SharingTask {
        stop,
        thread: Some(thread),
        stopped,
        markers: vec![key_marker, registry_marker],
        project_marks: registry_wake,
        health,
        checkpoint,
    })
}

fn spawn_owner(
    live: Live,
    login: impl login::LoginSource,
    runtime: Handle,
) -> io::Result<(thread::JoinHandle<()>, oneshot::Receiver<()>)> {
    let (done, stopped) = oneshot::channel();
    let thread = thread::Builder::new()
        .name("mc-sharing".into())
        .spawn(move || {
            crate::thread_protection::protect_or_abort("shared memories");
            let _done = done;
            // SQLite is synchronous. Only this owned OS thread blocks on the
            // engine; the module runtime continues serving its other tasks.
            runtime.block_on(live.run(login, Clock));
        })?;
    Ok((thread, stopped))
}
