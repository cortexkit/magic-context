use std::{
    collections::BTreeSet,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex, PoisonError,
    },
};

use mc_db::{
    shared_changes::{placed_project, project_held, ProjectEligibility},
    shared_store::{erasure_generation, may_relay},
};
use mc_share::{store::Unavailable, wire::Part, Version};

use crate::context_db::ContextDb;

/// One step can await the vault and other hub requests between selecting an
/// export and submitting it. Keep enough input to check that gap without
/// reopening sealed bytes or keeping a full set's bodies in memory.
pub(super) struct Export {
    db: Arc<ContextDb>,
    fleet: Arc<ProjectEligibility>,
    buffered: Mutex<Buffered>,
    refused: AtomicBool,
    sent: AtomicBool,
}

type Addresses = BTreeSet<(String, bool)>;

#[derive(Default)]
struct Buffered {
    mail: Vec<Version>,
    parts: Vec<Addresses>,
    mail_generation: Option<i64>,
    file_generation: Option<i64>,
}

impl Export {
    pub(super) fn new(db: Arc<ContextDb>, fleet: Arc<ProjectEligibility>) -> Self {
        Self {
            db,
            fleet,
            buffered: Mutex::default(),
            refused: AtomicBool::new(false),
            sent: AtomicBool::new(false),
        }
    }

    pub(super) fn prepare_mail(&self, versions: &[Version]) {
        self.buffered
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .mail = versions.to_vec();
    }

    pub(super) fn begin_mail(&self) -> Result<(), Unavailable> {
        let generation = self.generation()?;
        let mut buf = self.buffered.lock().unwrap_or_else(PoisonError::into_inner);
        buf.mail_generation = Some(generation);
        Ok(())
    }

    pub(super) fn prepare_file(&self) -> Result<(), Unavailable> {
        let generation = self.generation()?;
        let mut buf = self.buffered.lock().unwrap_or_else(PoisonError::into_inner);
        buf.parts.clear();
        buf.file_generation = Some(generation);
        Ok(())
    }

    fn generation(&self) -> Result<i64, Unavailable> {
        self.db
            .with_connection(|conn| erasure_generation(conn))
            .map_err(|_| Unavailable)
    }

    pub(super) fn prepare_part(&self, part: &Part) {
        let addresses = part
            .versions
            .iter()
            .filter_map(placed_project)
            .map(|(id, fleet)| (id.to_owned(), fleet))
            .collect();
        self.buffered
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .parts
            .push(addresses);
    }

    pub(super) fn mail(&self) -> bool {
        let buf = self.buffered.lock().unwrap_or_else(PoisonError::into_inner);
        if buf.mail.is_empty() {
            // Opaque carried mail is returned unchanged. Its sender's policy
            // decided what could be put in it; without its key we have no body.
            return true;
        }
        self.admit(self.db.with_connection(|conn| {
            same_generation(conn, buf.mail_generation)
                && buf
                    .mail
                    .iter()
                    .all(|version| may_relay(conn, version, Some(&*self.fleet)))
        }))
    }

    pub(super) fn file(&self, index: Option<u32>) -> bool {
        let buf = self.buffered.lock().unwrap_or_else(PoisonError::into_inner);
        let parts = match index {
            Some(index) => match buf.parts.get(index as usize) {
                Some(part) => std::slice::from_ref(part),
                None => return self.admit(false),
            },
            None => buf.parts.as_slice(),
        };
        let addresses: BTreeSet<_> = parts.iter().flat_map(|ids| ids.iter()).collect();
        self.admit(self.db.with_connection(|conn| {
            same_generation(conn, buf.file_generation)
                && addresses.into_iter().all(|(id, fleet)| {
                    !project_held(conn, id).unwrap_or(true)
                        && (!fleet || (self.fleet)(conn, id).unwrap_or(false))
                })
        }))
    }

    fn admit(&self, allowed: bool) -> bool {
        if !allowed {
            self.refused.store(true, Ordering::Relaxed);
        }
        allowed
    }

    pub(super) fn take_refusal(&self) -> bool {
        self.refused.swap(false, Ordering::Relaxed)
    }

    pub(super) fn record_send(&self) {
        self.sent.store(true, Ordering::Relaxed);
    }

    pub(super) fn take_send(&self) -> bool {
        self.sent.swap(false, Ordering::Relaxed)
    }
}

fn same_generation(conn: &rusqlite::Connection, observed: Option<i64>) -> bool {
    observed.is_none_or(|generation| erasure_generation(conn).ok() == Some(generation))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_unprepared_part_is_refused_even_after_a_valid_part() {
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap());
        let export = Export::new(db, Arc::new(|_, _| Ok(true)));
        export.prepare_part(&Part {
            versions: vec![],
            carried: vec![],
        });
        assert!(export.file(Some(0)));
        assert!(!export.file(Some(1)));
        assert!(export.take_refusal());
    }

    #[test]
    fn a_mark_added_after_selection_blocks_buffered_mail_and_file_parts() {
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap());
        let export = Export::new(db.clone(), Arc::new(|_, _| Ok(true)));
        let fields =
            serde_json::json!({"row_kind":"observation", "project_id":"home", "content":"text"});
        let row = Version::new(
            "observation".into(),
            mc_share::Rank::default(),
            mc_share::Content::Body {
                fields: fields.as_object().unwrap().clone(),
            },
        )
        .unwrap();
        export.prepare_mail(std::slice::from_ref(&row));
        export.prepare_part(&Part {
            versions: vec![row],
            carried: vec![],
        });
        assert!(export.mail());
        assert!(export.file(Some(0)));

        db.with_connection(|conn| {
            conn.execute(
                "INSERT INTO context_store_meta(key,value) VALUES ('ck_mc_local_project:home','')",
                [],
            )
            .unwrap()
        });
        assert!(!export.mail());
        assert!(!export.file(Some(0)));
        assert!(!export.file(None));
        assert!(export.take_refusal());
    }

    #[test]
    fn a_committed_erasure_blocks_mail_parts_and_heads_buffered_before_it() {
        use mc_db::shared_store::change_over::{begin, convert, finish, OldStream};

        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap());
        begin(
            &db,
            OldStream {
                last_seq: 0,
                gap: true,
            },
        )
        .unwrap();
        while !convert(&db, 10).unwrap().finished {}
        assert!(finish(&db).unwrap().is_some());
        let export = Export::new(db.clone(), Arc::new(|_, _| Ok(true)));
        let version = Version::new(
            "to-delete".into(),
            mc_share::Rank::default(),
            mc_share::Content::Body {
                fields: serde_json::from_value(
                    serde_json::json!({"row_kind":"observation","content":"to delete"}),
                )
                .unwrap(),
            },
        )
        .unwrap();
        export.begin_mail().unwrap();
        export.prepare_mail(std::slice::from_ref(&version));
        export.prepare_file().unwrap();
        export.prepare_part(&Part {
            versions: vec![version],
            carried: vec![],
        });
        assert!(export.mail());
        assert!(export.file(Some(0)));
        db.with_connection(|conn| {
            let tx = conn.transaction().unwrap();
            mc_db::shared_store::erase(&tx, "to-delete").unwrap();
            tx.commit().unwrap();
        });
        assert!(!export.mail());
        assert!(!export.file(Some(0)));
        assert!(!export.file(None));
    }
}
