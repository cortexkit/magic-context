//! A restore that puts files from different moments of one chat together:
//! `mc.db` (the summaries), `sessions.db` (the chat's saved view and cut) and
//! the runner's own copy of the chat are each backed up on their own, minutes
//! apart. Whatever the three moments are, the first Setup after the restore
//! must leave a chat whose every message is summarized or sent, and which
//! costs nothing more once it has settled.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use cortexkit_compaction_view::render::Source;
use cortexkit_role_compaction::read::Entry;
use cortexkit_role_compaction::view::{EditOp, View};
use cortexkit_role_compaction::SealedThrough;
use rusqlite::Connection;

use super::*;

/// The chat and both stores as they were at one moment.
struct Moment {
    dir: PathBuf,
    entries: Vec<Entry>,
    view: Option<View>,
    now: u64,
    model: ModelRef,
}

/// A summary row: its range, and the ids of the messages it starts and ends
/// on.
#[derive(Debug, Clone)]
struct Row {
    start: u64,
    end: u64,
    end_id: String,
}

fn rows(dir: &Path) -> Vec<Row> {
    Connection::open(dir.join(CONTEXT_DB))
        .unwrap()
        .prepare("SELECT start_message, end_message, end_message_id FROM compartments WHERE session_id = 's1' ORDER BY sequence")
        .unwrap()
        .query_map([], |row| {
            Ok(Row {
                start: row.get::<_, i64>(0)? as u64,
                end: row.get::<_, i64>(1)? as u64,
                end_id: row.get(2)?,
            })
        })
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

fn saved(dir: &Path) -> Value {
    let state: String = Connection::open(dir.join("sessions.db"))
        .unwrap()
        .query_row(
            "SELECT state FROM sessions WHERE session = 's1'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    serde_json::from_str(&state).unwrap()
}

/// Copy both stores and the runner's chat, which runs on `model`, as they
/// are now.
fn moment(runner: &Runner<InProcess>, model: &str, name: &str) -> Moment {
    let stores = runner.provider().stores.clone().unwrap();
    let dir = scratch(name);
    for file in [CONTEXT_DB, "sessions.db"] {
        Connection::open(stores.join(file))
            .unwrap()
            .execute("VACUUM INTO ?1", [dir.join(file).to_string_lossy()])
            .unwrap();
    }
    Moment {
        dir,
        entries: runner.host().entries(),
        view: runner.host().applied_view().view,
        now: runner.report.requests.last().map_or(1_000_000, |r| r.now),
        model: ModelRef::new("test", model),
    }
}

/// Start ck-mc and the runner on `mc.db` from `knowledge`, `sessions.db`
/// from `state` and the runner's chat from `chat`.
async fn restore(
    name: &str,
    knowledge: &Moment,
    state: &Moment,
    chat: &Moment,
) -> Runner<InProcess> {
    let dir = scratch(name);
    std::fs::copy(knowledge.dir.join(CONTEXT_DB), dir.join(CONTEXT_DB)).unwrap();
    std::fs::copy(state.dir.join("sessions.db"), dir.join("sessions.db")).unwrap();
    let mut entries = chat.entries.clone();
    // Message ids are never used twice by a real host. The mock counts on
    // from the highest id it is given, so a high one on the first message
    // (which no check here looks at) keeps the ids after the restore apart
    // from those of the messages the restore lost.
    entries[0].mid = "msg50000".into();
    let mut config = config("head", Kind::OpenAi, free());
    config.model = chat.model.clone();
    config.start_ms = chat.now + 600_000;
    config.tag_checkpoint = highest_tag(&entries);
    let client = HostClient::default();
    let provider = InProcess {
        route: Route {
            session: config.session.clone(),
            project: None,
            workdir: None,
            paying_agent: None,
            chat_scope: None,
            agent_id: None,
        },
        module: Mutex::new(InProcess::new_module(
            client.clone(),
            Settings::default(),
            Some(&dir),
        )),
        client,
        settings: Settings::default(),
        stores: Some(dir),
        pre_user: false,
        restart_after_keep: Mutex::new(false),
        reader_exits: Mutex::new(None),
    };
    let runner = Runner::start_with_history(
        config,
        entries,
        SealedThrough::new(0, "", 0),
        chat.view.clone().expect("the runner applies a view"),
        provider,
    )
    .await
    .unwrap();
    *runner.provider().client.host.lock().unwrap() = Some(runner.host().clone());
    runner
        .provider()
        .module()
        .idle(&runner.host().session())
        .await
        .unwrap();
    runner
}

fn head_of(view: &View) -> String {
    view.edits
        .iter()
        .filter_map(|edit| match &edit.op {
            EditOp::Insert { message, .. } => Some(message.texts.join("\n")),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// The ranges the headings of a history head name.
fn head_ranges(head: &str) -> Vec<(u64, u64)> {
    head.lines()
        .filter_map(|line| {
            let (start, rest) = line.strip_prefix("## ")?.split_once('-')?;
            let end: String = rest.chars().take_while(char::is_ascii_digit).collect();
            Some((start.parse().ok()?, end.parse().ok()?))
        })
        .collect()
}

/// What is wrong with what the model gets now: messages that are neither
/// sent, nor in a summary the head shows, nor removed by an edit that names
/// them, and summaries of messages this chat does not hold.
fn gaps(runner: &Runner<InProcess>) -> Vec<String> {
    let host = runner.host();
    let entries = host.entries();
    let view = host.applied_view().view;
    let sent: BTreeSet<u64> = host
        .rendered()
        .iter()
        .filter_map(|message| match &message.source {
            Source::Entry { ordinal, .. } => Some(*ordinal),
            _ => None,
        })
        .collect();
    let edits = view.iter().flat_map(|view| &view.edits);
    let dropped: BTreeSet<&str> = edits
        .filter_map(|edit| match &edit.op {
            EditOp::Drop { mid, .. } => Some(mid.as_str()),
            _ => None,
        })
        .collect();
    let ranges = head_ranges(&view.as_ref().map(head_of).unwrap_or_default());
    let mut wrong: Vec<String> = entries
        .iter()
        .filter(|entry| {
            !sent.contains(&entry.ordinal)
                && !dropped.contains(entry.mid.as_str())
                && !ranges
                    .iter()
                    .any(|(start, end)| (*start..=*end).contains(&entry.ordinal))
        })
        .map(|entry| format!("message {} is missing", entry.ordinal))
        .collect();
    let dir = runner.provider().stores.as_ref().unwrap();
    for row in rows(dir) {
        let end = entries.get(row.end as usize - 1);
        if row.end > 1 && end.is_none_or(|entry| entry.mid != row.end_id) {
            wrong.push(format!(
                "summary {}-{} ends on a message the chat lacks",
                row.start, row.end
            ));
        }
    }
    wrong
}

/// The first messages each summarizer run since the restore was asked for.
fn asked(runner: &Runner<InProcess>) -> Vec<(u64, u64)> {
    runner
        .host()
        .child_runs()
        .iter()
        .filter_map(|run| {
            let body = run.prompt.split_once("<new_messages>")?.1;
            let line = body.lines().find_map(|l| l.strip_prefix("Messages "))?;
            let (start, rest) = line.split_once('-')?;
            let end: String = rest.chars().take_while(char::is_ascii_digit).collect();
            Some((start.parse().ok()?, end.parse().ok()?))
        })
        .collect()
}

fn small(prompt: &str) -> Vec<Step> {
    vec![user(prompt), answer()]
}

/// The moments the tests put together, in order. Every summary covers one
/// message.
struct Moments {
    /// One turn, nothing summarized yet.
    start: Moment,
    /// Messages 1 to 16 summarized and cut.
    summarized: Moment,
    /// The same summaries, folded into `m[0]` by a model switch.
    folded: Moment,
    /// More messages summarized. The view that cuts them was handed over,
    /// and the runner still applies the one before it. That view also carried
    /// out drops the model had asked for, by cutting past them.
    handed_over: Moment,
    /// The same, with that view applied.
    applied: Moment,
}

/// Play one chat through and copy it at each moment.
async fn moments(name: &str) -> Moments {
    let dir = scratch(name);
    let mut runner = start_full(
        config("head", Kind::OpenAi, free()),
        Settings::default(),
        Some(dir),
    )
    .await;
    let copy = |runner: &Runner<InProcess>, model: &str, at: &str| {
        moment(runner, model, &format!("{name}-{at}"))
    };
    runner.play(&turn("Look at a.rs.")).await;
    let start = copy(&runner, "test-model", "start");
    for prompt in [
        "Look at b.rs.",
        "Look at c.rs.",
        "Look at d.rs.",
        "Look at e.rs.",
    ] {
        runner.play(&turn(prompt)).await;
    }
    runner.play(&[answer()]).await;
    let summarized = copy(&runner, "test-model", "summarized");
    runner
        .play(&[switch_model("head"), user("Go on."), answer(), answer()])
        .await;
    let folded = copy(&runner, "other-model", "folded");
    // On until the next summary's view waits for the runner's next step. In
    // every turn the model drops its first read, so drops are queued when
    // that view is built.
    let mut handed_over = None;
    for file in ["f", "g", "h", "i", "j"] {
        runner
            .play(&[user(&format!("Look at {file}.rs.")), large_read()])
            .await;
        let dropped = highest_tag(&runner.host().entries());
        runner
            .play(&[reduce(&dropped.to_string()), large_read(), answer()])
            .await;
        let at = copy(&runner, "other-model", "handed-over");
        if saved(&at.dir)["unconfirmed"] != json!([]) {
            handed_over = Some(at);
            break;
        }
    }
    let handed_over = handed_over.expect("a view with newer summaries");
    runner.play(&[answer()]).await;
    let applied = copy(&runner, "other-model", "applied");
    assert_clean(&runner);

    let last = |moment: &Moment| rows(&moment.dir).last().map(|row| row.end);
    let (early, late) = (last(&summarized), last(&applied));
    assert_eq!(last(&start), None);
    assert_eq!(last(&folded), early);
    assert_eq!(last(&handed_over), late);
    assert!(early < late, "{early:?} {late:?}");
    let saved_cut = |moment: &Moment| saved(&moment.dir)["cut"].as_u64();
    assert_eq!(saved_cut(&summarized), early);
    assert_eq!(saved_cut(&applied), late);
    let through = |moment: &Moment| saved(&moment.dir)["baseline"]["through_sequence"].as_i64();
    assert!(through(&summarized) < through(&folded), "no fold");
    let waiting = saved(&handed_over.dir)["unconfirmed"].clone();
    assert_eq!(waiting.as_array().map(Vec::len), Some(1), "{waiting}");
    assert!(
        late > Some(folded.entries.len() as u64),
        "a runner from before the newest summaries must lack their messages"
    );
    Moments {
        start,
        summarized,
        folded,
        handed_over,
        applied,
    }
}

fn highest_tag(entries: &[Entry]) -> u64 {
    entries
        .iter()
        .flat_map(|entry| &entry.parts)
        .filter_map(|part| part.tag)
        .max()
        .unwrap_or(0)
}

/// Play on after a restore and check what must hold whatever the moments
/// were: every message is summarized, sent or dropped by name after each
/// turn; after two turns the view stands and nothing is summarized again;
/// and the chat goes on working, with each stretch summarized once.
async fn settles(runner: &mut Runner<InProcess>, what: &str) {
    let whole = |runner: &Runner<InProcess>, when: &str| {
        let gaps = gaps(runner);
        assert!(gaps.is_empty(), "{what}, {when}: {gaps:?}");
        assert_clean(runner);
    };
    let spent = |runner: &Runner<InProcess>| {
        (
            runner.provider().client.offered.lock().unwrap().clone(),
            runner.host().applied_version(),
            runner.host().child_runs().len(),
        )
    };
    for n in 1..=2 {
        runner.play(&small(&format!("Question {n}."))).await;
        whole(runner, &format!("question {n}"));
    }
    let settled = spent(runner);
    assert!(
        settled.0.len() <= 2,
        "{what}: views offered to settle: {:?}",
        settled.0
    );
    for n in 3..=4 {
        runner.play(&small(&format!("Question {n}."))).await;
        whole(runner, &format!("question {n}"));
        assert_eq!(spent(runner), settled, "{what}: question {n} rebuilt again");
    }
    for file in ["x", "y", "z"] {
        runner.play(&turn(&format!("Look at {file}.rs."))).await;
        whole(runner, &format!("{file}.rs"));
    }
    let asked = asked(runner);
    assert!(
        !asked.is_empty(),
        "{what}: the chat is never summarized again"
    );
    // A run leaves its last message to the next one.
    assert!(
        asked.windows(2).all(|pair| pair[1].0 >= pair[0].1),
        "{what}: a stretch was summarized twice: {asked:?}"
    );
    let rows = rows(runner.provider().stores.as_ref().unwrap());
    assert!(
        rows[0].start == 1 && rows.windows(2).all(|pair| pair[1].start == pair[0].end + 1),
        "{what}: the summaries leave a stretch out or repeat one: {rows:?}"
    );
}

#[tokio::test]
async fn sessions_db_newer_by_its_newest_summaries_settles_on_the_summaries_that_exist() {
    let at = moments("restored-newest").await;
    let mut runner = restore("restored-newest-run", &at.folded, &at.applied, &at.applied).await;
    settles(&mut runner, "the newest summaries are missing").await;
}

#[tokio::test]
async fn sessions_db_newer_by_every_summary_starts_over_from_the_first_message() {
    let at = moments("restored-none").await;
    let mut runner = restore(
        "restored-none-run",
        &at.start,
        &at.summarized,
        &at.summarized,
    )
    .await;
    settles(&mut runner, "every summary is missing").await;
    assert_eq!(asked(&runner)[0].0, 1);
}

/// The view that cut the gap also carried out a drop the model asked for in
/// it. With the cut back before the gap, the drop is still owed.
#[tokio::test]
async fn sessions_db_newer_keeps_a_queued_drop_inside_the_missing_stretch() {
    let at = moments("restored-drop").await;
    let waiting = &saved(&at.handed_over.dir)["unconfirmed"][0];
    let dropped = waiting["cut_covered"][0][1]
        .as_str()
        .expect("the waiting view's cut carried out a queued drop");
    let tag = at
        .handed_over
        .entries
        .iter()
        .flat_map(|entry| &entry.parts)
        .find(|part| part.id == dropped)
        .and_then(|part| part.tag)
        .unwrap();
    let mut runner = restore(
        "restored-drop-run",
        &at.folded,
        &at.handed_over,
        &at.handed_over,
    )
    .await;
    runner.play(&small("Question 0.")).await;
    let queued = saved(runner.provider().stores.as_ref().unwrap())["queued"].to_string();
    assert!(
        queued.contains(dropped)
            || seen(runner.host(), tag).as_deref() == Some(placeholder(tag).as_str()),
        "the drop of {dropped} was forgotten: {queued}"
    );
    settles(&mut runner, "a drop waits in the missing stretch").await;
}

#[tokio::test]
async fn mc_db_newer_than_sessions_db_shows_the_summaries_past_the_saved_cut() {
    let at = moments("restored-knowledge").await;
    let mut runner = restore(
        "restored-knowledge-run",
        &at.applied,
        &at.folded,
        &at.handed_over,
    )
    .await;
    settles(&mut runner, "summaries past the saved cut").await;
    // The view the runner applies can also be newer than the saved state,
    // with its cut and drops.
    let mut runner = restore(
        "restored-knowledge-run",
        &at.applied,
        &at.summarized,
        &at.applied,
    )
    .await;
    settles(&mut runner, "a view past the saved state").await;
}

/// Both stores are newer than the runner's chat, which ends before the cut.
#[tokio::test]
async fn a_runner_without_the_message_at_the_cut_goes_on_from_its_older_chat() {
    let at = moments("restored-short-cut").await;
    let mut runner = restore(
        "restored-short-cut-run",
        &at.applied,
        &at.applied,
        &at.folded,
    )
    .await;
    settles(&mut runner, "the cut message is missing").await;
}

/// The saved cut is still in the runner's chat, the newest summaries' end is
/// not.
#[tokio::test]
async fn a_runner_without_the_newest_summarys_end_goes_on_from_its_older_chat() {
    let at = moments("restored-short-end").await;
    let mut runner = restore(
        "restored-short-end-run",
        &at.applied,
        &at.folded,
        &at.folded,
    )
    .await;
    settles(&mut runner, "the newest summary's end is missing").await;
}

/// `sessions.db` holds an `m[0]` folded after the runner's copy was taken,
/// and the runner applies a view with the `m[0]` before it. The next view
/// must not show that older `m[0]` beside an `m[1]` that starts after the
/// newer one.
#[tokio::test]
async fn a_runner_from_before_the_last_fold_still_shows_every_summary() {
    let at = moments("restored-fold").await;
    let mut runner = restore("restored-fold-run", &at.folded, &at.applied, &at.summarized).await;
    settles(&mut runner, "the runner's view is from before the fold").await;
}

#[tokio::test]
async fn a_runner_newer_than_both_stores_catches_up() {
    let at = moments("restored-behind").await;
    let mut runner = restore(
        "restored-behind-run",
        &at.summarized,
        &at.summarized,
        &at.applied,
    )
    .await;
    settles(&mut runner, "both stores are older").await;
}

/// Every way to pair three moments on either side of a fold.
#[tokio::test]
async fn any_three_moments_of_one_chat_settle() {
    let at = moments("restored-any").await;
    let moments = [
        ("summarized", &at.summarized),
        ("folded", &at.folded),
        ("applied", &at.applied),
    ];
    for (knowledge_name, knowledge) in moments {
        for (state_name, state) in moments {
            for (chat_name, chat) in moments {
                let what =
                    format!("mc.db {knowledge_name}, sessions.db {state_name}, chat {chat_name}");
                // A folder of its own each time: Windows keeps the files that the
                // run before still has open, and a new database beside another
                // one's log reads as damaged.
                let name = format!("restored-{knowledge_name}-{state_name}-{chat_name}");
                let mut runner = restore(&name, knowledge, state, chat).await;
                settles(&mut runner, &what).await;
            }
        }
    }
}
