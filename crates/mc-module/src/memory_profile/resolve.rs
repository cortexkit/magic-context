use std::borrow::Cow;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::load::Role;
use super::{bundled, list, text, Package, Profile};
use crate::memory_context::{ContextAnswer, ProjectContext, SessionContext};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProfilePin {
    pub name: Option<String>,
    pub version: Option<String>,
    pub digest: Option<String>,
    pub resolution: Option<String>,
    pub state: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pin: Option<Value>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub candidates: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryContext {
    pub profile: ProfilePin,
    /// Each tag of the chosen profile's categories and its category id,
    /// frozen when the session's context was resolved. A context stored by
    /// an older module also maps the older tag names its profile knew.
    #[serde(default)]
    pub category_ids: Option<std::collections::BTreeMap<String, String>>,
    pub project_id: Option<String>,
    pub workspace_id: Option<String>,
    /// Own-memory authority comes from this process's Setup, not a saved pack.
    #[serde(skip)]
    pub(crate) workspace_head: Option<crate::memory_context::WorkspaceHead>,
    pub domain: Option<String>,
    pub members_digest: Option<String>,
    pub stamp: Value,
    pub snapshot_digest: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub catalog_generations: Vec<Value>,
    /// Entorhinal refused the session's agent as gone (retired or merged)
    /// when this context was resolved. Such a session is not recorded for
    /// the agent again ([`crate::retire::record_setup`]): its chats were
    /// deleted with the agent. Left out of the stored JSON when false, so a
    /// context stored before this field existed reads and writes the same
    /// bytes. Set only from a fresh refusal; it goes when the context is
    /// resolved again from an answer that is not `gone`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub agent_gone: bool,
    /// The agent's metadata could not be read. A stored row with no marker
    /// counts as answered; the folder's pack still has its own read cadence.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) session_read_incomplete: bool,
    /// Checked catalog bytes stay with the chat or run that uses them. A
    /// stored row can name them, but cannot supply them after a restart.
    #[serde(skip)]
    pub(crate) loaded: Option<super::project::Loaded>,
    /// A loading indicator is local to this process. The stored outcome
    /// remains unavailable until the complete pack is checked.
    #[serde(skip)]
    pub(crate) loading: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) ignored_project_pins: Vec<String>,
}

impl MemoryContext {
    pub(crate) fn reads_answered(&self) -> bool {
        self.profile.state != "entorhinal_not_answering" && !self.session_read_incomplete
    }

    pub(crate) fn needs_resolve(&self) -> bool {
        self.lacks_pack() || (self.profile.state != "blocked" && !self.reads_answered())
    }

    /// A pack was chosen, and its text isn't here.
    pub(crate) fn lacks_pack(&self) -> bool {
        self.profile.state != "blocked"
            && (self.profile.state == "unavailable" || chosen_pack_missing(self))
    }

    /// An unrelated registry commit changes the stamp and snapshot digest.
    /// Neither changes the pack, its write authority, or where the chat files
    /// memories, so neither should make the stored row more recent.
    pub(crate) fn same_outcome(&self, other: &Self) -> bool {
        self.profile == other.profile
            && self.category_ids == other.category_ids
            && self.project_id == other.project_id
            && self.workspace_id == other.workspace_id
            && self.workspace_head == other.workspace_head
            && self.domain == other.domain
            && self.agent_gone == other.agent_gone
            && self.session_read_incomplete == other.session_read_incomplete
            && self.ignored_project_pins == other.ignored_project_pins
    }
}

pub(crate) fn resolve(
    project: &ContextAnswer<ProjectContext>,
    session: &ContextAnswer<SessionContext>,
    installed: &[Profile],
) -> MemoryContext {
    let mut context = MemoryContext {
        profile: ProfilePin {
            name: None,
            version: None,
            digest: None,
            resolution: None,
            state: "resolved".into(),
            pin: None,
            candidates: vec![],
        },
        category_ids: Some(Default::default()),
        project_id: None,
        workspace_id: None,
        workspace_head: None,
        domain: None,
        members_digest: None,
        stamp: Value::Null,
        snapshot_digest: None,
        catalog_generations: vec![],
        agent_gone: false,
        session_read_incomplete: false,
        loaded: None,
        loading: false,
        ignored_project_pins: Vec::new(),
    };
    let ContextAnswer::Answer(reply) = project else {
        select(
            &mut context,
            &bundled::swe().expect("bundled SWE"),
            "bundled_default",
        );
        context.profile.state = "entorhinal_not_answering".into();
        return context;
    };
    let value = serde_json::to_value(reply).expect("project reply JSON");
    context.project_id = value["project_id"].as_str().map(str::to_owned);
    context.workspace_id = value["workspace_id"].as_str().map(str::to_owned);
    context.domain = value["domain"].as_str().map(str::to_owned);
    context.members_digest = value["members_digest"].as_str().map(str::to_owned);
    context.stamp = value["stamp"].clone();
    context.snapshot_digest = Some(crate::memory_context::snapshot_digest(reply));
    let mut pins = vec![];
    if let ContextAnswer::Answer(session) = session {
        context.catalog_generations = serde_json::to_value(&session.catalog_generations)
            .expect("catalog generations JSON")
            .as_array()
            .unwrap()
            .clone();
        for pin in &session.pins {
            let value = serde_json::to_value(pin).expect("pin JSON");
            // A base pack supplies shared content and cannot be selected on its own.
            if value["kind"] != "memory-profile" || value["role"] == "base" {
                continue;
            }
            if !pins.iter().any(|p: &Value| {
                p["name"] == value["name"]
                    && p["version"] == value["version"]
                    && p["manifest_sha256"] == value["manifest_sha256"]
            }) {
                pins.push(value);
            }
        }
    }
    // Agent packs are not applied yet, so resolve the project's pack as if
    // the agent part were missing.
    let single_pin = pins.len() == 1;
    pins.retain(|pin| {
        if installed_pin(pin, installed).is_some_and(|p| p.role == Some(Role::Agent)) {
            if single_pin {
                context.profile.pin = Some(pin.clone());
            }
            false
        } else {
            true
        }
    });
    if pins.len() > 1 {
        context.profile.state = "conflict".into();
        context.profile.candidates = pins.iter().map(|p| text(p, "name").into()).collect();
        return context;
    }
    if let Some(pin) = pins.first() {
        context.profile.pin = Some(pin.clone());
        if pin["status"].is_null() {
            tracing::info!(
                profile = %text(pin, "name"),
                "ck-mc: memory-profile pin has no registry status record"
            );
        }
        if pin["status"]["blocked"] == true {
            if context
                .domain
                .as_deref()
                .is_none_or(|d| d == "@cortexkit/domain-software")
            {
                let source = if context.domain.is_none() {
                    "bundled_default"
                } else {
                    "domain_default"
                };
                select(&mut context, &bundled::swe().expect("bundled SWE"), source);
            } else {
                context.profile.state = "blocked".into();
                context.profile.pin = Some(pin.clone());
            }
            return context;
        }
        let packages = bundled::packages();
        let matching_bundle = packages.iter().position(|p| {
            p.env["name"] == pin["name"]
                && p.env["version"] == pin["version"]
                && pin["manifest_sha256"] == bundled::pin_manifest_digest(p)
        });
        if let Some(at) = matching_bundle {
            let package = &packages[at];
            // The chain is the packages before the first one of this name, then
            // this one. Bundled names are distinct, so that is the shared
            // prefix ending here, and nothing needs copying.
            let first = packages
                .iter()
                .position(|p| p.env["name"] == package.env["name"])
                .unwrap_or(at);
            let chain: Cow<[Package]> = if first == at {
                Cow::Borrowed(&packages[..=at])
            } else {
                Cow::Owned(packages[..first].iter().chain([package]).cloned().collect())
            };
            if let Some(profile) = bundled::kept_chain(&chain)
                .ok()
                .filter(|p| is_project_role(p.role))
            {
                select(&mut context, &profile, "agent_pin");
                return context;
            }
        }
        if let Some(profile) = installed_pin(pin, installed).filter(|p| is_project_role(p.role)) {
            select(&mut context, profile, "agent_pin");
            return context;
        }
        context.profile.state = "unavailable".into();
        context.profile.pin = Some(pin.clone());
        return context;
    }
    // A persona without a memory-profile pin does not nominate a profile.
    match resolve_project_default(context.domain.as_deref(), installed) {
        ProjectDefault::Chosen {
            profile,
            selected_by,
        } => select(&mut context, &profile, selected_by),
        ProjectDefault::Unresolved => context.profile.state = "unresolved".into(),
        ProjectDefault::Conflict(candidates) => {
            context.profile.state = "conflict".into();
            context.profile.candidates = candidates;
        }
    }
    context
}

pub(super) enum ProjectDefault<'a> {
    Chosen {
        profile: Cow<'a, Profile>,
        selected_by: &'static str,
    },
    Unresolved,
    Conflict(Vec<String>),
}

/// Choose the project pack when no stored choice or persona pin applies.
pub(super) fn resolve_project_default<'a>(
    domain: Option<&str>,
    installed: &'a [Profile],
) -> ProjectDefault<'a> {
    let swe = bundled::swe().expect("bundled SWE");
    let Some(domain) = domain else {
        return ProjectDefault::Chosen {
            profile: Cow::Owned(swe),
            selected_by: "bundled_default",
        };
    };
    let mut candidates: Vec<_> = installed
        .iter()
        .map(Cow::Borrowed)
        .chain([Cow::Owned(swe)])
        .filter(|p| {
            is_project_role(p.role)
                && list(&p.body, "default_for").iter().any(|d| d == domain)
                && list(&p.body, "serves").iter().any(|d| d == domain)
        })
        .collect();
    candidates
        .sort_by(|a, b| (&a.name, &a.version, &a.digest).cmp(&(&b.name, &b.version, &b.digest)));
    candidates.dedup_by(|a, b| a.name == b.name && a.version == b.version && a.digest == b.digest);
    match candidates.len() {
        0 => ProjectDefault::Unresolved,
        1 => ProjectDefault::Chosen {
            profile: candidates.pop().unwrap(),
            selected_by: "domain_default",
        },
        _ => ProjectDefault::Conflict(candidates.into_iter().map(|p| p.name.clone()).collect()),
    }
}

fn is_project_role(role: Option<Role>) -> bool {
    matches!(role, None | Some(Role::Project))
}

fn installed_pin<'a>(pin: &Value, installed: &'a [Profile]) -> Option<&'a Profile> {
    let name = text(pin, "name");
    if installed.is_empty() || bundled_position(name).is_some() {
        return None;
    }
    installed.iter().find(|p| {
        p.name == name
            && p.version == text(pin, "version")
            && p.packages
                .last()
                .is_some_and(|p| pin["manifest_sha256"] == bundled::pin_manifest_digest(p))
    })
}

/// The profile a session's prompts render from: the one its memory context
/// chose, or the bundled coding profile when it chose none (no context yet, or
/// a pin that is in conflict, blocked, unavailable or unresolved) or chose
/// a pack that is not bundled and for which the checked chain isn't loaded,
/// or names a pack that can't be used for a project. A checked chain takes
/// precedence over the compiled pack of the same name. When the exact
/// chain isn't in memory, a stored bundled name still uses the version this
/// build ships. This does not admit writes under a fresh refusal.
///
/// [`installed`]: super::installed
pub(crate) fn prompt_profile(context: Option<&MemoryContext>) -> super::Result<Profile> {
    let Some(context) = context else {
        return bundled::swe();
    };
    let pin = &context.profile;
    if let Some(profile) = context.loaded.as_ref().and_then(|loaded| loaded.profile()) {
        return Ok(profile.clone());
    }
    if let Some(at) = pin.name.as_deref().and_then(bundled_position) {
        return bundled::kept_chain(&bundled::packages()[..=at]);
    }
    match installed_pack(pin).filter(|p| is_project_role(p.role)) {
        Some(profile) => Ok(profile),
        None => bundled::swe(),
    }
}

/// A checked reader chain, without the fallback used for rendering prompts.
pub(super) fn checked_packages(context: &MemoryContext) -> Option<&[Package]> {
    if let Some(profile) = context.loaded.as_ref().and_then(|loaded| loaded.profile()) {
        return Some(&profile.packages);
    }
    let pin = &context.profile;
    if !matches!(pin.state.as_str(), "resolved" | "entorhinal_not_answering") {
        return None;
    }
    let at = bundled_position(pin.name.as_deref()?)?;
    static DIGESTS: std::sync::LazyLock<Vec<Option<String>>> = std::sync::LazyLock::new(|| {
        let packages = bundled::packages();
        (0..packages.len())
            .map(|at| {
                bundled::kept_chain(&packages[..=at])
                    .ok()
                    .map(|profile| profile.digest)
            })
            .collect()
    });
    let checked = DIGESTS[at].as_deref()?;
    (pin.digest.as_deref() == Some(checked)).then(|| &bundled::packages()[..=at])
}

/// Where the bundled package named `name` is among the bundled packages.
/// Bundled names are distinct, so its chain is the packages up to it.
fn bundled_position(name: &str) -> Option<usize> {
    bundled::packages()
        .iter()
        .position(|package| package.env["name"] == name)
}

/// The bundled pack's identity in this build. Like the prompt selection, a
/// stored bundled name uses the version shipped now, not the old pin version.
pub(crate) fn bundled_identity(name: Option<&str>) -> Option<(&'static str, &'static str)> {
    let packages = bundled::packages();
    let package = match name {
        Some(name) => &packages[bundled_position(name)?],
        None => packages.last()?,
    };
    Some((
        package.env["name"].as_str()?,
        package.env["version"].as_str()?,
    ))
}

/// The installed profile with exactly the name, version and digest `pin`
/// names.
pub(super) fn installed_pack(pin: &ProfilePin) -> Option<Profile> {
    let (name, version, digest) = (
        pin.name.as_ref()?,
        pin.version.as_ref()?,
        pin.digest.as_ref()?,
    );
    super::installed().into_iter().find(|profile| {
        (&profile.name, &profile.version, &profile.digest) == (name, version, digest)
    })
}

pub(crate) fn stored_project_role_refusal(context: &MemoryContext) -> Option<&'static str> {
    match installed_pack(&context.profile)?.role? {
        Role::Project => None,
        Role::Agent => Some("This session's stored memory pack has role agent and cannot be a project's memory pack"),
        Role::Base => Some("This session's stored memory pack has role base and cannot be a project's memory pack"),
    }
}

/// Whether `context` chose a pack that is not bundled and that this computer
/// can't use, exactly as chosen, to write memories, so the session writes
/// nothing, as for a pack that is not on this computer. Two cases:
/// - no installed pack has the name, version and digest it names: the
///   session's prompts render from the bundled coding pack
///   ([`prompt_profile`]), which must never take the chosen pack's place for
///   a write;
/// - the pack is installed, but the tag-to-id lookup frozen with the choice
///   (`category_ids`) is missing or doesn't give each of its categories its
///   id: the prompts still render from that pack, but a context in that
///   shape is not one the choice makes, so it is not trusted to write.
///
/// A bundled pack is always on this computer, at the version this build
/// ships, so a context naming one is never missing it, with or without its
/// lookup.
pub(crate) fn chosen_pack_missing(context: &MemoryContext) -> bool {
    let pin = &context.profile;
    let Some(name) = pin.name.as_deref() else {
        return false;
    };
    if bundled_position(name).is_some() {
        return false;
    }
    let profile = context.loaded.as_ref().and_then(|loaded| loaded.profile());
    let installed;
    let profile = if let Some(profile) = profile {
        profile
    } else if let Some(profile) = installed_pack(pin) {
        installed = profile;
        &installed
    } else {
        return true;
    };
    let Some(ids) = context.category_ids.as_ref() else {
        return true;
    };
    list(&profile.body, "categories").iter().any(|category| {
        category["id"]
            .as_str()
            .is_some_and(|id| ids.get(text(category, "tag")).map(String::as_str) != Some(id))
    })
}

pub(super) fn select(context: &mut MemoryContext, profile: &Profile, source: &str) {
    context.profile.name = Some(profile.name.clone());
    context.profile.version = Some(profile.version.clone());
    context.profile.digest = Some(profile.digest.clone());
    context.profile.resolution = Some(source.into());
    let mut ids = std::collections::BTreeMap::new();
    for category in list(&profile.body, "categories") {
        let tag = text(category, "tag");
        if let Some(id) = profile.effective_category(tag) {
            ids.insert(tag.into(), id.into());
        }
    }
    context.category_ids = Some(ids);
}
