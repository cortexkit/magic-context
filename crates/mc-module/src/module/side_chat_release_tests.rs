use super::*;
use crate::attribution::{Attribution, Purpose};
use mc_db::side_chats::Scope;
use std::sync::Mutex;

struct Runner {
    result: Result<(), ClientError>,
    called: Mutex<Vec<SessionRef>>,
}

impl Runner {
    fn new(result: Result<(), ClientError>) -> Self {
        Self {
            result,
            called: Mutex::default(),
        }
    }
}

impl ReleaseClient for Runner {
    async fn release_side_chat(&self, chat: &SessionRef) -> Result<(), ClientError> {
        self.called.lock().unwrap().push(chat.clone());
        self.result.clone()
    }
}

fn queue(db: &ContextDb) -> (SessionRef, i64) {
    let child = SessionRef::new("test-runner", "test-harness", "mc-dream:1-1.0:0.0");
    let purpose = Purpose::dream("task", Some("test-project"));
    assert!(Attribution {
        db,
        purpose: &purpose,
        deletion_fence: None
    }
    .record(&child));
    let now = crate::memory_writes::now_ms();
    db.with_connection(|conn| {
        let tx = conn.transaction().unwrap();
        side_chats::deleted(&tx, &[Scope::Project("test-project")], now).unwrap();
        tx.commit().unwrap();
    });
    (child, now)
}

#[tokio::test]
async fn refused_unreachable_and_unsupported_releases_retry_after_reopening_the_store() {
    for error in [
        ClientError::refused("scope_refused", "refused"),
        ClientError::new("unreachable"),
        ClientError::refused("unknown_method", "unknown call"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("context.db");
        let db = ContextDb::create_for_tests(&path).unwrap();
        let (child, now) = queue(&db);
        let refused = Runner::new(Err(error));
        let (drained, logs) = crate::test_log::logged_async(drain(&db, &refused, || now)).await;
        drained.unwrap();
        assert!(!logs.contains("released="), "{logs}");
        assert_eq!(
            refused.called.lock().unwrap().as_slice(),
            std::slice::from_ref(&child)
        );
        assert!(db
            .with_connection(|conn| side_chats::due(conn, now, 10))
            .unwrap()
            .is_empty());
        drop(db);

        let reopened = ContextDb::open(&path).unwrap();
        let runner = Runner::new(Ok(()));
        let (drained, logs) =
            crate::test_log::logged_async(drain(&reopened, &runner, || now + 5_000)).await;
        drained.unwrap();
        assert_eq!(*runner.called.lock().unwrap(), [child]);
        assert!(logs.contains("released=1"), "{logs}");
        assert!(reopened
            .with_connection(|conn| side_chats::due(conn, now + 10_000, 10))
            .unwrap()
            .is_empty());
    }
}

#[tokio::test]
async fn retries_switch_to_daily_after_nine_days_and_stop_at_ninety() {
    let dir = tempfile::tempdir().unwrap();
    let db = ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap();
    let (child, now) = queue(&db);
    let runner = Runner::new(Err(ClientError::new("unreachable")));
    drain(&db, &runner, || now + FAST_MS).await.unwrap();
    drain(&db, &runner, || now + FAST_MS + DAY_MS - 1)
        .await
        .unwrap();
    assert_eq!(
        runner.called.lock().unwrap().as_slice(),
        std::slice::from_ref(&child)
    );
    drain(&db, &runner, || now + FAST_MS + DAY_MS)
        .await
        .unwrap();
    assert_eq!(
        runner.called.lock().unwrap().as_slice(),
        [child.clone(), child]
    );
    drain(&db, &runner, || now + DEADLINE_MS).await.unwrap();
    assert_eq!(runner.called.lock().unwrap().len(), 2);
    assert!(db
        .with_connection(|conn| side_chats::due(conn, now + DEADLINE_MS, 10))
        .unwrap()
        .is_empty());
}
