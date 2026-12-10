//! Read-time memory visibility. Callers still decide which owners they read.

use std::collections::BTreeMap;
use std::sync::{Arc, LazyLock, PoisonError, RwLock};

use rusqlite::{functions::FunctionFlags, types::FromSqlError, Connection};

use super::{bundled, list, load, resolve, text, MemoryContext, Package, Profile};

#[derive(Clone, Default)]
struct Checked {
    // Namespace -> category id -> restriction. Keep facts about checked
    // packs even if the loader later evicts their prompt files.
    namespaces: BTreeMap<String, BTreeMap<String, bool>>,
}

impl Checked {
    fn add(&mut self, packages: &[Package]) {
        for package in packages {
            let namespace = load::namespace(text(&package.env, "name"));
            let categories = self.namespaces.entry(namespace.clone()).or_default();
            for entry in list(&package.env["body"], "categories") {
                let id = text(entry, "id");
                // A child's override is not a declaration by the namespace
                // that owns the stored category id.
                if id.split_once(':').map(|(ns, _)| ns) != Some(namespace.as_str()) {
                    continue;
                }
                let restricted = entry["visibility"] == "own-profile" || entry["sensitive"] == true;
                *categories.entry(id.to_owned()).or_default() |= restricted;
            }
        }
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
        (!sensitive && declared.get(category) == Some(&false))
            || chain.split(',').any(|pack| pack == namespace)
    }
}

static CHECKED: LazyLock<RwLock<Arc<Checked>>> = LazyLock::new(|| {
    let mut checked = Checked::default();
    checked.add(bundled::packages());
    RwLock::new(Arc::new(checked))
});

pub(super) fn remember_checked(packages: &[Package]) {
    let mut checked = CHECKED.write().unwrap_or_else(PoisonError::into_inner);
    Arc::make_mut(&mut checked).add(packages);
}

fn checked() -> Arc<Checked> {
    CHECKED
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
}

/// A namespaced row the apps can show, whose pack has not been checked here.
pub(crate) fn pack_not_checked(category: &str) -> bool {
    category.split_once(':').is_some_and(|(namespace, _)| {
        namespace != "mc" && !checked().namespaces.contains_key(namespace)
    })
}

/// Namespaces from the reader's checked base-to-leaf chain. An unresolved
/// reader gets only open rows; a prompt-rendering fallback grants no access.
#[derive(Clone, Debug, Default)]
pub struct Reader(String);

impl Reader {
    pub(crate) fn for_session(context: Option<&MemoryContext>) -> Self {
        if let Some(packages) = context.and_then(resolve::checked_packages) {
            return Self::from_packages(packages);
        }
        #[cfg(test)]
        if let Some(profile) = context
            .filter(|context| context.profile.state == "resolved")
            .and_then(|context| resolve::installed_pack(&context.profile))
            .filter(|profile| matches!(profile.role, None | Some(super::load::Role::Project)))
        {
            // Some fixtures stand in for additional compiled profiles.
            return Self::for_profile(&profile);
        }
        Self::default()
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
    )
}
