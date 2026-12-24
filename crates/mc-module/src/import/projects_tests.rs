//! `import.projects` against a synthetic 0.49 store, recorded listings and
//! temporary repositories.

use std::sync::atomic::AtomicUsize;
use std::time::{Duration, Instant};

use rusqlite::params;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use super::super::scan::Feed;
use super::super::wire::{ListingStatus, ProjectParams, Reply};
use super::*;
use crate::legacy_projects::key::tests::{git, golden_repository};

const NOW: i64 = 1_766_000_000_000;

/// Long, because these tests are not about a slow git and may run on a busy
/// computer.
const GIT_TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Default)]
struct Pages(HashMap<(Feed, Option<String>), Value>);

#[async_trait::async_trait]
impl ListingPages for Pages {
    async fn page(&self, feed: Feed, after: Option<&str>, limit: u16) -> Result<Value, Refusal> {
        assert_eq!(limit, 500, "a listing is read in pages of 500");
        self.0
            .get(&(feed, after.map(str::to_owned)))
            .cloned()
            .ok_or_else(|| Refusal::new("not_ready", "No listing.", None))
    }
}

struct Fixture {
    _dir: tempfile::TempDir,
    /// The temporary folder's real path, so git's answers have the same start.
    root: PathBuf,
    old: PathBuf,
    module: Arc<ContextDb>,
    pages: Pages,
}

impl Fixture {
    /// Two listings that answer without any chat, and no 0.49 store.
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().canonicalize().unwrap();
        let root = real.to_str().unwrap();
        let root = PathBuf::from(root.strip_prefix(r"\\?\").unwrap_or(root));
        let mut fixture = Self {
            old: root.join("context.db"),
            module: Arc::new(ContextDb::create_for_tests(&root.join("mc.db")).unwrap()),
            root,
            _dir: dir,
            pages: Pages::default(),
        };
        fixture.opencode2("ok", vec![]);
        fixture.pi(vec![]);
        fixture.oh_my_pi(vec![]);
        fixture
    }

    fn with_store() -> (Self, Connection) {
        let fixture = Self::new();
        let store = fixture.store();
        (fixture, store)
    }

    fn store(&self) -> Connection {
        let conn = Connection::open(&self.old).unwrap();
        conn.execute_batch(
            &include_str!("../../testdata/context-schema-95.sql").replace(":applied_at", "0"),
        )
        .unwrap();
        conn
    }

    fn opencode2(&mut self, state: &str, chats: Vec<Value>) {
        let page = json!({
            "source": {"state": state, "location": self.root.join("opencode.db"), "skipped": 0},
            "sessions": chats, "next": null,
        });
        self.pages.0.insert((Feed::Opencode2, None), page);
    }

    fn pi(&mut self, chats: Vec<Value>) {
        let page = json!({
            "source": {"state": "ok", "location": self.root.join("pi"), "skipped": 0},
            "sessions": chats, "next": null,
        });
        self.pages.0.insert((Feed::Pi, None), page);
    }

    fn oh_my_pi(&mut self, chats: Vec<Value>) {
        self.pages
            .0
            .insert((Feed::OhMyPi, None), json!({"chats": chats}));
    }

    /// An ordinary folder outside any repository.
    fn folder(&self, name: &str) -> String {
        let folder = self.root.join(name);
        std::fs::create_dir_all(&folder).unwrap();
        text(&folder)
    }

    /// A repository with a history of its own.
    fn repository(&self, name: &str) -> PathBuf {
        let at = self.root.join(name);
        std::fs::create_dir_all(at.join("packages/a")).unwrap();
        git(&at, &["init", "-q", "-b", "main"]);
        std::fs::write(at.join("README"), name).unwrap();
        git(&at, &["add", "README"]);
        git(&at, &["commit", "-q", "-m", name]);
        at
    }

    async fn find_with(&self, git_key: &GitKey<'_>) -> ProjectsReply {
        let feeds = Feeds::fetch(&self.pages).await;
        find(&feeds, &self.old, &self.module, git_key).unwrap()
    }

    async fn find(&self) -> ProjectsReply {
        self.find_with(&real_git).await
    }
}

fn real_git(folder: &Path) -> Result<String, String> {
    key::with_git(folder, GIT_TIMEOUT)
}

fn text(path: &Path) -> String {
    path.to_str().unwrap().to_owned()
}

fn git_key(folder: &Path) -> String {
    real_git(folder).unwrap()
}

fn path_key(folder: &str) -> String {
    key::directory_key(Path::new(folder))
}

fn chat(session: &str, folder: &str, updated_ms: i64) -> Value {
    json!({"session": session, "title": "A chat", "folder": folder, "created_at_ms": 1,
        "updated_at_ms": updated_ms, "message_count": 3, "subagent": "no", "supported": true})
}

fn bind(store: &Connection, harness: &str, session: &str, key: &str) {
    store
        .execute(
            "INSERT INTO session_projects (session_id, harness, project_path, updated_at)
             VALUES (?1, ?2, ?3, 1)",
            [session, harness, key],
        )
        .unwrap();
}

fn memory(store: &Connection, key: &str, content: &str, status: &str, expires: Option<i64>) {
    store
        .execute(
            "INSERT INTO memories (project_path, category, content, normalized_hash,
                 first_seen_at, created_at, updated_at, last_seen_at, status, expires_at)
             VALUES (?1, 'CONSTRAINTS', ?2, ?2, 1, 1, 1, 1, ?3, ?4)",
            params![key, content, status, expires],
        )
        .unwrap();
}

fn memories(store: &Connection, key: &str, count: usize) {
    for n in 0..count {
        memory(store, key, &format!("Memory {n}"), "active", None);
    }
}

fn note(store: &Connection, key: &str, kind: &str, status: &str) {
    store
        .execute(
            "INSERT INTO notes (type, status, content, project_path, created_at, updated_at)
             VALUES (?2, ?3, 'Look at this later.', ?1, 1, 1)",
            [key, kind, status],
        )
        .unwrap();
}

fn folders(reply: &ProjectsReply) -> Vec<&str> {
    reply
        .projects
        .iter()
        .map(|project| project.folder.as_str())
        .collect()
}

fn left(memories: u64, notes: u64) -> LeftToBring {
    LeftToBring { memories, notes }
}

#[tokio::test]
async fn chats_in_a_worktree_and_a_subfolder_give_one_project_in_the_main_checkout() {
    let (mut fixture, store) = Fixture::with_store();
    let repo = fixture.repository("maple");
    git(
        &repo,
        &["worktree", "add", "-q", "../maple-fix", "-b", "fix"],
    );
    let key = git_key(&repo);
    memories(&store, &key, 2);
    let worktree = text(&fixture.root.join("maple-fix"));
    let subfolder = text(&repo.join("packages").join("a"));
    bind(&store, "opencode2", "in-worktree", &key);
    bind(&store, "pi", "in-subfolder", &key);
    fixture.opencode2("ok", vec![chat("in-worktree", &worktree, 30)]);
    fixture.pi(vec![chat("in-subfolder", &subfolder, 20)]);

    let reply = fixture.find().await;
    assert_eq!(
        reply.projects,
        [OldProject {
            folder: text(&repo),
            // No chat ran in the main checkout, so it is added at the front.
            folders: vec![text(&repo), worktree, subfolder.clone()],
            memories: 2,
            notes: 0,
            last_used_ms: 30,
        }]
    );

    fixture.opencode2("ok", vec![]);
    let reply = fixture.find().await;
    assert_eq!(folders(&reply), [text(&repo)], "from the subfolder alone");
}

#[tokio::test]
async fn a_worktree_whose_main_checkout_has_another_key_is_offered_itself() {
    let (mut fixture, store) = Fixture::with_store();
    let repo = fixture.repository("maple");
    let key = git_key(&repo);
    git(
        &repo,
        &["worktree", "add", "-q", "../maple-fix", "-b", "fix"],
    );
    // The main checkout moves to a branch that shares no history.
    git(&repo, &["checkout", "-q", "--orphan", "pages"]);
    git(&repo, &["commit", "-q", "-m", "pages"]);
    assert_ne!(git_key(&repo), key);
    let worktree = fixture.root.join("maple-fix");
    std::fs::create_dir(worktree.join("inner")).unwrap();
    let inner = text(&worktree.join("inner"));
    memories(&store, &key, 1);
    bind(&store, "pi", "chat", &key);
    fixture.pi(vec![chat("chat", &inner, 5)]);

    assert_eq!(folders(&fixture.find().await), [inner]);
}

#[tokio::test]
async fn a_checkout_with_its_git_folder_elsewhere_is_offered_from_its_top() {
    let (mut fixture, store) = Fixture::with_store();
    let repo = fixture.repository("maple");
    git(
        &fixture.root,
        &[
            "clone",
            "-q",
            "--separate-git-dir",
            "maple-git",
            "maple",
            "maple-copy",
        ],
    );
    let copy = fixture.root.join("maple-copy");
    let inside = copy.join("inside");
    std::fs::create_dir(&inside).unwrap();
    let key = git_key(&repo);
    memories(&store, &key, 1);
    bind(&store, "pi", "chat", &key);
    fixture.pi(vec![chat("chat", &text(&inside), 5)]);

    // Like a submodule, it has a `.git` file, but it isn't a worktree of
    // another checkout.
    assert_eq!(folders(&fixture.find().await), [text(&copy)]);
}

#[tokio::test]
async fn a_worktree_of_a_bare_repository_is_offered_itself() {
    let (mut fixture, store) = Fixture::with_store();
    let repo = fixture.repository("maple");
    git(
        &fixture.root,
        &["clone", "-q", "--bare", "maple", "bare.git"],
    );
    let bare = fixture.root.join("bare.git");
    git(
        &bare,
        &["worktree", "add", "-q", "../maple-fix", "-b", "fix"],
    );
    let key = git_key(&repo);
    let worktree = text(&fixture.root.join("maple-fix"));
    memories(&store, &key, 1);
    bind(&store, "pi", "chat", &key);
    fixture.pi(vec![chat("chat", &worktree, 5)]);

    assert_eq!(folders(&fixture.find().await), [worktree]);
}

#[tokio::test]
async fn when_the_newest_folder_is_gone_the_next_one_is_offered() {
    let (mut fixture, store) = Fixture::with_store();
    let repo = fixture.repository("maple");
    let key = git_key(&repo);
    memories(&store, &key, 1);
    let gone: Vec<_> = (0..5)
        .map(|n| text(&fixture.root.join(format!("gone-{n}"))))
        .collect();
    let mut chats = vec![chat("repo", &text(&repo), 1)];
    bind(&store, "pi", "repo", &key);
    for (n, folder) in gone.iter().enumerate() {
        bind(&store, "pi", folder, &key);
        chats.push(chat(folder, folder, 100 - n as i64));
    }
    fixture.pi(chats);

    let reply = fixture.find().await;
    assert_eq!(folders(&reply), [text(&repo)]);
    // The folders that are gone still help the app to group chats.
    assert_eq!(reply.projects[0].folders[..5], gone);
    assert_eq!(reply.projects[0].folders[5], text(&repo));
    assert_eq!(
        reply.projects[0].last_used_ms, 100,
        "a chat in a gone folder"
    );
}

#[tokio::test]
async fn a_folder_that_has_another_key_today_is_passed_over() {
    let (mut fixture, store) = Fixture::with_store();
    let repo = fixture.repository("maple");
    let other = fixture.repository("birch");
    let plain = fixture.folder("plain");
    let key = git_key(&repo);
    memories(&store, &key, 1);
    // This folder had no repository when 0.49 made its key; now it has one.
    let became = fixture.repository("became-a-repository");
    memories(&store, &path_key(&text(&became)), 3);
    bind(&store, "pi", "elsewhere", &key);
    bind(&store, "pi", "no-repository", &key);
    bind(&store, "pi", "right", &key);
    bind(&store, "pi", "changed", &path_key(&text(&became)));
    fixture.pi(vec![
        chat("elsewhere", &text(&other), 9),
        chat("no-repository", &plain, 8),
        chat("right", &text(&repo), 7),
        chat("changed", &text(&became), 6),
    ]);

    let reply = fixture.find().await;
    assert_eq!(folders(&reply), [text(&repo)]);
    assert_eq!(reply.without_folder, left(3, 0));
}

#[tokio::test]
async fn each_key_is_a_project_and_the_newest_comes_first_then_the_folder_name() {
    let (mut fixture, store) = Fixture::with_store();
    let mut chats = vec![];
    for (name, used) in [("maple", 50), ("birch", 50), ("cedar", 90), ("ash", 10)] {
        let folder = fixture.folder(name);
        let key = path_key(&folder);
        memories(&store, &key, name.len());
        // An older chat of the same key must not lower its last use.
        for (session, used) in [(name.to_owned(), used), (format!("{name}-old"), 1)] {
            bind(&store, "omp", &session, &key);
            chats.push(chat(&session, &folder, used));
        }
    }
    fixture.oh_my_pi(chats);

    let reply = fixture.find().await;
    let rows: Vec<_> = reply
        .projects
        .iter()
        .map(|row| {
            let name = Path::new(&row.folder).file_name().unwrap();
            (name.to_str().unwrap(), row.memories, row.last_used_ms)
        })
        .collect();
    assert_eq!(
        rows,
        [
            ("cedar", 5, 90),
            ("birch", 5, 50),
            ("maple", 5, 50),
            ("ash", 3, 10)
        ]
    );
    assert_eq!(reply.without_folder, left(0, 0));
}

#[tokio::test]
async fn only_memories_an_agent_still_saw_are_counted() {
    let (mut fixture, store) = Fixture::with_store();
    let folder = fixture.folder("maple");
    let key = path_key(&folder);
    let now = crate::memory_writes::now_ms();
    memory(&store, &key, "active", "active", None);
    memory(&store, &key, "permanent", "permanent", None);
    memory(&store, &key, "later", "active", Some(now + 3_600_000));
    memory(&store, &key, "expired", "active", Some(now - 1));
    memory(&store, &key, "archived", "archived", None);
    let shared = "INSERT INTO user_memories (content, promoted_at, created_at, updated_at)
                  VALUES ('Shared by all projects', 1, 1, 1)";
    store.execute(shared, []).unwrap();
    // A key whose memories are all archived or expired has nothing to bring.
    let finished = fixture.folder("finished");
    memory(&store, &path_key(&finished), "a", "archived", None);
    memory(&store, &path_key(&finished), "b", "active", Some(1));
    bind(&store, "pi", "chat", &key);
    bind(&store, "pi", "done", &path_key(&finished));
    fixture.pi(vec![chat("chat", &folder, 5), chat("done", &finished, 9)]);

    let reply = fixture.find().await;
    assert_eq!(folders(&reply), [folder]);
    assert_eq!(
        (reply.projects[0].memories, reply.projects[0].notes),
        (3, 0)
    );
    assert_eq!(reply.without_folder, left(0, 0));
}

#[tokio::test]
async fn a_project_with_only_notes_counts_those_in_use_and_no_chat_notes() {
    let (mut fixture, store) = Fixture::with_store();
    let folder = fixture.folder("maple");
    let key = path_key(&folder);
    for (kind, status) in [
        ("smart", "pending"),
        ("smart", "ready"),
        ("smart", "active"),
        ("smart", "dismissed"),
        ("session", "active"),
    ] {
        note(&store, &key, kind, status);
    }
    bind(&store, "pi", "chat", &key);
    fixture.pi(vec![chat("chat", &folder, 5)]);

    let reply = fixture.find().await;
    assert_eq!(folders(&reply), [folder]);
    assert_eq!(
        (reply.projects[0].memories, reply.projects[0].notes),
        (0, 3)
    );
}

#[tokio::test]
async fn after_import_project_only_what_it_did_not_copy_is_left() {
    let (mut fixture, store) = Fixture::with_store();
    let repo = fixture.repository("maple");
    git(
        &repo,
        &["worktree", "add", "-q", "../maple-fix", "-b", "fix"],
    );
    let key = git_key(&repo);
    memories(&store, &key, 3);
    note(&store, &key, "smart", "pending");
    bind(&store, "opencode", "chat", &key);
    let worktree = text(&fixture.root.join("maple-fix"));
    fixture.opencode2("ok", vec![chat("chat", &worktree, 5)]);

    let reply = fixture.find().await;
    let [first] = reply.projects.as_slice() else {
        panic!("one project: {reply:?}");
    };
    assert_eq!((first.memories, first.notes), (3, 1));

    // `import.project` accepts the folder as offered, and for the same key.
    let request = ProjectParams {
        import_id: "import".into(),
        project_id: "pj-maple".into(),
        folders: vec![first.folder.clone()],
    };
    let done = super::super::project::project(request, &fixture.old, fixture.module.clone())
        .await
        .unwrap();
    assert_eq!((done.memories, done.notes), (3, 1));
    let reply = fixture.find().await;
    assert!(reply.projects.is_empty(), "all were copied: {reply:?}");
    assert_eq!(reply.without_folder, left(0, 0));

    memory(&store, &key, "Saved after the import", "active", None);
    note(&store, &key, "smart", "ready");
    let reply = fixture.find().await;
    assert_eq!(
        (reply.projects[0].memories, reply.projects[0].notes),
        (1, 1)
    );
}

#[tokio::test]
async fn opencode_1_chats_are_found_in_a_database_the_listing_cannot_read() {
    let (mut fixture, store) = Fixture::with_store();
    let folder = fixture.folder("maple");
    let key = path_key(&folder);
    memories(&store, &key, 4);
    bind(&store, "opencode", "main", &key);
    bind(&store, "opencode", "subagent", &key);
    let host = Connection::open(fixture.root.join("opencode.db")).unwrap();
    host.execute_batch(
        "CREATE TABLE session (id TEXT PRIMARY KEY, parent_id TEXT, directory TEXT NOT NULL,
                               time_updated INTEGER NOT NULL)",
    )
    .unwrap();
    for (id, parent, directory, used) in [
        ("main", None, "/gone/maple", 40),
        ("subagent", Some("main"), folder.as_str(), 30),
    ] {
        host.execute(
            "INSERT INTO session VALUES (?1, ?2, ?3, ?4)",
            params![id, parent, directory, used],
        )
        .unwrap();
    }
    // OpenCode 2 never opened this database, so the listing calls it
    // unreadable, but it still says where it is. That's no failure: the
    // database holds no chats of OpenCode 2.
    fixture.opencode2("unreadable", vec![]);

    let reply = fixture.find().await;
    assert_eq!(reply.listings.thalamus, ListingStatus::Ok);
    assert_eq!(
        reply.projects,
        [OldProject {
            folder: folder.clone(),
            folders: vec!["/gone/maple".into(), folder],
            memories: 4,
            notes: 0,
            last_used_ms: 40,
        }]
    );
}

#[tokio::test]
async fn a_subagent_chat_can_name_the_folder() {
    let (mut fixture, store) = Fixture::with_store();
    let folder = fixture.folder("maple");
    memories(&store, &path_key(&folder), 1);
    bind(&store, "omp", "child", &path_key(&folder));
    let mut child = chat("child", &folder, 5);
    child["subagent"] = json!("yes");
    fixture.oh_my_pi(vec![child]);
    assert_eq!(folders(&fixture.find().await), [folder]);
}

#[tokio::test]
async fn a_chat_of_another_harness_with_the_same_id_does_not_lend_its_folder() {
    let (mut fixture, store) = Fixture::with_store();
    let folder = fixture.folder("maple");
    memories(&store, &path_key(&folder), 1);
    bind(&store, "omp", "same-id", &path_key(&folder));
    fixture.pi(vec![chat("same-id", &folder, 5)]);
    let reply = fixture.find().await;
    assert!(reply.projects.is_empty(), "{reply:?}");
    assert_eq!(reply.without_folder, left(1, 0));
}

#[tokio::test]
async fn an_unavailable_listing_moves_its_projects_to_without_folder() {
    let (mut fixture, store) = Fixture::with_store();
    let (maple, birch) = (fixture.folder("maple"), fixture.folder("birch"));
    memories(&store, &path_key(&maple), 2);
    note(&store, &path_key(&maple), "smart", "pending");
    memories(&store, &path_key(&birch), 1);
    bind(&store, "omp", "in-maple", &path_key(&maple));
    bind(&store, "pi", "in-birch", &path_key(&birch));
    fixture.pi(vec![chat("in-birch", &birch, 5)]);
    fixture.pages.0.remove(&(Feed::OhMyPi, None));

    let reply = fixture.find().await;
    assert_eq!(reply.listings.thalamus, ListingStatus::Ok);
    assert_eq!(reply.listings.model_runner, ListingStatus::Unavailable);
    assert_eq!(folders(&reply), [birch]);
    assert_eq!(reply.without_folder, left(2, 1));
}

#[tokio::test]
async fn every_page_of_a_listing_is_read() {
    let (mut fixture, store) = Fixture::with_store();
    let folder = fixture.folder("maple");
    memories(&store, &path_key(&folder), 1);
    bind(&store, "opencode2", "last", &path_key(&folder));
    for (after, next, session) in [
        (None, Some("second"), "first"),
        (Some("second"), Some("third"), "middle"),
        (Some("third"), None, "last"),
    ] {
        let page = json!({
            "source": {"state": "ok", "location": fixture.root.join("opencode.db"), "skipped": 0},
            "sessions": [chat(session, &folder, 5)], "next": next,
        });
        let at = (Feed::Opencode2, after.map(str::to_owned));
        fixture.pages.0.insert(at, page);
    }
    assert_eq!(folders(&fixture.find().await), [folder]);
}

#[tokio::test]
async fn no_store_and_an_unreadable_one_answer_with_an_empty_list() {
    let mut fixture = Fixture::new();
    let folder = fixture.folder("maple");
    fixture.pi(vec![chat("chat", &folder, 5)]);
    for (state, schema) in [(StoreState::None, None), (StoreState::Unreadable, None)] {
        if state == StoreState::Unreadable {
            std::fs::write(&fixture.old, b"not SQLite").unwrap();
        }
        let reply = projects(&fixture.pages, &fixture.old, fixture.module.clone())
            .await
            .expect("an old store that can't be used is an answer, not a refusal");
        assert_eq!((reply.store.state, reply.store.schema), (state, schema));
        assert_eq!(reply.listings.thalamus, ListingStatus::Ok);
        assert!(reply.projects.is_empty());
        assert_eq!(reply.without_folder, left(0, 0));
    }
}

#[tokio::test]
async fn a_project_id_of_this_module_in_the_old_store_has_no_folder() {
    let (mut fixture, store) = Fixture::with_store();
    let folder = fixture.folder("maple");
    memories(&store, "pj-0000000000000001", 2);
    bind(&store, "pi", "chat", "pj-0000000000000001");
    fixture.pi(vec![chat("chat", &folder, 5)]);
    let reply = fixture.find().await;
    assert!(reply.projects.is_empty(), "{reply:?}");
    assert_eq!(reply.without_folder, left(2, 0));
}

#[tokio::test]
async fn at_most_three_checkouts_are_asked_about_for_one_project() {
    let (mut fixture, store) = Fixture::with_store();
    let (near, far) = ("git:1111111", "git:2222222");
    let mut chats = vec![];
    for (key, right) in [(near, 2), (far, 3)] {
        memories(&store, key, right);
        for n in 0..4 {
            // A `.git` folder is enough to need git's answer.
            let name = format!("{}-{n}", &key[4..]);
            let folder = fixture.folder(&name);
            fixture.folder(&format!("{name}/.git"));
            let inner = fixture.folder(&format!("{name}/a"));
            // Two chats in one checkout are one candidate, not two.
            for (at, used) in [(&folder, 100), (&inner, 101)] {
                bind(&store, "pi", at, key);
                chats.push(chat(at, at, used - 10 * n as i64));
            }
        }
    }
    fixture.pi(chats);
    let asked = Mutex::new(Vec::new());
    let reply = fixture
        .find_with(&|folder| {
            asked.lock().unwrap().push(folder.to_owned());
            match folder.file_name().unwrap().to_str().unwrap() {
                "1111111-2" => Ok(near.into()),
                "2222222-3" => Ok(far.into()),
                // Git that is missing or too slow answers with an error.
                _ => Err("git did not finish within 5000 ms".into()),
            }
        })
        .await;
    assert_eq!(folders(&reply), [text(&fixture.root.join("1111111-2"))]);
    assert_eq!(reply.without_folder, left(3, 0));
    let asked = asked.into_inner().unwrap();
    assert_eq!(asked.len(), 6, "three for each project: {asked:?}");
}

#[tokio::test]
async fn git_is_asked_once_for_a_folder_and_runs_at_most_eight_times_at_once() {
    let (mut fixture, store) = Fixture::with_store();
    let mut chats = vec![];
    let shared = fixture.folder("shared");
    std::fs::create_dir(Path::new(&shared).join(".git")).unwrap();
    for n in 0..24 {
        let key = format!("git:{n:07}");
        memories(&store, &key, 1);
        let own = fixture.folder(&format!("{n:07}"));
        std::fs::create_dir(Path::new(&own).join(".git")).unwrap();
        for (at, folder, used) in [("shared", &shared, 9), ("own", &own, 5)] {
            let session = format!("{n}-{at}");
            bind(&store, "pi", &session, &key);
            chats.push(chat(&session, folder, used));
        }
    }
    fixture.pi(chats);
    let (running, most) = (AtomicUsize::new(0), AtomicUsize::new(0));
    let asked = Mutex::new(Vec::new());
    let reply = fixture
        .find_with(&|folder| {
            most.fetch_max(running.fetch_add(1, Ordering::SeqCst) + 1, Ordering::SeqCst);
            asked.lock().unwrap().push(folder.to_owned());
            std::thread::sleep(Duration::from_millis(20));
            running.fetch_sub(1, Ordering::SeqCst);
            let name = folder.file_name().unwrap().to_str().unwrap();
            Ok(format!("git:{name}"))
        })
        .await;
    assert_eq!(reply.projects.len(), 24);
    let asked = asked.into_inner().unwrap();
    let distinct: BTreeSet<_> = asked.iter().collect();
    assert_eq!(
        asked.len(),
        distinct.len(),
        "a folder was asked about twice"
    );
    assert_eq!(distinct.len(), 25);
    let most = most.into_inner();
    assert!((2..=8).contains(&most), "{most} git processes at once");
}

#[test]
fn network_and_device_paths_are_recognized_by_their_spelling() {
    for network in [
        r"\\server\share\maple",
        "//server/share/maple",
        r"\/server\share",
        r"\\?\UNC\server\share\maple",
        r"\\.\pipe\maple",
    ] {
        assert!(key::on_network(Path::new(network)), "{network}");
    }
    for local in ["/home/anna/maple", r"C:\maple", r"\\?\C:\maple", r"\maple"] {
        assert!(!key::on_network(Path::new(local)), "{local}");
    }
}

#[cfg(unix)]
#[tokio::test]
async fn a_folder_with_a_network_path_is_not_looked_at() {
    let (mut fixture, store) = Fixture::with_store();
    let folder = fixture.folder("maple");
    memories(&store, &path_key(&folder), 1);
    bind(&store, "pi", "chat", &path_key(&folder));
    // Here two slashes open the same folder as one, so it would be offered
    // if it were looked at.
    let network = format!("/{folder}");
    assert!(Path::new(&network).is_dir());
    fixture.pi(vec![chat("chat", &network, 5)]);
    let reply = fixture.find().await;
    assert!(reply.projects.is_empty(), "{reply:?}");
    assert_eq!(reply.without_folder, left(1, 0));
}

#[tokio::test]
async fn beyond_five_hundred_projects_the_oldest_are_cut_and_the_reply_says_so() {
    let (mut fixture, store) = Fixture::with_store();
    let mut chats = vec![];
    store.execute_batch("BEGIN").unwrap();
    for n in 0..MAX_PROJECTS {
        let folder = fixture.folder(&format!("{n:03}"));
        memories(&store, &path_key(&folder), 1);
        bind(&store, "pi", &folder, &path_key(&folder));
        chats.push(chat(&folder, &folder, 1_000 + n as i64));
    }
    store.execute_batch("COMMIT").unwrap();
    fixture.pi(chats.clone());
    let reply = fixture.find().await;
    assert_eq!(reply.projects.len(), MAX_PROJECTS);
    let wire = serde_json::to_value(&reply).unwrap();
    assert!(wire.get("truncated").is_none(), "five hundred still fit");

    let oldest = fixture.folder("oldest");
    memories(&store, &path_key(&oldest), 7);
    bind(&store, "pi", &oldest, &path_key(&oldest));
    chats.push(chat(&oldest, &oldest, 1));
    fixture.pi(chats);
    let reply = fixture.find().await;
    assert_eq!(reply.projects.len(), MAX_PROJECTS);
    assert!(!folders(&reply).contains(&oldest.as_str()));
    assert_eq!(serde_json::to_value(&reply).unwrap()["truncated"], true);
    assert_eq!(reply.without_folder, left(0, 0), "it has a folder");
}

#[tokio::test]
async fn folders_are_spelled_as_scan_spells_them_without_repeats_newest_first() {
    let (mut fixture, store) = Fixture::with_store();
    let repo = fixture.repository("maple");
    let key = git_key(&repo);
    memories(&store, &key, 1);
    let with_slash = format!("{}/", text(&repo));
    let inner = text(&repo.join("packages"));
    let mut chats = vec![];
    for (session, folder, used) in [
        ("a", with_slash.as_str(), 10),
        ("b", inner.as_str(), 30),
        ("c", with_slash.as_str(), 20),
        ("d", "relative/maple", 25),
    ] {
        bind(&store, "pi", session, &key);
        chats.push(chat(session, folder, used));
    }
    fixture.pi(chats);

    let reply = fixture.find().await;
    let scanned = scan::scan(
        Default::default(),
        &fixture.pages,
        &fixture.old,
        fixture.module.clone(),
    )
    .await
    .unwrap();
    let mut spelled: Vec<_> = scanned.chats.into_iter().map(|chat| chat.folder).collect();
    spelled.dedup();
    assert_eq!(spelled, [inner.as_str(), "relative/maple", &with_slash]);
    assert_eq!(reply.projects[0].folders, spelled);
    // The main checkout is one of the chats' folders, so it has that spelling.
    assert_eq!(reply.projects[0].folder, with_slash);
}

#[cfg(unix)]
#[tokio::test]
async fn a_main_checkout_reached_through_a_link_keeps_the_spelling_of_its_chats() {
    let (mut fixture, store) = Fixture::with_store();
    let repo = fixture.repository("disk/maple");
    git(
        &repo,
        &["worktree", "add", "-q", "../maple-fix", "-b", "fix"],
    );
    std::os::unix::fs::symlink(fixture.root.join("disk"), fixture.root.join("anna")).unwrap();
    let key = git_key(&repo);
    memories(&store, &key, 1);
    let worktree = text(&fixture.root.join("anna/maple-fix"));
    let main = text(&fixture.root.join("anna/maple"));
    bind(&store, "pi", "new", &key);
    bind(&store, "pi", "old", &key);
    fixture.pi(vec![chat("new", &worktree, 9), chat("old", &main, 5)]);
    let reply = fixture.find().await;
    assert_eq!(folders(&reply), [main.as_str()]);
    assert_eq!(reply.projects[0].folders, [worktree, main]);
}

#[tokio::test]
async fn at_most_fifty_folders_are_named_and_the_offered_one_is_among_them() {
    let (mut fixture, store) = Fixture::with_store();
    let repo = fixture.repository("maple");
    git(
        &repo,
        &["worktree", "add", "-q", "../maple-fix", "-b", "fix"],
    );
    let key = git_key(&repo);
    memories(&store, &key, 1);
    let mut chats = vec![];
    let gone: Vec<_> = (0..60).map(|n| format!("/gone/{n:02}")).collect();
    for (n, folder) in gone.iter().enumerate() {
        bind(&store, "pi", folder, &key);
        chats.push(chat(folder, folder, 1_000 - n as i64));
    }
    let main = text(&repo);
    bind(&store, "pi", "main", &key);
    fixture.pi([chats.clone(), vec![chat("main", &main, 1)]].concat());
    let reply = fixture.find().await;
    let named = &reply.projects[0].folders;
    assert_eq!(named.len(), 50);
    assert_eq!(named[..49], gone[..49]);
    assert_eq!(named[49], main, "used last, so it stays last");

    // Now only the worktree has a chat, and no chat names the main checkout.
    let worktree = text(&fixture.root.join("maple-fix"));
    fixture.pi([chats, vec![chat("main", &worktree, 1)]].concat());
    let reply = fixture.find().await;
    let named = &reply.projects[0].folders;
    assert_eq!(reply.projects[0].folder, main);
    assert_eq!(named.len(), 50);
    assert_eq!(named[0], main, "added at the front");
    assert_eq!(named[1..], gone[..49]);
}

#[tokio::test]
async fn neither_old_store_is_written_or_given_files_beside_it() {
    let (mut fixture, store) = Fixture::with_store();
    let folder = fixture.folder("maple");
    memories(&store, &path_key(&folder), 1);
    bind(&store, "opencode", "chat", &path_key(&folder));
    let host_file = fixture.root.join("opencode.db");
    let host = Connection::open(&host_file).unwrap();
    host.execute_batch("CREATE TABLE session (id TEXT, directory TEXT, time_updated INTEGER)")
        .unwrap();
    host.execute("INSERT INTO session VALUES ('chat', ?1, 5)", [&folder])
        .unwrap();
    // After a clean close in SQLite's write-ahead logging (WAL) mode, a store
    // has no files beside it until someone opens it for writing.
    for conn in [store, host] {
        let _: String = conn
            .query_row("PRAGMA journal_mode = WAL", [], |row| row.get(0))
            .unwrap();
    }
    fixture.opencode2("ok", vec![]);
    let bytes = || [&fixture.old, &host_file].map(|file| std::fs::read(file).unwrap());
    let names = || {
        let mut names: Vec<_> = std::fs::read_dir(&fixture.root)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .filter(|name| !name.to_str().unwrap().starts_with("mc.db"))
            .collect();
        names.sort();
        names
    };
    let before = (bytes(), names());
    assert_eq!(folders(&fixture.find().await), [folder]);
    assert_eq!((bytes(), names()), before);
}

/// The replies recorded in `testdata/mc-import-projects-v1`, made by the
/// serving code. The folders are real ones below a temporary folder, which
/// the recorded text calls `/home/anna`.
#[cfg(unix)]
#[tokio::test]
async fn recorded_samples_match_the_serving_code() {
    let (mut fixture, store) = Fixture::with_store();
    let maple = fixture.root.join("maple");
    golden_repository(&maple);
    git(
        &maple,
        &["worktree", "add", "-q", "../maple-fix", "-b", "fix"],
    );
    let recipes = fixture.folder("recipes");
    let gone = text(&fixture.root.join("old-laptop/letters"));
    let git_key = git_key(&maple);
    let recipes_key = path_key(&recipes);
    memories(&store, &git_key, 812);
    for _ in 0..14 {
        note(&store, &git_key, "smart", "pending");
    }
    note(&store, &recipes_key, "smart", "ready");
    let maple = text(&maple);
    let fix = text(&fixture.root.join("maple-fix"));
    for (harness, session, key) in [
        ("opencode2", "ses_maple_fix", &git_key),
        ("opencode", "ses_maple", &git_key),
        ("omp", "recipes-chat", &recipes_key),
    ] {
        bind(&store, harness, session, key);
    }
    let opencode2 = vec![
        chat("ses_maple_fix", &fix, NOW),
        chat("ses_maple", &maple, NOW - 60_000),
    ];
    fixture.opencode2("ok", opencode2.clone());
    fixture.oh_my_pi(vec![chat("recipes-chat", &recipes, NOW - 86_400_000)]);
    let mut recorded = vec![("projects.reply.json", fixture.find().await)];

    let runner = fixture.pages.0.remove(&(Feed::OhMyPi, None)).unwrap();
    let name = "projects.listing_unavailable.reply.json";
    recorded.push((name, fixture.find().await));
    fixture.pages.0.insert((Feed::OhMyPi, None), runner);

    let gone_key = path_key(&gone);
    memories(&store, &gone_key, 40);
    note(&store, &gone_key, "smart", "active");
    note(&store, &gone_key, "smart", "pending");
    bind(&store, "pi", "letters", &gone_key);
    fixture.pi(vec![chat("letters", &gone, NOW)]);
    let name = "projects.without_folder.reply.json";
    recorded.push((name, fixture.find().await));

    let mut empty = Fixture::new();
    let name = "projects.store_none.reply.json";
    recorded.push((name, empty.find().await));
    drop(empty.store());
    recorded.push(("projects.empty.reply.json", empty.find().await));
    std::fs::write(&empty.old, b"not SQLite").unwrap();
    empty.opencode2("ok", opencode2);
    let name = "projects.store_unreadable.reply.json";
    recorded.push((name, empty.find().await));

    let request = super::super::wire::Request::Projects(Default::default());
    let mut files = vec![(
        "projects.request.json",
        format!("{}\n", serde_json::to_string_pretty(&request).unwrap()),
    )];
    for (name, result) in recorded {
        let text = serde_json::to_string_pretty(&Reply { result }).unwrap();
        let text = text.replace(fixture.root.to_str().unwrap(), "/home/anna");
        files.push((name, format!("{text}\n")));
    }
    files.sort();
    let sums = files
        .iter()
        .map(|(name, text)| format!("{:x}  {name}\n", Sha256::digest(text)))
        .collect();
    files.push(("SHA256SUMS", sums));

    let update = std::env::var_os("MC_UPDATE_IMPORT_PROJECTS_SAMPLES").is_some();
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata/mc-import-projects-v1");
    for (name, text) in files {
        if update {
            std::fs::write(dir.join(name), &text).unwrap();
        }
        let recorded = std::fs::read_to_string(dir.join(name)).unwrap_or_default();
        assert_eq!(recorded, text, "{name}");
    }
}

/// Prints how long one call takes on a large store, git left aside.
#[tokio::test]
#[ignore = "a measurement; run by name with --ignored --nocapture"]
async fn measure_twenty_five_thousand_chats_and_two_hundred_projects() {
    const CHATS: usize = 25_000;
    const PROJECTS: usize = 200;
    let (mut fixture, store) = Fixture::with_store();
    let host = Connection::open(fixture.root.join("opencode.db")).unwrap();
    host.execute_batch(
        "CREATE TABLE session (id TEXT PRIMARY KEY, directory TEXT, time_updated INTEGER,
                               summary TEXT); BEGIN",
    )
    .unwrap();
    let keys: Vec<_> = (0..PROJECTS)
        .map(|n| {
            let folder = fixture.folder(&format!("project-{n:03}"));
            (path_key(&folder), folder)
        })
        .collect();
    store.execute_batch("BEGIN").unwrap();
    let body = "A memory with an ordinary length. ".repeat(12);
    for (n, (key, _)) in keys.iter().cycle().take(PROJECTS * 250).enumerate() {
        memory(&store, key, &format!("{body}{n}"), "active", None);
        if n.is_multiple_of(25) {
            note(&store, key, "smart", "pending");
        }
    }
    let (mut opencode2, mut pi, mut runner) = (vec![], vec![], vec![]);
    for n in 0..CHATS {
        let (key, folder) = &keys[n % PROJECTS];
        // Half of the chats ran in folders that are gone, newer than the rest.
        let (at, used) = if (n / PROJECTS).is_multiple_of(2) {
            (format!("{folder}-gone-{n}"), NOW + n as i64)
        } else {
            (folder.clone(), n as i64)
        };
        let session = format!("chat-{n:05}");
        let harness = ["opencode", "opencode2", "pi", "omp"][n / PROJECTS / 2 % 4];
        bind(&store, harness, &session, key);
        match harness {
            "opencode" => {
                host.execute(
                    "INSERT INTO session VALUES (?1, ?2, ?3, ?4)",
                    params![session, at, used, body],
                )
                .unwrap();
            }
            "opencode2" => opencode2.push(chat(&session, &at, used)),
            "pi" => pi.push(chat(&session, &at, used)),
            _ => runner.push(chat(&session, &at, used)),
        }
    }
    store.execute_batch("COMMIT").unwrap();
    host.execute_batch("COMMIT").unwrap();
    fixture.opencode2("ok", opencode2);
    fixture.pi(pi);
    fixture.oh_my_pi(runner);
    fixture
        .module
        .with_connection(|conn| {
            conn.execute_batch(
                "WITH RECURSIVE n(id) AS (SELECT 1 UNION ALL SELECT id + 1 FROM n WHERE id < 200000)
                 INSERT INTO mc_import_origins
                 SELECT 'pj-other', CASE WHEN id % 11 = 0 THEN 'memories' ELSE 'memory_history' END,
                        CAST(id AS TEXT), CAST(id AS TEXT), 'import' FROM n;",
            )
        })
        .unwrap();
    for _ in 0..3 {
        let started = Instant::now();
        let reply = fixture.find().await;
        eprintln!(
            "{CHATS} chats, {PROJECTS} projects, {} memories left: {:?}",
            reply.projects.iter().map(|row| row.memories).sum::<u64>(),
            started.elapsed()
        );
        assert_eq!(reply.projects.len(), PROJECTS);
    }
}
