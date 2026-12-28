//! Memory packs that are not compiled into the module, read through
//! Entorhinal and held in memory.
//!
//! A pack is identified by its exact name, version and the SHA-256 of its
//! `ck.json` bytes ([`PackId`]). The module reads `ck.json` and every file
//! `ck.json` lists from the pack's archive, and uses the pack only after it
//! has checked every byte itself: the manifest's hash, the manifest against
//! the schema and role rules (the same [`Package::decode`] and [`load_chain`]
//! compiled packs go through), every file's size and hash, the texts that
//! become prompt text, and every constructor that later reads the pack (the
//! summarizer's prompts with its calibration corpus, the nightly tasks'
//! prompts). Entorhinal checks too; the module checks again because these
//! bytes are sent to models as instructions.
//!
//! The work is in two layers. A pin's own part (its bytes and every check
//! that needs nothing else) is read once, shared by every request naming
//! that pin, and never waits for another pack. Each request then assembles
//! its own chain from own parts, choosing each parent from the packs it was
//! sent with, and checks the chain as a whole. A loop or a chain that is
//! too long is found on that request's own path, and every refusal of a
//! chain is answered to its request only: what a request is answered never
//! depends on another request.
//!
//! Nothing is kept of a pack that fails at any point. Own parts and
//! assembled chains live in memory only (at most [`MAX_HELD`] together, the
//! least recently used dropped first, never one still in use); Entorhinal's
//! store is the copy on disk.
//!
//! One read of a pin's own part runs at a time, and a later caller joins
//! it. A read lives only while a caller waits for it, each until its
//! deadline. A read that may succeed later (the link is down, Entorhinal
//! timed out, or it has not stored the bytes yet) is tried again with
//! growing pauses while anyone still waits. A refusal that will not change
//! on its own, and every failed check of the own part, ends the read; a new
//! read of that pin starts at most once a minute.
//!
//! What callers can make the loader hold is bounded by constants: at most
//! [`MAX_LOADS`] reads at a time in the whole module, at most
//! [`MAX_REMEMBERED`] final failures remembered, each for [`REFUSED_FOR`],
//! and a reason of at most [`MAX_REASON_BYTES`]. A reason quotes only names
//! that passed their grammar, so text a pack author wrote never reaches it.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::{Arc, LazyLock, Mutex, PoisonError};
use std::time::Duration;

use regex::Regex;
use serde_json::Value;
use tokio::sync::{watch, OwnedSemaphorePermit, Semaphore};
use tokio::time::Instant;

use super::load::{
    merge_chain, parent_matches, validate_manifest, validate_members, Role, CHANGELOG,
};
use super::{bundled, compile_regex, load_chain, render, sha256, text, Package, Profile, FRAMES};

/// Most bytes a pack's `ck.json` may have, the cap the compiled packs'
/// decoder applies too.
pub(crate) const MAX_MANIFEST_BYTES: u64 = 65_536;
/// Most files one pack may list, `ck.json` not counted.
pub(crate) const MAX_FILES: usize = 256;
/// Most bytes all of one pack's files may hold together, `ck.json` not counted.
pub(crate) const MAX_TOTAL_BYTES: u64 = 4 * 1024 * 1024;
/// Most bytes one file of a pack may hold. Entorhinal also serves at most
/// this many bytes per read.
pub const MAX_FILE_BYTES: u64 = 1024 * 1024;
/// Most file reads of one load in flight at a time.
pub(crate) const PARALLEL_READS: usize = 8;
/// Most loads reading at a time in the whole module. A load waiting for its
/// parent does not count: it gives its place up while it waits.
pub(crate) const MAX_LOADS: usize = 8;
/// Most packs held in memory at a time.
pub(crate) const MAX_HELD: usize = 16;
/// Most final failures remembered at a time; the oldest goes first.
pub(crate) const MAX_REMEMBERED: usize = 64;
/// Most bytes of a failure's reason.
pub(crate) const MAX_REASON_BYTES: usize = 512;
/// Most bytes of a package name, as the schema's package grammar allows.
pub(crate) const MAX_NAME_BYTES: usize = 105;
/// Most bytes of a version or a version range.
pub(crate) const MAX_VERSION_BYTES: usize = 64;
/// The first pause before a read that may succeed later is tried again.
pub(crate) const FIRST_RETRY: Duration = Duration::from_secs(1);
/// The longest pause between two tries of such a read.
pub(crate) const MAX_RETRY: Duration = Duration::from_secs(60);
/// How long a load may keep retrying before it is reported in the log.
pub(crate) const REPORT_AFTER: Duration = Duration::from_secs(5 * 60);
/// How long a final failure is remembered: a new load of the same pack starts
/// only after it.
pub const REFUSED_FOR: Duration = Duration::from_secs(60);

/// Whether `name` is a package name: `@scope/name`, both parts lowercase
/// kebab-case, at most [`MAX_NAME_BYTES`].
pub(crate) fn name_ok(name: &str) -> bool {
    static GRAMMAR: LazyLock<Regex> = LazyLock::new(|| {
        compile_regex(r"^@[a-z0-9]+(?:-[a-z0-9]+)*/[a-z0-9]+(?:-[a-z0-9]+)*$").unwrap()
    });
    name.len() <= MAX_NAME_BYTES && GRAMMAR.is_match(name)
}

/// Whether `version` is a semantic version of at most [`MAX_VERSION_BYTES`]
/// whose core is within the catalog's safe-integer bound.
pub(crate) fn version_ok(version: &str) -> bool {
    version.len() <= MAX_VERSION_BYTES
        && semver::Version::parse(version)
            .is_ok_and(|version| super::load::version_core_in_bounds(&version))
}

/// Whether `hash` is a SHA-256 as Entorhinal writes it: 64 lowercase hex.
pub(crate) fn hash_ok(hash: &str) -> bool {
    hash.len() == 64
        && hash
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

/// A version range, quoted only when it is plain: within the length cap,
/// valid, with no pre-release or build part and no whitespace around it,
/// so a range a pack's author wrote can't carry words into a reason a
/// person may read. Any other range is described.
fn range_text(range: &str) -> String {
    let plain = range.len() <= MAX_VERSION_BYTES
        && range.trim() == range
        && !range.contains('+')
        && semver::VersionReq::parse(range).is_ok_and(|req| {
            req.comparators
                .iter()
                .all(|comparator| comparator.pre.is_empty())
        });
    if plain {
        range.to_owned()
    } else {
        "a version range this module does not show".to_owned()
    }
}

/// A member path, quoted when it is one the schema's path grammar allows,
/// described otherwise: a path is text the pack's author wrote.
fn path_text(path: &str) -> String {
    static GRAMMAR: LazyLock<Regex> =
        LazyLock::new(|| compile_regex(r"^[A-Za-z0-9._-]+(?:/[A-Za-z0-9._-]+)*$").unwrap());
    let dots = path.split('/').any(|part| part == "." || part == "..");
    if path == "ck.json" || (path.len() <= 255 && GRAMMAR.is_match(path) && !dots) {
        path.to_owned()
    } else {
        format!(
            "a member path of {} bytes that is not a valid name",
            path.len()
        )
    }
}

/// `reason`, cut to at most [`MAX_REASON_BYTES`] on a character boundary.
fn bounded(mut reason: String) -> String {
    if reason.len() > MAX_REASON_BYTES {
        let mut at = MAX_REASON_BYTES;
        while !reason.is_char_boundary(at) {
            at -= 1;
        }
        reason.truncate(at);
    }
    reason
}

/// A pack's exact identity, as Entorhinal pins it.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct PackId {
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
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct PackRef {
    pub id: PackId,
    pub archive_sha256: String,
}

impl PackRef {
    /// Whether every part has the shape a pin's part can have, so it may be
    /// quoted and kept.
    pub(crate) fn valid(&self) -> bool {
        name_ok(&self.id.name)
            && version_ok(&self.id.version)
            && hash_ok(&self.id.manifest_sha256)
            && hash_ok(&self.archive_sha256)
    }
}

/// One piece of a file, as Entorhinal serves it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Chunk {
    pub bytes: Vec<u8>,
    pub offset: u64,
    /// The whole file's length.
    pub total: u64,
}

/// Why a read got no bytes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReadError {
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

    /// The code, when it is a word of at most 64 lowercase letters and
    /// underscores; a code of another shape is not quoted.
    fn code(&self) -> &str {
        match self {
            Self::Refused(code)
                if !code.is_empty()
                    && code.len() <= 64
                    && code.bytes().all(|b| b.is_ascii_lowercase() || b == b'_') =>
            {
                code
            }
            Self::Refused(_) => "unknown_refusal",
            Self::NotAnswering => "entorhinal_not_answering",
        }
    }
}

/// Where the loader reads pack bytes from: Entorhinal in the module, a fake
/// in tests.
#[async_trait::async_trait]
pub trait PackSource: Send + Sync {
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
/// sentence for a person, naming the pack, the file or the limit concerned,
/// and quoting only names that passed their grammar.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Failure {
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
    pub(crate) fn check(code: &str, reason: impl Into<String>) -> Self {
        Self {
            code: code.to_owned(),
            reason: bounded(reason.into()),
            retried: false,
            remembered: true,
        }
    }

    /// A refusal of a chain one request assembled: answered to that request
    /// and never remembered, because another request may carry other
    /// parents.
    fn chain(code: &str, reason: impl Into<String>) -> Self {
        Self {
            remembered: false,
            ..Self::check(code, reason)
        }
    }

    /// A pin whose parts do not have the shapes a pin's parts have.
    fn invalid_pin() -> Self {
        Self {
            code: "identity_invalid".to_owned(),
            reason: "a pin whose name, version or hashes do not have a valid shape".to_owned(),
            retried: false,
            remembered: false,
        }
    }

    fn read(id: &PackId, what: &str, error: &ReadError) -> Self {
        Self {
            code: error.code().to_owned(),
            reason: bounded(format!(
                "{} {}: reading {} through Entorhinal failed ({})",
                id.name,
                id.version,
                path_text(what),
                error.code()
            )),
            retried: error.retried(),
            remembered: true,
        }
    }

    /// The module's own check of a pack refused it. The check's detail may
    /// quote text the pack's author wrote, so the reason says only which
    /// check it was, by its code.
    fn refused_by(id: &PackId, refusal: &super::Refusal) -> Self {
        let what = match refusal.code.as_str() {
            "profile_schema_invalid" => "its ck.json does not pass the memory pack schema",
            "body_ref_missing" => {
                "its ck.json, its files and the files its body names do not agree"
            }
            "default_scope_mismatch" => "it is a default for a domain its publisher does not own",
            "profile_chain_invalid" => "the chain of packs it builds on is not valid",
            "base_version_mismatch" => {
                "the pack it builds on has a version outside the range it asks for"
            }
            "namespace_violation" | "override_not_allowed" => {
                "it changes an entry of the pack it builds on in a way that is not allowed"
            }
            "tag_conflict" | "category_invalid" | "category_cap" => {
                "its memory categories are not valid"
            }
            "prompt_invalid" => "one of its prompt texts does not render",
            _ => "its manifest is refused",
        };
        let code = if refusal
            .code
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b == b'_')
        {
            refusal.code.as_str()
        } else {
            "profile_invalid"
        };
        Self::check(code, format!("{} {}: {what} ({code})", id.name, id.version))
    }

    /// Nobody waits for the load any more, or the caller's deadline came
    /// first: the pack may still be read later.
    pub(crate) fn loading() -> Self {
        Self {
            code: "loading".to_owned(),
            reason: "the memory pack is still being read on this computer".to_owned(),
            retried: true,
            remembered: false,
        }
    }
}

/// A pack's chain as one request assembled it: the packages from the base
/// pack to the request's pack and, for a pack that is not abstract, the
/// profile that chain loads to. The own parts of the read packs stay held
/// while it is.
#[derive(Debug)]
pub struct Held {
    pub chain: Vec<Package>,
    pub profile: Option<Profile>,
    /// The own parts of the read packs in the chain, kept in memory with it
    /// so the same request made again reads nothing.
    #[allow(dead_code)] // Held only to keep the parts in memory.
    parts: Vec<Arc<Package>>,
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
            parts: Vec::new(),
        }
    }
}

type Outcome = Result<Arc<Held>, Failure>;

/// A pack's own part, or why it could not be read.
type OwnOutcome = Result<Arc<Package>, Failure>;

/// The pins of a request's chain, held under exactly the list that built it:
/// the compiled pack it starts from, if any, then the read packs from the
/// one nearest the base to the request's pack.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct ChainKey {
    compiled: Option<usize>,
    packs: Vec<PackRef>,
}

/// What the loader holds an entry under.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum Key {
    /// A pin's own part. The whole pin is the key, the archive its files
    /// are read from included, because the read depends on all of it.
    Own(PackRef),
    Chain(ChainKey),
}

enum Entry {
    Own(Arc<Package>),
    Chain(Arc<Held>),
}

impl Entry {
    /// Whether nothing but the loader holds it: no request, no chat and no
    /// held chain built from it.
    fn unused(&self) -> bool {
        match self {
            Self::Own(package) => Arc::strong_count(package) == 1,
            Self::Chain(held) => Arc::strong_count(held) == 1,
        }
    }
}

/// One read of a pin's own part in flight: its result once it ends, and
/// how many wait for it.
struct Inflight {
    result: watch::Sender<Option<OwnOutcome>>,
    waiters: watch::Sender<usize>,
}

impl Inflight {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            result: watch::Sender::new(None),
            waiters: watch::Sender::new(0),
        })
    }

    /// Whether anyone still waits for this load.
    fn wanted(&self) -> bool {
        *self.waiters.borrow() > 0
    }

    /// Ends once nobody waits for this load.
    async fn abandoned(&self) {
        let mut waiters = self.waiters.subscribe();
        // The sender lives as long as `self`, so the wait ends only on zero.
        let _ = waiters.wait_for(|count| *count == 0).await;
    }

    /// Count a caller as waiting for this load until the guard is dropped.
    fn waiting(self: &Arc<Self>) -> Waiting {
        self.waiters.send_modify(|count| *count += 1);
        Waiting(self.clone())
    }
}

/// Counts a caller as waiting for a load until it is dropped.
struct Waiting(Arc<Inflight>);

impl Drop for Waiting {
    fn drop(&mut self) {
        self.0
            .waiters
            .send_modify(|count| *count = count.saturating_sub(1));
    }
}

/// Ends a load's in-flight entry when its task ends for any reason: a
/// task that panics or is dropped still tells its callers and leaves
/// nothing behind.
struct Ending {
    loader: Arc<Loader>,
    pack: PackRef,
    inflight: Arc<Inflight>,
    done: bool,
}

impl Ending {
    fn end(mut self, outcome: OwnOutcome) {
        self.done = true;
        self.loader.finish(&self.pack, &self.inflight, outcome);
    }
}

impl Drop for Ending {
    fn drop(&mut self) {
        if !self.done {
            let id = &self.pack.id;
            let failure = Failure {
                code: "load_stopped".to_owned(),
                reason: format!(
                    "{} {}: the load stopped before it ended",
                    id.name, id.version
                ),
                retried: true,
                remembered: false,
            };
            self.loader.finish(&self.pack, &self.inflight, Err(failure));
        }
    }
}

#[derive(Default)]
struct State {
    /// Own parts and assembled chains, together at most [`MAX_HELD`] once
    /// nothing else holds them.
    held: HashMap<Key, (Entry, u64)>,
    inflight: HashMap<PackRef, Arc<Inflight>>,
    /// Final failures of own parts. A failure that depends on what a
    /// request carried is never kept here.
    refused: HashMap<PackRef, (Instant, Failure)>,
    tick: u64,
}

impl State {
    fn touch(&mut self, key: &Key) -> Option<&Entry> {
        self.tick += 1;
        let tick = self.tick;
        self.held.get_mut(key).map(|(entry, used)| {
            *used = tick;
            &*entry
        })
    }

    fn keep(&mut self, key: Key, entry: Entry) {
        self.tick += 1;
        let tick = self.tick;
        self.held.insert(key, (entry, tick));
        evict(&mut self.held);
    }

    /// Remember a final failure for [`REFUSED_FOR`], keeping at most
    /// [`MAX_REMEMBERED`]: expired ones go first, then the oldest.
    fn remember(&mut self, pack: &PackRef, failure: Failure) {
        let now = Instant::now();
        self.refused
            .retain(|_, (at, _)| now.duration_since(*at) < REFUSED_FOR);
        while self.refused.len() >= MAX_REMEMBERED {
            let oldest = self
                .refused
                .iter()
                .min_by_key(|(_, (at, _))| *at)
                .map(|(pack, _)| pack.clone());
            match oldest {
                Some(oldest) => {
                    self.refused.remove(&oldest);
                }
                None => break,
            }
        }
        self.refused.insert(pack.clone(), (now, failure));
    }
}

/// The packs this module loaded, and the loads in flight.
///
/// It works in two layers. A pin's own part (its `ck.json` and files, and
/// every check that needs nothing but those bytes) is read once and shared
/// by every request that names the pin; such a read never starts or waits
/// for another pack's read. Each request then assembles its own chain from
/// own parts, one parent after another, choosing each parent from the packs
/// it was itself sent with, and runs the checks of the whole chain. So what
/// a request is answered depends only on its own pack and what it was sent
/// with, never on another request that ran before or beside it.
pub struct Loader {
    state: Mutex<State>,
    /// One place per load reading at a time, in the whole module.
    slots: Arc<Semaphore>,
}

impl Default for Loader {
    fn default() -> Self {
        Self {
            state: Mutex::default(),
            slots: Arc::new(Semaphore::new(MAX_LOADS)),
        }
    }
}

/// A chain walked from a request's pack towards the base pack.
struct Walked {
    /// The compiled pack the chain starts from, if any.
    compiled: Option<usize>,
    /// The read packs, the request's pack first, each followed by its parent.
    path: Vec<(PackRef, Arc<Package>)>,
}

impl Loader {
    /// The pack `pack`: a compiled one as it is (never read), or the chain
    /// from the base pack to it, assembled from own parts that are held or
    /// read now. Waits for each read until `deadline` at most; a read goes
    /// on after that only while someone else waits for it, and none starts
    /// once `deadline` has passed. A parent that is not compiled in comes
    /// from `closure`, the packs the caller was sent with.
    ///
    /// Only the chain of `pack` itself passes the checks every user of a
    /// profile runs; a pack loaded here only as the parent of another gets
    /// no checks of its own chain. A caller that treats every package of
    /// `closure` as checked must call `get` for each of them itself, as
    /// `consumer::load_all` does for every package of a request.
    pub async fn get(
        self: &Arc<Self>,
        source: Arc<dyn PackSource>,
        pack: &PackRef,
        closure: &[PackRef],
        deadline: Instant,
    ) -> Outcome {
        // Nothing of a pin of another shape is kept or quoted.
        if !pack.valid() {
            return Err(Failure::invalid_pin());
        }
        if let Some(at) = pack.id.compiled() {
            return Ok(Arc::new(Held::compiled(at)));
        }
        let walked = self.walk(source, pack, closure, deadline).await?;
        let key = Key::Chain(ChainKey {
            compiled: walked.compiled,
            packs: walked
                .path
                .iter()
                .rev()
                .map(|(pin, _)| pin.clone())
                .collect(),
        });
        if let Some(Entry::Chain(held)) = self.lock().touch(&key) {
            return Ok(held.clone());
        }
        let held =
            Arc::new(assemble(&pack.id, &walked).map_err(|refused| logged(&pack.id, refused))?);
        let mut state = self.lock();
        // Another caller of the same chain may have kept it meanwhile:
        // every caller then shares that one.
        if let Some(Entry::Chain(kept)) = state.touch(&key) {
            return Ok(kept.clone());
        }
        // A namespace refusal names two checked package identities, not
        // arbitrary diagnostic text from a pack's manifest.
        super::visibility::remember_checked(&held.chain)
            .map_err(|refused| logged(&pack.id, Failure::check(&refused.code, refused.detail)))?;
        state.keep(key, Entry::Chain(held.clone()));
        Ok(held)
    }

    /// The chain of `pack` held for exactly this pin, the most recently
    /// used if several are. Compiled packs are never held.
    #[cfg(any(test, feature = "test-support"))]
    pub fn held(&self, id: &PackId) -> Option<Arc<Held>> {
        self.held_matching(id, None)
    }

    pub(crate) fn held_matching(&self, id: &PackId, digest: Option<&str>) -> Option<Arc<Held>> {
        let state = self.lock();
        state
            .held
            .iter()
            .filter_map(|(key, (entry, used))| match (key, entry) {
                (Key::Chain(chain), Entry::Chain(held))
                    if chain.packs.last().is_some_and(|pin| pin.id == *id)
                        && digest.is_none_or(|digest| {
                            held.profile
                                .as_ref()
                                .is_some_and(|profile| profile.digest == digest)
                        }) =>
                {
                    Some((held.clone(), *used))
                }
                _ => None,
            })
            .max_by_key(|(_, used)| *used)
            .map(|(held, _)| held)
    }

    /// Whether the own part of a pin with this identity is held.
    #[cfg(test)]
    pub(crate) fn holds_own(&self, id: &PackId) -> bool {
        self.lock()
            .held
            .keys()
            .any(|key| matches!(key, Key::Own(pin) if pin.id == *id))
    }

    /// Drop the least recently used held own parts and chains beyond
    /// [`MAX_HELD`] that nobody holds any more. A request calls it once it
    /// lets go of what it held while it answered, so once no request runs
    /// the loader holds at most [`MAX_HELD`] entries besides those a chat
    /// still uses.
    pub fn trim(&self) {
        evict(&mut self.lock().held);
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        // Every change to the state is made whole under the lock, so a panic
        // elsewhere can't leave it half-changed.
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Follow `pack`'s parents, one own part at a time, until a pack that
    /// extends nothing or a compiled parent. Each parent is the newest pack
    /// of its name with a version in the range asked for among `closure`.
    /// A parent already on this walk's path is a loop, and a chain longer
    /// than [`super::load::MAX_LAYERS`] is refused before its next pack is
    /// read: both are faults of what this request carried, so neither is
    /// remembered.
    async fn walk(
        self: &Arc<Self>,
        source: Arc<dyn PackSource>,
        pack: &PackRef,
        closure: &[PackRef],
        deadline: Instant,
    ) -> Result<Walked, Failure> {
        let mut path: Vec<(PackRef, Arc<Package>)> = Vec::new();
        let mut next = pack.clone();
        loop {
            let own = self
                .own(source.clone(), &next, deadline)
                .await
                .map_err(|failure| through(&path, &next.id, failure))?;
            path.push((next.clone(), own.clone()));
            let id = &next.id;
            let Some(parent) = own.env["body"]["extends"].as_str() else {
                return Ok(Walked {
                    compiled: None,
                    path,
                });
            };
            // The schema has checked `extends` against the package grammar.
            let range = text(&own.env["requires"]["packages"], parent);
            if let Some(at) = bundled::packages().iter().position(|package| {
                package.env["name"] == parent && parent_matches(&package.env, range)
            }) {
                return Ok(Walked {
                    compiled: Some(at),
                    path,
                });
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
                return Err(refused_at(&path, Failure::chain(
                    "parent_missing",
                    format!(
                        "{} {}: it extends {parent} {}, which is neither compiled into the module nor among the packs it came with",
                        id.name,
                        id.version,
                        range_text(range)
                    ),
                )));
            };
            if let Some(at) = candidate.id.compiled() {
                return Ok(Walked {
                    compiled: Some(at),
                    path,
                });
            }
            if path.iter().any(|(pin, _)| pin.id == candidate.id) {
                // Quoted only once read and checked: it is on the path.
                return Err(refused_at(
                    &path,
                    Failure::chain(
                        "profile_chain_invalid",
                        format!(
                            "{} {}: the chain of packs it builds on leads back to {} {}",
                            id.name, id.version, candidate.id.name, candidate.id.version
                        ),
                    ),
                ));
            }
            if path.len() + 1 > super::load::MAX_LAYERS {
                return Err(refused_at(
                    &path,
                    Failure::chain(
                        "profile_chain_invalid",
                        format!(
                            "{} {}: the chain of packs it extends is longer than {}",
                            id.name,
                            id.version,
                            super::load::MAX_LAYERS
                        ),
                    ),
                ));
            }
            next = candidate;
        }
    }

    /// The own part of `pack`: held, remembered as failed, or read now
    /// (joining a read in flight). Waits until `deadline` at most.
    async fn own(
        self: &Arc<Self>,
        source: Arc<dyn PackSource>,
        pack: &PackRef,
        deadline: Instant,
    ) -> OwnOutcome {
        if !pack.valid() {
            return Err(Failure::invalid_pin());
        }
        loop {
            let outcome = match self.join(source.clone(), pack, deadline) {
                Ok((inflight, waiting)) => self.wait(inflight, waiting, deadline).await,
                Err(outcome) => return outcome,
            };
            // A read ends as `loading` before its result only when every
            // caller it counted had left. A caller that joined as it ended
            // still has time, so it starts the read again instead of taking
            // an answer that depends on when the others left.
            match &outcome {
                Err(failure) if failure.code == "loading" && Instant::now() < deadline => {}
                _ => return outcome,
            }
        }
    }

    /// Under the lock: the held own part or a remembered final failure, or
    /// the read in flight for `pack` (started now if none is and the caller
    /// can still wait), with this caller counted as waiting for it.
    fn join(
        self: &Arc<Self>,
        source: Arc<dyn PackSource>,
        pack: &PackRef,
        deadline: Instant,
    ) -> Result<(Arc<Inflight>, Waiting), OwnOutcome> {
        let mut state = self.lock();
        if let Some(Entry::Own(package)) = state.touch(&Key::Own(pack.clone())) {
            return Err(Ok(package.clone()));
        }
        if let Some((at, failure)) = state.refused.get(pack) {
            if at.elapsed() < REFUSED_FOR {
                return Err(Err(failure.clone()));
            }
            state.refused.remove(pack);
        }
        if Instant::now() >= deadline {
            return Err(Err(Failure::loading()));
        }
        if let Some(inflight) = state.inflight.get(pack) {
            let waiting = inflight.waiting();
            return Ok((inflight.clone(), waiting));
        }
        let inflight = Inflight::new();
        state.inflight.insert(pack.clone(), inflight.clone());
        // Counted before the load starts, so its first look already sees
        // this caller waiting.
        let waiting = inflight.waiting();
        let ending = Ending {
            loader: self.clone(),
            pack: pack.clone(),
            inflight: inflight.clone(),
            done: false,
        };
        tokio::spawn(async move {
            let loader = ending.loader.clone();
            let task = ending.inflight.clone();
            let outcome = loader.run(source, &ending.pack, &task).await;
            ending.end(outcome);
        });
        Ok((inflight, waiting))
    }

    async fn wait(
        &self,
        inflight: Arc<Inflight>,
        waiting: Waiting,
        deadline: Instant,
    ) -> OwnOutcome {
        let mut result = inflight.result.subscribe();
        let ended = async {
            result
                .wait_for(Option::is_some)
                .await
                .ok()
                .and_then(|outcome| outcome.clone())
        };
        let outcome = tokio::select! {
            outcome = ended => outcome,
            () = tokio::time::sleep_until(deadline) => None,
        };
        drop(waiting);
        outcome.unwrap_or_else(|| Err(Failure::loading()))
    }

    /// End a read: hold the own part, or remember a final failure, then
    /// tell the callers. The part is held before the read stops being in
    /// flight, so a caller never starts a second read of a part that just
    /// arrived.
    fn finish(&self, pack: &PackRef, inflight: &Arc<Inflight>, outcome: OwnOutcome) {
        {
            let mut state = self.lock();
            match &outcome {
                Ok(package) => state.keep(Key::Own(pack.clone()), Entry::Own(package.clone())),
                Err(failure) if !failure.retried && failure.remembered => {
                    state.remember(pack, failure.clone());
                }
                Err(_) => {}
            }
            if state
                .inflight
                .get(pack)
                .is_some_and(|entry| Arc::ptr_eq(entry, inflight))
            {
                state.inflight.remove(pack);
            }
        }
        let id = &pack.id;
        match &outcome {
            Ok(package) => tracing::info!(
                pack = %id.name,
                version = %id.version,
                manifest_sha256 = %id.manifest_sha256,
                files = package.files.len(),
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

    /// Read `pack`'s own part, trying a read that may succeed later again
    /// with growing pauses while a caller still waits. Once none waits, it
    /// ends as `loading`, whatever the last try's failure was.
    async fn run(
        self: &Arc<Self>,
        source: Arc<dyn PackSource>,
        pack: &PackRef,
        inflight: &Arc<Inflight>,
    ) -> OwnOutcome {
        let started = Instant::now();
        let mut pause = FIRST_RETRY;
        let mut reported = false;
        loop {
            let failure = match self.attempt(source.clone(), pack, inflight).await {
                Err(failure) if failure.retried => failure,
                outcome => return outcome,
            };
            if !inflight.wanted() {
                return Err(Failure::loading());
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
            tokio::select! {
                biased;
                () = inflight.abandoned() => return Err(Failure::loading()),
                () = tokio::time::sleep(pause) => {}
            }
            pause = (pause * 2).min(MAX_RETRY);
        }
    }

    /// A place to read in, waited for in order while someone still waits
    /// for the load.
    async fn slot(&self, inflight: &Inflight) -> Result<OwnedSemaphorePermit, Failure> {
        if !inflight.wanted() {
            return Err(Failure::loading());
        }
        tokio::select! {
            biased;
            () = inflight.abandoned() => Err(Failure::loading()),
            permit = self.slots.clone().acquire_owned() => {
                Ok(permit.expect("the loader never closes its slots"))
            }
        }
    }

    /// One whole read of `pack`'s own part, with every check that needs
    /// nothing but its bytes: the manifest's hash, strict parse and
    /// identity, the schema, the file list and its limits, every file's size
    /// and hash, the members the body names, and the texts.
    async fn attempt(
        self: &Arc<Self>,
        source: Arc<dyn PackSource>,
        pack: &PackRef,
        inflight: &Arc<Inflight>,
    ) -> OwnOutcome {
        let id = &pack.id;
        let refused = |refusal: super::Refusal| Failure::refused_by(id, &refusal);
        let _slot = self.slot(inflight).await?;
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
        // Parsed once, by the strict reader the compiled packs go through
        // too, and passed on as it is.
        let manifest = Package::read_manifest(&ck).map_err(|_| {
            Failure::check(
                "profile_schema_invalid",
                format!(
                    "{} {}: ck.json is not strict JSON: it does not parse, or it repeats a key",
                    id.name, id.version
                ),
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
        validate_manifest(&manifest).map_err(refused)?;
        let declared = declared_files(id, &manifest)?;
        if declared.iter().any(|(path, ..)| path == "ck.json") {
            return Err(Failure::check(
                "profile_schema_invalid",
                format!("{} {}: ck.json lists itself as a file", id.name, id.version),
            ));
        }
        validate_members(&manifest, None, ck.len()).map_err(refused)?;
        let files = read_files(source, pack, &declared, inflight).await?;
        let package = Package::from_manifest(&ck, manifest, files).map_err(refused)?;
        check_texts(id, &package)?;
        Ok(Arc::new(package))
    }
}

/// `failure` of the pack `failed`, as the request's pack sees it through
/// `path`, the packs whose parent chain led to `failed` (the request's pack
/// first): each says its parent could not be loaded. Nothing of it is
/// remembered for the packs on the path.
fn through(path: &[(PackRef, Arc<Package>)], failed: &PackId, failure: Failure) -> Failure {
    let mut failure = failure;
    let mut parent = failed.name.clone();
    for (pin, _) in path.iter().rev() {
        failure = Failure {
            reason: bounded(format!(
                "{} {}: its parent {parent} could not be loaded: {}",
                pin.id.name, pin.id.version, failure.reason
            )),
            remembered: false,
            ..failure
        };
        parent = pin.id.name.clone();
    }
    failure
}

/// `failure` of the last pack on `path`, a refusal of the chain this walk
/// is building, as the request's pack sees it.
fn refused_at(path: &[(PackRef, Arc<Package>)], failure: Failure) -> Failure {
    let (last, ancestors) = path.split_last().expect("a refusal follows a read pack");
    through(ancestors, &last.0.id, logged(&last.0.id, failure))
}

/// `failure` of the chain of `id`, written to the log as a read's failure
/// is: a chain's refusal is answered to its request and never remembered,
/// so this line is its only trace.
fn logged(id: &PackId, failure: Failure) -> Failure {
    tracing::warn!(
        pack = %id.name,
        version = %id.version,
        manifest_sha256 = %id.manifest_sha256,
        code = %failure.code,
        retried = failure.retried,
        "ck-mc: memory pack: loading it failed; nothing of it is kept or used"
    );
    failure
}

/// The checks of the chain `walked` as a whole, for the request's pack
/// `id`: every layer merged in order, and for a pack that is not abstract
/// the profile it loads to with everything its users build from it.
fn assemble(id: &PackId, walked: &Walked) -> Result<Held, Failure> {
    let refused = |refusal: super::Refusal| Failure {
        remembered: false,
        ..Failure::refused_by(id, &refusal)
    };
    let mut chain = walked
        .compiled
        .map(|at| bundled::packages()[..=at].to_vec())
        .unwrap_or_default();
    chain.extend(
        walked
            .path
            .iter()
            .rev()
            .map(|(_, package)| (**package).clone()),
    );
    let parts = walked.path.iter().map(|(_, part)| part.clone()).collect();
    let is_abstract = chain
        .last()
        .is_some_and(|package| package.env["body"]["abstract"] == true);
    let profile = if is_abstract {
        // An abstract pack is only ever a parent. Its chain is checked here
        // all the same; alone it would be refused as a chat's pack, so it
        // gets no profile.
        let manifests: Vec<&Value> = chain.iter().map(|package| &package.env).collect();
        match merge_chain(&manifests, validate_manifest) {
            Ok(_) => {}
            Err((_, refusal))
                if refusal.code == "profile_chain_invalid" && is_abstract_refusal(&refusal) => {}
            Err((_, refusal)) => return Err(refused(refusal)),
        }
        None
    } else {
        let profile = load_chain(&chain).map_err(refused)?;
        consumers(id, &profile).map_err(|failure| Failure {
            remembered: false,
            ..failure
        })?;
        Some(profile)
    };
    Ok(Held {
        chain,
        profile,
        parts,
    })
}

fn is_abstract_refusal(refusal: &super::Refusal) -> bool {
    refusal.detail == "an abstract profile cannot be an agent root"
}

/// Build what the module's users of a profile build from it, so a pack they
/// would refuse is refused here, before anyone is asked to install it:
/// every prompt document rendered once, every document each nightly task
/// reads rendered as its run renders it, and the summarizer's prompt set
/// with its calibration corpus parsed and the end of its decisions frame
/// found (`historian/turn-two.decisions`, after which the summarizer adds the
/// workspace rule). The
/// category list and each category's decay class are not built here: they
/// can't fail for a profile that loads. The schema gives every category of
/// every layer a string id, tag, stream and decay class, layers replace a
/// category only whole, and no `overrides` or `extend` path reaches one.
fn consumers(id: &PackId, profile: &Profile) -> Result<(), Failure> {
    inputs_outside_tasks(id, profile)?;
    render_all(profile).map_err(|refusal| Failure::refused_by(id, &refusal))?;
    render_tasks(profile).map_err(|refused| refused.failure(id))?;
    super::summary_prompts::SummaryPrompts::from_profile(profile).map_err(|_| {
        Failure::check(
            "prompt_invalid",
            format!(
                "{} {}: its summarizer prompts do not build (a prompt, the calibration corpus or the decisions frame)",
                id.name, id.version
            ),
        )
    })?;
    Ok(())
}

/// Drop the least recently used held entries beyond [`MAX_HELD`]. An entry
/// someone still holds (a caller, a chat, or a held chain built from an own
/// part) is never dropped, even if that leaves more than the limit.
fn evict(held: &mut HashMap<Key, (Entry, u64)>) {
    while held.len() > MAX_HELD {
        let unused = held
            .iter()
            .filter(|(_, (entry, _))| entry.unused())
            .min_by_key(|(_, (_, used))| *used)
            .map(|(key, _)| key.clone());
        match unused {
            Some(key) => {
                held.remove(&key);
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
                format!("ck.json gives no size for {}", path_text(path)),
            );
        };
        if size > MAX_FILE_BYTES {
            return refuse(
                "limit_file_bytes",
                format!(
                    "{} is {size} bytes, more than the {MAX_FILE_BYTES} one file of a memory pack may have",
                    path_text(path)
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
/// failure stops the others and nothing read is kept; so does the last
/// waiter leaving, apart from the reads already in flight.
async fn read_files(
    source: Arc<dyn PackSource>,
    pack: &PackRef,
    declared: &[(String, u64, String)],
    inflight: &Inflight,
) -> Result<BTreeMap<String, Vec<u8>>, Failure> {
    let mut pending = declared.iter().cloned();
    let mut running = tokio::task::JoinSet::new();
    let mut files = BTreeMap::new();
    loop {
        while running.len() < PARALLEL_READS {
            let Some((path, size, sha)) = pending.next() else {
                break;
            };
            if !inflight.wanted() {
                return Err(Failure::loading());
            }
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
                "{} {}: {}: its bytes do not have the SHA-256 ck.json gives",
                id.name,
                id.version,
                path_text(&path)
            ),
        ));
    }
    Ok((path, bytes))
}

/// Read the file at `path` whole, in pages by offset. With `expected`, the
/// file must have exactly that length (the size `ck.json` gives it);
/// without, it may have at most `most` bytes. Either is known from the
/// first page, so a file of the wrong length is refused before the rest of
/// it is read. A page must start where it was asked to and carry no byte
/// past the file's stated length.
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
            format!("{} {}: {}: {reason}", id.name, id.version, path_text(path)),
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
            || chunk.offset.saturating_add(chunk.bytes.len() as u64) > chunk.total
            || (chunk.bytes.is_empty() && offset < size)
        {
            return Err(wrong(
                "member_read_invalid",
                "Entorhinal served another part of it than was asked for".into(),
            ));
        }
        bytes.extend_from_slice(&chunk.bytes);
        if bytes.len() as u64 >= size {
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
            // Its text goes nowhere, so its line ends don't matter.
            .filter(|(path, _)| *path != CHANGELOG)
            .map(|(path, bytes)| (path.as_str(), bytes.as_slice())),
    );
    for (path, bytes) in files {
        if std::str::from_utf8(bytes).is_err() || bytes.contains(&b'\r') {
            return Err(Failure::check(
                "text_invalid",
                format!(
                    "{} {}: {} is not UTF-8 text with plain line ends",
                    id.name,
                    id.version,
                    path_text(path)
                ),
            ));
        }
    }
    Ok(())
}

/// Refuse a pack whose summarizer or main-agent document places a nightly
/// task's input frame. Only a task's run fills such a frame; any other
/// renderer would send the model the frame's sample text with its runtime
/// markers unfilled. The document and frame names quoted are the module's
/// own.
fn inputs_outside_tasks(id: &PackId, profile: &Profile) -> Result<(), Failure> {
    let inputs = super::input_frames();
    for document in super::documents_outside_tasks() {
        if profile.body["prompts"].get(document).is_none() {
            continue;
        }
        let placed = super::document_frames(profile, document)
            .map_err(|refusal| Failure::refused_by(id, &refusal))?;
        if let Some(frame) = inputs
            .iter()
            .find(|input| placed.contains(input.trim_start_matches("dreamer/")))
        {
            return Err(Failure::check(
                "prompt_invalid",
                format!(
                    "{} {}: its prompt document {document} places the frame {frame}, which only a nightly task's run fills",
                    id.name, id.version
                ),
            ));
        }
    }
    Ok(())
}

/// Render every prompt document of `profile` once, as the summarizer and
/// the nightly tasks would: a marker left unexpanded or a file that is not
/// text refuses the pack before any model could be sent it. The summarizer's
/// and the main agent's documents render without the tasks' input frames,
/// as the summarizer renders them.
fn render_all(profile: &Profile) -> super::Result<()> {
    let outside: BTreeSet<&str> = super::documents_outside_tasks().collect();
    let without_inputs = super::frames_outside_tasks();
    let documents: BTreeSet<&String> = profile.body["prompts"]
        .as_object()
        .into_iter()
        .flat_map(|documents| documents.keys())
        .collect();
    for document in documents {
        if outside.contains(document.as_str()) {
            render(profile, document, &without_inputs)?;
        } else {
            render(profile, document, FRAMES)?;
        }
    }
    Ok(())
}

/// Why a nightly task's documents fail a pack's check. The task id and the
/// document name are identifiers the schema's grammar checked; a reason
/// still quotes them only through [`id_text`].
enum TaskDocument {
    /// The task declares no document for a prompt role its run reads.
    Undeclared { task: String, role: &'static str },
    /// The run reads a document the pack does not have.
    Missing { task: String, document: String },
    /// The document does not render as the run renders it.
    Unrendered { task: String, document: String },
    /// A document the run reads places another run's input frame, which
    /// this run does not fill.
    Unfilled { task: String, frame: String },
    /// A document the run reads places an output contract other than its
    /// kind's own.
    OtherContract { task: String, frame: String },
}

impl TaskDocument {
    fn failure(&self, id: &PackId) -> Failure {
        let what = match self {
            Self::Undeclared { task, role } => format!(
                "its nightly task {} reads a prompt document for the role {role}, which the task does not declare",
                id_text(task)
            ),
            Self::Missing { task, document } => format!(
                "its nightly task {} reads the prompt document {}, which the pack does not have",
                id_text(task),
                id_text(document)
            ),
            Self::Unrendered { task, document } => format!(
                "its nightly task {}: the prompt document {} does not render",
                id_text(task),
                id_text(document)
            ),
            // The frame is one of the module's own frame names.
            Self::Unfilled { task, frame } => format!(
                "its nightly task {} places the frame {frame}, which its run does not fill",
                id_text(task)
            ),
            // The frame is one of the module's own frame names.
            Self::OtherContract { task, frame } => format!(
                "its nightly task {} places the output contract {frame}, which is not its own",
                id_text(task)
            ),
        };
        Failure::check(
            "prompt_invalid",
            format!("{} {}: {what}", id.name, id.version),
        )
    }
}

/// A task id or document name, quoted when it has the shape the schema
/// gives them, described otherwise.
fn id_text(name: &str) -> String {
    static GRAMMAR: LazyLock<Regex> =
        LazyLock::new(|| compile_regex(r"^[a-z0-9][a-z0-9:/._-]{0,127}$").unwrap());
    if GRAMMAR.is_match(name) {
        name.to_owned()
    } else {
        format!("a name of {} bytes that is not valid", name.len())
    }
}

/// Render every prompt document every nightly task `profile` would run
/// reads, as the task's run renders it. The documents come from the run's
/// own lookup ([`super::task_prompts::run_document`]) for every prompt
/// role the task's kind has. The system document renders with each other
/// role's document through the run's own function, with exactly the frame
/// the kind's run fills for that role ([`super::task_input`]) and the
/// runtime markers it fills ([`super::task_fills`]): the table the run
/// itself is held to. A document the run would read that is missing, one
/// that places an input frame this run does not fill or an output contract
/// other than its kind's own ([`super::task_contract`]), a marker no run
/// fills, or a stray opening bracket refuses the pack here instead of
/// failing every run after the pack was approved.
fn render_tasks(profile: &Profile) -> Result<(), TaskDocument> {
    use super::task_prompts::{document_prompts, run_document};
    let input_frames = super::input_frames();
    let contracts = super::output_contracts();
    for task in super::list(&profile.body, "tasks") {
        if !task["enabled"].as_bool().unwrap_or(true) {
            continue;
        }
        let kind = text(task, "kind");
        let id = text(task, "id");
        let values: Vec<(&str, &str)> = super::task_fills(kind)
            .unwrap_or_default()
            .iter()
            .map(|name| (*name, "value"))
            .collect();
        let document = |role: &'static str| {
            let Some(document) = run_document(kind, id, &task["prompts"], role) else {
                return Err(TaskDocument::Undeclared {
                    task: id.to_owned(),
                    role,
                });
            };
            if profile.body["prompts"].get(&document).is_none() {
                return Err(TaskDocument::Missing {
                    task: id.to_owned(),
                    document,
                });
            }
            Ok(document)
        };
        let system = document("system")?;
        for role in super::task_prompt_roles(kind).unwrap_or_default() {
            if role == "system" {
                continue;
            }
            let user = document(role)?;
            let unrendered = |document: &str| TaskDocument::Unrendered {
                task: id.to_owned(),
                document: document.to_owned(),
            };
            let Some(frame) = super::task_input(kind, role) else {
                return Err(unrendered(&user));
            };
            let own_contract = super::task_contract(kind);
            for placed_in in [&system, &user] {
                let placed = super::document_frames(profile, placed_in)
                    .map_err(|_| unrendered(placed_in))?;
                if let Some(other) = input_frames.iter().find(|input| {
                    **input != frame && placed.contains(input.trim_start_matches("dreamer/"))
                }) {
                    return Err(TaskDocument::Unfilled {
                        task: id.to_owned(),
                        frame: (*other).to_owned(),
                    });
                }
                if let Some(other) = contracts.iter().find(|contract| {
                    Some(**contract) != own_contract
                        && placed.contains(contract.trim_start_matches("dreamer/"))
                }) {
                    return Err(TaskDocument::OtherContract {
                        task: id.to_owned(),
                        frame: (*other).to_owned(),
                    });
                }
            }
            let inputs = [(frame, "input")];
            for (placed_in, pair) in [(&system, [&system, &system]), (&user, [&system, &user])] {
                if document_prompts(profile, kind, role, pair[0], pair[1], &inputs, &values)
                    .is_err()
                {
                    return Err(unrendered(placed_in));
                }
            }
        }
    }
    Ok(())
}

#[cfg(any(test, feature = "test-support"))]
#[path = "fetch_tests.rs"]
pub mod tests;

#[cfg(test)]
#[path = "fetch_bounds_tests.rs"]
mod bounds_tests;

#[cfg(test)]
#[path = "fetch_loop_tests.rs"]
mod loop_tests;

#[cfg(any(test, feature = "test-support"))]
#[path = "fetch_render_tests.rs"]
pub mod render_tests;
