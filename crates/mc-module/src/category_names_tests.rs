//! No category name of the coding profile is written into the module's
//! code: neither its tags nor the ids it files them under. A session's
//! categories come from its memory profile ([`crate::memory_categories`]);
//! a name spelled in the code would hold for the coding profile only, and
//! every other profile would quietly miss it.
//!
//! The scan reads the module's production source as the embedded-text
//! check does ([`crate::embedded_text_tests`]): test modules and test files
//! are left out, and so are the files of modules compiled for tests only
//! (declared under `#[cfg(test)]`), the profiles and other assets, which
//! are not Rust. The store upgrade (`context_migrations.rs`) keeps its
//! frozen copy of the coding profile's old tag map and of the 0.49 settings'
//! defaults, so it may name them. Any other file that keeps a name on
//! purpose is listed, with the reason, in [`EXCEPTIONS`].
//!
//! The scan reads each string literal's value, escapes decoded, so a name
//! spelled with escapes is found. It does not evaluate macros: a name
//! assembled from pieces, such as `concat!("ARCHI", "TECTURE")` or
//! `format!("{}{}", "NA", "MING")`, is not found.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use crate::embedded_text_tests::{production_source, shipped_rust_sources, shipped_source_roots};

/// The coding profile's five tags and the seven older names its memories
/// were filed under before them.
const NAMES: [&str; 12] = [
    "PROJECT_RULES",
    "ARCHITECTURE",
    "CONSTRAINTS",
    "CONFIG_VALUES",
    "NAMING",
    "ARCHITECTURE_DECISIONS",
    "CONFIG_DEFAULTS",
    "USER_PREFERENCES",
    "USER_DIRECTIVES",
    "ENVIRONMENT",
    "WORKFLOW_RULES",
    "KNOWN_ISSUES",
];

/// The ids the coding profile files its five tags under: naming one ties
/// the code to the coding profile just as naming its tag does.
const IDS: [&str; 5] = [
    "swe:project-rules",
    "swe:architecture",
    "swe:constraints",
    "swe:config-values",
    "swe:naming",
];

/// The file that may name them: the store upgrade's frozen map.
const STORE_UPGRADE: &str = "src/context_migrations.rs";

/// Names one production file keeps on purpose, each with the reason.
const EXCEPTIONS: &[(&str, &str, &str)] = &[(
    "src/dreamer/tasks/directive.rs",
    "swe:project-rules",
    // The verify and map tasks treat a project rule that tells how to act
    // (a directive) differently from a fact the code decides. Which
    // categories of another pack hold such directives is for the pack
    // format to say, and it says nothing yet; until it does, only the
    // coding pack's project rules are recognised as directives.
    "which categories hold directives is not yet a pack setting",
)];

/// Each string literal of `source` (plain, raw and byte strings), with the
/// line it starts on, as the value it spells: escapes in a plain or byte
/// string stand for what they encode, so `"\x4eAMING"` reads as the tag
/// it spells. Comments and character literals are skipped.
fn string_literals(source: &str) -> Vec<(usize, String)> {
    let bytes = source.as_bytes();
    let line = |at: usize| source[..at].bytes().filter(|&b| b == b'\n').count() + 1;
    let identifier =
        |at: usize| at > 0 && (bytes[at - 1].is_ascii_alphanumeric() || bytes[at - 1] == b'_');
    let mut literals = Vec::new();
    let mut at = 0;
    while at < bytes.len() {
        let rest = &source[at..];
        if rest.starts_with("//") {
            at += rest.find('\n').unwrap_or(rest.len());
        } else if rest.starts_with("/*") {
            at += rest.find("*/").map_or(rest.len(), |end| end + 2);
        } else if let Some(quoted) = rest.strip_prefix('\'') {
            // A character literal, or a lifetime.
            match quoted.chars().next() {
                Some('\\') => {
                    // The escaped character, then up to the closing quote.
                    let after = rest.get(3..).unwrap_or_default();
                    at += 3 + after.find('\'').map_or(after.len(), |end| end + 1);
                }
                Some(c) if quoted[c.len_utf8()..].starts_with('\'') => at += 2 + c.len_utf8(),
                _ => at += 1,
            }
        } else if !identifier(at)
            && (rest.starts_with("r\"")
                || rest.starts_with("r#")
                || rest.starts_with("br\"")
                || rest.starts_with("br#"))
        {
            let prefix = if rest.starts_with('b') { 2 } else { 1 };
            let hashes = rest[prefix..].bytes().take_while(|&b| b == b'#').count();
            let open = prefix + hashes;
            if rest.as_bytes().get(open) != Some(&b'"') {
                at += 1;
                continue;
            }
            let close = format!("\"{}", "#".repeat(hashes));
            let body = &rest[open + 1..];
            let end = body.find(&close).unwrap_or(body.len());
            literals.push((line(at), body[..end].to_owned()));
            at += open + 1 + end + close.len();
        } else if rest.starts_with('"') || (!identifier(at) && rest.starts_with("b\"")) {
            let open = rest.find('"').unwrap();
            let body = &rest[open + 1..];
            let mut end = 0;
            let body_bytes = body.as_bytes();
            while end < body_bytes.len() && body_bytes[end] != b'"' {
                end += if body_bytes[end] == b'\\' { 2 } else { 1 };
            }
            let end = end.min(body.len());
            literals.push((line(at), unescape(&body[..end])));
            at += open + 1 + end + 1;
        } else {
            at += rest.chars().next().map_or(1, char::len_utf8);
        }
    }
    literals
}

/// What the escapes of a plain or byte string's `body` stand for: `\n` and
/// the other single-letter escapes, `\xNN`, `\u{...}`, and a line ending
/// after a backslash, which drops the line break and the indentation after
/// it.
fn unescape(body: &str) -> String {
    let mut value = String::with_capacity(body.len());
    let mut chars = body.chars().peekable();
    let code = |digits: String| {
        u32::from_str_radix(&digits, 16)
            .ok()
            .and_then(char::from_u32)
    };
    while let Some(c) = chars.next() {
        if c != '\\' {
            value.push(c);
            continue;
        }
        match chars.next() {
            Some('n') => value.push('\n'),
            Some('r') => value.push('\r'),
            Some('t') => value.push('\t'),
            Some('0') => value.push('\0'),
            Some('x') => value.extend(code(chars.by_ref().take(2).collect())),
            Some('u') if chars.peek() == Some(&'{') => {
                chars.next();
                let digits = chars
                    .by_ref()
                    .take_while(|c| *c != '}')
                    .filter(|c| *c != '_')
                    .collect();
                value.extend(code(digits));
            }
            Some('\n') => {
                while chars.peek().is_some_and(|c| c.is_whitespace()) {
                    chars.next();
                }
            }
            Some(other) => value.push(other),
            None => {}
        }
    }
    value
}

/// The category names `text` spells as a tag or a coding category id:
/// standing on their own, not part of a longer name, and not a document's
/// file name such as `ARCHITECTURE.md`.
fn names_in(text: &str) -> Vec<&'static str> {
    let word = |c: Option<char>| c.is_some_and(|c| c.is_ascii_alphanumeric() || c == '_');
    NAMES
        .iter()
        .chain(IDS.iter())
        .copied()
        .filter(|name| {
            text.match_indices(name).any(|(at, _)| {
                let after = &text[at + name.len()..];
                !word(text[..at].chars().next_back())
                    && !word(after.chars().next())
                    && !after.starts_with(".md")
            })
        })
        .collect()
}

/// The files of the modules `file` declares (`mod name;`), each with
/// whether its declaration is under `#[cfg(test)]`.
fn declared_modules(file: &Path, source: &str) -> Vec<(PathBuf, bool)> {
    let here = file.parent().unwrap();
    // Children of `lib.rs` and `mod.rs` sit beside them; those of `x.rs` in
    // `x/`.
    let children = match file.file_name().and_then(|name| name.to_str()) {
        Some("lib.rs" | "mod.rs") => here.to_path_buf(),
        _ => here.join(file.file_stem().unwrap()),
    };
    let mut modules = Vec::new();
    let (mut test, mut path) = (false, None);
    for line in source.lines().map(str::trim) {
        if line.starts_with("#[cfg(test)]")
            || line.starts_with("#[cfg(all(test,")
            || line.starts_with("#[cfg(any(test, feature = \"test-support\"))]")
        {
            test = true;
        } else if let Some(rest) = line.strip_prefix("#[path = \"") {
            path = rest.split_once('"').map(|(path, _)| here.join(path));
        } else if line.starts_with("#[") || line.starts_with("//") {
            // Another attribute or a comment between them and the item.
        } else {
            let declared = line
                .trim_start_matches("pub(crate) ")
                .trim_start_matches("pub(super) ")
                .trim_start_matches("pub ")
                .strip_prefix("mod ")
                .and_then(|rest| rest.strip_suffix(';'));
            if let Some(name) = declared {
                let file = path.take().unwrap_or_else(|| {
                    let flat = children.join(format!("{name}.rs"));
                    if flat.exists() {
                        flat
                    } else {
                        children.join(name).join("mod.rs")
                    }
                });
                modules.push((file, test));
            }
            (test, path) = (false, None);
        }
    }
    modules
}

/// Every Rust file under `dir`, test files included.
fn every_rust_file(dir: &Path, files: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            every_rust_file(&path, files);
        } else if path.extension().is_some_and(|extension| extension == "rs") {
            files.push(path);
        }
    }
}

/// The source files under `src` compiled only for tests: each module
/// declared under `#[cfg(test)]`, and every module those declare in turn,
/// except a file a production module also declares (directly, or through
/// other production modules from `lib.rs` or `main.rs`): that file is
/// compiled for production too. A declaration can name a file by another
/// spelling than the walk of `src` finds it under (`nested/../shared.rs`,
/// or through a link), so every existing file is known by the walk's
/// spelling of the same real file: two spellings of one file are one file,
/// and the set comes back in the walk's spelling.
pub(crate) fn test_only_files(src: &Path) -> BTreeSet<PathBuf> {
    let mut files = Vec::new();
    every_rust_file(src, &mut files);
    let spelled: BTreeMap<PathBuf, PathBuf> = files
        .iter()
        .filter_map(|file| Some((file.canonicalize().ok()?, file.clone())))
        .collect();
    let identity = |path: PathBuf| {
        path.canonicalize()
            .ok()
            .and_then(|real| spelled.get(&real).cloned())
            .unwrap_or(path)
    };
    let declared: Vec<(PathBuf, Vec<(PathBuf, bool)>)> = files
        .iter()
        .map(|file| {
            let source = fs::read_to_string(file).unwrap();
            let modules = declared_modules(file, &source)
                .into_iter()
                .map(|(module, test)| (identity(module), test))
                .collect();
            (file.clone(), modules)
        })
        .collect();
    let mut test_only: BTreeSet<PathBuf> = declared
        .iter()
        .flat_map(|(_, modules)| modules.iter())
        .filter(|(_, test)| *test)
        .map(|(module, _)| module.clone())
        .collect();
    loop {
        let more: Vec<PathBuf> = declared
            .iter()
            .filter(|(file, _)| test_only.contains(file))
            .flat_map(|(_, modules)| modules.iter().map(|(module, _)| module.clone()))
            .filter(|module| !test_only.contains(module))
            .collect();
        if more.is_empty() {
            break;
        }
        test_only.extend(more);
    }
    let mut production: BTreeSet<PathBuf> = ["lib.rs", "main.rs"]
        .iter()
        .map(|root| src.join(root))
        .filter(|root| root.exists())
        .collect();
    loop {
        let more: Vec<PathBuf> = declared
            .iter()
            .filter(|(file, _)| production.contains(file))
            .flat_map(|(_, modules)| modules.iter())
            .filter(|(module, test)| !test && !production.contains(module))
            .map(|(module, _)| module.clone())
            .collect();
        if more.is_empty() {
            break;
        }
        production.extend(more);
    }
    test_only.retain(|file| !production.contains(file));
    test_only
}

#[test]
fn no_category_name_is_written_in_the_modules_code() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let files = shipped_rust_sources();
    assert!(files.len() > 100, "the scan found the module's sources");
    let test_only: BTreeSet<_> = shipped_source_roots()
        .iter()
        .flat_map(|src| test_only_files(src))
        .collect();
    assert!(
        test_only.contains(&root.join("../mc-view/src/memory_legacy.rs")),
        "the scan knows the modules compiled for tests only"
    );
    let mut found = Vec::new();
    for (name, file) in files {
        let relative = Path::new("src").join(name);
        if relative == Path::new(STORE_UPGRADE) || test_only.contains(&file) {
            continue;
        }
        let source = production_source(&fs::read_to_string(&file).unwrap());
        for (line, literal) in string_literals(&source) {
            for name in names_in(&literal) {
                let excepted = EXCEPTIONS
                    .iter()
                    .any(|(path, kept, _)| relative == Path::new(path) && *kept == name);
                if !excepted {
                    found.push(format!("{}:{line}: {name}", relative.display()));
                }
            }
        }
    }
    assert!(
        found.is_empty(),
        "category names written in the module's code; take them from the session's categories (memory_categories):\n{}",
        found.join("\n")
    );
}

/// The ids the scan looks for are the bundled coding pack's, and each
/// exception still names what it is kept for, so neither goes stale.
#[test]
fn the_ids_are_the_coding_packs_and_each_exception_is_still_needed() {
    let mut bundled: Vec<&str> = crate::memory_categories::Categories::bundled()
        .facts()
        .map(|category| category.id.as_str())
        .collect();
    bundled.sort_unstable();
    let mut ids = IDS.to_vec();
    ids.sort_unstable();
    assert_eq!(bundled, ids);
    for (path, name, _) in EXCEPTIONS {
        let relative = Path::new(path).strip_prefix("src").unwrap();
        let paths: Vec<_> = shipped_source_roots()
            .iter()
            .map(|root| root.join(relative))
            .filter(|candidate| candidate.is_file())
            .collect();
        assert_eq!(paths.len(), 1, "{path} must name one source file");
        let source = production_source(&fs::read_to_string(&paths[0]).unwrap());
        assert!(
            string_literals(&source)
                .iter()
                .any(|(_, literal)| names_in(literal).contains(name)),
            "{path} no longer names {name}; drop its exception"
        );
    }
}

#[test]
fn the_scan_finds_a_name_in_every_kind_of_string_and_nowhere_else() {
    let source = r####"
        let plain = "a NAMING rule";
        let escaped = "say \"CONSTRAINTS\" here";
        let raw = r#"the "ARCHITECTURE" block"#;
        let bytes = b"KNOWN_ISSUES";
        // A comment may say PROJECT_RULES.
        /* So may a block: CONFIG_VALUES. */
        let lifetime: &'static str = "the ARCHITECTURE.md file";
        let longer = "SUPER_NAMING and NAMING_STYLE";
        let character = '"';
        let after = "WORKFLOW_RULES";
        let quote = '\''; let slash = '\\'; let named = "CONFIG_DEFAULTS";
    "####;
    let found: Vec<(usize, &str)> = string_literals(source)
        .into_iter()
        .flat_map(|(line, literal)| names_in(&literal).into_iter().map(move |name| (line, name)))
        .collect();
    assert_eq!(
        found,
        [
            (2, "NAMING"),
            (3, "CONSTRAINTS"),
            (4, "ARCHITECTURE"),
            (5, "KNOWN_ISSUES"),
            (11, "WORKFLOW_RULES"),
            (12, "CONFIG_DEFAULTS")
        ]
    );
}

/// A name spelled with escapes is the name: each kind of escape that can
/// spell a letter is decoded before the scan looks for names.
#[test]
fn a_name_spelled_with_escapes_is_found() {
    let source = r#"
        let hex = "\x4eAMING";
        let unicode = "\u{43}ONSTRAINTS";
        let bytes = b"KNOWN\x5fISSUES";
        let continued = "a rule: \
            WORKFLOW_RULES";
        let line = "first\nARCHITECTURE";
    "#;
    let found: Vec<(usize, &str)> = string_literals(source)
        .into_iter()
        .flat_map(|(line, literal)| names_in(&literal).into_iter().map(move |name| (line, name)))
        .collect();
    assert_eq!(
        found,
        [
            (2, "NAMING"),
            (3, "CONSTRAINTS"),
            (4, "KNOWN_ISSUES"),
            (5, "WORKFLOW_RULES"),
            (7, "ARCHITECTURE")
        ]
    );
}

/// A file a test-only module declares is left out only when no production
/// module declares it too: a `#[path]` from production code compiles it
/// for production as well.
#[test]
fn a_file_production_code_also_declares_is_scanned() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(
        root.join("lib.rs"),
        "#[cfg(test)]\nmod helper;\n#[path = \"helper/child.rs\"]\nmod production;\n",
    )
    .unwrap();
    fs::write(root.join("helper.rs"), "mod child;\nmod only_test;\n").unwrap();
    fs::create_dir(root.join("helper")).unwrap();
    fs::write(root.join("helper/child.rs"), "const X: &str = \"\";\n").unwrap();
    fs::write(root.join("helper/only_test.rs"), "const X: &str = \"\";\n").unwrap();
    let skipped = test_only_files(root);
    assert!(skipped.contains(&root.join("helper.rs")));
    assert!(skipped.contains(&root.join("helper/only_test.rs")));
    assert!(
        !skipped.contains(&root.join("helper/child.rs")),
        "{skipped:?}"
    );
}

/// Production code can declare the same file under another spelling than a
/// test-only module does (`nested/../shared.rs` for `shared.rs`): it is one
/// file, compiled for production, so it is scanned, and a category name in it
/// is found even when it is written with string escapes.
#[test]
fn a_file_production_code_declares_under_another_spelling_is_scanned() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::create_dir(root.join("nested")).unwrap();
    fs::write(
        root.join("lib.rs"),
        "#[cfg(test)]\n#[path = \"shared.rs\"]\nmod helper;\n#[path = \"nested/../shared.rs\"]\nmod production;\n",
    )
    .unwrap();
    fs::write(
        root.join("shared.rs"),
        "pub fn marker() -> &'static str { \"\\u{4E}AMING\" }\n",
    )
    .unwrap();
    let shared = root.join("shared.rs");
    let literals = string_literals(&fs::read_to_string(&shared).unwrap());
    assert_eq!(names_in(&literals[0].1), ["NAMING"]);
    let skipped = test_only_files(root);
    assert!(!skipped.contains(&shared), "{skipped:?}");
}
