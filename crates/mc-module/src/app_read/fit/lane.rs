//! Runs fit work on two readers. Only queue and cache bookkeeping takes the
//! mutex that the app mailbox also uses.

use super::{now_ms, pages, Capture, Refusal, Request, Shape, Stage, StoredRows, Value};
use crate::app_read::Change;
use serde_json::json;
use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::oneshot;

const KEEP_FOR: Duration = Duration::from_secs(60);
const KEEP_COUNT: usize = 2;
const WORKERS: usize = 2;

type Answer = Result<Value, Refusal>;

pub(in crate::app_read) fn pending() -> Refusal {
    Refusal::new(
        "transient",
        "The memory selection is not ready yet. Try again in a moment.",
        Some(json!({"class":"transient", "retry_after_ms":2000})),
    )
}

type Channel = oneshot::Sender<Answer>;

#[derive(Clone)]
pub(in crate::app_read) struct Reply(Arc<Mutex<Wait>>);

struct Wait {
    channel: Option<Channel>,
    warm: bool,
}

pub(in crate::app_read) struct Caller {
    reply: Reply,
}

impl Reply {
    pub(in crate::app_read) fn pair() -> (Self, Caller, oneshot::Receiver<Answer>) {
        let (tx, rx) = oneshot::channel();
        let reply = Self(Arc::new(Mutex::new(Wait {
            channel: Some(tx),
            warm: false,
        })));
        (reply.clone(), Caller { reply }, rx)
    }

    /// Once the deadline passes, keep the computation for a retry but let the
    /// response channel go. A caller that drops before the deadline does not
    /// ask for a result to be kept.
    pub(in crate::app_read) fn wanted(&self) -> bool {
        let wait = self.0.lock().unwrap();
        wait.warm || wait.channel.as_ref().is_some_and(|tx| !tx.is_closed())
    }

    fn waiting(&self) -> bool {
        self.0
            .lock()
            .unwrap()
            .channel
            .as_ref()
            .is_some_and(|tx| !tx.is_closed())
    }

    pub(in crate::app_read) fn finish(self, result: Answer) {
        let mut wait = self.0.lock().unwrap();
        wait.warm = false;
        if let Some(tx) = wait.channel.take() {
            let _ = tx.send(result);
        }
    }
}

impl Caller {
    pub(in crate::app_read) fn timed_out(&self) {
        let mut wait = self.reply.0.lock().unwrap();
        wait.warm = true;
        wait.channel.take();
    }
}

impl Drop for Caller {
    fn drop(&mut self) {
        self.reply.0.lock().unwrap().channel.take();
    }
}

pub(in crate::app_read) struct Lane {
    shared: Arc<Shared>,
    threads: Vec<std::thread::JoinHandle<()>>,
}

struct Shared {
    path: Option<PathBuf>,
    file: Option<FileIdentity>,
    state: Mutex<Queue>,
    work: Condvar,
    #[cfg(test)]
    probe: Arc<Probe>,
}

struct Queue {
    stopped: bool,
    generation: i64,
    kept: VecDeque<(Shape, Kept)>,
    settings: HashMap<SettingsKey, Vec<(Capture, Reply)>>,
    flights: HashMap<Shape, Flight>,
    jobs: VecDeque<Job>,
}

struct Kept {
    stage: Arc<Stage>,
    expires: Instant,
}

#[derive(Default)]
struct Flight {
    dirty: bool,
    attached: Vec<Pending>,
}

struct Pending {
    request: Request,
    reply: Reply,
}

enum Job {
    Resolve(SettingsKey),
    Rank(Shape),
    Page(Box<Pending>),
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct SettingsKey {
    project: String,
    root: Option<String>,
    config: usize,
}

/// A fit cache is tied to the store the module opened, never to another file
/// placed at the same path while the module is running.
#[derive(PartialEq, Eq)]
struct FileIdentity {
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    inode: u64,
    #[cfg(not(unix))]
    created: std::time::SystemTime,
}

impl FileIdentity {
    fn read(path: &Path) -> Option<Self> {
        let meta = path.metadata().ok()?;
        if !meta.is_file() {
            return None;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            Some(Self {
                dev: meta.dev(),
                inode: meta.ino(),
            })
        }
        #[cfg(not(unix))]
        Some(Self {
            created: meta.created().ok()?,
        })
    }
}

impl Lane {
    pub(in crate::app_read) fn new(path: Option<PathBuf>) -> Self {
        let shared = Arc::new(Shared {
            file: path.as_deref().and_then(FileIdentity::read),
            path,
            state: Mutex::new(Queue {
                stopped: false,
                generation: now_ms() as i64,
                kept: VecDeque::new(),
                settings: HashMap::new(),
                flights: HashMap::new(),
                jobs: VecDeque::new(),
            }),
            work: Condvar::new(),
            #[cfg(test)]
            probe: Arc::default(),
        });
        let threads = (0..WORKERS)
            .map(|index| {
                let shared = shared.clone();
                std::thread::Builder::new()
                    .name(format!("mc-fit-{index}"))
                    .spawn(move || {
                        crate::thread_protection::protect_or_abort("app memory fit");
                        shared.serve();
                    })
                    .expect("app memory fit thread")
            })
            .collect();
        Self { shared, threads }
    }

    pub(super) fn submit(&self, capture: Capture, reply: Reply) {
        let key = SettingsKey {
            project: capture.project.clone(),
            root: capture.root.clone(),
            config: Arc::as_ptr(&capture.config) as usize,
        };
        let mut state = self.shared.state.lock().unwrap();
        let state = &mut *state;
        state
            .settings
            .entry(key.clone())
            .or_insert_with(|| {
                state.jobs.push_back(Job::Resolve(key));
                Vec::new()
            })
            .push((capture, reply));
        self.shared.work.notify_one();
    }

    pub(in crate::app_read) fn changed(&self, change: &Change) {
        if !matches!(change, Change::Memories { .. }) {
            return;
        }
        let mut state = self.shared.state.lock().unwrap();
        state.kept.retain(|(shape, _)| !shape.reads(change));
        for (shape, flight) in &mut state.flights {
            if shape.reads(change) {
                flight.dirty = true;
            }
        }
    }
}

impl Drop for Lane {
    fn drop(&mut self) {
        {
            let mut queue = self.shared.state.lock().unwrap();
            queue.stopped = true;
            queue.jobs.clear();
            queue.settings.clear();
            queue.flights.clear();
            queue.kept.clear();
        }
        self.shared.work.notify_all();
        for thread in self.threads.drain(..) {
            let _ = thread.join();
        }
    }
}

impl Queue {
    fn expire(&mut self) {
        let now = Instant::now();
        self.kept.retain(|(_, kept)| kept.expires > now);
    }

    fn get(&mut self, shape: &Shape) -> Option<Arc<Stage>> {
        self.expire();
        let index = self.kept.iter().position(|(key, _)| key == shape)?;
        let entry = self.kept.remove(index).expect("index from queue");
        let stage = entry.1.stage.clone();
        self.kept.push_back(entry);
        Some(stage)
    }

    fn submit(&mut self, pending: Pending) {
        if self.stopped || !pending.reply.wanted() {
            return;
        }
        if !pending.request.memory {
            self.jobs.push_back(Job::Page(Box::new(pending)));
            return;
        }
        let shape = pending.request.shape();
        let cached = self.get(&shape);
        if let Some(cursor) = &pending.request.after {
            if !cached
                .as_ref()
                .is_some_and(|stage| cursor.generation == stage.generation)
            {
                pending.reply.finish(Err(pages::bad_cursor()));
                return;
            }
        }
        if cached.is_some() {
            self.jobs.push_back(Job::Page(Box::new(pending)));
            return;
        }
        self.flights
            .entry(shape.clone())
            .or_insert_with(|| {
                self.jobs.push_back(Job::Rank(shape));
                Flight::default()
            })
            .attached
            .push(pending);
    }
}

impl Shared {
    fn serve(&self) {
        loop {
            let job = {
                let mut queue = self.state.lock().unwrap();
                loop {
                    queue.expire();
                    if queue.stopped {
                        return;
                    }
                    if let Some(job) = queue.jobs.pop_front() {
                        break job;
                    }
                    queue = match queue.kept.iter().map(|(_, kept)| kept.expires).min() {
                        Some(expires) => {
                            self.work
                                .wait_timeout(
                                    queue,
                                    expires.saturating_duration_since(Instant::now()),
                                )
                                .unwrap()
                                .0
                        }
                        None => self.work.wait(queue).unwrap(),
                    };
                }
            };
            match job {
                Job::Resolve(key) => self.resolve(key),
                Job::Rank(shape) => self.rank(shape),
                Job::Page(pending) => self.page(*pending),
            }
        }
    }

    fn resolve(&self, key: SettingsKey) {
        let config = {
            let mut queue = self.state.lock().unwrap();
            let Some(waiters) = queue.settings.get_mut(&key) else {
                return;
            };
            waiters.retain(|(_, reply)| reply.wanted());
            let Some((capture, _)) = waiters.first() else {
                queue.settings.remove(&key);
                return;
            };
            capture.config.clone()
        };
        // The managed resolver may wait for the daemon's first settings
        // view. Leave the app mailbox free in that case as well as on a rank.
        #[cfg(all(test, feature = "managed-settings"))]
        self.probe.settings_started();
        let settings = config.resolve_for_project(key.root.as_deref(), Some(&key.project), "", 0);
        let waiters = self
            .state
            .lock()
            .unwrap()
            .settings
            .remove(&key)
            .unwrap_or_default();
        let requests: Vec<_> = waiters
            .into_iter()
            .filter(|(_, reply)| reply.wanted())
            .filter_map(|(capture, reply)| match capture.request(&settings) {
                Ok(request) => Some(Pending { request, reply }),
                Err(error) => {
                    reply.finish(Err(error));
                    None
                }
            })
            .collect();
        let mut queue = self.state.lock().unwrap();
        for request in requests {
            queue.submit(request);
        }
        self.work.notify_all();
    }

    fn now(&self) -> u64 {
        #[cfg(test)]
        if let Some(now) = *self.probe.now.lock().unwrap() {
            return now;
        }
        now_ms()
    }

    fn store(&self) -> Result<&Path, Refusal> {
        let path = self.path.as_deref().ok_or_else(pages::store_unavailable)?;
        if self.file.is_none() || self.file != FileIdentity::read(path) {
            return Err(pages::store_unavailable());
        }
        Ok(path)
    }

    fn rank(&self, shape: Shape) {
        let (context, counter, generation) = {
            let mut queue = self.state.lock().unwrap();
            let Some(flight) = queue.flights.get_mut(&shape) else {
                return;
            };
            flight.attached.retain(|pending| pending.reply.wanted());
            let Some(pending) = flight.attached.first() else {
                queue.flights.remove(&shape);
                return;
            };
            flight.dirty = false;
            let inputs = (pending.request.context.clone(), pending.request.counter);
            queue.generation += 1;
            (inputs.0, inputs.1, queue.generation)
        };
        let started = Instant::now();
        let now = self.now();
        #[cfg(test)]
        let _done = self.probe.begin();
        let wanted = || {
            self.state
                .lock()
                .unwrap()
                .flights
                .get(&shape)
                .is_some_and(|flight| flight.attached.iter().any(|pending| pending.reply.wanted()))
        };
        let result: Result<Option<Stage>, Refusal> = (|| {
            if !wanted() {
                return Ok(None);
            }
            let rows =
                StoredRows::read(self.store()?, &shape, now as i64).map_err(pages::store_error)?;
            if !wanted() {
                return Ok(None);
            }
            let stage = rows.rank(context.as_ref(), counter, now, generation, wanted);
            self.store()?;
            Ok(stage)
        })();
        let mut queue = self.state.lock().unwrap();
        let Some(mut flight) = queue.flights.remove(&shape) else {
            return;
        };
        flight.attached.retain(|pending| pending.reply.wanted());
        if flight.attached.is_empty() {
            return;
        }
        match result {
            // A writer may have changed a row after the read transaction
            // ended. Never publish or cache a result from the old snapshot.
            Ok(result) if flight.dirty || result.is_none() => {
                for pending in flight.attached {
                    queue.submit(pending);
                }
            }
            Ok(Some(stage)) => {
                queue.expire();
                while queue.kept.len() >= KEEP_COUNT {
                    queue.kept.pop_front();
                }
                queue.kept.push_back((
                    shape,
                    Kept {
                        stage: Arc::new(stage),
                        expires: started + KEEP_FOR,
                    },
                ));
                for pending in flight.attached {
                    if pending.reply.waiting() {
                        queue.jobs.push_back(Job::Page(Box::new(pending)));
                    }
                }
            }
            Ok(None) => unreachable!("handled above"),
            Err(error) => {
                for pending in flight.attached {
                    pending.reply.finish(Err(error.clone()));
                }
            }
        }
        self.work.notify_all();
    }

    fn page(&self, pending: Pending) {
        if !pending.reply.waiting() {
            return;
        }
        if !pending.request.memory {
            pending
                .reply
                .finish(pending.request.answer(None, self.now()));
            return;
        }
        if let Err(error) = self.store() {
            pending.reply.finish(Err(error));
            return;
        }
        let shape = pending.request.shape();
        let stage = self.state.lock().unwrap().get(&shape);
        let Some(stage) = stage else {
            let mut queue = self.state.lock().unwrap();
            queue.submit(pending);
            self.work.notify_one();
            return;
        };
        let answer = pending
            .request
            .answer(Some(&stage), self.now())
            .and_then(|answer| {
                self.store()?;
                Ok(answer)
            });
        let mut queue = self.state.lock().unwrap();
        if queue
            .get(&shape)
            .is_some_and(|current| Arc::ptr_eq(&current, &stage))
        {
            pending.reply.finish(answer);
        } else {
            queue.submit(pending);
            self.work.notify_one();
        }
    }
}

#[cfg(test)]
type HoldRank = (oneshot::Sender<()>, std::sync::mpsc::Receiver<()>);

#[cfg(test)]
#[derive(Default)]
pub(crate) struct Probe {
    pub(in crate::app_read) builds: std::sync::atomic::AtomicUsize,
    pub(in crate::app_read) now: Mutex<Option<u64>>,
    pub(in crate::app_read) gate: Mutex<Option<HoldRank>>,
    pub(in crate::app_read) rank_done: Mutex<Option<oneshot::Sender<()>>>,
    #[cfg(feature = "managed-settings")]
    pub(in crate::app_read) settings_resolves: std::sync::atomic::AtomicUsize,
    #[cfg(feature = "managed-settings")]
    pub(in crate::app_read) settings_entered: Mutex<Option<oneshot::Sender<()>>>,
}

#[cfg(test)]
impl Probe {
    #[cfg(feature = "managed-settings")]
    fn settings_started(&self) {
        self.settings_resolves
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if let Some(entered) = self.settings_entered.lock().unwrap().take() {
            let _ = entered.send(());
        }
    }

    fn begin(&self) -> impl Drop + '_ {
        struct Done<'a>(&'a Probe);

        impl Drop for Done<'_> {
            fn drop(&mut self) {
                if let Some(done) = self.0.rank_done.lock().unwrap().take() {
                    let _ = done.send(());
                }
            }
        }

        self.builds
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let gate = self.gate.lock().unwrap().take();
        if let Some((entered, release)) = gate {
            let _ = entered.send(());
            let _ = release.recv();
        }
        Done(self)
    }
}

#[cfg(test)]
impl Lane {
    pub(in crate::app_read) fn probe(&self, clock: Option<u64>) -> Arc<Probe> {
        if let Some(clock) = clock {
            *self.shared.probe.now.lock().unwrap() = Some(clock);
            self.shared.state.lock().unwrap().generation = clock as i64;
        }
        self.shared.probe.clone()
    }

    pub(in crate::app_read) fn stats(&self) -> (usize, usize, usize, usize) {
        let queue = self.shared.state.lock().unwrap();
        let waiting = queue
            .flights
            .values()
            .flat_map(|flight| &flight.attached)
            .filter(|pending| pending.reply.waiting())
            .count();
        (
            queue.kept.len(),
            queue.flights.len() + queue.settings.len(),
            queue.jobs.len(),
            waiting,
        )
    }
}
