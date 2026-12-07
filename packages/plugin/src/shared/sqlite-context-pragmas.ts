import type { Database } from "./sqlite";

/**
 * NORMAL avoids a WAL sync on each commit. WAL still recovers consistently after
 * a crash, but the latest committed work may be lost on power failure. Never use
 * this durability policy in a rollback journal. In-memory test stores cannot use
 * WAL and keep their existing synchronous mode.
 *
 * Call after the schema fence and busy timeout, before any context-store writes.
 * Read-only diagnostics must not switch a legacy store's journal mode.
 *
 * `platform` is injectable so tests can exercise the macOS branch anywhere;
 * production callers leave it at the host default.
 */
export function configureContextDatabasePragmas(
    db: Database,
    readonly = false,
    platform: NodeJS.Platform = process.platform,
): void {
    const [row] = db
        .prepare(readonly ? "PRAGMA journal_mode" : "PRAGMA journal_mode=WAL")
        .all() as { journal_mode?: string }[];
    const mode = row?.journal_mode?.toLowerCase();
    if (mode === "memory" || (readonly && mode !== "wal")) return;
    if (mode !== "wal") {
        throw new Error(
            `context.db requires WAL before synchronous=NORMAL (got ${mode ?? "unknown"})`,
        );
    }
    db.exec("PRAGMA synchronous=NORMAL");
    applyCheckpointFullfsyncPragma(db, readonly, platform);
}

/**
 * On macOS a plain fsync does not force the drive to write its cache, so a
 * checkpoint SQLite believes durable can be lost on power failure.
 * `checkpoint_fullfsync=ON` makes checkpoints, and the first write after a
 * WAL restart, use F_FULLFSYNC (the macOS call that pushes the drive cache
 * to stable storage) instead. The setting is per connection, a no-op on
 * other platforms, and must only be issued on writable connections:
 * read-only handles and in-memory stores never reach it through the shared
 * policy above.
 *
 * Startup backfills and the offline FTS-map repair open writable
 * connections whose journal mode and synchronous level must stay exactly as
 * they are, so they call this directly instead of the full policy. Every
 * other context.db writer goes through configureContextDatabasePragmas.
 */
export function applyCheckpointFullfsyncPragma(
    db: Database,
    readonly = false,
    platform: NodeJS.Platform = process.platform,
): void {
    if (readonly) return;
    if (platform !== "darwin") return;
    db.exec("PRAGMA checkpoint_fullfsync=ON");
}
