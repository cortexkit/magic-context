use super::*;
use crate::dreamer::run::tests::{Client, Ends};

const KEY_FILE: &str = "trial/answer.txt";
const LEAK: &str = "Answer-bearing trial result";

#[tokio::test]
async fn the_keeper_bench_cannot_open_a_summary_only_project() {
    let fixture = Fixture::new();
    let mut spec = fixture.request("not-a-project");
    spec["keeper_bench"]["project"] = json!(crate::memory_levels::SUMMARY_ONLY_STAGE_KEY);
    let start = Start::load(serde_json::from_value(spec).unwrap(), &fixture.live).await;
    assert!(matches!(start, Err(error) if error.starts_with("bench needs a project,")));
}

struct Fixture {
    scratch: tempfile::TempDir,
    spec: Value,
    pin: PathBuf,
    live: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let scratch = tempfile::tempdir().unwrap();
        let root = scratch.path().join("reader");
        fs::create_dir(&root).unwrap();
        let commits = json!({
            "master": checkout(&root.join("master"), "master evidence"),
            "module": checkout(&root.join("module"), "module evidence"),
        });
        let pin = scratch.path().join("pin.db");
        make_pin(&pin);
        let input = |name, data: Value| {
            let path = scratch.path().join(name);
            write_new(&path, &data).unwrap();
            path
        };
        let spec = json!({"keeper_bench":{
            "project":"p", "workspace":"w", "root":root, "store":pin, "commits":commits,
            "embedding_model":"frozen-model", "as_of_ms": 1_000_000,
            "cohorts_file": input("cohorts.json", json!([[1,4],[2],[3],[5]])),
            "history_sessions_file": input("history.json", json!(["included","other"])),
            "excluded_paths_file": input("excluded.json", json!([KEY_FILE])),
            "score_exclusions_file": input("scoring.json", json!([4])),
        }});
        let live = scratch.path().join("live/context.db");
        fs::create_dir(live.parent().unwrap()).unwrap();
        Self {
            scratch,
            spec,
            pin,
            live,
        }
    }

    fn request(&self, name: &str) -> Value {
        let mut spec = self.spec.clone();
        spec["keeper_bench"]["verdict_file"] =
            json!(self.scratch.path().join(name).join("verdicts.json"));
        spec
    }

    fn result(&self, name: &str, file: &str) -> Value {
        let path = self.scratch.path().join(name).join(file);
        serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
    }

    async fn run(&self, name: &str, client: &Client) {
        let spec = self.scratch.path().join(format!("{name}.json"));
        write_new(&spec, &self.request(name)).unwrap();
        let registry = Arc::new(lab::Registry::default());
        let entry = lab::CommandStart::load(&spec, &self.live, registry)
            .await
            .unwrap();
        let lab::CommandStart::KeeperBench(start) = entry else {
            panic!("expected a bench start")
        };
        assert_eq!(
            start.out_dir(),
            self.scratch.path().canonicalize().unwrap().join(name)
        );
        start.execute(client).await;
        assert!(
            fs::read_dir(self.scratch.path().join(name))
                .unwrap()
                .all(|entry| entry.unwrap().file_type().unwrap().is_file()),
            "scratch copy or mirror was not deleted"
        );
    }
}

fn git(path: &Path, args: &[&str]) -> String {
    crate::dreamer::checkout::run_git_within(path, args, crate::dreamer::checkout::GIT_TIMEOUT)
        .unwrap()
}

fn checkout(path: &Path, contents: &str) -> String {
    fs::create_dir_all(path.join("trial")).unwrap();
    git(path, &["init", "-q"]);
    git(path, &["config", "user.name", "Keeper bench test"]);
    git(path, &["config", "user.email", "bench@example.invalid"]);
    git(path, &["config", "commit.gpgsign", "false"]);
    fs::write(path.join("same.txt"), contents).unwrap();
    fs::write(path.join(KEY_FILE), LEAK).unwrap();
    git(path, &["add", "--all"]);
    git(path, &["commit", "-qm", "Frozen evidence"]);
    fs::remove_file(path.join(KEY_FILE)).unwrap();
    git(path, &["rev-parse", "HEAD"]).trim().to_owned()
}

#[cfg(unix)]
#[test]
fn git_paths_have_native_canonical_form_on_unix() {
    let temp = tempfile::tempdir().unwrap();
    let alias = temp.path().join("alias");
    std::os::unix::fs::symlink(temp.path(), &alias).unwrap();
    let real = canonicalize_for_git(&alias).unwrap();
    assert_eq!(real, temp.path().canonicalize().unwrap());
    assert_eq!(git_compatible(&real), real.as_path());
}

#[cfg(windows)]
#[test]
fn git_paths_strip_only_ordinary_drive_and_unc_prefixes() {
    for (verbatim, ordinary) in [
        (r"\\?\C:\root\mémoire", r"C:\root\mémoire"),
        (r"\\?\UNC\server\share\root", r"\\server\share\root"),
    ] {
        assert_eq!(git_compatible(Path::new(verbatim)), Path::new(ordinary));
    }
    let long = format!(r"\\?\C:\{}\{}", "a".repeat(130), "b".repeat(130));
    for special in [
        r"\\.\PhysicalDrive0",
        r"\\?\GLOBALROOT\Device\HarddiskVolume1\root",
        r"\\?\Volume{f1410219-acba-11eb-b201-806e6f6e6963}\root",
        r"\\?\C:\root\NUL.txt",
        r"\\?\C:\root\trailing.",
        r"\\?\UNC\server\share\foo ",
        r"\\?\C:\root\..\elsewhere",
        &long,
    ] {
        assert_eq!(git_compatible(Path::new(special)), Path::new(special));
    }
}

#[cfg(windows)]
#[tokio::test]
async fn keeper_bench_supplies_ordinary_worktree_paths_to_git() {
    let fixture = Fixture::new();
    let spec = serde_json::from_value(fixture.request("ordinary-paths")).unwrap();
    let start = Start::load(spec, &fixture.live).await.unwrap();
    let reader = fixture.scratch.path().join("reader");
    for line in &start.lines {
        // The runner's temp folder can be spelled with an 8.3 short name
        // (RUNNER~1), so compare against the long canonical spelling.
        let expected = canonicalize_for_git(&reader.join(&line.name)).unwrap();
        assert_eq!(line.worktree, expected);
        assert!(!line.worktree.to_string_lossy().starts_with(r"\\?\"));
    }
}

#[cfg(windows)]
#[tokio::test]
async fn keeper_git_accepts_an_ordinary_worktree_root_but_not_its_subdirectory() {
    let fixture = Fixture::new();
    let root = canonicalize_for_git(&fixture.scratch.path().join("reader/master")).unwrap();
    let commit = fixture.spec["keeper_bench"]["commits"]["master"]
        .as_str()
        .unwrap();
    lab::git::check_pin(&root, commit, &[KEY_FILE.into()])
        .await
        .unwrap();
    let error = lab::git::check_pin(&root.join("trial"), commit, &[])
        .await
        .unwrap_err();
    assert!(
        error.contains("is not the root of a git worktree"),
        "{error}"
    );
}

#[cfg(windows)]
#[tokio::test]
async fn keeper_git_reads_existing_paths_under_an_ordinary_worktree_root() {
    let fixture = Fixture::new();
    let root = canonicalize_for_git(&fixture.scratch.path().join("reader/master")).unwrap();
    let request: lab::git::Request = serde_json::from_value(json!({
        "command": "blame", "paths": ["same.txt"],
    }))
    .unwrap();
    let output = request.read(&root).await.unwrap();
    assert!(output.contains("master evidence"), "{output}");
}

fn make_pin(path: &Path) {
    let staging = path.with_file_name("staging.db");
    let db = ContextDb::create_for_tests(&staging).unwrap();
    db.with_connection(|conn| -> rusqlite::Result<()> {
        for (id, level, owner, session, created) in [
            (1, "project", "p", "included", 1000), (2, "project", "p", "included", 1500),
            (3, "project", "p", "other", 1600), (4, "project", "p", "included", 1700),
            (5, "project", "p", "other", 4000), (6, "workspace", "w", "other", 5000),
        ] {
            let text = format!("Fixture memory {id}.");
            conn.execute("INSERT INTO memories(id,level,owner_id,category,origin_category,content,normalized_hash,
                first_seen_at,created_at,updated_at,last_seen_at,source_session_id,source_type)
                VALUES (?1,?2,?3,'swe:architecture','ARCHITECTURE',?4,?4,1,?5,1,1,?6,'historian')",
                params![id, level, owner, text, created, session])?;
        }
        for (id, model, vector) in [
            (1, "frozen-model", [1., 0.]), (2, "frozen-model", [0.6, 0.8]),
            (3, "frozen-model", [0.8, -0.6]), (4, "not-the-pin", [1., 0.]),
            (5, "frozen-model", [0., 1.]), (6, "frozen-model", [1., 0.]),
        ] {
            conn.execute("INSERT INTO memory_embeddings(memory_id,model_id,embedding) VALUES(?1,?2,?3)",
                params![id, model, crate::embedding::encode(&vector)])?;
        }
        for (id, title) in [("included","Shown history"), ("other","Other shown history"), ("excluded","Answer material from excluded history")] {
            conn.execute("INSERT INTO session_projects(session_id,harness,project_path,updated_at) VALUES (?1,'mock','p',1)", [id])?;
            conn.execute("INSERT INTO compartments(session_id,harness,sequence,start_message,end_message,title,content,created_at)
                VALUES (?1,'mock',1,1,4,?2,?2,1000)", params![id,title])?;
        }
        Ok(())
    }).unwrap();
    drop(db);
    crate::context_db::rewind_126_for_tests(&staging);
    crate::context_db::rollback_context_125(&staging).unwrap();
    crate::context_db::rollback_context_124(&staging).unwrap();
    crate::context_db::rollback_context_123(&staging).unwrap();
    crate::context_db::rollback_context_122(&staging).unwrap();
    crate::context_db::rollback_context_121(&staging).unwrap();
    crate::context_db::rollback_context_120(&staging).unwrap();
    crate::context_db::rollback_context_119(&staging).unwrap();
    crate::context_db::rollback_context_118(&staging).unwrap();
    crate::context_migrations::cjk_117::rollback_context_117(&staging).unwrap();
    crate::context_migrations::rollback_context_116(&staging, false).unwrap();
    let conn = Connection::open(staging).unwrap();
    conn.execute("VACUUM INTO ?1", [path.to_str().unwrap()])
        .unwrap();
    let pin = Connection::open(path).unwrap();
    assert_eq!(crate::context_db::live_schema_version(&pin).unwrap(), 115);
}

fn client(routes: &[&'static str], ends: &[Ends]) -> Client {
    let mut client = Client::new(routes, ends);
    client.plans = vec!["rgpt-6.2-sol:xhigh"];
    client.providers = vec!["aft"];
    client.catalog = Ok(vec![("read", &["code.read/v1"])]);
    client
}

fn keep(id: i64) -> Value {
    json!({"id":id,"verdict":"keep","confidence":91,"proof":"code","evidence":[],
        "checked":"The pinned source.","note":"Still true."})
}

fn submit(verdicts: Vec<Value>) -> Value {
    json!({"name":"submit","arguments":{"verdicts":verdicts}})
}

fn successful_pass() -> Vec<Ends> {
    let mut first = submit(vec![keep(1), keep(4)]);
    first["arguments"]["facts"] = json!([{"subject":"Pinned evidence", "change":"This carries into the next cohort.", "when":"1970-01-01", "ref":"master/same.txt"}]);
    let retire = json!({"id":1,"verdict":"retire","confidence":96,"proof":"code",
        "evidence":[{"kind":"file","ref":"master/same.txt:1","shows":"Master."},
                    {"kind":"file","ref":"module/same.txt:1","shows":"Module."}],
        "note":"Changed across lines.","reasoning":"The two files differ."});
    let first = Ends::KeeperTools(
        vec![
            json!({"name":"read","arguments":{"path":"master/same.txt"}}),
            json!({"name":"read","arguments":{"path":"module/same.txt"}}),
            json!({"name":"git_read","arguments":{"checkout":"module","command":"log","options":["-p"]}}),
            json!({"name":"git_read","arguments":{"checkout":"master","command":"blame","paths":["trial//answer.txt"]}}),
            first,
            submit(vec![retire]),
        ],
        Box::new(Ends::Reply("finished cohort one")),
    );
    std::iter::once(first)
        .chain([2, 3, 5].map(|id| {
            Ends::KeeperTools(
                vec![submit(vec![keep(id)])],
                Box::new(Ends::Reply("finished")),
            )
        }))
        .collect()
}

pub async fn keeper_bench_runs_isolated_scheduled_cohorts_and_exports_latest_verdicts(
    install: fn(&mut Client),
) {
    let fixture = Fixture::new();
    let pin = fs::read(&fixture.pin).unwrap();
    let mut pass_ids = BTreeSet::new();
    for pass in ["pass-one", "pass-two", "pass-three"] {
        let client = client(&[ROUTE], &successful_pass()).with_transport(install);
        fixture.run(pass, &client).await;
        let result = fixture.result(pass, "run.json");
        assert_eq!(result["status"], "complete", "{result}");
        assert_eq!(result["sidekick"], false);
        assert!(pass_ids.insert(result["run_id"].as_str().unwrap().to_owned()));
        assert_eq!(result["sessions"][0]["missing_vectors"], 1);
        assert_eq!(result["missing_ids"], json!([]));
        assert_eq!(result["verdict_count"], 5);
        assert_eq!(result["slot_count"], 5);
        assert_eq!(result["receipt_count"], 0);
        let verdicts = fixture.result(pass, "verdicts.json");
        assert_eq!(verdicts["1"]["verdict"], "retire");
        assert_eq!(verdicts["1"]["evidence"][1]["ref"], "module/same.txt:1");
        assert_eq!(
            verdicts["4"]["verdict"], "keep",
            "unscored ids are still judged"
        );

        let selects = client.selects.lock().unwrap();
        assert_eq!(selects.len(), 4);
        for select in selects.iter() {
            let select = serde_json::to_value(select).unwrap();
            assert_eq!(select["consumer"], "magic-context.dream.keeper");
            assert_eq!(select["pin"], ROUTE);
        }
        let sends = client.sends.lock().unwrap();
        assert_eq!(sends.len(), 4);
        for (_, request) in sends.iter() {
            let wire = serde_json::to_value(request).unwrap();
            assert_eq!(wire["service_tier"], "ultrafast");
            assert!(wire.get("on_restart").is_none());
            assert_eq!(wire["stop_when"]["max_steps"], 100_000);
            assert!(!wire["plan"]["tool_items"].to_string().contains("sidekick"));
        }
        let prompt = sends[0].1.prompt.as_deref().unwrap();
        assert!(prompt.contains("History session labels:\ns1: mock\ns2: mock"));
        assert!(!prompt.contains("Answer material from excluded history"));
        assert!(!prompt.contains("This carries into the next cohort."));
        assert!(sends[1]
            .1
            .prompt
            .as_deref()
            .unwrap()
            .contains("This carries into the next cohort."));
        let tools = client.lab_tool_results.lock().unwrap();
        let text = |index: usize| tools[index]["content"][0]["text"].as_str().unwrap();
        assert_eq!(text(0), "master evidence");
        assert_eq!(text(1), "module evidence");
        assert!(text(2).contains("module evidence"), "{}", text(2));
        assert!(!text(2).contains(LEAK));
        assert!(text(3).contains("excluded bench path"), "{}", text(3));
    }
    assert_eq!(fs::read(&fixture.pin).unwrap(), pin);
    assert!(!fixture.live.exists());
}

#[tokio::test]
async fn keeper_bench_checks_all_neighbours_without_a_model_or_backfill() {
    let mut fixture = Fixture::new();
    let path = fixture.scratch.path().join("recorded-lists.json");
    let expected = json!({
        "1": {"twins":[2], "related":[3]},
        "2": {"twins":[1], "related":[5]},
        "3": {"twins":[], "related":[1]},
        "4": {"twins":[], "related":[]},
        "5": {"twins":[], "related":[2]},
    });
    write_new(&path, &expected).unwrap();
    fixture.spec["keeper_bench"]["expected_neighbours_file"] = json!(path);
    let client = client(&[], &[]);
    fixture.run("match", &client).await;
    let run = fixture.result("match", "run.json");
    assert_eq!(run["status"], "complete", "{run}");
    let data = fixture.result("match", "neighbours.json");
    assert_eq!(data["lists"], expected);
    let first = data["rendered_memory_blocks"][0].as_str().unwrap();
    assert!(
        first.contains("#2") && !first.contains("#6") && first.contains("### Memory 4"),
        "{first}"
    );
    assert!(!data["rendered_memory_blocks"].to_string().contains("#4"));
    assert!(!fixture.scratch.path().join("match/verdicts.json").exists());

    let mut wrong_order = expected;
    wrong_order["1"]["related"] = json!([5, 3]);
    fs::write(&path, wrong_order.to_string()).unwrap();
    fixture.run("mismatch", &client).await;
    let run = fixture.result("mismatch", "run.json");
    assert_eq!(run["status"], "failed", "{run}");
    assert_eq!(run["neighbour_mismatch_ids"], json!([1]));
    assert!(client.selects.lock().unwrap().is_empty());
    assert!(client.sends.lock().unwrap().is_empty());
}

#[tokio::test]
async fn keeper_bench_reports_incomplete_capped_and_unpinned_passes_as_failed() {
    let fixture = Fixture::new();
    for (name, route, end, reason) in [
        (
            "incomplete",
            ROUTE,
            Ends::Reply("nothing submitted"),
            "incomplete",
        ),
        (
            "capped",
            ROUTE,
            Ends::StepCapped(100_000),
            "step or output limit",
        ),
        (
            "wrong-route",
            "other/model",
            Ends::Reply("must not run"),
            "did not honor",
        ),
    ] {
        let client = client(&[route], &[end]);
        fixture.run(name, &client).await;
        let run = fixture.result(name, "run.json");
        assert_eq!(run["status"], "failed", "{run}");
        assert_eq!(run["missing_ids"], json!([1, 4, 2, 3, 5]));
        assert!(run["error"].as_str().unwrap().contains(reason), "{run}");
        assert_eq!(fixture.result(name, "verdicts.json"), json!({}));
        assert_eq!(client.selects.lock().unwrap().len(), 1);
        assert_eq!(
            client.sends.lock().unwrap().len(),
            usize::from(route == ROUTE)
        );
    }
}

#[tokio::test]
async fn keeper_bench_git_exclusions_do_not_change_the_production_git_reader() {
    let fixture = Fixture::new();
    let root = Path::new(fixture.spec["keeper_bench"]["root"].as_str().unwrap()).join("master");
    let request = || {
        serde_json::from_value::<lab::git::Request>(json!({"command":"log", "options":["-p"]}))
            .unwrap()
    };
    let production = request().read(&root).await.unwrap();
    assert!(production.contains(LEAK));
    assert_eq!(
        request().read_excluding(&root, &[]).await.unwrap(),
        production
    );
    let filtered = request()
        .read_excluding(&root, &[KEY_FILE.into()])
        .await
        .unwrap();
    assert!(filtered.contains("master evidence"));
    assert!(!filtered.contains(LEAK) && !filtered.contains(KEY_FILE));
    fs::write(root.join(KEY_FILE), LEAK).unwrap();
    let spec = serde_json::from_value(fixture.request("refused")).unwrap();
    let error = Start::load(spec, &fixture.live).await.err().unwrap();
    assert!(error.contains("excluded bench path") && error.contains("accessible"));
    assert!(!fixture.scratch.path().join("refused").exists());
}
