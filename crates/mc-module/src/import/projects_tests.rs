//! `import.projects` against a synthetic 0.49 store, recorded listings and
//! temporary repositories.

use std::cell::RefCell;
use std::sync::atomic::AtomicUsize;
use std::time::{Duration, Instant};

use rusqlite::params;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use super::super::scan::Feed;
use super::super::wire::{
    LeftToBring, ListingStatus, Listings, OldProjectWithoutFolder, OldStore, ProjectParams, Reply,
};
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
            id: key.clone(),
            folder: text(&repo),
            // No chat ran in the main checkout, so it is added at the front.
            folders: vec![text(&repo), worktree, subfolder.clone()],
            missing_folders: Vec::new(),
            unreachable_folders: Vec::new(),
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
    assert_eq!(
        reply.projects_without_folder,
        [OldProjectWithoutFolder {
            id: path_key(&text(&became)),
            folders: vec![text(&became)],
            missing_folders: Vec::new(),
            unreachable_folders: Vec::new(),
            memories: 3,
            notes: 0,
            last_used_ms: 6,
        }],
        "a folder that is still there with another key is not named missing"
    );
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
        old_projects: Vec::new(),
    };
    let done = super::super::project::project(
        request,
        &fixture.old,
        fixture.module.clone(),
        &Default::default(),
    )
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

/// A memory deleted by hand stays gone, but a project that was removed can be
/// imported again, once every group of its removal has ended.
#[tokio::test]
async fn a_removed_project_is_offered_again_and_a_memory_deleted_by_hand_is_not() {
    use crate::app_read::project_removal::{local, receipt, review, Scope};
    use crate::replica::sharing::State;

    let (mut fixture, store) = Fixture::with_store();
    let folder = fixture.folder("maple");
    memories(&store, &path_key(&folder), 2);
    note(&store, &path_key(&folder), "smart", "pending");
    bind(&store, "opencode", "chat", &path_key(&folder));
    fixture.opencode2("ok", vec![chat("chat", &folder, 5)]);
    for (import_id, project_id) in [("one", "pj-maple"), ("two", "pj-other")] {
        let request = ProjectParams {
            import_id: import_id.into(),
            project_id: project_id.into(),
            folders: vec![folder.clone()],
            old_projects: Vec::new(),
        };
        super::super::project::project(
            request,
            &fixture.old,
            fixture.module.clone(),
            &Default::default(),
        )
        .await
        .unwrap();
    }
    let run = |sql: &str| {
        fixture
            .module
            .with_connection(|conn| conn.execute_batch(sql))
            .unwrap()
    };
    let kept = |table: &str| -> String {
        fixture.module.with_connection(|conn| {
            conn.query_row(
                &format!("SELECT group_concat(DISTINCT namespace) FROM {table}"),
                [],
                |row| row.get(0),
            )
            .unwrap()
        })
    };
    // Only `pj-maple` is left to answer for the old rows. The shared user
    // memories belong to no project.
    run("DELETE FROM mc_import_origins WHERE namespace = 'pj-other';
         INSERT INTO mc_import_origins (namespace, source_table, source_key, destination_key, import_id) VALUES ('user', 'user_memories', '1', '1', 'one');
         DELETE FROM memories WHERE id = (SELECT min(id) FROM memories WHERE owner_id = 'pj-maple');");
    assert!(fixture.find().await.projects.is_empty());

    let computer = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let db = &fixture.module;
    let reviewed = review(db, None, "pj-maple", computer, State::Disabled, NOW).unwrap();
    let removal = receipt::Receipt {
        removal_id: "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".into(),
        project_id: "pj-maple".into(),
        removed_at_ms: NOW + 1,
        owners: vec![receipt::Owner {
            computer: computer.into(),
            module: crate::MODULE_ID.into(),
            scope: Scope::ThisComputer,
            review_digest: reviewed["review_digest"].as_str().unwrap().into(),
            selected: vec!["memories_local".into(), "notes".into()],
            shared_with: None,
        }],
    };
    let apply = || {
        local::apply_with_sharing(db, &removal, computer, NOW + 1, || false)
            .unwrap()
            .len()
    };
    run("CREATE TRIGGER busy BEFORE DELETE ON notes BEGIN SELECT RAISE(ABORT, 'later'); END;");
    assert_eq!(apply(), 1);
    assert!(
        fixture.find().await.projects.is_empty(),
        "the notes are not removed yet"
    );
    run("DROP TRIGGER busy;");
    assert_eq!(apply(), 0);
    let reply = fixture.find().await;
    let [offered] = reply.projects.as_slice() else {
        panic!("one project: {reply:?}");
    };
    assert_eq!((offered.memories, offered.notes), (2, 1));
    assert_eq!(kept("mc_import_origins"), "user");
    assert_eq!(kept("mc_import_decisions"), "pj-other");

    // The same receipt is read at every start. It leaves a new import alone.
    run("INSERT INTO mc_import_origins (namespace, source_table, source_key, destination_key, import_id) VALUES ('pj-maple', 'notes', '1', '9', 'three');");
    assert_eq!(apply(), 0);
    assert_eq!(fixture.find().await.projects[0].notes, 0);
}

/// The full path of a folder that isn't on this computer, though its drive is.
fn gone_folder(name: &str) -> String {
    if cfg!(windows) {
        format!(r"C:\gone\{name}")
    } else {
        format!("/gone/{name}")
    }
}

#[tokio::test]
async fn opencode_1_chats_are_found_in_a_database_the_listing_cannot_read() {
    let (mut fixture, store) = Fixture::with_store();
    let gone = gone_folder("maple");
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
        ("main", None, gone.as_str(), 40),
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
            id: key,
            folder: folder.clone(),
            folders: vec![gone.clone(), folder],
            missing_folders: vec![gone],
            unreachable_folders: Vec::new(),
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
    assert_eq!(
        reply.projects_without_folder,
        [OldProjectWithoutFolder {
            id: path_key(&maple),
            folders: Vec::new(),
            missing_folders: Vec::new(),
            unreachable_folders: Vec::new(),
            memories: 2,
            notes: 1,
            last_used_ms: 0,
        }],
        "maple's chat listing is unavailable, so no chat folder is known and no folder is called missing"
    );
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

/// The one line `import.projects` logs for an answer, without its time.
fn answer_line(log: &str) -> &str {
    let lines: Vec<_> = log
        .lines()
        .filter(|line| line.contains("ck-mc: import: listed the old projects"))
        .collect();
    let [line] = lines[..] else {
        panic!("one line for one answer: {log}");
    };
    assert!(line.contains("INFO"), "{line}");
    line
}

#[tokio::test]
async fn each_answer_logs_its_counts_and_names_no_folder() {
    let (mut fixture, store) = Fixture::with_store();
    let absent_drive = if cfg!(windows) {
        // A letter without a drive differs from computer to computer.
        None
    } else if cfg!(target_os = "macos") {
        Some("/Volumes/cortexkit-absent-usb/maple")
    } else {
        Some("/media/anna/cortexkit-absent-usb/maple")
    };
    let (maple, birch) = (fixture.folder("maple"), fixture.folder("birch"));
    let gone = [gone_folder("cedar"), gone_folder("ash"), gone_folder("elm")];
    let mut chats = vec![];
    let mut chat_in = |key: &str, folder: &str| {
        let session = format!("chat-{}", chats.len());
        bind(&store, "pi", &session, key);
        chats.push(chat(&session, folder, 5));
    };
    // Two projects have a folder. One also ran in a folder that is gone.
    for folder in [&maple, &birch] {
        memories(&store, &path_key(folder), 1);
        chat_in(&path_key(folder), folder);
    }
    chat_in(&path_key(&maple), &gone[0]);
    // Three have none. The first folder is named for a second time here.
    for (key, folder) in [
        (path_key(&gone[1]), gone[0].as_str()),
        (path_key(&gone[1]), gone[1].as_str()),
        (path_key(&gone[2]), gone[2].as_str()),
    ] {
        chat_in(&key, folder);
    }
    memories(&store, &path_key(&gone[1]), 1);
    memories(&store, &path_key(&gone[2]), 1);
    memories(&store, "git:1234567", 1);
    if let Some(folder) = absent_drive {
        chat_in("git:1234567", folder);
    }
    fixture.pi(chats);

    let (reply, log) = crate::test_log::logged_async(projects(
        &fixture.pages,
        &fixture.old,
        fixture.module.clone(),
    ))
    .await;
    let reply = reply.unwrap();
    assert_eq!(reply.projects.len(), 2, "{reply:?}");
    let line = answer_line(&log);
    for count in [
        " projects=2",
        " projects_without_folder=3",
        " missing_folders=3",
        if absent_drive.is_some() {
            " unreachable_folders=1"
        } else {
            " unreachable_folders=0"
        },
    ] {
        assert!(
            line.split_once(count)
                .is_some_and(|(_, rest)| !rest.starts_with(|next: char| next.is_ascii_digit())),
            "{count}: {line}"
        );
    }
    for name in [
        "maple", "birch", "cedar", "ash", "elm", "usb", "dir:", "git:", "/", "\\",
    ] {
        assert!(!line.contains(name), "{name}: {line}");
    }

    drop(store);
    std::fs::write(&fixture.old, b"not SQLite").unwrap();
    let (reply, log) = crate::test_log::logged_async(projects(
        &fixture.pages,
        &fixture.old,
        fixture.module.clone(),
    ))
    .await;
    assert!(reply.unwrap().projects.is_empty());
    assert!(answer_line(&log).contains(" projects=0 "), "{log}");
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
    assert_eq!(
        reply.projects_without_folder,
        [OldProjectWithoutFolder {
            id: "pj-0000000000000001".into(),
            folders: vec![folder.clone()],
            missing_folders: Vec::new(),
            unreachable_folders: Vec::new(),
            memories: 2,
            notes: 0,
            last_used_ms: 5,
        }]
    );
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
    assert!(reply.projects_without_folder.is_empty());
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
    let gone: Vec<_> = (0..60).map(|n| gone_folder(&format!("{n:02}"))).collect();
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
    assert_eq!(reply.projects[0].missing_folders, gone[..49]);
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

/// The replies recorded in `testdata/mc-import-projects-v3`, made by the
/// serving code. The folders are real ones below a temporary folder, which
/// the recorded text calls `/home/anna`.
#[cfg(unix)]
#[tokio::test]
async fn recorded_samples_match_the_serving_code() {
    const CANONICAL_UNREACHABLE: &str = "/media/anna/usb-disk/maple";

    let (mut fixture, store) = Fixture::with_store();
    let maple = fixture.root.join("maple");
    golden_repository(&maple);
    git(
        &maple,
        &["worktree", "add", "-q", "../maple-fix", "-b", "fix"],
    );
    let worktree = fixture.root.join("maple-fix");
    std::fs::remove_dir_all(&worktree).unwrap();
    // A drive path whose mount root is absent, so it is unreachable on this
    // host. macOS names absent `/Volumes/<name>` volumes and Linux names
    // absent `/media/<user>/<name>` mounts; the recorded text uses the Linux
    // spelling for both so the sample is the same on either host.
    let unreachable = if cfg!(target_os = "macos") {
        "/Volumes/cortexkit-absent-usb/maple"
    } else {
        CANONICAL_UNREACHABLE
    };
    assert!(!Path::new(unreachable).exists());
    let recipes = fixture.folder("recipes");
    let git_key = git_key(&maple);
    let recipes_key = path_key(&recipes);
    memories(&store, &git_key, 812);
    for _ in 0..14 {
        note(&store, &git_key, "smart", "pending");
    }
    note(&store, &recipes_key, "smart", "ready");
    let maple_text = text(&maple);
    let fix = text(&worktree);
    for (harness, session, key) in [
        ("opencode2", "ses_maple_fix", &git_key),
        ("opencode", "ses_maple", &git_key),
        ("pi", "ses_maple_disk", &git_key),
        ("pi", "ses_maple_rel", &git_key),
        ("omp", "recipes-chat", &recipes_key),
    ] {
        bind(&store, harness, session, key);
    }
    let opencode2 = vec![
        chat("ses_maple_fix", &fix, NOW),
        chat("ses_maple_disk", unreachable, NOW - 30_000),
        chat("ses_maple", &maple_text, NOW - 60_000),
    ];
    fixture.opencode2("ok", opencode2.clone());
    fixture.pi(vec![
        chat("ses_maple_disk", unreachable, NOW - 30_000),
        chat("ses_maple_rel", "relative/maple-worktree", NOW - 90_000),
    ]);
    fixture.oh_my_pi(vec![chat("recipes-chat", &recipes, NOW - 86_400_000)]);
    let mut recorded = vec![("projects.reply.json", fixture.find().await)];

    let runner = fixture.pages.0.remove(&(Feed::OhMyPi, None)).unwrap();
    let name = "projects.listing_unavailable.reply.json";
    recorded.push((name, fixture.find().await));
    fixture.pages.0.insert((Feed::OhMyPi, None), runner);

    // Fixed paths and keys so the recorded `id` values and folder strings
    // don't depend on the temporary folder's random name.
    let gone = "/home/anna/old-laptop/letters";
    let relative = "relative/letters-worktree";
    let gone_key = path_key(gone);
    memories(&store, &gone_key, 40);
    memory(&store, &gone_key, "archived 0", "archived", None);
    memory(&store, &gone_key, "archived 1", "archived", None);
    note(&store, &gone_key, "smart", "active");
    note(&store, &gone_key, "smart", "pending");
    let unlisted_key = path_key("/home/anna/never-listed");
    memories(&store, &unlisted_key, 3);
    note(&store, &unlisted_key, "smart", "ready");
    for session in ["letters", "letters-rel"] {
        bind(&store, "pi", session, &gone_key);
    }
    fixture.pi(vec![
        chat("ses_maple_disk", unreachable, NOW - 30_000),
        chat("ses_maple_rel", "relative/maple-worktree", NOW - 90_000),
        chat("letters", gone, NOW),
        chat("letters-rel", relative, NOW - 10_000),
    ]);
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

    let import_params = ProjectParams {
        import_id: "import-old-projects".into(),
        project_id: "pj-old-projects".into(),
        folders: Vec::new(),
        old_projects: vec![gone_key.clone(), unlisted_key.clone()],
    };
    let done = super::super::project::project(
        import_params.clone(),
        &fixture.old,
        fixture.module.clone(),
        &Default::default(),
    )
    .await
    .unwrap();

    let projects_request = super::super::wire::Request::Projects(Default::default());
    let project_request = super::super::wire::Request::Project(import_params);
    let project_reply = super::super::wire::Reply {
        result: super::super::wire::WorkReply::Done { done },
    };
    let mut files = vec![
        (
            "projects.request.json".to_owned(),
            format!(
                "{}\n",
                serde_json::to_string_pretty(&projects_request).unwrap()
            ),
        ),
        (
            "project.old_projects.request.json".to_owned(),
            format!(
                "{}\n",
                serde_json::to_string_pretty(&project_request).unwrap()
            ),
        ),
        (
            "project.old_projects.done.reply.json".to_owned(),
            format!(
                "{}\n",
                serde_json::to_string_pretty(&project_reply).unwrap()
            ),
        ),
    ];
    for (name, result) in recorded {
        let text = serde_json::to_string_pretty(&Reply { result }).unwrap();
        let text = text.replace(fixture.root.to_str().unwrap(), "/home/anna");
        let text = text.replace(&recipes_key, &path_key("/home/anna/recipes"));
        let text = text.replace(unreachable, CANONICAL_UNREACHABLE);
        files.push((name.to_owned(), format!("{text}\n")));
    }
    files.sort();
    let sums = files
        .iter()
        .map(|(name, text)| format!("{:x}  {name}\n", Sha256::digest(text)))
        .collect();
    files.push(("SHA256SUMS".to_owned(), sums));

    let update = std::env::var_os("MC_UPDATE_IMPORT_PROJECTS_SAMPLES").is_some();
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata/mc-import-projects-v3");
    for (name, text) in files {
        if update {
            std::fs::write(dir.join(&name), &text).unwrap();
        }
        let recorded = std::fs::read_to_string(dir.join(&name)).unwrap_or_default();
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

#[tokio::test]
async fn a_missing_worktree_and_a_file_folder_are_named_in_missing_folders() {
    let (mut fixture, store) = Fixture::with_store();
    let repo = fixture.repository("maple");
    git(
        &repo,
        &["worktree", "add", "-q", "../maple-fix", "-b", "fix"],
    );
    let worktree = fixture.root.join("maple-fix");
    std::fs::remove_dir_all(&worktree).unwrap();
    let worktree = text(&worktree);
    // A chat's old folder path now holds a regular file, not a folder.
    let file_path = fixture.root.join("now-a-file");
    std::fs::write(&file_path, b"file").unwrap();
    let file_path = text(&file_path);
    let key = git_key(&repo);
    memories(&store, &key, 2);
    for session in ["wt", "file", "main"] {
        bind(&store, "pi", session, &key);
    }
    fixture.pi(vec![
        chat("wt", &worktree, 30),
        chat("file", &file_path, 20),
        chat("main", &text(&repo), 10),
    ]);

    let reply = fixture.find().await;
    assert_eq!(reply.projects.len(), 1);
    let row = &reply.projects[0];
    assert_eq!(row.id, key);
    assert_eq!(row.folder, text(&repo));
    assert_eq!(
        row.folders,
        [worktree.clone(), file_path.clone(), text(&repo)]
    );
    assert_eq!(row.missing_folders, [worktree, file_path]);
    assert!(row.unreachable_folders.is_empty());
    let json = serde_json::to_value(&reply).unwrap();
    assert!(json["projects"][0].get("unreachable_folders").is_none());
    assert!(json["projects"][0].get("missing_folders").is_some());
}

#[tokio::test]
async fn projects_without_folder_rows_carry_ids_and_are_ordered_by_use_then_id() {
    let (mut fixture, store) = Fixture::with_store();
    // Three projects whose chat folders are all gone; two share last use.
    let mut gone_keys: Vec<(String, String)> = ["alpha", "beta", "gamma"]
        .into_iter()
        .map(|name| {
            let path = fixture.root.join(format!("gone-{name}"));
            (path_key(&text(&path)), text(&path))
        })
        .collect();
    gone_keys.sort();
    let used = [40, 40, 70];
    let mut chats = vec![];
    for ((key, folder), last) in gone_keys.iter().zip(used) {
        memories(&store, key, 2);
        note(&store, key, "smart", "pending");
        bind(&store, "pi", folder, key);
        chats.push(chat(folder, folder, last));
    }
    // A fourth project has memories and notes but no known chat at all.
    let quiet_key = path_key(&text(&fixture.root.join("no-chat")));
    memories(&store, &quiet_key, 5);
    fixture.pi(chats);

    let reply = fixture.find().await;
    assert!(reply.projects.is_empty());
    assert!(!reply.truncated);
    assert_eq!(
        reply.projects_without_folder,
        [
            OldProjectWithoutFolder {
                id: gone_keys[2].0.clone(),
                folders: vec![gone_keys[2].1.clone()],
                missing_folders: vec![gone_keys[2].1.clone()],
                unreachable_folders: Vec::new(),
                memories: 2,
                notes: 1,
                last_used_ms: 70,
            },
            OldProjectWithoutFolder {
                id: gone_keys[0].0.clone(),
                folders: vec![gone_keys[0].1.clone()],
                missing_folders: vec![gone_keys[0].1.clone()],
                unreachable_folders: Vec::new(),
                memories: 2,
                notes: 1,
                last_used_ms: 40,
            },
            OldProjectWithoutFolder {
                id: gone_keys[1].0.clone(),
                folders: vec![gone_keys[1].1.clone()],
                missing_folders: vec![gone_keys[1].1.clone()],
                unreachable_folders: Vec::new(),
                memories: 2,
                notes: 1,
                last_used_ms: 40,
            },
            OldProjectWithoutFolder {
                id: quiet_key,
                folders: Vec::new(),
                missing_folders: Vec::new(),
                unreachable_folders: Vec::new(),
                memories: 5,
                notes: 0,
                last_used_ms: 0,
            },
        ]
    );
    // `without_folder` still sums exactly these projects.
    assert_eq!(reply.without_folder, left(11, 3));
    let json = serde_json::to_value(&reply).unwrap();
    for row in json["projects_without_folder"].as_array().unwrap() {
        assert!(row.get("folder").is_none(), "{row}");
    }
    assert!(json["projects_without_folder"][0]
        .get("unreachable_folders")
        .is_none());
    assert!(json["projects_without_folder"][3]
        .get("missing_folders")
        .is_none());

    // When nothing is left without a folder the list is still written as [].
    store
        .execute_batch("DELETE FROM memories; DELETE FROM notes;")
        .unwrap();
    let empty = fixture.find().await;
    assert_eq!(
        serde_json::to_value(&empty).unwrap()["projects_without_folder"],
        json!([])
    );
}

#[tokio::test]
async fn projects_without_folder_lists_at_most_fifty_chat_folders() {
    let (mut fixture, store) = Fixture::with_store();
    let key = path_key(&text(&fixture.root.join("gone-project")));
    memories(&store, &key, 1);
    let gone: Vec<String> = (0..60)
        .map(|n| text(&fixture.root.join(format!("gone-{n:02}"))))
        .collect();
    let mut chats = vec![];
    for (n, folder) in gone.iter().enumerate() {
        bind(&store, "pi", folder, &key);
        chats.push(chat(folder, folder, 1_000 - n as i64));
    }
    fixture.pi(chats);

    let reply = fixture.find().await;
    let row = &reply.projects_without_folder[0];
    assert_eq!(row.folders, gone[..50]);
    assert_eq!(row.missing_folders, gone[..50]);
}

#[tokio::test]
async fn truncated_is_true_when_either_list_is_cut_and_without_folder_sums_past_the_cut() {
    let (mut fixture, store) = Fixture::with_store();
    let mut chats = vec![];
    store.execute_batch("BEGIN").unwrap();
    // 500 projects with a real folder and 500 without one.
    for n in 0..MAX_PROJECTS {
        let folder = fixture.folder(&format!("here-{n:03}"));
        memories(&store, &path_key(&folder), 1);
        bind(&store, "pi", &folder, &path_key(&folder));
        chats.push(chat(&folder, &folder, 10_000 + n as i64));

        let gone = text(&fixture.root.join(format!("gone-{n:03}")));
        let key = path_key(&gone);
        memory(&store, &key, "m", "active", None);
        note(&store, &key, "smart", "pending");
        bind(&store, "pi", &gone, &key);
        chats.push(chat(&gone, &gone, n as i64));
    }
    store.execute_batch("COMMIT").unwrap();
    fixture.pi(chats.clone());

    let reply = fixture.find().await;
    assert_eq!(reply.projects.len(), MAX_PROJECTS);
    assert_eq!(reply.projects_without_folder.len(), MAX_PROJECTS);
    assert!(!reply.truncated);
    assert_eq!(reply.without_folder, left(500, 500));

    // One more project without a folder cuts `projects_without_folder` only,
    // and `without_folder` still counts the one past the cut.
    let extra_gone = text(&fixture.root.join("gone-extra"));
    memories(&store, &path_key(&extra_gone), 7);
    bind(&store, "pi", &extra_gone, &path_key(&extra_gone));
    chats.push(chat(&extra_gone, &extra_gone, -1));
    fixture.pi(chats.clone());
    let reply = fixture.find().await;
    assert_eq!(reply.projects.len(), MAX_PROJECTS);
    assert_eq!(reply.projects_without_folder.len(), MAX_PROJECTS);
    assert!(reply.truncated);
    assert_eq!(reply.without_folder, left(507, 500));

    // Now 501 projects have a folder too, while the oldest is still only
    // counted in `without_folder`.
    let extra_here = fixture.folder("here-extra");
    memories(&store, &path_key(&extra_here), 3);
    bind(&store, "pi", &extra_here, &path_key(&extra_here));
    chats.push(chat(&extra_here, &extra_here, -2));
    fixture.pi(chats);
    let reply = fixture.find().await;
    assert_eq!(reply.projects.len(), MAX_PROJECTS);
    assert_eq!(reply.projects_without_folder.len(), MAX_PROJECTS);
    assert!(reply.truncated);
    assert_eq!(reply.without_folder, left(507, 500));
}

#[test]
fn folder_states_look_at_each_distinct_folder_once_and_keep_folders_order() {
    let mut reply = ProjectsReply {
        store: OldStore {
            state: StoreState::Plugin,
            schema: Some(95),
        },
        listings: Listings {
            thalamus: ListingStatus::Ok,
            model_runner: ListingStatus::Ok,
            harnesses: None,
        },
        projects: vec![OldProject {
            id: "dir:1".into(),
            folder: "/here/main".into(),
            folders: vec![
                "/gone/a".into(),
                "/here/main".into(),
                "/mnt/x".into(),
                "/gone/b".into(),
            ],
            missing_folders: vec!["stale".into()],
            unreachable_folders: vec!["stale".into()],
            memories: 1,
            notes: 0,
            last_used_ms: 2,
        }],
        projects_without_folder: vec![OldProjectWithoutFolder {
            id: "dir:2".into(),
            folders: vec!["/gone/b".into(), "/unreach/v".into(), "/gone/a".into()],
            missing_folders: Vec::new(),
            unreachable_folders: Vec::new(),
            memories: 1,
            notes: 0,
            last_used_ms: 1,
        }],
        without_folder: LeftToBring {
            memories: 1,
            notes: 0,
        },
        truncated: false,
    };
    let calls: Mutex<Vec<String>> = Mutex::default();
    fill_folder_states(&mut reply, &|path: &Path| {
        let name = path.to_str().unwrap().to_owned();
        calls.lock().unwrap().push(name.clone());
        match name.as_str() {
            "/gone/a" | "/gone/b" => Presence::Missing,
            "/unreach/v" => Presence::Unreachable,
            _ => Presence::Neither,
        }
    });

    assert_eq!(reply.projects[0].missing_folders, ["/gone/a", "/gone/b"]);
    assert!(reply.projects[0].unreachable_folders.is_empty());
    assert_eq!(
        reply.projects_without_folder[0].missing_folders,
        ["/gone/b", "/gone/a"]
    );
    assert_eq!(
        reply.projects_without_folder[0].unreachable_folders,
        ["/unreach/v"]
    );
    let calls = calls.into_inner().unwrap();
    let distinct: BTreeSet<_> = calls.iter().collect();
    assert_eq!(
        calls.len(),
        distinct.len(),
        "a folder was looked at twice: {calls:?}"
    );
    assert_eq!(distinct.len(), 5);
}

#[test]
fn relative_and_network_paths_are_in_neither_folder_list() {
    let mut reply = ProjectsReply {
        store: OldStore {
            state: StoreState::Plugin,
            schema: Some(95),
        },
        listings: Listings {
            thalamus: ListingStatus::Ok,
            model_runner: ListingStatus::Ok,
            harnesses: None,
        },
        projects: Vec::new(),
        projects_without_folder: vec![OldProjectWithoutFolder {
            id: "dir:x".into(),
            folders: vec![
                "surely-missing-relative-folder-9271".into(),
                "//nonexistent-host.invalid/share".into(),
            ],
            missing_folders: Vec::new(),
            unreachable_folders: Vec::new(),
            memories: 1,
            notes: 0,
            last_used_ms: 1,
        }],
        without_folder: LeftToBring {
            memories: 1,
            notes: 0,
        },
        truncated: false,
    };
    fill_folder_states(&mut reply, &folder_presence);
    assert_eq!(
        reply.projects_without_folder[0].folders,
        [
            "surely-missing-relative-folder-9271",
            "//nonexistent-host.invalid/share"
        ]
    );
    assert!(reply.projects_without_folder[0].missing_folders.is_empty());
    assert!(reply.projects_without_folder[0]
        .unreachable_folders
        .is_empty());
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Entry {
    Dir,
    File,
    Missing,
    NotDir,
    Denied,
}

fn fake_stat<'a>(
    tree: &'a HashMap<String, Entry>,
    calls: &'a RefCell<Vec<String>>,
) -> impl Fn(&Path) -> std::io::Result<bool> + 'a {
    move |path| {
        let name = path.to_str().unwrap().to_owned();
        calls.borrow_mut().push(name.clone());
        match tree.get(&name).copied().unwrap_or(Entry::Missing) {
            Entry::Dir => Ok(true),
            Entry::File => Ok(false),
            Entry::Missing => Err(std::io::Error::from(std::io::ErrorKind::NotFound)),
            Entry::NotDir => Err(std::io::Error::from(std::io::ErrorKind::NotADirectory)),
            Entry::Denied => Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied)),
        }
    }
}

fn tree(entries: &[(&str, Entry)]) -> HashMap<String, Entry> {
    entries
        .iter()
        .map(|(path, entry)| ((*path).to_owned(), *entry))
        .collect()
}

#[cfg(unix)]
#[test]
fn macos_drive_rules_separate_missing_from_unreachable_and_unknown() {
    use Presence::{Missing, Neither, Unreachable};
    let cases = [
        ("/Volumes/usb/work", tree(&[]), Unreachable, 2),
        (
            "/Volumes/usb/work",
            tree(&[("/Volumes/usb", Entry::Dir)]),
            Missing,
            2,
        ),
        // A mount root that is a plain file still means the drive is here.
        (
            "/Volumes/usb/work",
            tree(&[("/Volumes/usb", Entry::File)]),
            Missing,
            2,
        ),
        // A `NotDir` error on the mount root means it cannot exist there.
        (
            "/Volumes/usb/work",
            tree(&[("/Volumes/usb", Entry::NotDir)]),
            Unreachable,
            2,
        ),
        ("/Volumes/usb", tree(&[]), Unreachable, 1),
        // `/Volumes` itself is not a `/Volumes/<name>` volume root.
        ("/Volumes", tree(&[]), Missing, 1),
        ("/home/anna/work", tree(&[]), Missing, 1),
        (
            "/Volumes/usb/work",
            tree(&[("/Volumes/usb/work", Entry::Dir)]),
            Neither,
            1,
        ),
        (
            "/Volumes/usb/work",
            tree(&[("/Volumes/usb/work", Entry::File)]),
            Missing,
            1,
        ),
    ];
    for (path, entries, expected, looks) in cases {
        let calls = RefCell::new(Vec::new());
        let got = folder_presence_on(
            Path::new(path),
            Platform::MacOs,
            &fake_stat(&entries, &calls),
        );
        assert_eq!(got, expected, "macOS {path} in {entries:?}");
        assert_eq!(
            calls.borrow().len(),
            looks,
            "looks for {path}: {:?}",
            calls.borrow()
        );
    }

    // Permission errors never name a folder missing or unreachable. When the
    // folder itself can't be checked the mount root isn't even looked at.
    let calls = RefCell::new(Vec::new());
    let entries = tree(&[("/Volumes/usb/work", Entry::Denied)]);
    assert_eq!(
        folder_presence_on(
            Path::new("/Volumes/usb/work"),
            Platform::MacOs,
            &fake_stat(&entries, &calls)
        ),
        Neither
    );
    assert_eq!(*calls.borrow(), vec!["/Volumes/usb/work".to_owned()]);

    // When the mount root can't be checked either, the drive is uncertain.
    let calls = RefCell::new(Vec::new());
    let entries = tree(&[("/Volumes/usb", Entry::Denied)]);
    assert_eq!(
        folder_presence_on(
            Path::new("/Volumes/usb/work"),
            Platform::MacOs,
            &fake_stat(&entries, &calls)
        ),
        Neither
    );
    assert_eq!(
        *calls.borrow(),
        vec!["/Volumes/usb/work".to_owned(), "/Volumes/usb".to_owned()]
    );
    // A non-directory on the way to the folder: the folder isn't there, and
    // if its mount root can't be checked either, the drive is uncertain.
    let entries = tree(&[
        ("/Volumes/usb", Entry::Denied),
        ("/Volumes/usb/work", Entry::NotDir),
    ]);
    let calls = RefCell::new(Vec::new());
    assert_eq!(
        folder_presence_on(
            Path::new("/Volumes/usb/work"),
            Platform::MacOs,
            &fake_stat(&entries, &calls)
        ),
        Neither
    );
    assert_eq!(
        *calls.borrow(),
        vec!["/Volumes/usb/work".to_owned(), "/Volumes/usb".to_owned()]
    );
    let entries = tree(&[
        ("/Volumes/usb", Entry::Dir),
        ("/Volumes/usb/work", Entry::NotDir),
    ]);
    assert_eq!(
        folder_presence_on(
            Path::new("/Volumes/usb/work"),
            Platform::MacOs,
            &fake_stat(&entries, &RefCell::new(Vec::new()))
        ),
        Missing
    );
}

#[cfg(unix)]
#[test]
fn linux_drive_rules_separate_missing_from_unreachable_mnt_and_unknown() {
    use Presence::{Missing, Neither, Unreachable};
    for mount in ["/media/anna/usb", "/run/media/anna/usb"] {
        let root = mount;
        let under = format!("{mount}/work");
        assert_eq!(
            folder_presence_on(
                Path::new(&under),
                Platform::Linux,
                &fake_stat(&tree(&[]), &RefCell::new(Vec::new()))
            ),
            Unreachable
        );
        let entries = tree(&[(root, Entry::Dir)]);
        assert_eq!(
            folder_presence_on(
                Path::new(&under),
                Platform::Linux,
                &fake_stat(&entries, &RefCell::new(Vec::new()))
            ),
            Missing
        );
        assert_eq!(
            folder_presence_on(
                Path::new(mount),
                Platform::Linux,
                &fake_stat(&tree(&[]), &RefCell::new(Vec::new()))
            ),
            Unreachable
        );
    }

    for path in [
        // Above the `<user>/<name>` mount point level, not below a mount root.
        "/media/anna",
        "/run/media/anna",
        "/media",
        "/home/anna/work",
    ] {
        assert_eq!(
            folder_presence_on(
                Path::new(path),
                Platform::Linux,
                &fake_stat(&tree(&[]), &RefCell::new(Vec::new()))
            ),
            Missing,
            "{path}"
        );
    }

    // Below `/mnt` a mount point directory can stay after a drive unmounts, so
    // nothing is named and the mount directory itself is not probed further.
    for path in ["/mnt/usb/work", "/mnt/usb", "/mnt/a/b/c"] {
        let calls = RefCell::new(Vec::new());
        assert_eq!(
            folder_presence_on(
                Path::new(path),
                Platform::Linux,
                &fake_stat(&tree(&[]), &calls)
            ),
            Neither
        );
        assert_eq!(*calls.borrow(), vec![path.to_owned()]);
    }

    for entries in [
        tree(&[("/media/anna/usb/work", Entry::Denied)]),
        tree(&[("/media/anna/usb", Entry::Denied)]),
    ] {
        assert_eq!(
            folder_presence_on(
                Path::new("/media/anna/usb/work"),
                Platform::Linux,
                &fake_stat(&entries, &RefCell::new(Vec::new()))
            ),
            Neither
        );
    }
}

#[test]
fn windows_drive_rules_work_by_path_spelling_on_any_host() {
    use Presence::{Missing, Neither, Unreachable};
    for (path, root_text, root_prefix) in [
        (r"C:\work\sub", r"C:\", r"C:\"),
        ("C:/work/sub", "C:/", "C:/"),
        (r"\\?\C:\work\sub", r"C:\", r"C:\"),
        (r"c:\work", r"c:\", r"c:\"),
    ] {
        let calls = RefCell::new(Vec::new());
        assert_eq!(
            folder_presence_on(
                Path::new(path),
                Platform::Windows,
                &fake_stat(&tree(&[]), &calls)
            ),
            Unreachable,
            "{path}"
        );
        assert_eq!(
            *calls.borrow(),
            vec![path.to_owned(), root_prefix.to_owned()]
        );
        let entries = tree(&[(root_text, Entry::Dir)]);
        assert_eq!(
            folder_presence_on(
                Path::new(path),
                Platform::Windows,
                &fake_stat(&entries, &RefCell::new(Vec::new()))
            ),
            Missing
        );
    }

    // Drive root itself missing is looked at only once.
    let calls = RefCell::new(Vec::new());
    assert_eq!(
        folder_presence_on(
            Path::new(r"D:\"),
            Platform::Windows,
            &fake_stat(&tree(&[]), &calls)
        ),
        Unreachable
    );
    assert_eq!(*calls.borrow(), vec![r"D:\".to_owned()]);

    assert_eq!(
        folder_presence_on(
            Path::new(r"C:\work\sub"),
            Platform::Windows,
            &fake_stat(&tree(&[(r"C:\", Entry::File)]), &RefCell::new(Vec::new()))
        ),
        Missing
    );
    for entries in [
        tree(&[(r"C:\work\sub", Entry::Denied)]),
        tree(&[(r"C:\", Entry::Denied)]),
    ] {
        assert_eq!(
            folder_presence_on(
                Path::new(r"C:\work\sub"),
                Platform::Windows,
                &fake_stat(&entries, &RefCell::new(Vec::new()))
            ),
            Neither
        );
    }
    let calls = RefCell::new(Vec::new());
    assert_eq!(
        folder_presence_on(
            Path::new(r"C:\work\sub"),
            Platform::Windows,
            &fake_stat(&tree(&[(r"C:\work\sub", Entry::Denied)]), &calls)
        ),
        Neither
    );
    assert_eq!(*calls.borrow(), vec![r"C:\work\sub".to_owned()]);
    let calls = RefCell::new(Vec::new());
    assert_eq!(
        folder_presence_on(
            Path::new(r"C:\work\sub"),
            Platform::Windows,
            &fake_stat(&tree(&[(r"C:\", Entry::Denied)]), &calls)
        ),
        Neither
    );
    assert_eq!(
        *calls.borrow(),
        vec![r"C:\work\sub".to_owned(), r"C:\".to_owned()]
    );
}

#[test]
fn real_disk_folders_files_and_permission_errors_have_the_right_presence() {
    let dir = tempfile::tempdir().unwrap();
    let here = dir.path().join("here");
    std::fs::create_dir(&here).unwrap();
    let gone = dir.path().join("gone");
    let file = dir.path().join("file");
    std::fs::write(&file, b"plain file").unwrap();
    let under_file = file.join("child");

    assert_eq!(folder_presence(&here), Presence::Neither);
    assert_eq!(folder_presence(&file), Presence::Missing);
    assert_eq!(folder_presence(&under_file), Presence::Missing);
    assert_eq!(folder_presence(&gone), Presence::Missing);

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let locked = dir.path().join("locked");
        std::fs::create_dir(&locked).unwrap();
        let child = locked.join("inside");
        std::fs::create_dir(&child).unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
        // Root (or a privileged runner) can still read the folder; only check
        // the permission rule when the lock actually blocks us.
        if std::fs::read_dir(&locked).is_err() {
            assert_eq!(folder_presence(&child), Presence::Neither);
        }
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
}
