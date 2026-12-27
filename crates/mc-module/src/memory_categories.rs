//! The memory categories of a session: what its memory profile declares.
//!
//! A profile defines its own categories (the coding profile's are project
//! rules, architecture and so on; another profile's may be people or
//! commitments). Every place that needs "which categories does this session
//! have" asks here: the `ctx_memory` checks, the summarizer's fact blocks,
//! the order of the groups in the prompt, the mural and a new memory's
//! expiry. No category name belongs in the code that asks.

use std::cmp::Ordering;
use std::sync::{Arc, LazyLock};

use serde::Serialize;
use serde_json::Value;

use crate::memory_profile::{MemoryContext, Profile};

/// The task kind whose categories come from the memory pack.
pub(crate) const KEEPER_KIND: &str = "keeper";

pub(crate) fn keeper_declaration(profile: &Profile) -> Option<&Value> {
    profile.body["tasks"].as_array()?.iter().find(|task| {
        task["kind"].as_str() == Some(KEEPER_KIND) && task["enabled"].as_bool().unwrap_or(true)
    })
}

/// The categories that the project's memory pack gives its keeper task; none
/// when the pack has no such task. Read them once and pass them on: a pass, a
/// restart recovery and an answer to a proposal each check many memories. The
/// read gate separately checks which of those categories the project may see.
pub(crate) fn keeper_categories(profile: &Profile) -> Vec<String> {
    keeper_declaration(profile)
        .and_then(|task| task["categories"].as_array())
        .into_iter()
        .flatten()
        .filter_map(|category| category.as_str().map(str::to_owned))
        .collect()
}

/// How the line that names a session's categories begins (`Categories::guide`).
pub(crate) const GUIDE_START: &str = "Categories for `ctx_memory`";

/// What a category's memories are about.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stream {
    /// A fact about the project and its world.
    Fact,
    /// An observation about the user.
    User,
}

/// One category of a profile.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Category {
    /// The name the agent and the summarizer write it under, and the heading
    /// of its group in the prompt.
    pub tag: String,
    /// The profile's id for it, which a memory row stores.
    pub id: String,
    /// What belongs in it, in a few words for the agent.
    pub hint: Option<String>,
    pub stream: Stream,
    /// Position among the profile's categories wherever they are listed.
    pub order: i64,
    /// The levels a memory of this category may be filed at.
    pub levels: Vec<String>,
    /// How long a new memory of this category lives; `None` is for good.
    pub ttl_ms: Option<i64>,
    /// The colour of its banner on the mural.
    pub rgb: Option<[u8; 3]>,
}

/// A session's categories, in the profile's order. A clone shares the same
/// view: a session builds it once for its memory context, and every render
/// of its head takes the shared view instead of copying the list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Categories(Arc<View>);

#[derive(Debug, PartialEq, Eq)]
struct View {
    list: Vec<Category>,
    /// Names the profile no longer writes memories under but still knows
    /// (the keys of its `retention.legacy_ttl_ms` that are not one of its
    /// fact categories), by name. Memories filed under them before stay
    /// readable.
    older: Vec<String>,
    /// The ids of the categories the profile's keeper task reviews.
    keeper: Vec<String>,
    /// Why the session may not write memories, when its profile choice was
    /// refused or the pack it chose can't be used to write memories on this
    /// computer. The list is then the one the session's prompts render from
    /// (the bundled coding profile's, unless the chosen pack loads but its id
    /// lookup doesn't cover it), because its existing memories are still
    /// shown.
    refused: Option<&'static str>,
    /// The name of the memory pack the list comes from; `None` when no
    /// profile loaded.
    pack: Option<String>,
}

impl Categories {
    /// The categories `profile` declares.
    pub(crate) fn of_profile(profile: &Profile) -> Self {
        Self::declared(profile, None)
    }

    /// The categories `profile` declares, for a session that may not write
    /// memories when `refused` says why.
    fn declared(profile: &Profile, refused: Option<&'static str>) -> Self {
        let retention = &profile.body["retention"];
        let default_ttl = retention["default_ttl_ms"].as_i64();
        let mut list: Vec<Category> = profile.body["categories"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|category| {
                let id = category["id"].as_str()?;
                Some(Category {
                    tag: category["tag"].as_str()?.to_owned(),
                    id: id.to_owned(),
                    hint: category["guidance_hint"].as_str().map(str::to_owned),
                    stream: match category["stream"].as_str()? {
                        "fact" => Stream::Fact,
                        _ => Stream::User,
                    },
                    order: category["render_order"].as_i64().unwrap_or(i64::MAX),
                    levels: strings(&category["allowed_levels"]),
                    ttl_ms: retention["category_ttl_ms"][id].as_i64().or(default_ttl),
                    rgb: rgb(&category["mural_rgb"]),
                })
            })
            .collect();
        // Stable, so categories that share a position keep the profile's order.
        list.sort_by_key(|category| category.order);
        // A JSON object's keys come back sorted, so this order is by name. A
        // name the profile declares as a fact category is that category, not
        // also an older name: listing it twice would show its memories twice
        // wherever memories are grouped by category.
        let older = retention["legacy_ttl_ms"]
            .as_object()
            .map(|names| {
                names
                    .keys()
                    .filter(|name| {
                        !list.iter().any(|category: &Category| {
                            category.stream == Stream::Fact && category.tag == **name
                        })
                    })
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();
        Self(Arc::new(View {
            list,
            older,
            keeper: keeper_categories(profile),
            refused,
            pack: Some(profile.name.clone()),
        }))
    }

    /// No categories, for a profile that did not load.
    fn none(refused: Option<&'static str>) -> Self {
        Self(Arc::new(View {
            list: Vec::new(),
            older: Vec::new(),
            keeper: Vec::new(),
            refused,
            pack: None,
        }))
    }

    /// The categories of a session with this memory context.
    pub(crate) fn of_context(context: &MemoryContext) -> Self {
        let refused = refusal(context);
        match crate::memory_profile::prompt_profile(Some(context)) {
            Ok(profile) => Self::declared(&profile, refused),
            Err(refusal) => {
                tracing::warn!(
                    ?refusal,
                    "ck-mc: the session's memory profile did not load; it has no categories"
                );
                Self::none(refused)
            }
        }
    }

    /// The bundled coding profile's categories: what a session without a
    /// memory context has, the same fallback its profile choice uses.
    pub fn bundled() -> &'static Self {
        static BUNDLED: LazyLock<Categories> =
            LazyLock::new(|| match crate::memory_profile::prompt_profile(None) {
                Ok(profile) => Categories::of_profile(&profile),
                Err(refusal) => {
                    tracing::error!(?refusal, "ck-mc: the bundled memory profile did not load");
                    Categories::none(None)
                }
            });
        &BUNDLED
    }

    /// Why this session may not write memories, as the start of a sentence.
    pub fn refused(&self) -> Option<&'static str> {
        self.0.refused
    }

    /// The name of the memory pack these categories come from (its
    /// version aside): the pack a second-turn stage records it was built
    /// under. `None` when no profile loaded.
    pub fn pack(&self) -> Option<&str> {
        self.0.pack.as_deref()
    }

    /// Whether `other` is this very view, not a copy of it.
    #[cfg(test)]
    pub(crate) fn same_view(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }

    /// The line that tells the agent which categories a write may name. They
    /// are the profile's, so no tool text can list them. Shown only to a
    /// session that may write memories (`Session::guide_at`).
    pub(crate) fn guide(&self) -> Option<String> {
        let one_line = |text: &str| {
            crate::markup::escape_content(&text.split_whitespace().collect::<Vec<_>>().join(" "))
        };
        let facts: Vec<String> = self
            .facts()
            .map(|category| match category.hint.as_deref().map(one_line) {
                Some(hint) if !hint.is_empty() => format!("{} ({hint})", one_line(&category.tag)),
                _ => one_line(&category.tag),
            })
            .collect();
        // Only a write about the person may name these.
        let about_person: Vec<String> = self
            .all()
            .filter(|category| category.stream == Stream::User)
            .map(|category| one_line(&category.tag))
            .collect();
        let mut parts = Vec::new();
        if !facts.is_empty() {
            parts.push(format!("{GUIDE_START}: {}.", facts.join(", ")));
        }
        if !about_person.is_empty() {
            let start = if parts.is_empty() {
                format!("{GUIDE_START} with level \"global\"")
            } else {
                "With level \"global\" also".to_owned()
            };
            parts.push(format!("{start}: {}.", about_person.join(", ")));
        }
        (!parts.is_empty()).then(|| parts.join(" "))
    }

    /// Every category, in the profile's order.
    pub fn all(&self) -> impl Iterator<Item = &Category> {
        self.0.list.iter()
    }

    /// The fact categories, in the profile's order.
    pub fn facts(&self) -> impl Iterator<Item = &Category> {
        self.0
            .list
            .iter()
            .filter(|category| category.stream == Stream::Fact)
    }

    /// The older names the profile still knows, by name.
    pub fn older(&self) -> impl Iterator<Item = &str> {
        self.0.older.iter().map(String::as_str)
    }

    /// The ids of the categories whose memories the memory keeper reviews;
    /// none when the profile has no keeper task.
    pub(crate) fn keeper(&self) -> &[String] {
        &self.0.keeper
    }

    /// The category written under `tag`.
    pub fn get(&self, tag: &str) -> Option<&Category> {
        self.0.list.iter().find(|category| category.tag == tag)
    }

    /// The fact category written under `tag`.
    pub fn fact(&self, tag: &str) -> Option<&Category> {
        self.get(tag)
            .filter(|category| category.stream == Stream::Fact)
    }

    /// The order of two tags' groups where the prompt lists memories by
    /// category. Only the profile's fact categories are ranked, in the
    /// profile's order; every other tag comes after them, by name. Other tags
    /// are those the profile files no facts under: an older name, another
    /// profile's tag, and the profile's own categories about the user, which
    /// a workspace memory may carry.
    ///
    /// The full list can't rank them all: a profile's categories about the
    /// user come from the base profile, which numbers its order from 0 just
    /// as the profile that extends it numbers its facts from 0, so the two
    /// interleave. Putting the categories about the user after the facts by
    /// name is where the head has always shown them, so a coding head keeps
    /// its bytes. The summarizer's memory block ranks the same facts.
    pub fn group_order(&self, left: &str, right: &str) -> Ordering {
        ranked(
            |tag| self.facts().position(|category| category.tag == tag),
            left,
            right,
        )
    }

    /// The colour of the banner `tag`'s memories are drawn under on the
    /// mural, when the profile gives its category one.
    pub fn colour(&self, tag: &str) -> Option<[u8; 3]> {
        self.get(tag)?.rgb
    }

    /// The order of two tags' banners on the mural: the profile's categories
    /// that have a colour, in the profile's order, then every other tag by
    /// name. A tag without a colour is drawn under one neutral banner colour,
    /// so it comes after the profile's own banners.
    pub fn banner_order(&self, left: &str, right: &str) -> Ordering {
        ranked(
            |tag| {
                self.0
                    .list
                    .iter()
                    .filter(|category| category.rgb.is_some())
                    .position(|category| category.tag == tag)
            },
            left,
            right,
        )
    }
}

#[derive(Debug, Serialize)]
pub(crate) struct PackState<'a> {
    pub state: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub origin: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub publisher: Option<&'a Value>,
}

/// The apps show the stored choice, not whether this process has fetched it
/// yet. Admission and nightly work still require a usable local chain.
pub(crate) fn app_pack_state(context: Option<&MemoryContext>) -> PackState<'_> {
    let Some(context) = context.filter(|context| {
        crate::memory_profile::project::origin(context) == Some("catalog")
            && context.profile.state == "resolved"
            && !context.loading
    }) else {
        return pack_state(context);
    };
    PackState {
        state: "chosen",
        name: context.profile.name.as_deref(),
        version: context.profile.version.as_deref(),
        reason: None,
        origin: Some("catalog"),
        publisher: context
            .profile
            .pin
            .as_ref()
            .and_then(|pin| pin.get("publisher"))
            .filter(|value| value.is_object()),
    }
}

/// Describe the pack used for writes, not the pack used to render prompts.
/// A refused choice must not report the coding pack that renders in its place.
pub(crate) fn pack_state(context: Option<&MemoryContext>) -> PackState<'_> {
    use crate::memory_profile::project::{self, LOADING_REASON};

    let pin = context.map(|context| &context.profile);
    let (state, reason) = state(context);
    let (state, reason) = if context.is_some_and(|context| context.loading) {
        ("loading", Some(LOADING_REASON))
    } else if state == "unavailable" {
        (state, context.and_then(project::reason_at).or(reason))
    } else {
        (state, reason)
    };
    let mut origin = context.and_then(project::origin);
    let raw = pin.and_then(|pin| pin.pin.as_ref());
    let name = pin.and_then(|pin| pin.name.as_deref());
    let version = pin.and_then(|pin| pin.version.as_deref());
    let has_catalog = context.is_some_and(|context| context.loaded.is_some());
    let (name, version) = if reason.is_some() {
        (
            name.or_else(|| raw.and_then(|raw| raw["name"].as_str())),
            version.or_else(|| raw.and_then(|raw| raw["version"].as_str())),
        )
    } else if has_catalog {
        (name, version)
    } else if let Some((name, version)) = crate::memory_profile::bundled_identity(name) {
        origin = origin.map(|_| "built_in");
        (Some(name), Some(version))
    } else {
        (name, version)
    };
    let publisher = raw
        .and_then(|raw| raw.get("publisher"))
        .filter(|publisher| origin == Some("catalog") && publisher.is_object());
    PackState {
        state,
        name,
        version,
        reason,
        origin,
        publisher,
    }
}

fn state(context: Option<&MemoryContext>) -> (&'static str, Option<&'static str>) {
    use crate::memory_profile::project::NOT_HERE;

    match context.map(|context| context.profile.state.as_str()) {
        Some("unresolved") => (
            "unresolved",
            Some("This project's category has no memory pack on this computer"),
        ),
        Some("conflict") => (
            "conflict",
            Some("More than one memory pack claims this session"),
        ),
        Some("blocked") => ("blocked", Some("This session's memory pack is blocked")),
        Some("unavailable") => ("unavailable", Some(NOT_HERE)),
        _ => {
            if let Some(reason) =
                context.and_then(crate::memory_profile::stored_project_role_refusal)
            {
                ("unavailable", Some(reason))
            } else if context.is_some_and(crate::memory_profile::chosen_pack_missing) {
                ("unavailable", Some(NOT_HERE))
            } else {
                ("chosen", None)
            }
        }
    }
}

/// The refusal reason, before the tool appends the outcome of the call.
pub(crate) fn refusal(context: &MemoryContext) -> Option<&'static str> {
    state(Some(context)).1
}

/// Ranked tags first, by rank, then the others by name.
fn ranked(rank: impl Fn(&str) -> Option<usize>, left: &str, right: &str) -> Ordering {
    match (rank(left), rank(right)) {
        (Some(left_rank), Some(right_rank)) => left_rank.cmp(&right_rank),
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => left.cmp(right),
    }
}

fn strings(value: &Value) -> Vec<String> {
    value
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect()
}

fn rgb(value: &Value) -> Option<[u8; 3]> {
    let parts = value.as_array()?;
    let channel = |at: usize| u8::try_from(parts.get(at)?.as_u64()?).ok();
    (parts.len() == 3).then_some(())?;
    Some([channel(0)?, channel(1)?, channel(2)?])
}

#[cfg(test)]
pub(crate) mod pack_state_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_bundled_profile_lists_its_fact_categories_in_its_own_order() {
        let categories = Categories::bundled();
        let facts: Vec<&str> = categories.facts().map(|c| c.tag.as_str()).collect();
        // The profile's own order, read from the package, not restated here.
        let profile = crate::memory_profile::bundled_swe().unwrap();
        let mut declared: Vec<(i64, &str)> = profile.body["categories"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|c| c["stream"] == "fact")
            .map(|c| {
                (
                    c["render_order"].as_i64().unwrap(),
                    c["tag"].as_str().unwrap(),
                )
            })
            .collect();
        declared.sort();
        assert_eq!(
            facts,
            declared.iter().map(|(_, tag)| *tag).collect::<Vec<_>>()
        );
        assert!(!facts.is_empty());
        assert_eq!(categories.refused(), None);
    }

    #[test]
    fn a_fact_lookup_does_not_return_a_category_about_the_user() {
        let categories = Categories::bundled();
        let user = categories
            .all()
            .find(|c| c.stream == Stream::User)
            .expect("the bundled profile has categories about the user");
        assert!(categories.get(&user.tag).is_some());
        assert!(categories.fact(&user.tag).is_none());
        assert!(categories.get("NOT_A_CATEGORY").is_none());
    }

    #[test]
    fn a_category_carries_its_id_levels_and_colour_from_the_profile() {
        let profile = crate::memory_profile::bundled_swe().unwrap();
        let declared = profile.body["categories"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["stream"] == "fact")
            .unwrap();
        let tag = declared["tag"].as_str().unwrap();
        let category = Categories::bundled().fact(tag).unwrap().clone();
        assert_eq!(category.id, declared["id"].as_str().unwrap());
        assert_eq!(category.levels, strings(&declared["allowed_levels"]));
        assert_eq!(category.rgb, rgb(&declared["mural_rgb"]));
        assert!(category.rgb.is_some());
    }

    #[test]
    fn a_colour_needs_three_channels_of_one_byte() {
        assert_eq!(rgb(&serde_json::json!([1, 2, 3])), Some([1, 2, 3]));
        assert_eq!(rgb(&serde_json::json!([1, 2])), None);
        assert_eq!(rgb(&serde_json::json!([1, 2, 300])), None);
        assert_eq!(rgb(&Value::Null), None);
    }
}
