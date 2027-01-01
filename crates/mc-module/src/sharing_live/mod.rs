//! Runs the small-hub engine after a store has changed over.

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
use tokio::sync::{oneshot, watch};

use crate::{
    context_db::ContextDb,
    entorhinal_changes::{self, WatchState},
    replica::{
        change_over::Management,
        epochs::{EntorhinalEpochs, EPOCH_MARKER},
        hub_gate::HubGate,
        join_history::EntorhinalJoinHistory,
        join_status::EntorhinalJoinStatus,
        live::{registry_marker_with, retry_after, unless_stopped, Refusal},
        move_status::EntorhinalStatus,
        publish::project_may_share,
        seal::Claustrum,
        sharing::{Sharing, State},
        wire,
    },
};

use checkpoint::Checkpoint;
use export::Export;
use login::LocalLogin;
use report::Health;
use runner::{Clock, Live};
use vault::VaultSeal;
use wakes::{Marker, Wakes};

pub(crate) fn eligibility(gate: Arc<HubGate>) -> Arc<mc_db::shared_changes::ProjectEligibility> {
    Arc::new(move |conn, project| {
        if wire::subject("memory", Some("project"), project).is_err() {
            return Ok(false);
        }
        project_may_share(conn, &gate.old_projects(), project)
    })
}

/// Continue on the same thread that ran legacy draining and conversion.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn run(
    db: Arc<ContextDb>,
    consumer: crate::transport::SharedConsumer,
    bus: Arc<crate::bus::Bus>,
    sharing: Arc<Sharing>,
    rollout_health: Arc<crate::replica::health::Health>,
    mut management: Management,
    old: mc_db::shared_store::change_over::OldStream,
    mut stop: watch::Receiver<bool>,
) {
    let gate = Arc::new(HubGate::with_join(
        Arc::new(EntorhinalStatus::new(consumer.clone())),
        Arc::new(EntorhinalJoinStatus(consumer.clone())),
        Arc::new(EntorhinalJoinHistory(consumer.clone())),
        db.clone(),
    ));
    let local = db.replica_wake();
    let key = Marker::new();
    let registry = Marker::new();
    subscribe_local_registry(&db, registry.clone());
    let health = Arc::new(Health::default());
    health.set_state(State::Unreachable);
    let _ = rollout_health.shared.set(health.clone());
    sharing.attach_live(health.clone());
    let mut store = SqliteStore::new(db.clone());
    let computer_id = loop {
        let Some(answer) = unless_stopped(&mut stop, async {
            management.poll(true, false, 0, &rollout_health).await;
            bus.box_id().await
        })
        .await
        else {
            return;
        };
        match answer {
            Ok(id) => break id,
            Err(error) => {
                health.sample(&mut store, crate::memory_writes::now_ms(), false);
                if unless_stopped(
                    &mut stop,
                    tokio::time::sleep(retry_after(&Refusal::NoBox(error), 0)),
                )
                .await
                .is_none()
                {
                    return;
                }
            }
        }
    };
    let seal = VaultSeal::new(Claustrum::over(consumer.clone()));
    let epochs = EntorhinalEpochs::over(consumer.clone());
    let login = LocalLogin::new(consumer);
    let key_wake = key.clone();
    let registry_wake = registry.clone();
    let eligibility = eligibility(gate.clone());
    let store_eligibility = eligibility.clone();
    let export = Arc::new(Export::new(db.clone(), eligibility));
    let checkpoint = Arc::new(Checkpoint::default());
    let after_write = checkpoint.clone();
    let while_busy = checkpoint.clone();
    let store = store
        .with_winner_hook(TableProjection::new(computer_id))
        .with_display_build(env!("CARGO_PKG_VERSION"))
        .with_write_checkpoint(move |sample| after_write.after_write(sample.work + sample.commit))
        .with_busy_pause(move |delay| while_busy.pause(delay))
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
            stop,
            login: None,
            registry,
            key,
            local,
            local_due: None,
        },
        export,
        checkpoint: checkpoint.clone(),
        rollout: Some(runner::Rollout {
            old,
            management,
            health: rollout_health,
            hub: None,
        }),
        erasures: 0,
        #[cfg(test)]
        trace: Arc::new(runner::Trace::default()),
    };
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
    let _markers = (key_marker, registry_marker);
    live.run(login, Clock).await;
    checkpoint.stop();
}

fn subscribe_local_registry(db: &ContextDb, registry: Marker) {
    db.wake_on_sharing_registry_changes(move || registry.notify_one());
}

#[cfg(test)]
fn spawn_owner(
    live: Live,
    login: impl login::LoginSource,
    runtime: tokio::runtime::Handle,
) -> io::Result<(thread::JoinHandle<()>, oneshot::Receiver<()>)> {
    owner_thread(move || runtime.block_on(live.run(login, Clock)))
}

pub(crate) fn owner_thread(
    run: impl FnOnce() + Send + 'static,
) -> io::Result<(thread::JoinHandle<()>, oneshot::Receiver<()>)> {
    let (done, stopped) = oneshot::channel();
    let thread = thread::Builder::new()
        .name("mc-sharing".into())
        .stack_size(crate::thread_protection::RUNTIME_THREAD_STACK)
        .spawn(move || {
            crate::thread_protection::protect_or_abort("shared memories");
            let _done = done;
            // SQLite is synchronous. Only this owned OS thread blocks on the
            // engine; the module runtime continues serving its other tasks.
            run();
        })?;
    Ok((thread, stopped))
}
