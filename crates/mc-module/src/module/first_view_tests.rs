use super::*;
use crate::client::{Child, ClientError};
use crate::embedding::circuit_tests::without_auto_advance;
use cortexkit_role_compaction::{
    media::{MediaCount, MediaLimits},
    notice::Conditions,
    part::{Attachment, AttachmentItem, FileMedia, Part, PartBody, ToolPart, ToolStatus},
    read::{Cursor, Entry, Head, ReadPage, ReadRequest, Role, Select},
    rules::{EditCost, ProviderRules, SignedParts},
    setup::ModelRef,
    view::{
        AppliedViewAnswer, ApplyViewAnswer, ApplyViewRequest, Edit, EditOp, InsertAt,
        InsertedMessage,
    },
};
use cortexkit_role_llm_runner::{
    run::{RunResult, RunResultRequest},
    send::{SendReply, SendRequest},
};
use std::future::{poll_fn, Future};
use std::task::Poll;
use tokio::sync::{Notify, Semaphore};
use tokio::time::{advance, Instant};

#[derive(Default)]
struct Client {
    entries: Mutex<Vec<Entry>>,
    offered: Mutex<Vec<(SessionRef, View)>>,
    fork_source_reads: AtomicUsize,
    fork_source_unavailable: AtomicBool,
    /// Reads of the origin after which its last shared message is another one.
    fork_source_undone_after: AtomicUsize,
    refuse_views: AtomicUsize,
    hold_offer: Option<Hold>,
    hold_read: Option<Hold>,
    hold_media: Option<Hold>,
    fork_entry_reads: Option<Mutex<ForkEntryReads>>,
    fork_origin_view: Mutex<Option<View>>,
}

type ForkEntryReads = Vec<(&'static str, u64, usize)>;

struct Hold {
    started: Notify,
    release: Semaphore,
}

impl Hold {
    fn new() -> Self {
        Self {
            started: Notify::new(),
            release: Semaphore::new(0),
        }
    }

    async fn pass(&self) {
        self.started.notify_one();
        self.release.acquire().await.unwrap().forget();
    }
}

fn cursor(entry: &Entry) -> Cursor {
    Cursor::new(entry.ordinal, entry.mid.clone(), entry.digest.clone())
}

impl RunnerClient for Client {
    async fn read(&self, key: &SessionRef, request: ReadRequest) -> Result<ReadPage, ClientError> {
        if key.session == "fork-origin" {
            self.fork_source_reads.fetch_add(1, Ordering::Relaxed);
            if self.fork_source_unavailable.load(Ordering::Relaxed) {
                return Err(ClientError::refused("transient", "origin read busy"));
            }
        }
        if key.session == "first" {
            let hold = match request.select {
                Select::After { .. } => self.hold_read.as_ref(),
                Select::Mids { .. } => self.hold_media.as_ref(),
                _ => None,
            };
            if let Some(hold) = hold {
                hold.pass().await;
            }
        }
        let entries = self.entries.lock().unwrap();
        let mut head = Head::new();
        head.newest = entries.last().map(cursor);
        let start = match &request.select {
            Select::After { after_ordinal, .. } if self.fork_entry_reads.is_some() => {
                entries.partition_point(|entry| entry.ordinal <= after_ordinal.unwrap_or(0))
            }
            _ => 0,
        };
        let selected = entries[start..]
            .iter()
            .filter(|entry| match &request.select {
                Select::After { after_ordinal, .. } => entry.ordinal > after_ordinal.unwrap_or(0),
                Select::Mids { mids } => mids.contains(&entry.mid),
                _ => false,
            });
        let limit = match (&self.fork_entry_reads, &request.select) {
            (
                Some(_),
                Select::After {
                    limit: Some(limit), ..
                },
            ) => *limit as usize,
            _ => usize::MAX,
        };
        let mut selected: Vec<_> = selected.take(limit).cloned().collect();
        // The search index reads the whole chat on a thread of its own, at a
        // time of its own. These records are about the copy and Setup.
        let indexing = std::thread::current().name() == Some("mc-message-index");
        if let Some(reads) = self.fork_entry_reads.as_ref().filter(|_| !indexing) {
            let label = if key.session == "fork-origin" {
                "origin"
            } else {
                "fork"
            };
            reads.lock().unwrap().push((
                label,
                selected.first().map_or(0, |row| row.ordinal),
                selected.len(),
            ));
        }
        let undone = self.fork_source_undone_after.load(Ordering::Relaxed);
        if key.session == "fork-origin"
            && undone > 0
            && self.fork_source_reads.load(Ordering::Relaxed) > undone
        {
            for entry in selected.iter_mut().filter(|entry| entry.ordinal == 4) {
                entry.mid = "another-m4".into();
            }
        }
        Ok(ReadPage::new(selected, head))
    }

    async fn apply_view(
        &self,
        key: &SessionRef,
        request: ApplyViewRequest,
    ) -> Result<ApplyViewAnswer, ClientError> {
        self.offered
            .lock()
            .unwrap()
            .push((key.clone(), request.view));
        if key.session == "first" {
            if let Some(hold) = &self.hold_offer {
                hold.pass().await;
            }
        }
        if self
            .refuse_views
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |left| {
                left.checked_sub(1)
            })
            .is_ok()
        {
            return Ok(ApplyViewAnswer::Refused {
                refusal: cortexkit_role_compaction::view::ViewRefusal::UnsupportedEdit { index: 0 },
            });
        }
        Ok(ApplyViewAnswer::Accepted)
    }

    async fn applied_view(&self, key: &SessionRef) -> Result<AppliedViewAnswer, ClientError> {
        let mut answer = AppliedViewAnswer::new();
        if key.session == "fork-origin" {
            answer.view = self.fork_origin_view.lock().unwrap().clone();
        }
        Ok(answer)
    }

    async fn send(&self, _: &SessionRef, _: SendRequest) -> Result<SendReply, ClientError> {
        unreachable!("no handler in this fixture calls the model")
    }

    async fn send_child(&self, _: &Child, _: SendRequest) -> Result<SendReply, ClientError> {
        unreachable!("short transcripts do not need summaries")
    }

    async fn child_result(&self, _: &Child, _: RunResultRequest) -> Result<RunResult, ClientError> {
        unreachable!("short transcripts do not need summaries")
    }
}

#[tokio::test]
async fn fork_setup_reads_only_the_tail_after_the_copy_attests_the_100000_message_prefix() {
    let dir = tempfile::tempdir().unwrap();
    let entries: Vec<_> = (1..=100_000)
        .map(|i| {
            text(
                i,
                if i % 2 == 0 {
                    Role::Assistant
                } else {
                    Role::User
                },
            )
        })
        .collect();
    let shared = cursor(entries.last().unwrap());
    let db = ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap();
    let store = Store::open(&dir.path().join("sessions.db")).unwrap();
    let origin = SessionRef::new("runner", "mock", "fork-origin");
    store
        .save(&origin, &crate::store::Durable::default())
        .unwrap();
    db.with_connection(|conn| conn.execute_batch(
        "INSERT INTO compartments (session_id,harness,sequence,start_message,end_message,start_message_id,end_message_id,title,content,p1,created_at)
         VALUES ('fork-origin','mock',1,1,90000,'m1','m90000','Older','Earlier summary','Earlier summary',1),
                ('fork-origin','mock',2,90001,99995,'m90001','m99995','Newest','Copied summary','Copied summary',2);",
    )).unwrap();
    let client = Client {
        entries: Mutex::new(entries),
        fork_entry_reads: Some(Mutex::new(Vec::new())),
        ..Default::default()
    };
    let module = Module::new(client, Settings::default(), Some(db), Some(store));
    let f = Fixture { module, dir };
    let route = f.route("fork");
    let fork =
        cortexkit_role_compaction::setup::ForkedFrom::new("mock", "fork-origin", shared, "m100000");
    let reads = f.client().fork_entry_reads.as_ref().unwrap();
    let started = std::time::Instant::now();
    let saved = super::fork::copy(&f.module.inner, &route, &fork)
        .await
        .ok()
        .expect("copy the attested fork");
    let elapsed = started.elapsed();
    let copy = std::mem::take(&mut *reads.lock().unwrap());
    let count = |which| {
        copy.iter()
            .filter(|(label, _, _)| *label == which)
            .map(|(_, _, n)| n)
            .sum::<usize>()
    };
    assert_eq!(count("origin"), 100_002);
    assert_eq!(count("fork"), 100_000);
    println!(
        "fork copy: {} origin entries, {} fork entries, {} ms",
        count("origin"),
        count("fork"),
        elapsed.as_millis()
    );
    f.module
        .setup_ready(route.clone(), f.request())
        .await
        .unwrap();
    f.module.idle_foreground(&route.session).await.unwrap();
    let suffix = reads.lock().unwrap();
    assert!(!suffix.is_empty());
    assert!(
        suffix
            .iter()
            .all(|(label, first, len)| *label == "fork" && (*len == 0 || *first >= 99_995)),
        "{suffix:?}"
    );
    assert_eq!(saved.cut, Some(99_995));
    assert!(f.client().offered.lock().unwrap()[0]
        .1
        .edits
        .iter()
        .any(|edit| matches!(&edit.op,
        cortexkit_role_compaction::view::EditOp::Cut { through } if through == "m99995")));
}

impl Router for Client {
    async fn select(
        &self,
        _: cortexkit_role_routing::select::SelectRequest,
    ) -> Result<cortexkit_role_routing::select::SelectAnswer, crate::routing::RouteError> {
        Err(crate::routing::RouteError {
            code: "no_route".into(),
            message: "The test runner has no summary model.".into(),
            detail: None,
        })
    }

    async fn report(&self, _: cortexkit_role_routing::report::ReportRequest) {
        unreachable!()
    }
}

fn text(ordinal: u64, role: Role) -> Entry {
    let mid = format!("m{ordinal}");
    let part = Part::new(
        "p",
        PartBody::Text {
            text: format!("Message {ordinal}").into(),
        },
    )
    .with_tag(ordinal);
    Entry::new(ordinal, mid, role, ordinal, vec![part])
}

struct Fixture {
    module: Module<Client>,
    dir: tempfile::TempDir,
}

impl Fixture {
    fn new(client: Client, docs: bool) -> Self {
        let dir = tempfile::tempdir().unwrap();
        if docs {
            std::fs::write(
                dir.path().join("ARCHITECTURE.md"),
                "Cells run independently.",
            )
            .unwrap();
        }
        let module = Module::new(client, Settings::default(), None, None);
        Self { module, dir }
    }

    fn client(&self) -> &Client {
        self.module.inner.client.as_ref()
    }

    fn with_fork_source() -> (Self, SetupRequest) {
        let dir = tempfile::tempdir().unwrap();
        let entries = vec![
            text(1, Role::User),
            text(2, Role::Assistant),
            text(3, Role::User),
            text(4, Role::Assistant),
        ];
        let shared = cursor(&entries[3]);
        let client = Client {
            entries: Mutex::new(entries),
            ..Client::default()
        };
        let db = ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap();
        let store = Store::open(&dir.path().join("sessions.db")).unwrap();
        let origin = SessionRef::new("runner", "mock", "fork-origin");
        store
            .save(&origin, &crate::store::Durable::default())
            .unwrap();
        db.with_connection(|conn| conn.execute(
            "INSERT INTO compartments (session_id, harness, sequence, start_message, end_message, start_message_id, end_message_id, title, content, p1, created_at)
             VALUES ('fork-origin', 'mock', 1, 1, 2, 'm1', 'm2', 'title', 'summary text', 'summary text', 1)", [],
        )).unwrap();
        let module = Module::new(client, Settings::default(), Some(db), Some(store));
        let f = Self { module, dir };
        let mut setup = f.request();
        setup.forked_from = Some(cortexkit_role_compaction::setup::ForkedFrom::new(
            "mock",
            "fork-origin",
            shared,
            "m4",
        ));
        (f, setup)
    }

    fn route(&self, chat: &str) -> Route {
        Route {
            session: SessionRef::new("runner", "mock", chat),
            project: Some(crate::route::Project {
                id: "test-project".into(),
                root: self.dir.path().display().to_string(),
            }),
            workdir: None,
            agent_id: None,
            paying_agent: None,
            chat_scope: None,
        }
    }

    fn request(&self) -> SetupRequest {
        let mut request = SetupRequest::new(
            "head",
            ModelRef::new("test", "model"),
            100_000,
            1_000,
            ProviderRules::new(SignedParts::None, EditCost::Suffix),
            vec![],
            1,
        );
        request.newest = self.client().entries.lock().unwrap().last().map(cursor);
        request.view_in_setup = Some(true);
        request
    }
}

const SOURCE_DOCS: &str = "Source project uploads to warehouse-alpha.";
const SOURCE_MEMORY: &str = "Source project tests with cedar.";
const TARGET_DOCS: &str = "Destination project uploads to warehouse-beta.";
const TARGET_MEMORY: &str = "Destination project tests with willow.";

async fn fork_project_view(
    source: Option<&str>,
    project: Option<&str>,
) -> (View, View, Vec<String>, i64) {
    let (f, setup) = Fixture::with_fork_source();
    let origin = f.route("fork-origin");
    let mut target = f.route("fork");
    let folder = f.dir.path().join("checkout");
    std::fs::create_dir(&folder).unwrap();
    std::fs::write(folder.join("ARCHITECTURE.md"), TARGET_DOCS).unwrap();
    target.project = project.map(|id| crate::route::Project {
        id: id.into(),
        root: folder.display().to_string(),
    });
    let store = f.module.inner.store.as_ref().unwrap();
    let mut state = store.read_state(&origin.session).unwrap().unwrap();
    state.setup_scope = Some(crate::store::SetupScope {
        project: origin
            .project
            .clone()
            .filter(|own| source == Some(own.id.as_str())),
        ..Default::default()
    });
    state.cut = Some(2);
    store.save(&origin.session, &state).unwrap();

    let source = View::seal(2, vec![
        Edit::new(1, EditOp::Cut { through: "m2".into() }),
        Edit::new(2, EditOp::Insert {
            at: InsertAt::Start,
            message: InsertedMessage::new("mc-m0", Role::User, vec![format!("<project-docs>\n{SOURCE_DOCS}\n</project-docs>\n{SOURCE_MEMORY}\nsummary text")]),
        }),
        Edit::new(2, EditOp::Insert {
            at: InsertAt::Before("m3".into()),
            message: InsertedMessage::new("origin-note", Role::User, vec!["Source project inline note".into()]),
        }),
    ]);
    *f.client().fork_origin_view.lock().unwrap() = Some(source.clone());

    let db = f.module.inner.db.as_ref().unwrap();
    db.with_connection(|conn| {
        conn.execute("INSERT INTO memories(id, level, owner_id, category, origin_category, content, normalized_hash,
                       first_seen_at, created_at, updated_at, last_seen_at) VALUES
                      (1,'project','test-project','swe:project-rules','PROJECT_RULES',?1,'alpha',1,1,1,1),
                      (2,'project','other-project','swe:project-rules','PROJECT_RULES',?2,'beta',1,1,1,1)",
                      rusqlite::params![SOURCE_MEMORY, TARGET_MEMORY]).unwrap();
        conn.execute_batch("INSERT INTO notes(session_id,harness,type,project_path,content,anchor_ordinal,created_at,updated_at) VALUES
             ('fork-origin','mock','smart','test-project','Source project stored note',2,1,1),
             ('fork-origin','mock','session',NULL,'Shared conversation note',2,1,1),
             ('fork-origin','mock','session','test-project','Second conversation note',2,1,1);
             INSERT INTO compartment_chunk_embeddings(compartment_id,session_id,harness,project_path,start_ordinal,end_ordinal,chunk_hash,model_id,dims,vector,created_at)
              SELECT id, session_id, harness, 'test-project', 1, 2, 'shared', 'model', 1, zeroblob(4), 1 FROM compartments;").unwrap();
    });
    f.module.setup_ready(target.clone(), setup).await.unwrap();
    f.module.idle_foreground(&target.session).await.unwrap();
    let first = f
        .client()
        .offered
        .lock()
        .unwrap()
        .iter()
        .find(|(key, _)| *key == target.session)
        .unwrap()
        .1
        .clone();
    let (notes, embeddings) = db.with_connection(|conn| {
        let notes = conn
            .prepare(
                "SELECT content || ' (' || coalesce(project_path, 'no project') || ')'
                   FROM notes WHERE session_id='fork' AND harness='mock' ORDER BY id",
            )
            .unwrap()
            .query_map([], |row| row.get::<_, String>(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        let embeddings = conn
            .query_row(
                "SELECT count(*) FROM compartment_chunk_embeddings WHERE session_id='fork'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        (notes, embeddings)
    });
    assert!(
        first
            .edits
            .iter()
            .any(|edit| matches!(&edit.op, EditOp::Cut {through} if through == "m2")),
        "fork kept its copied history cut: {first:?}"
    );
    (source, first, notes, embeddings)
}

#[tokio::test]
async fn a_fork_in_another_project_rebuilds_its_head_without_the_origins_project_context() {
    let (_, first, notes, embeddings) =
        fork_project_view(Some("test-project"), Some("other-project")).await;
    let head = serde_json::to_string(&first.edits).unwrap();
    assert!(
        !head.contains("Source project"),
        "fork inherited foreign context: {head}"
    );
    assert!(head.contains(TARGET_DOCS), "{head}");
    assert!(head.contains(TARGET_MEMORY), "{head}");
    assert!(head.contains("summary text"), "{head}");
    assert_eq!(
        notes,
        [
            "Shared conversation note (no project)",
            "Second conversation note (no project)"
        ]
    );
    assert_eq!(embeddings, 0);
}

fn head_bytes(view: &View) -> Vec<u8> {
    let inserts: Vec<_> = view
        .edits
        .iter()
        .filter_map(|edit| matches!(&edit.op, EditOp::Insert { .. }).then_some(&edit.op))
        .collect();
    assert!(!inserts.is_empty());
    serde_json::to_vec(&inserts).unwrap()
}

#[tokio::test]
async fn a_fork_in_the_same_project_keeps_the_head_bytes_even_in_another_folder() {
    let (source, first, notes, embeddings) =
        fork_project_view(Some("test-project"), Some("test-project")).await;
    assert_eq!(head_bytes(&first), head_bytes(&source));
    assert_eq!(
        notes,
        [
            "Shared conversation note (no project)",
            "Second conversation note (test-project)"
        ]
    );
    assert_eq!(embeddings, 1);
}

#[tokio::test]
async fn a_fork_between_chats_without_a_project_keeps_the_head_bytes() {
    let (source, first, _, _) = fork_project_view(None, None).await;
    assert_eq!(head_bytes(&first), head_bytes(&source));
}

#[tokio::test]
async fn a_fork_without_a_project_keeps_shared_history_but_not_project_context() {
    let (_, first, notes, embeddings) = fork_project_view(Some("test-project"), None).await;
    let head = serde_json::to_string(&first.edits).unwrap();
    assert!(
        !head.contains("Source project"),
        "fork inherited foreign context: {head}"
    );
    assert!(!head.contains("Destination project"), "{head}");
    assert!(head.contains("summary text"), "{head}");
    assert_eq!(
        notes,
        [
            "Shared conversation note (no project)",
            "Second conversation note (no project)"
        ]
    );
    assert_eq!(embeddings, 0);
}

#[tokio::test(start_paused = true)]
async fn fork_transient_read_retries_without_another_setup_or_saving_first() {
    without_auto_advance("fork read timer", async {
        let (f, setup) = Fixture::with_fork_source();
        let route = f.route("fork");
        let store = f.module.inner.store.as_ref().unwrap();
        f.client()
            .fork_source_unavailable
            .store(true, Ordering::Relaxed);
        assert_eq!(
            f.module.setup_ready(route.clone(), setup).await.unwrap(),
            SetupAnswer::Ready
        );
        assert!(store.read_state(&route.session).unwrap().is_none());
        assert_eq!(f.client().fork_source_reads.load(Ordering::Relaxed), 1);
        f.client()
            .fork_source_unavailable
            .store(false, Ordering::Relaxed);
        advance(Duration::from_secs(2)).await;
        tokio::task::yield_now().await;
        f.module.idle_foreground(&route.session).await.unwrap();
        assert!(store.read_state(&route.session).unwrap().is_some());
        let views = f.client().offered.lock().unwrap();
        assert_eq!(views.len(), 1);
        assert_eq!(views[0].0, route.session);
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn an_origin_undone_while_its_rows_were_read_gives_the_fork_nothing() {
    without_auto_advance("fork undone", async {
        let (f, setup) = Fixture::with_fork_source();
        let route = f.route("fork");
        // The boundary, then the prefix; the third read is the second look.
        f.client()
            .fork_source_undone_after
            .store(2, Ordering::Relaxed);
        f.module.setup_ready(route.clone(), setup).await.unwrap();
        f.module.idle_foreground(&route.session).await.unwrap();
        assert_eq!(f.client().fork_source_reads.load(Ordering::Relaxed), 3);
        let db = f.module.inner.db.as_ref().unwrap();
        assert!(db.compartments("mock", "fork").unwrap().is_empty());
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn a_fork_whose_first_view_is_refused_goes_on_with_a_new_one() {
    without_auto_advance("fork refused", async {
        let (f, setup) = Fixture::with_fork_source();
        let route = f.route("fork");
        f.client().refuse_views.store(3, Ordering::Relaxed);
        f.module
            .setup_ready(route.clone(), setup.clone())
            .await
            .unwrap();
        f.module.idle_foreground(&route.session).await.unwrap();
        for seq in 1..=4 {
            let mut notice = NoticeRequest::new(
                seq,
                Conditions::new(
                    setup.model.clone(),
                    setup.context_window,
                    setup.output_reserve,
                    setup.rules.clone(),
                ),
            );
            notice.newest = setup.newest.clone();
            f.module.notice(&route.session, notice).unwrap();
            f.module.idle_foreground(&route.session).await.unwrap();
        }
        let state = f
            .module
            .inner
            .store
            .as_ref()
            .unwrap()
            .read_state(&route.session)
            .unwrap()
            .unwrap();
        assert!(state.prepared_view.is_none());
        let offered = f.client().offered.lock().unwrap();
        assert_eq!(offered.len(), 4, "three refused, one taken");
        assert!(offered[3].1.edits.iter().any(|edit| matches!(
            &edit.op,
            cortexkit_role_compaction::view::EditOp::Insert { message, .. }
                if format!("{message:?}").contains("summary text")
        )));
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn fork_does_not_copy_into_a_chat_with_its_own_rows() {
    without_auto_advance("fork with own rows", async {
        let (f, setup) = Fixture::with_fork_source();
        let route = f.route("fork");
        let db = f.module.inner.db.as_ref().unwrap();
        db.with_connection(|conn| conn.execute(
            "INSERT INTO compartments (session_id,harness,sequence,start_message,end_message,start_message_id,
                end_message_id,title,content,p1,created_at)
             VALUES ('fork','mock',9,1,2,'m1','m2','owned','destination summary','destination summary',1)", [],
        )).unwrap();
        let before = db.compartments("mock", "fork").unwrap();
        f.module.setup_ready(route.clone(), setup).await.unwrap();
        f.module.idle_foreground(&route.session).await.unwrap();
        let after = db.compartments("mock", "fork").unwrap();
        assert_eq!(after.iter().map(|row| (row.sequence, row.content.as_ref())).collect::<Vec<_>>(),
            before.iter().map(|row| (row.sequence, row.content.as_ref())).collect::<Vec<_>>());
        assert_eq!(f.client().fork_source_reads.load(Ordering::Relaxed), 0);
    }).await;
}

#[tokio::test(start_paused = true)]
async fn fork_waits_for_the_move_holding_its_origin() {
    without_auto_advance("fork origin held for move", async {
        let (f, setup) = Fixture::with_fork_source();
        let route = f.route("fork");
        let store = f.module.inner.store.as_ref().unwrap();
        let hold = f
            .module
            .journal()
            .hold_for_switch(
                &[("mock".into(), "fork-origin".into())],
                crate::agent_data::gate::SwitchKind::Run,
                &SessionRef::new("other-runner", "other-host", "origin-after-move"),
            )
            .unwrap();
        f.module.setup_ready(route.clone(), setup).await.unwrap();
        f.module.idle_foreground(&route.session).await.unwrap();
        assert!(store.read_state(&route.session).unwrap().is_none());
        assert_eq!(f.client().fork_source_reads.load(Ordering::Relaxed), 0);
        drop(hold);
        advance(Duration::from_secs(2)).await;
        tokio::task::yield_now().await;
        f.module.idle_foreground(&route.session).await.unwrap();
        assert!(store.read_state(&route.session).unwrap().is_some());
        assert_eq!(
            f.module
                .inner
                .db
                .as_ref()
                .unwrap()
                .compartments("mock", "fork")
                .unwrap()
                .len(),
            1
        );
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn fork_history_tools_wait_while_the_copy_is_pending() {
    without_auto_advance("fork tools while waiting", async {
        let (f, setup) = Fixture::with_fork_source();
        let route = f.route("fork");
        f.client().fork_source_unavailable.store(true, Ordering::Relaxed);
        f.module.setup_ready(route.clone(), setup).await.unwrap();
        for (name, args) in [
            ("ctx_expand", serde_json::json!({"tags": "1"})),
            ("ctx_note", serde_json::json!({})),
            ("ctx_reduce", serde_json::json!({"drop": "1"})),
            ("ctx_keep", serde_json::json!({"keep": "1"})),
        ] {
            let result = f.module.tool(&route, name, args).await;
            assert!(matches!(&result, Err(ModuleError::Tool(message)) if message.contains("can't read this session's history right now")), "{name}: {result:?}");
        }
    }).await;
}

#[tokio::test(start_paused = true)]
async fn fork_discards_a_first_view_that_is_still_refused_on_the_third_offer() {
    without_auto_advance("fork first view always refused", async {
        let (f, setup) = Fixture::with_fork_source();
        let route = f.route("fork");
        f.client().refuse_views.store(usize::MAX, Ordering::Relaxed);
        f.module
            .setup_ready(route.clone(), setup.clone())
            .await
            .unwrap();
        f.module.idle_foreground(&route.session).await.unwrap();
        let store = f.module.inner.store.as_ref().unwrap();
        assert_eq!(
            store
                .read_state(&route.session)
                .unwrap()
                .unwrap()
                .prepared_view
                .unwrap()
                .tries,
            1
        );
        for seq in 1..=2 {
            let mut notice = NoticeRequest::new(
                seq,
                Conditions::new(
                    setup.model.clone(),
                    setup.context_window,
                    setup.output_reserve,
                    setup.rules.clone(),
                ),
            );
            notice.newest = setup.newest.clone();
            f.module.notice(&route.session, notice).unwrap();
            f.module.idle_foreground(&route.session).await.unwrap();
        }
        assert!(f.client().offered.lock().unwrap().len() >= 3);
        assert!(
            store
                .read_state(&route.session)
                .unwrap()
                .unwrap()
                .prepared_view
                .is_none(),
            "a refusal on the third offer must release the fork-specific view"
        );
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn fork_final_mismatch_never_retries() {
    without_auto_advance("fork mismatch", async {
        let (f, mut setup) = Fixture::with_fork_source();
        let route = f.route("fork");
        setup.forked_from.as_mut().unwrap().origin_mid = "old-m4".into();
        f.module.setup_ready(route.clone(), setup).await.unwrap();
        f.module.idle_foreground(&route.session).await.unwrap();
        advance(Duration::from_secs(10)).await;
        assert_eq!(f.client().fork_source_reads.load(Ordering::Relaxed), 1);
        assert!(f
            .module
            .inner
            .db
            .as_ref()
            .unwrap()
            .compartments("mock", "fork")
            .unwrap()
            .is_empty());
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn fork_gives_up_on_transient_reads_after_one_hour() {
    without_auto_advance("fork deadline", async {
        let (f, setup) = Fixture::with_fork_source();
        let route = f.route("fork");
        let store = f.module.inner.store.as_ref().unwrap();
        f.client()
            .fork_source_unavailable
            .store(true, Ordering::Relaxed);
        f.module.setup_ready(route.clone(), setup).await.unwrap();
        assert!(store.read_state(&route.session).unwrap().is_none());
        advance(Duration::from_secs(3600)).await;
        tokio::task::yield_now().await;
        f.module.idle_foreground(&route.session).await.unwrap();
        assert!(store.read_state(&route.session).unwrap().is_some());
        assert_eq!(f.client().fork_source_reads.load(Ordering::Relaxed), 1);
    })
    .await;
}

#[tokio::test]
async fn setup_recovers_host_compaction_after_notice_answer_without_checkpoint() {
    let (f, mut request) = Fixture::with_fork_source();
    request.forked_from = None;
    let route = f.route("host-compacted");
    f.module
        .setup_ready(route.clone(), request.clone())
        .await
        .unwrap();
    f.module.idle_foreground(&route.session).await.unwrap();
    let before_checkpoint = f
        .module
        .inner
        .store
        .as_ref()
        .unwrap()
        .read_state(&route.session)
        .unwrap()
        .unwrap();
    assert!(before_checkpoint.wrapup_target.is_none());

    let (paused, release) = f.module.stop_worker_save(&route.session);
    let mut notice = NoticeRequest::new(
        1,
        Conditions::new(
            request.model.clone(),
            request.context_window,
            request.output_reserve,
            request.rules.clone(),
        ),
    );
    notice.newest = request.newest.clone();
    notice.host_compacted_through = request.newest.clone();
    assert_eq!(
        f.module.notice(&route.session, notice).unwrap(),
        NoticeAnswer::Received
    );
    paused.await.unwrap();
    assert_eq!(
        f.module
            .inner
            .store
            .as_ref()
            .unwrap()
            .read_state(&route.session)
            .unwrap(),
        Some(before_checkpoint)
    );

    // The restarted module sees exactly the last checkpoint, not the state
    // of the worker still paused after acknowledging the notice.
    let recovered = Module::new(
        Client {
            entries: Mutex::new(f.client().entries.lock().unwrap().clone()),
            ..Client::default()
        },
        Settings::default(),
        Some(ContextDb::create_for_tests(&f.dir.path().join("recovered.db")).unwrap()),
        Some(Store::open(&f.dir.path().join("sessions.db")).unwrap()),
    );
    request.host_compacted_through = request.newest.clone();
    recovered.setup_ready(route.clone(), request).await.unwrap();
    recovered.idle_foreground(&route.session).await.unwrap();
    let durable = recovered
        .inner
        .store
        .as_ref()
        .unwrap()
        .read_state(&route.session)
        .unwrap()
        .unwrap();
    assert_eq!(
        durable
            .wrapup_target
            .as_ref()
            .map(|target| (target.host, target.until)),
        Some((true, 5))
    );
    release.send(()).unwrap();
    f.module.idle_foreground(&route.session).await.unwrap();
}

/// Poll exactly once, without waiting or allowing the virtual clock to jump.
async fn pending<F: Future>(mut future: std::pin::Pin<&mut F>) {
    poll_fn(|cx| {
        assert!(future.as_mut().poll(cx).is_pending());
        Poll::Ready(())
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn first_view_in_setup_times_out_without_cancelling_the_offer_or_blocking_another_chat() {
    without_auto_advance("both Setup jobs", async {
        let f = Fixture::new(
            Client {
                entries: Mutex::new(vec![text(1, Role::User)]),
                hold_offer: Some(Hold::new()),
                ..Client::default()
            },
            true,
        );
        let route = f.route("first");
        let request = f.request();
        let start = Instant::now();
        let mut ready = std::pin::pin!(f.module.setup_ready(route.clone(), request.clone()));
        pending(ready.as_mut()).await;
        let hold = f.client().hold_offer.as_ref().unwrap();
        hold.started.notified().await;
        pending(ready.as_mut()).await;

        let sibling = f.route("sibling");
        assert_eq!(
            f.module
                .setup_ready(sibling.clone(), request.clone())
                .await
                .unwrap(),
            SetupAnswer::Ready
        );
        assert_eq!(start.elapsed(), Duration::ZERO);
        {
            let offered = f.client().offered.lock().unwrap();
            assert_eq!(offered.len(), 2);
            assert_eq!(offered[1].0, sibling.session);
        }

        advance(Duration::from_millis(1_199)).await;
        pending(ready.as_mut()).await;
        advance(Duration::from_millis(1)).await;
        assert_eq!(ready.await.unwrap(), SetupAnswer::Ready);
        assert_eq!(start.elapsed(), Duration::from_millis(1_200));

        let reply = text(2, Role::Assistant);
        f.client().entries.lock().unwrap().push(reply.clone());
        let mut notice = NoticeRequest::new(
            1,
            Conditions::new(
                request.model,
                request.context_window,
                request.output_reserve,
                request.rules,
            ),
        );
        notice.newest = Some(cursor(&reply));
        notice.entries = vec![reply];
        assert_eq!(
            f.module.notice(&route.session, notice).unwrap(),
            NoticeAnswer::Received
        );
        hold.release.add_permits(1);
        f.module.idle_foreground(&route.session).await.unwrap();
        let offered = f.client().offered.lock().unwrap();
        assert_eq!(
            offered
                .iter()
                .filter(|(key, _)| *key == route.session)
                .count(),
            1
        );
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn first_view_in_setup_releases_ready_after_reading_an_answered_chat_before_media_reads() {
    without_auto_advance("the transcript and trailing media reads", async {
        let tool = ToolPart::new(
            "call",
            "fetch",
            serde_json::json!({}),
            ToolStatus::Completed,
        )
        .with_output_bytes(12)
        .with_attachments(
            ["page-1", "page-2"]
                .into_iter()
                .map(|page| {
                    Attachment::new(
                        page,
                        AttachmentItem::File(FileMedia::inline("application/pdf", None)),
                    )
                })
                .collect(),
        );
        let reply = Entry::new(
            2,
            "reply",
            Role::Assistant,
            2,
            vec![Part::new("p", PartBody::Tool(tool)).with_tag(2)],
        );
        let f = Fixture::new(
            Client {
                entries: Mutex::new(vec![text(1, Role::User), reply]),
                hold_read: Some(Hold::new()),
                hold_media: Some(Hold::new()),
                ..Client::default()
            },
            true,
        );
        let route = f.route("first");
        let mut request = f.request();
        request.rules.media = Some(MediaLimits::new().with_count(MediaCount::new(1, None)));
        let start = Instant::now();
        let mut ready = std::pin::pin!(f.module.setup_ready(route.clone(), request));
        pending(ready.as_mut()).await;
        let read = f.client().hold_read.as_ref().unwrap();
        read.started.notified().await;
        pending(ready.as_mut()).await;
        read.release.add_permits(1);

        let media = f.client().hold_media.as_ref().unwrap();
        media.started.notified().await;
        assert_eq!(ready.await.unwrap(), SetupAnswer::Ready);
        assert_eq!(start.elapsed(), Duration::ZERO);
        assert!(f.client().offered.lock().unwrap().is_empty());
        media.release.add_permits(1);
        f.module.idle_foreground(&route.session).await.unwrap();
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn first_view_in_setup_has_nothing_to_offer_without_docs_memories_or_write_rights() {
    without_auto_advance("Setup without head sources", async {
        let f = Fixture::new(
            Client {
                entries: Mutex::new(vec![text(1, Role::User)]),
                ..Client::default()
            },
            false,
        );
        let start = Instant::now();
        let mut route = f.route("first");
        route.project = None;
        assert_eq!(
            f.module
                .setup_ready(route.clone(), f.request())
                .await
                .unwrap(),
            SetupAnswer::Ready
        );
        assert_eq!(start.elapsed(), Duration::ZERO);
        f.module.idle_foreground(&route.session).await.unwrap();
        assert!(f.client().offered.lock().unwrap().is_empty());
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn first_view_in_setup_after_a_missed_ready_reoffers_only_the_same_bytes() {
    without_auto_advance("repeated Setup", async {
        for applied in [false, true] {
            let f = Fixture::new(
                Client {
                    entries: Mutex::new(vec![text(1, Role::User)]),
                    ..Client::default()
                },
                true,
            );
            let route = f.route("first");
            let mut request = f.request();
            f.module
                .setup_ready(route.clone(), request.clone())
                .await
                .unwrap();
            let view = f.client().offered.lock().unwrap()[0].1.clone();
            std::fs::write(
                f.dir.path().join("ARCHITECTURE.md"),
                "Cells share their work now.",
            )
            .unwrap();

            request.applied_view = applied.then(|| view.applied());
            assert!(f
                .module
                .queue_setup(route.clone(), request)
                .unwrap()
                .wait
                .is_none());
            f.module.idle_foreground(&route.session).await.unwrap();
            let offered = f.client().offered.lock().unwrap();
            assert_eq!(offered.len(), if applied { 1 } else { 2 });
            assert_eq!(
                serde_json::to_vec(&offered.last().unwrap().1).unwrap(),
                serde_json::to_vec(&view).unwrap()
            );
        }
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn first_view_in_setup_does_not_wait_without_the_flag_or_after_the_chat_is_dropped() {
    without_auto_advance("drop during Setup", async {
        let f = Fixture::new(
            Client {
                entries: Mutex::new(vec![text(1, Role::User)]),
                hold_read: Some(Hold::new()),
                ..Client::default()
            },
            true,
        );
        let route = f.route("first");
        let request = f.request();
        let mut without_flag = request.clone();
        without_flag.view_in_setup = None;
        assert!(f
            .module
            .queue_setup(route.clone(), without_flag)
            .unwrap()
            .wait
            .is_none());
        let mut worker = request.clone();
        worker.preset = "worker".into();
        assert!(f
            .module
            .queue_setup(f.route("worker"), worker)
            .unwrap()
            .wait
            .is_none());

        let wait = f
            .module
            .queue_setup(route.clone(), request)
            .unwrap()
            .wait
            .unwrap();
        let mut ready = std::pin::pin!(wait.ready());
        pending(ready.as_mut()).await;
        let hold = f.client().hold_read.as_ref().unwrap();
        hold.started.notified().await;
        let start = Instant::now();
        {
            let mut setups = f.module.inner.set_up.lock().unwrap();
            f.module
                .drop_session_locked(&mut setups, &route.session, SessionDrop::Retired);
        }
        ready.await;
        assert_eq!(start.elapsed(), Duration::ZERO);
        hold.release.add_permits(3);
    })
    .await;
}

/// A timing sample, not a latency assertion. Only the Setup-to-ready interval
/// is measured; each sample uses a distinct chat against the same seeded DB.
#[tokio::test]
#[ignore = "manual first-view timing on an isolated store"]
async fn first_view_in_setup_timing_sample() {
    let f = Fixture::new(Client::default(), false);
    let source = f.dir.path().join("seed.db");
    let copy = f.dir.path().join("context.db");
    let db = ContextDb::create_for_tests(&source).unwrap();
    db.with_connection(|conn| -> rusqlite::Result<()> {
        conn.execute_batch(
            "BEGIN;
             WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<5000)
             INSERT INTO memories (id, level, owner_id, category, origin_category, content,
                 normalized_hash, importance, first_seen_at, created_at, updated_at, last_seen_at)
             SELECT i, 'project', 'test-project', 'swe:project-rules', 'PROJECT_RULES',
                 'Invented entry ' || i || ': check the staging build before shipping.',
                 'timing-hash-' || i, 80, 1, 1, 1, 1 FROM n;
             COMMIT;",
        )?;
        conn.execute("VACUUM INTO ?1", [copy.to_str().unwrap()])?;
        Ok(())
    })
    .unwrap();
    let module = Module::new(
        Client::default(),
        Settings::default(),
        Some(ContextDb::open(&copy).unwrap()),
        Some(Store::open(&f.dir.path().join("sessions.db")).unwrap()),
    );
    let client = module.inner.client.as_ref();
    for (case, len) in [("new-chat", 1), ("answered-200", 200)] {
        *client.entries.lock().unwrap() = (1..=len)
            .map(|ordinal| {
                text(
                    ordinal,
                    if ordinal % 2 == 0 {
                        Role::Assistant
                    } else {
                        Role::User
                    },
                )
            })
            .collect();
        let mut samples = Vec::new();
        for i in 0..20 {
            let route = f.route(&format!("{case}-{i}"));
            let mut request = f.request();
            request.newest = client.entries.lock().unwrap().last().map(cursor);
            let start = std::time::Instant::now();
            let ready = module.setup_ready(route.clone(), request).await.unwrap();
            samples.push(start.elapsed().as_secs_f64() * 1_000.0);
            assert_eq!(ready, SetupAnswer::Ready);
            {
                let offered = client.offered.lock().unwrap();
                if len == 1 {
                    let (key, view) = offered.last().unwrap();
                    assert_eq!(*key, route.session);
                    assert!(serde_json::to_string(view)
                        .unwrap()
                        .contains("Invented entry"));
                } else {
                    assert!(offered.iter().all(|(key, _)| *key != route.session));
                }
            }
            module.idle_foreground(&route.session).await.unwrap();
        }
        samples.sort_by(f64::total_cmp);
        println!(
            "first-view Setup {case}: n={}, median={:.3} ms, worst={:.3} ms; sorted={samples:?}",
            samples.len(),
            (samples[9] + samples[10]) / 2.0,
            samples[19]
        );
    }
}
