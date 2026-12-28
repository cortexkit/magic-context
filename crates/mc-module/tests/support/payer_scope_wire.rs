use super::*;
use cortexkit_role_compaction::read::SessionRef;
use mc_module::child_scopes::{ChildScopes, ChildUse};
use mc_module::client::{Child, Payer};
use mc_module::context_db::ContextDb;
use subc_client_rs::{HandlerOutcome, ModuleHandle, ModuleHandler, RequestCtx};
use subc_protocol::scope::{ScopeRecord, ScopeRecordOutcome};

const OWNER: &str = "mc-payer-scope-owner";

struct ScopeOwner;

#[subc_client_rs::async_trait]
impl ModuleHandler for ScopeOwner {
    async fn handle(&self, _: RequestCtx, _: Vec<u8>) -> HandlerOutcome {
        panic!("the scope fixture does not serve data-plane requests")
    }
}

async fn connect_owner(fixture: &Fixture) -> (ModuleHandle, tokio::task::JoinHandle<()>) {
    let mut manifest = runner_manifest();
    manifest.module_id = OWNER.into();
    let path = fixture.directory.join("subc-connection.json");
    let (handle, serve) = timeout(
        HANG_GUARD,
        subc_client_rs::serve_with_handle(&path, manifest, ScopeOwner),
    )
    .await
    .unwrap()
    .unwrap();
    (
        handle,
        tokio::spawn(async move {
            let _ = serve.await;
        }),
    )
}

#[tokio::test]
async fn named_child_scopes_resume_after_an_alpha4_sync_on_the_live_daemon() {
    let fixture = Fixture::start(true, Some(OWNER)).await;
    let nonce = read_nonce(fixture.directory.path(), OWNER).await;
    subc_client_rs::retain_launch_nonce_for_hello(nonce).unwrap();
    let path = fixture.directory.join("payer-scopes.db");
    let db = ContextDb::create_for_tests(&path).unwrap();
    let root = fixture.directory.path().to_str().unwrap();
    let legacy_bytes = || {
        db.with_connection(|conn| {
            conn.query_row(
                "SELECT value FROM schema_migrations_meta WHERE key = ?1",
                [format!("ck_mc_child_scopes:{OWNER}")],
                |row| row.get::<_, String>(0),
            )
        })
        .unwrap()
    };
    let children = ["pj-a", "pj-b"].map(|project| Child {
        session: SessionRef::new(RUNNER, HARNESS, format!("side-chat-{project}")),
        project_root: Some(root.into()),
        payer: Payer::Project(project.into()),
    });
    let (handle, task) = connect_owner(&fixture).await;
    let first = ChildScopes::open(OWNER, &path).unwrap();
    first.install(handle);
    let folder = first.for_child(root).await.unwrap();
    let one = first
        .for_session(&children[0], ChildUse::FirstSend)
        .await
        .unwrap();
    let two = first
        .for_session(&children[1], ChildUse::FirstSend)
        .await
        .unwrap();
    let before = legacy_bytes();
    drop(first);
    task.abort();
    let _ = task.await;

    // ck-mc 1.0.0-alpha4 loads only the folder row and replaces the owner's set.
    let (old, task) = connect_owner(&fixture).await;
    let folders: Vec<ScopeRecord> = serde_json::from_str(&before).unwrap();
    let answer = old.scope_sync(1, folders).await.unwrap();
    assert_eq!(answer.results.len(), 1);
    assert_ne!(answer.results[0].outcome, ScopeRecordOutcome::Refused);
    let ended = old
        .scope_describe(one.owner.clone(), one.scope_ref.clone())
        .await
        .unwrap();
    assert!(
        ended.scope.is_none(),
        "alpha4 omitted the first named scope"
    );
    drop(old);
    task.abort();
    let _ = task.await;

    let (handle, task) = connect_owner(&fixture).await;
    let upgraded = ChildScopes::open(OWNER, &path).unwrap();
    upgraded.install(handle.clone());
    assert_eq!(upgraded.for_child(root).await.unwrap(), folder);
    for (chat, previous) in children.into_iter().zip([one, two]) {
        let next = upgraded.for_session(&chat, ChildUse::Resume).await.unwrap();
        assert_eq!(next.scope_ref, previous.scope_ref);
        assert_eq!(next.scope_epoch, Some(2));
        let described = handle
            .scope_describe(next.owner, next.scope_ref)
            .await
            .unwrap();
        assert_eq!(described.scope_epoch, next.scope_epoch);
        assert!(described.scope.is_some(), "the higher epoch must be live");
    }
    assert_eq!(legacy_bytes(), before);
    task.abort();
    let _ = task.await;
}
