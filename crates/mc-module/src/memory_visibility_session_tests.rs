use super::head_bytes_tests::{execute, head};
use super::*;
use crate::memory_profile::visibility_tests::{
    check_late_pack, coding_context, declaring_context, OPEN, PRIVATE,
};
use rusqlite::{params, OptionalExtension};
use serde_json::json;

const ROWS: [(i64, &str, &str, &str, bool, &str); 7] = [
    (
        201,
        "global",
        "self",
        PRIVATE,
        false,
        "quokka person private rosemary",
    ),
    (
        202,
        "global",
        "self",
        OPEN,
        true,
        "quokka person sensitive thyme",
    ),
    (
        203,
        "workspace",
        "visibility-workspace",
        PRIVATE,
        false,
        "quokka workspace private basil",
    ),
    (
        204,
        "workspace",
        "visibility-workspace",
        OPEN,
        true,
        "quokka workspace sensitive oregano",
    ),
    (
        205,
        "project",
        "own",
        PRIVATE,
        false,
        "quokka project private ginger",
    ),
    (
        206,
        "project",
        "own",
        OPEN,
        true,
        "quokka project sensitive parsley",
    ),
    (
        207,
        "project",
        "own",
        "other-not-installed:private",
        false,
        "quokka unknown namespace cilantro",
    ),
];

fn seed(session: &Session) {
    session.db.as_ref().unwrap().with_connection(|conn| {
        for (id, level, owner, category, sensitive, text) in ROWS {
            let tag = if category == PRIVATE { "MATTER_RULES" } else { "OPEN_FACTS" };
            conn.execute(
                "INSERT INTO memories(id, level, owner_id, category, sensitive, origin_category, content,
                        importance, normalized_hash, first_seen_at, created_at, updated_at, last_seen_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 85, ?8, 1, 1, 1, 1)",
                params![id, level, owner, category, sensitive, tag, text, format!("visibility-{id}")],
            )?;
        }
        Ok::<_, rusqlite::Error>(())
    }).unwrap();
}

#[tokio::test]
async fn restricted_rows_reach_only_the_declaring_session_at_existing_levels() {
    let declaring = declaring_context().await;
    for (context, allowed) in [(coding_context(), false), (declaring.clone(), true)] {
        let dir = tempfile::tempdir().unwrap();
        let (mut session, mut settings) = head(dir.path());
        let (_, client, _, _, _) = fixture();
        settings.memory_enabled = true;
        settings.memory_budget_tokens = 2000;
        settings.profile_budget_tokens = 2000;
        settings.auto_search.enabled = true;
        settings.auto_search.min_prompt_chars = 1;
        settings.auto_search.score_threshold = 0.0;
        session.features.auto_memory = true;
        let carrier = crate::memory_profile::prompt_profile(Some(&context)).unwrap();
        session.set_memory_context(context);
        seed(&session);
        let curate_inputs = session
            .db
            .as_ref()
            .unwrap()
            .with_connection(|conn| {
                crate::dreamer::tasks::curate::shown_memories(
                    conn,
                    "own",
                    Some("visibility-workspace"),
                    &carrier,
                    1_700_000_000_000,
                )
            })
            .unwrap();
        session.render_head(&settings);
        let m0 = session.next_baseline.take().unwrap().m0.clone();
        let search = session
            .tool(
                &client,
                &settings,
                "ctx_search",
                &json!({"query":"quokka","sources":["memory"]}),
            )
            .await
            .unwrap();
        let numeric = session
            .tool(
                &client,
                &settings,
                "ctx_search",
                &json!({"query":"201 202 203 204 205","sources":["memory"]}),
            )
            .await
            .unwrap();
        let tool = session
            .tool(
                &client,
                &settings,
                "ctx_memory",
                &json!({"action":"get","ids":[201,202,203,204,205,206,207]}),
            )
            .await
            .unwrap();
        for (id, level, _, _, _, text) in ROWS {
            let visible = allowed && id != 207;
            assert_eq!(m0.contains(text), visible, "head {id}: {m0}");
            let regular_read = visible && level != "global";
            assert_eq!(
                curate_inputs
                    .iter()
                    .any(|row| row.id == id && row.content == text),
                regular_read,
                "curate input {id}: {curate_inputs:?}"
            );
            assert_eq!(search.contains(text), regular_read, "search {id}: {search}");
            if id < 206 {
                assert_eq!(
                    numeric.contains(text),
                    regular_read,
                    "numeric {id}: {numeric}"
                );
            }
            assert_eq!(tool.contains(text), regular_read, "get {id}: {tool}");
            let keyword = text.split_whitespace().last().unwrap();
            let hint = session
                .pre_user(
                    &settings,
                    &format!("Where should I look for {keyword} details?"),
                    1,
                )
                .await
                .append
                .unwrap_or_default();
            assert_eq!(hint.contains(keyword), regular_read, "hint {id}: {hint}");
        }
    }
}

#[tokio::test]
async fn supplied_hidden_ids_answer_exactly_as_missing_ids() {
    declaring_context().await;
    let dir = tempfile::tempdir().unwrap();
    let (mut session, settings) = head(dir.path());
    session.set_memory_context(coding_context());
    seed(&session);
    let (_, client, _, _, _) = fixture();
    let cases: Vec<_> = [201, 202, 205, 206, 207]
        .into_iter()
        .flat_map(|id| {
            ["get", "update", "archive", "merge"].map(move |action| {
                let ids = if action == "merge" {
                    vec![1, id]
                } else {
                    vec![id]
                };
                json!({"action":action,"ids":ids,"content":"A different record"})
            })
        })
        .collect();
    let mut hidden = Vec::new();
    for input in &cases {
        hidden.push(session.tool(&client, &settings, "ctx_memory", input).await);
    }
    execute(
        &session,
        "DELETE FROM memories WHERE id BETWEEN 201 AND 207",
    );
    for (input, before) in cases.iter().zip(hidden) {
        assert_eq!(
            before,
            session.tool(&client, &settings, "ctx_memory", input).await,
            "{input}"
        );
    }
}

fn seed_collision(session: &Session) -> &'static str {
    let text = "Only keep this spelling in the private glossary.";
    session.db.as_ref().unwrap().with_connection(|conn| {
        for (id, sensitive, content) in [(301, true, text), (302, false, "A public glossary entry.")] {
            conn.execute(
                "INSERT INTO memories(id, level, owner_id, category, origin_category, content, sensitive,
                   normalized_hash, first_seen_at, created_at, updated_at, last_seen_at)
                 VALUES(?1, 'project', 'own', ?2, 'OPEN_FACTS', ?3, ?4, ?5, 1, 1, 1, 1)",
                params![id, OPEN, content, sensitive, crate::memory_writes::normalized_hash(content)],
            )?;
        }
        Ok::<_, rusqlite::Error>(())
    }).unwrap();
    text
}

#[tokio::test]
async fn hidden_same_category_collision_only_returns_plain_refusal() {
    declaring_context().await;
    let dir = tempfile::tempdir().unwrap();
    let (mut session, settings) = head(dir.path());
    let (_, client, _, _, _) = fixture();
    session.set_memory_context(coding_context());
    let text = seed_collision(&session);
    let db = session.db.as_ref().unwrap().clone();
    let stored = |id| {
        db.with_connection(|conn| crate::memory_writes::get_memory(conn, id))
            .unwrap()
            .unwrap()
    };
    let before = (stored(301), stored(302));
    let refusal = session
        .tool(
            &client,
            &settings,
            "ctx_memory",
            &json!({"action":"update","ids":[302],"content":text}),
        )
        .await
        .unwrap_err();
    assert_eq!(refusal, "not saved: this text is already stored");
    assert_eq!(before, (stored(301), stored(302)));
}

#[tokio::test]
async fn a_reused_merge_survivor_inherits_source_sensitivity() {
    let dir = tempfile::tempdir().unwrap();
    let (mut session, settings) = head(dir.path());
    let (_, client, _, _, _) = fixture();
    session.set_memory_context(declaring_context().await);
    seed_collision(&session);
    let reply = session
        .tool(
            &client,
            &settings,
            "ctx_memory",
            &json!({
                "action":"merge","ids":[301,302],"content":"A public glossary entry."
            }),
        )
        .await
        .unwrap();
    assert!(reply.contains("canonical memory [ID: 302]"), "{reply}");
    let sensitive = session
        .db
        .as_ref()
        .unwrap()
        .with_connection(|conn| {
            conn.query_row("SELECT sensitive FROM memories WHERE id=302", [], |row| {
                row.get::<_, bool>(0)
            })
        })
        .unwrap();
    assert!(sensitive);
    session.set_memory_context(coding_context());
    let reply = session
        .tool(
            &client,
            &settings,
            "ctx_memory",
            &json!({"action":"get","ids":[302]}),
        )
        .await
        .unwrap();
    assert!(!reply.contains("A public glossary entry."), "{reply}");
}

#[tokio::test]
async fn a_delta_cannot_name_a_hidden_baseline_row_or_successor() {
    declaring_context().await;
    let dir = tempfile::tempdir().unwrap();
    let (mut session, settings) = head(dir.path());
    session.set_memory_context(coding_context());
    seed(&session);
    session.render_head(&settings);
    session.baseline = session.next_baseline.take();
    execute(
        &session,
        &format!(
            "UPDATE memories SET status='archived', superseded_by_memory_id=205 WHERE id=1;
        UPDATE memories SET category='{PRIVATE}', content='Not safe to render' WHERE id=2;"
        ),
    );
    let delta = serde_json::to_string(&session.render_head(&settings)).unwrap();
    assert!(delta.contains("memory-updates"), "{delta}");
    assert!(!delta.contains("205"), "{delta}");
    assert!(
        !delta.contains("Not safe to render") && !delta.contains("id=\\\"2\\\""),
        "{delta}"
    );
}

#[tokio::test]
async fn the_mural_never_draws_private_rows_for_another_pack() {
    let declaring = declaring_context().await;
    for (context, allowed) in [(coding_context(), false), (declaring, true)] {
        let dir = tempfile::tempdir().unwrap();
        let (mut session, mut settings) = head(dir.path());
        session.set_memory_context(context);
        seed(&session);
        let db = session.db.as_ref().unwrap().clone();
        db.with_connection(|conn| {
            let public = [
                (1, "ordinary project cue one"),
                (2, "ordinary project cue two"),
                (3, "ordinary project cue three"),
            ];
            for (id, text) in ROWS
                .into_iter()
                .map(|(id, .., text)| (id, text))
                .chain(public)
            {
                let content = format!(
                    "{text}. {}",
                    "Long report for the quokka memory. ".repeat(150)
                );
                conn.execute(
                    "UPDATE memories SET content=?2, mural_cue=?3, mural_cue_hash=?4 WHERE id=?1",
                    params![id, content, text, crate::mural::content_hash(&content)],
                )?;
            }
            Ok::<_, rusqlite::Error>(())
        })
        .unwrap();
        settings.mural_enabled = true;
        settings.memory_budget_tokens = 400;
        settings.profile_budget_tokens = 400;
        session.conditions.accepts_images = Some(true);
        session.render_head(&settings);
        let ids = db
            .with_connection(|conn| {
                conn.query_row(
                    "SELECT memory_ids_json FROM mural_manifest WHERE project_path='own'",
                    [],
                    |row| row.get::<_, String>(0),
                )
                .optional()
            })
            .unwrap();
        let ids: Vec<i64> = ids
            .map(|s| serde_json::from_str(&s).unwrap())
            .unwrap_or_default();
        assert!(ids.contains(&1), "public cue missing: {ids:?}");
        assert_eq!(ids.contains(&205), allowed, "{ids:?}");
        assert_eq!(ids.contains(&206), allowed, "{ids:?}");
        assert!(
            [201, 202, 203, 204, 207]
                .into_iter()
                .all(|id| !ids.contains(&id)),
            "{ids:?}"
        );
    }
}

#[tokio::test]
async fn loading_an_open_category_changes_the_next_read_not_the_frozen_head() {
    let dir = tempfile::tempdir().unwrap();
    let (mut session, settings) = head(dir.path());
    let (_, client, _, _, _) = fixture();
    session.set_memory_context(coding_context());
    execute(
        &session,
        "INSERT INTO memories(id, level, owner_id, category, origin_category, content,
        normalized_hash, first_seen_at, created_at, updated_at, last_seen_at) VALUES
        (211, 'project', 'own', 'acme.read-visibility-head-late:open-facts', 'OPEN_FACTS',
         'Late pelican memory.', 'late-open', 1, 1, 1, 1)",
    );
    const TIME: i64 = 1_700_000_000_000;
    let (view, _) = Session::at_fold_time(TIME, || session.build(&settings, None, false, None));
    let first = view.unwrap();
    session.accept(first.clone());
    session.settle_unconfirmed(Some(&AppliedView::new(first.version, first.checksum)), &[]);
    let shown = session.baseline.as_ref().unwrap().m0.clone();
    assert!(!shown.contains("Late pelican memory"));

    check_late_pack().await;
    let (view, _) = Session::at_fold_time(TIME, || session.build(&settings, None, false, None));
    assert!(view.is_none(), "a catalog read must not publish a view");
    assert_eq!(session.baseline.as_ref().unwrap().m0, shown);
    let search = session
        .tool(
            &client,
            &settings,
            "ctx_search",
            &json!({"query":"pelican","sources":["memory"]}),
        )
        .await
        .unwrap();
    assert!(search.contains("Late pelican memory"), "{search}");

    session.fold_due = true;
    session.render_head(&settings);
    assert!(session
        .next_baseline
        .take()
        .unwrap()
        .m0
        .contains("Late pelican memory"));
}
