//! `ctx_memory`'s `category` argument: a write names one of the categories
//! of the session's memory profile, and a session whose profile was not
//! chosen writes nothing.

use serde_json::{json, Value};

use super::*;
use crate::memory_categories::Stream;
use crate::memory_context::ContextAnswer;
use crate::memory_levels::Authority;
use crate::memory_profile::MemoryContext;

const PROJECT: &str = "pj-a";

fn database() -> (tempfile::TempDir, Connection) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("context.db");
    drop(crate::context_db::ContextDb::create_for_tests(&path).unwrap());
    let conn =
        crate::sqlite_checkpoint::open_context(&path, rusqlite::OpenFlags::default()).unwrap();
    crate::memory_profile::visibility::install_sql(&conn).unwrap();
    (dir, conn)
}

/// The memory context of a project with this domain, from Entorhinal's
/// recorded answer. No domain chooses the bundled coding profile; a domain
/// no profile serves chooses none.
fn context(domain: Option<&str>) -> MemoryContext {
    let records: Vec<Value> = serde_json::from_str(include_str!(
        "../testdata/entorhinal-memory/pre-1.4/memory-context-v1/context-project.json"
    ))
    .unwrap();
    let mut result = records[0]["reply"]["result"].clone();
    result["domain"] = json!(domain);
    let project = serde_json::from_value(result).unwrap();
    crate::memory_profile::resolve(
        &ContextAnswer::Answer(project),
        &ContextAnswer::NotAnswering,
        &[],
    )
}

fn writer(authority: Option<&Authority>) -> Writer<'_> {
    Writer {
        harness: "mock",
        session: "s1",
        project: PROJECT,
        authority,
        line: None,
    }
}

fn memories(conn: &Connection) -> i64 {
    conn.query_row("SELECT count(*) FROM memories", [], |row| row.get(0))
        .unwrap()
}

/// The fact tags of the bundled coding profile, as a refusal lists them.
fn fact_tags() -> String {
    Categories::bundled()
        .facts()
        .map(|category| category.tag.as_str())
        .collect::<Vec<_>>()
        .join(", ")
}

/// A tag the bundled profile files memories about the user under.
fn user_tag() -> String {
    Categories::bundled()
        .all()
        .find(|category| category.stream == Stream::User)
        .expect("the bundled profile has a category about the user")
        .tag
        .clone()
}

fn save(conn: &mut Connection, who: &Writer, content: &str, category: &str) -> i64 {
    let input = json!({"action": "write", "content": content, "category": category, "ids": []});
    let reply = run(conn, who, &input).unwrap();
    assert!(reply.starts_with("Saved memory [ID:"), "{reply}");
    conn.query_row(
        "SELECT id FROM memories WHERE content = ?1",
        [content],
        |row| row.get(0),
    )
    .unwrap()
}

#[test]
fn a_write_under_a_tag_the_profile_lacks_is_refused_and_names_the_valid_ones() {
    let (_dir, mut conn) = database();
    let authority = Authority::from_context(&context(None)).unwrap();
    for who in [writer(Some(&authority)), writer(None)] {
        for level in ["project", "workspace"] {
            let input = json!({"action": "write", "content": "People sit by team.", "category": "PEOPLE", "level": level, "ids": []});
            assert_eq!(
                run(&mut conn, &who, &input).unwrap_err(),
                format!(
                    "Error: \"PEOPLE\" is not one of this project's memory categories ({}); memory was not saved.",
                    fact_tags()
                )
            );
        }
    }
    assert_eq!(memories(&conn), 0);
}

#[test]
fn a_category_about_the_user_is_refused_for_a_project_memory_and_taken_for_a_global_one() {
    let (_dir, mut conn) = database();
    let authority = Authority::from_context(&context(None)).unwrap();
    let who = writer(Some(&authority));
    let tag = user_tag();
    let project =
        json!({"action": "write", "content": "Prefers tables.", "category": tag, "ids": []});
    let refused = run(&mut conn, &who, &project).unwrap_err();
    assert!(
        refused.starts_with(&format!(
            "Error: \"{tag}\" is not one of this project's memory categories ({});",
            fact_tags()
        )),
        "{refused}"
    );
    let global = json!({"action": "write", "content": "Prefers tables.", "category": tag, "level": "global", "ids": []});
    assert!(run(&mut conn, &who, &global)
        .unwrap()
        .starts_with("Not saved as a memory:"));
    // A global write may also name a fact category; the review files it.
    let fact = Categories::bundled().facts().next().unwrap().tag.clone();
    let global = json!({"action": "write", "content": "Uses tabs.", "category": fact, "level": "global", "ids": []});
    assert!(run(&mut conn, &who, &global).is_ok());
    let unknown = json!({"action": "write", "content": "Uses tabs.", "category": "PEOPLE", "level": "global", "ids": []});
    let refused = run(&mut conn, &who, &unknown).unwrap_err();
    // At the global level the refusal lists the categories about the user too.
    assert!(
        refused.contains(&tag) && refused.contains(&fact),
        "{refused}"
    );
    assert_eq!(memories(&conn), 0);
}

#[test]
fn a_session_whose_profile_was_not_chosen_writes_nothing_and_still_reads_and_archives() {
    let (_dir, mut conn) = database();
    // A memory the project already had, saved while its profile was chosen.
    let coding = Authority::from_context(&context(None)).unwrap();
    let fact = Categories::bundled().facts().next().unwrap().tag.clone();
    let id = save(
        &mut conn,
        &writer(Some(&coding)),
        "Views count from one.",
        &fact,
    );

    let unresolved = context(Some("@test/domain-nobody-serves"));
    assert_eq!(unresolved.profile.state, "unresolved");
    let authority = Authority::from_context(&unresolved).unwrap();
    let who = writer(Some(&authority));
    let reason = "This project's category has no memory pack on this computer";
    for level in ["project", "workspace", "global"] {
        let input = json!({"action": "write", "content": "Uses tabs.", "category": fact, "level": level, "ids": []});
        assert_eq!(
            run(&mut conn, &who, &input).unwrap_err(),
            format!("Error: {reason}; memory was not saved.")
        );
    }
    let update = json!({"action": "update", "content": "Views count from zero.", "category": fact, "ids": [id]});
    assert_eq!(
        run(&mut conn, &who, &update).unwrap_err(),
        format!("Error: {reason}; nothing was changed.")
    );
    assert_eq!(memories(&conn), 1);
    assert_eq!(
        conn.query_row("SELECT count(*) FROM memory_observations", [], |row| row
            .get::<_, i64>(0))
            .unwrap(),
        0
    );
    let get = json!({"action": "get", "content": "", "category": fact, "ids": [id]});
    assert!(run(&mut conn, &who, &get)
        .unwrap()
        .contains("Views count from one."));
    let archive = json!({"action": "archive", "content": "", "category": fact, "ids": [id]});
    assert!(run(&mut conn, &who, &archive)
        .unwrap()
        .starts_with("Archived memory [ID:"));
}

#[test]
fn each_refused_profile_state_says_why() {
    let mut context = context(Some("@test/domain-nobody-serves"));
    let mut said = Vec::new();
    for state in ["unresolved", "conflict", "blocked", "unavailable"] {
        context.profile.state = state.into();
        let reason = Categories::of_context(&context)
            .refused()
            .unwrap_or_else(|| panic!("{state} is not refused"));
        assert!(
            !said.contains(&reason),
            "{state} repeats another state's sentence"
        );
        said.push(reason);
    }
    for state in ["resolved", "entorhinal_not_answering"] {
        context.profile.state = state.into();
        assert_eq!(Categories::of_context(&context).refused(), None, "{state}");
    }
}

#[test]
fn an_update_may_repeat_a_memorys_own_older_tag_but_not_move_it_to_an_unknown_one() {
    let (_dir, mut conn) = database();
    let authority = Authority::from_context(&context(None)).unwrap();
    let who = writer(Some(&authority));
    let fact = Categories::bundled().facts().next().unwrap().tag.clone();
    let id = save(&mut conn, &who, "The build is slow on Mondays.", &fact);
    // A row written before the profile's categories, under a name no
    // profile declares any more.
    conn.execute(
        "UPDATE memories SET origin_category = 'OLD_NAME' WHERE id = ?1",
        [id],
    )
    .unwrap();

    let moved = json!({"action": "update", "content": "The build is slow on Tuesdays.", "category": "OTHER_NAME", "ids": [id]});
    assert_eq!(
        run(&mut conn, &who, &moved).unwrap_err(),
        format!(
            "Error: \"OTHER_NAME\" is not one of this project's memory categories ({}); nothing was changed.",
            fact_tags()
        )
    );
    let row = memory_writes::get_memory(&conn, id).unwrap().unwrap();
    assert_eq!(row.content, "The build is slow on Mondays.");

    let same = json!({"action": "update", "content": "The build is slow on Tuesdays.", "category": "OLD_NAME", "ids": [id]});
    assert_eq!(
        run(&mut conn, &who, &same).unwrap(),
        format!("Updated memory [ID: {id}] in OLD_NAME.")
    );
    let row = memory_writes::get_memory(&conn, id).unwrap().unwrap();
    assert_eq!(row.content, "The build is slow on Tuesdays.");
    assert_eq!(row.category, "OLD_NAME");

    // Naming one of the profile's categories moves it there.
    let filed = json!({"action": "update", "content": "The build is slow on Tuesdays, measured.", "category": fact, "ids": [id]});
    assert_eq!(
        run(&mut conn, &who, &filed).unwrap(),
        format!("Updated memory [ID: {id}] in {fact}.")
    );
    assert_eq!(
        memory_writes::get_memory(&conn, id)
            .unwrap()
            .unwrap()
            .category,
        fact
    );
}

/// The head's line is all that an agent knows about the categories, so it
/// names exactly what a write may use.
#[test]
fn the_heads_line_names_every_category_that_a_write_takes() {
    let mut profiles: Vec<Categories> = crate::memory_profile::installed()
        .iter()
        .map(Categories::of_profile)
        .collect();
    assert!(profiles.len() >= 2);
    profiles.push(Categories::of_context(
        &crate::memory_profile::desk_tests::context(),
    ));
    for categories in &profiles {
        let line = categories.guide().unwrap();
        let (facts, about_person) = line
            .split_once("ith level \"global\"")
            .unwrap_or((&line, ""));
        for category in categories.all() {
            let named = |text: &str| {
                text.split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
                    .any(|word| word == category.tag)
            };
            let tag = &category.tag;
            assert_eq!(
                named(facts),
                known_category(categories, tag, Level::Project),
                "{line}"
            );
            assert_eq!(
                named(facts) || named(about_person),
                known_category(categories, tag, Level::Global),
                "{line}"
            );
        }
    }
}
