use std::path::Path;

use super::{assert_readback, checkpoint_pragma_statements, StoreFile};
use crate::context_db::ContextDb;

#[test]
fn checkpoint_policy_adds_exactly_one_statement_on_macos_and_none_elsewhere() {
    for store in [StoreFile::Context, StoreFile::Sessions] {
        assert_eq!(
            checkpoint_pragma_statements("macos", store),
            ["PRAGMA checkpoint_fullfsync=ON;"]
        );
        for os in ["linux", "windows", "freebsd", "ios"] {
            assert!(checkpoint_pragma_statements(os, store).is_empty(), "{os}");
        }
    }
}

#[test]
fn checkpoint_flush_readback_for_context_openers() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("context.db");
    let created = ContextDb::create(&path).unwrap();
    created.with_connection(|conn| assert_readback(conn, "new foreground context store"));
    drop(created);

    for (name, open) in [
        (
            "foreground context store",
            ContextDb::open as fn(&Path) -> _,
        ),
        ("search indexer context store", ContextDb::open_background),
        ("offline move context store", ContextDb::open_for_move),
    ] {
        let db = open(&path).unwrap();
        db.with_connection(|conn| assert_readback(conn, name));
    }

    let agent_data = crate::agent_data::source::connect(&path).unwrap();
    assert_readback(&agent_data, "agent-data context writer");
}

#[test]
fn cjk_function_is_installed_on_every_context_open_path() {
    fn check(conn: &rusqlite::Connection) {
        let split: String = conn
            .query_row("SELECT mc_cjk_split('a中文b')", [], |row| row.get(0))
            .unwrap();
        assert_eq!(split, "a\u{2063}中\u{2063}文\u{2063}b");
    }

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("mc.db");
    ContextDb::create(&path)
        .unwrap()
        .with_connection(|conn| check(conn));
    for open in [
        ContextDb::open as fn(&Path) -> _,
        ContextDb::open_background,
        ContextDb::open_for_move,
    ] {
        open(&path).unwrap().with_connection(|conn| check(conn));
    }
    ContextDb::open(&path)
        .unwrap()
        .with_search_reader(|conn, _| {
            assert!(conn.is_readonly("main").unwrap());
            check(conn);
        });
    check(&ContextDb::fresh_in_memory());
    ContextDb::in_memory_lab()
        .unwrap()
        .with_connection(|conn| check(conn));
    check(&crate::agent_data::source::connect(&path).unwrap());
    check(crate::import::snapshot::create(&path).unwrap().connection());
    check(&crate::harness_switch::rehearsal_tests::fts::open("context", &path).unwrap());
}

#[cfg(unix)]
#[test]
fn readers_open_a_store_in_a_linked_folder_but_no_link_in_its_place() {
    use std::os::unix::fs::symlink;

    let dir = tempfile::tempdir().unwrap();
    let (folder, linked) = (dir.path().join("folder"), dir.path().join("linked"));
    std::fs::create_dir(&folder).unwrap();
    symlink(&folder, &linked).unwrap();
    drop(ContextDb::create(&folder.join("mc.db")).unwrap());
    symlink(folder.join("mc.db"), folder.join("link.db")).unwrap();

    for open in [super::immutable, super::read_only] {
        let conn = open(&linked.join("mc.db")).unwrap();
        let tables: i64 = conn
            .query_row("SELECT count(*) FROM sqlite_schema", [], |row| row.get(0))
            .unwrap();
        assert!(tables > 0);
        for path in [folder.join("link.db"), linked.join("link.db")] {
            assert_eq!(
                open(&path).unwrap_err().sqlite_error_code(),
                Some(rusqlite::ErrorCode::CannotOpen)
            );
        }
        assert!(open(&dir.path().join("missing/mc.db")).is_err());
    }
}

fn closing(bytes: &[u8], open: usize, left: u8, right: u8) -> usize {
    let mut depth = 1;
    open + 1
        + bytes[open + 1..]
            .iter()
            .position(|byte| {
                if *byte == left {
                    depth += 1;
                } else if *byte == right {
                    depth -= 1;
                }
                depth == 0
            })
            .expect("balanced source delimiter")
}

fn production_source(
    source: &str,
    strings_comments: &regex::Regex,
    test_items: &regex::Regex,
) -> String {
    production_source_and_tests(source, strings_comments, test_items).0
}

/// The production code of `source` with strings and comments blanked, and
/// the byte ranges of its test items.
fn production_source_and_tests(
    source: &str,
    strings_comments: &regex::Regex,
    test_items: &regex::Regex,
) -> (String, Vec<std::ops::RangeInclusive<usize>>) {
    let mut code = source.as_bytes().to_owned();
    let blank = |bytes: &mut [u8]| {
        for byte in bytes {
            if *byte != b'\n' {
                *byte = b' ';
            }
        }
    };
    for token in strings_comments.find_iter(source) {
        blank(&mut code[token.range()]);
    }
    let masked = std::str::from_utf8(&code).unwrap();
    let ranges: Vec<_> = test_items
        .find_iter(masked)
        .map(|item| {
            let end = item.end() - 1;
            item.start()..=if code[end] == b'{' {
                closing(&code, end, b'{', b'}')
            } else {
                end
            }
        })
        .collect();
    for range in &ranges {
        blank(&mut code[range.clone()]);
    }
    (String::from_utf8(code).unwrap(), ranges)
}

/// The string literals of `source` outside its test items, quotes included.
pub(crate) fn production_strings(source: &str) -> Vec<String> {
    let (tokens, test_items) = scanners();
    let (_, tests) = production_source_and_tests(source, &tokens, &test_items);
    tokens
        .find_iter(source)
        .filter(|token| tests.iter().all(|range| !range.contains(&token.start())))
        .map(|token| token.as_str().to_owned())
        .filter(|token| !token.starts_with('/') && !token.starts_with('\''))
        .collect()
}

/// What matches a string or comment, and what starts a test item.
fn scanners() -> (regex::Regex, regex::Regex) {
    use regex::Regex;
    let text = Regex::new(r####"(?s)r###".*?"###|r##".*?"##|r#".*?"#|"(?:\\.|[^"\\])*"|'(?:\\.|[^'\\\n])'|//[^\n]*|/\*.*?\*/"####).unwrap();
    let test_items = Regex::new(r"(?m)^\s*#\[cfg\(test\)\]\s*(?:#\[[^\]\n]+\]\s*)*(?:pub(?:\([^)]*\))?\s+)?(?:async\s+)?(?:mod|fn|impl)\b[^;{]*[;{]").unwrap();
    (text, test_items)
}

pub(crate) fn fixture_source(path: &str) -> bool {
    let path = Path::new(path);
    let test_name = |name: &str| {
        matches!(name, "test" | "tests" | "test_support")
            || name.ends_with("_tests")
            || name.ends_with("-tests")
            || name.starts_with("test_")
    };
    if path
        .file_stem()
        .and_then(|part| part.to_str())
        .is_some_and(test_name)
        || path
            .parent()
            .unwrap()
            .components()
            .any(|part| part.as_os_str().to_str().is_some_and(test_name))
    {
        return true;
    }
    // These sources are imported only from test-only module declarations.
    matches!(
        path.to_str().unwrap(),
        "context_db_creation_probe.rs"
            | "store_commit_probe.rs"
            | "legacy_projects/r2_joins_perf.rs"
            | "move_in/finished_store_pin.rs"
            | "retire/metadata_test_guard.rs"
            | "agent_data/r2_trial.rs"
            | "search/message_row_map_cleanup_measurement.rs"
    ) || rehearsal_support(path.to_str().unwrap())
}

/// A support file of the rehearsal tests, which run a chat's move to another
/// harness on copies of real stores: every `rehearsal_*.rs` beside
/// `harness_switch/rehearsal_tests.rs` except that file itself. They open
/// generated stores and store copies directly, and they are test code: the
/// rehearsal module is compiled only for tests and imports each of them by
/// `#[path]`. `rehearsal_support_files_are_imported_only_by_the_test_module`
/// fails if a file with such a name is ever reachable from production code.
fn rehearsal_support(path: &str) -> bool {
    path.strip_prefix("harness_switch/rehearsal_")
        .is_some_and(|rest| rest.ends_with(".rs") && rest != "tests.rs")
}

#[test]
fn rehearsal_support_files_are_imported_only_by_the_test_module() {
    use regex::Regex;
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let parent = crate::embedded_text_tests::source_text(&root.join("harness_switch.rs"));
    assert!(
        Regex::new(r"#\[cfg\(test\)\]\s*pub\(crate\) mod rehearsal_tests;")
            .unwrap()
            .is_match(&parent),
        "the rehearsal module must be compiled only for tests"
    );
    let importer = root.join("harness_switch/rehearsal_tests.rs");
    let imports = crate::embedded_text_tests::source_text(&importer);
    let mut support = Vec::new();
    for entry in std::fs::read_dir(root.join("harness_switch")).unwrap() {
        let name = entry.unwrap().file_name().into_string().unwrap();
        if rehearsal_support(&format!("harness_switch/{name}")) {
            assert!(
                imports.contains(&format!("#[path = \"{name}\"]")),
                "{name} is not imported by the rehearsal test module"
            );
            support.push(name);
        }
    }
    assert!(!support.is_empty(), "no rehearsal support file was found");
    let mut directories = vec![root.clone()];
    while let Some(dir) = directories.pop() {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            let relative = crate::embedded_text_tests::relative_name(&root, &path);
            if path.is_dir() {
                directories.push(path);
            } else if path.extension().is_some_and(|ext| ext == "rs")
                && path != importer
                && !rehearsal_support(&relative)
                && !path.ends_with("sqlite_checkpoint_tests.rs")
            {
                let source = crate::embedded_text_tests::source_text(&path);
                for name in &support {
                    assert!(
                        !source.contains(&format!("{name}\"")),
                        "{} also imports {name}",
                        path.display()
                    );
                }
            }
        }
    }
}

#[test]
fn checkpoint_policy_is_the_only_raw_writable_open_for_existing_stores() {
    use regex::Regex;
    let (text, test_items) = scanners();
    let open = Regex::new(r"\b(\w+)\s*::\s*open(?:_with_flags(?:_and_vfs)?)?\s*\(").unwrap();
    let alias =
        Regex::new(r"\bConnection\s+as\s+(\w+)|\btype\s+(\w+)\s*=\s*(?:rusqlite::)?Connection\s*;")
            .unwrap();
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut directories = vec![root.clone()];
    let mut actual = Vec::new();
    while let Some(dir) = directories.pop() {
        for entry in std::fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            if entry.file_type().unwrap().is_dir() {
                directories.push(path);
            } else if path.extension().is_some_and(|ext| ext == "rs") {
                let relative = path
                    .strip_prefix(&root)
                    .unwrap()
                    .to_str()
                    .unwrap()
                    .replace('\\', "/");
                if fixture_source(&relative) {
                    continue;
                }
                let source = crate::embedded_text_tests::source_text(&path);
                let code = production_source(&source, &text, &test_items);
                assert!(
                    relative == "sqlite_checkpoint.rs" || !code.contains("OPEN_NOFOLLOW"),
                    "{relative}: this flag refuses linked folders, too; \
                     sqlite_checkpoint's readers resolve them first"
                );
                let aliases: Vec<_> = alias
                    .captures_iter(&code)
                    .map(|name| name.get(1).or_else(|| name.get(2)).unwrap().as_str())
                    .collect();
                for call in open.captures_iter(&code) {
                    if &call[1] != "Connection" && !aliases.contains(&&call[1]) {
                        continue;
                    }
                    let starts = call.get(0).unwrap();
                    let end = closing(code.as_bytes(), starts.end() - 1, b'(', b')');
                    let expression = &code[starts.start()..=end];
                    if expression.contains("OpenFlags::SQLITE_OPEN_READ_ONLY") {
                        continue;
                    }
                    let compact: String = expression
                        .chars()
                        .filter(|ch| !ch.is_whitespace())
                        .collect();
                    actual.push(format!("{relative}: {compact}"));
                }
            }
        }
    }
    actual.sort_unstable();
    assert_eq!(
        actual,
        ["sqlite_checkpoint.rs: Connection::open_with_flags(path,flags)"],
        "On-disk writers must open through sqlite_checkpoint"
    );
}
