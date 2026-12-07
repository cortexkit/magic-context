//! Memory packs that are not compiled into the module, read through
//! Entorhinal and held in memory.
//!
//! A pack is identified by its exact name, version and the SHA-256 of its
//! `ck.json` bytes ([`PackId`]). The module reads `ck.json` by that hash and
//! every file `ck.json` lists from the pack's archive, and uses the pack only
//! after it has checked every byte itself: the manifest's hash, the manifest
//! against the schema and role rules (the same [`Package::decode`] and
//! [`load_chain`] compiled packs go through), every file's size and hash,
//! and the texts that become prompt text. Entorhinal checks too; the module
//! checks again because these bytes are sent to models as instructions.
//!
//! A pack is held whole or not at all: a load that fails at any point keeps
//! nothing of that pack. Held packs live in memory only (at most
//! [`MAX_HELD`], the least recently used dropped first, never one still in
//! use); Entorhinal's store is the copy on disk.
//!
//! One load per pack runs at a time, and a later caller joins it. A read
//! that may succeed later (the link is down, Entorhinal timed out, or it has
//! not stored the bytes yet) is tried again with growing pauses while anyone
//! still waits for the pack. A refusal that will not change on its own, and
//! every failed check, ends the load; a new load of that pack starts at most
//! once a minute.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use serde_json::Value;
use tokio::sync::watch;
use tokio::time::Instant;

use super::load::{merge_chain, parent_matches, validate_manifest, validate_members, Role};
use super::{bundled, list, load_chain, render, sha256, text, Package, Profile, FRAMES};

/// Most bytes a pack's `ck.json` may have, the cap the compiled packs'
/// decoder applies too.
pub(crate) const MAX_MANIFEST_BYTES: u64 = 65_536;
/// Most files one pack may list, `ck.json` not counted.
pub(crate) const MAX_FILES: usize = 256;
/// Most bytes all of one pack's files may hold together, `ck.json` not counted.
pub(crate) const MAX_TOTAL_BYTES: u64 = 4 * 1024 * 1024;
/// Most bytes one file of a pack may hold. Entorhinal also serves at most
/// this many bytes per read.
pub(crate) const MAX_FILE_BYTES: u64 = 1024 * 1024;
/// Most file reads of one load in flight at a time.
pub(crate) const PARALLEL_READS: usize = 8;
/// Most packs held in memory at a time.
pub(crate) const MAX_HELD: usize = 16;
/// The first pause before a read that may succeed later is tried again.
pub(crate) const FIRST_RETRY: Duration = Duration::from_secs(1);
/// The longest pause between two tries of such a read.
pub(crate) const MAX_RETRY: Duration = Duration::from_secs(60);
/// How long a load may keep retrying before it is reported in the log.
pub(crate) const REPORT_AFTER: Duration = Duration::from_secs(5 * 60);
/// How long after a final failure a new load of the same pack may start.
pub(crate) const REFUSED_FOR: Duration = Duration::from_secs(60);

/// A pack's exact identity, as Entorhinal pins it.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) struct PackId {
    pub name: String,
    pub version: String,
    pub manifest_sha256: String,
}

impl PackId {
    /// The compiled pack with exactly this identity, if there is one.
    pub(crate) fn compiled(&self) -> Option<usize> {
        bundled::packages().iter().position(|package| {
            package.env["name"] == self.name.as_str()
                && package.env["version"] == self.version.as_str()
                && bundled::pin_manifest_digest(package) == self.manifest_sha256
        })
    }
}

/// Where a pack's bytes are: its identity and the archive its files are in.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PackRef {
    pub id: PackId,
    pub archive_sha256: String,
}

/// One piece of a file, as Entorhinal serves it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Chunk {
    pub bytes: Vec<u8>,
    pub offset: u64,
    /// The whole file's length.
    pub total: u64,
}

/// Why a read got no bytes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ReadError {
    /// Entorhinal answered with a refusal code.
    Refused(String),
    /// Nothing usable came back: the link is down, the call timed out, or
    /// the answer did not decode.
    NotAnswering,
}

impl ReadError {
    /// Whether the same read may succeed later without anything changing on
    /// this computer: Entorhinal has not stored the bytes yet, timed out, or
    /// could not be reached. Every other refusal (a withdrawn version, a
    /// file the archive does not hold, damaged bytes, a caller Entorhinal
    /// does not admit, or a code this build does not know) stays as it is.
    fn retried(&self) -> bool {
        match self {
            Self::NotAnswering => true,
            Self::Refused(code) => matches!(code.as_str(), "blob_not_found" | "catalog_timeout"),
        }
    }

    fn code(&self) -> &str {
        match self {
            Self::Refused(code) => code,
            Self::NotAnswering => "entorhinal_not_answering",
        }
    }
}

/// Where the loader reads pack bytes from: Entorhinal in the module, a fake
/// in tests.
#[async_trait::async_trait]
pub(crate) trait PackSource: Send + Sync {
    /// At most `length` bytes of the file at `path` in the archive
    /// `archive_sha256`, from `offset`. `ck.json` is read this way too.
    async fn member(
        &self,
        archive_sha256: &str,
        path: &str,
        offset: u64,
        length: u64,
    ) -> Result<Chunk, ReadError>;
}

/// Why a pack could not be loaded. `code` is a fixed word; `reason` is a
/// sentence for a person, naming the pack, the file or the limit concerned.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Failure {
    pub code: String,
    pub reason: String,
    /// The load ended on a read that may succeed later.
    pub retried: bool,
    /// A final failure of the pack itself, remembered so the pack is not
    /// loaded again for a minute. A failure that depends on what the caller
    /// sent along (the pack's parent) is not: another request may send the
    /// parent.
    pub remembered: bool,
}

impl Failure {
    fn check(code: &str, reason: impl Into<String>) -> Self {
        Self {
            code: code.to_owned(),
            reason: reason.into(),
            retried: false,
            remembered: true,
        }
    }

    fn read(id: &PackId, what: &str, error: &ReadError) -> Self {
        Self {
            code: error.code().to_owned(),
            reason: format!(
                "{} {}: reading {what} through Entorhinal failed ({})",
                id.name,
                id.version,
                error.code()
            ),
            retried: error.retried(),
            remembered: true,
        }
    }
}

/// A pack the module checked and holds: its package, the chain from the
/// base pack to it, and, for a pack that is not abstract, the profile that
/// chain loads to. Parents it was loaded with stay held while it is.
#[derive(Debug)]
pub(crate) struct Held {
    pub chain: Vec<Package>,
    pub profile: Option<Profile>,
    /// The loaded parent this pack was built on, kept alive with it.
    #[allow(dead_code)] // Held only to keep the parent in memory.
    parent: Option<Arc<Held>>,
}

impl Held {
    /// The pack's own `ck.json`, as checked.
    pub(crate) fn package(&self) -> &Package {
        self.chain.last().expect("a held chain ends at its pack")
    }

    /// The pack's role, from its own manifest.
    pub(crate) fn role(&self) -> Option<Role> {
        Role::of(&self.package().env)
    }

    /// The name of the pack this one extends, if any.
    pub(crate) fn extends(&self) -> Option<&str> {
        self.package().env["body"]["extends"].as_str()
    }

    fn compiled(at: usize) -> Self {
        let packages = bundled::packages();
        let chain = packages[..=at].to_vec();
        let profile = load_chain(&chain).ok();
        Self {
            chain,
            profile,
            parent: None,
        }
    }
}

type Outcome = Result<Arc<Held>, Failure>;

/// One load in flight: its result once it ends, and how many callers wait.
struct Inflight {
    result: watch::Sender<Option<Outcome>>,
    waiters: AtomicUsize,
}

/// Counts a caller as waiting for a load until it is dropped.
struct Waiting(Arc<Inflight>);

impl Drop for Waiting {
    fn drop(&mut self) {
        self.0.waiters.fetch_sub(1, Ordering::SeqCst);
    }
}

#[derive(Default)]
struct State {
    held: HashMap<PackId, (Arc<Held>, u64)>,
    inflight: HashMap<PackId, Arc<Inflight>>,
    refused: HashMap<PackId, (Instant, Failure)>,
    tick: u64,
}

/// The packs this module loaded, and the loads in flight.
#[derive(Default)]
pub(crate) struct Loader {
    state: Mutex<State>,
}

impl Loader {
    /// The pack `pack`: a compiled one as it is (never read), a held one, or
    /// one loaded now. Waits for a load until `deadline` at most; the load
    /// goes on after that, so a later call finds the pack. A parent that is
    /// not compiled in comes from `closure`, the packs the caller was sent
    /// with.
    pub(crate) async fn get(
        self: &Arc<Self>,
        source: Arc<dyn PackSource>,
        pack: &PackRef,
        closure: &[PackRef],
        deadline: Instant,
    ) -> Outcome {
        self.get_from(
            source,
            pack.clone(),
            closure.to_vec(),
            Vec::new(),
            Some(deadline),
        )
        .await
    }

    /// The held pack with exactly this identity, if any. Compiled packs are
    /// never held.
    #[cfg(test)]
    pub(crate) fn held(&self, id: &PackId) -> Option<Arc<Held>> {
        let mut state = self.lock();
        state.tick += 1;
        let tick = state.tick;
        state.held.get_mut(id).map(|(held, used)| {
            *used = tick;
            held.clone()
        })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        // Every change to the state is made whole under the lock, so a panic
        // elsewhere can't leave it half-changed.
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn get_from(
        self: &Arc<Self>,
        source: Arc<dyn PackSource>,
        pack: PackRef,
        closure: Vec<PackRef>,
        ancestors: Vec<PackId>,
        deadline: Option<Instant>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Outcome> + Send + '_>> {
        Box::pin(async move {
            if let Some(at) = pack.id.compiled() {
                return Ok(Arc::new(Held::compiled(at)));
            }
            let joined = self.join(source, pack, closure, ancestors);
            match joined {
                Ok((inflight, waiting)) => self.wait(inflight, waiting, deadline).await,
                Err(outcome) => outcome,
            }
        })
    }

    /// Under the lock: the held pack or a remembered final failure, or the
    /// load in flight for `pack` (started now if none is), with this caller
    /// counted as waiting for it.
    fn join(
        self: &Arc<Self>,
        source: Arc<dyn PackSource>,
        pack: PackRef,
        closure: Vec<PackRef>,
        ancestors: Vec<PackId>,
    ) -> Result<(Arc<Inflight>, Waiting), Outcome> {
        let mut state = self.lock();
        state.tick += 1;
        let tick = state.tick;
        if let Some((held, used)) = state.held.get_mut(&pack.id) {
            *used = tick;
            return Err(Ok(held.clone()));
        }
        if let Some((at, failure)) = state.refused.get(&pack.id) {
            if at.elapsed() < REFUSED_FOR {
                return Err(Err(failure.clone()));
            }
            state.refused.remove(&pack.id);
        }
        let inflight = match state.inflight.get(&pack.id) {
            Some(inflight) => inflight.clone(),
            None => {
                let inflight = Arc::new(Inflight {
                    result: watch::Sender::new(None),
                    waiters: AtomicUsize::new(0),
                });
                state.inflight.insert(pack.id.clone(), inflight.clone());
                let loader = self.clone();
                let task = inflight.clone();
                // Counted before the load starts, so its first failed read
                // already sees this caller waiting.
                inflight.waiters.fetch_add(1, Ordering::SeqCst);
                tokio::spawn(async move {
                    let outcome = loader.run(source, &pack, &closure, &ancestors, &task).await;
                    loader.finish(&pack.id, &task, outcome);
                });
                let waiting = Waiting(inflight.clone());
                return Ok((inflight, waiting));
            }
        };
        inflight.waiters.fetch_add(1, Ordering::SeqCst);
        let waiting = Waiting(inflight.clone());
        Ok((inflight, waiting))
    }

    async fn wait(
        &self,
        inflight: Arc<Inflight>,
        waiting: Waiting,
        deadline: Option<Instant>,
    ) -> Outcome {
        let mut result = inflight.result.subscribe();
        let ended = async {
            result
                .wait_for(Option::is_some)
                .await
                .ok()
                .and_then(|outcome| outcome.clone())
        };
        let outcome = match deadline {
            Some(deadline) => tokio::time::timeout_at(deadline, ended)
                .await
                .ok()
                .flatten(),
            None => ended.await,
        };
        drop(waiting);
        outcome.unwrap_or_else(|| {
            Err(Failure {
                code: "loading".to_owned(),
                reason: "the memory pack is still being read on this computer".to_owned(),
                retried: true,
                remembered: false,
            })
        })
    }

    /// End a load: hold the pack, or remember a final failure, then tell the
    /// callers. The pack is held before the load stops being in flight, so a
    /// caller never starts a second load of a pack that just arrived.
    fn finish(&self, id: &PackId, inflight: &Inflight, outcome: Outcome) {
        {
            let mut state = self.lock();
            state.tick += 1;
            let tick = state.tick;
            match &outcome {
                Ok(held) => {
                    state.held.insert(id.clone(), (held.clone(), tick));
                    evict(&mut state.held);
                }
                Err(failure) if !failure.retried && failure.remembered => {
                    state
                        .refused
                        .insert(id.clone(), (Instant::now(), failure.clone()));
                }
                Err(_) => {}
            }
            state.inflight.remove(id);
        }
        match &outcome {
            Ok(held) => tracing::info!(
                pack = %id.name,
                version = %id.version,
                manifest_sha256 = %id.manifest_sha256,
                files = held.package().files.len(),
                "ck-mc: memory pack: read through Entorhinal, checked and held"
            ),
            Err(failure) => tracing::warn!(
                pack = %id.name,
                version = %id.version,
                manifest_sha256 = %id.manifest_sha256,
                code = %failure.code,
                retried = failure.retried,
                "ck-mc: memory pack: loading it failed; nothing of it is kept or used"
            ),
        }
        inflight.result.send_replace(Some(outcome));
    }

    /// Load `pack`, trying a read that may succeed later again with growing
    /// pauses while a caller still waits.
    async fn run(
        self: &Arc<Self>,
        source: Arc<dyn PackSource>,
        pack: &PackRef,
        closure: &[PackRef],
        ancestors: &[PackId],
        inflight: &Inflight,
    ) -> Outcome {
        let started = Instant::now();
        let mut pause = FIRST_RETRY;
        let mut reported = false;
        loop {
            let failure = match self.attempt(source.clone(), pack, closure, ancestors).await {
                Err(failure) if failure.retried => failure,
                outcome => return outcome,
            };
            if inflight.waiters.load(Ordering::SeqCst) == 0 {
                return Err(failure);
            }
            if !reported && started.elapsed() >= REPORT_AFTER {
                reported = true;
                tracing::warn!(
                    pack = %pack.id.name,
                    version = %pack.id.version,
                    code = %failure.code,
                    minutes = REPORT_AFTER.as_secs() / 60,
                    "ck-mc: memory pack: reading it through Entorhinal has failed for minutes; it is still tried"
                );
            }
            tokio::time::sleep(pause).await;
            pause = (pause * 2).min(MAX_RETRY);
            if inflight.waiters.load(Ordering::SeqCst) == 0 {
                return Err(failure);
            }
        }
    }

    /// One whole load of `pack`, with every check.
    async fn attempt(
        self: &Arc<Self>,
        source: Arc<dyn PackSource>,
        pack: &PackRef,
        closure: &[PackRef],
        ancestors: &[PackId],
    ) -> Outcome {
        let id = &pack.id;
        let named = |refusal: super::Refusal| {
            Failure::check(
                &refusal.code,
                format!("{} {}: {}", id.name, id.version, refusal.detail),
            )
        };
        let ck = read_pages(&*source, pack, "ck.json", None, MAX_MANIFEST_BYTES).await?;
        if sha256(&ck) != id.manifest_sha256 {
            return Err(Failure::check(
                "manifest_hash_mismatch",
                format!(
                    "{} {}: the ck.json read does not have the pinned SHA-256",
                    id.name, id.version
                ),
            ));
        }
        let manifest: Value = serde_json::from_slice(&ck).map_err(|_| {
            Failure::check(
                "profile_schema_invalid",
                format!("{} {}: ck.json is not JSON", id.name, id.version),
            )
        })?;
        if manifest["name"] != id.name.as_str() || manifest["version"] != id.version.as_str() {
            return Err(Failure::check(
                "identity_mismatch",
                format!(
                    "{} {}: ck.json names another pack or version",
                    id.name, id.version
                ),
            ));
        }
        validate_manifest(&manifest).map_err(named)?;
        let declared = declared_files(id, &manifest)?;
        if declared.iter().any(|(path, ..)| path == "ck.json") {
            return Err(Failure::check(
                "profile_schema_invalid",
                format!("{} {}: ck.json lists itself as a file", id.name, id.version),
            ));
        }
        validate_members(&manifest, None, ck.len()).map_err(named)?;
        let parent = self
            .parent(source.clone(), id, &manifest, closure, ancestors)
            .await?;
        let files = read_files(source, pack, &declared).await?;
        let package = Package::decode(&ck, files).map_err(named)?;
        check_texts(id, &package)?;
        let (mut chain, parent) = match parent {
            Parent::None => (Vec::new(), None),
            Parent::Compiled(at) => (bundled::packages()[..=at].to_vec(), None),
            Parent::Loaded(held) => (held.chain.clone(), Some(held)),
        };
        chain.push(package);
        let profile = if manifest["body"]["abstract"] == true {
            // An abstract pack is only ever a parent. Its chain is checked
            // when a pack built on it loads; alone it would be refused as a
            // chat's pack, so it gets no profile.
            let manifests: Vec<&Value> = chain.iter().map(|p| &p.env).collect();
            match merge_chain(&manifests, validate_manifest) {
                Ok(_) => {}
                Err((_, refusal))
                    if refusal.code == "profile_chain_invalid" && is_abstract_refusal(&refusal) => {
                }
                Err((_, refusal)) => return Err(named(refusal)),
            }
            None
        } else {
            let profile = load_chain(&chain).map_err(named)?;
            render_all(&profile).map_err(named)?;
            Some(profile)
        };
        Ok(Arc::new(Held {
            chain,
            profile,
            parent,
        }))
    }

    /// The pack `manifest` extends: the compiled pack of that name when its
    /// version is in the range `manifest` asks for, otherwise the newest
    /// pack of that name and a matching version among `closure`, loaded by
    /// the same rules.
    async fn parent(
        self: &Arc<Self>,
        source: Arc<dyn PackSource>,
        id: &PackId,
        manifest: &Value,
        closure: &[PackRef],
        ancestors: &[PackId],
    ) -> Result<Parent, Failure> {
        let Some(parent) = manifest["body"]["extends"].as_str() else {
            return Ok(Parent::None);
        };
        let range = text(&manifest["requires"]["packages"], parent);
        // The chain from the base pack to this one may have at most
        // `MAX_LAYERS` packs, so a parent is at most that minus one deep.
        if ancestors.len() + 2 > super::load::MAX_LAYERS || ancestors.contains(id) {
            return Err(Failure::check(
                "profile_chain_invalid",
                format!(
                    "{} {}: the chain of packs it extends is longer than {} or loops",
                    id.name,
                    id.version,
                    super::load::MAX_LAYERS
                ),
            ));
        }
        if let Some(at) = bundled::packages().iter().position(|package| {
            package.env["name"] == parent && parent_matches(&package.env, range)
        }) {
            return Ok(Parent::Compiled(at));
        }
        let wanted = semver::VersionReq::parse(range).ok();
        let candidate = closure
            .iter()
            .filter(|candidate| candidate.id.name == parent)
            .filter_map(|candidate| {
                let version = semver::Version::parse(&candidate.id.version).ok()?;
                wanted
                    .as_ref()
                    .is_some_and(|wanted| wanted.matches(&version))
                    .then_some((version, candidate))
            })
            .max_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.id.cmp(&b.1.id)))
            .map(|(_, candidate)| candidate.clone());
        let Some(candidate) = candidate else {
            return Err(Failure {
                remembered: false,
                ..Failure::check(
                    "parent_missing",
                    format!(
                        "{} {}: it extends {parent} {range}, which is neither compiled into the module nor among the packs it came with",
                        id.name, id.version
                    ),
                )
            });
        };
        let mut ancestors = ancestors.to_vec();
        ancestors.push(id.clone());
        let held = self
            .get_from(source, candidate, closure.to_vec(), ancestors, None)
            .await
            .map_err(|failure| Failure {
                code: failure.code,
                reason: format!(
                    "{} {}: its parent {parent} could not be loaded: {}",
                    id.name, id.version, failure.reason
                ),
                retried: failure.retried,
                remembered: false,
            })?;
        Ok(Parent::Loaded(held))
    }
}

enum Parent {
    None,
    Compiled(usize),
    Loaded(Arc<Held>),
}

fn is_abstract_refusal(refusal: &super::Refusal) -> bool {
    refusal.detail == "an abstract profile cannot be an agent root"
}

/// Drop the least recently used held packs beyond [`MAX_HELD`]. A pack
/// someone still holds (a caller, or a held pack built on it) is never
/// dropped, even if that leaves more than the limit.
fn evict(held: &mut HashMap<PackId, (Arc<Held>, u64)>) {
    while held.len() > MAX_HELD {
        let unused = held
            .iter()
            .filter(|(_, (pack, _))| Arc::strong_count(pack) == 1)
            .min_by_key(|(_, (_, used))| *used)
            .map(|(id, _)| id.clone());
        match unused {
            Some(id) => {
                held.remove(&id);
            }
            None => break,
        }
    }
}

/// The files `manifest` lists, each with its declared size and SHA-256,
/// within the limits, before any file is read.
fn declared_files(id: &PackId, manifest: &Value) -> Result<Vec<(String, u64, String)>, Failure> {
    let refuse = |code: &str, reason: String| {
        Err(Failure::check(
            code,
            format!("{} {}: {reason}", id.name, id.version),
        ))
    };
    // The compiled packs' decoder reads a `files` that is not a list as an
    // empty one; a pack read from outside must list its files.
    let Some(members) = manifest["files"].as_array() else {
        return refuse("profile_schema_invalid", "ck.json lists no files".into());
    };
    if members.len() > MAX_FILES {
        return refuse(
            "limit_files",
            format!(
                "it lists {} files, more than the {MAX_FILES} a memory pack may have",
                members.len()
            ),
        );
    }
    let mut files = Vec::with_capacity(members.len());
    let mut total = 0u64;
    for member in members {
        let path = text(member, "path");
        let Some(size) = member["bytes"].as_u64() else {
            return refuse(
                "profile_schema_invalid",
                format!("ck.json gives no size for {path}"),
            );
        };
        if size > MAX_FILE_BYTES {
            return refuse(
                "limit_file_bytes",
                format!(
                    "{path} is {size} bytes, more than the {MAX_FILE_BYTES} one file of a memory pack may have"
                ),
            );
        }
        total = total.saturating_add(size);
        files.push((path.to_owned(), size, text(member, "sha256").to_owned()));
    }
    if total > MAX_TOTAL_BYTES {
        return refuse(
            "limit_total_bytes",
            format!(
                "its files are {total} bytes together, more than the {MAX_TOTAL_BYTES} a memory pack may have"
            ),
        );
    }
    Ok(files)
}

/// Read every declared file, at most [`PARALLEL_READS`] at a time. The first
/// failure stops the others and nothing read is kept.
async fn read_files(
    source: Arc<dyn PackSource>,
    pack: &PackRef,
    declared: &[(String, u64, String)],
) -> Result<BTreeMap<String, Vec<u8>>, Failure> {
    let mut pending = declared.iter().cloned();
    let mut running = tokio::task::JoinSet::new();
    let mut files = BTreeMap::new();
    loop {
        while running.len() < PARALLEL_READS {
            let Some((path, size, sha)) = pending.next() else {
                break;
            };
            let source = source.clone();
            let pack = pack.clone();
            running.spawn(async move { read_file(&*source, &pack, path, size, &sha).await });
        }
        let Some(done) = running.join_next().await else {
            return Ok(files);
        };
        let (path, bytes) = done.map_err(|_| {
            Failure::check(
                "read_failed",
                format!("{} {}: a file read stopped", pack.id.name, pack.id.version),
            )
        })??;
        files.insert(path, bytes);
    }
}

/// Read one listed file whole and check it against the size and SHA-256
/// `ck.json` gives it.
async fn read_file(
    source: &dyn PackSource,
    pack: &PackRef,
    path: String,
    size: u64,
    sha: &str,
) -> Result<(String, Vec<u8>), Failure> {
    let bytes = read_pages(source, pack, &path, Some(size), MAX_FILE_BYTES).await?;
    if sha256(&bytes) != sha {
        let id = &pack.id;
        return Err(Failure::check(
            "member_hash_mismatch",
            format!(
                "{} {}: {path}: its bytes do not have the SHA-256 ck.json gives",
                id.name, id.version
            ),
        ));
    }
    Ok((path, bytes))
}

/// Read the file at `path` whole, in pages by offset. With `expected`, the
/// file must have exactly that length (the size `ck.json` gives it);
/// without, it may have at most `most` bytes. Either is known from the
/// first page, so a file of the wrong length is refused before the rest of
/// it is read.
async fn read_pages(
    source: &dyn PackSource,
    pack: &PackRef,
    path: &str,
    expected: Option<u64>,
    most: u64,
) -> Result<Vec<u8>, Failure> {
    let id = &pack.id;
    let wrong = |code: &str, reason: String| {
        Failure::check(
            code,
            format!("{} {}: {path}: {reason}", id.name, id.version),
        )
    };
    let mut bytes = Vec::new();
    let mut size = expected;
    loop {
        let offset = bytes.len() as u64;
        // Before the length is known, a whole page is asked for; an empty
        // file is asked for one byte, so its length is confirmed too.
        let length = size
            .map_or(MAX_FILE_BYTES, |size| size - offset)
            .clamp(1, MAX_FILE_BYTES);
        let chunk = source
            .member(&pack.archive_sha256, path, offset, length)
            .await
            .map_err(|error| Failure::read(id, path, &error))?;
        match size {
            Some(size) if chunk.total != size => {
                return Err(wrong(
                    "member_size_mismatch",
                    format!("it is {} bytes; ck.json says {size}", chunk.total),
                ))
            }
            None if chunk.total > most => {
                return Err(wrong(
                    "limit_manifest_bytes",
                    format!(
                        "it is {} bytes, more than the {most} it may have",
                        chunk.total
                    ),
                ))
            }
            None => size = Some(chunk.total),
            Some(_) => {}
        }
        let size = size.expect("known from the first page");
        if chunk.offset != offset
            || chunk.bytes.len() as u64 > length
            || (chunk.bytes.is_empty() && offset < size)
        {
            return Err(wrong(
                "member_read_invalid",
                "Entorhinal served another part of it than was asked for".into(),
            ));
        }
        bytes.extend_from_slice(&chunk.bytes);
        if bytes.len() as u64 >= size {
            bytes.truncate(size as usize);
            return Ok(bytes);
        }
    }
}

/// The checks the compiled packs' texts pass when the module is built, run
/// here for a pack read from outside: every file and `ck.json` is UTF-8 and
/// has no carriage return.
fn check_texts(id: &PackId, package: &Package) -> Result<(), Failure> {
    let files = std::iter::once(("ck.json", package.ck_bytes.as_slice())).chain(
        package
            .files
            .iter()
            .map(|(path, bytes)| (path.as_str(), bytes.as_slice())),
    );
    for (path, bytes) in files {
        if std::str::from_utf8(bytes).is_err() || bytes.contains(&b'\r') {
            return Err(Failure::check(
                "text_invalid",
                format!(
                    "{} {}: {path} is not UTF-8 text with plain line ends",
                    id.name, id.version
                ),
            ));
        }
    }
    Ok(())
}

/// Render every prompt document of `profile` once, as the summarizer and
/// the nightly tasks would: a marker left unexpanded or a file that is not
/// text refuses the pack before any model could be sent it.
fn render_all(profile: &Profile) -> super::Result<()> {
    let documents: BTreeSet<&String> = profile.body["prompts"]
        .as_object()
        .into_iter()
        .flat_map(|documents| documents.keys())
        .collect();
    for document in documents {
        render(profile, document, FRAMES)?;
    }
    Ok(())
}

/// How many memory categories and nightly tasks `package` itself defines.
pub(crate) fn own_counts(package: &Package) -> (usize, usize) {
    (
        list(&package.env["body"], "categories").len(),
        list(&package.env["body"], "tasks").len(),
    )
}

#[cfg(test)]
#[path = "fetch_tests.rs"]
mod tests;
