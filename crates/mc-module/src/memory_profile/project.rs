//! Resolve the project pack that Entorhinal's folder record names. A chat's
//! agent metadata is separate: it cannot nominate a project pack.

use std::sync::Arc;

use cortexkit_project_identity::Presence;
use serde_json::Value;
use tokio::time::Instant;

use super::fetch::{Held, PackId, PackRef, PackSource};
use super::load::Role;
use super::resolve::{resolve, select};
use super::{bundled, Loader, MemoryContext, Profile};
use crate::memory_context::{ContextAnswer, ProjectContext};

pub(super) const RECORD: &str = "project_record";
pub(crate) const LOADING_REASON: &str = "This chat's memory pack is being read on this computer";
pub(crate) const NOT_HERE: &str = "This session's memory pack is not on this computer";

/// A checked chain, retained while a chat or a run uses it. Compare the
/// merged profile's digest rather than which cache entry supplied its bytes.
#[derive(Clone, Debug)]
pub(crate) struct Loaded(Arc<Held>);

impl Loaded {
    pub(crate) fn profile(&self) -> Option<&Profile> {
        self.0.profile.as_ref()
    }
}

impl PartialEq for Loaded {
    fn eq(&self, other: &Self) -> bool {
        self.profile().map(|p| &p.digest) == other.profile().map(|p| &p.digest)
    }
}

impl Eq for Loaded {}

pub(crate) struct CatalogRequest {
    pack: PackRef,
    parents: Vec<PackRef>,
}

impl CatalogRequest {
    /// Until the full chain is available, this context does not admit new
    /// memories. Neither the loading label nor the checked bytes are stored.
    pub(crate) async fn finish(
        &self,
        mut context: MemoryContext,
        loader: &Arc<Loader>,
        source: Arc<dyn PackSource>,
        deadline: Instant,
    ) -> MemoryContext {
        match loader
            .get(source, &self.pack, &self.parents, deadline)
            .await
        {
            Ok(held) => apply_loaded(&mut context, held),
            Err(error) if error.code == "loading" => reason(
                &mut context,
                "This computer did not finish reading the project's memory pack",
            ),
            Err(error) => reason(&mut context, error.reason),
        }
        context
    }
}

/// Construct the compiled/default or provisional outcome without any I/O.
/// Only a matching stamped project may apply the folder record.
pub(crate) fn prepare(
    project: ContextAnswer<ProjectContext>,
    stamped_project: Option<&str>,
) -> (MemoryContext, Option<CatalogRequest>) {
    let mut context = resolve(&project, &ContextAnswer::NotAnswering, &super::installed());
    let ContextAnswer::Answer(project) = project else {
        return (context, None);
    };
    if stamped_project.is_none() || context.project_id.as_deref() != stamped_project {
        return (context, None);
    }
    let Presence::Present(record) = project.project_pack else {
        return (context, None);
    };
    let value = serde_json::to_value(record).expect("project record JSON");
    if value["state"] != "set" {
        return (context, None);
    }
    let pack = value["pack"].clone();
    let target = reference(&pack);
    let compiled = target.as_ref().and_then(|pack| pack.id.compiled());
    context.profile.state = "unavailable".into();
    context.profile.name = None;
    context.profile.version = None;
    context.profile.digest = None;
    context.profile.candidates.clear();
    context.profile.resolution = Some(RECORD.into());
    context.profile.pin = Some(pack);
    context.category_ids = Some(Default::default());
    let origin = if compiled.is_some() {
        "built_in"
    } else {
        "catalog"
    };
    context.profile.pin.as_mut().expect("project pack")["origin"] = origin.into();
    if value["status"]["blocked"] == true {
        context.profile.state = "blocked".into();
        return (context, None);
    }
    if value["local"] != true {
        reason(&mut context, NOT_HERE);
        return (context, None);
    }
    let Some(parents) = value["dependencies"].as_array() else {
        reason(
            &mut context,
            "This computer does not yet know the memory pack's dependencies",
        );
        return (context, None);
    };
    let Some(pack) = target else {
        reason(
            &mut context,
            "This project's memory pack identity is invalid",
        );
        return (context, None);
    };
    if let Some(at) = compiled {
        match bundled::kept_chain(&bundled::packages()[..=at]) {
            Ok(profile) if profile.role == Some(Role::Project) => choose(&mut context, &profile),
            _ => reason(
                &mut context,
                "This memory pack cannot be used as a project pack",
            ),
        }
        return (context, None);
    }
    let parents = parents
        .iter()
        .filter(|parent| parent["local"] == true)
        .filter_map(reference)
        .collect();
    (context, Some(CatalogRequest { pack, parents }))
}

fn is_record(context: &MemoryContext) -> bool {
    context.profile.resolution.as_deref() == Some(RECORD)
}

pub(crate) fn origin(context: &MemoryContext) -> Option<&str> {
    is_record(context).then_some(())?;
    context.profile.pin.as_ref()?.get("origin")?.as_str()
}

pub(crate) fn reason_at(context: &MemoryContext) -> Option<&str> {
    is_record(context).then_some(())?;
    context.profile.pin.as_ref()?.get("reason")?.as_str()
}

fn reason(context: &mut MemoryContext, message: impl Into<String>) {
    if let Some(pin) = context.profile.pin.as_mut() {
        pin["reason"] = message.into().into();
    }
}

fn reference(pack: &Value) -> Option<PackRef> {
    let pack = PackRef {
        id: PackId {
            name: pack["name"].as_str()?.to_owned(),
            version: pack["version"].as_str()?.to_owned(),
            manifest_sha256: pack["manifest_sha256"].as_str()?.to_owned(),
        },
        archive_sha256: pack["archive_sha256"].as_str()?.to_owned(),
    };
    pack.valid().then_some(pack)
}

fn choose(context: &mut MemoryContext, profile: &Profile) {
    context.profile.state = "resolved".into();
    select(context, profile, RECORD);
}

fn apply_loaded(context: &mut MemoryContext, held: Arc<Held>) {
    match (held.role(), held.profile.as_ref()) {
        (Some(Role::Project), Some(profile)) => {
            choose(context, profile);
            context.loaded = Some(Loaded(held));
        }
        _ => reason(context, "This memory pack cannot be used as a project pack"),
    }
}

/// Hydrate a resolved row from the exact checked chain in this process only.
/// The manifest hash identifies the catalog root; the merged profile digest
/// also identifies the version of every parent that was used in the row.
pub(crate) fn attach_loaded(context: &mut MemoryContext, loader: &Loader) {
    if origin(context) != Some("catalog") || context.profile.state != "resolved" {
        return;
    }
    let Some(pin) = context.profile.pin.as_ref().and_then(reference) else {
        return;
    };
    let Some(digest) = context.profile.digest.as_deref() else {
        return;
    };
    context.loaded = loader.held_matching(&pin.id, Some(digest)).map(Loaded);
}
