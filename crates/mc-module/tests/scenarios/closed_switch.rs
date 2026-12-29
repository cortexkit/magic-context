//! A chat switches to another harness and its closed messages stay where
//! they are, from the last request of the old chat to the third request of
//! the new one and back. The chats run on the mock runner, the switch goes
//! through the `mc-harness-switch/v1` service, and both use one module.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicU64;

use cortexkit_compaction_view::render::{RenderedMessage, Source};
use cortexkit_role_compaction::move_list::{self, EntryRef, MoveContext, MoveList, MoveProject};
use cortexkit_role_compaction::part::{AttachmentItem, Part, Seal, ToolStatus};
use cortexkit_role_compaction::read::{Cursor, Entry, Role};
use cortexkit_role_compaction::view::{EditOp, View};
use cortexkit_role_compaction::wire::Refusal;
use cortexkit_role_compaction::SealedThrough;
use mc_mock_runner::child;
use mc_module::harness_switch;
use rusqlite::Connection;
use sha2::{Digest, Sha256};

use super::*;
use cortexkit_role_compaction::media::{MediaCount, MediaLimits};

#[path = "closed_switch/translate.rs"]
mod translate;

use translate::Translated;

const FIRST: &str = "first-harness";
const SECOND: &str = "second-harness";
/// The last message of the source chat that stays where it is. A summary
/// ends there, and the applied view cuts later.
const BORDER: u64 = 4;

fn chat(harness: &str, session: &str) -> SessionConfig {
    let mut config = config("head", Kind::Anthropic, bound());
    config.session = SessionRef::new(format!("{harness}-runner"), harness, session);
    config.project = Some(mc_mock_runner::runner::Project {
        id: "git:closed-switch".into(),
        root: "/closed-switch".into(),
    });
    config
}

fn settings() -> Settings {
    Settings {
        caveman: Some(mc_module::pass::Caveman {
            min_chars: 200,
            english_word_rules: true,
        }),
        ..Settings::default()
    }
}

/// A summarizer that covers messages only through the ordinal in `through`.
fn summarizer(through: Arc<AtomicU64>) -> child::Responder {
    Arc::new(move |_, prompt: &str| {
        let through = through.load(Ordering::SeqCst);
        let last = |line: &str| -> Option<u64> {
            let range = line.strip_prefix('[')?.split_once(']')?.0;
            range.rsplit('-').next()?.parse().ok()
        };
        let kept: Vec<&str> = prompt
            .lines()
            .filter(|line| last(line).is_none_or(|last| last <= through))
            .collect();
        let xml = child::summarize(&kept.join("\n"));
        child::Reply {
            text: if prompt.contains(child::TURN_ONE_FORMAT) {
                child::turn_one_reply(&xml)
            } else {
                xml
            },
            finish: Some("stop".into()),
            error: None,
        }
    })
}

fn say(text: &str, tools: Vec<ToolCall>) -> Step {
    Step::Model(Turn {
        reasoning_tokens: Some(40),
        reasoning_text: Some(format!("Thinking before: {text}")),
        text: Some(text.into()),
        tools,
        output_tokens: 20,
        ..Turn::default()
    })
}

/// The next request goes to another model of the same provider. Its cache is
/// empty, so everything that waits for a rebuild lands in that request.
fn other_model(name: &str) -> Step {
    model_with_window(name, 100_000)
}

fn model_with_window(name: &str, context_window: u64) -> Step {
    Step::ChangeModel {
        model: ModelRef::new("test", name),
        context_window,
        output_reserve: 1_000,
        rules: bound(),
    }
}

fn media_rules() -> ProviderRules {
    let mut rules = bound();
    rules.media = Some(MediaLimits::new().with_count(MediaCount::new(1, None)));
    rules
}

/// The number of the part whose stored content holds `words`.
fn tag_of(host: &Host, words: &str) -> u64 {
    host.entries()
        .iter()
        .flat_map(|entry| &entry.parts)
        .find(|part| {
            !matches!(part.body, PartBody::Reasoning { .. })
                && serde_json::to_string(&part.body).unwrap().contains(words)
        })
        .and_then(|part| part.tag)
        .unwrap_or_else(|| panic!("no numbered part holds {words:?}"))
}

fn applied(host: &Host) -> View {
    host.applied_view().view.expect("a view is applied")
}

fn cut_mid(view: &View) -> &str {
    view.edits
        .iter()
        .find_map(|edit| match &edit.op {
            EditOp::Cut { through } => Some(through.as_str()),
            _ => None,
        })
        .expect("the view has a cut")
}

/// The ordinal of the message `host`'s applied view cuts through.
fn cut(host: &Host) -> u64 {
    let view = applied(host);
    host.entries()
        .iter()
        .find(|entry| entry.mid == cut_mid(&view))
        .expect("the cut message is stored")
        .ordinal
}

/// The last message the stored summaries of `session` cover.
fn summarized(dir: &Path, session: &SessionRef) -> u64 {
    Connection::open(dir.join(CONTEXT_DB))
        .unwrap()
        .query_row(
            "SELECT coalesce(max(end_message),0) FROM compartments WHERE session_id=?1 AND harness=?2",
            [&session.session, &session.harness],
            |row| row.get::<_, i64>(0),
        )
        .unwrap() as u64
}

// What the model must never see again after the switch, or still sees.
const GONE_OUTPUT: &str = "GONE-OUTPUT";
const GONE_CALL: &str = "GONE-CALL";
const GONE_TEXT: &str = "GONE-TEXT";
const WAITING_OUTPUT: &str = "WAITING-OUTPUT";
const WAITING_TEXT: &str = "WAITING-TEXT";
const KEPT_OUTPUT: &str = "KEPT-OUTPUT";
const KEPT_TEXT: &str = "KEPT-TEXT";
const LONG_TEXT: &str = "LONG-TEXT";

/// The chat that moves: played through the session, down to the moment its
/// runner stops it for the switch.
async fn source_chat(dir: &Path) -> Runner<InProcess> {
    let through = Arc::new(AtomicU64::new(u64::MAX));
    let mut config = chat(FIRST, "chat");
    // Let media limits produce the attachment replacements independently of
    // how the tool-result pressure sweep is scheduled.
    config.rules = media_rules();
    let mut runner = start_full(config, settings(), Some(dir.to_owned())).await;
    runner
        .host()
        .set_responder(summarizer(Arc::clone(&through)));
    // Three turns pass the threshold. Their summaries and the cut land with
    // the request after them.
    for prompt in [
        "OLDEST-WORDS open the chat.",
        "Now the second file.",
        "And the third file.",
    ] {
        runner.play(&turn(prompt)).await;
    }
    runner.play(&[answer()]).await;

    let edit = |old: &str, new: &str| {
        ToolCall::ok(
            "edit",
            json!({"filePath": "c.rs", "oldString": old.repeat(100), "newString": new.repeat(100)}),
            "Edit applied.",
        )
    };
    let mut steps = vec![
        // Long enough for a summary of its own later.
        user(&format!(
            "MANY-WORDS {}",
            "The person explains the plan again. ".repeat(900)
        )),
        say(
            "Four calls at once.",
            vec![
                ToolCall::ok(
                    "read",
                    json!({"path": "small.rs"}),
                    format!("{GONE_OUTPUT} of a small call."),
                ),
                ToolCall::ok(
                    "write",
                    json!({"filePath": "big.rs", "content": format!("{GONE_CALL} ").repeat(200)}),
                    "Written.",
                ),
                ToolCall::ok("screenshot", json!({"of": "window"}), "Two pictures taken.")
                    .with_images(2),
                ToolCall::ok(
                    "grep",
                    json!({"pattern": "kept"}),
                    format!("{KEPT_OUTPUT} of a search."),
                ),
            ],
        ),
        say(&format!("{GONE_TEXT} that nobody needs."), vec![]),
        Step::UserWithImages {
            text: format!("{KEPT_TEXT} beside a pasted picture."),
            images: 1,
        },
        say("The first edit.", vec![edit("a", "b")]),
        say("The second edit.", vec![edit("c", "d")]),
        say(
            &format!("{WAITING_TEXT} before a search."),
            vec![ToolCall::ok(
                "grep",
                json!({"pattern": "waiting"}),
                format!("{WAITING_OUTPUT} of a search."),
            )],
        ),
        user(&format!(
            "{LONG_TEXT}: {}",
            "I really just think that the very simple approach is actually quite good. ".repeat(5)
        )),
    ];
    // The edits leave the newest twenty messages so the supersession lane
    // can keep the earlier call as a marker.
    for n in 0..22 {
        if n % 8 == 0 {
            steps.push(user(&format!("Go on with part {n}.")));
        }
        steps.push(answer());
    }
    runner.play(&steps).await;
    let drops = [GONE_OUTPUT, GONE_CALL, GONE_TEXT]
        .map(|words| tag_of(runner.host(), words).to_string())
        .join(",");
    runner
        .play(&[
            reduce(&drops),
            shell(4_000),
            shell(4_000),
            shell(4_000),
            answer(),
        ])
        .await;
    let measured = runner
        .report
        .requests
        .last()
        .unwrap()
        .usage
        .prompt_tokens
        .expect("the mock model measures the request before changing windows");
    let window = 1_000 + measured * 100 / 74;
    // A smaller window makes the edit survive a real pressure pass. The
    // following model change gives its replacement a rewrite to land on.
    through.store(summarized(dir, &runner.host().session()), Ordering::SeqCst);
    runner
        .play(&[
            Step::ChangeModel {
                model: ModelRef::new("test", "second-model"),
                context_window: window,
                output_reserve: 1_000,
                rules: media_rules(),
            },
            answer(),
            model_with_window("still-small", window),
            answer(),
            other_model("third-model"),
            answer(),
        ])
        .await;

    // Three stretches of work end in commits, so a summary is written at low
    // usage. It covers only the messages before the four calls.
    let calls = runner
        .host()
        .entries()
        .iter()
        .find(|entry| entry.parts.len() > 4)
        .unwrap()
        .ordinal;
    through.store(calls - 1, Ordering::SeqCst);
    for hash in ["abc1234def", "abd1234def", "abe1234def"] {
        runner
            .play(&[
                user("Commit this step."),
                say(&format!("Committed {hash} as the next step."), vec![]),
            ])
            .await;
    }
    runner
        .play(&[
            Step::Record {
                role: Role::System,
                parts: vec![Part::new(
                    "system-note",
                    PartBody::Text {
                        text: "A note of the harness, without a number.".into(),
                    },
                )],
            },
            shell(16_000),
            reduce(
                &[WAITING_OUTPUT, WAITING_TEXT]
                    .map(|words| tag_of(runner.host(), words).to_string())
                    .join(","),
            ),
            user("What is left?"),
            say("Nothing is left to do.", vec![]),
        ])
        .await;
    assert_clean(&runner);
    runner
}

/// The source chat holds everything the switch must carry.
fn assert_source_has_everything(dir: &Path, runner: &Runner<InProcess>) {
    let host = runner.host();
    let view = applied(host);
    let has = |what: &str, found: bool| assert!(found, "no {what} in {:#?}", ops(&view));
    let part = |words: &str| -> (String, String) {
        let tag = tag_of(host, words);
        host.entries()
            .iter()
            .find_map(|entry| {
                let part = entry.parts.iter().find(|part| part.tag == Some(tag))?;
                Some((entry.mid.clone(), part.id.clone()))
            })
            .unwrap()
    };
    let replaced = |words: &str, field: &str| -> Option<Value> {
        let (mid, id) = part(words);
        view.edits.iter().find_map(|edit| match &edit.op {
            EditOp::Replace {
                mid: m,
                part: p,
                field: f,
                value,
                ..
            } if *m == mid && *p == id && f == field => Some(value.clone()),
            _ => None,
        })
    };
    let dropped = |mid: &str, id: &str| {
        view.edits.iter().any(|edit| {
            matches!(&edit.op, EditOp::Drop { mid: m, part: Some(p) } if m == mid && p == id)
        })
    };
    let marker = |words: &str| Some(json!(placeholder(tag_of(host, words))));
    has(
        "history head",
        view.edits
            .iter()
            .any(|edit| matches!(edit.op, EditOp::Insert { .. })),
    );
    let (mid, id) = part(GONE_CALL);
    has("dropped call", dropped(&mid, &id));
    has(
        "dropped thinking",
        host.entries()
            .iter()
            .flat_map(|entry| entry.parts.iter().map(move |part| (entry, part)))
            .any(|(entry, part)| part.seal == Seal::Signed && dropped(&entry.mid, &part.id)),
    );
    has(
        "replaced output",
        replaced(GONE_OUTPUT, "output") == marker(GONE_OUTPUT),
    );
    has(
        "cleared text",
        replaced(GONE_TEXT, "text") == marker(GONE_TEXT),
    );
    has(
        "replaced input field",
        replaced("aaaaaaaaaa", "input.oldString").is_some(),
    );
    has(
        "removed pictures of a result",
        replaced("Two pictures taken.", "attachments") == Some(json!([])),
    );
    has(
        "removed pasted picture",
        view.edits.iter().any(
            |edit| matches!(&edit.op, EditOp::Replace { value, .. } if value == "[image stripped]"),
        ),
    );
    has("compressed text", replaced(LONG_TEXT, "text").is_some());
    let kept_thinking = host
        .rendered()
        .iter()
        .flat_map(|message| &message.parts)
        .filter(|part| part.seal == Seal::Signed)
        .count();
    has("thinking that is still visible", kept_thinking > 0);
    let shown = json!(host.rendered().iter().map(|m| &m.parts).collect::<Vec<_>>()).to_string();
    has("waiting drop of a call", shown.contains(WAITING_OUTPUT));
    has("waiting drop of a text", shown.contains(WAITING_TEXT));
    let covered = summarized(dir, &host.session());
    assert!(
        BORDER < cut(host) && cut(host) < covered,
        "border {BORDER}, cut {}, summaries through {covered}",
        cut(host)
    );
}

/// The edits of a view, one short line each.
fn ops(view: &View) -> Vec<String> {
    view.edits
        .iter()
        .map(|edit| {
            let line: String = serde_json::to_string(edit).unwrap();
            line.chars().take(180).collect()
        })
        .collect()
}

/// One part of a request as the model sees it, without ids.
#[derive(Clone, PartialEq, Eq)]
struct Item {
    ordinal: u64,
    tag: Option<u64>,
    signed: bool,
    seen: String,
}

impl Item {
    /// The item after a drop of its part, a small recent call or a text.
    fn clear(&mut self, tag: u64) {
        let output = self.seen.find(&format!("§{tag}§")).unwrap();
        let is_call = self.seen.contains(" Completed ");
        self.seen.truncate(output);
        self.seen.push_str(&placeholder(tag));
        if is_call {
            self.seen.push_str(" [] None");
        }
    }
}

impl std::fmt::Debug for Item {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let seen: String = self.seen.chars().take(200).collect();
        write!(f, "{} {:?} {seen}", self.ordinal, self.tag)
    }
}

/// The conversation of a request, without the history head.
fn items(request: &[RenderedMessage]) -> Vec<Item> {
    let mut items = Vec::new();
    for message in request {
        let Source::Entry { ordinal, .. } = &message.source else {
            continue;
        };
        for part in &message.parts {
            let words = message.wire_text(part).unwrap_or_default();
            let seen = match &part.body {
                PartBody::Tool(tool) => format!(
                    "{}({}) {:?} {words} {:?} {:?}",
                    tool.name,
                    tool.input.as_str(),
                    tool.status,
                    tool.attachments()
                        .iter()
                        .map(|attachment| &attachment.item)
                        .collect::<Vec<&AttachmentItem>>(),
                    tool.delivered()
                ),
                PartBody::File(file) => format!("{file:?}"),
                _ => words,
            };
            items.push(Item {
                ordinal: *ordinal,
                tag: part.tag,
                signed: part.seal == Seal::Signed,
                seen: format!("{:?}: {seen}", message.role),
            });
        }
    }
    items
}

/// The items without the ordinals, which the switch may change.
fn contents(items: &[Item]) -> Vec<(Option<u64>, &str)> {
    items
        .iter()
        .map(|item| (item.tag, item.seen.as_str()))
        .collect()
}

fn assert_same_contents(expected: &[Item], actual: &[Item]) {
    if contents(expected) == contents(actual) {
        return;
    }
    let at = expected
        .iter()
        .zip(actual)
        .position(|(expected, actual)| (expected.tag, &expected.seen) != (actual.tag, &actual.seen))
        .unwrap_or(expected.len().min(actual.len()));
    panic!(
        "the requests differ at part {at} ({} and {} parts)\nexpected {:#?}\nactual {:#?}",
        expected.len(),
        actual.len(),
        expected.iter().skip(at).take(3).collect::<Vec<_>>(),
        actual.iter().skip(at).take(3).collect::<Vec<_>>()
    );
}

/// One switch: the list its source runner serves and the request that names
/// it.
#[derive(Clone)]
struct Switch {
    border: u64,
    to: SessionConfig,
    translated: Translated,
    list: Value,
    params: Value,
}

impl Switch {
    fn new(
        id: &str,
        from: &Runner<InProcess>,
        to: SessionConfig,
        border: u64,
        translate: fn(&[Entry], u64) -> Translated,
    ) -> Self {
        let host = from.host();
        let entries = host.entries();
        let translated = translate(&entries[border as usize..], border);
        let closed = &entries[border as usize - 1];
        let newest = entries.last().unwrap();
        let arrived = translated.entries.last().unwrap_or(closed);
        let source = host.session();
        let mut list = MoveList::new(
            MoveContext {
                session: to.session.clone(),
                source_harness: source.harness.clone(),
                source_session: source.session.clone(),
                preset: to.preset.clone(),
                project: to
                    .project
                    .as_ref()
                    .map(|project| MoveProject::new(&project.id, &project.root)),
                model: to.model.clone(),
                context_window: to.context_window,
                output_reserve: to.output_reserve,
                rules: to.rules.clone(),
                now: to.start_ms,
                tag_floor: Some(highest_tag(&entries)),
            },
            seal(&entries, border),
            EntryRef::new(newest.ordinal, &newest.mid),
            Cursor::new(arrived.ordinal, &arrived.mid, arrived.digest.clone()),
            translated.rows.clone(),
        );
        list.view = Some(applied(host));
        // A border after the cut is refused by the module, not by this check.
        move_list::check(&list).unwrap();
        let mut switch = Self {
            border,
            to,
            translated,
            list: Value::Null,
            params: json!({
                "switch_id": id,
                "source": source,
                "destination": Value::Null,
            }),
        };
        switch.params["destination"] = json!(switch.to.session);
        switch.serve(from.provider(), json!(list));
        switch
    }

    /// The source runner serves `list` for this switch from now on.
    fn serve(&mut self, from: &InProcess, list: Value) {
        let bytes = serde_json::to_vec(&list).unwrap();
        let id = format!("list-{:x}", Sha256::digest(&bytes));
        self.params["list"] = json!({
            "id": id,
            "bytes": bytes.len(),
            "sha256": format!("{:x}", Sha256::digest(&bytes)),
            "messages": self.translated.rows.len(),
            "served_by": "source",
        });
        self.list = list;
        from.client.move_lists.lock().unwrap().insert(id, bytes);
    }

    async fn call(&self, module: &Module<HostClient>, method: &str) -> Result<Value, Refusal> {
        call(module, method, &self.params).await
    }

    /// Check and run the move. The answer is `move.run`'s.
    async fn run(&self, module: &Module<HostClient>) -> Value {
        let checked = self.call(module, harness_switch::MOVE_CHECK).await.unwrap();
        assert_eq!(checked["ok"], true, "{checked}");
        let moved = self.call(module, harness_switch::MOVE_RUN).await.unwrap();
        assert_eq!(moved["state"], "done", "{moved}");
        assert!(moved.get("source_advanced").is_none(), "{moved}");
        for count in ["edits_carried", "originals_restored", "prompt_tokens"] {
            assert_eq!(moved[count], checked[count], "{count}");
        }
        moved
    }

    /// The destination's runner takes the chat over from `from` with the
    /// answer of the move, and calls Setup.
    async fn start(&self, from: &Runner<InProcess>, moved: &Value) -> Runner<InProcess> {
        // The closed messages keep their numbers and ids, and their parts
        // are named by their positions.
        let mut entries: Vec<Entry> = from.host().entries()[..self.border as usize].to_vec();
        for part in entries
            .iter_mut()
            .flat_map(|entry| entry.parts.iter_mut().enumerate())
        {
            part.1.id = part.0.to_string();
        }
        entries.extend(self.translated.entries.iter().cloned());
        let mut config = self.to.clone();
        config.tag_checkpoint = moved["tag_checkpoint"].as_u64().unwrap();
        let old = from.provider();
        let mut route = old.route.clone();
        route.session = config.session.clone();
        let provider = InProcess {
            route,
            module: Mutex::new(old.module()),
            client: old.client.clone(),
            settings: old.settings.clone(),
            stores: old.stores.clone(),
            pre_user: false,
            restart_after_keep: Mutex::new(false),
            reader_exits: Mutex::new(None),
        };
        let view = serde_json::from_value(moved["view"].clone()).unwrap();
        let sealed = seal(&entries, self.border);
        // The module may read the new chat as soon as Setup returns.
        *old.client.host.lock().unwrap() = None;
        let runner = Runner::start_with_history(config, entries, sealed, view, provider)
            .await
            .unwrap();
        *runner.provider().client.host.lock().unwrap() = Some(runner.host().clone());
        runner.host().set_responder(child::scripted_summarizer());
        // The module has read the chat before anything else happens in it.
        runner
            .provider()
            .module()
            .idle(&runner.host().session())
            .await
            .unwrap();
        runner
    }

    /// What became of every source part after the border: the new message and
    /// part, by the old message and part.
    fn moved_parts(&self) -> BTreeMap<(String, String), (u64, String, String)> {
        let mut parts = BTreeMap::new();
        for row in &self.translated.rows {
            for source in row.source.iter().flatten() {
                for part in &source.parts {
                    let old = (source.mid.clone(), part.id.clone());
                    let new = (row.entry.ordinal, row.entry.mid.clone(), part.to[0].clone());
                    assert!(parts.insert(old, new).is_none());
                }
            }
        }
        parts
    }
}

/// What a runner says about its closed messages through `ordinal`.
fn seal(entries: &[Entry], ordinal: u64) -> SealedThrough {
    let closed = &entries[..ordinal as usize];
    let last = closed.last().unwrap();
    SealedThrough::new(last.ordinal, &last.mid, highest_tag(closed))
}

fn highest_tag(entries: &[Entry]) -> u64 {
    entries
        .iter()
        .flat_map(|entry| &entry.parts)
        .filter_map(|part| part.tag)
        .max()
        .unwrap_or(0)
}

async fn call(module: &Module<HostClient>, method: &str, params: &Value) -> Result<Value, Refusal> {
    let body = cortexkit_role_compaction::wire::encode(method, params);
    loop {
        let answer = harness_switch::handle(module, &body).await?;
        if answer["state"] != "running" {
            return Ok(answer);
        }
    }
}

/// Every row of both stores, for comparing them before and after a call.
fn rows(dir: &Path) -> Vec<String> {
    let mut lines = Vec::new();
    for name in [CONTEXT_DB, "sessions.db"] {
        let conn = Connection::open(dir.join(name)).unwrap();
        let tables: Vec<String> = conn
            .prepare("SELECT name FROM sqlite_master WHERE type='table' AND sql NOT LIKE 'CREATE VIRTUAL TABLE%' ORDER BY name")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        for table in tables {
            let mut statement = conn.prepare(&format!("SELECT * FROM \"{table}\"")).unwrap();
            let columns = statement.column_count();
            let mut rows = statement.query([]).unwrap();
            while let Some(row) = rows.next().unwrap() {
                let values: Vec<String> = (0..columns)
                    .map(|index| format!("{:?}", row.get_ref(index).unwrap()))
                    .collect();
                lines.push(format!("{table}: {}", values.join(" | ")));
            }
        }
    }
    lines
}

/// What the destination's first request must show, from the source's last
/// one: the messages without a summary, the drops that were still waiting
/// done as a rebuild does them, and no signed thinking.
fn expected_first(source: &[Item], covered: u64, waiting: &BTreeSet<u64>) -> Vec<Item> {
    source
        .iter()
        .filter(|item| item.ordinal > covered && !item.signed)
        .cloned()
        .map(|mut item| {
            if let Some(tag) = item.tag.filter(|tag| waiting.contains(tag)) {
                item.clear(tag);
            }
            item
        })
        .collect()
}

fn as_json(request: &[RenderedMessage]) -> String {
    json!(request
        .iter()
        .map(|message| &message.parts)
        .collect::<Vec<_>>())
    .to_string()
}

fn scratch_for(name: &str) -> PathBuf {
    scratch(&format!("closed-switch-{name}"))
}

#[tokio::test]
async fn closed_switch_first_request_shows_what_the_last_one_showed() {
    let dir = scratch_for("first-request");
    let source = source_chat(&dir).await;
    assert_source_has_everything(&dir, &source);
    let before = items(&source.host().rendered());
    let covered = summarized(&dir, &source.host().session());
    let waiting = [WAITING_OUTPUT, WAITING_TEXT]
        .map(|words| tag_of(source.host(), words))
        .into();

    let switch = Switch::new(
        "out",
        &source,
        chat(SECOND, "chat-moved"),
        BORDER,
        translate::split_replies,
    );
    let moved = switch.run(&source.provider().module()).await;
    assert_eq!(moved["originals_restored"], 0);
    assert_eq!(
        moved["tag_checkpoint"].as_u64(),
        Some(highest_tag(&source.host().entries()))
    );
    let mut target = switch.start(&source, &moved).await;

    let first = target.host().rendered();
    let after = items(&first);
    assert_same_contents(&expected_first(&before, covered, &waiting), &after);
    // The same said about the removed content itself. All of it is still
    // stored, so only the view keeps it away from the model.
    let stored = json!(target.host().entries()).to_string();
    let shown = as_json(&first);
    for gone in [
        GONE_OUTPUT,
        GONE_CALL,
        GONE_TEXT,
        WAITING_OUTPUT,
        WAITING_TEXT,
        "image/png",
        "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        "I really just think",
        "MANY-WORDS",
    ] {
        assert!(stored.contains(gone), "{gone} is not stored");
        assert!(!shown.contains(gone), "{gone} came back");
    }
    for kept in [KEPT_OUTPUT, KEPT_TEXT, LONG_TEXT, "without a number"] {
        assert!(shown.contains(kept), "{kept} is missing");
    }
    let (head, _) = head_texts(target.host());
    assert!(
        head.contains(&format!("Messages {covered}-{covered}"))
            || head.contains(&format!("-{covered}.")),
        "the written summary is not in the head: {head}"
    );
    // A model takes the request: no signature in it covers changed bytes.
    target.play(&[answer()]).await;
    assert_clean(&target);
}

/// Switch the source chat to the second harness, up to its Setup there.
async fn switched(dir: &Path) -> (Runner<InProcess>, Switch, Runner<InProcess>) {
    let source = source_chat(dir).await;
    let switch = Switch::new(
        "out",
        &source,
        chat(SECOND, "chat-moved"),
        BORDER,
        translate::split_replies,
    );
    let moved = switch.run(&source.provider().module()).await;
    let target = switch.start(&source, &moved).await;
    (source, switch, target)
}

/// The drops and replacements of a view with what they touch.
fn part_edits(view: &View) -> Vec<(String, String, String, u64)> {
    let edits: Vec<_> = view
        .edits
        .iter()
        .filter_map(|edit| match &edit.op {
            EditOp::Drop { mid, part } => Some((
                mid.clone(),
                part.clone().unwrap_or_default(),
                "drop".to_owned(),
                edit.since,
            )),
            EditOp::Replace {
                mid, part, field, ..
            } => Some((mid.clone(), part.clone(), field.clone(), edit.since)),
            _ => None,
        })
        .collect();
    let targets: BTreeSet<_> = edits.iter().map(|(m, p, f, _)| (m, p, f)).collect();
    assert_eq!(
        targets.len(),
        edits.len(),
        "an edit is there twice: {edits:#?}"
    );
    edits
}

fn ordinal_of(host: &Host, mid: &str) -> u64 {
    host.entries()
        .iter()
        .find(|entry| entry.mid == mid)
        .unwrap()
        .ordinal
}

#[tokio::test]
async fn closed_switch_later_requests_only_grow_and_a_rebuild_keeps_the_carried_edits() {
    let dir = scratch_for("next-requests");
    let (_source, _, mut target) = switched(&dir).await;
    let first_view = applied(target.host());
    let mut before = target.host().rendered();
    let mut newest = target.host().entries().len() as u64;
    for prompt in ["NEW-FIRST words.", "NEW-SECOND words."] {
        target
            .play(&[user(prompt), say("A new answer.", vec![])])
            .await;
        let after = target.host().rendered();
        assert_eq!(
            format!("{:?}", &after[..before.len()]),
            format!("{before:?}"),
            "an older message changed"
        );
        assert!(after[before.len()..].iter().all(|message| matches!(
            &message.source,
            Source::Entry { ordinal, .. } if *ordinal > newest
        )));
        newest = target.host().entries().len() as u64;
        before = after;
    }
    assert_clean(&target);
    assert_eq!(applied(target.host()), first_view);
    let requests = &target.report.requests;
    assert_eq!(
        requests[1].usage.cache_read_tokens,
        requests[0].usage.prompt_tokens
    );

    // A rebuild with one new drop. The model also names a part that left
    // before the switch, which must change nothing.
    let new_drop = tag_of(target.host(), KEPT_OUTPUT);
    let old_drop = tag_of(target.host(), GONE_OUTPUT);
    target
        .play(&[
            reduce(&format!("{new_drop},{old_drop}")),
            other_model("fourth-model"),
        ])
        .await;
    let unchanged = items(&target.host().rendered());
    target.play(&[answer()]).await;
    assert_clean(&target);
    let rebuilt = applied(target.host());
    assert!(rebuilt.version > first_view.version, "no rebuild");
    // The oldest long text left may be compressed further, once and from its
    // stored words: the one edit that may differ.
    let mut carried = part_edits(&first_view);
    let long = tag_of(target.host(), LONG_TEXT);
    let compressed = |view: &View| {
        let host = target.host();
        view.edits
            .iter()
            .find_map(|edit| match &edit.op {
                EditOp::Replace { mid, value, .. }
                    if json!(value).to_string().contains(LONG_TEXT) =>
                {
                    Some((mid.clone(), value.as_str().unwrap().len()))
                }
                _ => None,
            })
            .unwrap_or_else(|| panic!("§{long}§ is shown in full: {:?}", items(&host.rendered())))
    };
    let (long_mid, was) = compressed(&first_view);
    assert!(compressed(&rebuilt).1 <= was);
    carried.retain(|(mid, ..)| *mid != long_mid);
    let now = part_edits(&rebuilt);
    for edit in &carried {
        assert!(
            now.contains(edit),
            "{edit:?} is gone or was made again: {now:#?}"
        );
    }
    let expected: Vec<Item> = unchanged
        .into_iter()
        .filter(|item| !item.signed)
        .map(|mut item| {
            if item.tag == Some(new_drop) {
                item.clear(new_drop);
            }
            item
        })
        .collect();
    let shown = items(&target.host().rendered());
    let but_long = |items: &[Item]| -> Vec<Item> {
        items
            .iter()
            .filter(|item| item.tag != Some(long))
            .cloned()
            .collect()
    };
    assert_same_contents(&but_long(&expected), &but_long(&shown[..shown.len() - 1]));

    // A rebuild with a new cut in the middle of the carried edits.
    let host = target.host().clone();
    let middle = ordinal_of(&host, &carried[carried.len() / 2].0);
    host.set_responder(summarizer(Arc::new(AtomicU64::new(middle))));
    let old_cut = cut(&host);
    for prompt in ["More files.", "Even more files.", "The last files."] {
        target.play(&turn(prompt)).await;
    }
    target.play(&[answer(), answer()]).await;
    assert_clean(&target);
    let new_cut = cut(&host);
    assert!(
        old_cut < new_cut && new_cut <= middle,
        "cut {old_cut} moved to {new_cut}, not into the carried edits up to {middle}"
    );
    let now = part_edits(&applied(&host));
    for edit in &carried {
        assert_eq!(
            now.contains(edit),
            ordinal_of(&host, &edit.0) > new_cut,
            "{edit:?} with the cut at {new_cut}: {now:#?}"
        );
    }
}

fn expand(tag: u64) -> Step {
    step(
        "Looking it up.",
        vec![ToolCall::ok("ctx_expand", json!({"tag": tag}), "")],
    )
}

#[tokio::test]
async fn closed_switch_out_and_back_shows_and_finds_the_same() {
    let dir = scratch_for("out-and-back");
    let (_source, _, mut target) = switched(&dir).await;
    target
        .play(&[
            user("NEW-WORDS in the second harness."),
            say(
                "Two calls.",
                vec![
                    ToolCall::ok("grep", json!({"pattern": "new"}), "NEW-OUTPUT of a search."),
                    ToolCall::ok("screenshot", json!({"of": "all"}), "NEW-PICTURES.")
                        .with_images(2),
                ],
            ),
            say("A new answer.", vec![]),
        ])
        .await;
    // The second runner closes what its view cuts. Nothing changes for the
    // model, and the module takes the closed copies as the same messages.
    let before = format!("{:?}", target.host().rendered());
    let border = cut(target.host());
    target.host().seal(border);
    let offered = target.provider().client.offered.lock().unwrap().len();
    target
        .play(&[user("One more question."), say("One more answer.", vec![])])
        .await;
    assert_clean(&target);
    assert_eq!(
        target.provider().client.offered.lock().unwrap().len(),
        offered
    );
    let after = format!("{:?}", target.host().rendered());
    assert!(
        after.starts_with(before.trim_end_matches(']')),
        "closing messages changed the request"
    );
    target
        .play(&[reduce(&tag_of(target.host(), "NEW-OUTPUT").to_string())])
        .await;

    let last = items(&target.host().rendered());
    let waiting = BTreeSet::from([tag_of(target.host(), "NEW-OUTPUT")]);
    let covered = summarized(&dir, &target.host().session());
    let numbers = highest_tag(&target.host().entries());
    let back = Switch::new(
        "back",
        &target,
        chat(FIRST, "chat-again"),
        border,
        translate::join_replies,
    );
    let moved = back.run(&target.provider().module()).await;
    assert_eq!(moved["originals_restored"], 0);
    assert_eq!(moved["tag_checkpoint"].as_u64(), Some(numbers));
    let mut home = back.start(&target, &moved).await;
    assert_same_contents(
        &expected_first(&last, covered, &waiting),
        &items(&home.host().rendered()),
    );

    let tags = ["OLDEST-WORDS", GONE_OUTPUT, KEPT_TEXT, "NEW-OUTPUT"]
        .map(|words| tag_of(home.host(), words));
    let steps: Vec<Step> = tags.into_iter().map(expand).collect();
    home.play(&steps).await;
    home.play(&[answer()]).await;
    assert_clean(&home);
    let found = expand_outputs(home.host());
    for (found, words) in found.iter().zip([
        "OLDEST-WORDS open the chat.",
        "GONE-OUTPUT of a small call.",
        "KEPT-TEXT beside a pasted picture.",
        "NEW-OUTPUT of a search.",
    ]) {
        assert!(found.contains(words), "no {words:?} in {found}");
    }
}

#[tokio::test]
async fn closed_switch_undo_may_cut_back_to_the_border_and_not_before_it() {
    let dir = scratch_for("undo");
    let (_source, _, mut target) = switched(&dir).await;
    let host = target.host().clone();
    let old_cut = cut(&host);
    let undone = host
        .entries()
        .iter()
        .find(|entry| {
            json!(entry.parts)
                .to_string()
                .contains("And the third file.")
        })
        .unwrap()
        .ordinal;
    assert!(BORDER < undone && undone < old_cut);
    target
        .play(&[
            Step::Revert { ordinal: undone },
            user("START-OVER from here."),
            answer(),
            answer(),
        ])
        .await;
    assert_clean(&target);
    let new_cut = cut(&host);
    assert!(
        (BORDER..undone).contains(&new_cut),
        "the cut moved from {old_cut} to {new_cut}, with the undo at {undone}"
    );
    // Every message after the cut is shown, and the head holds no summary of
    // an undone one.
    let shown: BTreeSet<u64> = items(&host.rendered())
        .iter()
        .map(|item| item.ordinal)
        .collect();
    for entry in host.entries().iter().skip(new_cut as usize) {
        assert!(
            shown.contains(&entry.ordinal) || entry.parts.is_empty(),
            "message {} is hidden",
            entry.ordinal
        );
    }
    let (m0, m1) = head_texts(&host);
    assert!(!format!("{m0}{m1}").contains("MANY-WORDS"));

    // An undo past the border leaves no summary that reaches it, so no view
    // may go out; the chat still takes turns under the one it has.
    let offered = target.provider().client.offered.lock().unwrap().clone();
    let version = host.applied_version();
    target
        .play(&[
            Step::Revert { ordinal: 2 },
            user("Once more from the start."),
            answer(),
            other_model("fifth-model"),
            answer(),
        ])
        .await;
    assert_clean(&target);
    assert_eq!(*target.provider().client.offered.lock().unwrap(), offered);
    assert_eq!(host.applied_version(), version);
    assert!(target.report.rides.iter().all(|ride| !ride.got_view));
}

/// After an undo of closed messages the summaries can still reach a message
/// before the border. No view may cut there, so none goes out.
#[tokio::test]
async fn closed_switch_undo_holds_a_cut_that_a_summary_offers_before_the_border() {
    let dir = scratch_for("undo-held");
    // No signatures here: this chat sends its oldest messages again under
    // the view it has, and a signed one would no longer fit.
    let plain = |harness: &str, session: &str| {
        let mut config = chat(harness, session);
        config.kind = Kind::OpenAi;
        config.rules = free();
        config
    };
    let mut source = start_full(plain(FIRST, "chat"), settings(), Some(dir.clone())).await;
    source
        .host()
        .set_responder(summarizer(Arc::new(AtomicU64::new(u64::MAX))));
    for prompt in ["The first file.", "The second file.", "The third file."] {
        source.play(&turn(prompt)).await;
    }
    source.play(&[answer(), answer()]).await;
    assert_clean(&source);
    let ranges = summary_ranges(&dir, &source.host().session());
    let [first, second, ..] = ranges[..] else {
        panic!("fewer than two summaries: {ranges:?}");
    };
    let border = second.1;
    assert!(border <= cut(source.host()), "{ranges:?}");
    let switch = Switch::new(
        "out",
        &source,
        plain(SECOND, "chat-moved"),
        border,
        translate::split_replies,
    );
    let moved = switch.run(&source.provider().module()).await;
    let mut target = switch.start(&source, &moved).await;
    let host = target.host().clone();
    let offered = target.provider().client.offered.lock().unwrap().clone();
    let version = host.applied_version();

    target
        .play(&[
            Step::Revert { ordinal: second.0 },
            user("START-OVER from here."),
            answer(),
            switch_model("head"),
            answer(),
            answer(),
        ])
        .await;
    assert_clean(&target);
    // The first summary is still there and ends before the border.
    assert_eq!(summary_ranges(&dir, &host.session()), [first]);
    assert!(first.1 < border);
    assert_eq!(*target.provider().client.offered.lock().unwrap(), offered);
    assert_eq!(host.applied_version(), version);
    assert!(target.report.rides.iter().all(|ride| !ride.got_view));
}

/// A copy of both stores as they are now.
fn copy_stores(from: &Path, name: &str) -> PathBuf {
    let to = scratch_for(name);
    for file in [CONTEXT_DB, "sessions.db"] {
        Connection::open(from.join(file))
            .unwrap()
            .execute("VACUUM INTO ?1", [to.join(file).to_string_lossy()])
            .unwrap();
    }
    to
}

#[tokio::test]
async fn closed_switch_repeats_answer_the_same_bytes_and_move_nothing_twice() {
    use harness_switch::{result_bytes, MOVE_CHECK, MOVE_RUN};

    let dir = scratch_for("repeats");
    let source = source_chat(&dir).await;
    let switch = Switch::new(
        "out",
        &source,
        chat(SECOND, "chat-moved"),
        BORDER,
        translate::split_replies,
    );
    // What an uninterrupted check and move answer, on a copy of the stores.
    let copy = copy_stores(&dir, "repeats-copy");
    let straight = InProcess::new_module(source.provider().client.clone(), settings(), Some(&copy));
    let expected = result_bytes(&switch.run(&straight).await);

    let untouched = rows(&dir);
    let checked = switch
        .call(&source.provider().module(), MOVE_CHECK)
        .await
        .unwrap();
    for id in ["out", "asked-again"] {
        let mut again = switch.clone();
        again.params["switch_id"] = json!(id);
        let repeat = again
            .call(&source.provider().module(), MOVE_CHECK)
            .await
            .unwrap();
        assert_eq!(result_bytes(&repeat), result_bytes(&checked), "{id}");
    }

    // The module stops between the check and the move.
    source.provider().restart();
    let module = source.provider().module();
    let refused = switch.call(&module, MOVE_RUN).await.unwrap_err();
    assert_eq!(refused.code, harness_switch::NOT_CHECKED);
    let repeat = switch.call(&module, MOVE_CHECK).await.unwrap();
    assert_eq!(result_bytes(&repeat), result_bytes(&checked));
    assert_eq!(rows(&dir), untouched, "a check wrote");

    // The move stops after the new chat's state is saved, before its last
    // commit.
    let conn = open_connection(&dir.join(CONTEXT_DB), Default::default()).unwrap();
    conn.execute_batch(
        "CREATE TRIGGER stop_before_the_end BEFORE INSERT ON schema_migrations_meta
         WHEN CASE WHEN json_valid(NEW.value) THEN json_extract(NEW.value,'$.state')='moved' END
         BEGIN SELECT RAISE(FAIL,'stopped'); END;",
    )
    .unwrap();
    let stopped = switch.call(&module, MOVE_RUN).await.unwrap_err();
    assert_eq!(stopped.code, harness_switch::MOVE_INCOMPLETE, "{stopped:?}");
    conn.execute_batch("DROP TRIGGER stop_before_the_end")
        .unwrap();
    source.provider().restart();
    let moved = switch
        .call(&source.provider().module(), MOVE_RUN)
        .await
        .unwrap();
    assert_eq!(result_bytes(&moved), expected);

    // The caller never got that answer: the same call again, then in a new
    // process, and once more.
    let finished = rows(&dir);
    for restart in [false, true, false] {
        if restart {
            source.provider().restart();
        }
        let repeat = switch
            .call(&source.provider().module(), MOVE_RUN)
            .await
            .unwrap();
        assert_eq!(result_bytes(&repeat), expected, "restart {restart}");
        assert_eq!(rows(&dir), finished, "a repeated move wrote");
    }
    // Every summary, note and search row is there once, as after the
    // uninterrupted move.
    let moved_rows = |dir: &Path| -> Vec<String> {
        rows(dir)
            .into_iter()
            .filter(|row| {
                [
                    "compartments:",
                    "message_fts_rowid_map:",
                    "message_history_source:",
                ]
                .iter()
                .any(|table| row.starts_with(table))
            })
            .collect()
    };
    assert_eq!(moved_rows(&dir), moved_rows(&copy));

    let mut target = switch.start(&source, &moved).await;
    target.play(&[user("On we go."), answer()]).await;
    assert_clean(&target);
}

/// What `context.states` says of each part of `host`'s chat, by message and
/// part: its state, its tokens now, and its size when it was dropped.
async fn marks(runner: &Runner<InProcess>) -> BTreeMap<(String, String), Value> {
    let module = runner.provider().module();
    module.flush_app_snapshots().await;
    let host = runner.host();
    let mids: Vec<String> = host
        .entries()
        .iter()
        .map(|entry| entry.mid.clone())
        .collect();
    let mut marks = BTreeMap::new();
    for page in mids.chunks(100) {
        let answer = module
            .app_request(
                "context.states",
                json!({"session": host.session(), "message_ids": page}),
            )
            .await
            .unwrap();
        for message in answer["messages"].as_array().unwrap() {
            let part_of = |row: &Value| {
                (
                    message["message_id"].as_str().unwrap().to_owned(),
                    row["part_ref"]["part_key"].as_str().unwrap().to_owned(),
                )
            };
            for item in message["items"].as_array().unwrap() {
                let mark = json!({
                    "kind": item["kind"],
                    "tool": item["tool"],
                    "state": item["state"],
                    "tokens": item["tokens"],
                });
                marks.insert(part_of(item), mark);
            }
            for dropped in message["dropped_parts"].as_array().unwrap() {
                marks.get_mut(&part_of(dropped)).unwrap()["size"] = dropped["size"].clone();
            }
        }
    }
    marks
}

#[tokio::test]
async fn closed_switch_app_marks_name_the_new_parts_with_the_same_sizes() {
    let dir = scratch_for("marks");
    let source = source_chat(&dir).await;
    let before = marks(&source).await;
    let switch = Switch::new(
        "out",
        &source,
        chat(SECOND, "chat-moved"),
        BORDER,
        translate::split_replies,
    );
    let moved = switch.run(&source.provider().module()).await;
    let target = switch.start(&source, &moved).await;
    let after = marks(&target).await;
    let new_cut = cut(target.host());
    let mut states = BTreeMap::<(String, String), usize>::new();
    for (old, (ordinal, mid, part)) in switch.moved_parts() {
        if ordinal <= new_cut {
            continue;
        }
        let (mut was, mut is) = (before[&old].clone(), after[&(mid, part)].clone());
        if was["kind"] == "reasoning" {
            // How many tokens thinking took comes from the usage of the
            // request that produced it, which only the old runner has. The
            // new chat's size is an estimate from the same bytes.
            for mark in [&mut was, &mut is] {
                if let Some(size) = mark.get_mut("size") {
                    size["tokens"] = Value::Null;
                }
            }
        }
        assert_eq!((&was["kind"], &was["tool"]), (&is["kind"], &is["tool"]));
        let state = |mark: &Value| mark["state"].as_str().unwrap().to_owned();
        if state(&was) == state(&is) {
            assert_eq!(was, is, "{old:?}");
        } else {
            // A drop that was waiting has landed. Thinking leaves with a
            // switch, because the provider's signature on it covers the
            // history before it, and the switch changed that.
            assert_eq!(state(&is), "dropped", "{old:?}: {was} became {is}");
            assert!(
                state(&was) == "stamped" || was["kind"] == "reasoning",
                "{old:?}: {was} became {is}"
            );
            assert!(is["size"].is_object(), "{is}");
        }
        *states.entry((state(&was), state(&is))).or_default() += 1;
    }
    let count = |was: &str, is: &str| {
        states
            .get(&(was.to_owned(), is.to_owned()))
            .copied()
            .unwrap_or(0)
    };
    assert_eq!(count("stamped", "dropped"), 2, "{states:?}");
    assert!(count("dropped", "dropped") >= 8, "{states:?}");
    assert!(count("live", "live") >= 20, "{states:?}");
}

#[tokio::test]
async fn closed_switch_refusals_reach_the_caller_and_the_chat_goes_on() {
    use harness_switch::{MOVE_CHECK, MOVE_RUN};

    let dir = scratch_for("refusals");
    let mut source = source_chat(&dir).await;
    let past_cut = cut(source.host()) + 1;
    type Break = fn(&mut Value);
    let cases: [(&str, u64, Break); 10] = [
        (move_list::LIST_VERSION_UNSUPPORTED, BORDER, |list| {
            list["list_version"] = json!(3);
        }),
        (move_list::LIST_UNREADABLE, BORDER, |list| {
            list["messages"][0]["note"] = json!("unknown");
        }),
        (move_list::SOURCE_INCOMPLETE, BORDER, |list| {
            let rows = list["messages"].as_array_mut().unwrap();
            rows.last_mut()
                .unwrap()
                .as_object_mut()
                .unwrap()
                .remove("source");
        }),
        // The part the applied view cleared is left out, so nothing says
        // what became of it.
        (move_list::SOURCE_INCOMPLETE, BORDER, |list| {
            for row in list["messages"].as_array_mut().unwrap() {
                if json!(row["entry"]).to_string().contains(GONE_TEXT) {
                    row["source"][0]["parts"].as_array_mut().unwrap().pop();
                }
            }
        }),
        (move_list::VIEW_MISMATCH, BORDER, |list| {
            list["view"]["checksum"] = json!("another");
        }),
        (move_list::BORDER_PAST_CUT, past_cut, |_| {}),
        (move_list::BORDER_MISMATCH, BORDER, |list| {
            list["sealed_through"]["mid"] = json!("another-message");
        }),
        (move_list::MESSAGE_ID_REPEATED, BORDER, |list| {
            list["messages"][0]["entry"]["mid"] = json!("msg00001");
        }),
        // A view may not edit a call that has no result yet.
        (move_list::FIRST_VIEW_INVALID, BORDER, |list| {
            for row in list["messages"].as_array_mut().unwrap() {
                for part in row["entry"]["parts"].as_array_mut().unwrap() {
                    if part["body"]["kind"] == "tool" || part["kind"] == "tool" {
                        let tool = if part["body"].is_object() {
                            &mut part["body"]
                        } else {
                            part
                        };
                        tool["status"] = json!("running");
                    }
                }
            }
        }),
        (move_list::FIRST_REQUEST_TOO_LARGE, BORDER, |list| {
            list["context_window"] = json!(1_500);
            list["output_reserve"] = json!(1_000);
        }),
    ];
    for (n, (code, border, change)) in cases.into_iter().enumerate() {
        let mut switch = Switch::new(
            &format!("refused-{n}-{code}"),
            &source,
            chat(SECOND, "chat-moved"),
            border,
            translate::split_replies,
        );
        let mut list = switch.list.clone();
        change(&mut list);
        switch.serve(source.provider(), list);
        let untouched = rows(&dir);
        match switch.call(&source.provider().module(), MOVE_CHECK).await {
            Err(refusal) => assert_eq!(refusal.code, code, "{refusal:?}"),
            Ok(answer) => {
                assert_eq!(answer["ok"], false, "{code}: {answer}");
                assert_eq!(
                    answer["obstacles"],
                    json!([{"code": code, "count": 1}]),
                    "{answer}"
                );
            }
        }
        assert_eq!(rows(&dir), untouched, "{code}: a refused check wrote");
        // Without a passed check the move does not start.
        let run = switch
            .call(&source.provider().module(), MOVE_RUN)
            .await
            .unwrap_err();
        assert_eq!(run.code, harness_switch::NOT_CHECKED);
        source.play(&[user("Go on."), answer()]).await;
        assert_clean(&source);
    }

    // The chat takes another view after a passed check: the move itself
    // refuses with the same code, and the chat still goes on.
    let switch = Switch::new(
        "late",
        &source,
        chat(SECOND, "chat-moved"),
        BORDER,
        translate::split_replies,
    );
    let checked = switch
        .call(&source.provider().module(), MOVE_CHECK)
        .await
        .unwrap();
    assert_eq!(checked["ok"], true, "{checked}");
    let version = source.host().applied_version();
    source
        .play(&[other_model("sixth-model"), answer(), answer()])
        .await;
    assert!(source.host().applied_version() > version);
    let refused = switch
        .call(&source.provider().module(), MOVE_RUN)
        .await
        .unwrap_err();
    assert_eq!(refused.code, move_list::VIEW_MISMATCH, "{refused:?}");
    source.play(&[user("Go on."), answer()]).await;
    assert_clean(&source);
}

/// The message ranges of `session`'s summaries, oldest first.
fn summary_ranges(dir: &Path, session: &SessionRef) -> Vec<(u64, u64)> {
    Connection::open(dir.join(CONTEXT_DB))
        .unwrap()
        .prepare(
            "SELECT start_message,end_message FROM compartments
              WHERE session_id=?1 AND harness=?2 ORDER BY sequence",
        )
        .unwrap()
        .query_map([&session.session, &session.harness], |row| {
            Ok((row.get::<_, i64>(0)? as u64, row.get::<_, i64>(1)? as u64))
        })
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

/// The first translator writes two short replies with a summary each into one
/// message, and the second one splits that message again. Both summaries then
/// cover first the one, then both messages.
#[tokio::test]
async fn closed_switch_summaries_on_the_same_messages_leave_the_chat_working() {
    let dir = scratch_for("shared-summaries");
    let (_source, _, mut target) = switched(&dir).await;
    let twice = |ranges: &[(u64, u64)]| -> (u64, u64) {
        let pair = ranges
            .windows(2)
            .find(|pair| pair[0] == pair[1])
            .unwrap_or_else(|| panic!("no two summaries share a range: {ranges:?}"));
        pair[0]
    };
    let there = twice(&summary_ranges(&dir, &target.host().session()));
    assert_eq!(there.0, there.1);
    target
        .play(&[user("On we go."), say("A new answer.", vec![])])
        .await;
    assert_clean(&target);
    let back = Switch::new(
        "back",
        &target,
        chat(FIRST, "chat-again"),
        BORDER,
        translate::join_replies,
    );
    let moved = back.run(&target.provider().module()).await;
    let mut home = back.start(&target, &moved).await;
    let host = home.host().clone();
    let shared = twice(&summary_ranges(&dir, &host.session()));
    assert_eq!(shared.0 + 1, shared.1);

    // The summarizer goes on after them.
    let (covered, old_cut) = (summarized(&dir, &host.session()), cut(&host));
    for prompt in ["More files.", "Even more files.", "The last files."] {
        home.play(&turn(prompt)).await;
    }
    home.play(&[answer(), answer()]).await;
    assert_clean(&home);
    assert!(
        summarized(&dir, &host.session()) > covered,
        "no new summary"
    );
    assert!(cut(&host) > old_cut, "no new cut");
    assert_eq!(twice(&summary_ranges(&dir, &host.session())), shared);

    // An undo of the second message takes both summaries that cover it.
    home.play(&[
        Step::Revert { ordinal: shared.1 },
        user("START-OVER from here."),
        answer(),
        answer(),
    ])
    .await;
    assert_clean(&home);
    let left = summary_ranges(&dir, &host.session());
    assert!(
        left.iter().all(|(_, end)| *end < shared.0),
        "{shared:?} was undone from {}: {left:?}",
        shared.1
    );
    assert!((BORDER..shared.0).contains(&cut(&host)));
}

/// An undo right before the switch: the applied view still edits a message
/// that is gone, and no newer view has gone out.
#[tokio::test]
async fn closed_switch_right_after_an_undo_leaves_out_the_edits_of_undone_messages() {
    let dir = scratch_for("undone-edit");
    let mut source = source_chat(&dir).await;
    let undone = source.host().entries().len() as u64 + 1;
    source
        .play(&[say(
            "Searching once more.",
            vec![ToolCall::ok(
                "grep",
                json!({"pattern": "late"}),
                "LATE-OUTPUT of a search.",
            )],
        )])
        .await;
    let late = tag_of(source.host(), "LATE-OUTPUT");
    source
        .play(&[
            reduce(&late.to_string()),
            shell(4_000),
            shell(4_000),
            shell(4_000),
            other_model("late-model"),
            answer(),
            Step::Revert { ordinal: undone },
        ])
        .await;
    assert_clean(&source);
    let gone = format!("msg{undone:05}");
    assert!(
        part_edits(&applied(source.host()))
            .iter()
            .any(|(mid, ..)| *mid == gone),
        "the applied view edits no undone message"
    );
    let before = items(&source.host().rendered());
    let covered = summarized(&dir, &source.host().session());
    let switch = Switch::new(
        "out",
        &source,
        chat(SECOND, "chat-moved"),
        BORDER,
        translate::split_replies,
    );
    let moved = switch.run(&source.provider().module()).await;
    let mut target = switch.start(&source, &moved).await;
    assert_same_contents(
        &expected_first(&before, covered, &BTreeSet::new()),
        &items(&target.host().rendered()),
    );
    target.play(&[user("On we go."), answer()]).await;
    assert_clean(&target);
}

/// The new harness joins the last message with a summary and the first one
/// without. The model keeps seeing the second one until a summarizer has read
/// it, through every rebuild in between, and never sees the first one again.
#[tokio::test]
async fn closed_switch_a_message_joined_across_the_last_summary_waits_for_the_next_one() {
    const WITH: &str = translate::JOINED;
    const WITHOUT: &str = "JOIN-B";
    let dir = scratch_for("joined");
    let mut source = source_chat(&dir).await;
    source
        .play(&[
            user("Three answers, please."),
            say(&format!("{WITH} has a summary."), vec![]),
            say(&format!("{WITHOUT} has none."), vec![]),
            say("The third answer.", vec![]),
        ])
        .await;
    let place = |host: &Host, words: &str| {
        host.entries()
            .iter()
            .find(|entry| json!(entry.parts).to_string().contains(words))
            .unwrap()
            .ordinal
    };
    let last = place(source.host(), WITH);
    source
        .host()
        .set_responder(summarizer(Arc::new(AtomicU64::new(last))));
    for prompt in ["More files.", "Even more files.", "The last files."] {
        source.play(&turn(prompt)).await;
    }
    source.play(&[answer(), answer()]).await;
    assert_clean(&source);
    assert_eq!(summarized(&dir, &source.host().session()), last);
    assert_eq!(cut(source.host()), last);

    let switch = Switch::new(
        "out",
        &source,
        chat(SECOND, "chat-moved"),
        BORDER,
        translate::join_marked,
    );
    let moved = switch.run(&source.provider().module()).await;
    let mut target = switch.start(&source, &moved).await;
    let joined = place(target.host(), WITH);
    assert_eq!(joined, place(target.host(), WITHOUT));
    let assert_waits = |target: &Runner<InProcess>, when: &str| {
        assert_eq!(cut(target.host()), joined - 1, "{when}");
        assert_eq!(
            summarized(&dir, &target.host().session()),
            joined - 1,
            "{when}"
        );
        let shown = as_json(&target.host().rendered());
        assert!(shown.contains(WITHOUT), "{when}: {WITHOUT} is gone");
        assert!(!shown.contains(WITH), "{when}: {WITH} came back");
    };
    assert_waits(&target, "first request");

    let read = Arc::new(Mutex::new(false));
    let seen = Arc::clone(&read);
    let write = summarizer(Arc::new(AtomicU64::new(joined + 1)));
    target
        .host()
        .set_responder(Arc::new(move |request, prompt: &str| {
            *seen.lock().unwrap() |= prompt.contains(WITHOUT);
            write(request, prompt)
        }));
    target.play(&[other_model("fourth-model"), answer()]).await;
    assert!(!*read.lock().unwrap());
    assert_waits(&target, "after a rebuild");

    for prompt in ["More files.", "Even more files.", "The last files."] {
        target.play(&turn(prompt)).await;
    }
    target.play(&[answer(), answer()]).await;
    assert_clean(&target);
    assert!(cut(target.host()) > joined);
    assert!(*read.lock().unwrap(), "no summarizer read {WITHOUT}");
}

/// The model asks to drop a call that is still running when the chat
/// switches. The drop waits in the new chat until the call has ended.
#[tokio::test]
async fn closed_switch_a_drop_of_a_running_call_waits_in_the_new_chat() {
    let dir = scratch_for("waiting-on");
    let mut source = source_chat(&dir).await;
    source
        .play(&[say(
            "Starting a long job.",
            vec![ToolCall {
                name: "bash".into(),
                input: json!({"command": "SLOW-JOB"}),
                output: String::new(),
                status: ToolStatus::Running,
                images: 0,
            }],
        )])
        .await;
    let slow = tag_of(source.host(), "SLOW-JOB");
    source.play(&[reduce(&slow.to_string())]).await;
    assert_clean(&source);

    let switch = Switch::new(
        "out",
        &source,
        chat(SECOND, "chat-moved"),
        BORDER,
        translate::split_replies,
    );
    let moved = switch.run(&source.provider().module()).await;
    source.provider().restart();
    let mut target = switch.start(&source, &moved).await;
    let host = target.host().clone();
    let shown = || {
        let request = items(&host.rendered());
        let item = request.into_iter().find(|item| item.tag == Some(slow));
        item.expect("the call is in the request").seen
    };
    assert!(shown().contains(" Running "), "{}", shown());

    let (key, call_id) = host
        .entries()
        .iter()
        .flat_map(|entry| entry.parts.iter().map(move |part| (entry, part)))
        .find_map(|(entry, part)| match &part.body {
            PartBody::Tool(tool) if part.tag == Some(slow) => {
                Some(((entry.mid.clone(), part.id.clone()), tool.call_id.clone()))
            }
            _ => None,
        })
        .unwrap();
    target
        .finish_call(&call_id, "SLOW-OUTPUT of the long job.")
        .await;
    target.provider().restart();
    // A rebuild leaves the newest three calls and the newest large results
    // alone, so enough of both follow.
    target
        .play(&[
            user("Is it done?"),
            shell(4_000),
            shell(16_000),
            say("It is done.", vec![]),
        ])
        .await;
    assert_clean(&target);
    assert!(shown().contains("SLOW-OUTPUT"), "{}", shown());

    assert_eq!(marks(&target).await[&key]["state"], "stamped");

    let before = host.applied_version();
    target.play(&[other_model("fourth-model"), answer()]).await;
    assert_clean(&target);
    assert!(host.applied_version() > before, "no rebuild");
    assert_eq!(marks(&target).await[&key]["state"], "dropped");
    assert!(shown().contains(&placeholder(slow)), "{}", shown());
    assert!(!shown().contains("SLOW-OUTPUT"), "{}", shown());
}

/// Which messages of `host`'s chat the apps' search finds for `words`, by
/// number and id.
async fn found(runner: &Runner<InProcess>, words: &str) -> Vec<(u64, String)> {
    let module = runner.provider().module();
    let session = runner.host().session();
    module.idle(&session).await.unwrap();
    let answer = module
        .app_request(
            "context.search",
            json!({"query": words, "scope": {"session": session}, "sources": ["message"]}),
        )
        .await
        .unwrap();
    answer["hits"]
        .as_array()
        .unwrap()
        .iter()
        .map(|hit| {
            (
                hit["ordinal"].as_u64().unwrap(),
                hit["message_id"].as_str().unwrap().to_owned(),
            )
        })
        .collect()
}

/// To the second harness, to a third and back to the first, with new messages
/// in each. What was said in any of them is found once in the last chat, at
/// the message that holds it now, and stays stored under the first name.
#[tokio::test]
async fn closed_switch_three_in_a_row_find_the_words_of_every_harness() {
    let dir = scratch_for("three");
    let source = source_chat(&dir).await;
    let first = source.host().session();
    let mut words = vec!["OLDEST-WORDS".to_owned(), KEPT_TEXT.to_owned()];
    let mut chats = vec![source];
    for (index, (harness, session, translate)) in [
        (
            SECOND,
            "chat-moved",
            translate::split_replies as fn(&[Entry], u64) -> Translated,
        ),
        ("third-harness", "chat-third", translate::join_replies),
        (FIRST, "chat-again", translate::split_replies),
    ]
    .into_iter()
    .enumerate()
    {
        let old = chats.last().unwrap();
        let border = if index == 0 { BORDER } else { cut(old.host()) };
        let switch = Switch::new(harness, old, chat(harness, session), border, translate);
        let moved = switch.run(&old.provider().module()).await;
        let mut new = switch.start(old, &moved).await;
        let said = format!("SAID-IN-NUMBER-{index}");
        new.play(&[user(&format!("{said} of the harnesses.")), answer()])
            .await;
        assert_clean(&new);
        words.push(said);
        for words in &words {
            let entries = new.host().entries();
            let holders: Vec<(u64, String)> = entries
                .iter()
                .filter(|entry| {
                    entry.parts.iter().any(|part| {
                        matches!(&part.body, PartBody::Text { text } if text.contains(words.as_str()))
                    })
                })
                .map(|entry| (entry.ordinal, entry.mid.clone()))
                .collect();
            assert_eq!(holders.len(), 1, "{words}");
            assert_eq!(found(&new, words).await, holders, "{harness}: {words}");
        }
        chats.push(new);
    }
    let conn = Connection::open(dir.join(CONTEXT_DB)).unwrap();
    let names: Vec<(String, String)> = conn
        .prepare("SELECT DISTINCT session_id,harness FROM message_history_source")
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(names, [(first.session, first.harness)]);
}
