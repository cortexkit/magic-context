use std::collections::{BTreeMap, BTreeSet};
use std::sync::LazyLock;

use regex::Regex;
use serde_json::{json, Value};

use super::{compile_regex, list, refuse, schema, sha256, text, Result};

const BASE: &str = "@cortexkit/memory-base";
const REVIEW: &str = "base:review-user-memories";
const MAIN: &[&str] = &[
    "main-agent/system.memory-guidance.full",
    "main-agent/system.memory-guidance.light",
    "main-agent/system.memory-mural-guidance",
];
/// The summarizer's documents every resolved profile must have, each with the
/// MC frames the module's reply parsers depend on: the system prompt both turns
/// run under, turn one's fact-anchor instruction and turn two's instruction.
const HISTORIAN: &[(&str, &[&str])] = &[
    (
        "historian/system",
        &["historian/input-notation", "historian/output-contract"],
    ),
    (
        "historian/turn-one",
        &[
            "historian/turn-one.fact-anchors",
            "historian/turn-one.anchor-format",
        ],
    ),
    ("historian/turn-two", &["historian/turn-two.decisions"]),
];
const RESERVED: &[&str] = &[
    "output",
    "compartments",
    "compartment",
    "facts",
    "events",
    "user_observations",
    "primer_candidates",
    "p1",
    "p2",
    "p3",
    "p4",
    "u",
    "learnings",
    "learning",
    "UNCATEGORISED",
];

#[derive(Clone, Debug)]
pub(crate) struct Package {
    pub env: Value,
    pub ck_bytes: Vec<u8>,
    pub files: BTreeMap<String, Vec<u8>>,
}

impl Package {
    pub fn decode(ck: &[u8], files: BTreeMap<String, Vec<u8>>) -> Result<Self> {
        let env = Self::read_manifest(ck)?;
        Self::from_manifest(ck, env, files)
    }

    /// `ck` read by the module's strict JSON reader (a repeated key at any
    /// depth is refused), with every number in the body that the schema
    /// could accept as an integer held as that exact integer, so each later
    /// reader of an integer field reads the value the schema accepted. The
    /// envelope's integers (a file's `bytes`) must be written as integers:
    /// no pack in the module's test data writes them otherwise, and a size
    /// written `431.0` is refused as no size.
    pub(crate) fn read_manifest(ck: &[u8]) -> Result<Value> {
        let mut env = crate::strict_json::from_slice(ck)
            .map_err(|error| refuse("profile_schema_invalid", error))?;
        if let Some(body) = env.get_mut("body") {
            crate::strict_json::integral_numbers_as_integers(body);
        }
        Ok(env)
    }

    /// The package of `ck`, whose manifest `env` was read from it by
    /// [`Self::read_manifest`], and its files.
    pub(crate) fn from_manifest(
        ck: &[u8],
        env: Value,
        files: BTreeMap<String, Vec<u8>>,
    ) -> Result<Self> {
        let pkg = Self {
            env,
            files,
            ck_bytes: ck.to_vec(),
        };
        validate_size(ck.len(), files_total(&pkg.files), pkg.files.len())?;
        validate_manifest(&pkg.env)?;
        validate_members(&pkg.env, Some(&pkg.files), ck.len())?;
        Ok(pkg)
    }
}

/// The largest integer a pack version's major, minor or patch may hold:
/// 2^53 - 1, the largest integer that survives a trip through JSON numbers
/// whole on every platform the catalog serves.
pub(super) const MAX_SAFE_VERSION: u64 = 9_007_199_254_740_991;

/// Whether a parsed version's core is within the catalog's bound. Only the
/// major, minor and patch numbers are bounded; numeric prerelease
/// identifiers stay unbounded.
pub(super) fn version_core_in_bounds(version: &semver::Version) -> bool {
    [version.major, version.minor, version.patch]
        .into_iter()
        .all(|part| part <= MAX_SAFE_VERSION)
}

pub(super) fn validate_manifest(e: &Value) -> Result<()> {
    let envelope_keys = [
        "schema", "name", "version", "kind", "summary", "license", "source", "requires", "files",
        "body",
    ];
    // Members a pack may carry beside the ten the module reads: the
    // display-only title, and the publisher-claimed fork attribution.
    // None of them enters a prompt, a reply, a fingerprint or the merged
    // body; each is checked here and never read anywhere else. They still
    // change the manifest-bytes digest, which pins the exact ck.json bytes.
    let optional_keys = ["title", "forked_from"];
    if !e.is_object()
        || envelope_keys.iter().any(|k| e.get(k).is_none())
        || e.as_object()
            .unwrap()
            .keys()
            .any(|k| !envelope_keys.contains(&k.as_str()) && !optional_keys.contains(&k.as_str()))
    {
        return Err(refuse(
            "profile_schema_invalid",
            "invalid ck-package/v1 envelope fields",
        ));
    }
    if let Some(title) = e.get("title") {
        validate_title(title)?;
    }
    if let Some(forked_from) = e.get("forked_from") {
        validate_forked_from(forked_from)?;
    }
    // `@scope/name`, both parts lowercase kebab-case.
    static GRAMMAR: LazyLock<Regex> = LazyLock::new(|| {
        compile_regex(r"^@[a-z0-9]+(?:-[a-z0-9]+)*/[a-z0-9]+(?:-[a-z0-9]+)*$").unwrap()
    });
    let grammar = &*GRAMMAR;
    if e["schema"] != "ck-package/v1"
        || e["kind"] != "memory-profile"
        || !grammar.is_match(text(e, "name"))
        || semver::Version::parse(text(e, "version")).map_or(true, |version| {
            !version.build.is_empty() || !version_core_in_bounds(&version)
        })
    {
        return Err(refuse(
            "profile_schema_invalid",
            "invalid ck-package/v1 envelope",
        ));
    }
    schema::validate(&e["body"])?;
    for domain in list(&e["body"], "default_for") {
        if !list(&e["body"], "serves").contains(domain) {
            return Err(refuse(
                "profile_schema_invalid",
                "default_for is not in serves",
            ));
        }
        if scope(domain.as_str().unwrap_or("")) != scope(text(e, "name")) {
            return Err(refuse(
                "default_scope_mismatch",
                "default_scope_mismatch: publisher does not own domain",
            ));
        }
    }
    if let Some(parent) = e["body"]["extends"].as_str() {
        if e["requires"]["packages"].get(parent).is_none() {
            return Err(refuse(
                "body_ref_missing",
                format!("extends {parent} is missing from requires.packages (body_ref_missing)"),
            ));
        }
    }
    if !e["requires"]["capabilities"].is_array()
        || !e["requires"]["packages"].is_object()
        || e["requires"]["packages"]
            .as_object()
            .unwrap()
            .keys()
            .any(|k| e["body"]["extends"] != *k)
    {
        return Err(refuse(
            "body_ref_missing",
            "requires.packages contains an unused dependency",
        ));
    }
    for range in e["requires"]["packages"].as_object().unwrap().values() {
        let Some(range) = range.as_str() else {
            continue;
        };
        if let Ok(req) = semver::VersionReq::parse(range) {
            if req.comparators.iter().any(|comparator| {
                comparator.major > MAX_SAFE_VERSION
                    || comparator
                        .minor
                        .is_some_and(|minor| minor > MAX_SAFE_VERSION)
                    || comparator
                        .patch
                        .is_some_and(|patch| patch > MAX_SAFE_VERSION)
            }) {
                return Err(refuse(
                    "profile_schema_invalid",
                    "invalid requires version range",
                ));
            }
        }
    }
    Ok(())
}

/// The catalog's optional display-only title: a string of 1 to 64 bytes,
/// with no leading or trailing whitespace and none of the refused
/// characters (the same set the catalog's other display text refuses).
/// Anything else is refused as `profile_schema_invalid` with a message
/// naming `title`.
fn validate_title(title: &Value) -> Result<()> {
    let valid = match title.as_str() {
        Some(title) => {
            (1..=64).contains(&title.len())
                && title.trim() == title
                && !title.chars().any(|c| {
                    matches!(
                        c,
                        '\u{0000}'..='\u{001f}'
                            | '\u{007f}'..='\u{009f}'
                            | '\u{061c}'
                            | '\u{200e}'
                            | '\u{200f}'
                            | '\u{2028}'
                            | '\u{2029}'
                            | '\u{202a}'..='\u{202e}'
                            | '\u{2066}'..='\u{2069}'
                    )
                })
        }
        None => false,
    };
    if !valid {
        return Err(refuse("profile_schema_invalid", "invalid title"));
    }
    Ok(())
}

/// The catalog's optional fork attribution: an object with
/// exactly `name` and `version`, publisher-claimed and display-only. The
/// name is a canonical published name in any scope (ASCII lower case, each
/// part lowercase kebab-case, the scope at most 39 bytes and the package at
/// most 64), with no kind-prefix check, so a legacy origin keeps its name;
/// the version is an exact semantic version without build metadata whose
/// core stays within the catalog's safe-integer bound. A refusal names the
/// same dotted field the catalog's own reader reports (`forked_from`,
/// `forked_from.name`, `forked_from.version`, or the extra member's dotted
/// path). The module never reads it for extends, requires, pins, install or
/// trust: it is checked here and ignored everywhere else.
fn validate_forked_from(forked_from: &Value) -> Result<()> {
    let member = forked_from
        .as_object()
        .ok_or_else(|| refuse("profile_schema_invalid", "invalid forked_from"))?;
    if let Some(extra) = member
        .keys()
        .find(|key| key.as_str() != "name" && key.as_str() != "version")
    {
        return Err(refuse(
            "profile_schema_invalid",
            format!("invalid forked_from.{extra}"),
        ));
    }
    if !member.get("name").is_some_and(forked_from_name_ok) {
        return Err(refuse("profile_schema_invalid", "invalid forked_from.name"));
    }
    if !member.get("version").is_some_and(forked_from_version_ok) {
        return Err(refuse(
            "profile_schema_invalid",
            "invalid forked_from.version",
        ));
    }
    Ok(())
}

/// Whether `name` is a canonical published package name: the catalog folds
/// ASCII upper case before mapping, so a name that changes under that fold
/// is not canonical. Each part is lowercase kebab-case, the scope at most
/// 39 bytes and the package at most 64 bytes (both ASCII, so bytes and
/// characters agree).
fn forked_from_name_ok(name: &Value) -> bool {
    // Runs of lowercase ASCII letters and digits joined by single hyphens:
    // the catalog's scope and package-name part grammar.
    static PART: LazyLock<Regex> =
        LazyLock::new(|| compile_regex(r"^[a-z0-9]+(-[a-z0-9]+)*$").unwrap());
    let Some(name) = name.as_str() else {
        return false;
    };
    if name != name.to_ascii_lowercase() {
        return false;
    }
    let Some(rest) = name.strip_prefix('@') else {
        return false;
    };
    let Some((scope, package)) = rest.split_once('/') else {
        return false;
    };
    !package.contains('/')
        && PART.is_match(scope)
        && scope.len() <= 39
        && PART.is_match(package)
        && package.len() <= 64
}

/// Whether `version` is an exact package version of at most 64 bytes: a
/// semantic version without build metadata whose core stays within the
/// catalog's safe-integer bound. Ranges never parse as versions.
fn forked_from_version_ok(version: &Value) -> bool {
    let Some(version) = version.as_str() else {
        return false;
    };
    version.len() <= 64
        && semver::Version::parse(version)
            .is_ok_and(|version| version.build.is_empty() && version_core_in_bounds(&version))
}

fn files_total(files: &BTreeMap<String, Vec<u8>>) -> usize {
    files.values().map(Vec::len).sum()
}

fn validate_size(manifest_bytes: usize, member_bytes: usize, member_count: usize) -> Result<()> {
    if manifest_bytes > 65_536
        || member_bytes.saturating_add(manifest_bytes) > 10_485_760
        || member_count >= 1_000
    {
        return Err(refuse(
            "profile_schema_invalid",
            "package exceeds catalog size caps",
        ));
    }
    Ok(())
}

/// Bound the work on a manifest-only preview before walking the schema or
/// inventory. An oversized inventory need not even be encoded.
pub(super) fn validate_preview_size(manifest: &Value) -> Result<usize> {
    let member_count = list(manifest, "files").len();
    validate_size(0, 0, member_count)?;
    let manifest_bytes = serde_json::to_vec(manifest)
        .expect("manifest is JSON")
        .len();
    validate_size(manifest_bytes, 0, member_count)?;
    Ok(manifest_bytes)
}

/// Check the declared inventory against the archive when supplied, or
/// against the size cap using the declared byte lengths when it was not.
pub(super) fn validate_members(
    manifest: &Value,
    files: Option<&BTreeMap<String, Vec<u8>>>,
    manifest_bytes: usize,
) -> Result<()> {
    let members = match (manifest["files"].as_array(), files) {
        (Some(members), _) => members.as_slice(),
        // Full packages have actual archive members to check against the list.
        // Preserve the loader's interpretation of a non-array as empty there.
        (None, Some(_)) => &[],
        (None, None) => {
            return Err(refuse(
                "profile_schema_invalid",
                "invalid archive files list",
            ))
        }
    };
    let mut folded_names = BTreeSet::new();
    let mut declared = BTreeSet::new();
    let mut member_bytes = 0usize;
    for member in members {
        let path = text(member, "path");
        let actual = files
            .map(|files| {
                files.get(path).ok_or_else(|| {
                    refuse("body_ref_missing", format!("archive member {path} missing"))
                })
            })
            .transpose()?;
        let digest = text(member, "sha256");
        let size = member["bytes"]
            .as_u64()
            .and_then(|n| usize::try_from(n).ok());
        if path.len() > 255
            || !safe_path(path)
            || !folded_names.insert(path.to_ascii_lowercase())
            || digest.len() != 64
            || !digest
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
            || size.is_none()
            || actual.is_some_and(|bytes| digest != sha256(bytes) || size != Some(bytes.len()))
        {
            return Err(refuse(
                "profile_schema_invalid",
                format!("invalid archive member {path}"),
            ));
        }
        declared.insert(path.to_owned());
        member_bytes = member_bytes.saturating_add(size.unwrap());
    }
    if let Some(files) = files {
        if declared.len() != files.len() {
            return Err(refuse(
                "body_ref_missing",
                "archive members differ from files",
            ));
        }
    } else {
        validate_size(manifest_bytes, member_bytes, declared.len())?;
    }
    if referenced_files(&manifest["body"]) != declared {
        return Err(refuse(
            "body_ref_missing",
            "body references differ from archive members",
        ));
    }
    Ok(())
}

fn safe_path(path: &str) -> bool {
    !path.is_empty()
        && !path.contains('\\')
        && !path.contains(':')
        && path
            .split('/')
            .all(|p| !p.is_empty() && p != "." && p != "..")
}

fn referenced_files(body: &Value) -> BTreeSet<String> {
    let mut refs = BTreeSet::new();
    for entry in list(body, "categories")
        .iter()
        .chain(list(&body["extraction"], "events"))
    {
        if let Some(path) = entry["definition_file"].as_str() {
            refs.insert(path.into());
        }
    }
    for doc in body["prompts"]
        .as_object()
        .into_iter()
        .flat_map(|m| m.values())
    {
        for section in list(doc, "sections") {
            if let Some(path) = section["file"].as_str() {
                refs.insert(path.into());
            }
        }
    }
    for cal in [&body["calibration"], &body["overrides"]["calibration"]] {
        if let Some(path) = cal["file"].as_str() {
            refs.insert(path.into());
        }
    }
    refs
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Role {
    Project,
    Agent,
    Base,
}

impl Role {
    /// The schema has already validated the optional role.
    pub(super) fn of(manifest: &Value) -> Option<Self> {
        match manifest["body"]["role"].as_str()? {
            "project" => Some(Self::Project),
            "agent" => Some(Self::Agent),
            "base" => Some(Self::Base),
            _ => unreachable!("validated profile role"),
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct Profile {
    pub name: String,
    pub version: String,
    pub digest: String,
    pub role: Option<Role>,
    pub body: Value,
    pub packages: Vec<Package>,
    /// What loading a third-party profile noticed. ck-mc installs none yet,
    /// so only tests read it.
    #[allow(dead_code)]
    pub warnings: Vec<String>,
}

impl Profile {
    /// The id of the category this profile declares under `tag`, if any.
    pub fn effective_category(&self, tag: &str) -> Option<&str> {
        list(&self.body, "categories")
            .iter()
            .find(|c| c["tag"] == tag)
            .and_then(|c| c["id"].as_str())
    }

    pub fn member(&self, entry: &Value, field: &str) -> Result<&str> {
        let package = self
            .packages
            .iter()
            .find(|p| p.env["name"] == entry["_from"])
            .ok_or_else(|| refuse("body_ref_missing", "member provenance missing"))?;
        let path = text(entry, field);
        let bytes = package
            .files
            .get(path)
            .ok_or_else(|| refuse("body_ref_missing", format!("body member {path} missing")))?;
        std::str::from_utf8(bytes)
            .map_err(|_| refuse("prompt_invalid", format!("member {path} is not UTF-8")))
    }
}

pub(crate) fn load_chain(chain: &[Package]) -> Result<Profile> {
    #[cfg(test)]
    CHAIN_LOADS.with(|loads| loads.set(loads.get() + 1));
    let manifests: Vec<_> = chain.iter().map(|p| &p.env).collect();
    let body = merge_chain(&manifests, validate_manifest).map_err(|(_, refusal)| refusal)?;
    let leaf = &chain.last().unwrap().env;
    let identity: Vec<Value> = chain.iter().map(|p| json!({"name": p.env["name"], "version": p.env["version"], "ck_sha256": sha256(&p.ck_bytes)})).collect();
    let profile = Profile {
        name: text(leaf, "name").into(),
        version: text(leaf, "version").into(),
        digest: sha256(&serde_jcs::to_vec(&identity).expect("chain JCS")),
        role: Role::of(leaf),
        body,
        packages: chain.to_vec(),
        warnings: if scope(text(leaf, "name")) != "cortexkit" {
            vec!["third-party memory profile".into()]
        } else {
            vec![]
        },
    };
    validate_resolved(&profile.body, &profile.name, Some(&profile))?;
    Ok(profile)
}

pub(super) const MAX_LAYERS: usize = 4;

pub(super) fn chain_shape_refusal() -> super::Refusal {
    refuse(
        "profile_chain_invalid",
        "chain must start at memory-base and have at most four layers",
    )
}

pub(super) fn parent_matches(parent: &Value, range: &str) -> bool {
    semver::VersionReq::parse(range)
        .ok()
        .zip(semver::Version::parse(text(parent, "version")).ok())
        .is_some_and(|(r, v)| r.matches(&v))
}

pub(super) fn version_mismatch(parent_name: &str, range: &str) -> super::Refusal {
    refuse(
        "base_version_mismatch",
        format!("base {parent_name} does not satisfy {range}"),
    )
}

/// Merge a base-to-leaf chain. The caller supplies the manifest check so a
/// caller that already checked each layer while finding its parents needn't
/// repeat that work. Failures before the final resolved checks name a layer.
pub(super) fn merge_chain(
    chain: &[&Value],
    validate: impl Fn(&Value) -> Result<()>,
) -> std::result::Result<Value, (usize, super::Refusal)> {
    if chain.is_empty() || chain.len() > MAX_LAYERS || chain[0]["name"] != BASE {
        return Err((0, chain_shape_refusal()));
    }
    let mut body = Value::Null;
    for (i, manifest) in chain.iter().enumerate() {
        let result = (|| {
            validate(manifest)?;
            let mut child = manifest["body"].clone();
            stamp(&mut child, text(manifest, "name"));
            namespaces(manifest, (i > 0).then_some(&body))?;
            if i == 0 {
                if !child["extends"].is_null() {
                    return Err(refuse(
                        "profile_chain_invalid",
                        "base extends another package",
                    ));
                }
                body = child;
            } else {
                let parent = chain[i - 1];
                let parent_name = text(parent, "name");
                if child["extends"] != parent_name {
                    return Err(refuse(
                        "profile_chain_invalid",
                        "extends differs from parent",
                    ));
                }
                let range = text(&manifest["requires"]["packages"], parent_name);
                if !parent_matches(parent, range) {
                    return Err(version_mismatch(parent_name, range));
                }
                overlay(&mut body, &child)?;
            }
            Ok(())
        })();
        result.map_err(|refusal| (i, refusal))?;
    }
    if body["abstract"] == true {
        return Err((
            chain.len() - 1,
            refuse(
                "profile_chain_invalid",
                "an abstract profile cannot be an agent root",
            ),
        ));
    }
    Ok(body)
}

#[cfg(test)]
thread_local! {
    /// How many chains this thread loaded. Per thread, so tests running in
    /// parallel don't count each other's.
    static CHAIN_LOADS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub(super) fn chain_loads() -> usize {
    CHAIN_LOADS.with(std::cell::Cell::get)
}

fn scope(name: &str) -> &str {
    name.trim_start_matches('@').split('/').next().unwrap_or("")
}

fn stamp(body: &mut Value, name: &str) {
    for key in ["categories", "tasks", "decay_classes", "render_slots"] {
        if let Some(entries) = body[key].as_array_mut() {
            for e in entries {
                e["_from"] = name.into();
            }
        }
    }
    if let Some(events) = body["extraction"]["events"].as_array_mut() {
        for e in events {
            e["_from"] = name.into();
        }
    }
    if let Some(docs) = body["prompts"].as_object_mut() {
        for doc in docs.values_mut() {
            for s in doc["sections"].as_array_mut().unwrap() {
                s["_from"] = name.into();
            }
        }
    }
    // A calibration corpus is a member of the package that names it, whether
    // it declares one or replaces its parent's through `overrides`.
    for pointer in ["/calibration", "/overrides/calibration"] {
        if let Some(calibration) = body.pointer_mut(pointer) {
            if calibration["file"].is_string() {
                calibration["_from"] = name.into();
            }
        }
    }
}

pub(super) fn namespace(name: &str) -> String {
    let short = name
        .split('/')
        .nth(1)
        .unwrap()
        .trim_start_matches("memory-");
    if scope(name) == "cortexkit" {
        short.to_owned()
    } else {
        format!("{}.{short}", scope(name))
    }
}

fn namespaces(manifest: &Value, parent: Option<&Value>) -> Result<()> {
    let namespace = namespace(text(manifest, "name"));
    let entries = |b: &Value| -> Vec<Value> {
        ["categories", "tasks", "decay_classes", "render_slots"]
            .iter()
            .flat_map(|k| list(b, k).to_vec())
            .chain(list(&b["extraction"], "events").to_vec())
            .collect()
    };
    let inherited: BTreeSet<String> = parent
        .map(entries)
        .unwrap_or_default()
        .iter()
        .map(|e| text(e, "id").into())
        .collect();
    for e in entries(&manifest["body"]) {
        let id = text(&e, "id");
        let root_vocabulary = parent.is_none()
            && !id.contains(':')
            && ["decay_classes", "render_slots"]
                .iter()
                .any(|k| list(&manifest["body"], k).contains(&e));
        if namespace == "mc"
            || (!inherited.contains(id)
                && !root_vocabulary
                && !id.starts_with(&format!("{namespace}:")))
        {
            return Err(refuse(
                "namespace_violation",
                format!("new id {id} must use the namespace `{namespace}:`"),
            ));
        }
    }
    Ok(())
}

fn merge_entries(base: &Value, child: &Value, kind: &str) -> Result<Value> {
    let mut result = base.as_array().cloned().unwrap_or_default();
    for e in child.as_array().into_iter().flatten() {
        if let Some(at) = result.iter().position(|b| b["id"] == e["id"]) {
            if e["override"] != true {
                return Err(refuse(
                    "namespace_violation",
                    "inherited entry redeclared without `override: true`",
                ));
            }
            let old = &result[at];
            if kind == "task" && old["id"] == REVIEW {
                return Err(refuse(
                    "override_not_allowed",
                    "global review is never overridden",
                ));
            }
            if kind == "task" && old["enabled"] == true && e["enabled"] == false {
                return Err(refuse(
                    "override_not_allowed",
                    "an override may not disable a base task",
                ));
            }
            for key in match kind {
                "task" => &["kind"][..],
                "category" => &["tag", "stream"][..],
                "event" => &["tag"][..],
                _ => &[],
            } {
                if old[key] != e[key] {
                    return Err(refuse(
                        "override_not_allowed",
                        format!("override changes {key}"),
                    ));
                }
            }
            result[at] = e.clone();
        } else {
            if e["override"] == true {
                return Err(refuse(
                    "override_not_allowed",
                    "override has no inherited entry",
                ));
            }
            result.push(e.clone());
        }
    }
    Ok(result.into())
}

fn merge_map(base: &Value, child: &Value) -> Result<Value> {
    let mut out = base.as_object().cloned().unwrap_or_default();
    for (k, v) in child.as_object().into_iter().flatten() {
        if out.insert(k.clone(), v.clone()).is_some() {
            return Err(refuse(
                "override_not_allowed",
                format!("map key {k} already declared"),
            ));
        }
    }
    Ok(out.into())
}

fn overlay(base: &mut Value, child: &Value) -> Result<()> {
    for key in ["schema", "abstract", "extends", "serves"] {
        base[key] = child[key].clone();
    }
    for key in ["role", "default_for"] {
        if let Some(value) = child.get(key) {
            base[key] = value.clone();
        } else {
            base.as_object_mut().unwrap().remove(key);
        }
    }
    for (key, kind) in [
        ("categories", "category"),
        ("tasks", "task"),
        ("decay_classes", "decay"),
        ("render_slots", "slot"),
    ] {
        base[key] = merge_entries(&base[key], &child[key], kind)?;
    }
    if child["extraction"]
        .as_object()
        .is_some_and(|m| m.keys().any(|k| k != "events"))
        || child.get("calibration").is_some()
        || child["retention"].get("default_ttl_ms").is_some()
    {
        return Err(refuse(
            "override_not_allowed",
            "inherited scalar replacement requires overrides",
        ));
    }
    base["extraction"]["events"] = merge_entries(
        &base["extraction"]["events"],
        &child["extraction"]["events"],
        "event",
    )?;
    for key in ["category_ttl_ms", "legacy_ttl_ms"] {
        base["retention"][key] = merge_map(&base["retention"][key], &child["retention"][key])?;
    }
    let mut examples = list(&base["main_agent"], "memory_examples").to_vec();
    examples.extend_from_slice(list(&child["main_agent"], "memory_examples"));
    base["main_agent"]["memory_examples"] = examples.into();
    let review_docs: BTreeSet<String> = list(base, "tasks")
        .iter()
        .find(|t| t["id"] == REVIEW)
        .and_then(|t| t["prompts"].as_object())
        .into_iter()
        .flat_map(|m| m.values())
        .filter_map(|v| v.as_str().map(str::to_owned))
        .collect();
    for (id, doc) in child["prompts"].as_object().into_iter().flatten() {
        if let Some(target) = base["prompts"].get_mut(id) {
            if doc.get("ext").is_some() {
                return Err(refuse(
                    "override_not_allowed",
                    "a document's ext belongs to the layer that declares it",
                ));
            }
            let sections = target["sections"].as_array_mut().unwrap();
            for s in list(doc, "sections") {
                let at = sections.iter().position(|old| old["id"] == s["id"]);
                if s["override"] == true {
                    let at = at.ok_or_else(|| {
                        refuse("override_not_allowed", "unknown section override")
                    })?;
                    if sections[at].get("mc").is_some() {
                        return Err(refuse(
                            "override_not_allowed",
                            "MC-owned sections cannot be overridden",
                        ));
                    }
                    if review_docs.contains(id) {
                        return Err(refuse(
                            "override_not_allowed",
                            "global review sections are never overridden",
                        ));
                    }
                    if s.get("mc").is_some() {
                        return Err(refuse(
                            "override_not_allowed",
                            "override supplies an MC frame",
                        ));
                    }
                    let target = sections[at].as_object_mut().unwrap();
                    for (key, value) in s.as_object().unwrap() {
                        if key != "override" {
                            target.insert(key.clone(), value.clone());
                        }
                    }
                } else {
                    if at.is_some() {
                        return Err(refuse("override_not_allowed", "section already exists"));
                    }
                    let anchor = s.get("after").or_else(|| s.get("before")).ok_or_else(|| {
                        refuse(
                            "override_not_allowed",
                            "child section needs override, after or before",
                        )
                    })?;
                    let anchor = sections
                        .iter()
                        .position(|old| &old["id"] == anchor)
                        .ok_or_else(|| refuse("override_not_allowed", "section anchor missing"))?;
                    sections.insert(anchor + usize::from(s.get("after").is_some()), s.clone());
                }
            }
        } else {
            if list(doc, "sections").iter().any(|s| {
                ["override", "after", "before"]
                    .iter()
                    .any(|k| s.get(k).is_some())
            }) {
                return Err(refuse(
                    "override_not_allowed",
                    "new document sections must be in order",
                ));
            }
            base["prompts"][id] = doc.clone();
        }
    }
    for (path, value) in child["overrides"].as_object().into_iter().flatten() {
        let pointer = format!("/{}", path.replace('.', "/"));
        let target = base
            .pointer_mut(&pointer)
            .ok_or_else(|| refuse("override_not_allowed", format!("no base value {path}")))?;
        *target = value.clone();
    }
    for extension in list(child, "extend") {
        let mut path: Vec<_> = text(extension, "path").split('.').collect();
        let collection = path.remove(0);
        let field = path
            .pop()
            .ok_or_else(|| refuse("override_not_allowed", "invalid extend path"))?;
        let id = path.join(".");
        let entry = base[collection]
            .as_array_mut()
            .and_then(|a| a.iter_mut().find(|e| e["id"] == id))
            .ok_or_else(|| refuse("override_not_allowed", "extend target missing"))?;
        let target = entry[field]
            .as_array_mut()
            .ok_or_else(|| refuse("override_not_allowed", "extend target is not a list"))?;
        for v in list(extension, "append") {
            if target.contains(v) {
                return Err(refuse("override_not_allowed", "extend duplicates an item"));
            }
            target.push(v.clone());
        }
    }
    Ok(())
}

struct Interface {
    reads: &'static [&'static str],
    actions: &'static [&'static str],
    roles: &'static [&'static str],
    optional: &'static [&'static str],
    settings: &'static [&'static str],
    frames: &'static [&'static str],
    /// The runtime markers (`⟦projectIdentity⟧`) a run of the kind fills in
    /// its prompt documents. The run refuses to fill any other name, and a
    /// pack's check renders every task's documents with exactly these
    /// filled, so a document that passes the check renders at run time.
    fills: &'static [&'static str],
    /// For each prompt role a run renders after the system document, the
    /// one Magic Context frame the run fills with its input when it renders
    /// the two together. The run refuses to fill any other frame, and a
    /// pack's check renders each pair with exactly this frame filled, so a
    /// document that places another frame is refused before any run.
    inputs: &'static [(&'static str, &'static str)],
    /// The one output contract a run of the kind sends its model, the only
    /// output contract its documents may place: another kind's contract
    /// would ask the model for a reply this run's parser does not read.
    contract: &'static str,
}

/// One row of the task interface table, in [`Interface`]'s field order.
type Row = (
    &'static [&'static str],
    &'static [&'static str],
    &'static [&'static str],
    &'static [&'static str],
    &'static [&'static str],
    &'static [&'static str],
    &'static [&'static str],
    &'static [(&'static str, &'static str)],
    &'static str,
);

fn interface(kind: &str) -> Option<Interface> {
    let (reads, actions, roles, optional, settings, frames, fills, inputs, contract): Row =
        match kind {
            "map-memories" => (
                &["memory-pool", "repo-files"][..],
                &["record-mapping"][..],
                &["system", "user"][..],
                &[][..],
                &["map_extensions", "seed_paths_per_memory"][..],
                &["map-memories.input", "map-memories.output-contract"],
                &["projectIdentity"],
                &[("user", "dreamer/map-memories.input")],
                "dreamer/map-memories.output-contract",
            ),
            "verify" => (
                &["memory-pool", "repo-files", "git"][..],
                &["mark-verified", "update", "archive", "skip"][..],
                &["system", "user"][..],
                &["user_without_diff"][..],
                &[][..],
                &["verify.input.with-diff", "verify.output-contract"],
                &["projectIdentity"],
                &[
                    ("user", "dreamer/verify.input.with-diff"),
                    ("user_without_diff", "dreamer/verify.input"),
                ],
                "dreamer/verify.output-contract",
            ),
            "verify-broad" => (
                &["memory-pool", "repo-files"][..],
                &["mark-verified", "update", "archive", "skip"][..],
                &["system", "user"][..],
                &[][..],
                &[][..],
                &["verify.input", "verify.output-contract"],
                &["projectIdentity"],
                &[("user", "dreamer/verify.input")],
                "dreamer/verify.output-contract",
            ),
            "keeper" => (
                &["memory-pool", "repo-files", "git"][..],
                &[
                    "mark-verified",
                    "update",
                    "archive",
                    "merge",
                    "shorten",
                    "set-end-condition",
                    "propose",
                ][..],
                &["system", "user"][..],
                &[][..],
                &[][..],
                &["keeper.input", "keeper.output-contract"],
                &["projectIdentity", "keeper.tools", "keeper.lines"],
                &[("user", "dreamer/keeper.input")],
                "dreamer/keeper.output-contract",
            ),
            "curate" => (
                &["memory-pool"][..],
                &["merge", "shorten", "split", "archive"][..],
                &["system", "user"][..],
                &[][..],
                &[][..],
                &["curate.input", "curate.output-contract"],
                &["projectIdentity", "curate.category"],
                &[("user", "dreamer/curate.input")],
                "dreamer/curate.output-contract",
            ),
            "curate-workspace" => (
                &["memory-pool"][..],
                &["merge", "shorten", "split", "archive"][..],
                &["system", "user"][..],
                &[][..],
                &[][..],
                &["curate-workspace.input", "curate-workspace.output-contract"],
                &[
                    "workspace.name",
                    "workspace.count",
                    "workspace.projects",
                    "curate.category",
                ],
                &[("user", "dreamer/curate-workspace.input")],
                "dreamer/curate-workspace.output-contract",
            ),
            "compress-cues" => (
                &["memory-pool"][..],
                &["set-cue"][..],
                &["system", "user"][..],
                &[][..],
                &["cue_chars_high", "cue_chars_low", "cue_high_from"][..],
                &["compress-cues.input", "compress-cues.output-contract"],
                &["projectIdentity"],
                &[("user", "dreamer/compress-cues.input")],
                "dreamer/compress-cues.output-contract",
            ),
            "classify-memories" => (
                &["memory-pool"][..],
                &[
                    "set-importance",
                    "set-scope",
                    "set-shareable",
                    "set-safety-critical",
                ][..],
                &["system", "user"][..],
                &[][..],
                &[][..],
                &[
                    "classify-memories.input",
                    "classify-memories.output-contract",
                ],
                &["projectIdentity"],
                &[("user", "dreamer/classify-memories.input")],
                "dreamer/classify-memories.output-contract",
            ),
            "lift-workspace" => (
                &["memory-pool"][..],
                &["set-level"][..],
                &["system", "user"][..],
                &[][..],
                &[][..],
                &["lift-workspace.input", "lift-workspace.output-contract"],
                &[
                    "project.name",
                    "workspace.name",
                    "workspace.count",
                    "workspace.projects",
                ],
                &[("user", "dreamer/lift-workspace.input")],
                "dreamer/lift-workspace.output-contract",
            ),
            "reflect-events" => (
                &["historian-events", "session-transcripts", "memory-pool"][..],
                &["write-memory", "write-observation-candidate"][..],
                &["system", "user"][..],
                &[][..],
                &["min_proof_count", "group_events_by"][..],
                &["reflect-events.input", "reflect-events.output-contract"],
                &["projectIdentity"],
                &[("user", "dreamer/reflect-events.input")],
                "dreamer/reflect-events.output-contract",
            ),
            "maintain-docs" => (
                &["repo-files", "git"][..],
                &["propose-doc-change"][..],
                &["system", "user"][..],
                &[][..],
                &[][..],
                &["maintain-docs.input", "maintain-docs.output-contract"],
                &["projectIdentity"],
                &[("user", "dreamer/maintain-docs.input")],
                "dreamer/maintain-docs.output-contract",
            ),
            "refresh-primers" => (
                &["primers", "repo-files", "session-transcripts"][..],
                &["set-primer-answer"][..],
                &["system", "user"][..],
                &[][..],
                &[][..],
                &["refresh-primers.input", "refresh-primers.output-contract"],
                &["projectIdentity"],
                &[("user", "dreamer/refresh-primers.input")],
                "dreamer/refresh-primers.output-contract",
            ),
            "review-user-memories" => (
                &["historian-user-observations", "user-profile"][..],
                &["promote", "update", "dismiss", "consume-candidates"][..],
                &["system", "user"][..],
                &[][..],
                &[][..],
                &[
                    "review-user-memories.input",
                    "review-user-memories.safety-rules",
                    "review-user-memories.output-contract",
                ],
                &[],
                &[("user", "dreamer/review-user-memories.input")],
                "dreamer/review-user-memories.output-contract",
            ),
            _ => return None,
        };
    Some(Interface {
        reads,
        actions,
        roles,
        optional,
        settings,
        frames,
        fills,
        inputs,
        contract,
    })
}

/// The runtime markers a run of task kind `kind` fills in its prompt
/// documents, or `None` for a kind no profile may declare.
pub(crate) fn task_fills(kind: &str) -> Option<&'static [&'static str]> {
    interface(kind).map(|interface| interface.fills)
}

/// Every task kind a profile may declare.
pub(crate) const TASK_KINDS: [&str; 13] = [
    "map-memories",
    "verify",
    "verify-broad",
    "keeper",
    "curate",
    "curate-workspace",
    "compress-cues",
    "classify-memories",
    "lift-workspace",
    "reflect-events",
    "maintain-docs",
    "refresh-primers",
    "review-user-memories",
];

/// Every frame some task kind's run fills with its input.
pub(crate) fn input_frames() -> BTreeSet<&'static str> {
    TASK_KINDS
        .iter()
        .filter_map(|kind| interface(kind))
        .flat_map(|interface| interface.inputs.iter().map(|(_, frame)| *frame))
        .collect()
}

/// The Magic Context frame a run of task kind `kind` fills with its input
/// when it renders the system document with the document of prompt role
/// `role`, or `None` when no run of the kind renders that role.
pub(crate) fn task_input(kind: &str, role: &str) -> Option<&'static str> {
    interface(kind)?
        .inputs
        .iter()
        .find(|(listed, _)| *listed == role)
        .map(|(_, frame)| *frame)
}

/// The output contract a run of task kind `kind` sends its model, or `None`
/// for a kind no profile may declare.
pub(crate) fn task_contract(kind: &str) -> Option<&'static str> {
    interface(kind).map(|interface| interface.contract)
}

/// The summarizer's output contract: the shape of the reply its parser reads.
const HISTORIAN_CONTRACT: &str = "historian/output-contract";

/// Every output contract: each task kind's and the summarizer's.
pub(crate) fn output_contracts() -> BTreeSet<&'static str> {
    TASK_KINDS
        .iter()
        .filter_map(|kind| task_contract(kind))
        .chain([HISTORIAN_CONTRACT])
        .collect()
}

/// The prompt documents the summarizer and the main agent render. Neither
/// fills a nightly task's input, so none of these may place an input frame.
/// Every other document of a profile is one a task declares: a document
/// nothing renders is refused when the profile loads.
pub(crate) fn documents_outside_tasks() -> impl Iterator<Item = &'static str> {
    MAIN.iter()
        .copied()
        .chain(HISTORIAN.iter().map(|(document, _)| *document))
}

/// The frames a document may place when no nightly-task run renders it:
/// every frame but the tasks' input frames, whose sample text holds
/// markers only a task's run fills.
pub(crate) fn frames_outside_tasks() -> Vec<(&'static str, &'static str)> {
    let inputs = input_frames();
    super::FRAMES
        .iter()
        .filter(|(name, _)| !inputs.contains(name))
        .copied()
        .collect()
}

/// The frames a run of task kind `kind` may place when it renders its
/// system document with the document of prompt role `role`: every frame
/// but the input frames of other runs and the output contracts of other
/// kinds (and the summarizer's). `None` for a kind no profile may declare
/// or a role no run of the kind renders.
pub(crate) fn run_frames(kind: &str, role: &str) -> Option<Vec<(&'static str, &'static str)>> {
    let input = task_input(kind, role)?;
    let contract = task_contract(kind)?;
    let inputs = input_frames();
    let contracts = output_contracts();
    Some(
        super::FRAMES
            .iter()
            .filter(|(name, _)| {
                (!inputs.contains(name) || *name == input)
                    && (!contracts.contains(name) || *name == contract)
            })
            .copied()
            .collect(),
    )
}

/// The Magic Context frames a profile's document `document` places, by
/// name, without the `dreamer/` prefix the frames' own names carry.
pub(crate) fn document_frames(profile: &Profile, document: &str) -> Result<BTreeSet<String>> {
    Ok(frames(&profile.body, Some(profile), document)?.unwrap_or_default())
}

/// Every prompt role a task of kind `kind` may declare, the required ones
/// first, or `None` for a kind no profile may declare.
pub(crate) fn task_prompt_roles(kind: &str) -> Option<Vec<&'static str>> {
    interface(kind).map(|interface| [interface.roles, interface.optional].concat())
}

fn frames(body: &Value, profile: Option<&Profile>, doc: &str) -> Result<Option<BTreeSet<String>>> {
    let mut out = BTreeSet::new();
    // An MC frame marker standing alone on its line.
    static MARKER: LazyLock<Regex> =
        LazyLock::new(|| compile_regex(r"(?m)^⟦mc:([^⟧]+)⟧$").unwrap());
    let marker = &*MARKER;
    for section in list(&body["prompts"][doc], "sections") {
        if let Some(frame) = section["mc"].as_str() {
            out.insert(frame.trim_start_matches("dreamer/").into());
        }
        if section.get("file").is_some() {
            let Some(profile) = profile else {
                // A required frame could be in the file rather than inline.
                return Ok(None);
            };
            for m in marker.captures_iter(profile.member(section, "file")?) {
                out.insert(m[1].trim_start_matches("dreamer/").into());
            }
        }
    }
    Ok(Some(out))
}

pub(super) fn validate_resolved(r: &Value, name: &str, profile: Option<&Profile>) -> Result<()> {
    let cats = list(r, "categories");
    let tasks = list(r, "tasks");
    let events = list(&r["extraction"], "events");
    for domain in list(r, "default_for") {
        if !list(r, "serves").contains(domain) {
            return Err(refuse(
                "profile_schema_invalid",
                "default_for is not in serves",
            ));
        }
        if scope(domain.as_str().unwrap_or("")) != scope(name) {
            return Err(refuse(
                "default_scope_mismatch",
                "default_scope_mismatch: publisher does not own domain",
            ));
        }
    }
    if cats.len() > 24 {
        return Err(refuse(
            "category_cap",
            format!("{} categories exceed the cap of 24", cats.len()),
        ));
    }
    let mut tags = BTreeSet::new();
    for c in cats {
        let tag = text(c, "tag");
        if !tags.insert(tag) {
            return Err(refuse("tag_conflict", format!("duplicate tag {tag}")));
        }
        if RESERVED.contains(&tag) {
            return Err(refuse(
                "tag_conflict",
                format!("tag {tag} is reserved by MC"),
            ));
        }
        if !list(c, "allowed_levels").contains(&c["default_level"]) {
            return Err(refuse(
                "category_invalid",
                "default level not in allowed_levels",
            ));
        }
        if !list(r, "decay_classes")
            .iter()
            .any(|d| d["id"] == c["decay_class"])
        {
            return Err(refuse("category_invalid", "unknown decay class"));
        }
        if c["sensitive"] == true && c["visibility"] != "own-profile" {
            return Err(refuse(
                "category_invalid",
                "sensitive category must be own-profile",
            ));
        }
        if r["retention"]["category_ttl_ms"]
            .get(text(c, "id"))
            .is_none()
        {
            return Err(refuse("category_invalid", "missing category_ttl_ms"));
        }
        if let Some(profile) = profile {
            let definition = profile.member(c, "definition_file")?;
            if !definition.starts_with(&format!("#### `{tag}`"))
                || !definition.contains(&format!("**Test**: {:?}", text(c, "test")))
                || c["definition"]
                    .as_str()
                    .is_some_and(|d| !definition.contains(d))
            {
                return Err(refuse(
                    "category_invalid",
                    "test or definition missing from definition file",
                ));
            }
        }
    }
    for id in r["retention"]["category_ttl_ms"]
        .as_object()
        .into_iter()
        .flat_map(|m| m.keys())
    {
        if !cats.iter().any(|c| c["id"] == *id) {
            return Err(refuse(
                "category_invalid",
                "retention entry has no category",
            ));
        }
    }
    let mut used: BTreeSet<String> = MAIN
        .iter()
        .chain(HISTORIAN.iter().map(|(doc, _)| doc))
        .map(|s| (*s).into())
        .collect();
    for task in tasks {
        let kind = text(task, "kind");
        let iface = interface(kind).ok_or_else(|| {
            refuse(
                "task_interface_mismatch",
                format!("unknown task interface {kind}"),
            )
        })?;
        let mismatch = |detail: String| refuse("task_interface_mismatch", detail);
        for action in list(task, "actions") {
            if !iface.actions.contains(&action.as_str().unwrap_or("")) {
                return Err(mismatch(format!(
                    "action {action} is not in the {kind} interface"
                )));
            }
        }
        for read in list(task, "reads") {
            if !iface.reads.contains(&read.as_str().unwrap_or("")) {
                return Err(mismatch(format!(
                    "reads {read}, outside the {kind} interface"
                )));
            }
        }
        for evidence in list(task, "evidence") {
            if !list(task, "reads").contains(evidence) {
                return Err(mismatch("evidence is outside reads".into()));
            }
        }
        for cat in list(task, "categories") {
            if !cats.iter().any(|c| c["id"] == *cat) {
                return Err(mismatch("unknown category".into()));
            }
        }
        for setting in task["settings"]
            .as_object()
            .into_iter()
            .flat_map(|m| m.keys())
        {
            if !iface.settings.contains(&setting.as_str()) {
                return Err(mismatch(format!(
                    "setting {setting} is not in the {kind} interface"
                )));
            }
        }
        for role in iface.roles {
            if task["prompts"].get(role).is_none() {
                return Err(mismatch(format!("prompt role {role} missing")));
            }
        }
        let mut found_frames = BTreeSet::new();
        let mut all_frames_known = true;
        for (role, doc) in task["prompts"].as_object().unwrap() {
            if !iface.roles.contains(&role.as_str()) && !iface.optional.contains(&role.as_str()) {
                return Err(mismatch(format!("unknown prompt role {role}")));
            }
            let doc = doc.as_str().unwrap();
            if r["prompts"].get(doc).is_none() {
                return Err(mismatch(format!("prompt document {doc} missing")));
            }
            used.insert(doc.into());
            if let Some(found) = frames(r, profile, doc)? {
                found_frames.extend(found);
            } else {
                all_frames_known = false;
            }
        }
        for required in iface.frames {
            if all_frames_known && !found_frames.contains(*required) {
                return Err(mismatch(format!(
                    "prompts must contain the MC frame {required}"
                )));
            }
        }
        if let Some(builtin) = task["replaces_builtin"].as_str() {
            if builtin != "retrospective" || kind != "reflect-events" {
                return Err(mismatch("invalid replaces_builtin".into()));
            }
        }
        if kind == "reflect-events" {
            if task["settings"]["min_proof_count"].as_u64().unwrap_or(0) == 0
                || list(task, "event_kinds").is_empty()
            {
                return Err(mismatch(
                    "reflect-events requires proof count and event kinds".into(),
                ));
            }
        } else if task.get("event_kinds").is_some() {
            return Err(mismatch("only reflect-events consumes event kinds".into()));
        }
        for id in list(task, "event_kinds") {
            if !events.iter().any(|e| e["id"] == *id) {
                return Err(mismatch("unknown event kind".into()));
            }
        }
        for field in list(&task["settings"], "group_events_by") {
            if !events.iter().any(|e| {
                list(task, "event_kinds").contains(&e["id"])
                    && e["enums"].get(field.as_str().unwrap()).is_some()
            }) {
                return Err(refuse(
                    "event_kind_invalid",
                    "group_events_by is not enumerated by a consumed event",
                ));
            }
        }
    }
    let review = tasks
        .iter()
        .find(|t| t["id"] == REVIEW)
        .ok_or_else(|| refuse("user_category_uncovered", "global review missing"))?;
    for c in cats.iter().filter(|c| c["stream"] == "user-observation") {
        if !list(review, "categories").contains(&c["id"]) {
            return Err(refuse(
                "user_category_uncovered",
                "user category must be curated by the one global review",
            ));
        }
        if !list(r, "render_slots")
            .iter()
            .any(|s| list(s, "categories").contains(&c["id"]))
        {
            return Err(refuse(
                "user_category_uncovered",
                "user category has no render slot",
            ));
        }
    }
    tags.clear();
    for event in events {
        let tag = text(event, "tag");
        if !tags.insert(tag) || RESERVED.contains(&tag) {
            return Err(refuse(
                "tag_conflict",
                "event tag duplicate or reserved by MC",
            ));
        }
        let consumer = tasks
            .iter()
            .find(|t| t["id"] == event["consumer"] && t["enabled"] == true)
            .ok_or_else(|| refuse("event_kind_invalid", "event has no enabled consumer"))?;
        if !list(consumer, "event_kinds").contains(&event["id"]) {
            return Err(refuse(
                "event_kind_invalid",
                format!("consumer {} does not list it", text(consumer, "id")),
            ));
        }
        let fields: Vec<_> = list(&event["fields"], "required")
            .iter()
            .chain(list(&event["fields"], "optional"))
            .collect();
        for field in list(event, "shape_fields").iter().chain(
            event["enums"]
                .as_object()
                .into_iter()
                .flat_map(|m| m.keys())
                .map(|k| Value::String(k.clone()))
                .collect::<Vec<_>>()
                .iter(),
        ) {
            if !fields.contains(&field) {
                return Err(refuse(
                    "event_kind_invalid",
                    "shape or enumerated field undeclared",
                ));
            }
        }
        if let Some(profile) = profile {
            let definition = profile.member(event, "definition_file")?;
            if !definition.starts_with(&format!("### `{tag}`")) {
                return Err(refuse("event_kind_invalid", "event heading missing"));
            }
            for field in fields {
                if !definition.contains(&format!("- `{}`", field.as_str().unwrap())) {
                    return Err(refuse(
                        "event_kind_invalid",
                        "field not described in its definition",
                    ));
                }
            }
        }
    }
    if let Some(primers) = r["extraction"]
        .get("primer_candidates")
        .filter(|v| !v.is_null())
    {
        if !tasks.iter().any(|t| {
            t["id"] == primers["answered_by"]
                && t["enabled"] == true
                && t["kind"] == "refresh-primers"
        }) || ![
            "mc:embedding",
            "mc:expiry",
            "mc:promote-primers",
            "mc:mural-rendering",
        ]
        .contains(&text(primers, "consumer"))
        {
            return Err(refuse(
                "primer_candidates_invalid",
                "invalid primer consumer or answered_by",
            ));
        }
    }
    for slot in list(r, "render_slots") {
        for id in list(slot, "categories") {
            if !cats
                .iter()
                .any(|c| c["id"] == *id && c["stream"] == "user-observation")
            {
                return Err(refuse(
                    "user_category_uncovered",
                    "render slot lists a non-user category",
                ));
            }
        }
    }
    for ex in list(&r["main_agent"], "memory_examples") {
        if !cats
            .iter()
            .any(|c| c["id"] == ex["category"] && c["stream"] == "fact")
        {
            return Err(refuse(
                "main_agent_invalid",
                "memory example is not a fact category",
            ));
        }
    }
    for id in r["prompts"].as_object().unwrap().keys() {
        if id.starts_with("main-agent/") && !MAIN.contains(&id.as_str()) {
            return Err(refuse(
                "prompt_invalid",
                "tool descriptions and other main-agent texts are MC-owned",
            ));
        }
        if !used.contains(id) {
            return Err(refuse(
                "prompt_invalid",
                format!("document {id} is rendered by nothing"),
            ));
        }
        let mut ids = BTreeSet::new();
        for section in list(&r["prompts"][id], "sections") {
            if !ids.insert(text(section, "id")) {
                return Err(refuse("prompt_invalid", "duplicate section id"));
            }
        }
    }
    for doc in MAIN
        .iter()
        .copied()
        .chain(HISTORIAN.iter().map(|(doc, _)| *doc))
    {
        if r["prompts"].get(doc).is_none() {
            return Err(refuse("prompt_invalid", format!("missing document {doc}")));
        }
    }
    for (doc, required) in HISTORIAN {
        let Some(found) = frames(r, profile, doc)? else {
            continue;
        };
        for frame in *required {
            if !found.contains(*frame) {
                return Err(refuse(
                    "prompt_invalid",
                    format!("{doc} must contain the MC frame {frame}"),
                ));
            }
        }
    }
    validate_markers(r, profile)?;
    Ok(())
}

fn validate_frame(name: &str) -> Result<()> {
    if super::frames::resolve(super::frames::FRAMES, name).is_some() {
        Ok(())
    } else {
        Err(refuse(
            "prompt_invalid",
            format!("MC frame {name} not found"),
        ))
    }
}

fn validate_markers(body: &Value, profile: Option<&Profile>) -> Result<()> {
    // A profile, MC or condition marker anywhere in a line.
    static MARKER: LazyLock<Regex> =
        LazyLock::new(|| compile_regex(r"⟦(profile:|mc:|if )([^⟧]+)⟧").unwrap());
    let marker = &*MARKER;
    let conditions = super::render::CONDITIONS;
    let generators = super::render::GENERATORS;
    let check_text = |value: &str| -> Result<()> {
        for line in value.lines() {
            for cap in marker.captures_iter(line) {
                let name = &cap[2];
                match &cap[1] {
                    "mc:" => {
                        if cap.get(0).unwrap().as_str() != line {
                            return Err(refuse(
                                "prompt_invalid",
                                "an MC marker must stand on its own line",
                            ));
                        }
                        validate_frame(name)?;
                    }
                    "if " => {
                        if !conditions.contains(&name)
                            || !line.starts_with(cap.get(0).unwrap().as_str())
                        {
                            return Err(refuse(
                                "prompt_invalid",
                                format!("unknown condition {name}"),
                            ));
                        }
                    }
                    _ => {
                        let enum_exists = name.split_once('.').is_some_and(|(tag, field)| {
                            list(&body["extraction"], "events")
                                .iter()
                                .any(|e| e["tag"] == tag && e["enums"].get(field).is_some())
                        });
                        if !generators.contains(&name) && !enum_exists {
                            return Err(refuse(
                                "prompt_invalid",
                                format!("unknown profile marker {name}"),
                            ));
                        }
                        let needed = if name.starts_with("cue-") {
                            Some("compress-cues")
                        } else if name == "min-proof-count" {
                            Some("reflect-events")
                        } else {
                            None
                        };
                        if needed.is_some_and(|k| {
                            !list(body, "tasks")
                                .iter()
                                .any(|t| t["kind"] == k && t["enabled"] == true)
                        }) {
                            return Err(refuse(
                                "prompt_invalid",
                                format!("marker {name} has no enabled task"),
                            ));
                        }
                    }
                }
            }
            let rest = marker.replace_all(line, "");
            if ["⟦profile:", "⟦mc:", "⟦if "]
                .iter()
                .any(|prefix| rest.contains(prefix))
            {
                return Err(refuse("prompt_invalid", "unexpanded malformed marker"));
            }
        }
        Ok(())
    };
    for doc in body["prompts"].as_object().unwrap().values() {
        for s in list(doc, "sections") {
            if s["requires"]
                .as_str()
                .is_some_and(|c| !conditions.contains(&c))
            {
                return Err(refuse("prompt_invalid", "unknown section condition"));
            }
            if let Some(frame) = s["mc"].as_str() {
                validate_frame(frame)?;
            }
            if s.get("file").is_some() {
                if let Some(profile) = profile {
                    check_text(profile.member(s, "file")?)?;
                }
            }
        }
    }
    if let Some(profile) = profile {
        for entry in list(body, "categories")
            .iter()
            .chain(list(&body["extraction"], "events"))
        {
            check_text(profile.member(entry, "definition_file")?)?;
        }
    }
    Ok(())
}

#[cfg(test)]
#[path = "load_tests.rs"]
mod tests;
