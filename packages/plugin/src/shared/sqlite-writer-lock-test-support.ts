import { type Database, withoutSqliteTransformPass, withSqliteTransformPass } from "./sqlite";

/** Wait for the process's in-flight indexing transaction before taking a test lock. */
export async function beginTestWriterLock(db: Database): Promise<void> {
    // Keep new indexing chunks out until SQLite grants the lock, not during the pass under test.
    await withSqliteTransformPass(async () => {
        // The locker needs the reservation, not the serving pass's SQLite retry budget.
        withoutSqliteTransformPass(() => db.exec("BEGIN IMMEDIATE"));
    });
}
