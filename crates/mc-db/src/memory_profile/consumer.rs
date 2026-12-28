//! The module as Entorhinal's catalog consumer for memory packs: the two
//! operations Entorhinal calls on every memory-pack install once the module
//! declares [`CAPABILITY`].
//!
//! - `catalog_consumer.check {plan_id, packages[], agent_id?}`: each package
//!   is checked by the same rules a pack is loaded by (every byte, the schema
//!   and role, its parent, the limits). The answer is `{ok: true,
//!   card_section, package_asks?}`, or `{ok: false, refusals: [{package, reason}]}` so a
//!   pack the module would not use is refused before anything is pinned to
//!   it. A package that is one of the compiled packs is accepted without a
//!   read.
//! - `catalog_consumer.prefetch {generation_id, packages[], agent_id?}`: the
//!   packs are loaded and held, and the answer is `{ready: true}` only when
//!   every one of them is held; otherwise `{ready: false, refusals}`.
//!
//! Entorhinal waits at most 20 seconds for either answer and then refuses
//! the whole install, so the module bounds its loads at [`LOAD_BOUND`] and
//! answers with a reason before that. `agent_id` is accepted and not used,
//! and members this build does not know are ignored, as Entorhinal asks of
//! its consumers.

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use cortexkit_role_compaction::wire::Refusal;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::time::Instant;

use super::fetch::{Failure, Held, Loader, PackId, PackRef, PackSource};
use super::{list, text};

/// The capability whose declaration makes Entorhinal send this module
/// every memory-pack install.
pub const CAPABILITY: &str = "ck-catalog-consumer-memory-profile/v1";
pub const REPLACES_CAPABILITY: &str = "ck-catalog-consumer-check-replaces/v1";

/// A pack may carry its author's `CHANGELOG.md`. Older versions of this module
/// refuse such a pack, so it asks for this capability in its
/// `requires.capabilities` (written there as `cap/memory.changelog@1`), and
/// Entorhinal then says that the module is too old instead of asking it.
pub const CHANGELOG_CAPABILITY: &str = "cap-memory-changelog/v1";
/// The internal service Entorhinal calls the two operations on.
pub const SERVICE_ID: &str = "catalog-consumer";
pub const CHECK: &str = "catalog_consumer.check";
pub const PREFETCH: &str = "catalog_consumer.prefetch";
/// The operations of [`SERVICE_ID`].
pub const OPS: [&str; 2] = [CHECK, PREFETCH];
/// The package kind the capability is for.
pub const KIND: &str = "memory-profile";
/// How long the loads inside one call may take. Entorhinal gives up on a
/// call after 20 seconds and refuses the whole install; ending earlier lets
/// the answer say why.
pub(crate) const LOAD_BOUND: Duration = Duration::from_secs(15);
/// Most packages one request may name.
pub(crate) const MAX_PACKAGES: usize = 32;

/// One package of a plan or generation, as Entorhinal sends it. Members
/// this module does not read are left out and ignored.
#[derive(Clone, Debug, Deserialize)]
pub struct Package {
    #[serde(flatten)]
    pub pin: Pin,
    pub root: bool,
}

/// The fields that must agree with the active generation before reviewing an update.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
pub struct Pin {
    pub name: String,
    pub version: String,
    pub kind: String,
    pub manifest_sha256: String,
    pub archive_sha256: String,
}

impl Pin {
    fn pack(&self) -> PackRef {
        PackRef {
            id: PackId {
                name: self.name.clone(),
                version: self.version.clone(),
                manifest_sha256: self.manifest_sha256.clone(),
            },
            archive_sha256: self.archive_sha256.clone(),
        }
    }
}

#[derive(Debug, Deserialize)]
struct CheckPackage {
    #[serde(flatten)]
    package: Package,
    replaces: Option<Pin>,
    status: Option<String>,
}

/// `catalog_consumer.check`'s params.
#[derive(Debug, Deserialize)]
pub(crate) struct CheckParams {
    #[allow(dead_code)] // Accepted; the answer does not depend on it.
    pub plan_id: String,
    packages: Vec<CheckPackage>,
    /// The agent the plan installs for, when it is one. Accepted, not used.
    #[allow(dead_code)]
    #[serde(default)]
    pub agent_id: Option<String>,
}

/// `catalog_consumer.prefetch`'s params.
#[derive(Debug, Deserialize)]
pub(crate) struct PrefetchParams {
    pub generation_id: String,
    pub packages: Vec<Package>,
    /// The agent the generation installs for, when it is one. Accepted,
    /// not used.
    #[allow(dead_code)]
    #[serde(default)]
    pub agent_id: Option<String>,
}

/// Answer `method` with `params`, reading pack bytes from `source`. The active
/// generation is read only when a check has a replacement to verify.
pub async fn answer_with_active(
    loader: &Arc<Loader>,
    source: Arc<dyn PackSource>,
    method: &str,
    params: Value,
    active: impl Future<Output = Option<Vec<Package>>>,
) -> Result<Value, Refusal> {
    let invalid = || {
        Refusal::new(
            "invalid_params",
            format!("The {method} params do not decode."),
            None,
        )
    };
    // Dropped after the answer's own hold on its packs ends, even when the
    // caller stops waiting for it.
    let _trim = Trim(loader.as_ref());
    match method {
        CHECK => {
            let params: CheckParams = serde_json::from_value(params).map_err(|_| invalid())?;
            let packages: Vec<_> = params.packages.iter().map(|p| p.package.clone()).collect();
            admit(&packages)?;
            if params.packages.iter().any(|entry| {
                entry
                    .replaces
                    .as_ref()
                    .is_some_and(|pin| !pin.pack().valid())
            }) {
                return Err(invalid());
            }
            Ok(check(loader, source, &packages, &params.packages, active).await)
        }
        PREFETCH => {
            let params: PrefetchParams = match serde_json::from_value(params) {
                Ok(params) => params,
                Err(_) => {
                    let refusal = invalid();
                    tracing::info!(ready = false, reason = %refusal.message, "ck-mc: memory pack: prefetch params refused");
                    return Err(refusal);
                }
            };
            prefetch(loader, source, params).await
        }
        other => Err(Refusal::unknown_method(other)),
    }
}

#[cfg(any(test, feature = "test-support"))]
pub async fn answer(
    loader: &Arc<Loader>,
    source: Arc<dyn PackSource>,
    method: &str,
    params: Value,
) -> Result<Value, Refusal> {
    answer_with_active(loader, source, method, params, std::future::ready(None)).await
}

/// Trims the loader's held packs when dropped: the packs a request held
/// while it answered count towards the limit only while it runs.
pub struct Trim<'a>(pub &'a Loader);

impl Drop for Trim<'_> {
    fn drop(&mut self) {
        self.0.trim();
    }
}

/// Refuse a request whole, before anything is read or remembered, when it
/// is empty, carries more than [`MAX_PACKAGES`] packages, or names a package
/// whose name, version or hashes do not have the shape a pin's do. What
/// the module then holds for a request is bounded by constants, and every
/// name a reason quotes has passed its grammar.
fn admit(packages: &[Package]) -> Result<(), Refusal> {
    let refuse = |message: String| Refusal::new("invalid_params", message, None);
    if packages.is_empty() {
        return Err(refuse("The request names no package.".to_owned()));
    }
    if packages.len() > MAX_PACKAGES {
        return Err(refuse(format!(
            "The request names {} packages, more than the {MAX_PACKAGES} this module checks at once.",
            packages.len()
        )));
    }
    if let Some(at) = packages
        .iter()
        .position(|package| !package.pin.pack().valid())
    {
        return Err(refuse(format!(
            "Package {} of the request has a name, version or hash of another shape than a pin's.",
            at + 1
        )));
    }
    Ok(())
}

/// Every package loaded or refused, in the order sent, within one bound.
async fn load_all(
    loader: &Arc<Loader>,
    source: Arc<dyn PackSource>,
    packages: &[Package],
    deadline: Instant,
) -> Vec<(Package, Result<Arc<Held>, Failure>)> {
    let closure: Vec<PackRef> = packages.iter().map(|package| package.pin.pack()).collect();
    let mut outcomes = Vec::with_capacity(packages.len());
    for (package, pack) in packages.iter().zip(&closure) {
        let pin = &package.pin;
        let outcome = if pin.kind != KIND {
            Err(Failure {
                code: "kind_invalid".to_owned(),
                reason: format!(
                    "{} {} is not a memory pack: its kind is not {KIND}",
                    pin.name, pin.version
                ),
                retried: false,
                remembered: false,
            })
        } else {
            match loader.get(source.clone(), pack, &closure, deadline).await {
                Err(failure) if failure.code == "loading" => Err(Failure {
                    reason: format!(
                        "{} {} could not be read on this computer within {} seconds",
                        pin.name,
                        pin.version,
                        LOAD_BOUND.as_secs()
                    ),
                    ..failure
                }),
                // A root pack is the one a chat or an agent uses, so it must
                // load to a profile: an abstract pack is only ever a parent.
                // A compiled pack is accepted as it is.
                Ok(held)
                    if package.root && held.profile.is_none() && pack.id.compiled().is_none() =>
                {
                    Err(Failure {
                        code: "profile_chain_invalid".to_owned(),
                        reason: format!(
                            "{} {} is abstract: it can only be a pack other memory packs extend",
                            pin.name, pin.version
                        ),
                        retried: false,
                        remembered: false,
                    })
                }
                outcome => outcome,
            }
        };
        outcomes.push((package.clone(), outcome));
    }
    outcomes
}

async fn check(
    loader: &Arc<Loader>,
    source: Arc<dyn PackSource>,
    packages: &[Package],
    entries: &[CheckPackage],
    active: impl Future<Output = Option<Vec<Package>>>,
) -> Value {
    let deadline = Instant::now() + LOAD_BOUND;
    let replaced = match replacements(loader, &source, entries, active, deadline).await {
        Ok(replaced) => replaced,
        Err(refusal) => return json!({"ok": false, "refusals": [refusal]}),
    };
    let outcomes = load_all(loader, source, packages, deadline).await;
    let refusals = refusals(&outcomes);
    if !refusals.is_empty() {
        return json!({"ok": false, "refusals": refusals});
    }
    let held: Vec<&Held> = outcomes
        .iter()
        .filter_map(|(_, outcome)| outcome.as_ref().ok().map(|held| &**held))
        .collect();
    let roots: Vec<&Held> = outcomes
        .iter()
        .filter(|(package, _)| package.root)
        .filter_map(|(_, outcome)| outcome.as_ref().ok().map(|held| &**held))
        .collect();
    let described = if roots.is_empty() { &held } else { &roots };
    let mut reply = json!({"card_section": card_section(described), "ok": true});
    let asks: Vec<_> = entries
        .iter()
        .zip(replaced.iter().zip(held))
        .filter(|(entry, _)| entry.status.as_deref() != Some("present"))
        .map(|(entry, (old, new))| {
            let pin = &entry.package.pin;
            json!({"asks": old.as_ref().is_none_or(|old| asks_more(old, new)),
                "package": pin.name, "version": pin.version})
        })
        .collect();
    if !asks.is_empty() {
        reply["package_asks"] = json!(asks);
    }
    reply
}

async fn replacements(
    loader: &Arc<Loader>,
    source: &Arc<dyn PackSource>,
    entries: &[CheckPackage],
    active: impl Future<Output = Option<Vec<Package>>>,
    deadline: Instant,
) -> Result<Vec<Option<Arc<Held>>>, PackRefusal> {
    let Some(first) = entries.iter().find(|entry| entry.replaces.is_some()) else {
        return Ok(vec![None; entries.len()]);
    };
    let refuse = |entry: &CheckPackage, reason: &str| PackRefusal {
        package: entry.package.pin.name.clone(),
        reason: reason.into(),
    };
    let active = tokio::time::timeout_at(deadline, active)
        .await
        .ok()
        .flatten()
        .ok_or_else(|| {
            refuse(
                first,
                "replaced_package_unavailable: could not read the active memory-pack pins",
            )
        })?;
    let closure: Vec<_> = active
        .iter()
        .filter(|p| p.pin.kind == KIND)
        .map(|p| p.pin.pack())
        .collect();
    let mut replaced = Vec::with_capacity(entries.len());
    for entry in entries {
        let Some(pin) = &entry.replaces else {
            replaced.push(None);
            continue;
        };
        let mut current = active
            .iter()
            .filter(|p| p.pin.name == entry.package.pin.name);
        if pin.kind != KIND
            || entry.package.pin.kind != KIND
            || current.next().is_none_or(|p| p.pin != *pin)
            || current.next().is_some()
        {
            return Err(refuse(entry, "replaces_mismatch: the active memory pack does not match replaces by name, version, kind and both digests"));
        }
        let held = loader
            .get(source.clone(), &pin.pack(), &closure, deadline)
            .await
            .map_err(|_| {
                refuse(
                    entry,
                    "replaced_package_unavailable: could not load the replaced memory pack",
                )
            })?;
        replaced.push(Some(held));
    }
    Ok(replaced)
}

fn asks_more(old: &Held, new: &Held) -> bool {
    // Both layers matter: declarations can affect which memories are shared,
    // and inherited entries or overrides can change what the profile uses.
    let (Some(old_profile), Some(new_profile)) = (&old.profile, &new.profile) else {
        return true;
    };
    body_asks_more(&old.package().env["body"], &new.package().env["body"])
        || body_asks_more(&old_profile.body, &new_profile.body)
}

fn body_asks_more(old: &Value, new: &Value) -> bool {
    if [
        "extends",
        "role",
        "serves",
        "default_for",
        "retention",
        "archive",
    ]
    .iter()
    .any(|&field| old[field] != new[field])
    {
        return true;
    }
    let old_categories = category_restrictions(old);
    let new_categories = category_restrictions(new);
    if old_categories
        .iter()
        .any(|(id, restriction)| new_categories.get(id) != Some(restriction))
        || new_categories
            .iter()
            .any(|(id, restricted)| *restricted && !old_categories.contains_key(id))
    {
        return true;
    }
    task_ids(old, false) != task_ids(new, false) || task_ids(old, true) != task_ids(new, true)
}

fn category_restrictions(body: &Value) -> BTreeMap<&str, bool> {
    list(body, "categories")
        .iter()
        .map(|entry| {
            (
                text(entry, "id"),
                super::visibility::category_restricted(entry),
            )
        })
        .collect()
}

fn task_ids(body: &Value, enabled_only: bool) -> BTreeSet<&str> {
    list(body, "tasks")
        .iter()
        .filter(|task| !enabled_only || task_enabled(task))
        .map(|task| text(task, "id"))
        .collect()
}

fn task_enabled(task: &Value) -> bool {
    task["enabled"].as_bool().unwrap_or(true)
}

/// `{ready: true}` once every pack is held. A pack that could not be
/// loaded is an answer too, `{ready: false, refusals}` in the shape of a
/// refused check: Entorhinal keeps the generation unactivated and tries the
/// prefetch again later. Only a request that does not decode is an error.
async fn prefetch(
    loader: &Arc<Loader>,
    source: Arc<dyn PackSource>,
    params: PrefetchParams,
) -> Result<Value, Refusal> {
    let generation = params.generation_id;
    let held = hold_all(loader, source, &params.packages).await;
    if let Err(HoldError::Request(refusal)) = held {
        tracing::info!(%generation, packages = params.packages.len(), ready = false, reason = %refusal.message, "ck-mc: memory pack: prefetch request refused");
        return Err(refusal);
    }
    let packages: Vec<_> = params
        .packages
        .iter()
        .map(|p| (&p.pin.name, &p.pin.version))
        .collect();
    let ready = held.is_ok();
    let refusals = match &held {
        Err(HoldError::Packs(refusals)) => refusals.as_slice(),
        _ => &[],
    };
    tracing::info!(%generation, ?packages, ready, ?refusals, "ck-mc: memory pack: prefetch answered");
    Ok(if ready {
        json!({"ready": true})
    } else {
        json!({"ready": false, "refusals": refusals})
    })
}

pub enum HoldError {
    Request(Refusal),
    Packs(Vec<PackRefusal>),
}

/// Verify and load the exact package versions and hashes from Entorhinal.
/// Keep the returned holds alive until prefetch or activation reports success.
pub async fn hold_all(
    loader: &Arc<Loader>,
    source: Arc<dyn PackSource>,
    packages: &[Package],
) -> Result<Vec<Arc<Held>>, HoldError> {
    admit(packages).map_err(HoldError::Request)?;
    let outcomes = load_all(loader, source, packages, Instant::now() + LOAD_BOUND).await;
    let refusals = refusals(&outcomes);
    if !refusals.is_empty() {
        return Err(HoldError::Packs(refusals));
    }
    Ok(outcomes
        .into_iter()
        .map(|(_, held)| held.expect("no load refusals"))
        .collect())
}

/// `{package, reason}` for every package that could not be loaded.
#[derive(Debug, Serialize)]
pub struct PackRefusal {
    pub package: String,
    pub reason: String,
}

fn refusals(outcomes: &[(Package, Result<Arc<Held>, Failure>)]) -> Vec<PackRefusal> {
    outcomes
        .iter()
        .filter_map(|(package, outcome)| {
            outcome.as_ref().err().map(|failure| PackRefusal {
                package: package.pin.name.clone(),
                reason: failure.reason.clone(),
            })
        })
        .collect()
}

/// The memory categories and background maintenance tasks a chat using
/// `held` gets: its whole chain merged, parents included (a pack adds
/// entries with new ids and replaces a parent's entry only with `override:
/// true`; see `merge_entries` in `load.rs`). Only tasks that run by default
/// count: the nightly engine never runs a task its pack declares with
/// `enabled: false`, and no setting turns one on. An abstract pack has no
/// merged profile; it extends nothing, so its own entries are the whole set.
fn effective(held: &Held) -> (Vec<&Value>, Vec<&Value>) {
    let body = match &held.profile {
        Some(profile) => &profile.body,
        None => &held.package().env["body"],
    };
    (
        list(body, "categories").iter().collect(),
        list(body, "tasks")
            .iter()
            .filter(|task| task_enabled(task))
            .collect(),
    )
}

/// The kinds of the nightly tasks that chats using any of `held` get.
pub fn task_kinds(held: &[Arc<Held>]) -> BTreeSet<String> {
    held.iter()
        .flat_map(|held| effective(held).1)
        .map(|task| text(task, "kind").to_owned())
        .filter(|kind| !kind.is_empty())
        .collect()
}

/// How many of `entries` came from a pack other than `name` (a parent).
/// The merge marks each entry with the pack it came from (`_from`).
fn inherited(entries: &[&Value], name: &str) -> usize {
    entries
        .iter()
        .filter(|entry| entry["_from"].as_str().is_some_and(|from| from != name))
        .count()
}

/// The consent card's text for `packs`: one or two plain sentences built
/// only from what the module counted in the checked packs: the role a
/// manifest gives, how many memory categories and background maintenance
/// tasks a chat using the pack gets (parents included), and the name of the
/// pack it builds on with how many of those the parent brings. No text of a
/// pack goes into it, so a pack cannot write its own consent card. A request
/// naming no package is refused before a card is built.
pub(crate) fn card_section(packs: &[&Held]) -> String {
    if let [pack] = packs {
        let (categories, tasks) = effective(pack);
        let role = match pack.role() {
            Some(super::load::Role::Project) => "project ",
            Some(super::load::Role::Agent) => "agent ",
            Some(super::load::Role::Base) => "base ",
            None => "",
        };
        let name = text(&pack.package().env, "name");
        let parent = pack.extends().map(|parent| Brought {
            parent,
            categories: inherited(&categories, name),
            tasks: inherited(&tasks, name),
        });
        return one_pack_card(role, categories.len(), tasks.len(), parent);
    }
    // Several packs: the distinct entries of all of them, so a parent they
    // share is counted once.
    let mut categories = BTreeSet::new();
    let mut tasks = BTreeSet::new();
    for pack in packs {
        let (own_categories, own_tasks) = effective(pack);
        categories.extend(own_categories.iter().map(|entry| entry["id"].to_string()));
        tasks.extend(own_tasks.iter().map(|entry| entry["id"].to_string()));
    }
    let names: BTreeSet<&str> = packs
        .iter()
        .map(|pack| text(&pack.package().env, "name"))
        .collect();
    let parents: BTreeSet<&str> = packs
        .iter()
        .filter_map(|pack| pack.extends())
        .filter(|parent| !names.contains(parent))
        .collect();
    let parents: Vec<&str> = parents.into_iter().collect();
    packs_card(packs.len(), categories.len(), tasks.len(), &parents)
}

const CATEGORY: (&str, &str) = ("memory category", "memory categories");
const TASK: (&str, &str) = (
    "background maintenance task",
    "background maintenance tasks",
);

/// The pack one pack builds on, and how many of the categories and tasks a
/// chat gets come from it.
struct Brought<'a> {
    parent: &'a str,
    categories: usize,
    tasks: usize,
}

/// The card of one pack, from its counts. `role` is empty or a role word
/// followed by a space.
fn one_pack_card(role: &str, categories: usize, tasks: usize, parent: Option<Brought>) -> String {
    let first = format!(
        "This {role}memory pack has {} and {}.",
        counted(categories, CATEGORY),
        counted(tasks, TASK),
    );
    let Some(Brought {
        parent,
        categories,
        tasks,
    }) = parent
    else {
        return first;
    };
    let brought: Vec<String> = [(categories, "categories"), (tasks, "tasks")]
        .into_iter()
        .filter(|(count, _)| *count > 0)
        .map(|(count, what)| format!("{count} of the {what}"))
        .collect();
    match brought.as_slice() {
        [] => format!("{first} It builds on {parent}."),
        _ => format!(
            "{first} It builds on {parent}, which brings {}.",
            brought.join(" and ")
        ),
    }
}

/// The card of several packs, from their distinct counts and the packs they
/// build on that are not among them.
fn packs_card(packs: usize, categories: usize, tasks: usize, parents: &[&str]) -> String {
    let first = format!(
        "These {packs} memory packs have {} and {} together.",
        counted(categories, CATEGORY),
        counted(tasks, TASK),
    );
    match parents {
        [] => first,
        [parent] => format!("{first} They build on {parent}."),
        [rest @ .., last] => format!("{first} They build on {} and {last}.", rest.join(", ")),
    }
}

fn counted(count: usize, (one, many): (&str, &str)) -> String {
    match count {
        0 => format!("no {many}"),
        1 => format!("1 {one}"),
        n => format!("{n} {many}"),
    }
}

#[cfg(test)]
#[path = "consumer_asks_tests.rs"]
mod asks_tests;
#[cfg(test)]
#[path = "consumer_tests.rs"]
mod tests;
