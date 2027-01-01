import { log } from "../../shared/logger";
import type { Database, Statement } from "../../shared/sqlite";
import { isKnownAutocommit } from "../../shared/sqlite-helpers";

const revisions = new WeakMap<Database, Statement>();
const installedAtSchema = new WeakMap<Database, number>();
const warned = new WeakSet<Database>();
const BINDING_KEY = "chunk_scope_repair_binding_revision";
const ROW_KEY = "chunk_scope_repair_row_revision";

const missingBinding = `NOT EXISTS (SELECT 1 FROM session_projects WHERE session_id = NEW.session_id
    AND harness = NEW.harness AND project_path = NEW.project_path)`;
const bump = (key: string, where = "") =>
    `INSERT INTO schema_migrations_meta(key, value) SELECT '${key}', lower(hex(randomblob(16))) ${where}
    ON CONFLICT(key) DO UPDATE SET value = excluded.value;`;

/** Install connection-local triggers once the store schema is ready. This does not read chunk rows. */
export function installChunkScopeRepairTriggers(db: Database): void {
    if (installedAtSchema.has(db)) return;
    const { schema_version } = db.prepare("PRAGMA main.schema_version").get() as {
        schema_version: number;
    };
    const bumpBinding = bump(BINDING_KEY);
    // A new session has no chunks yet, and subagents start new sessions all
    // the time, so that counts as a row change, which waits for the next
    // maintenance interval. A session that moves is an update.
    db.exec(`CREATE TEMP TRIGGER IF NOT EXISTS mc_chunk_scope_binding_bi
        BEFORE INSERT ON main.session_projects WHEN ${missingBinding}
        BEGIN ${bump(ROW_KEY)} END;
        CREATE TEMP TRIGGER IF NOT EXISTS mc_chunk_scope_binding_au
        AFTER UPDATE ON main.session_projects
        WHEN OLD.session_id IS NOT NEW.session_id OR OLD.harness IS NOT NEW.harness
            OR OLD.project_path IS NOT NEW.project_path
        BEGIN ${bumpBinding} END;
        CREATE TEMP TRIGGER IF NOT EXISTS mc_chunk_scope_rows_bi
        BEFORE INSERT ON main.compartment_chunk_embeddings
        BEGIN
            ${bump(ROW_KEY)}
            ${bump(BINDING_KEY, `WHERE ${missingBinding}`)}
        END;
        CREATE TEMP TRIGGER IF NOT EXISTS mc_chunk_scope_rows_au
        AFTER UPDATE OF project_path, session_id, harness ON main.compartment_chunk_embeddings
        WHEN ${missingBinding}
        BEGIN ${bumpBinding} END;`);
    installedAtSchema.set(db, schema_version);
}

/** Let the next registration scan at once instead of at its next interval. */
export function requestChunkScopeRepair(db: Database): void {
    // Without the triggers, every registration scans anyway.
    if (installedAtSchema.has(db)) db.exec(bump(BINDING_KEY));
}

/**
 * Install the triggers on a freshly opened writable connection, best effort.
 * They only let a later registration skip a scan it has already done; if they
 * cannot be installed, the connection must still open and every registration
 * scans as before. The failure is logged once per connection.
 */
export function tryInstallChunkScopeRepairTriggers(db: Database): void {
    try {
        installChunkScopeRepairTriggers(db);
    } catch (error) {
        forgetAndWarn(db, error);
    }
}

function forgetAndWarn(db: Database, error: unknown): void {
    // Let the next registration try again rather than trusting a partial installation.
    revisions.delete(db);
    installedAtSchema.delete(db);
    if (warned.has(db)) return;
    warned.add(db);
    log("[magic-context] chunk scope repair revision unreadable; checking without the memo", error);
}

export interface ChunkScopeRepairRevision {
    binding: string | null;
    rows: string | null;
    external: number;
    schemaVersion: number;
}

/** A selective local revision, with conservative invalidation for external writers. */
export function readChunkScopeRepairRevision(db: Database): ChunkScopeRepairRevision | null {
    if (!isKnownAutocommit(db)) return null;
    try {
        return readRevision(db);
    } catch (error) {
        // A missing or unreadable revision cannot prove that repair is complete.
        forgetAndWarn(db, error);
        return null;
    }
}

function readRevision(db: Database): ChunkScopeRepairRevision | null {
    let statement = revisions.get(db);
    if (!statement) {
        // Partial schemas can register memory embeddings before the metadata
        // table exists. Keep their repair scans exact without installing triggers.
        if (
            !db
                .prepare(
                    "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'schema_migrations_meta'",
                )
                .get()
        )
            return null;
        installChunkScopeRepairTriggers(db);
        statement = db.prepare(`SELECT
            (SELECT value FROM schema_migrations_meta WHERE key = '${BINDING_KEY}') AS binding,
            (SELECT value FROM schema_migrations_meta WHERE key = '${ROW_KEY}') AS rows,
            (SELECT data_version FROM pragma_data_version) AS external,
            (SELECT schema_version FROM pragma_schema_version) AS schemaVersion`);
        revisions.set(db, statement);
    }
    // Other processes, old builds and Rust writers need not install the TEMP
    // triggers. data_version still detects their commits.
    const row = statement.get() as ChunkScopeRepairRevision | undefined;
    if (!row || !Number.isInteger(row.schemaVersion) || !Number.isInteger(row.external)) {
        return null;
    }
    if (installedAtSchema.get(db) !== row.schemaVersion) {
        // A table rebuild can remove its TEMP triggers along with the old table.
        revisions.delete(db);
        installedAtSchema.delete(db);
        return readRevision(db);
    }
    return row;
}
