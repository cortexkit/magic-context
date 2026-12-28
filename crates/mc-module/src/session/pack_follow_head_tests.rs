//! Independent probe: a live pack change must not change any byte of the
//! views a head serves until a fold. Two identical heads run the same steps;
//! only one of them takes another pack's outcome between the first view and
//! the next ones.

use super::*;
use crate::memory_context::ContextAnswer;
use cortexkit_role_compaction::view::View;

const FOLD_CLOCK: i64 = 1_700_000_000_000;

pub(super) fn coding_context() -> crate::memory_profile::MemoryContext {
    let mut answer = crate::memory_profile::desk_tests::project_reply("@cortexkit/domain-software");
    crate::memory_profile::resolve(
        &ContextAnswer::Answer(serde_json::from_value(answer["result"].take()).unwrap()),
        &ContextAnswer::NotAnswering,
        &[],
    )
}

fn step(session: &mut Session, settings: &Settings) -> Option<String> {
    let (view, _) =
        Session::at_fold_time(FOLD_CLOCK, || session.build(settings, None, false, None));
    if let Some(view) = &view {
        session.accept(view.clone());
        session.settle_unconfirmed(
            Some(&AppliedView::new(view.version, view.checksum.clone())),
            &[],
        );
    }
    view.map(|view: View| serde_json::to_string(&view).unwrap())
}

fn insert(session: &Session, id: i64, category: &str, tag: &str, text: &str) {
    super::head_bytes_tests::execute(
        session,
        &format!(
            "INSERT INTO memories(id,level,owner_id,category,origin_category,content,normalized_hash,importance,first_seen_at,created_at,updated_at,last_seen_at) VALUES ({id},'project','own','{category}','{tag}','{text}','hp{id}',75,2,2,2,2);"
        ),
    );
}

#[test]
fn workspace_head_prompt_orders_visible_owners_without_touching_other_prompts() {
    let dir = tempfile::tempdir().unwrap();
    let (mut project, settings) = super::head_bytes_tests::head(dir.path());
    let mut plain = project.clone();
    plain.project = None;
    let project_before = step(&mut project.clone(), &settings).unwrap();
    let plain_before = step(&mut plain.clone(), &settings).unwrap();
    let mut workspace = plain.clone();
    workspace.agent_id = Some("agent_0000000000000002".into());
    let mut context = coding_context();
    context.project_id = None;
    context.workspace_id = None;
    context.workspace_head = Some(crate::memory_context::WorkspaceHead {
        agent: "agent_0000000000000002".into(),
        workspace: "wk-test".into(),
    });
    workspace.set_memory_context(context);
    super::head_bytes_tests::execute(&project, "INSERT INTO memories(id,level,owner_id,category,origin_category,content,normalized_hash,importance,first_seen_at,created_at,updated_at,last_seen_at) VALUES
        (201,'workspace','wk-test','swe:constraints','CONSTRAINTS','Retain two builds.','h201',75,1,1,1,1),
        (202,'agent','agent_0000000000000002','swe:architecture','ARCHITECTURE','Check the cross-project timetable.','h202',75,1,1,1,1),
        (203,'agent','agent_0000000000000003','swe:architecture','ARCHITECTURE','Another agent timetable.','h203',75,1,1,1,1),
        (204,'agent','agent_0000000000000002','not-installed:private','PEOPLE','Hide the private timetable.','h204',75,1,1,1,1);
        UPDATE memories SET sensitive=1 WHERE id=204;");
    assert_eq!(step(&mut project, &settings).unwrap(), project_before);
    assert_eq!(step(&mut plain, &settings).unwrap(), plain_before);

    let rendered = step(&mut workspace, &settings).unwrap();
    let position = |text| {
        rendered
            .find(text)
            .unwrap_or_else(|| panic!("missing {text}: {rendered}"))
    };
    assert!(position("Prefers short answers") < position("Retain two builds"));
    assert!(position("Retain two builds") < position("Check the cross-project timetable"));
    assert!(rendered.contains("<agent-memory>"));
    for excluded in [
        "Another agent timetable",
        "Hide the private timetable",
        "<project-docs>",
        "<project-memory>",
    ] {
        assert!(!rendered.contains(excluded), "{excluded}: {rendered}");
    }
}

#[test]
fn workspace_head_restore_replays_only_for_the_same_verified_owner() {
    let dir = tempfile::tempdir().unwrap();
    let (mut original, settings) = super::head_bytes_tests::head(dir.path());
    original.project = None;
    let first = "agent_0000000000000002";
    let second = "agent_0000000000000003";
    super::head_bytes_tests::execute(&original, &format!("INSERT INTO memories(id,level,owner_id,category,origin_category,content,normalized_hash,importance,first_seen_at,created_at,updated_at,last_seen_at) VALUES
        (201,'agent','{first}','swe:architecture','ARCHITECTURE','First owner private memory.','h201',80,1,1,1,1),
        (202,'agent','{second}','swe:architecture','ARCHITECTURE','Second owner private memory.','h202',80,1,1,1,1);"));
    let placed = |agent: &str| {
        let mut context = coding_context();
        context.project_id = None;
        context.workspace_id = None;
        context.workspace_head = Some(crate::memory_context::WorkspaceHead {
            agent: agent.into(),
            workspace: "wk-test".into(),
        });
        context
    };
    original.agent_id = Some(first.into());
    original.set_memory_context(placed(first));
    let saved = step(&mut original, &settings).unwrap();
    assert!(saved.contains("First owner private memory"));
    let durable = original.durable();
    let restored = |agent: Option<&str>| {
        let (mut session, _, _, _, _) = super::fixture();
        session.project = None;
        session.db = original.db.clone();
        session.load_summaries();
        session.restore(durable.clone());
        session.agent_id = agent.map(str::to_owned);
        if let Some(agent) = agent {
            session.set_memory_context(placed(agent));
        }
        // The runner reports the same previously applied view at Setup.
        session.latest = original.latest.clone();
        session.latest_unknown = false;
        session.index = original.index.clone();
        session.index_ready = true;
        session
    };
    let mut same = restored(Some(first));
    assert!(!same.head_shape_changed(&settings));
    assert!(step(&mut same, &settings).is_none());
    assert_eq!(
        serde_json::to_string(same.latest.as_ref().unwrap()).unwrap(),
        saved
    );
    for next in [None, Some(second)] {
        let mut session = restored(next);
        assert!(session.head_shape_changed(&settings));
        let head = Session::at_fold_time(FOLD_CLOCK, || session.render_head(&settings));
        let wire = serde_json::to_string(&head).unwrap();
        assert!(!wire.contains("First owner private memory"), "{wire}");
        assert!(wire.contains("Prefers short answers"));
        assert_eq!(wire.contains("Second owner private memory"), next.is_some());
    }
}

fn workspace_head_with_memory(dir: &std::path::Path) -> (Session, Settings) {
    let (mut session, settings) = super::head_bytes_tests::head(dir);
    let agent = "workspace-head";
    session.project = None;
    session.agent_id = Some(agent.into());
    let mut context = coding_context();
    context.project_id = None;
    context.workspace_id = None;
    context.workspace_head = Some(crate::memory_context::WorkspaceHead {
        agent: agent.into(),
        workspace: "wk-test".into(),
    });
    session.set_memory_context(context);
    super::head_bytes_tests::execute(&session, "INSERT INTO memories(id,level,owner_id,category,origin_category,content,normalized_hash,importance,first_seen_at,created_at,updated_at,last_seen_at) VALUES
        (201,'agent','workspace-head','swe:architecture','ARCHITECTURE','Private workspace head memory.','h201',80,1,1,1,1)");
    (session, settings)
}

#[tokio::test]
async fn workspace_head_unconfirmed_view_is_not_reoffered_after_a_placement_change() {
    let dir = tempfile::tempdir().unwrap();
    let (mut session, settings) = workspace_head_with_memory(dir.path());
    let (_, client, ..) = super::fixture();
    let (view, _) = session.build(&settings, None, false, None);
    let view = view.unwrap();
    assert!(serde_json::to_string(&view)
        .unwrap()
        .contains("Private workspace head memory"));
    *client.lose_apply_answers.lock().unwrap() = 1;
    assert!(session.publish(&client, view.clone()).await);
    assert_eq!(session.unconfirmed.len(), 1);
    assert_eq!(client.offered.lock().unwrap().len(), 1);
    session.set_memory_context(coding_context());
    session
        .offer_unconfirmed_again(&client, StatedView::Now(None))
        .await;
    assert_eq!(
        client.offered.lock().unwrap().len(),
        1,
        "old view was sent again"
    );
    assert!(session.unconfirmed.is_empty());
    assert!(session.head_stale && session.fold_due);
}

#[test]
fn workspace_head_memory_read_failure_cannot_replay_an_old_owners_head() {
    let dir = tempfile::tempdir().unwrap();
    let (mut session, settings) = workspace_head_with_memory(dir.path());
    assert!(step(&mut session, &settings)
        .unwrap()
        .contains("Private workspace head memory"));
    super::head_bytes_tests::execute(
        &session,
        "ALTER TABLE memories RENAME TO inaccessible_memories;",
    );
    let unchanged = Session::at_fold_time(FOLD_CLOCK, || session.render_head(&settings));
    assert!(serde_json::to_string(&unchanged)
        .unwrap()
        .contains("Private workspace head memory"));
    session.set_memory_context(coding_context());
    let changed = Session::at_fold_time(FOLD_CLOCK, || session.render_head(&settings));
    assert!(
        changed.is_empty(),
        "read failure replayed the previous owner's head: {changed:?}"
    );
}

#[test]
fn workspace_head_placement_change_admits_rebuild_under_signed_thinking_hold() {
    use cortexkit_role_compaction::{part::Seal, read::StepUsage};

    let dir = tempfile::tempdir().unwrap();
    let (mut session, settings) = workspace_head_with_memory(dir.path());
    assert!(step(&mut session, &settings).is_some());
    let last = session.index.entries().last().unwrap().ordinal;
    let mut thinking = Entry::new(
        last + 2,
        "think",
        Role::Assistant,
        0,
        vec![Part::new(
            "r",
            PartBody::Reasoning {
                text: None,
                text_bytes: Some(12_000),
            },
        )
        .with_seal(Seal::Signed)],
    );
    let mut usage = StepUsage::new();
    usage.reasoning_tokens = Some(3_000);
    thinking.usage = Some(usage);
    session
        .index
        .extend([super::text(last + 1, "new task"), thinking]);
    session.conditions.rules.signed_parts = SignedParts::Bound;
    session.reading_stale = true;
    assert!(pass::heavy_signed_turn(
        session.index.entries(),
        &session.conditions,
        session.signed_floor()
    ));
    assert!(
        !session.rebuild_permitted(&settings),
        "unchanged owner must respect the hold"
    );
    session.set_memory_context(coding_context());
    assert!(
        session.rebuild_permitted(&settings),
        "an unauthorized head cannot wait for the hold"
    );
    assert!(session.fold_due);
}

#[test]
fn workspace_head_requires_a_summarizing_session_even_with_workspace_context() {
    let dir = tempfile::tempdir().unwrap();
    let (mut session, _) = workspace_head_with_memory(dir.path());
    assert!(session.workspace_head().is_some());
    for preset in ["worker", "reader"] {
        session.features = crate::preset::features(preset).unwrap();
        assert!(
            session.workspace_head().is_none(),
            "{preset} must not inherit workspace head authority"
        );
    }
}

#[test]
fn probe_pack_change_serves_identical_view_bytes_until_a_fold() {
    let control_dir = tempfile::tempdir().unwrap();
    let changed_dir = tempfile::tempdir().unwrap();
    let (mut control, settings) = super::head_bytes_tests::head(control_dir.path());
    let (mut changed, _) = super::head_bytes_tests::head(changed_dir.path());
    let coding = coding_context();
    control.set_memory_context(coding.clone());
    changed.set_memory_context(coding.clone());
    let first = (step(&mut control, &settings), step(&mut changed, &settings));
    assert!(first.0.is_some());
    // Paths differ between the two temp dirs; compare with the folder masked.
    let mask = |text: Option<String>, dir: &std::path::Path| {
        text.map(|text| text.replace(&*dir.to_string_lossy(), "<dir>"))
    };
    assert_eq!(
        mask(first.0, control_dir.path()),
        mask(first.1, changed_dir.path())
    );

    let mut desk = crate::memory_profile::desk_tests::context();
    desk.project_id = coding.project_id.clone();
    desk.workspace_id = coding.workspace_id.clone();
    assert_ne!(desk.profile.name, coding.profile.name);
    assert!(
        changed.apply_project_context(1, desk, None),
        "the pack change is taken"
    );

    let mut steps = Vec::new();
    steps.push((
        "nothing new",
        step(&mut control, &settings),
        step(&mut changed, &settings),
    ));
    insert(
        &control,
        4,
        "swe:project-rules",
        "PROJECT_RULES",
        "Ship small commits.",
    );
    insert(
        &changed,
        4,
        "swe:project-rules",
        "PROJECT_RULES",
        "Ship small commits.",
    );
    steps.push((
        "memory added",
        step(&mut control, &settings),
        step(&mut changed, &settings),
    ));
    super::head_bytes_tests::add_summary(&control, 4, "Later work on the parser.");
    super::head_bytes_tests::add_summary(&changed, 4, "Later work on the parser.");
    for session in [&mut control, &mut changed] {
        session.load_summaries();
        session.summary_unshown = true;
    }
    steps.push((
        "newer summary",
        step(&mut control, &settings),
        step(&mut changed, &settings),
    ));
    control.head_stale = true;
    changed.head_stale = true;
    steps.push((
        "head rebuilt",
        step(&mut control, &settings),
        step(&mut changed, &settings),
    ));
    // Where `m[1]` was written again anyway, it names the new pack's
    // categories, and nothing else differs.
    let named = in_json(&(names(&changed) + "\n"));
    let edits =
        |view: &str| serde_json::from_str::<serde_json::Value>(view).unwrap()["edits"].take();
    let mut named_in = Vec::new();
    for (name, a, b) in &steps {
        println!(
            "probe step {name}: control view {} bytes, changed view {} bytes",
            a.as_ref().map_or(0, String::len),
            b.as_ref().map_or(0, String::len)
        );
        let a = mask(a.clone(), control_dir.path());
        let b = mask(b.clone(), changed_dir.path());
        if let Some(b) = b.as_ref().filter(|b| b.contains(&named)) {
            named_in.push(*name);
            assert_eq!(edits(&a.unwrap()), edits(&b.replace(&named, "")), "{name}");
        } else {
            assert_eq!(
                a, b,
                "{name}: a pack change altered the served view before a fold"
            );
        }
    }
    assert!(!named_in.is_empty() && !named_in.contains(&"nothing new"));
    assert!(
        steps.iter().any(|(_, a, _)| a.is_some()),
        "at least one step served a view"
    );
    // Sanity: the categories do reach the head at a fold, so the comparison
    // above could have failed.
    control.fold_due = true;
    changed.fold_due = true;
    let fold = (step(&mut control, &settings), step(&mut changed, &settings));
    println!(
        "probe fold: control {} bytes, changed {} bytes",
        fold.0.as_ref().map_or(0, String::len),
        fold.1.as_ref().map_or(0, String::len)
    );
    assert_ne!(
        mask(fold.0, control_dir.path()),
        mask(fold.1, changed_dir.path()),
        "a fold renders the new pack's groups"
    );
}

/// The line that names the categories of `session`'s memory profile.
fn names(session: &Session) -> String {
    session.memory_categories().guide().unwrap()
}

fn in_json(text: &str) -> String {
    let text = serde_json::to_string(text).unwrap();
    text[1..text.len() - 1].to_owned()
}

/// The text of `m[0]` and of `m[1]` in a served view.
fn head_texts(view: &str) -> [String; 2] {
    let view: serde_json::Value = serde_json::from_str(view).unwrap();
    [head::M0_ID, head::M1_ID].map(|id| {
        view["edits"]
            .as_array()
            .unwrap()
            .iter()
            .find(|edit| edit["message"]["id"] == id)
            .and_then(|edit| edit["message"]["texts"][0].as_str())
            .unwrap()
            .to_owned()
    })
}

/// The categories come from the chat's own memory profile. A write under any
/// other name is refused, so the head names them, also when the project has
/// no memory yet that would show one.
#[test]
fn the_head_names_the_categories_of_the_chats_own_profile() {
    let desk = crate::memory_profile::desk_tests::context();
    for (context, own, foreign) in [
        (
            coding_context(),
            "PROJECT_RULES (a project rule), ",
            "PEOPLE",
        ),
        (desk, "PEOPLE", "PROJECT_RULES"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let (mut session, settings) = super::head_bytes_tests::head(dir.path());
        super::head_bytes_tests::execute(&session, "DELETE FROM memories;");
        session.set_memory_context(context);
        let [m0, m1] = head_texts(&step(&mut session, &settings).unwrap());
        let block = format!("<project-memory>\n{}\n</project-memory>", names(&session));
        assert!(m0.contains(&block), "{m0}");
        assert!(block.contains(own) && !block.contains(foreign), "{block}");
        assert!(!m1.contains("ctx_memory"), "{m1}");
    }
}

#[test]
fn a_head_names_a_changed_profiles_categories_once_and_moves_them_at_the_fold() {
    let dir = tempfile::tempdir().unwrap();
    let (mut session, settings) = super::head_bytes_tests::head(dir.path());
    session.set_memory_context(coding_context());
    let old = names(&session);
    let [first, _] = head_texts(&step(&mut session, &settings).unwrap());
    assert!(first.contains(&old), "{first}");

    session.set_memory_context(crate::memory_profile::desk_tests::context());
    let new = names(&session);
    assert_ne!(old, new);
    session.head_stale = true;
    let [m0, m1] = head_texts(&step(&mut session, &settings).unwrap());
    assert_eq!(m0, first);
    assert!(m1.contains(&format!("<memory-updates>\n{new}\n")), "{m1}");

    // Later changes leave its bytes where they are.
    insert(
        &session,
        4,
        "test.desk:people",
        "PEOPLE",
        "Mara runs the shop.",
    );
    session.head_stale = true;
    let [_, later] = head_texts(&step(&mut session, &settings).unwrap());
    assert!(
        later.contains(&format!("<memory-updates>\n{new}\n")),
        "{later}"
    );
    assert_eq!(later.matches(&new).count(), 1, "{later}");
    assert!(later.contains("Mara runs the shop."), "{later}");

    session.fold_due = true;
    let [m0, m1] = head_texts(&step(&mut session, &settings).unwrap());
    assert!(m0.contains(&new) && !m0.contains(&old), "{m0}");
    assert!(!m1.contains(&new), "{m1}");
}

/// A head from before it named the categories says them in `m[1]`, so a long
/// chat doesn't have to wait for its next fold.
#[test]
fn an_older_head_names_the_categories_in_its_next_update() {
    let dir = tempfile::tempdir().unwrap();
    let (mut session, settings) = super::head_bytes_tests::head(dir.path());
    let [first, _] = head_texts(&step(&mut session, &settings).unwrap());
    assert!(!first.contains("Categories for"), "{first}");
    session.set_memory_context(coding_context());
    session.head_stale = true;
    let [m0, m1] = head_texts(&step(&mut session, &settings).unwrap());
    assert_eq!(m0, first);
    assert!(m1.contains(&names(&session)), "{m1}");
}

#[test]
fn a_chat_that_may_not_write_memories_is_told_no_categories() {
    let dir = tempfile::tempdir().unwrap();
    let (mut session, settings) = super::head_bytes_tests::head(dir.path());
    let mut context = coding_context();
    context.profile.state = "blocked".into();
    session.set_memory_context(context);
    let view = step(&mut session, &settings).unwrap();
    assert!(!view.contains("Categories for"), "{view}");

    // A worker has no `ctx_memory`.
    session.set_memory_context(coding_context());
    assert!(session.guide_at(&settings).is_some());
    session.features = crate::preset::features("worker").unwrap();
    assert!(session.guide_at(&settings).is_none());
}

/// Two chats of one project follow the same pack change. A pack-notice round
/// takes read 2 and queues its answer for both chats; chat B's own Setup then
/// takes read 3 and is applied first. Chat A has seen only read 1, and the
/// queued answer carries the same new pack, so chat A must still take it.
/// Otherwise chat A keeps its old pack until its next Setup or notice.
#[test]
fn a_queued_pack_answer_still_reaches_a_chat_after_another_chat_read_later() {
    let dir = tempfile::tempdir().unwrap();
    let (mut a, _) = super::head_bytes_tests::head(dir.path());
    let mut b = a.clone();
    assert!(Arc::ptr_eq(a.db.as_ref().unwrap(), b.db.as_ref().unwrap()));
    let mut old = coding_context();
    old.project_id = a.config_project_id().map(str::to_owned);
    let stamped = old.project_id.as_deref();
    assert!(a.apply_project_context(1, old.clone(), stamped));
    assert!(b.apply_project_context(1, old.clone(), stamped));

    let mut new = crate::memory_profile::desk_tests::context();
    new.project_id = old.project_id.clone();
    new.workspace_id = old.workspace_id.clone();
    assert_ne!(new.profile.digest, old.profile.digest);
    assert!(
        b.apply_project_context(3, new.clone(), stamped),
        "chat B's Setup takes the new pack"
    );
    assert!(
        a.follow_project_pack(2, &new),
        "chat A's queued answer is newer than anything chat A has seen"
    );
    assert_eq!(
        a.current_memory_context().unwrap().profile.digest,
        new.profile.digest
    );
}

fn hold_stale_stage(session: &Session) {
    let project = session.config_project_id().unwrap();
    let db = session.db.as_ref().unwrap();
    db.with_connection(|conn| {
        let request = serde_json::json!({
            "memoryPackDigest": "obsolete-pack",
            "visibilityProcess": crate::memory_profile::visibility::process_token(),
        });
        conn.execute(
            "INSERT INTO memory_publications(publication_id, project_path, source_session_id)
             VALUES ('held', ?1, 'quiet')",
            [project],
        )?;
        conn.execute(
            "INSERT INTO memory_stage_attempts(stage_key, project_path, publication_id, run_attempt,
                 stage, session_id, harness, carrier, state, request_json, started_at)
             VALUES ('held', ?1, 'held', 1, 'turn_two', 'quiet', 'mock', 'ck-mc:runner', 'sending', ?2, 1)",
            rusqlite::params![project, request.to_string()],
        )?;
        conn.execute(
            "INSERT INTO memory_pending_facts(project_path, publication_id, fact_index, category, content, state, reserved_stage_key)
             VALUES (?1, 'held', 0, 'CONSTRAINTS', 'A held fact.', 'in_flight', 'held')",
            [project],
        )?;
        Ok::<_, rusqlite::Error>(())
    })
    .unwrap();
}

fn held_stage(session: &Session) -> (String, String, i64, Option<String>) {
    session
        .db
        .as_ref()
        .unwrap()
        .with_connection(|conn| {
            conn.query_row(
                "SELECT s.state, f.state, f.fact_attempts, f.reserved_stage_key
             FROM memory_stage_attempts s JOIN memory_pending_facts f USING (publication_id)
             WHERE s.stage_key = 'held'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
        })
        .unwrap()
}

#[test]
fn an_unstamped_setup_does_not_use_the_chats_previous_project_stamp() {
    let dir = tempfile::tempdir().unwrap();
    let (mut chat, _) = super::head_bytes_tests::head(dir.path());
    let stamp = chat.config_project_id().unwrap().to_owned();
    let mut answer = coding_context();
    answer.project_id = Some(stamp.clone());
    hold_stale_stage(&chat);
    let held = held_stage(&chat);

    // Setup can read the incoming route before replacing the worker's old route.
    assert!(chat.apply_project_context(1, answer.clone(), None));
    assert_eq!(held_stage(&chat), held);
    chat.apply_project_context(2, answer, Some(&stamp));
    assert_eq!(
        held_stage(&chat),
        (
            "released_on_pack_change".into(),
            "retryable".into(),
            1,
            None
        )
    );
}

#[test]
fn an_older_project_answer_skips_release_but_the_chat_adopts_it() {
    let dir = tempfile::tempdir().unwrap();
    let (mut a, _) = super::head_bytes_tests::head(dir.path());
    let mut b = a.clone();
    let stamp = a.config_project_id().unwrap().to_owned();
    let mut old = coding_context();
    old.project_id = Some(stamp.clone());
    let mut new = crate::memory_profile::desk_tests::context();
    new.project_id = Some(stamp.clone());
    assert_ne!(old.profile.digest, new.profile.digest);
    assert!(a.apply_project_context(1, new.clone(), Some(&stamp)));
    b.apply_project_context(3, new, Some(&stamp));
    hold_stale_stage(&a);
    let held = held_stage(&a);

    assert!(
        a.follow_project_pack(2, &old),
        "chat A must adopt its new answer"
    );
    assert_eq!(
        a.current_memory_context().unwrap().profile.digest,
        old.profile.digest
    );
    assert_eq!(held_stage(&a), held, "read 2 is too old to release stages");
}

#[test]
fn a_busy_project_release_still_lets_the_chat_adopt_its_answer() {
    let dir = tempfile::tempdir().unwrap();
    let (mut a, _) = super::head_bytes_tests::head(dir.path());
    let mut b = a.clone();
    let stamp = a.config_project_id().unwrap().to_owned();
    let mut new = crate::memory_profile::desk_tests::context();
    new.project_id = Some(stamp.clone());
    let mut old = coding_context();
    old.project_id = Some(stamp.clone());
    hold_stale_stage(&a);
    let held = held_stage(&a);
    let db = a.db.as_ref().unwrap().clone();
    db.with_connection(|conn| conn.busy_timeout(std::time::Duration::ZERO))
        .unwrap();
    let writer = rusqlite::Connection::open(&db.path).unwrap();
    writer.execute_batch("BEGIN IMMEDIATE").unwrap();
    let log = crate::test_log::capture();

    assert!(a.apply_project_context(3, new.clone(), Some(&stamp)));
    assert_eq!(
        a.current_memory_context().unwrap().profile.digest,
        new.profile.digest
    );
    let logs = log.text();
    assert!(
        logs.lines().any(|line| line.contains("WARN")
            && line.contains("could not release held stages for a project pack update")
            && line.contains("database is locked")),
        "{logs}"
    );
    writer.execute_batch("ROLLBACK").unwrap();
    assert_eq!(held_stage(&a), held);

    // Releasing the lock must not let an older answer speak for the project.
    assert!(b.apply_project_context(2, old, Some(&stamp)));
    assert_eq!(held_stage(&b), held);
}
