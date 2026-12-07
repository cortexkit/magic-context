//! The module as Entorhinal's catalog consumer for memory packs: the two
//! operations Entorhinal calls on every memory-pack install once the module
//! declares [`CAPABILITY`].
//!
//! - `catalog_consumer.check {plan_id, packages[], agent_id?}`: each package
//!   is checked by the same rules a pack is loaded by (every byte, the schema
//!   and role, its parent, the limits). The answer is `{ok: true,
//!   card_section}`, or `{ok: false, refusals: [{package, reason}]}` so a
//!   pack the module would not use is refused before anything is pinned to
//!   it. A package that is one of the compiled packs is accepted without a
//!   read.
//! - `catalog_consumer.prefetch {generation_id, packages[], agent_id?}`: the
//!   packs are loaded and held, and the answer is `{ready: true}` only when
//!   every one of them is held; otherwise a refusal.
//!
//! Entorhinal waits at most 20 seconds for either answer and then refuses
//! the whole install, so the module bounds its loads at [`LOAD_BOUND`] and
//! answers with a reason before that. `agent_id` is accepted and not used,
//! and members this build does not know are ignored, as Entorhinal asks of
//! its consumers.

use std::sync::Arc;
use std::time::Duration;

use cortexkit_role_compaction::wire::Refusal;
use serde::Deserialize;
use serde_json::{json, Value};

use super::fetch::{own_counts, Failure, Held, Loader, PackId, PackRef, PackSource};

/// The capability whose declaration makes Entorhinal send this module
/// every memory-pack install.
pub(crate) const CAPABILITY: &str = "ck-catalog-consumer-memory-profile/v1";
/// The internal service Entorhinal calls the two operations on.
pub(crate) const SERVICE_ID: &str = "catalog-consumer";
pub(crate) const CHECK: &str = "catalog_consumer.check";
pub(crate) const PREFETCH: &str = "catalog_consumer.prefetch";
/// The operations of [`SERVICE_ID`].
pub(crate) const OPS: [&str; 2] = [CHECK, PREFETCH];
/// The package kind the capability is for.
pub(crate) const KIND: &str = "memory-profile";
/// How long the loads inside one call may take. Entorhinal gives up on a
/// call after 20 seconds and refuses the whole install; ending earlier lets
/// the answer say why.
pub(crate) const LOAD_BOUND: Duration = Duration::from_secs(15);

/// One package of a plan or generation, as Entorhinal sends it. Members
/// this module does not read are left out and ignored.
#[derive(Clone, Debug, Deserialize)]
pub(crate) struct Package {
    pub name: String,
    pub version: String,
    pub kind: String,
    pub manifest_sha256: String,
    pub archive_sha256: String,
    pub root: bool,
}

impl Package {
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

/// `catalog_consumer.check`'s params.
#[derive(Debug, Deserialize)]
pub(crate) struct CheckParams {
    #[allow(dead_code)] // Accepted; the answer does not depend on it.
    pub plan_id: String,
    pub packages: Vec<Package>,
    /// The agent the plan installs for, when it is one. Accepted, not used.
    #[allow(dead_code)]
    #[serde(default)]
    pub agent_id: Option<String>,
}

/// `catalog_consumer.prefetch`'s params.
#[derive(Debug, Deserialize)]
pub(crate) struct PrefetchParams {
    #[allow(dead_code)] // Accepted; the answer does not depend on it.
    pub generation_id: String,
    pub packages: Vec<Package>,
    /// The agent the generation installs for, when it is one. Accepted,
    /// not used.
    #[allow(dead_code)]
    #[serde(default)]
    pub agent_id: Option<String>,
}

/// Answer `method` with `params`, reading pack bytes from `source`.
pub(crate) async fn answer(
    loader: &Arc<Loader>,
    source: Arc<dyn PackSource>,
    method: &str,
    params: Value,
) -> Result<Value, Refusal> {
    let invalid = |_| {
        Refusal::new(
            "invalid_params",
            format!("The {method} params do not decode."),
            None,
        )
    };
    match method {
        CHECK => {
            let params: CheckParams = serde_json::from_value(params).map_err(invalid)?;
            Ok(check(loader, source, &params.packages).await)
        }
        PREFETCH => {
            let params: PrefetchParams = serde_json::from_value(params).map_err(invalid)?;
            prefetch(loader, source, &params.packages).await
        }
        other => Err(Refusal::unknown_method(other)),
    }
}

/// Every package loaded or refused, in the order sent, within one bound.
async fn load_all(
    loader: &Arc<Loader>,
    source: Arc<dyn PackSource>,
    packages: &[Package],
) -> Vec<(Package, Result<Arc<Held>, Failure>)> {
    let deadline = tokio::time::Instant::now() + LOAD_BOUND;
    let closure: Vec<PackRef> = packages.iter().map(Package::pack).collect();
    let mut outcomes = Vec::with_capacity(packages.len());
    for (package, pack) in packages.iter().zip(&closure) {
        let outcome = if package.kind != KIND {
            Err(Failure {
                code: "kind_invalid".to_owned(),
                reason: format!(
                    "{} {} is a {} package, not a memory pack",
                    package.name, package.version, package.kind
                ),
                retried: false,
                remembered: false,
            })
        } else {
            match loader.get(source.clone(), pack, &closure, deadline).await {
                Err(failure) if failure.code == "loading" => Err(Failure {
                    reason: format!(
                        "{} {} could not be read on this computer within {} seconds",
                        package.name,
                        package.version,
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
                            package.name, package.version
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

async fn check(loader: &Arc<Loader>, source: Arc<dyn PackSource>, packages: &[Package]) -> Value {
    let outcomes = load_all(loader, source, packages).await;
    let refusals: Vec<Value> = outcomes
        .iter()
        .filter_map(|(package, outcome)| {
            outcome
                .as_ref()
                .err()
                .map(|failure| json!({"package": package.name, "reason": failure.reason}))
        })
        .collect();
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
    let described = if roots.is_empty() { held } else { roots };
    json!({"ok": true, "card_section": card_section(&described)})
}

async fn prefetch(
    loader: &Arc<Loader>,
    source: Arc<dyn PackSource>,
    packages: &[Package],
) -> Result<Value, Refusal> {
    let outcomes = load_all(loader, source, packages).await;
    let refusals: Vec<Value> = outcomes
        .iter()
        .filter_map(|(package, outcome)| {
            outcome
                .as_ref()
                .err()
                .map(|failure| json!({"package": package.name, "reason": failure.reason}))
        })
        .collect();
    if refusals.is_empty() {
        return Ok(json!({"ready": true}));
    }
    Err(Refusal::new(
        "pack_unavailable",
        "A memory pack of this generation could not be loaded on this computer.",
        Some(json!({"refusals": refusals})),
    ))
}

/// The consent card's text for `packs`: one or two plain sentences built
/// only from what the module counted in the checked packs (their role, how
/// many memory categories and nightly tasks each defines itself, and the
/// name of the pack each extends). No text of a pack goes into it, so a pack
/// cannot write its own consent card.
pub(crate) fn card_section(packs: &[&Held]) -> String {
    let counts = |held: &Held| own_counts(held.package());
    if let [pack] = packs {
        let (categories, tasks) = counts(pack);
        let role = match pack.role() {
            Some(super::load::Role::Project) => "project ",
            Some(super::load::Role::Agent) => "agent ",
            Some(super::load::Role::Base) => "base ",
            None => "",
        };
        let extends = match pack.extends() {
            Some(parent) => format!("It extends {parent}."),
            None => "It extends no other pack.".to_owned(),
        };
        return format!(
            "This {role}memory pack defines {} and {}. {extends}",
            counted(categories, "memory category", "memory categories"),
            counted(tasks, "nightly task", "nightly tasks"),
        );
    }
    let (categories, tasks) = packs.iter().fold((0, 0), |(c, t), pack| {
        let (categories, tasks) = counts(pack);
        (c + categories, t + tasks)
    });
    let mut parents: Vec<&str> = packs.iter().filter_map(|pack| pack.extends()).collect();
    parents.sort_unstable();
    parents.dedup();
    let extends = match parents.as_slice() {
        [] => "None of them extends another pack.".to_owned(),
        [parent] => format!("They extend {parent}."),
        [rest @ .., last] => format!("They extend {} and {last}.", rest.join(", ")),
    };
    format!(
        "These {} memory packs define {} and {} together. {extends}",
        packs.len(),
        counted(categories, "memory category", "memory categories"),
        counted(tasks, "nightly task", "nightly tasks"),
    )
}

fn counted(count: usize, one: &str, many: &str) -> String {
    match count {
        0 => format!("no {many}"),
        1 => format!("1 {one}"),
        n => format!("{n} {many}"),
    }
}

#[cfg(test)]
#[path = "consumer_tests.rs"]
mod tests;
