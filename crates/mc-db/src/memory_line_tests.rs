use super::*;
use crate::context_db::ContextDb;

pub fn store() -> (tempfile::TempDir, ContextDb) {
    let dir = tempfile::tempdir().unwrap();
    let db = ContextDb::create_for_tests(&dir.path().join("context.db")).unwrap();
    (dir, db)
}

pub fn line(branch: Option<&str>, commit: &str) -> Line {
    Line {
        branch: branch.map(str::to_owned),
        commit: Some(commit.to_owned()),
    }
}

#[cfg(test)]
#[test]
fn sources_share_a_line_only_when_every_one_names_the_same_branch() {
    let (_dir, db) = store();
    db.with_connection(|conn| {
        for id in 1..=4 {
            conn.execute(
                "INSERT INTO memories(id, level, owner_id, category, origin_category, content, normalized_hash,
                                      first_seen_at, created_at, updated_at, last_seen_at)
                 VALUES (?1, 'project', 'pj', 'swe:architecture', 'ARCHITECTURE', ?2, ?2, 1, 1, 1, 1)",
                rusqlite::params![id, format!("memory {id}")],
            )?;
        }
        stamp(conn, 1, Some(&line(Some("next"), &"a".repeat(40))))?;
        stamp(conn, 2, Some(&line(Some("next"), &"b".repeat(40))))?;
        stamp(conn, 3, Some(&line(None, &"a".repeat(40))))?;
        assert_eq!(
            shared(conn, &[1, 2])?,
            Some(Line {
                branch: Some("next".into()),
                commit: None
            })
        );
        assert_eq!(shared(conn, &[1])?, Some(line(Some("next"), &"a".repeat(40))));
        // A detached source, or one without a line, shares none.
        assert_eq!(shared(conn, &[1, 3])?, None);
        assert_eq!(shared(conn, &[1, 4])?, None);
        assert_eq!(shared(conn, &[])?, None);
        Ok::<_, rusqlite::Error>(())
    })
    .unwrap();
}
