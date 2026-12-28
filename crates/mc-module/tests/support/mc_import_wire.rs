//! Legacy import requests through a real daemon using disposable stores.

use super::*;

use mc_module::import::{IMPORT_CHECK, IMPORT_PROJECT, IMPORT_PROJECTS, IMPORT_RUN, IMPORT_SCAN};
use rusqlite::Connection;

const OLD_PI: &str = "b41066f2-a457-4af0-b448-84966ac0baeb";
const OLD_SETUP_CHAT: &str = "legacy-mock-setup";
const PROJECT: &str = "pj-wire-import";

struct ImportStores {
    root: Arc<Root>,
    old: PathBuf,
    project: PathBuf,
    _writer: Connection,
    hashes: [[u8; 32]; 2],
}

impl ImportStores {
    fn new() -> Self {
        let root = Arc::new(Root(std::env::temp_dir().join(format!(
            "mc-wire-import-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ))));
        for dir in [
            "data/cortexkit/magic-context",
            "config/cortexkit",
            "runtime",
            "state",
            "project",
        ] {
            std::fs::create_dir_all(root.0.join(dir)).unwrap();
        }
        let old = root.0.join("data/cortexkit/magic-context/context.db");
        let project = root.0.join("project").canonicalize().unwrap();
        let writer = Connection::open(&old).unwrap();
        writer
            .execute_batch("PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0")
            .unwrap();
        writer
            .execute_batch(
                &include_str!("../../testdata/context-schema.sql").replace(":applied_at", "0"),
            )
            .unwrap();
        writer
            .execute(
                "INSERT INTO tags(harness,session_id,tag_number,type,message_id,status,drop_mode)
            VALUES ('pi',?1,2,'message','00000001:p0','dropped','full')",
                [OLD_PI],
            )
            .unwrap();
        writer.execute(
            "INSERT INTO compartments(session_id,harness,sequence,start_message,end_message,start_message_id,end_message_id,title,content,p1,created_at)
             VALUES (?1,'opencode2',1,1,1,'msg00001','msg00001','Imported history','Original history bytes','Original history bytes',1)",
            [OLD_SETUP_CHAT],
        ).unwrap();
        let key = format!("{:x}", md5::compute(project.to_str().unwrap()));
        writer.execute("INSERT INTO memories(project_path,category,content,normalized_hash,first_seen_at,created_at,updated_at,last_seen_at)
            VALUES (?1,'CONSTRAINTS','Keep the wire fixture read-only.','legacy fixture',1,1,1,1)", [format!("dir:{}", &key[..12])]).unwrap();
        writer.execute_batch("BEGIN IMMEDIATE").unwrap();
        writer
            .execute(
                "INSERT INTO tags(harness,session_id,tag_number,type,message_id)
            VALUES ('pi',?1,99,'message','not-committed')",
                [OLD_PI],
            )
            .unwrap();
        let hashes = source_hashes(&old);
        Self {
            root,
            old,
            project,
            _writer: writer,
            hashes,
        }
    }

    async fn start(&self, runner_modules: Value) -> Machine {
        let dir = &self.root.0;
        let connection = dir.join("runtime/subc-connection.json");
        let provider = ckdev_binary(env!("CARGO_BIN_EXE_ck-mc"));
        let mut modules = runner_modules.as_object().unwrap().clone();
        modules.insert(PROVIDER.into(), json!({"program": provider, "args": ["--subc", connection], "enabled": true, "reserved": true}));
        for name in ["prefrontal", "basal"] {
            modules.insert(name.into(), stand_in_entry(&connection));
        }
        std::fs::write(
            dir.join("config/cortexkit/subc.jsonc"),
            json!({"version":1,"storage":{"backend":"sqlite","data_home":dir.join("data")},"modules":modules}).to_string(),
        )
        .unwrap();
        let ready: Vec<_> = modules.keys().map(String::as_str).collect();
        let daemon = ckdev_binary(required_binary(if modules.contains_key("broca") {
            "MC_TEST_BROCA_DAEMON_BIN"
        } else {
            "MC_TEST_CK_SUBC_BIN"
        }));
        Machine::launch(self.root.clone(), connection, &daemon, &ready).await
    }

    fn unchanged(&self) {
        assert_eq!(
            source_hashes(&self.old),
            self.hashes,
            "a request changed the 0.49 store or WAL"
        );
    }

    fn check(&self) -> Value {
        json!({"import_id":"wire-run", "project_id":PROJECT, "agent_id":"wire-agent", "source":{"harness":"pi","session":OLD_PI}})
    }

    fn project(&self) -> Value {
        json!({"import_id":"wire-project", "project_id":PROJECT, "folders":[self.project]})
    }
}

fn source_hashes(path: &Path) -> [[u8; 32]; 2] {
    [path.to_path_buf(), path.with_file_name("context.db-wal")]
        .map(|path| Sha256::digest(std::fs::read(path).unwrap()).into())
}

fn import_target() -> RouteTarget {
    RouteTarget::InternalService {
        module_id: PROVIDER.into(),
        service_id: mc_module::import::SERVICE_ID.into(),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs the daemon binary; run through scripts/wire-gate.sh"]
async fn import_admission_and_store_split_over_the_real_wire() {
    let stores = ImportStores::new();
    let machine = stores.start(json!({})).await;
    let consumer = machine.consumer().await;
    let call = |harness: &str, method: &str, params: &Value| {
        consumer.call(
            import_target(),
            BindIdentity::new(harness, "legacy-import"),
            wire::encode(method, params),
            CallOptions {
                timeout: START_TIMEOUT,
                ..CallOptions::default()
            },
        )
    };
    let unstamped = call("wire-unstamped", IMPORT_SCAN, &json!({}))
        .await
        .unwrap_err();
    assert_eq!(
        unstamped
            .route_open_refusal()
            .map(|error| error.code.as_str()),
        Some("caller_forbidden")
    );
    let unrelated = machine.drive("basal", IMPORT_SCAN, &json!({})).await;
    assert_eq!(unrelated["bind_refused"]["code"], "caller_forbidden");
    stores.unchanged();

    let desktop = super::super::OPERATOR_APP_HARNESS;
    let scan: Value =
        serde_json::from_slice(&call(desktop, IMPORT_SCAN, &json!({})).await.unwrap()).unwrap();
    assert_eq!(
        scan["result"]["store"],
        json!({"state":"plugin","schema":105})
    );
    assert_eq!(
        scan["result"]["listings"],
        json!({"thalamus":"unavailable","model_runner":"unavailable",
            "harnesses":{"opencode2":"unavailable","pi":"unavailable","oh-my-pi":"unavailable"}})
    );
    stores.unchanged();
    // Without a listing no chat names a folder, so the memory stands apart.
    let projects: Value =
        serde_json::from_slice(&call(desktop, IMPORT_PROJECTS, &json!({})).await.unwrap()).unwrap();
    let folder_key = {
        let hash = format!("{:x}", md5::compute(stores.project.to_str().unwrap()));
        format!("dir:{}", &hash[..12])
    };
    assert_eq!(
        projects["result"],
        json!({"store":scan["result"]["store"], "listings":{"thalamus":"unavailable","model_runner":"unavailable"},
            "projects":[], "projects_without_folder":[{
                "id":folder_key, "folders":[], "memories":1, "notes":0, "last_used_ms":0
            }], "without_folder":{"memories":1,"notes":0}})
    );
    stores.unchanged();

    let mut run = stores.check();
    run["destination"] = json!({"runner":"thalamus-harness","harness":"pi","session":"not-installed","session_ref":"opaque"});
    run["list"] = json!({"served_by":"destination","id":"imp_missing","messages":0,"bytes":0,"sha256":"0".repeat(64)});
    run["floor"] = 2.into();
    for (method, params) in [
        (IMPORT_CHECK, stores.check()),
        (IMPORT_PROJECT, stores.project()),
        (IMPORT_RUN, run.clone()),
    ] {
        let error = call(desktop, method, &params).await.unwrap_err();
        assert_eq!(
            error.established_refusal().map(|body| body.code.as_str()),
            Some("not_permitted"),
            "{method}: {error:?}"
        );
        stores.unchanged();
    }
    let same_scan = machine.settle(IMPORT_SCAN, &json!({})).await;
    assert_eq!(serde_json::from_str::<Value>(&same_scan).unwrap(), scan);
    let checked = machine.settle(IMPORT_CHECK, &stores.check()).await;
    assert_eq!(
        serde_json::from_str::<Value>(&checked).unwrap()["result"]["floor"],
        2
    );
    stores.unchanged();
    let copied = machine.settle(IMPORT_PROJECT, &stores.project()).await;
    assert_eq!(
        serde_json::from_str::<Value>(&copied).unwrap()["result"]["done"]["memories"],
        1
    );
    assert_eq!(
        machine.settle(IMPORT_PROJECT, &stores.project()).await,
        copied
    );
    stores.unchanged();

    // This test runs without real listing providers. It proves transport and
    // the split-store guard, not a successful installed-chat run.
    let absent = machine.drive("prefrontal", IMPORT_RUN, &run).await;
    assert_eq!(absent["refused"]["code"], "list_unreadable", "{absent}");
    stores.unchanged();
    let module = stores.old.with_file_name("mc.db");
    let db =
        Connection::open_with_flags(module, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    let imported: String = db
        .query_row(
            "SELECT content FROM memories WHERE owner_id=?1",
            [PROJECT],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(imported, "Keep the wire fixture read-only.");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs the daemon and mock runner binaries; run through scripts/wire-gate.sh"]
async fn first_setup_serves_the_imported_view_on_the_real_module_with_a_mock_runner() {
    use cortexkit_role_compaction::{read::Role, setup::SetupRequest, view::View};
    use mc_module::{
        agent_data::Journal,
        context_db::ContextDb,
        import::{
            list::{ImportList, ListNewest},
            run::{RunEngine, RunList},
            view,
            wire::{Reply, RunParams, RunReply, WorkReply},
        },
        pass::Settings,
        route::{Project, Route},
        store::Store,
    };

    let stores = ImportStores::new();
    let db = Arc::new(ContextDb::create_for_tests(&stores.old.with_file_name("mc.db")).unwrap());
    let engine = Arc::new(RunEngine {
        old_store_path: stores.old.clone(),
        module: db.clone(),
        session_store: stores.old.with_file_name("sessions.db"),
        journal: Arc::new(Journal::in_memory()),
        copies: Default::default(),
    });
    drop(Store::open(&engine.session_store).unwrap());
    let mut config = super::super::config("head");
    config.project = Some(mc_mock_runner::runner::Project {
        id: PROJECT.into(),
        root: stores.project.display().to_string(),
    });
    let route = Route {
        session: config.session.clone(),
        project: Some(Project {
            id: PROJECT.into(),
            root: stores.project.display().to_string(),
        }),
        workdir: None,
        paying_agent: None,
        chat_scope: None,
        agent_id: Some("mock-import-agent".into()),
    };
    let request: RunParams = serde_json::from_value(json!({
        "import_id":"mock-setup", "project_id":PROJECT, "agent_id":"mock-import-agent", "floor": 0,
        "source":{"harness":"opencode2","session":OLD_SETUP_CHAT},
        "destination":{"harness":config.session.harness,"runner":config.session.runner,"session":config.session.session,"session_ref":"opaque"},
        "list":{"served_by":"destination","id":"fixture-list","messages":2,"bytes":0,"sha256":"0".repeat(64)}
    })).unwrap();
    let messages = serde_json::from_value(json!([
        {"mid":"msg00001","entry":1,"parts":[{"part":"text","kind":"text"}]},
        {"mid":"msg00002","entry":2,"parts":[{"part":"text","kind":"text"}],"numbers":[{"part":0,"number":1}]}
    ])).unwrap();
    let setup = SetupRequest::new(
        "head",
        config.model.clone(),
        config.context_window,
        config.output_reserve,
        config.rules.clone(),
        vec![],
        1,
    );
    let bytes = engine
        .run(
            request,
            "fixture-import-digest".into(),
            || async {
                Ok(RunList {
                    list: ImportList {
                        messages,
                        tag_floor: Some(0),
                        newest: Some(ListNewest {
                            ordinal: 2,
                            mid: "msg00002".into(),
                            digest: None,
                        }),
                    },
                    opencode_db: None,
                })
            },
            move |input| view::build(db, &Settings::default().into(), &route, &setup, input),
        )
        .await
        .unwrap();
    let Reply {
        result: WorkReply::Done { done },
    } = serde_json::from_slice::<Reply<RunReply>>(&bytes).unwrap()
    else {
        panic!("the fixture import did not finish")
    };
    assert_eq!(
        done.view.checksum,
        View::seal(done.view.version, done.view.edits.clone()).checksum
    );
    assert!(done.view.edits.iter().any(|edit| matches!(&edit.op,
        cortexkit_role_compaction::view::EditOp::Cut { through } if through == "msg00001")));
    let version = done.view.version;
    let key = config.session.clone();
    config.tag_checkpoint = done.tag_checkpoint;
    config.moved_in = Some(mc_mock_runner::runner::MovedIn {
        messages: vec![
            (Role::User, "Covered input".into()),
            (Role::User, "Uncovered tail".into()),
        ],
        view: done.view,
    });
    let sessions = engine.session_store.clone();
    drop(engine);
    let stack = super::super::start_stack_with(
        Path::new(env!("CARGO_BIN_EXE_ck-mc")),
        Some(&stores.root.0.join("data")),
        Some(&stores.project),
        true,
    );
    let report = super::super::play(
        &stack,
        &mc_mock_runner::subc::PlayRequest {
            config,
            steps: vec![super::super::answer()],
        },
    )
    .await;
    assert!(report.call_errors.is_empty(), "{:?}", report.call_errors);
    assert!(
        report.view_refusals.is_empty(),
        "{:?}",
        report.view_refusals
    );
    assert_eq!(report.requests.first().unwrap().view, Some(version));
    assert_eq!(report.observations.unwrap().setups.len(), 1);
    // Setup works behind the wire answer, so wait for the module to save
    // its adoption of the exact view the mock served on its first request.
    let store = Store::open(&sessions).unwrap();
    let deadline = Instant::now() + START_TIMEOUT;
    while store.read_state(&key).unwrap().unwrap().newest_applied < version {
        assert!(
            Instant::now() < deadline,
            "the first Setup did not adopt the imported view"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    stores.unchanged();
}

const OLD_OMP: &str = "00000000-0000-4000-8000-000000000065";

fn journal(folder: &Path, id: &str, path: &Path) {
    let timestamp = "2026-01-01T00:00:00.000Z";
    let rows = [
        json!({"type":"session", "version":3, "id":id, "timestamp":timestamp, "cwd":folder}),
        json!({"type":"message", "id":"00000001", "parentId":null, "timestamp":timestamp,
            "message":{"role":"user","content":[{"type":"text","text":"Keep the first message."}],"timestamp":1767225600000u64}}),
        json!({"type":"message", "id":"00000002", "parentId":"00000001", "timestamp":timestamp,
            "message":{"role":"user","content":[{"type":"text","text":"Keep the second message."}],"timestamp":1767225601000u64}}),
    ];
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(
        path,
        rows.iter()
            .map(|row| format!("{row}\n"))
            .collect::<String>(),
    )
    .unwrap();
}

fn run_params(source: Value, destination: Value, mut list: Value, floor: u64) -> Value {
    list["served_by"] = "destination".into();
    json!({"import_id":"real-runner-import", "source":source, "destination":destination,
        "project_id":PROJECT, "agent_id":"wire-agent", "floor":floor, "list":list})
}

fn runner_reply(answer: &Value) -> Value {
    let bytes = answer["reply"]
        .as_str()
        .unwrap_or_else(|| panic!("runner did not answer: {answer}"));
    serde_json::from_str::<Value>(bytes).unwrap()["result"].clone()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs real Thalamus and its pinned companion assets; run through scripts/wire-gate.sh"]
async fn import_list_pages_from_real_thalamus() {
    let list_version =
        std::env::var("MC_TEST_THALAMUS_LIST_VERSION").unwrap_or_else(|_| "v1".into());
    // Accept the selector spelled as `2.1`/`2.2` as well as the `v`-prefixed
    // forms, so any of them invokes the v2.1-or-later path. The v2.2 Pi
    // samples keep the same harness and tag-floor shape as v2.1 for this
    // two-message journal, so the recorded-list expectations are unchanged.
    assert!(
        matches!(
            list_version.as_str(),
            "v1" | "v2.1" | "2.1" | "v2.2" | "2.2"
        ),
        "unknown Thalamus list version: {list_version}"
    );
    let stores = ImportStores::new();
    let root = &stores.root.0;
    let companions = PathBuf::from(std::env::var_os("MC_TEST_THALAMUS_COMPANIONS").unwrap());
    let pi_home = root.join("pi-agent");
    journal(
        &stores.project,
        OLD_PI,
        &pi_home.join("sessions/demo/source.jsonl"),
    );
    for subdir in ["cache", "tmp", "home", "data/opencode"] {
        std::fs::create_dir_all(root.join(subdir)).unwrap();
    }
    let node = companions.join("hosts/node/bin");
    let harness_config = root.join("thalamus.json");
    std::fs::write(&harness_config, json!({"format": 2,
        "pi":{"hosted_heads":{"pi":companions.join("hosts/pi/node_modules/.bin/pi"), "node":node}},
        "opencode2":{"executable":companions.join("hosts/opencode/opencode"),"plugin":companions.join("hosts/opencode2-plugin/thalamus")}
    }).to_string()).unwrap();
    let machine = stores.start(json!({
        "thalamus-harness":{"program":ckdev_binary(required_binary("MC_TEST_THALAMUS_BIN")), "reserved":true,
            "enabled":true,"registration_channel":true,"args":[],"env":{
                "PATH":format!("{}:/usr/bin:/bin", node.display()), "HOME":root.join("home"),
                "XDG_CONFIG_HOME":root.join("config"),"XDG_RUNTIME_DIR":root.join("runtime"),"XDG_DATA_HOME":root.join("data"),
                "XDG_CACHE_HOME":root.join("cache"),"XDG_STATE_HOME":root.join("state"),"TMPDIR":root.join("tmp"),
                "PI_CODING_AGENT_DIR":pi_home,"THALAMUS_HARNESS_CONFIG":harness_config,
                "OPENCODE_DB":root.join("data/opencode/opencode.db"),"MAGIC_CONTEXT_STORAGE_DIR":root.join("data/cortexkit/magic-context")
            }},
        "claustrum":{"program":companions.join("bin/ckdev-harness-native-fixture"),"reserved":true,
            "enabled":true,"args":[],"env":{"FIXTURE_EVIDENCE":root.join("vault-metadata.json")}}
    })).await;
    let scan = machine.settle(IMPORT_SCAN, &json!({})).await;
    let scan: Value = serde_json::from_str(&scan).unwrap();
    assert_eq!(scan["result"]["listings"]["thalamus"], "ok", "{scan}");
    assert!(
        scan["result"]["chats"]
            .as_array()
            .unwrap()
            .iter()
            .any(|chat| chat["session"] == OLD_PI && chat["importable"] == true),
        "{scan}"
    );
    stores.unchanged();
    let source = json!({"harness":"pi","session":OLD_PI});
    let installed = runner_reply(&machine.forward("prefrontal", json!({
         "runner":"thalamus-harness", "harness":"pi", "method":"import.install",
        "params":{"request_key":"pi-wire-install","import_id":"real-runner-import","source":source,"tag_floor":2}
    })).await);
    let installed = &installed["installed"];
    assert_eq!(installed["list"]["messages"], 2);
    assert!(installed["list"]["id"]
        .as_str()
        .unwrap()
        .starts_with("imp_"));
    let request = run_params(
        source,
        json!({"runner":"thalamus-harness","harness":"pi",
        "session":installed["session_id_new"], "session_ref":installed["session_ref_new"]}),
        installed["list"].clone(),
        2,
    );
    if list_version == "v1" {
        // The v1 binary seals numbers but omits their part descriptors.
        // This refusal occurs only after verifying the actual list bytes.
        let refused = machine.drive("prefrontal", IMPORT_RUN, &request).await;
        assert_eq!(refused["refused"]["code"], "list_unreadable", "{refused}");
        assert!(
            refused["refused"]["message"]
                .as_str()
                .unwrap()
                .contains("no kept-part descriptors"),
            "{refused}"
        );
    } else {
        use cortexkit_role_compaction::view::EditOp;
        use mc_module::import::wire::{Reply, RunReply, WorkReply};
        let bytes = machine.settle(IMPORT_RUN, &request).await;
        let Reply {
            result: WorkReply::Done { done },
        } = serde_json::from_str::<Reply<RunReply>>(&bytes).unwrap()
        else {
            panic!("expected a completed import: {bytes}")
        };
        assert_eq!(
            done.tag_checkpoint,
            installed["tag_highest"].as_u64().unwrap()
        );
        assert_eq!(done.tags_unresolved, 0);
        assert!(
            done.view.edits.iter().any(|edit| matches!(&edit.op,
            EditOp::Drop { mid, part: Some(part) } if mid == "00000001" && !part.is_empty())),
            "{:?}",
            done.view
        );
        assert_eq!(machine.settle(IMPORT_RUN, &request).await, bytes);
        runner_reply(&machine.forward("prefrontal", json!({
            "runner":"thalamus-harness", "harness":"pi", "method":"import.install_view",
            "params":{"request_key":"pi-wire-view","session_id_new":installed["session_id_new"],
                "view":done.view,"tag_checkpoint":done.tag_checkpoint}
        })).await);
    }
    stores.unchanged();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs real Model Runner; run through scripts/wire-gate.sh"]
async fn import_list_pages_from_real_model_runner() {
    let stores = ImportStores::new();
    let root = &stores.root.0;
    let home = root.join("home");
    let path = home.join(".omp/agent/sessions/demo/source.jsonl");
    journal(&stores.project, OLD_OMP, &path);
    let catalog_dir = root.join("data/cortexkit/broca/catalog");
    std::fs::create_dir_all(&catalog_dir).unwrap();
    let catalog = catalog_dir.join("fusiform-lkg.json");
    let sample =
        std::env::var_os("MC_TEST_BROCA_CATALOG").expect("stage Model Runner's test catalog");
    let mut options = std::fs::OpenOptions::new();
    options.create_new(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    std::io::Write::write_all(
        &mut options.open(&catalog).unwrap(),
        &std::fs::read(sample).unwrap(),
    )
    .unwrap();
    std::fs::write(
        root.join("config/cortexkit/broca.jsonc"),
        r#"{"session_storage":{"encryption":"off"}}"#,
    )
    .unwrap();
    let machine = stores.start(json!({
        "broca":{"program":ckdev_binary(required_binary("MC_TEST_BROCA_BIN")), "enabled":true,"reserved":true,"args":[],
            "env":{"HOME":home,"XDG_CONFIG_HOME":root.join("config"),"XDG_RUNTIME_DIR":root.join("runtime"),
                "XDG_DATA_HOME":root.join("data"),"XDG_STATE_HOME":root.join("state"),
                "OPENCODE_DB":root.join("opencode.db"),"MAGIC_CONTEXT_STORAGE_DIR":root.join("data/cortexkit/magic-context")}}
    })).await;
    let scan = machine.settle(IMPORT_SCAN, &json!({})).await;
    let scan: Value = serde_json::from_str(&scan).unwrap();
    assert_eq!(scan["result"]["listings"]["model_runner"], "ok", "{scan}");
    assert!(
        scan["result"]["chats"]
            .as_array()
            .unwrap()
            .iter()
            .any(|chat| chat["session"] == OLD_OMP && chat["importable"] == true),
        "{scan}"
    );
    stores.unchanged();
    assert_eq!(
        serde_json::from_str::<Value>(&machine.settle(IMPORT_CHECK, &json!({
            "import_id":"real-runner-import", "project_id":PROJECT, "agent_id":"wire-agent",
            "source":{"harness":"oh-my-pi","session":OLD_OMP},
        })).await).unwrap()["result"]["floor"],
        0
    );
    const DESTINATION: &str = "ses_11223344112233441122334411223344";
    let sha256 = format!("{:x}", Sha256::digest(std::fs::read(&path).unwrap()));
    let installed = runner_reply(&machine.forward("prefrontal", json!({
         "runner":"broca", "harness":"broca", "session":DESTINATION, "method":"session.import",
         "scope_folder":stores.project, "scope_project":PROJECT, "scope_agent":"wire-agent",
        "role_versions":{"llm-runner":"v1"},
        "params":{"import_id":"real-runner-import", "tag_floor":0,
            "origin":{"kind":"import", "source_ref":"omp:wire-fixture"},
            "source":{"harness":"omp", "path":path,"session":OLD_OMP,"sha256":sha256},
                "move_list":{"reader":"magic-context","preset":"head","model":{"provider":"anthropic","model":"claude-opus-5-5"}}}
    })).await);
    assert_eq!(installed["list"]["messages"], 2, "{installed}");
    let request = run_params(
        json!({"harness":"oh-my-pi","session":OLD_OMP}),
        json!({"runner":"broca","harness":"broca","session":DESTINATION,"session_ref":"omp-wire-destination"}),
        installed["list"].clone(),
        0,
    );
    // Nothing here adopts the chat or gives it a compaction plan. This runner
    // can page its sealed list, but refuses ordinary entry reads until Adopt.
    let first = machine.settle(IMPORT_RUN, &request).await;
    let reply: Value = serde_json::from_str(&first).unwrap();
    assert_eq!(reply["result"]["done"]["tag_checkpoint"], 2);
    assert_eq!(machine.settle(IMPORT_RUN, &request).await, first);
    let module = Connection::open_with_flags(
        stores.old.with_file_name("mc.db"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap();
    let (state, copied, done): (String, bool, bool) = module.query_row(
        "SELECT state, EXISTS(SELECT 1 FROM session_projects WHERE session_id=?1 AND project_path=?2),
                EXISTS(SELECT 1 FROM mc_import_replies WHERE destination_session=?1)
            FROM mc_import_records WHERE destination_session=?1",
        [DESTINATION, PROJECT], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    ).unwrap();
    assert_eq!((state.as_str(), copied, done), ("done", true, true));
    stores.unchanged();
}
