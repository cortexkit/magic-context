//! Saving the text of a memory that has passed its end date shows that memory
//! again: its row still holds the text's place, so no second one can.

use crate::context_db::ContextDb;
use crate::memory_writes::*;
use rusqlite::{params, Connection};
use serde_json::{json, Value};

const DAY_MS: i64 = 86_400_000;

const WHO: Writer<'static> = Writer {
    harness: "opencode",
    session: "s1",
    project: "pj-a",
    authority: None,
    line: None,
};

/// A project writer whose profile ends its constraints after 30 days.
fn authority() -> crate::memory_levels::Authority {
    let mut profile = crate::memory_profile::bundled_swe().unwrap();
    profile.body["retention"]["category_ttl_ms"]["swe:constraints"] = (30 * DAY_MS).into();
    use crate::memory_context::ContextAnswer::NotAnswering;
    let context = crate::memory_profile::resolve(&NotAnswering, &NotAnswering, &[]);
    let mut authority = crate::memory_levels::Authority::from_context(&context).unwrap();
    authority.categories = crate::memory_categories::Categories::of_profile(&profile);
    authority
}

fn write(conn: &mut Connection, who: &Writer) -> i64 {
    save(conn, who, "CONSTRAINTS", "Uploads are capped at 5 MB.")
        .unwrap()
        .memory_id
        .unwrap()
}

fn end(conn: &Connection, id: i64) -> Option<i64> {
    conn.query_row(
        "SELECT expires_at FROM memories WHERE id = ?1",
        [id],
        |row| row.get(0),
    )
    .unwrap()
}

fn set_end(conn: &Connection, id: i64, end: i64) {
    conn.execute(
        "UPDATE memories SET expires_at = ?2 WHERE id = ?1",
        params![id, end],
    )
    .unwrap();
}

fn listed(conn: &mut Connection) -> bool {
    crate::memory_tool::run(conn, &WHO, &json!({"action": "list"}))
        .unwrap()
        .contains("Uploads are capped")
}

fn found(conn: &Connection) -> bool {
    let owners = crate::search::sources::MemoryOwners {
        project: Some("pj-a"),
        workspace: None,
        agent: None,
        reader: &Default::default(),
    };
    !crate::search::sources::searchable_memories(conn, owners)
        .unwrap()
        .is_empty()
}

#[test]
fn saving_a_memory_that_ended_shows_it_again_and_can_be_undone() {
    let mut conn = ContextDb::fresh_in_memory();
    let id = write(&mut conn, &WHO);
    let ended = now_ms() - 1;
    set_end(&conn, id, ended);
    assert!(!found(&conn));
    assert_eq!(write(&mut conn, &WHO), id);
    assert_eq!(end(&conn, id), None);
    assert!(found(&conn) && listed(&mut conn));
    let row = get_memory(&conn, id).unwrap().unwrap();
    assert_eq!((row.revision, row.seen_count), (2, 2));

    let entry = person::entry(&conn, id, 2).unwrap().unwrap();
    assert_eq!(entry.before.as_ref().unwrap()["expiresAt"], json!(ended));
    let owner = person::OwnerRef {
        level: "project".into(),
        owner_id: "pj-a".into(),
    };
    let target = person::Target { id, revision: 2 };
    person::undo(&mut conn, &owner, target, &entry).unwrap();
    assert_eq!(end(&conn, id), Some(ended));
}

/// It ends when a new memory of the category would.
#[test]
fn a_memory_shown_again_ends_when_its_category_says() {
    let authority = authority();
    let who = Writer {
        authority: Some(&authority),
        ..WHO
    };
    let mut conn = ContextDb::fresh_in_memory();
    let id = write(&mut conn, &who);
    set_end(&conn, id, 1);
    let before = now_ms();
    assert_eq!(write(&mut conn, &who), id);
    let after = now_ms();
    let end = end(&conn, id).expect("constraints end after 30 days");
    assert!(
        (before + 30 * DAY_MS..=after + 30 * DAY_MS).contains(&end),
        "{end}"
    );
}

/// A memory that is still shown keeps its end date and its revision: the
/// save only counts it as seen.
#[test]
fn saving_a_memory_that_has_not_ended_only_counts_it() {
    let mut conn = ContextDb::fresh_in_memory();
    let id = write(&mut conn, &WHO);
    let later = now_ms() + DAY_MS;
    set_end(&conn, id, later);
    assert_eq!(write(&mut conn, &WHO), id);
    assert_eq!(end(&conn, id), Some(later));
    let row = get_memory(&conn, id).unwrap().unwrap();
    assert_eq!((row.revision, row.seen_count), (1, 2));
    assert!(person::entry(&conn, id, 1).unwrap().is_none());
}

/// Record that memory `id` holds only until `condition`, on `date` when one is
/// given, through the write the dreamer's keeper task makes for such a verdict.
pub(crate) fn keeper_ends(conn: &mut Connection, id: i64, condition: &str, date: Option<&str>) {
    use crate::dreamer::tasks::keeper::finalize;
    let owner = get_memory(conn, id).unwrap().unwrap().owner_id;
    let mut verdict = json!({"id": id, "verdict": "end", "confidence": 95, "note": "temporary", "until": condition});
    if let Some(date) = date {
        verdict["until_date"] = json!(date);
    }
    let verdict = serde_json::from_value(verdict).unwrap();
    let key = decision_key();
    let tx = immediate(conn).unwrap();
    finalize::write_change(
        &tx,
        finalize::Change {
            verdict: &verdict,
            key: &key,
            project: &owner,
            evidence: json!({}),
            today: "2020-01-01".parse().unwrap(),
            now: now_ms(),
            writer: finalize::Writer::Keeper,
        },
    )
    .unwrap()
    .unwrap();
    tx.commit().unwrap();
}

/// What a session of `project` reads of its memories: its memory block, and
/// what `ctx_search` answers to `query`.
pub(crate) fn shown(conn: &Connection, project: &str, query: &str) -> String {
    let rows = crate::head_memories::read_rows(conn, Some(project), None, now_ms()).unwrap();
    let ids = rows.iter().map(|row| row.id).collect();
    let categories = crate::memory_categories::Categories::bundled();
    let block = crate::head_memories::render(&rows, &ids, categories, None).project;
    let owners = crate::search::sources::MemoryOwners {
        project: Some(project),
        workspace: None,
        agent: None,
        reader: &Default::default(),
    };
    let (hits, _) = crate::search::sources::search_memories(
        conn,
        owners,
        query,
        10,
        &Default::default(),
        None,
        None,
        None,
    );
    let hits: Vec<String> = hits.into_iter().map(|hit| hit.content).collect();
    format!("{block}\n{}", hits.join("\n"))
}

/// The keeper gave the memory an end and the end passed. Shown again, it
/// waits for nothing, so neither the block nor the search names the
/// condition. An undo brings both back.
#[test]
fn a_memory_shown_again_no_longer_names_the_end_that_passed() {
    let condition = "The new gateway ships";
    let mut conn = ContextDb::fresh_in_memory();
    let id = write(&mut conn, &WHO);
    keeper_ends(&mut conn, id, condition, Some("2090-05-01"));
    let line = format!("until: {condition}");
    assert_eq!(
        shown(&conn, "pj-a", "uploads capped")
            .matches(&line)
            .count(),
        2
    );
    keeper_ends(&mut conn, id, condition, Some("2020-01-05"));
    assert!(!found(&conn));
    let ended = get_memory(&conn, id).unwrap().unwrap();

    assert_eq!(write(&mut conn, &WHO), id);
    let text = shown(&conn, "pj-a", "uploads capped");
    assert_eq!(text.matches("Uploads are capped").count(), 2, "{text}");
    assert!(!text.contains("until:"), "{text}");
    let again = get_memory(&conn, id).unwrap().unwrap();
    assert_eq!(again.metadata_json.as_deref(), Some("{}"));

    let entry = person::entry(&conn, id, again.revision).unwrap().unwrap();
    let owner = person::OwnerRef {
        level: "project".into(),
        owner_id: "pj-a".into(),
    };
    let target = person::Target {
        id,
        revision: again.revision,
    };
    person::undo(&mut conn, &owner, target, &entry).unwrap();
    assert!(!found(&conn));
    assert_eq!(
        get_memory(&conn, id).unwrap().unwrap().metadata_json,
        ended.metadata_json
    );
}

/// The keeper named a condition without a date, and the memory ended because
/// its category's time ran out. Saved again, it holds without the condition.
#[test]
fn a_memory_whose_category_ended_it_loses_an_undated_condition_too() {
    let mut conn = ContextDb::fresh_in_memory();
    let id = write(&mut conn, &WHO);
    keeper_ends(&mut conn, id, "The new gateway ships", None);
    set_end(&conn, id, 1);
    assert_eq!(write(&mut conn, &WHO), id);
    let text = shown(&conn, "pj-a", "uploads capped");
    assert_eq!(text.matches("Uploads are capped").count(), 2, "{text}");
    assert!(!text.contains("until:"), "{text}");
}

/// An agent's update, merge or restore to a text whose memory has ended names
/// a memory it can't see, so the answer says how to make it visible, and that
/// works.
#[test]
fn an_answer_that_names_an_ended_memory_says_how_to_show_it() {
    let tool = |conn: &mut Connection, input: Value| crate::memory_tool::run(conn, &WHO, &input);
    let text = "Uploads are capped at 5 MB.";
    for action in ["update", "merge", "restore"] {
        let mut conn = ContextDb::fresh_in_memory();
        let ids = ["The cap is 1 MB.", "There is a cap."].map(|text| {
            save(&mut conn, &WHO, "CONSTRAINTS", text)
                .unwrap()
                .memory_id
                .unwrap()
        });
        let input = match action {
            "update" => json!({"action": action, "ids": ids[..1], "content": text}),
            "merge" => json!({"action": action, "ids": ids, "content": text}),
            _ => {
                // The archived one held the text first.
                let write = json!({"action": "update", "ids": ids[..1], "content": text});
                tool(&mut conn, write).unwrap();
                tool(&mut conn, json!({"action": "archive", "ids": ids[..1]})).unwrap();
                let update = json!({"action": "update", "ids": ids[1..], "content": text});
                tool(&mut conn, update).unwrap();
                json!({"action": action, "ids": ids[..1]})
            }
        };
        let holder = if action == "restore" {
            ids[1]
        } else {
            write(&mut conn, &WHO)
        };
        let refused = tool(&mut conn, input.clone()).unwrap_err();
        assert!(!refused.contains("has ended"), "{refused}");
        set_end(&conn, holder, 1);
        let refused = tool(&mut conn, input).unwrap_err();
        assert!(
            refused.contains(&format!("as ID {holder}, which has ended"))
                && refused.contains("action 'write' to show it again"),
            "{action}: {refused}"
        );
        let write = json!({"action": "write", "category": "CONSTRAINTS", "content": text});
        tool(&mut conn, write).unwrap();
        assert_eq!(end(&conn, holder), None, "{action}");
    }
}
