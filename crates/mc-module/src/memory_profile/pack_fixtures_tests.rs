//! Memory packs and a fake Entorhinal for the loader's and the catalog
//! consumer's tests: packs built from the compiled ones and the
//! `@acme/memory-legal` fixture, served from in-memory archives.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Value};
use tokio::time::Instant;

use super::bundled;
use super::fetch::{Chunk, PackId, PackRef, PackSource, ReadError};
use super::{list, sha256, text};

/// A pack as Entorhinal would hold it: the reference a pin gives, and its
/// archive's files, `ck.json` among them.
#[derive(Clone, Debug)]
pub(crate) struct Built {
    pub pack: PackRef,
    pub files: BTreeMap<String, Vec<u8>>,
}

impl Built {
    pub(crate) fn id(&self) -> &PackId {
        &self.pack.id
    }
}

/// Build a pack from its manifest and files: the inventory in `files` is
/// recomputed from the files, `ck.json` is the manifest's compact JSON, and
/// the pin names its hash.
pub(crate) fn build(mut env: Value, files: BTreeMap<String, Vec<u8>>) -> Built {
    env["files"] = files
        .iter()
        .map(|(path, bytes)| json!({"path": path, "sha256": sha256(bytes), "bytes": bytes.len()}))
        .collect();
    built_as_is(env, files)
}

/// Build a pack whose manifest is kept exactly as given, inventory included.
pub(crate) fn built_as_is(env: Value, mut files: BTreeMap<String, Vec<u8>>) -> Built {
    let ck = serde_json::to_vec(&env).unwrap();
    let pack = PackRef {
        id: PackId {
            name: text(&env, "name").to_owned(),
            version: text(&env, "version").to_owned(),
            manifest_sha256: sha256(&ck),
        },
        archive_sha256: sha256(&[ck.as_slice(), b" archive"].concat()),
    };
    files.insert("ck.json".to_owned(), ck);
    Built { pack, files }
}

/// The `@acme/memory-legal` fixture: another publisher's pack with one
/// category and no nightly task, extending `@cortexkit/memory-base`.
pub(crate) fn legal_parts() -> (Value, BTreeMap<String, Vec<u8>>) {
    parts("acme-memory-legal")
}

/// The `@test/memory-desk` fixture: a pack for a project without code, whose
/// nightly tasks include one the bundled packs don't have (`verify`).
pub(crate) fn desk() -> Built {
    let (env, files) = parts("test-memory-desk");
    build(env, files)
}

fn parts(folder: &str) -> (Value, BTreeMap<String, Vec<u8>>) {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("testdata/memory_profile")
        .join(folder);
    let env: Value = serde_json::from_slice(&std::fs::read(root.join("ck.json")).unwrap()).unwrap();
    let files = list(&env, "files")
        .iter()
        .map(|file| {
            let path = text(file, "path");
            (path.to_owned(), std::fs::read(root.join(path)).unwrap())
        })
        .collect();
    (env, files)
}

/// The fixture as a pack, after `edit` changed its manifest.
pub(crate) fn legal(edit: impl FnOnce(&mut Value)) -> Built {
    let (mut env, files) = legal_parts();
    edit(&mut env);
    build(env, files)
}

/// The legal fixture as `@acme/memory-<short>` at `version`, its one
/// category moved into its own namespace and tag (so such packs stack on
/// each other), built on `parent` in `range`, or on the compiled base pack
/// when `parent` is the base pack's name.
pub(crate) fn stacked(short: &str, version: &str, parent: &str, range: &str) -> Built {
    let tag = format!("{}_RULES", short.to_uppercase().replace(['-', '.'], "_"));
    stacked_tagged(short, version, parent, range, &tag)
}

/// [`stacked`] with its category's tag set to `tag`.
pub(crate) fn stacked_tagged(
    short: &str,
    version: &str,
    parent: &str,
    range: &str,
    tag: &str,
) -> Built {
    let category = format!("acme.{short}:matter-rules");
    let (mut env, mut files) = legal_parts();
    let definition = "prompts/categories/matter-rules.historian.md";
    let written = String::from_utf8(files.remove(definition).unwrap()).unwrap();
    // Its own path, so a pack built on another of these reads its own file.
    let own = format!("prompts/categories/{short}.historian.md");
    files.insert(
        own.clone(),
        written.replace("MATTER_RULES", tag).into_bytes(),
    );
    env["body"]["categories"][0]["definition_file"] = json!(own);
    env["name"] = json!(format!("@acme/memory-{short}"));
    env["version"] = json!(version);
    env["body"]["categories"][0]["id"] = json!(category);
    env["body"]["categories"][0]["tag"] = json!(tag);
    env["body"]["retention"]["category_ttl_ms"] = json!({ category: null });
    if parent != text(&bundled::packages()[0].env, "name") {
        env["body"]["extends"] = json!(parent);
        env["requires"]["packages"] = json!({ parent: range });
    }
    build(env, files)
}

/// A compiled pack (0 base, 1 software) under another version.
pub(crate) fn compiled_at(at: usize, version: &str) -> Built {
    let package = &bundled::packages()[at];
    let mut env = package.env.clone();
    env["version"] = json!(version);
    build(env, package.files.clone())
}

/// The compiled pack at `at` exactly as compiled.
pub(crate) fn compiled(at: usize) -> PackRef {
    let package = &bundled::packages()[at];
    PackRef {
        id: PackId {
            name: text(&package.env, "name").to_owned(),
            version: text(&package.env, "version").to_owned(),
            manifest_sha256: bundled::pin_manifest_digest(package),
        },
        archive_sha256: "c".repeat(64),
    }
}

/// When a read was made, and of what.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Read {
    pub path: String,
    pub at: Instant,
}

/// A fake Entorhinal: serves the files of the archives it holds, refuses a
/// read when told to, and records every read.
#[derive(Default)]
pub(crate) struct Fake {
    archives: Mutex<HashMap<String, BTreeMap<String, Vec<u8>>>>,
    /// Errors served, in order, before a file's bytes are.
    queued: Mutex<HashMap<String, VecDeque<ReadError>>>,
    /// An error served for every read of a file.
    always: Mutex<HashMap<String, ReadError>>,
    /// A file whose bytes are served in place of the archive's.
    replaced: Mutex<HashMap<String, Vec<u8>>>,
    pub reads: Mutex<Vec<Read>>,
    /// How long each read takes.
    pub delay: Mutex<Duration>,
    /// Most bytes one read serves; 0 serves what was asked for.
    pub page: Mutex<u64>,
    /// Reads never answer.
    pub hang: std::sync::atomic::AtomicBool,
    in_flight: AtomicUsize,
    pub most_in_flight: AtomicUsize,
}

impl Fake {
    pub(crate) fn serving(packs: &[&Built]) -> Arc<Self> {
        let fake = Arc::new(Self::default());
        for pack in packs {
            fake.add(pack);
        }
        fake
    }

    pub(crate) fn add(&self, pack: &Built) {
        self.archives
            .lock()
            .unwrap()
            .insert(pack.pack.archive_sha256.clone(), pack.files.clone());
    }

    pub(crate) fn queue(&self, path: &str, errors: impl IntoIterator<Item = ReadError>) {
        self.queued
            .lock()
            .unwrap()
            .entry(path.to_owned())
            .or_default()
            .extend(errors);
    }

    pub(crate) fn always(&self, path: &str, error: ReadError) {
        self.always.lock().unwrap().insert(path.to_owned(), error);
    }

    pub(crate) fn heal(&self, path: &str) {
        self.always.lock().unwrap().remove(path);
        self.replaced.lock().unwrap().remove(path);
    }

    pub(crate) fn replace(&self, path: &str, bytes: Vec<u8>) {
        self.replaced.lock().unwrap().insert(path.to_owned(), bytes);
    }

    pub(crate) fn reads_of(&self, path: &str) -> Vec<Instant> {
        self.reads
            .lock()
            .unwrap()
            .iter()
            .filter(|read| read.path == path)
            .map(|read| read.at)
            .collect()
    }

    pub(crate) fn read_count(&self) -> usize {
        self.reads.lock().unwrap().len()
    }
}

#[async_trait::async_trait]
impl PackSource for Fake {
    async fn member(
        &self,
        archive_sha256: &str,
        path: &str,
        offset: u64,
        length: u64,
    ) -> Result<Chunk, ReadError> {
        self.reads.lock().unwrap().push(Read {
            path: path.to_owned(),
            at: Instant::now(),
        });
        if self.hang.load(Ordering::SeqCst) {
            std::future::pending::<()>().await;
        }
        let now = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
        self.most_in_flight.fetch_max(now, Ordering::SeqCst);
        let delay = *self.delay.lock().unwrap();
        if !delay.is_zero() {
            tokio::time::sleep(delay).await;
        }
        self.in_flight.fetch_sub(1, Ordering::SeqCst);
        if let Some(error) = self
            .queued
            .lock()
            .unwrap()
            .get_mut(path)
            .and_then(VecDeque::pop_front)
        {
            return Err(error);
        }
        if let Some(error) = self.always.lock().unwrap().get(path) {
            return Err(error.clone());
        }
        let bytes = match self.replaced.lock().unwrap().get(path) {
            Some(bytes) => bytes.clone(),
            None => self
                .archives
                .lock()
                .unwrap()
                .get(archive_sha256)
                .and_then(|files| files.get(path))
                .cloned()
                .ok_or_else(|| ReadError::Refused("member_not_found".to_owned()))?,
        };
        let total = bytes.len() as u64;
        let start = offset.min(total) as usize;
        let page = *self.page.lock().unwrap();
        let length = if page == 0 { length } else { length.min(page) };
        let end = (offset + length).min(total) as usize;
        Ok(Chunk {
            bytes: bytes[start..end].to_vec(),
            offset,
            total,
        })
    }
}

/// A source no test may read from.
pub(crate) struct NoReads;

#[async_trait::async_trait]
impl PackSource for NoReads {
    async fn member(&self, _: &str, path: &str, _: u64, _: u64) -> Result<Chunk, ReadError> {
        panic!("{path} was read, but no read was expected");
    }
}

/// A deadline no test reaches.
pub(crate) fn far() -> Instant {
    Instant::now() + Duration::from_secs(24 * 60 * 60)
}
