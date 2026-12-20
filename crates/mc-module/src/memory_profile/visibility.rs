//! Read-time memory visibility. Callers still decide which owners they read.

use std::collections::BTreeMap;
use std::sync::{Arc, LazyLock, PoisonError, RwLock};

use rusqlite::{functions::FunctionFlags, types::FromSqlError, Connection};
use serde_json::Value;

use super::{bundled, list, load, resolve, text, MemoryContext, Package, Profile, Refusal};

pub(super) fn category_restricted(entry: &Value) -> bool {
    entry["visibility"] == "own-profile" || entry["sensitive"] == true
}

#[derive(Clone)]
struct Namespace {
    package: String,
    categories: BTreeMap<String, bool>,
}

#[derive(Clone, Default)]
struct Checked {
    // Namespace -> category id -> restriction. Keep facts about checked
    // packs even if the loader later evicts their prompt files.
    namespaces: BTreeMap<String, Namespace>,
    generation: u64,
}

impl Checked {
    fn add(&mut self, packages: &[Package]) -> Result<(), Refusal> {
        // Check the whole chain before changing the registry. Refusing a
        // leaf must not register unrelated packages in its chain.
        let mut names = BTreeMap::new();
        let mut narrowed = false;
        for package in packages {
            let name = text(&package.env, "name");
            let namespace = load::namespace(name);
            let held = self
                .namespaces
                .get(&namespace)
                .map(|held| held.package.as_str());
            let earlier = names.insert(namespace.clone(), name);
            if let Some(other) = held.into_iter().chain(earlier).find(|other| *other != name) {
                return Err(super::refuse(
                    "namespace_collision",
                    format!("memory packs {other} and {name} both use namespace {namespace}"),
                ));
            }
        }
        for package in packages {
            let name = text(&package.env, "name");
            let namespace = load::namespace(name);
            let origin_was_open = self
                .namespaces
                .get(&namespace)
                .is_some_and(|checked| checked.categories.values().all(|restricted| !restricted));
            let categories = &mut self
                .namespaces
                .entry(namespace.clone())
                .or_insert_with(|| Namespace {
                    package: name.into(),
                    categories: BTreeMap::new(),
                })
                .categories;
            for entry in list(&package.env["body"], "categories") {
                let id = text(entry, "id");
                // A child's override is not a declaration by the namespace
                // that owns the stored category id.
                if id.split_once(':').map(|(ns, _)| ns) != Some(namespace.as_str()) {
                    continue;
                }
                let restricted = category_restricted(entry);
                use std::collections::btree_map::Entry;
                match categories.entry(id.to_owned()) {
                    Entry::Occupied(mut entry) => {
                        narrowed |= restricted && !*entry.get();
                        *entry.get_mut() |= restricted;
                    }
                    Entry::Vacant(entry) => {
                        entry.insert(restricted);
                    }
                }
            }
            // An observation from a previously open origin is no longer
            // open once any of that package's declarations is restricted.
            narrowed |= origin_was_open && categories.values().any(|restricted| *restricted);
        }
        if narrowed {
            self.generation += 1;
        }
        Ok(())
    }

    fn allows(&self, category: &str, sensitive: bool, chain: &str) -> bool {
        let Some((namespace, _)) = category.split_once(':') else {
            return !sensitive;
        };
        if namespace == "mc" {
            return !sensitive;
        }
        let Some(declared) = self.namespaces.get(namespace) else {
            return false;
        };
        (!sensitive && declared.categories.get(category) == Some(&false))
            || chain.split(',').any(|pack| pack == namespace)
    }

    fn allows_origin(&self, origin: Option<&str>, chain: &str) -> bool {
        // No restricted packs existed before observations recorded origins.
        let Some(origin) = origin.filter(|origin| *origin != "@cortexkit/memory-base") else {
            return true;
        };
        self.namespaces.iter().any(|(namespace, checked)| {
            checked.package == origin
                && (!checked.categories.values().any(|restricted| *restricted)
                    || chain.split(',').any(|pack| pack == namespace))
        })
    }
}

static CHECKED: LazyLock<RwLock<Arc<Checked>>> = LazyLock::new(|| {
    let mut checked = Checked::default();
    checked
        .add(bundled::packages())
        .expect("distinct bundled memory namespaces");
    RwLock::new(Arc::new(checked))
});

pub(super) fn remember_checked(packages: &[Package]) -> Result<(), Refusal> {
    let mut checked = CHECKED.write().unwrap_or_else(PoisonError::into_inner);
    Arc::make_mut(&mut checked).add(packages)
}

fn checked() -> Arc<Checked> {
    CHECKED
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
}

pub(crate) fn generation() -> u64 {
    checked().generation
}

/// A version counter only has meaning within the process that checked the packs.
pub(crate) fn process_token() -> &'static str {
    static TOKEN: LazyLock<String> = LazyLock::new(|| {
        use std::hash::{BuildHasher, RandomState};
        format!(
            "{}-{:016x}-{:016x}",
            std::process::id(),
            RandomState::new().hash_one(0_u8),
            RandomState::new().hash_one(1_u8)
        )
    });
    &TOKEN
}

/// A namespaced row the apps can show, whose pack has not been checked here.
pub(crate) fn pack_not_checked(category: &str) -> bool {
    category.split_once(':').is_some_and(|(namespace, _)| {
        namespace != "mc" && !checked().namespaces.contains_key(namespace)
    })
}

pub(crate) fn background_move_allowed(prior: &str, sensitive: bool, next: &str) -> bool {
    if prior == next {
        return true;
    }
    let registry = checked();
    let open = registry.allows(prior, false, "");
    let namespace = |category: &str| category.find(':');
    let same_namespace = match (namespace(prior), namespace(next)) {
        (Some(a), Some(b)) => prior[..a] == next[..b],
        (None, None) => true,
        _ => false,
    };
    (open && !sensitive) || (same_namespace && (open || !registry.allows(next, false, "")))
}

/// Namespaces from the reader's checked base-to-leaf chain. An unresolved
/// reader gets only open rows; a prompt-rendering fallback grants no access.
#[derive(Clone, Debug, Default)]
pub struct Reader(String);

impl Reader {
    /// Unlike prompt rendering, a page cannot substitute a fallback profile
    /// when the session's current pack was not checked.
    #[cfg(test)]
    pub(crate) fn for_view(context: &MemoryContext) -> Option<Self> {
        Some(Self::from_packages(resolve::checked_packages(context)?))
    }

    pub(crate) fn for_session(context: Option<&MemoryContext>) -> Self {
        Self::checked_for_session(context).unwrap_or_default()
    }

    pub(crate) fn checked_for_session(context: Option<&MemoryContext>) -> Option<Self> {
        if let Some(packages) = context.and_then(resolve::checked_packages) {
            return Some(Self::from_packages(packages));
        }
        #[cfg(test)]
        if let Some(profile) = context
            .filter(|context| context.profile.state == "resolved")
            .and_then(|context| resolve::installed_pack(&context.profile))
            .filter(|profile| matches!(profile.role, None | Some(super::load::Role::Project)))
        {
            // Some fixtures stand in for additional compiled profiles.
            return Some(Self::for_profile(&profile));
        }
        None
    }

    pub(crate) fn for_profile(profile: &Profile) -> Self {
        Self::from_packages(&profile.packages)
    }

    fn from_packages(packages: &[Package]) -> Self {
        Self(
            packages
                .iter()
                .filter(|package| package.env["body"]["role"] != "agent")
                .map(|package| load::namespace(text(&package.env, "name")))
                .collect::<Vec<_>>()
                .join(","),
        )
    }

    pub(crate) fn sql_arg(&self) -> &str {
        &self.0
    }
}

pub(crate) fn install_sql(conn: &Connection) -> rusqlite::Result<()> {
    conn.create_scalar_function(
        "mc_memory_visible",
        3,
        FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DIRECTONLY,
        |ctx| {
            // SQLite keeps this auxiliary data for the bound chain while the
            // statement runs. A later statement can see newly checked packs.
            let (registry, chain) = &*ctx.get_or_create_aux(2, |value| {
                Ok::<_, FromSqlError>((checked(), value.as_str()?.to_owned()))
            })?;
            let raw = ctx.get_raw(0);
            let category = raw.as_str().map_err(|error| {
                rusqlite::Error::FromSqlConversionFailure(0, raw.data_type(), Box::new(error))
            })?;
            Ok(registry.allows(category, ctx.get::<bool>(1)?, chain))
        },
    )?;
    conn.create_scalar_function(
        "mc_observation_visible",
        2,
        FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DIRECTONLY,
        |ctx| {
            let (registry, chain) = &*ctx.get_or_create_aux(1, |value| {
                Ok::<_, FromSqlError>((checked(), value.as_str()?.to_owned()))
            })?;
            let origin = ctx.get::<Option<String>>(0)?;
            Ok(registry.allows_origin(origin.as_deref(), chain))
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checked_generation_advances_only_when_a_declaration_narrows_visibility() {
        let mut registry = Checked::default();
        registry.add(bundled::packages()).unwrap();
        assert_eq!(registry.generation, 0);
        assert!(registry.allows("swe:architecture", false, "base"));
        assert!(registry.allows_origin(None, "base"));
        assert!(registry.allows_origin(Some("@cortexkit/memory-base"), ""));
        assert!(!registry.allows_origin(Some("@cortexkit/memory-swe"), "base"));
        assert!(registry.allows_origin(Some("@cortexkit/memory-swe"), "base,swe"));
        assert!(!registry.allows_origin(Some("@acme/memory-unknown"), "base"));

        let mut swe = bundled::packages()[1].clone();
        let category = swe.env["body"]["categories"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find(|entry| entry["id"] == "swe:architecture")
            .unwrap();
        category["visibility"] = "own-profile".into();
        registry.add(&[swe.clone()]).unwrap();
        assert_eq!(registry.generation, 1);
        assert!(!registry.allows("swe:architecture", false, "base"));
        assert!(registry.allows("swe:architecture", false, "base,swe"));
        registry.add(&[swe]).unwrap();
        assert_eq!(registry.generation, 1);
    }
}
