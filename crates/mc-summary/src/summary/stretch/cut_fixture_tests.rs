use crate::context_db::ContextDb;
use crate::summary::validate::ValidatedCompartment;

pub const SESSION: &str = "cut";

pub fn row(sequence: u64, body: &str) -> ValidatedCompartment {
    ValidatedCompartment {
        sequence,
        start_message: 10 * sequence,
        end_message: 10 * sequence + 9,
        title: "Title".into(),
        content: "Full form".into(),
        p1: Some("Full form".into()),
        p2: Some(body.into()),
        importance: Some(75),
        start_message_id: String::new(),
        end_message_id: String::new(),
        p3: None,
        p4: None,
        episode_type: None,
    }
}

pub fn store() -> (tempfile::TempDir, ContextDb) {
    let temp = tempfile::tempdir().unwrap();
    let db = ContextDb::create(&temp.path().join("context.db")).unwrap();
    (temp, db)
}
