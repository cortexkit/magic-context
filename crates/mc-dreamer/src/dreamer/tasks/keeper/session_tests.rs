use super::*;
use crate::dreamer::git_path::canonicalize_for_git;
use crate::dreamer::run::tests::{Client, Ends, AFT};

#[path = "session_route_tests.rs"]
pub mod session_route_tests;

fn store(scratch: &Path) -> Arc<ContextDb> {
    Arc::new(ContextDb::create_for_tests(&scratch.join("context.db")).unwrap())
}

fn day(day: u32) -> NaiveDate {
    NaiveDate::from_ymd_opt(2026, 12, day).unwrap()
}

fn memory(db: &ContextDb, id: i64, level: &str, project: &str, text: &str) {
    db.with_connection(|conn| {
        conn.execute(
        "INSERT INTO memories(id,level,owner_id,category,origin_category,content,normalized_hash,
              first_seen_at,created_at,updated_at,last_seen_at,source_type,importance,verified_at)
         VALUES (?1,?2,?3,'swe:architecture','ARCHITECTURE',?4,?4,1,1000,1,1,'historian',72,2000)",
        params![id,level,project,text],
    )
    })
    .unwrap();
}

fn git(path: &Path, args: &[&str]) -> String {
    crate::dreamer::checkout::run_git_within(path, args, crate::dreamer::checkout::GIT_TIMEOUT)
        .unwrap()
}

async fn pass(scratch: &Path, two_lines: bool) -> Arc<Pass> {
    let folder = scratch.join("repo");
    std::fs::create_dir(&folder).unwrap();
    git(&folder, &["init", "-b", "main"]);
    git(&folder, &["config", "user.name", "Keeper test"]);
    git(&folder, &["config", "user.email", "keeper@example.invalid"]);
    git(&folder, &["config", "commit.gpgsign", "false"]);
    std::fs::write(folder.join("ARCHITECTURE.md"), "Current architecture").unwrap();
    std::fs::write(folder.join("STRUCTURE.md"), "Project structure").unwrap();
    std::fs::write(folder.join("same.txt"), "main content").unwrap();
    std::fs::write(folder.join(".gitignore"), "ignored.txt\n").unwrap();
    std::fs::write(folder.join("ignored.txt"), "not evidence").unwrap();
    git(&folder, &["add", "--all"]);
    git(&folder, &["commit", "-m", "main evidence"]);
    let branches = if two_lines {
        let release = scratch.join("release");
        git(
            &folder,
            &[
                "worktree",
                "add",
                "-b",
                "release/v1",
                release.to_str().unwrap(),
            ],
        );
        std::fs::write(release.join("same.txt"), "release content").unwrap();
        std::fs::write(
            release.join("ARCHITECTURE.md"),
            "Current architecture\nRelease difference",
        )
        .unwrap();
        git(&release, &["commit", "-am", "release evidence"]);
        vec!["release/v1".into()]
    } else {
        Vec::new()
    };
    let lines = Lines::discover(&folder, &branches).unwrap();
    let mirror =
        Mirror::refresh_under(&scratch.join("cache"), "fixture-project", &lines.shown).unwrap();
    Arc::new(Pass {
        worktrees: Arc::new(Worktrees {
            project: "fixture-project".into(),
            folder,
            branches,
            lines,
            _lock: Arc::new(AsyncMutex::new(())).lock_owned().await,
        }),
        mirror,
    })
}

fn options() -> SessionOptions {
    SessionOptions {
        spend_work: None,
        profile: Arc::new(crate::memory_profile::bundled_swe().unwrap()),
        task_id: "swe:keeper".into(),
        workspace_rules: Some("Only local rules.".into()),
        embedding: None,
        authorize: None,
        deletion_fence: None,
    }
}

fn client(routes: &[&'static str], ends: &[Ends]) -> Client {
    let mut client = Client::new(routes, ends);
    client.plans = vec!["ra", "rb"];
    client.catalog = Ok(vec![
        ("read", &["code.read/v1"]),
        ("search", &["code.read/v1"]),
    ]);
    client.max_output = Some(49_000);
    client
}

fn submit(verdict: Value) -> Value {
    json!({"name":"submit","arguments":{"verdicts":[verdict]}})
}

fn retire(id: i64, kind: &str, reference: &str) -> Value {
    json!({"id":id,"verdict":"retire","confidence":95,"proof":"code","evidence":[{"kind":kind,"ref":reference,"shows":"The rule is no longer true."}],"note":"The rule ended.","reasoning":"The new code directly replaces this rule."})
}

#[tokio::test]
async fn keeper_tools_cannot_save_a_verdict_that_quotes_deleted_input() {
    use mc_db::side_chats::{self, Fence, Scope};
    const DELETED: &str = "The Zephyr pilot account is tied to the mint environment.";
    let scratch = tempfile::tempdir().unwrap();
    let pass = pass(scratch.path(), false).await;
    let db = store(scratch.path());
    memory(
        &db,
        1,
        "project",
        &pass.project,
        "Current architecture rule.",
    );
    memory(&db, 2, "project", &pass.project, DELETED);
    let plan = reserve(
        &db,
        "delete-before-submit",
        &pass.project,
        &pass.folder,
        day(10),
        [1, 2],
    )
    .unwrap()
    .remove(0);
    let mut verdict = retire(1, "file", "main/same.txt");
    verdict["note"] = json!(DELETED);
    let mut client = client(
        &["p/a"],
        &[Ends::KeeperTools(
            vec![submit(verdict)],
            Box::new(Ends::Reply("done")),
        )],
    );
    client.keeper_tool = Some(|bytes, target, route| {
        Box::pin(async move {
            let call: Value = serde_json::from_slice(bytes).unwrap();
            let answer = target
                .tool(
                    &route.session,
                    call["name"].as_str().unwrap(),
                    call["arguments"].clone(),
                    None,
                )
                .await;
            Ok(serde_json::to_vec(&answer).unwrap())
        })
    });
    let mut options = options();
    let scope = Scope::MemoryOwner {
        level: "project",
        id: &pass.project,
    };
    options.deletion_fence = Some(
        db.with_connection(|conn| Fence::capture(conn, &[scope]))
            .unwrap(),
    );
    let project = pass.project.clone();
    let deleting = Arc::clone(&db);
    client.before_child_result = Some(Box::new(move |_| {
        deleting.with_connection(|conn| {
            let tx = conn.transaction().unwrap();
            assert_eq!(
                tx.execute("DELETE FROM memories WHERE content=?1", [DELETED])
                    .unwrap(),
                1
            );
            side_chats::deleted(
                &tx,
                &[Scope::MemoryOwner {
                    level: "project",
                    id: &project,
                }],
                crate::memory_writes::now_ms(),
            )
            .unwrap();
            tx.commit().unwrap();
        })
    }));
    let end = run_session(&client, db.clone(), pass, plan.key, &AFT, options)
        .await
        .unwrap();
    assert!(end.started, "{:?}", end.result);
    assert!(client.sends.lock().unwrap()[0]
        .1
        .prompt
        .as_deref()
        .unwrap()
        .contains(DELETED));
    let replies = client.lab_tool_results.lock().unwrap();
    assert_eq!(replies.len(), 1);
    assert!(
        replies[0]["Err"]
            .as_str()
            .is_some_and(|text| text.contains("Nothing was saved.")
                && text.contains("the keeper's input was deleted")),
        "{replies:?}"
    );
    db.with_connection(|conn| {
        let saved: i64 = conn
            .query_row(
                "SELECT count(*) FROM keeper_verdicts WHERE instr(verdict_json,?1) > 0",
                [DELETED],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(saved, 0);
    });
}

#[tokio::test]
async fn keeper_does_not_show_or_charge_a_newly_protected_planned_memory() {
    let scratch = tempfile::tempdir().unwrap();
    let root = canonicalize_for_git(scratch.path()).unwrap();
    let pass = pass(&root, false).await;
    let db = store(&root);
    memory(
        &db,
        1,
        "project",
        &pass.project,
        "A rule now maintained by a person.",
    );
    memory(
        &db,
        2,
        "project",
        &pass.project,
        "A rule the keeper may judge.",
    );
    let plan = reserve(
        &db,
        "became-protected",
        &pass.project,
        &pass.folder,
        day(10),
        [1, 2],
    )
    .unwrap()
    .remove(0);
    db.with_connection(|conn| {
        conn.execute("UPDATE memories SET source_type='person' WHERE id=1", [])
    })
    .unwrap();

    let client = client(&["p/a"], &[Ends::Reply("done")]);
    let end = run_session(&client, db.clone(), pass, plan.key, &AFT, options())
        .await
        .unwrap();
    assert!(end.started, "{:?}", end.result);
    end.result.unwrap().unwrap();
    let sends = client.sends.lock().unwrap();
    assert_eq!(sends.len(), 1);
    let wire = serde_json::to_value(&sends[0].1).unwrap();
    let prompt = wire["prompt"].as_str().unwrap();
    assert!(prompt.contains("A rule the keeper may judge."));
    assert!(!prompt.contains("A rule now maintained by a person."));
    let charged = db.with_connection(|conn| {
        conn.prepare("SELECT memory_id FROM keeper_daily_slots ORDER BY memory_id")
            .unwrap()
            .query_map([], |row| row.get::<_, i64>(0))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap()
    });
    assert_eq!(charged, [2]);
}

/// The keeper's child reads repository text nobody checked. The tools the
/// runner fetches from its plan must be the ones the keeper checked.
#[tokio::test]
async fn keeper_asks_for_the_same_confined_reader_in_its_fetch_and_its_plan() {
    for (confining, params) in [
        (vec!["aft"], json!({"confine": "root"})),
        (vec![], json!({})),
    ] {
        let scratch = tempfile::tempdir().unwrap();
        let pass = pass(scratch.path(), false).await;
        let db = store(scratch.path());
        memory(&db, 1, "project", &pass.project, "Current rule.");
        let plan = reserve(&db, "confined", &pass.project, &pass.folder, day(10), [1])
            .unwrap()
            .remove(0);
        let mut client = client(&["p/a"], &[Ends::Reply("done")]);
        client.confining = confining;
        let reader = crate::dreamer::plan::select_reader(&client, pass.folder.to_str().unwrap())
            .await
            .unwrap();
        let end = run_session(&client, db, pass, plan.key, &reader, options())
            .await
            .unwrap();
        end.result.unwrap().unwrap();
        // The choice of the provider, then the child's own tools.
        assert_eq!(
            *client.reader_params.lock().unwrap(),
            [params.clone(), params.clone()]
        );
        let sends = client.sends.lock().unwrap();
        assert_eq!(
            sends[0].1.plan.as_ref().unwrap()["tool_items"],
            json!([
                {"params": params, "preset": "reader", "provider": "aft"},
                {"params": {}, "preset": "dreamer", "provider": crate::MODULE_ID},
            ])
        );
    }
}

async fn wire_fixture(two: bool, install: fn(&mut Client)) {
    let scratch = tempfile::tempdir().unwrap();
    let root = canonicalize_for_git(scratch.path()).unwrap();
    let pass = pass(&root, two).await;
    let db = store(&root);
    memory(
        &db,
        1,
        "project",
        &pass.project,
        "The rule is only useful for main.",
    );
    memory(
        &db,
        2,
        "project",
        &pass.project,
        "Related detail from this project.",
    );
    memory(
        &db,
        3,
        "project",
        "other-project",
        "PRIVATE from another project.",
    );
    db.with_connection(|conn| -> rusqlite::Result<()> {
        conn.execute("UPDATE memories SET metadata_json=?1 WHERE id=1",[json!({"until":{"condition":"legacy jobs stop","date":"2026-12-10"}}).to_string()])?;
        conn.execute("INSERT INTO session_projects(session_id,harness,project_path,updated_at) VALUES ('source','mock',?1,1)",[&pass.project])?;
        conn.execute("INSERT INTO compartments(session_id,harness,sequence,start_message,end_message,title,content,created_at)
          VALUES ('source','mock',1,1,4,'The legacy ruling','The legacy jobs ended this week.',2000)",[])?;
        Ok(())
    }).unwrap();
    let run = if two { "wire-two" } else { "wire-one" };
    let plan = reserve(&db, run, &pass.project, &pass.folder, day(10), [1])
        .unwrap()
        .remove(0);
    let line = if two { "release/v1" } else { "main" };
    let mut verdict = retire(1, "file", &format!("{line}/same.txt"));
    verdict["evidence"].as_array_mut().unwrap().push(json!({"kind":"file","ref":format!("{line}/same.txt:42"),"shows":"The replacement is shown here."}));
    let calls = vec![
        json!({"name":"tool.catalog","arguments":{"preset":"dreamer","params":{}}}),
        json!({"name":"git_read","arguments":{"checkout":line,"command":"log","options":["--oneline"]}}),
        json!({"name":"history_search","arguments":{"query":"legacy jobs"}}),
        json!({"name":"history_read","arguments":{"ref":"1-4"}}),
        json!({"name":"memory_search","arguments":{"query":"2, 3"}}),
        submit(retire(2, "memory", "1")),
        submit(retire(1, "file", "main/ignored.txt")),
        submit(verdict),
        json!({"name":"read","arguments":{"path":"main/same.txt"}}),
        json!({"name":"read","arguments":{"path":format!("{line}/same.txt")}}),
        json!({"name":"search","arguments":{"path":format!("{line}/same.txt"),"query":"content"}}),
    ];
    let client = client(
        &["p/a"],
        &[Ends::KeeperTools(calls, Box::new(Ends::Reply("done")))],
    )
    .with_transport(install);
    let end = run_session(
        &client,
        db.clone(),
        pass.clone(),
        plan.key.clone(),
        &AFT,
        options(),
    )
    .await
    .unwrap();
    assert!(end.started, "{:?}", end.result);
    end.result.unwrap().unwrap();
    let sends = client.sends.lock().unwrap();
    assert_eq!(sends.len(), 1);
    let (child, request) = &sends[0];
    let root = Path::new(child.project_root.as_deref().unwrap());
    assert_eq!(root, pass.mirror.root());
    assert_eq!(
        std::fs::read_to_string(root.join("main/same.txt")).unwrap(),
        "main content"
    );
    if two {
        assert_eq!(
            std::fs::read_to_string(root.join("release/v1/same.txt")).unwrap(),
            "release content"
        );
    }
    assert_eq!(
        serde_json::to_value(&client.selects.lock().unwrap()[0]).unwrap()["consumer"],
        "magic-context.dream.keeper"
    );
    let wire = serde_json::to_value(request).unwrap();
    assert_eq!(wire["stop_when"]["max_steps"], 100_000);
    assert!(wire.get("service_tier").is_none());
    assert!(wire.get("on_restart").is_none());
    assert_eq!(wire["generation"]["max_output_tokens"], 49_000);
    let prompt = wire["prompt"].as_str().unwrap();
    assert!(prompt.contains("Last confirmed: 1970-01-01T00:00:02+00:00\nUntil: legacy jobs stop\nUntil date: 2026-12-10"));
    assert!(!prompt.contains("Linked files:"));
    assert!(prompt.contains("## Workspace rules\n\nOnly local rules."));
    assert_eq!(prompt.contains("Release difference"), two);
    assert!(prompt
        .trim_end()
        .ends_with("Give every memory above one verdict with `submit`."));
    let system = request.plan.as_ref().unwrap()["system_text_items"][0]["params"]
        [mc_ports::catalog_definition::DREAMER_TEXT_PARAM]
        .as_str()
        .unwrap();
    assert!(system.contains(if two {
        "`main/` and `release/v1/`"
    } else {
        "`main/`"
    }));
    check_persona(system, prompt, two);
    assert!(!system.contains(root.to_str().unwrap()));
    assert!(!request.plan.as_ref().unwrap()["tool_items"]
        .to_string()
        .contains("sidekick"));
    let route = crate::route::Route {
        session: child.session.clone(),
        project: None,
        workdir: child.project_root.clone(),
        paying_agent: None,
        chat_scope: None,
        agent_id: None,
    };
    assert!(tools::current(&route).is_err());
    let output = client.lab_tool_results.lock().unwrap();
    let text = |index: usize| output[index]["content"][0]["text"].as_str().unwrap();
    assert!(text(1).contains(if two {
        "release evidence"
    } else {
        "main evidence"
    }));
    assert!(text(2).contains("The legacy ruling"), "{}", text(2));
    assert!(text(3).contains("The legacy jobs ended"), "{}", text(3));
    assert!(text(4).contains("Related detail"));
    assert!(!text(4).contains("PRIVATE"));
    assert!(text(5).contains("outside the shown set"));
    assert!(text(6).contains("not in the keeper mirror"));
    assert_eq!(
        text(7),
        "Saved 1 verdict: 1.\nNo memories still need a verdict.\nEvery verdict is recorded. Answer with the single word done."
    );
    assert_eq!(text(8), "main content");
    let expected = if two {
        "release content"
    } else {
        "main content"
    };
    assert_eq!(text(9), expected);
    assert_eq!(text(10), format!("{line}/same.txt: {expected}"));
    db.with_connection(|conn| {
        let (saved, watch, revision): (String, String, i64) = conn
            .query_row(
                "SELECT verdict_json,watched_files_json,revision FROM keeper_verdicts
            JOIN keeper_session_memories USING(run_id,session_index,memory_id)",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert!(saved.contains(":42"));
        let watch: Vec<super::super::mirror::WatchedFile> = serde_json::from_str(&watch).unwrap();
        assert_eq!(watch.len(), 1);
        assert_eq!(watch[0].line, line);
        assert_eq!(watch[0].path, Path::new("same.txt"));
        assert_eq!(revision, 1);
    });
}

fn check_persona(system: &str, user: &str, two: bool) {
    const PERSONA: &str =
        include_str!("../../../../../mc-module/testdata/keeper/persona-26/PERSONA.md");
    const FIRST: &str =
        include_str!("../../../../../mc-module/testdata/keeper/persona-26/first-message.md");
    const OWNER_SYSTEM: &str = include_str!(
        "../../../../../mc-module/profiles/memory-swe/prompts/dreamer/keeper/system.md"
    );
    let names = if two {
        "`main/` and `release/v1/`"
    } else {
        "`main/`"
    };
    assert_eq!(
        system.trim_end(),
        OWNER_SYSTEM
            .trim_end()
            .replace("⟦keeper.lines⟧", names)
            .replace("⟦keeper.tools⟧", "Reader guidance from the fixture.")
    );
    let deltas = [
        "A memory that shows `Until:`",
        "A memory that shows `Restored:`",
        "- `end`:",
        "## Two more facts about each memory",
        "## One more fact about each memory",
        "- `life`:",
        "The project has 2 live lines of code.",
        "The project's code is shown as one folder",
        "The code tools do not look into folders that git ignores",
        "Each folder holds the files that git tracks",
        "Reader guidance from the fixture.",
        "- **\"Not found\" is only as wide as the search.**",
        "Each verdict has `id`",
        "A `keep` also has `checked`",
        "- **What could still prove you wrong?**",
        "Whenever the number is not near the top",
        "{%",
        "{{",
    ];
    let unchanged = |text: &str| {
        text.lines()
            .filter(|line| {
                !line.is_empty() && !deltas.iter().any(|prefix| line.starts_with(prefix))
            })
            .collect::<Vec<_>>()
            .join("\n")
    };
    let bench = PERSONA.split("---\n").nth(2).unwrap();
    assert_eq!(unchanged(system), unchanged(bench));

    let context = if two {
        "## Architecture\n\nCurrent architecture\n\n## Structure\n\nProject structure\n\n## Architecture (release/v1/)\n\nRelease difference\n\n## Workspace rules\n\nOnly local rules."
    } else {
        "## Architecture\n\nCurrent architecture\n\n## Structure\n\nProject structure\n\n## Workspace rules\n\nOnly local rules."
    };
    let block = "### Memory 1\nCategory: swe:architecture\nCreated: 1970-01-01T00:00:01+00:00\nWriter: summarizer\nImportance: 72\nLast confirmed: 1970-01-01T00:00:02+00:00\nUntil: legacy jobs stop\nUntil date: 2026-12-10\n\nThe rule is only useful for main.\n\n";
    let expected = FIRST
        .replace("{{ context_text }}", context)
        .replace("{{ memories_text }}", block);
    assert_eq!(user.trim_end(), expected.trim_end());
}

pub async fn scheduled_wire_one_line(install: fn(&mut Client)) {
    wire_fixture(false, install).await;
}

pub async fn scheduled_wire_two_lines(install: fn(&mut Client)) {
    wire_fixture(true, install).await;
}

pub async fn fallback_that_cannot_fit_does_not_split_or_lose_the_saved_merge(
    install: fn(&mut Client),
) {
    let scratch = tempfile::tempdir().unwrap();
    let pass = pass(scratch.path(), false).await;
    let db = store(scratch.path());
    memory(&db, 1, "project", &pass.project, "The old rule.");
    memory(&db, 2, "project", &pass.project, "The surviving rule.");
    let plan = reserve(
        &db,
        "fallback",
        &pass.project,
        &pass.folder,
        day(10),
        [1, 2],
    )
    .unwrap()
    .remove(0);
    let mut verdict = retire(1, "memory", "2");
    verdict["verdict"] = json!("merge");
    verdict["into"] = json!(2);
    let calls = vec![submit(verdict)];
    let mut client = client(
        &["p/a", "p/b"],
        &[Ends::KeeperTools(
            calls,
            Box::new(Ends::Error("lost model")),
        )],
    )
    .with_transport(install);
    client.route_windows.insert("p/b", 1_000);
    let end = run_session(
        &client,
        db.clone(),
        pass.clone(),
        plan.key.clone(),
        &AFT,
        options(),
    )
    .await
    .unwrap();
    assert!(end.started);
    assert!(end
        .result
        .unwrap()
        .unwrap_err()
        .to_string()
        .contains("remaining request does not fit"));
    assert_eq!(client.sends.lock().unwrap().len(), 1);
    assert_eq!(client.selects.lock().unwrap().len(), 2);
    assert!(planned(&db, "fallback").unwrap().is_empty());
    assert_eq!(recover_started(&db).unwrap()[0].key, plan.key);
    db.with_connection(|conn| {
        let pair: (i64, i64) = conn
            .query_row(
                "SELECT memory_id,survivor_id FROM keeper_verdicts",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(pair, (1, 2));
        assert_eq!(
            conn.query_row(
                "SELECT charged_count FROM keeper_daily_slot_counts",
                [],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
            2
        );
    });
}

#[tokio::test]
async fn first_route_halves_before_charging_and_retains_the_other_half() {
    first_route_halves(false).await;
}

#[tokio::test]
async fn keeper_uses_resolved_limits_before_charging_a_batch() {
    first_route_halves(true).await;
}

async fn first_route_halves(resolved: bool) {
    use cortexkit_role_routing::limits::{LimitFrom, LimitSource, ResolvedLimits};

    let scratch = tempfile::tempdir().unwrap();
    let pass = pass(scratch.path(), false).await;
    let db = store(scratch.path());
    let body = "Very large mechanical fixtures occupy space. ".repeat(1_200);
    memory(&db, 1, "project", &pass.project, &format!("One: {body}"));
    memory(&db, 2, "project", &pass.project, &format!("Two: {body}"));
    let plan = reserve(&db, "split", &pass.project, &pass.folder, day(10), [1, 2])
        .unwrap()
        .remove(0);
    let mut client = client(&["p/a"], &[Ends::Reply("noted")]);
    // Choose a window between the one-block and two-block sizes, with room
    // for the small headers and context of the fixture.
    let system = include_str!(
        "../../../../../mc-module/profiles/memory-swe/prompts/dreamer/keeper/system.md"
    );
    let double = body.repeat(2);
    let counter = crate::count::Counter::for_model(Some("p/a"));
    let chosen = (5_000..200_000)
        .step_by(2_000)
        .find(|&context_window| {
            let window = Window {
                counter,
                context_window,
            };
            let with_headers = format!("{}{}", body, " small headers ".repeat(200));
            window.admits(1_000, system, &with_headers) && !window.admits(1_000, system, &double)
        })
        .unwrap();
    if resolved {
        client.resolved_limits = Some(
            ResolvedLimits::new()
                .with_context_tokens(chosen, LimitSource::new(LimitFrom::Rule))
                .with_output_tokens(1_000, LimitSource::new(LimitFrom::Rule)),
        );
    } else {
        client.max_output = Some(1_000);
        client.route_windows.insert("p/a", chosen);
    }
    let end = run_session(
        &client,
        db.clone(),
        pass.clone(),
        plan.key.clone(),
        &AFT,
        options(),
    )
    .await
    .unwrap();
    assert!(end.started, "{:?}", end.result);
    end.result.unwrap().unwrap();
    assert_eq!(
        client.sends.lock().unwrap()[0].1.runner_params["generation"]["max_output_tokens"],
        1_000
    );
    let second = planned(&db, "split").unwrap();
    assert_eq!(
        second,
        vec![Planned {
            key: Key {
                run: "split".into(),
                index: 1
            },
            ids: vec![2]
        }]
    );
    assert_eq!(
        reserve(
            &db,
            "next",
            "fixture-project",
            &pass.folder,
            day(11),
            [1, 2, 3]
        )
        .unwrap()[0]
            .ids,
        [3]
    );
    assert_eq!(
        db.with_connection(|conn| conn.query_row(
            "SELECT charged_count FROM keeper_daily_slot_counts",
            [],
            |r| r.get::<_, i64>(0)
        ))
        .unwrap(),
        1
    );
}

#[tokio::test]
async fn too_large_is_listed_once_until_the_revision_or_deferral_changes() {
    let scratch = tempfile::tempdir().unwrap();
    let pass = pass(scratch.path(), false).await;
    let db = store(scratch.path());
    memory(
        &db,
        1,
        "project",
        &pass.project,
        "A memory that cannot fit on this route.",
    );
    let plan = reserve(&db, "large", &pass.project, &pass.folder, day(10), [1])
        .unwrap()
        .remove(0);
    let mut client = client(&["p/a"], &[]);
    client.route_windows.insert("p/a", 1_000);
    let end = run_session(&client, db.clone(), pass.clone(), plan.key, &AFT, options())
        .await
        .unwrap();
    assert!(!end.started);
    assert!(client.sends.lock().unwrap().is_empty());
    drop(db);
    let db = ContextDb::open(&scratch.path().join("context.db")).unwrap();
    assert!(
        reserve(&db, "tomorrow", &pass.project, &pass.folder, day(11), [1])
            .unwrap()
            .is_empty()
    );
    db.with_connection(|conn| {
        assert_eq!(
            conn.query_row("SELECT COUNT(*) FROM keeper_list_items", [], |r| r
                .get::<_, i64>(0))
                .unwrap(),
            1
        );
        assert_eq!(
            conn.query_row("SELECT next_look_date FROM keeper_memory_state", [], |r| {
                r.get::<_, String>(0)
            })
            .unwrap(),
            "2026-12-24"
        );
        conn.execute(
            "UPDATE memories SET content='short',revision=revision+1 WHERE id=1",
            [],
        )
        .unwrap();
    });
    assert_eq!(
        reserve(&db, "tomorrow", &pass.project, &pass.folder, day(11), [1]).unwrap()[0].ids,
        [1]
    );
}

#[tokio::test]
async fn backfill_only_reads_visible_project_memories_with_the_configured_model() {
    let scratch = tempfile::tempdir().unwrap();
    let db = store(scratch.path());
    memory(&db, 1, "project", "p", "rewritten without a vector");
    memory(&db, 2, "project", "p", "right-model candidate");
    memory(&db, 3, "project", "p", "wrong-model candidate");
    memory(&db, 4, "workspace", "elsewhere", "another workspace");
    memory(&db, 5, "workspace", "ours", "our workspace");
    memory(&db, 6, "agent", "p", "agent memory");
    memory(&db, 7, "project", "p", "private memory");
    db.with_connection(|conn| {
        conn.execute("UPDATE memories SET sensitive=1 WHERE id=7", [])
            .unwrap();
        for (id, model) in [(2, "model"), (3, "other-model"), (4, "model"), (5, "model")] {
            conn.execute(
                "INSERT INTO memory_embeddings(memory_id,model_id,embedding) VALUES(?1,?2,?3)",
                params![id, model, embedding::encode(&[1., 0.])],
            )
            .unwrap();
        }
    });
    let stop = tokio::time::Instant::now() + DEADLINE;
    let reader = Default::default();
    backfill_with(&db, "p", &reader, "model", stop, |texts| {
        assert_eq!(
            texts,
            ["rewritten without a vector", "wrong-model candidate"]
        );
        std::future::ready(None)
    })
    .await
    .unwrap();
    let load = || {
        db.with_connection(|conn| {
            candidates(
                conn,
                "p",
                &reader,
                Some("model"),
                crate::memory_writes::now_ms(),
            )
        })
        .unwrap()
    };
    let rows = load();
    assert!(rows[&1].vector.is_none());
    assert!(rows[&3].vector.is_none());
    assert_eq!(rows.keys().copied().collect::<Vec<_>>(), [1, 2, 3]);
    assert!(neighbours(&[1], &rows).related.is_empty());
    backfill_with(&db, "p", &reader, "model", stop, |texts| {
        assert_eq!(
            texts,
            ["rewritten without a vector", "wrong-model candidate"]
        );
        std::future::ready(Some(vec![Some(vec![1., 0.]), None]))
    })
    .await
    .unwrap();
    let rows = load();
    assert_eq!(neighbours(&[1], &rows).related[&1], [2]);
}

pub async fn account_wait_releases_an_unsent_plan_but_leaves_a_paid_submit_for_finalization(
    install: fn(&mut Client),
) {
    let scratch = tempfile::tempdir().unwrap();
    let pass = pass(scratch.path(), false).await;
    let db = store(scratch.path());
    memory(&db, 1, "project", &pass.project, "Current rule.");
    memory(&db, 2, "project", &pass.project, "Another current rule.");
    let plan = reserve(&db, "wait", &pass.project, &pass.folder, day(10), [1, 2])
        .unwrap()
        .remove(0);
    let before = client(&["p/a"], &[]).with_transport(install);
    before
        .send_errors
        .lock()
        .unwrap()
        .push_back(crate::dreamer::run::tests::long_account_limit());
    let result = run_session(&before, db.clone(), pass.clone(), plan.key, &AFT, options())
        .await
        .unwrap();
    assert!(!result.started);
    assert!(matches!(
        result.result,
        Some(Err(TaskError::AccountWait { .. }))
    ));
    assert!(recover_started(&db).unwrap().is_empty());
    let retry = reserve(&db, "wait", &pass.project, &pass.folder, day(10), [1, 2])
        .unwrap()
        .remove(0);
    assert_eq!(retry.ids, [1, 2]);
    let calls = vec![submit(retire(1, "memory", "2"))];
    let reset = crate::memory_writes::now_ms() as u64 + 3_600_000;
    let after = client(
        &["p/a"],
        &[Ends::KeeperTools(
            calls,
            Box::new(Ends::SpentFull(reset, 50)),
        )],
    )
    .with_transport(install);
    let result = run_session(
        &after,
        db.clone(),
        pass.clone(),
        retry.key.clone(),
        &AFT,
        options(),
    )
    .await
    .unwrap();
    assert!(result.started);
    assert!(matches!(
        result.result,
        Some(Err(TaskError::AccountWait { .. }))
    ));
    assert_eq!(recover_started(&db).unwrap()[0].key, retry.key);
    assert_eq!(
        db.with_connection(|conn| conn.query_row(
            "SELECT memory_id FROM keeper_verdicts",
            [],
            |r| r.get::<_, i64>(0)
        ))
        .unwrap(),
        1
    );
}

/// A run that a spending limit holds before its first step reviewed
/// nothing, so its memories stay available to a later session of the night.
/// After a step they are spent, whatever stopped the run.
#[tokio::test]
async fn a_spending_limit_releases_the_plan_only_before_the_first_step() {
    use cortexkit_role_llm_runner::run::{states, RunStatus};

    for steps in [0, 1] {
        let scratch = tempfile::tempdir().unwrap();
        let pass = pass(scratch.path(), false).await;
        let db = store(scratch.path());
        memory(&db, 1, "project", &pass.project, "Current rule.");
        let plan = reserve(&db, "limit", &pass.project, &pass.folder, day(10), [1])
            .unwrap()
            .remove(0);
        let reset = crate::memory_writes::now_ms() + 3_600_000;
        let mut paused = crate::summary::spend_limit_fixture::paused(reset, None);
        let mut usage = cortexkit_role_llm_runner::usage::RunUsage::default();
        usage.steps = steps;
        paused.usage = Some(usage);
        let mut client = client(&["p/a"], &[Ends::Result(Box::new(paused))]);
        client.status = Some(RunStatus::new(states::PAUSED));
        let end = run_session(&client, db.clone(), pass, plan.key, &AFT, options())
            .await
            .unwrap();
        assert!(matches!(
            end.result,
            Some(Err(TaskError::AccountWait { .. }))
        ));
        assert_eq!(end.started, steps > 0, "after {steps} steps");
        assert_eq!(client.cancels.lock().unwrap().len(), 1);
    }
}

#[tokio::test]
async fn keeper_refund_retains_a_charge_detached_by_hard_deletion() {
    let scratch = tempfile::tempdir().unwrap();
    let pass = pass(scratch.path(), false).await;
    let db = store(scratch.path());
    memory(
        &db,
        1,
        "project",
        &pass.project,
        "Previously reviewed rule.",
    );
    memory(&db, 2, "project", &pass.project, "Rule to review.");
    db.with_connection(|conn| {
        conn.execute(
            "INSERT INTO keeper_daily_slots(project_id,pass_date,memory_id) VALUES (?1,?2,1)",
            params![pass.project, day(10).to_string()],
        )
        .unwrap();
        conn.execute("DELETE FROM memories WHERE id=1", []).unwrap();
    });
    let plan = reserve(&db, "refused", &pass.project, &pass.folder, day(10), [2])
        .unwrap()
        .remove(0);
    let client = client(&["p/a"], &[]);
    client
        .send_errors
        .lock()
        .unwrap()
        .push_back(crate::dreamer::run::tests::long_account_limit());
    let end = run_session(&client, db.clone(), pass, plan.key, &AFT, options())
        .await
        .unwrap();
    assert!(!end.started);
    assert!(matches!(
        end.result,
        Some(Err(TaskError::AccountWait { .. }))
    ));
    let counts = db.with_connection(|conn| {
        conn.query_row(
            "SELECT (SELECT count(*) FROM keeper_daily_slots),
                    (SELECT COALESCE(sum(charged_count),0) FROM keeper_daily_slot_counts)",
            [],
            |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)),
        )
        .unwrap()
    });
    assert_eq!(counts, (0, 1), "slot rows, charges");
}

#[tokio::test]
async fn refused_fallback_does_not_refund_an_accepted_send_with_unknown_usage() {
    use cortexkit_role_llm_runner::send::{SendReply, REASON_HOST_REFUSED};

    let scratch = tempfile::tempdir().unwrap();
    let pass = pass(scratch.path(), false).await;
    let db = store(scratch.path());
    memory(&db, 1, "project", &pass.project, "Current rule.");
    let plan = reserve(&db, "unknown", &pass.project, &pass.folder, day(10), [1])
        .unwrap()
        .remove(0);
    let client = client(&["p/a", "p/b"], &[Ends::Error("usage not reported")]);
    let mut accepted = SendReply::new("active");
    accepted.run_id = Some("run".into());
    let mut refused = SendReply::new("not_delivered");
    refused.reason = Some(REASON_HOST_REFUSED.into());
    *client.send_replies.lock().unwrap() = [accepted, refused].into();

    let end = run_session(&client, db.clone(), pass, plan.key, &AFT, options())
        .await
        .unwrap();
    assert_eq!(client.sends.lock().unwrap().len(), 2);
    assert!(end.started);
    assert!(matches!(
        end.result,
        Some(Err(TaskError::Failed { usage: None, .. }))
    ));
    assert_eq!(
        db.with_connection(|conn| conn.query_row(
            "SELECT charged_count FROM keeper_daily_slot_counts",
            [],
            |row| row.get::<_, i64>(0),
        ))
        .unwrap(),
        1,
    );
}

#[tokio::test]
async fn a_run_the_provider_refused_before_any_step_gives_its_slots_back() {
    use cortexkit_role_llm_runner::run::{states, RunError, RunResult};
    use cortexkit_role_llm_runner::usage::RunUsage;

    let scratch = tempfile::tempdir().unwrap();
    let pass = pass(scratch.path(), false).await;
    let db = store(scratch.path());
    memory(&db, 1, "project", &pass.project, "Current rule.");
    let plan = reserve(&db, "invalid", &pass.project, &pass.folder, day(10), [1])
        .unwrap()
        .remove(0);
    // The shape of the 12 Dec live failure: Anthropic refused the request
    // (a tool schema it doesn't accept), so the run ended with zero steps.
    let mut refused = RunResult::new("run", states::ERROR);
    refused.error = Some(RunError::new(
        "permanent",
        "400: input_schema does not support oneOf at the top level",
        "request_invalid",
    ));
    refused.usage = Some(RunUsage::default());
    let client = client(&["p/a"], &[Ends::Result(Box::new(refused))]);

    let end = run_session(&client, db.clone(), pass, plan.key, &AFT, options())
        .await
        .unwrap();
    assert!(matches!(end.result, Some(Err(_))));
    let counts = db.with_connection(|conn| {
        conn.query_row(
            "SELECT (SELECT count(*) FROM keeper_daily_slots),
                    (SELECT COALESCE(sum(charged_count),0) FROM keeper_daily_slot_counts)",
            [],
            |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)),
        )
        .unwrap()
    });
    assert_eq!(counts, (0, 0), "slot rows, charges");
}

pub async fn fallback_sees_only_unjudged_memories_and_carried_facts(install: fn(&mut Client)) {
    let scratch = tempfile::tempdir().unwrap();
    let pass = pass(scratch.path(), false).await;
    let db = store(scratch.path());
    memory(&db, 1, "project", &pass.project, "First memory.");
    memory(&db, 2, "project", &pass.project, "Second memory.");
    let plan = reserve(&db, "facts", &pass.project, &pass.folder, day(10), [1, 2])
        .unwrap()
        .remove(0);
    let calls = vec![
        json!({"name":"submit","arguments":{"verdicts":[retire(1,"memory","2")],"facts":[{
            "subject":"Nightly jobs","change":"They moved off legacy hosts.","when":"2026-01-01","ref":"main/same.txt:1"
        }]}}),
    ];
    let client = client(
        &["p/a", "p/b"],
        &[
            Ends::KeeperTools(calls, Box::new(Ends::Error("broken route"))),
            Ends::Reply("done"),
        ],
    )
    .with_transport(install);
    let result = run_session(
        &client,
        db.clone(),
        pass.clone(),
        plan.key.clone(),
        &AFT,
        options(),
    )
    .await
    .unwrap();
    assert!(result.started);
    assert_eq!(result.result.unwrap().unwrap().model.model, "b");
    let request = serde_json::to_value(&client.sends.lock().unwrap()[1].1).unwrap();
    let prompt = request["prompt"].as_str().unwrap();
    assert!(!prompt.contains("### Memory 1"));
    assert!(prompt.contains("### Memory 2"));
    assert!(prompt.contains("Nightly jobs: They moved off legacy hosts."));
    let bound: String = db
        .with_connection(|conn| {
            conn.query_row(
                "SELECT facts_json FROM keeper_sessions WHERE run_id='facts'",
                [],
                |r| r.get(0),
            )
        })
        .unwrap();
    let stored: Value = serde_json::from_str(&bound).unwrap();
    assert_eq!(stored["pack_digest"], options().profile.digest);
    assert_eq!(
        db.with_connection(|conn| conn.query_row(
            "SELECT charged_count FROM keeper_daily_slot_counts",
            [],
            |r| r.get::<_, i64>(0)
        ))
        .unwrap(),
        2
    );
}

#[test]
fn resumed_keeper_drops_facts_from_other_packs_and_unbound_facts_once() {
    let scratch = tempfile::tempdir().unwrap();
    let db = store(scratch.path());
    let fact = |subject| {
        json!({"subject":subject,"change":"Evidence from earlier work.",
        "when":"2026-01-01","ref":"main/same.txt:1"})
    };
    let wrong = json!({"pack_digest":"old-pack","facts":[fact("Wrong pack")]});
    let legacy = json!([fact("Unbound")]);
    let right = json!({"pack_digest":"same-pack","facts":[fact("Same pack")]});
    db.with_connection(|conn| -> rusqlite::Result<()> {
        conn.execute("INSERT INTO keeper_passes (run_id,project_id,pass_date,project_folder) VALUES ('resume','p','2026-12-10','/no-project-setup')", [])?;
        for (index, value) in [wrong, legacy, right].into_iter().enumerate() {
            conn.execute("INSERT INTO keeper_sessions (run_id,session_index,status,facts_json) VALUES ('resume',?1,'finalized',?2)", params![index as i64, value.to_string()])?;
        }
        Ok(())
    }).unwrap();
    let load = |digest| atomic(&db, |tx| carried::load(tx, "resume", digest)).unwrap();
    let (facts, notice) = load("same-pack");
    assert_eq!(
        facts
            .iter()
            .map(|fact| fact.subject.as_str())
            .collect::<Vec<_>>(),
        ["Same pack"]
    );
    assert_eq!(notice, Some(2));
    assert!(
        load("old-pack").0.is_empty(),
        "discarded facts must not return"
    );
    assert!(
        load("same-pack").0.is_empty(),
        "the second change discarded these too"
    );
    assert_eq!(
        load("new-pack").1,
        None,
        "the pass logs the discard only once"
    );
}

#[test]
fn opaque_history_refs_do_not_need_a_separate_session_field() {
    use crate::search::lab::{history_read, History};
    let scratch = tempfile::tempdir().unwrap();
    let db = store(scratch.path());
    db.with_connection(|conn| -> rusqlite::Result<()> {
        for (session,title) in [("first","First stored ruling"),("second","Second stored ruling")] {
            conn.execute("INSERT INTO session_projects(session_id,harness,project_path,updated_at) VALUES (?1,'mock','p',1)",[session])?;
            conn.execute("INSERT INTO compartments(session_id,harness,sequence,start_message,end_message,title,content,created_at)
              VALUES (?1,'mock',1,1,4,?2,?2,2000)",params![session,title])?;
        }
        Ok(())
    }).unwrap();
    db.with_connection(|conn| {
        let history = History::for_keeper(conn, "p").unwrap();
        let scope = &history.scope;
        assert!(scope.labels().is_none() && scope.legend().is_none());
        let first = history_read(conn, "p", scope, &json!({"ref":"s1:1-4"})).unwrap();
        let second = history_read(conn, "p", scope, &json!({"ref":"s2:1-4"})).unwrap();
        assert!(first.text.contains("First stored ruling"));
        assert!(second.text.contains("Second stored ruling"));
        assert_eq!(
            scope.citation(conn, "p", "history:s2:1-4").unwrap(),
            "s2:1-4"
        );
        assert!(history_read(conn, "p", scope, &json!({"ref":"1-4"})).is_err());
        assert!(history_read(
            conn,
            "p",
            scope,
            &json!({"session":"s2","from":"1970-01-01","to":"1970-01-02"})
        )
        .is_err());
    });
}

pub async fn submit_normalization_accepts_history_refs_in_the_keeper(install: fn(&mut Client)) {
    for labelled in [false, true] {
        let scratch = tempfile::tempdir().unwrap();
        let root = canonicalize_for_git(scratch.path()).unwrap();
        let pass = pass(&root, false).await;
        let db = store(&root);
        for id in 1..=4 {
            memory(&db, id, "project", &pass.project, &format!("Rule {id}."));
        }
        db.with_connection(|conn| -> rusqlite::Result<()> {
            for session in ["source", "other"].into_iter().take(1 + usize::from(labelled)) {
                conn.execute("INSERT INTO session_projects(session_id,harness,project_path,updated_at) VALUES (?1,'mock',?2,1)",params![session,pass.project])?;
                conn.execute("INSERT INTO compartments(session_id,harness,sequence,start_message,end_message,title,content,created_at)
                  VALUES (?1,'mock',1,1,4,'Ruling','The change was approved.',?2)",params![session,if session == "source" { 1000 } else { 2000 }])?;
            }
            conn.execute("INSERT INTO message_history_fts(session_id,message_ordinal,message_id,role,content)
              VALUES ('source',12,'source-12','user','This is the new rule.')", [])?;
            conn.execute("INSERT INTO message_fts_rowid_map(session_id,message_ordinal,fts_rowid,message_time_ms)
              VALUES ('source',12,?1,1000)", [conn.last_insert_rowid()])?;
            Ok(())
        }).unwrap();
        let plan = reserve(
            &db,
            "history-citations",
            &pass.project,
            &pass.folder,
            day(10),
            1..=4,
        )
        .unwrap()
        .remove(0);
        let label = if labelled { "s1:" } else { "" };
        let range = format!("{label}1-4");
        let person = format!("{label}12");
        let canonical_range = format!("history:{range}");
        let canonical_person = format!("history:{person}");
        let calls = vec![
            submit(retire(1, "history", &range)),
            submit(retire(1, "history", &format!("{label}bad-range"))),
            json!({"name":"history_read","arguments":{"ref":range}}),
            json!({"name":"history_read","arguments":{"ref":person}}),
            submit(retire(1, "history", &range)),
            submit(retire(2, "history", &canonical_range)),
            submit(retire(3, "history", &person)),
            submit(retire(4, "history", &canonical_person)),
        ];
        let client = client(
            &["p/a"],
            &[Ends::KeeperTools(calls, Box::new(Ends::Reply("done")))],
        )
        .with_transport(install);
        let end = run_session(&client, db.clone(), pass, plan.key, &AFT, options())
            .await
            .unwrap();
        end.result.unwrap().unwrap();
        let results = client.lab_tool_results.lock().unwrap();
        let text = |index: usize| results[index]["content"][0]["text"].as_str().unwrap();
        assert!(
            text(0).contains(&format!(
                "you cited history ref {range} but did not open it"
            )),
            "{}",
            text(0)
        );
        assert!(
            text(1).contains("history evidence ref")
                && text(1).contains("<start>-<end>")
                && text(1).contains("<number>")
                && !text(1).contains("history_read"),
            "{}",
            text(1)
        );
        let saved = db.with_connection(|conn| {
            conn.prepare("SELECT json_extract(verdict_json,'$.evidence[0].ref') FROM keeper_verdicts ORDER BY memory_id")
                .unwrap().query_map([], |row| row.get::<_, String>(0)).unwrap()
                .collect::<rusqlite::Result<Vec<_>>>().unwrap()
        });
        assert_eq!(
            saved,
            [
                canonical_range.clone(),
                canonical_range,
                canonical_person.clone(),
                canonical_person
            ]
        );
    }
}

pub async fn keeper_counts_a_differently_written_ref_as_the_summary_it_names(
    install: fn(&mut Client),
) {
    let scratch = tempfile::tempdir().unwrap();
    let root = canonicalize_for_git(scratch.path()).unwrap();
    let pass = pass(&root, false).await;
    let db = store(&root);
    for id in 1..=2 {
        memory(&db, id, "project", &pass.project, &format!("Rule {id}."));
    }
    db.with_connection(|conn| -> rusqlite::Result<()> {
        for (session, project, ranges) in [
            ("source", pass.project.as_str(), &[(1, 4), (5, 8)][..]),
            ("other", &pass.project, &[(1, 4)]),
            ("outside", "other-project", &[(5, 8), (50, 59)]),
        ] {
            conn.execute("INSERT INTO session_projects(session_id,harness,project_path,updated_at) VALUES (?1,'mock',?2,1)", params![session, project])?;
            for (start, end) in ranges {
                conn.execute("INSERT INTO compartments(session_id,harness,sequence,start_message,end_message,title,content,created_at)
                  VALUES (?1,'mock',?2,?2,?3,'Ruling','The change was approved.',?4)", params![session, start, end, if session == "source" { 1000 } else { 2000 }])?;
            }
        }
        conn.execute("UPDATE memories SET source_session_id='source', source_ordinals_json='[[5,8]]' WHERE id=2", [])?;
        Ok(())
    })
    .unwrap();
    let plan = reserve(
        &db,
        "written-refs",
        &pass.project,
        &pass.folder,
        day(10),
        1..=2,
    )
    .unwrap()
    .remove(0);
    let mut on_record = retire(2, "history", "s2:5-8");
    on_record["proof"] = json!("record");
    let mut uncited = on_record.clone();
    uncited["evidence"] = json!([]);
    let calls = vec![
        submit(retire(1, "history", "5-8")),
        submit(uncited),
        submit(retire(1, "history", "1-4")),
        submit(retire(1, "history", "3-6")),
        submit(retire(1, "history", "50-59")),
        json!({"name":"history_read","arguments":{"ref":"s2:5-8"}}),
        submit(retire(1, "history", "history:5-8")),
        submit(on_record),
    ];
    let client = client(
        &["p/a"],
        &[Ends::KeeperTools(calls, Box::new(Ends::Reply("done")))],
    )
    .with_transport(install);
    let end = run_session(&client, db.clone(), pass, plan.key, &AFT, options())
        .await
        .unwrap();
    end.result.unwrap().unwrap();
    let results = client.lab_tool_results.lock().unwrap();
    for (index, reason) in [
        (0, "you cited history ref s1:5-8 but did not open it"),
        (1, "read this memory's origin summary (s1:5-8)"),
        (2, "use one of these refs: s1:1-4, s2:1-4"),
        (
            3,
            "Stored summaries that overlap them: s1:1-4, s1:5-8, s2:1-4",
        ),
        (4, "no stored summary covers any of these messages"),
        (5, "ref=s1:5-8 "),
    ] {
        let text = results[index]["content"][0]["text"].as_str().unwrap();
        assert!(text.contains(reason), "call {index}: {text}");
    }
    let saved = db.with_connection(|conn| {
        conn.prepare("SELECT json_extract(verdict_json,'$.evidence[0].ref') FROM keeper_verdicts ORDER BY memory_id")
            .unwrap().query_map([], |row| row.get::<_, String>(0)).unwrap()
            .collect::<rusqlite::Result<Vec<_>>>().unwrap()
    });
    assert_eq!(saved, ["history:s1:5-8", "history:s1:5-8"]);
}

/// The nightly keeper and the lab share the length rule but save verdicts
/// through different code, so the lab's tests don't cover what is stored here.
pub async fn keeper_stores_a_long_check_as_one_shortened_line(install: fn(&mut Client)) {
    let tmp = tempfile::tempdir().unwrap();
    let pass = pass(tmp.path(), false).await;
    let db = store(tmp.path());
    for id in 1..=2 {
        memory(&db, id, "project", &pass.project, &format!("Rule {id}."));
    }
    let plan = reserve(&db, "checked", &pass.project, &pass.folder, day(10), 1..=2)
        .unwrap()
        .remove(0);
    let keep = |id: i64, checked: &str| {
        submit(
            json!({"id":id,"verdict":"keep","confidence":91,"proof":"code","evidence":[],
            "checked":checked,"note":"Still true."}),
        )
    };
    let client = client(
        &["p/a"],
        &[Ends::KeeperTools(
            vec![
                keep(1, "Read the first file.\nIt still says so."),
                keep(2, &"word ".repeat(200)),
            ],
            Box::new(Ends::Reply("done")),
        )],
    )
    .with_transport(install);
    let end = run_session(&client, db.clone(), pass, plan.key, &AFT, options())
        .await
        .unwrap();
    end.result.unwrap().unwrap();
    let saved = db.with_connection(|conn| {
        conn.prepare(
            "SELECT json_extract(verdict_json,'$.checked') FROM keeper_verdicts ORDER BY memory_id",
        )
        .unwrap()
        .query_map([], |row| row.get::<_, String>(0))
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap()
    });
    assert_eq!(saved[0], "Read the first file. It still says so.");
    assert!(saved[1].chars().count() <= 600, "{}", saved[1].len());
    assert!(saved[1].ends_with("word…"), "{}", saved[1]);
}

async fn history_attempt(scratch: &Path) -> (Arc<ContextDb>, Arc<Attempt>, Child) {
    let db = store(scratch);
    let (attempt, child) = history_attempt_on(scratch, &db).await;
    (db, attempt, child)
}

async fn history_attempt_on(scratch: &Path, db: &Arc<ContextDb>) -> (Arc<Attempt>, Child) {
    let pass = pass(scratch, false).await;
    db.with_connection(|conn| {
        conn.execute(
            "INSERT OR IGNORE INTO session_projects(session_id,harness,project_path,updated_at) VALUES ('history','mock',?1,1)",
            [&pass.project],
        )
    }).unwrap();
    let child = Child {
        session: cortexkit_role_compaction::read::SessionRef::new(
            "broca",
            "broca",
            scratch.to_str().unwrap(),
        ),
        payer: crate::client::Payer::Unnamed,
        project_root: None,
    };
    let history = db
        .with_connection(|conn| History::for_keeper(conn, &pass.project))
        .unwrap();
    let session = Session {
        db: db.clone(),
        pass,
        key: Key {
            run: "history".into(),
            index: 0,
        },
        options: options(),
        bench: None,
        deadline: tokio::time::Instant::now() + DEADLINE,
        deadline_ms: i64::MAX,
    };
    let memories = frozen::Memories {
        text: String::new(),
        origins: BTreeMap::new(),
        created: BTreeMap::new(),
        origins_outside_scope: 0,
    };
    let attempt = Arc::new(Attempt::new(
        &session,
        child.clone(),
        json!({}),
        Vec::new(),
        history,
        memories,
        Vec::new(),
    ));
    (attempt, child)
}

#[tokio::test]
async fn keeper_reader_quota_tracks_registered_sessions_and_preserves_live_slots() {
    let scratch = tempfile::tempdir().unwrap();
    let db = store(scratch.path());
    let mut registered = Vec::new();
    for i in 0..5 {
        let project = scratch.path().join(i.to_string());
        std::fs::create_dir(&project).unwrap();
        let (attempt, child) = history_attempt_on(&project, &db).await;
        registered.push(attempt.register(&child).unwrap());
    }

    fn hold(db: &ContextDb, count: usize, saturated: &mut impl FnMut()) {
        if count == 0 {
            saturated();
        } else {
            db.with_keeper_search_reader_until(
                std::time::Instant::now() + Duration::from_secs(2),
                |_, _| hold(db, count - 1, saturated),
            )
            .expect("a registered keeper should have a reader within its quota");
        }
    }
    let mut check_saturated = || {
        let excess = db.with_keeper_search_reader_until(
            std::time::Instant::now() + Duration::from_millis(50),
            |_, _| (),
        );
        assert!(excess.is_none(), "keeper used a reserved live reader");
    };

    hold(&db, 6, &mut || {
        check_saturated();
        // Even while in-flight keeper reads drain after their sessions leave,
        // both live readers can acquire a snapshot.
        registered.truncate(1);
        check_saturated();
        let workers_db = db.clone();
        let (send, received) = std::sync::mpsc::channel();
        let live = std::thread::spawn(move || {
            workers_db.with_search_reader(|first, _| {
                workers_db.with_search_reader(|second, _| {
                    send.send(
                        first.is_readonly("main").unwrap() && second.is_readonly("main").unwrap(),
                    )
                    .unwrap();
                })
            });
        });
        assert!(received
            .recv_timeout(Duration::from_secs(2))
            .expect("the two reserved live readers should answer"));
        live.join().unwrap();
    });
    hold(&db, 2, &mut check_saturated);
}

#[tokio::test]
async fn keeper_history_search_does_not_hold_the_shared_connection() {
    let scratch = tempfile::tempdir().unwrap();
    let (db, attempt, child) = history_attempt(scratch.path()).await;
    let _active = attempt.register(&child).unwrap();
    let pause = db.pause_next_search_read();
    let search = tokio::spawn(async move {
        attempt
            .tool(
                &child.session,
                "history_search",
                json!({"query": "ruling"}),
                None,
            )
            .await
    });
    tokio::task::spawn_blocking(move || {
        pause
            .reached
            .recv_timeout(Duration::from_secs(2))
            .expect("keeper history_search did not reach the search reader");
        let (send, received) = std::sync::mpsc::channel();
        let shared = std::thread::spawn(move || {
            let value = db
                .with_connection(|conn| conn.query_row("SELECT 7", [], |row| row.get::<_, i64>(0)));
            let _ = send.send(value);
        });
        let value = received.recv_timeout(Duration::from_secs(2));
        drop(pause.release);
        shared.join().unwrap();
        assert_eq!(
            value
                .expect("the shared connection waited for keeper history_search")
                .unwrap(),
            7
        );
    })
    .await
    .unwrap();
    search.await.unwrap().unwrap();
}

#[tokio::test]
async fn keeper_history_search_interrupts_sql_and_returns_its_reader() {
    let scratch = tempfile::tempdir().unwrap();
    let (db, attempt, child) = history_attempt(scratch.path()).await;
    let _active = attempt.register(&child).unwrap();
    // The history copy reads this watermark. The view spends its time in
    // one SQLite statement, so checks between rows cannot stop it.
    db.with_connection(|conn| {
        conn.execute_batch(
            "DROP TABLE message_history_index;
         CREATE VIEW message_history_index AS SELECT 'history' AS session_id,
          (WITH RECURSIVE n(x) AS (SELECT 0 UNION ALL SELECT x+1 FROM n WHERE x<50000000)
           SELECT sum(x) FROM n) AS last_indexed_ordinal, 0 AS dirty_floor_ordinal;",
        )
    })
    .unwrap();
    db.with_keeper_search_reader_until(
        std::time::Instant::now() + Duration::from_secs(2),
        |conn, _| {
            // Mark this connection so the follow-up read cannot pass on a new one.
            conn.pragma_update(None, "cache_size", -1234).unwrap();
        },
    )
    .unwrap();
    let timeout = Duration::from_millis(250);
    let elapsed = tokio::task::spawn_blocking(move || {
        let start = tokio::time::Instant::now();
        let result =
            attempt.history_search_until_for_test(&json!({"query":"ruling"}), start + timeout);
        assert_eq!(result, Err("history_search timed out".into()));
        start.elapsed()
    })
    .await
    .unwrap();
    assert!(
        elapsed < Duration::from_secs(2),
        "SQLite did not stop at the deadline: {elapsed:?}"
    );
    let read = db
        .with_keeper_search_reader_until(std::time::Instant::now() + timeout, |conn, _| {
            conn.pragma_query_one::<i64>(None, "cache_size")
        });
    assert_eq!(read.expect("reader was not returned").unwrap(), -1234);
}

fn history_rows(db: &ContextDb, numbers: std::ops::RangeInclusive<i64>) {
    db.with_connection(|conn| {
        for n in numbers {
            conn.execute(
                "INSERT INTO compartments(session_id,harness,sequence,start_message,end_message,title,content,created_at)
                 VALUES ('history','mock',?1,?1,?1,'Ruling '||?1,'The ruling was number '||?1,1)",
                [n],
            )?;
            conn.execute(
                "INSERT INTO message_history_fts(session_id,message_ordinal,message_id,role,content)
                 VALUES ('history',?1,'m'||?1,'user','My ruling '||?1)",
                [n],
            )?;
            conn.execute(
                "INSERT INTO message_fts_rowid_map VALUES ('history',?1,last_insert_rowid(),1000)",
                [n],
            )?;
        }
        Ok::<_, rusqlite::Error>(())
    })
    .unwrap();
}

#[tokio::test]
async fn keeper_history_searches_of_a_session_share_one_copy_that_ends_with_it() {
    let scratch = tempfile::tempdir().unwrap();
    let (db, attempt, child) = history_attempt(scratch.path()).await;
    history_rows(&db, 1..=9);
    let active = attempt.register(&child).unwrap();
    let search = |query: &str| {
        attempt.clone().tool(
            &child.session,
            "history_search",
            json!({ "query": query }),
            None,
        )
    };
    let read = || {
        let stop = crate::search::lab::Stop {
            deadline: std::time::Instant::now() + Duration::from_secs(5),
            message: "the copy was not given back",
        };
        attempt
            .history_copy()
            .with(stop, |copy| Ok(copy.rows_read()))
            .unwrap()
    };
    let first = search("ruling").await.unwrap();
    assert!(
        first.contains("My ruling 1") && first.contains("Ruling 1"),
        "{first}"
    );
    assert_eq!(read(), (9, 9));
    let (one, two) = tokio::join!(search("ruling 7"), search("number 3"));
    assert!(one.unwrap().contains("My ruling 7"));
    assert!(two.unwrap().contains("number 3"));
    assert_eq!(read(), (9, 9));

    // The chat is erased while the session runs.
    db.with_connection(|conn| {
        conn.execute_batch(
            "DELETE FROM message_history_fts; DELETE FROM message_fts_rowid_map;
             DELETE FROM compartments; DELETE FROM compartment_history_versions;",
        )
    })
    .unwrap();
    let erased = search("ruling").await.unwrap();
    assert!(!erased.contains("uling "), "{erased}");

    assert!(!attempt.history_copy().is_closed());
    drop(active);
    assert!(attempt.history_copy().is_closed());
}

pub async fn deadline_cancels_the_child_and_keeps_its_last_submit(install: fn(&mut Client)) {
    let scratch = tempfile::tempdir().unwrap();
    let pass = pass(scratch.path(), false).await;
    let db = store(scratch.path());
    memory(&db, 1, "project", &pass.project, "Current rule.");
    let plan = reserve(&db, "deadline", &pass.project, &pass.folder, day(10), [1])
        .unwrap()
        .remove(0);
    let entered = Arc::new(tokio::sync::Notify::new());
    let mut client = client(
        &["p/a"],
        &[Ends::KeeperTools(
            vec![submit(retire(1, "memory", "2"))],
            Box::new(Ends::HeldResult(entered.clone())),
        )],
    )
    .with_transport(install);
    client.status = Some(cortexkit_role_llm_runner::run::RunStatus::new("active"));
    let submitted = async {
        entered.notified().await;
        let child = client.sends.lock().unwrap()[0].0.clone();
        let route = crate::route::Route {
            session: child.session.clone(),
            project: None,
            workdir: child.project_root.clone(),
            paying_agent: None,
            chat_scope: None,
            agent_id: None,
        };
        let attempt = tools::current(&route).expect("the child is still current");
        let other = cortexkit_role_compaction::read::SessionRef::new(
            child.session.runner,
            child.session.harness,
            "another-child",
        );
        assert!(attempt
            .clone()
            .tool(
                &other,
                "submit",
                json!({"verdicts":[retire(1,"memory","2")]}),
                None,
            )
            .await
            .unwrap_err()
            .contains("no longer current"));
        tokio::time::pause();
        tokio::time::advance(DEADLINE + Duration::from_secs(1)).await;
        assert!(attempt
            .tool(
                &route.session,
                "submit",
                json!({"verdicts":[retire(1,"memory","2")]}),
                None,
            )
            .await
            .unwrap_err()
            .contains("no longer current"));
    };
    let (end, ()) = tokio::join!(
        run_session(&client, db.clone(), pass.clone(), plan.key, &AFT, options()),
        submitted
    );
    let end = end.unwrap();
    assert!(end.started);
    assert!(end
        .result
        .unwrap()
        .unwrap_err()
        .to_string()
        .contains("deadline"));
    assert_eq!(client.sends.lock().unwrap().len(), 1);
    assert!(!client.cancels.lock().unwrap().is_empty());
    let saved: String = db
        .with_connection(|conn| {
            conn.query_row("SELECT verdict_json FROM keeper_verdicts", [], |row| {
                row.get(0)
            })
        })
        .unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&saved).unwrap()["verdict"],
        "retire"
    );
}

#[test]
fn plans_reserve_daily_capacity_and_older_cohorts_survive_reopen_until_next_date() {
    let tmp = tempfile::tempdir().unwrap();
    let db = store(tmp.path());
    let day_one = reserve(&db, "first", "p", tmp.path(), day(10), 1..=240).unwrap();
    assert_eq!(
        day_one
            .iter()
            .map(|plan| plan.ids.len())
            .collect::<Vec<_>>(),
        [60; 4]
    );
    close_plan(&db, &day_one[0].key).unwrap();
    let retry = reserve(&db, "first", "p", tmp.path(), day(10), 1..=300).unwrap();
    assert_eq!(retry[0].ids, (1..=60).collect::<Vec<_>>());
    assert_eq!(retry[0].key.index, 4);
    drop(db);
    let reopened = ContextDb::open(&tmp.path().join("context.db")).unwrap();
    assert_eq!(planned(&reopened, "first").unwrap().len(), 4);
    let next = reserve(&reopened, "next", "p", tmp.path(), day(11), 1..=300).unwrap();
    assert_eq!(next[0].ids, (241..=300).collect::<Vec<_>>());
    assert!(planned(&reopened, "first").unwrap().is_empty());
    assert!(
        reserve(&reopened, "first", "p", tmp.path(), day(10), 1..=300)
            .unwrap()
            .is_empty()
    );
    let balanced = reserve(&reopened, "another", "p2", tmp.path(), day(11), 1..=130).unwrap();
    assert_eq!(
        balanced.iter().map(|p| p.ids.len()).collect::<Vec<_>>(),
        [44, 43, 43]
    );
}

fn candidate(created: i64, session: Option<&str>, workspace: bool, vector: &[f32]) -> Candidate {
    Candidate {
        text: frozen::RelatedMemory {
            category: "swe:architecture".into(),
            created,
            content: "A memory".into(),
            workspace,
        },
        session: session.map(str::to_owned),
        revision: 1,
        vector: Some(vector.to_vec()),
    }
}

#[test]
fn neighbours_use_distinct_matching_vectors_and_workspace_rules() {
    let rows = BTreeMap::from([
        (1, candidate(5_000, Some("source"), false, &[1., 0.])),
        (2, candidate(7_000, Some("source"), false, &[0.6, 0.8])),
        (3, candidate(7_001, Some("source"), false, &[0.9, 0.1])),
        (4, candidate(5_000, Some("source"), true, &[1., 0.])),
        (5, candidate(5_000, Some("source"), false, &[0.4, 0.9])),
        (6, candidate(5_000, Some("source"), false, &[1., 0.])),
    ]);
    let lists = neighbours(&[1, 6], &rows);
    assert_eq!(lists.twins[&1], [6, 2]);
    assert_eq!(lists.related[&1], [4, 3]);
    let sparse = BTreeMap::from([
        (1, candidate(1, None, false, &[1., 0.])),
        (
            7,
            Candidate {
                vector: None,
                ..candidate(1, None, false, &[1., 0.])
            },
        ),
    ]);
    let lists = neighbours(&[1, 7], &sparse);
    assert!(lists.twins[&1].is_empty() && lists.related[&1].is_empty());
    assert!(!lists.twins.contains_key(&7) && !lists.related.contains_key(&7));
}
