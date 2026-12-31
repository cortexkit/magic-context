use std::io;
use std::time::{Duration, Instant};

use super::*;

struct Rehearsal {
    journal: Journal,
    chats: BTreeMap<String, Vec<Value>>,
    projects: Mutex<BTreeMap<String, String>>,
    old: PathBuf,
    opencode1_index: PathBuf,
    lists: super::lists::SealedList,
}

#[async_trait::async_trait]
impl Personal for Rehearsal {
    fn hold(
        &self,
        source: (String, String),
        move_id: &str,
        claim: ImportClaim,
    ) -> Result<Option<ImportGuard>, Refusal> {
        hold(&self.journal, source, move_id, claim)
    }

    async fn personal(&self, method: &str, params: &Value) -> Result<Vec<u8>, ClientError> {
        self.lists.answer(method, params, |harness, session| {
            let folder = self.chats[harness]
                .iter()
                .find(|chat| chat["session"] == session)
                .and_then(|chat| chat["folder"].as_str())
                .unwrap_or_default()
                .to_owned();
            let rows = crate::import::old_store::read_rehearsal(&self.old, |conn| {
                app_order(conn, harness, session)
            })
            .unwrap()
            .into_iter()
            .enumerate()
            .map(|(i, (mid, role))| {
                let mut row = json!({"entry":i+1,"mid":mid});
                if harness == "pi" {
                    row["pi"] = json!({"type":"message","role":role});
                }
                row
            })
            .collect();
            (folder, rows)
        })
    }
}

#[async_trait::async_trait]
impl ListingPages for Rehearsal {
    async fn page(&self, feed: Feed, after: Option<&str>, limit: u16) -> Result<Value, Refusal> {
        let rows = self
            .chats
            .get(feed.request_harness())
            .map_or(&[][..], Vec::as_slice);
        let start = after.map_or(0, |after| after.parse::<usize>().unwrap());
        let end = (start + usize::from(limit)).min(rows.len());
        let location = if feed == Feed::Opencode2 {
            self.opencode1_index.to_str().unwrap()
        } else {
            ""
        };
        Ok(
            json!({"source":{"state":"none","location":location},"sessions":&rows[start..end],
            "next":(end < rows.len()).then(|| end.to_string())}),
        )
    }
}

#[async_trait::async_trait]
impl Unmanaged for Rehearsal {
    fn trust_listed_folders(&self) -> bool {
        true
    }

    async fn ensure(&self, folder: &str) -> Result<Ensured, Refusal> {
        let mut projects = self.projects.lock().unwrap();
        let next = format!("pj-rehearsal-{}", projects.len() + 1);
        let created = !projects.contains_key(folder);
        let project_id = projects.entry(folder.into()).or_insert(next).clone();
        Ok(Ensured {
            project_id,
            path: folder.into(),
            unmanaged: true,
            created,
        })
    }

    async fn remove(&self, ids: &[String]) -> Result<Removed, Refusal> {
        self.projects
            .lock()
            .unwrap()
            .retain(|_, id| !ids.contains(id));
        Ok(Removed {
            removed: ids.to_vec(),
            kept: Vec::new(),
        })
    }
}

/// A chat's messages as its app would list them, each with its role. The old
/// plugin deletes its own rows of messages that a summary covers; a summary's
/// borders still name some of them, and placeholders take the other places.
fn app_order(
    conn: &Connection,
    app: &str,
    session: &str,
) -> rusqlite::Result<Vec<(String, String)>> {
    const OWN: &str = "session_id=?1 AND (harness=?2 OR (?2='opencode2' AND harness='opencode'))";
    let mut found = BTreeMap::<i64, (String, String)>::new();
    let mut mids = std::collections::HashSet::new();
    for sql in [
        format!("SELECT message_ordinal,message_id,role FROM message_history_source WHERE {OWN} ORDER BY 1,2"),
        format!(
            "SELECT start_message,start_message_id,'user' FROM compartments WHERE {OWN}
             UNION ALL SELECT end_message,end_message_id,'assistant' FROM compartments WHERE {OWN}"
        ),
    ] {
        let mut query = conn.prepare(&sql)?;
        let mut rows = query.query([session, app])?;
        while let Some(row) = rows.next()? {
            let (place, mid): (i64, Option<String>) = (row.get(0)?, row.get(1)?);
            let Some(mid) = mid.filter(|mid| !mid.is_empty()) else {
                continue;
            };
            if place > 0 && !found.contains_key(&place) && mids.insert(mid.clone()) {
                found.insert(place, (mid, row.get(2)?));
            }
        }
    }
    let last = found.last_key_value().map_or(0, |(place, _)| *place);
    Ok((1..=last)
        .map(|place| {
            found.remove(&place).unwrap_or_else(|| {
                let role = if place % 2 == 1 { "user" } else { "assistant" };
                (format!("placeholder-{place}"), role.to_owned())
            })
        })
        .collect())
}

fn guarded_path(path: &Path, live: &Path) -> io::Result<PathBuf> {
    let forbid = || {
        io::Error::other("use a private copy and an output folder outside the live CortexKit store")
    };
    let absolute = std::env::current_dir()?.join(path);
    if absolute.starts_with(live) {
        return Err(forbid());
    }
    let resolved = absolute.canonicalize()?;
    let real_live = live.canonicalize().unwrap_or_else(|_| live.to_owned());
    if resolved.starts_with(live) || resolved.starts_with(real_live) {
        return Err(forbid());
    }
    Ok(resolved)
}

fn summary(conn: &Connection) -> rusqlite::Result<Value> {
    let integrity = conn
        .prepare("PRAGMA integrity_check")?
        .query_map([], |r| r.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let tables = conn
        .prepare("SELECT name FROM sqlite_schema WHERE type='table' ORDER BY name")?
        .query_map([], |r| r.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut counts = BTreeMap::<_, i64>::new();
    for name in tables {
        let sql = format!("SELECT count(*) FROM \"{}\"", name.replace('"', "\"\""));
        counts.insert(name, conn.query_row(&sql, [], |r| r.get(0))?);
    }
    Ok(json!({"integrity_check": integrity, "tables":counts}))
}

fn listings(conn: &Connection, old: &Path, out: &Path) -> rusqlite::Result<(Rehearsal, usize)> {
    // The OpenCode 1 mapper ordinarily reads the app's original order.
    // Supply just that index so the rehearsal never opens an app store.
    let opencode1_index = out.join("opencode1-index.db");
    let mut native = Connection::open(&opencode1_index)?;
    let tx = native.transaction()?;
    tx.execute_batch(
        "CREATE TABLE message(id TEXT,session_id TEXT,time_created INTEGER,data TEXT);
        CREATE INDEX message_order ON message(session_id,time_created,id);",
    )?;
    let mut chats: BTreeMap<String, Vec<Value>> = BTreeMap::new();
    let mut synthetic = BTreeMap::<String, PathBuf>::new();
    let mut query = conn.prepare(&format!(
        "SELECT s.app,s.session_id,
           (SELECT p.project_path FROM session_projects p WHERE p.session_id=s.session_id AND
             (CASE p.harness WHEN 'opencode' THEN 'opencode2' ELSE p.harness END)=s.app ORDER BY updated_at DESC LIMIT 1),
           (SELECT n.project_path FROM notes n WHERE n.session_id=s.session_id AND substr(n.project_path,1,1)='/' AND
             (CASE n.harness WHEN 'opencode' THEN 'opencode2' ELSE n.harness END)=s.app ORDER BY updated_at DESC LIMIT 1),
           (SELECT max(h.updated_at) FROM message_history_source h WHERE h.session_id=s.session_id AND
             (CASE h.harness WHEN 'opencode' THEN 'opencode2' ELSE h.harness END)=s.app)
         FROM ({}) s WHERE s.app IN ('opencode2','pi') ORDER BY s.app,s.session_id",
        super::super::listing::OLD_CHATS,
    ))?;
    let mut hints = BTreeMap::<String, String>::new();
    let mut descriptions = Vec::new();
    let mut rows = query.query([])?;
    while let Some(row) = rows.next()? {
        let binding: Option<String> = row.get(2)?;
        let hint: Option<String> = row.get(3)?;
        if let (Some(key), Some(path)) = (&binding, &hint) {
            hints.entry(key.clone()).or_insert_with(|| path.clone());
        }
        descriptions.push((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            binding,
            hint,
            row.get::<_, Option<i64>>(4)?.unwrap_or(1),
        ));
    }
    for (app, session, binding, hint, updated) in descriptions {
        let order = app_order(conn, &app, &session)?;
        if app == "opencode2" {
            let mut put = tx.prepare_cached("INSERT INTO message VALUES (?1,?2,?3,'{}')")?;
            for (place, (mid, _)) in order.iter().enumerate() {
                put.execute(params![mid, session, place as i64 + 1])?;
            }
        }
        let folder = if let Some(binding) = binding.filter(|key| !key.is_empty()) {
            if Path::new(&binding).is_absolute() {
                binding
            } else if let Some(hint) = hint.or_else(|| hints.get(&binding).cloned()) {
                hint
            } else {
                let index = synthetic.len();
                synthetic
                    .entry(binding)
                    .or_insert_with(|| out.join("listed-folders").join(format!("project-{index}")))
                    .to_string_lossy()
                    .into_owned()
            }
        } else {
            String::new()
        };
        chats.entry(app).or_default().push(json!({
            "session":session, "folder":folder,"created_at_ms":1,
            "updated_at_ms":updated, "message_count":order.len(),
            "subagent":"no","supported":true,
        }));
    }
    tx.commit()?;
    Ok((
        Rehearsal {
            journal: Journal::in_memory(),
            chats,
            projects: Mutex::default(),
            old: old.to_owned(),
            opencode1_index,
            lists: Default::default(),
        },
        synthetic.len(),
    ))
}

fn used_bytes(path: &Path) -> u64 {
    std::fs::read_dir(path)
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .map(|entry| {
            if entry.file_type().is_ok_and(|kind| kind.is_symlink()) {
                return 0;
            }
            let Ok(metadata) = entry.metadata() else {
                return 0;
            };
            if metadata.is_dir() {
                return used_bytes(&entry.path());
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                metadata.blocks().saturating_mul(512)
            }
            #[cfg(not(unix))]
            metadata.len()
        })
        .sum()
}

/// Why a chat is left, or why the move stops, is only logged.
struct Printed(crate::test_log::Capture);
impl Drop for Printed {
    fn drop(&mut self) {
        for line in self.0.text().lines().filter(|line| line.contains(" move ")) {
            eprintln!("{line}");
        }
    }
}

/// What a person changes in the old plugin after going back to it, written to
/// the private copy: a new note, a reworded memory, and nothing else.
fn use_the_old_plugin(old: &Path) -> rusqlite::Result<()> {
    // The old store's triggers refuse writes to projects that its experimental
    // Rust mode manages, unless the writer says so, as that mode does.
    Connection::open(old)?.execute_batch(
        "BEGIN IMMEDIATE;
         UPDATE context_privilege_state SET enabled=1 WHERE id=1;
         INSERT INTO notes(session_id,harness,type,content,created_at,updated_at,status)
            SELECT session_id,harness,'session','Written after the way back',created_at+1,created_at+1,'active'
            FROM notes WHERE type='session' ORDER BY id DESC LIMIT 1;
         UPDATE memories SET content=content||' (reworded after the way back)',updated_at=updated_at+1
            WHERE id=(SELECT max(id) FROM memories WHERE status='active');
         UPDATE context_privilege_state SET enabled=0 WHERE id=1;
         COMMIT;",
    )
}

/// Take the move into use, go back, and move again after `use_the_old_plugin`.
async fn move_again(engine: &Arc<Engine>, database: &Path, old: &Path) -> Value {
    const SECOND: &str = "mv_after_the_way_back";
    let apps = json!(["opencode2", "pi"]);
    assert_eq!(ask(engine, "switched").await["move"]["state"], "switched");
    request(engine, "went_back", json!({"move_id":ID,"apps":apps}))
        .await
        .unwrap();
    use_the_old_plugin(old).unwrap();
    let time = Instant::now();
    request(
        engine,
        "start",
        json!({"move_id":SECOND,"apps":apps,"after_switch":true}),
    )
    .await
    .unwrap();
    engine.resume().await;
    let reply = request(engine, "status", json!({"move_id":SECOND}))
        .await
        .unwrap();
    assert_eq!(reply["move"]["state"], "ready", "{reply}");
    let elapsed = time.elapsed().as_millis();
    let destination = summary(&state::read(database).unwrap()).unwrap();
    request(engine, "give_up", json!({"move_id":SECOND}))
        .await
        .unwrap();
    engine.resume().await;
    json!({"elapsed_ms":elapsed,"account":reply["move"]["account"],"reasons":reply["move"]["left"],
        "destination":destination,
        "destination_after_give_up":summary(&state::read(database).unwrap()).unwrap()})
}

async fn rehearse(old: &Path, out: &Path, live: &Path, again: bool) -> Value {
    let old = guarded_path(old, live).unwrap();
    let out = guarded_path(out, live).unwrap();
    assert!(
        old.is_file(),
        "MC_APP_MOVE_STORE must be a private database file"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        assert_eq!(
            old.metadata().unwrap().nlink(),
            1,
            "use a private copy, not a hard link"
        );
    }
    for suffix in ["-wal", "-shm", "-journal"] {
        let mut sidecar = old.as_os_str().to_os_string();
        sidecar.push(suffix);
        let sidecar = Path::new(&sidecar);
        if sidecar.symlink_metadata().is_ok() {
            guarded_path(sidecar, live).unwrap();
        }
    }
    assert!(
        std::fs::read_dir(&out).unwrap().next().is_none(),
        "MC_APP_MOVE_OUT must be empty"
    );
    let (old_before, (backend, synthetic)) =
        crate::import::old_store::read_rehearsal(&old, |conn| {
            Ok((summary(conn)?, listings(conn, &old, &out)?))
        })
        .unwrap();
    let backend = Arc::new(backend);
    let database = out.join("mc.db");
    let db = Arc::new(ContextDb::create(&database).unwrap());
    let dest_before = summary(&state::read(&database).unwrap()).unwrap();

    let peak = Arc::new(std::sync::atomic::AtomicU64::new(used_bytes(&out)));
    let sample = tokio::spawn({
        let (out, peak) = (out.clone(), peak.clone());
        async move {
            let mut tick = tokio::time::interval(Duration::from_millis(25));
            loop {
                tick.tick().await;
                peak.fetch_max(used_bytes(&out), Ordering::Relaxed);
            }
        }
    });
    let store = fenced_store(&out.join("sessions.db"), &backend.journal);
    let mut engine = Engine::new(db, store, old.clone(), backend.clone());
    engine.auto_start = false;
    let engine = Arc::new(engine);
    let mut elapsed = BTreeMap::<String, u128>::new();
    let mut chat_times = Vec::new();
    let mut time = Instant::now();
    start(&engine).await;
    elapsed.insert("start".into(), time.elapsed().as_millis());
    let mut prepared = None;
    loop {
        let row = state::load(&state::read(&database).unwrap(), ID)
            .unwrap()
            .unwrap();
        if row.state() != "running" {
            break;
        }
        let chat = (row.step == "chats")
            .then(|| super::super::units::next_chat(&state::read(&database).unwrap(), ID).unwrap())
            .flatten();
        time = Instant::now();
        engine.advance(&row, &mut prepared).await.unwrap();
        let duration = time.elapsed();
        *elapsed.entry(row.step).or_default() += duration.as_millis();
        if let Some(chat) = chat {
            chat_times.push((duration, chat.key.app, chat.info.messages));
        }
    }
    drop(prepared);
    let ready = ask(&engine, "status").await;
    assert_eq!(ready["move"]["state"], "ready", "{ready}");
    let dest_ready = summary(&state::read(&database).unwrap()).unwrap();
    time = Instant::now();
    ask(&engine, "look_again").await;
    engine.resume().await;
    let checked = ask(&engine, "status").await;
    assert_eq!(checked["move"]["state"], "ready", "{checked}");
    elapsed.insert("look_again".into(), time.elapsed().as_millis());
    if again {
        let second = Box::pin(move_again(&engine, &database, &old)).await;
        sample.abort();
        return json!({"step_ms":elapsed,"destination_ready":dest_ready,"second":second});
    }
    time = Instant::now();
    ask(&engine, "give_up").await;
    engine.resume().await;
    elapsed.insert("give_up".into(), time.elapsed().as_millis());
    let given_up = ask(&engine, "status").await;
    assert_eq!(given_up["move"]["state"], "given_up", "{given_up}");
    assert!(backend.projects.lock().unwrap().is_empty());
    let old_after = crate::import::old_store::read_rehearsal(&old, summary).unwrap();
    let dest_after = summary(&state::read(&database).unwrap()).unwrap();
    sample.abort();
    let _ = sample.await;
    let peak = peak.load(Ordering::Relaxed).max(used_bytes(&out));
    assert_eq!(
        old_before, old_after,
        "the rehearsal must leave the input unchanged"
    );
    chat_times.sort_by_key(|(duration, _, _)| std::cmp::Reverse(*duration));
    let slowest_chats: Vec<_> = chat_times.into_iter().take(10).map(|(duration, app, messages)| {
        json!({"elapsed_us":duration.as_micros(),"app":app,"messages":messages})
    }).collect();
    json!({"step_ms":elapsed,"slowest_chats":slowest_chats,"synthetic_folder_keys":synthetic,"peak_output_bytes":peak,
        "account":ready["move"]["account"],"reasons":ready["move"]["left"],"give_up_left":given_up["move"]["left"],
        "input_before":old_before,"input_after":old_after,
        "destination_before":dest_before,"destination_ready":dest_ready,"destination_after":dest_after})
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "manual rehearsal with a private copy and empty output folder; never use a live store"]
async fn real_store_move() {
    let old = PathBuf::from(std::env::var_os("MC_APP_MOVE_STORE").expect("set MC_APP_MOVE_STORE"));
    let out = PathBuf::from(std::env::var_os("MC_APP_MOVE_OUT").expect("set MC_APP_MOVE_OUT"));
    let home = std::env::home_dir().expect("home directory for the live store guard");
    let _log = Printed(crate::test_log::capture());
    println!(
        "{}",
        serde_json::to_string(
            &rehearse(
                &old,
                &out,
                &home.join(".local/share/cortexkit"),
                // Changes the private copy of the old store.
                std::env::var_os("MC_APP_MOVE_AGAIN").is_some(),
            )
            .await
        )
        .unwrap()
    );
}

#[test]
fn the_rehearsals_order_fills_the_places_of_summarized_messages() {
    let f = Fixture::new();
    let old = f.legacy();
    old.execute_batch("INSERT INTO compartments(session_id,harness,sequence,start_message,end_message,start_message_id,end_message_id,title,content,created_at)
            VALUES ('s','pi',1,1,3,'first','third','t','c',1);
        INSERT INTO message_history_source(session_id,harness,message_id,message_ordinal,source_version,normalized_content_hash,role,updated_at)
            VALUES ('s','pi','fourth',4,'','','user',1);").unwrap();
    let mids: Vec<_> = app_order(&old, "pi", "s")
        .unwrap()
        .into_iter()
        .map(|(mid, _)| mid)
        .collect();
    assert_eq!(mids, ["first", "placeholder-2", "third", "fourth"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn real_store_move_rehearsal_uses_private_paths_and_synthetic_folders() {
    let f = Fixture::new();
    let old = f.legacy();
    f.seed_one(&old, "managed", 1);
    old.execute("INSERT INTO message_history_source(session_id,harness,message_id,message_ordinal,source_version,normalized_content_hash,role,updated_at)
                 VALUES ('managed','pi','m1',1,'synthetic','synthetic','user',1)", []).unwrap();
    drop(old);
    let out = f.folder("output");
    let live = f.folder("not-an-input");
    let nested = live.join("context.db");
    std::fs::write(&nested, "not to be opened").unwrap();
    assert!(guarded_path(&nested, &live).is_err());
    assert!(guarded_path(&live, &live).is_err());
    #[cfg(unix)]
    {
        let symlink = f.dir.path().join("aliased-input");
        std::os::unix::fs::symlink(nested, &symlink).unwrap();
        assert!(guarded_path(&symlink, &live).is_err());
    }
    let report = rehearse(&f.old, &out, &live, false).await;
    println!(
        "{}",
        json!({"step_ms":report["step_ms"],"slowest_chats":report["slowest_chats"]})
    );
    assert_eq!(report["synthetic_folder_keys"], 1);
    assert_eq!(tally(&report, "memory"), (1, 1, 0));
    assert_eq!(tally(&report, "chat"), (1, 1, 0));
    assert_eq!(report["slowest_chats"][0]["messages"], 1);
    assert_eq!(
        report["destination_ready"]["tables"]["message_history_source"],
        1
    );
    assert_eq!(
        report["destination_after"]["tables"]["message_history_source"],
        0
    );
    assert_eq!(report["destination_before"]["tables"]["memories"], 0);
    assert_eq!(report["destination_ready"]["tables"]["memories"], 1);
    assert_eq!(report["destination_after"]["tables"]["memories"], 0);
    assert_eq!(
        report["destination_after"]["integrity_check"],
        json!(["ok"])
    );
    assert!(report["peak_output_bytes"].as_u64().unwrap() > 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_rehearsal_of_a_second_move_adds_only_what_the_old_plugin_changed() {
    let f = Fixture::new();
    let old = f.legacy();
    f.seed_one(&old, "managed", 1);
    old.execute_batch("INSERT INTO message_history_source(session_id,harness,message_id,message_ordinal,source_version,normalized_content_hash,role,updated_at)
            VALUES ('managed','pi','m1',1,'synthetic','synthetic','user',1);
        INSERT INTO notes(session_id,harness,type,content,created_at,updated_at,status)
            VALUES ('managed','pi','session','An early note',1,1,'active');").unwrap();
    drop(old);
    let (out, live) = (f.folder("output"), f.folder("not-an-input"));
    let _log = Printed(crate::test_log::capture());
    let report = tokio::time::timeout(
        Duration::from_secs(240),
        rehearse(&f.old, &out, &live, true),
    )
    .await
    .expect("the second move ends");
    let rows = |at: &Value, table: &str| at["tables"][table].as_i64().unwrap();
    let (first, second) = (&report["destination_ready"], &report["second"]);
    assert_eq!(rows(first, "notes"), 1);
    assert!(
        second["account"]
            .as_array()
            .unwrap()
            .iter()
            .any(|entry| { *entry == json!({"kind":"note","old":2,"brought":2,"left":0}) }),
        "{}",
        second["account"]
    );
    // The raw count includes one note in the backup and two in the new copy.
    assert_eq!(rows(&second["destination"], "notes"), 3);
    assert_eq!(
        rows(&second["destination"], "memories"),
        rows(first, "memories")
    );
    // The second copy stood beside the first one. Giving it up brings the
    // first one back, without the note that came later.
    assert_eq!(rows(&second["destination_after_give_up"], "notes"), 1);
    assert_eq!(second["destination"]["integrity_check"], json!(["ok"]));
}
