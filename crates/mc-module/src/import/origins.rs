//! The durable map from a source key to its local copy.

use rusqlite::{params, OptionalExtension, Transaction};

pub(crate) struct Origin {
    pub destination_key: String,
    pub import_id: String,
}

#[derive(Clone, Copy)]
pub(crate) struct SourceKey<'a> {
    pub namespace: &'a str,
    pub table: &'a str,
    pub key: &'a str,
}

impl SourceKey<'_> {
    pub(crate) fn find(self, tx: &Transaction<'_>) -> rusqlite::Result<Option<Origin>> {
        tx.prepare_cached(
            "SELECT destination_key, import_id FROM mc_import_origins
              WHERE namespace = ?1 AND source_table = ?2 AND source_key = ?3",
        )?
        .query_row(params![self.namespace, self.table, self.key], |row| {
            Ok(Origin {
                destination_key: row.get(0)?,
                import_id: row.get(1)?,
            })
        })
        .optional()
    }

    /// Call in the same IMMEDIATE transaction that checked for this origin
    /// and inserted the destination row.
    pub(crate) fn record(
        self,
        tx: &Transaction<'_>,
        destination: &str,
        import_id: &str,
    ) -> rusqlite::Result<()> {
        tx.prepare_cached(
            "INSERT INTO mc_import_origins
                 (namespace, source_table, source_key, destination_key, import_id)
             VALUES (?1, ?2, ?3, ?4, ?5)",
        )?
        .execute(params![
            self.namespace,
            self.table,
            self.key,
            destination,
            import_id
        ])?;
        Ok(())
    }
}
