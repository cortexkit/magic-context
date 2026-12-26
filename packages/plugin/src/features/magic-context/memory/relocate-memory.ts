import type { Database } from "../../../shared/sqlite";
import type { MemoryStatus } from "./types";

/**
 * Memory relocation primitives shared by the v22 dir-identity backfill and the
 * `doctor migrate-session` command (re-homing a session to a different project).
 *
 * All operations are collision-aware against UNIQUE(project_path, category,
 * normalized_hash): the target identity may already hold an equivalent memory,
 * and a blind write there would abort the surrounding transaction. MUST run
 * inside a transaction.
 */

export interface RelocateMemorySelection {
    /** Status set to operate on. Archived memories are deliberately excluded by
     *  default — they are suppressed history, not injectable knowledge. */
    statuses?: MemoryStatus[];
    /** When set, restrict to memories whose `source_session_id` matches (the
     *  "only memories originated from this session" option). */
    sourceSessionId?: string;
}

const DEFAULT_STATUSES: MemoryStatus[] = ["active", "permanent"];

/**
 * Resolve the memory ids under `fromProjectPath` that a relocation should act
 * on, honoring the status filter and the optional originator-session filter.
 */
export function selectRelocatableMemoryIds(
    db: Database,
    fromProjectPath: string,
    selection: RelocateMemorySelection = {},
): number[] {
    const statuses = selection.statuses ?? DEFAULT_STATUSES;
    if (statuses.length === 0) return [];
    const statusPlaceholders = statuses.map(() => "?").join(", ");
    const params: Array<string> = [fromProjectPath, ...statuses];
    let sql = `SELECT id FROM memories WHERE project_path = ? AND status IN (${statusPlaceholders})`;
    if (selection.sourceSessionId !== undefined) {
        sql += " AND source_session_id = ?";
        params.push(selection.sourceSessionId);
    }
    sql += " ORDER BY id ASC";
    const rows = db.prepare(sql).all(...params) as Array<{ id: number }>;
    return rows.map((row) => row.id);
}

type MemoryRow = Record<string, unknown>;

/** What a target needs from a live row to be that memory again, as far as the table has it. */
const LIVE_STATE_COLUMNS = [
    "status",
    "expires_at",
    // Scope and sharing are set together with the importance. A private memory must
    // not become shared because an old row with its text was.
    "importance",
    "scope",
    "shareable",
    "classified_at",
    "verification_status",
    "verified_at",
    "source_session_id",
    "source_type",
    "superseded_by_memory_id",
    // Holds the reason the target was archived, among other things.
    "metadata_json",
] as const;

/** What a new memory gets when nobody has rated it. */
const UNSET_IMPORTANCE = 50;

export function isLiveMemory(row: MemoryRow, now: number): boolean {
    const status = row.status ?? "active";
    if (status !== "active" && status !== "permanent") return false;
    return typeof row.expires_at !== "number" || row.expires_at > now;
}

export function importanceOf(row: MemoryRow): number {
    return typeof row.importance === "number" ? row.importance : UNSET_IMPORTANCE;
}

/**
 * Two rows with the same text become one, and `target` is the one that stays. A
 * live memory must not disappear because the target was archived, replaced or has
 * expired, so such a target takes over the live row's state. When both are live,
 * the target keeps its state and gets the stronger of the two for permanence,
 * importance and end date. A source that isn't live changes nothing.
 *
 * Expects complete rows, read before the caller changed either of them.
 */
export function inheritLiveMemoryState(
    db: Database,
    source: MemoryRow,
    target: MemoryRow,
    now: number,
): "revived" | "strengthened" | "unchanged" {
    if (!isLiveMemory(source, now)) return "unchanged";
    const revived = !isLiveMemory(target, now);
    const next: MemoryRow = {};
    if (revived) {
        for (const column of LIVE_STATE_COLUMNS) {
            if (column in target) next[column] = source[column];
        }
        next.status = source.status ?? "active";
    } else {
        if (source.status === "permanent" && target.status !== "permanent") {
            next.status = "permanent";
        }
        if (importanceOf(source) > importanceOf(target)) next.importance = source.importance;
        if (
            typeof target.expires_at === "number" &&
            (typeof source.expires_at !== "number" || source.expires_at > target.expires_at)
        ) {
            next.expires_at = source.expires_at;
        }
        if (Object.keys(next).length === 0) return "unchanged";
    }
    if ("updated_at" in target) next.updated_at = now;
    const columns = Object.keys(next);
    db.prepare(
        `UPDATE memories SET ${columns.map((column) => `${column} = ?`).join(", ")} WHERE id = ?`,
    ).run(...(Object.values(next) as Array<string | number | null>), target.id as number);
    return revived ? "revived" : "strengthened";
}

function readMemoryRow(db: Database, id: number): MemoryRow | undefined {
    return (
        (db.prepare("SELECT * FROM memories WHERE id = ?").get(id) as
            | MemoryRow
            | null
            | undefined) ?? undefined
    );
}

/** The other row that holds this memory's text under an identity, if there is one. */
function findEquivalentMemory(
    db: Database,
    row: MemoryRow,
    identity: string,
): MemoryRow | undefined {
    const found = db
        .prepare(
            `SELECT * FROM memories
             WHERE project_path = ? AND category = ? AND normalized_hash = ? AND id <> ?
             LIMIT 1`,
        )
        .get(identity, row.category as string, row.normalized_hash as string, row.id as number) as
        | MemoryRow
        | null
        | undefined;
    return found ?? undefined;
}

/**
 * A revived memory must not keep the files the old row was checked against. A moved
 * memory brings its own. A copied one has none, like every new copy, so the next
 * verification run looks for its files in the new project.
 */
function replaceMemoryVerifications(db: Database, targetId: number, movedFromId?: number): void {
    const exists = db
        .prepare("SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?")
        .get("memory_verifications");
    if (!exists) return;
    db.prepare("DELETE FROM memory_verifications WHERE memory_id = ?").run(targetId);
    if (movedFromId === undefined) return;
    db.prepare("UPDATE memory_verifications SET memory_id = ? WHERE memory_id = ?").run(
        targetId,
        movedFromId,
    );
}

/**
 * Collision-aware single-row rekey. If the target identity already holds an
 * equivalent memory (same category + normalized_hash), merge into it (keep the
 * larger seen_count and a live state, delete the source — embedding FK-cascades)
 * instead of aborting the transaction on the UNIQUE violation; otherwise do the
 * guarded UPDATE. Returns true if the row was rekeyed or merged. MUST run inside a
 * transaction.
 */
export function rekeyMemoryRowWithCollisionMerge(
    db: Database,
    rowId: number,
    fromProjectPath: string,
    toIdentity: string,
    now = Date.now(),
): boolean {
    const row = readMemoryRow(db, rowId);
    if (!row) return false;

    const collision = findEquivalentMemory(db, row, toIdentity);
    if (collision) {
        const targetId = collision.id as number;
        const targetSeen = Number(collision.seen_count ?? 1);
        const mergedSeen = Math.max(targetSeen, Number(row.seen_count ?? 1));
        if (mergedSeen !== targetSeen) {
            db.prepare("UPDATE memories SET seen_count = ? WHERE id = ?").run(mergedSeen, targetId);
        }
        if (inheritLiveMemoryState(db, row, collision, now) === "revived") {
            replaceMemoryVerifications(db, targetId, rowId);
        }
        // Preserve an embedding on the surviving target BEFORE the source row's
        // embedding FK-cascades away on DELETE (memory_embeddings.memory_id
        // REFERENCES memories(id) ON DELETE CASCADE). INSERT OR IGNORE keeps the
        // target's existing embedding when it has one; otherwise it adopts the
        // source's — so a merged memory never ends up with NO vector (the two are
        // equivalent: same category + normalized_hash, so either vector is valid).
        db.prepare(
            `INSERT OR IGNORE INTO memory_embeddings (memory_id, embedding, model_id)
             SELECT ?, embedding, model_id FROM memory_embeddings WHERE memory_id = ?`,
        ).run(targetId, rowId);
        db.prepare("DELETE FROM memories WHERE id = ?").run(rowId);
        return true;
    }

    const result = db
        .prepare("UPDATE memories SET project_path = ? WHERE id = ? AND project_path = ?")
        .run(toIdentity, rowId, fromProjectPath) as { changes?: number };
    return (result.changes ?? 0) > 0;
}

export interface RelocateResult {
    /** Rows rekeyed/inserted under the target identity. */
    relocated: number;
    /** Rows merged into a pre-existing equivalent at the target. A copy counts one
     *  only when it changed that equivalent. */
    merged: number;
    /** Rows skipped because the target already held them (copy only). */
    skipped: number;
}

/**
 * MOVE a set of memory ids from `fromProjectPath` to `toIdentity`. The source
 * project loses them. Collision-safe (merge into an existing equivalent at the
 * target). Embeddings follow automatically (memory_id is unchanged on a rekey,
 * FK-cascade on a merge-delete). MUST run inside a transaction.
 */
export function moveMemoriesToProject(
    db: Database,
    ids: number[],
    fromProjectPath: string,
    toIdentity: string,
    now = Date.now(),
): RelocateResult {
    let relocated = 0;
    let merged = 0;
    for (const id of ids) {
        // Detect the merge branch by checking for a pre-existing equivalent
        // before the rekey, so we can report move-vs-merge accurately.
        const row = db
            .prepare("SELECT category, normalized_hash FROM memories WHERE id = ?")
            .get(id) as { category: string; normalized_hash: string } | undefined;
        if (!row) continue;
        const collision = db
            .prepare(
                `SELECT id FROM memories WHERE project_path = ? AND category = ? AND normalized_hash = ? LIMIT 1`,
            )
            .get(toIdentity, row.category, row.normalized_hash) as { id: number } | undefined;
        const changed = rekeyMemoryRowWithCollisionMerge(db, id, fromProjectPath, toIdentity, now);
        if (!changed) continue;
        if (collision && collision.id !== id) merged += 1;
        else relocated += 1;
    }
    return { relocated, merged, skipped: 0 };
}

const memoryCopyColumnsCache = new WeakMap<Database, string[]>();
function getMemoryCopyColumns(db: Database): string[] {
    const cached = memoryCopyColumnsCache.get(db);
    if (cached) return cached;
    const columns = db.prepare("PRAGMA table_info(memories)").all() as Array<{ name?: string }>;
    // Every column EXCEPT the autoincrement id — the copy gets a fresh id.
    const names = columns
        .map((c) => c.name)
        .filter((n): n is string => typeof n === "string" && n !== "id");
    memoryCopyColumnsCache.set(db, names);
    return names;
}

/**
 * COPY a set of memory ids under `toIdentity`, leaving the source rows intact.
 * Each copy gets a fresh id; its embedding (if any) is duplicated. Collision-safe
 * via INSERT OR IGNORE against the UNIQUE constraint — a row already present at
 * the target is not duplicated: it takes over the source's live state when it needs
 * it (see inheritLiveMemoryState) and is skipped otherwise. `project_path` is overridden to the
 * target; all other columns (including source_session_id and timestamps) are
 * preserved for provenance. MUST run inside a transaction.
 */
export function copyMemoriesToProject(
    db: Database,
    ids: number[],
    toIdentity: string,
    now = Date.now(),
): RelocateResult {
    const columns = getMemoryCopyColumns(db);
    const selectExprs = columns.map((c) => (c === "project_path" ? "? AS project_path" : c));
    const insertSql = `INSERT OR IGNORE INTO memories (${columns.join(", ")})
        SELECT ${selectExprs.join(", ")} FROM memories WHERE id = ?`;
    const insertStmt = db.prepare(insertSql);
    const copyEmbeddingStmt = db.prepare(
        `INSERT OR IGNORE INTO memory_embeddings (memory_id, embedding, model_id)
         SELECT ?, embedding, model_id FROM memory_embeddings WHERE memory_id = ?`,
    );
    let relocated = 0;
    let merged = 0;
    let skipped = 0;
    for (const id of ids) {
        const result = insertStmt.run(toIdentity, id) as {
            changes?: number;
            lastInsertRowid?: number | bigint;
        };
        if ((result.changes ?? 0) > 0) {
            relocated += 1;
            copyEmbeddingStmt.run(Number(result.lastInsertRowid), id);
            continue;
        }
        const row = readMemoryRow(db, id);
        const existing = row && findEquivalentMemory(db, row, toIdentity);
        const change = row && existing && inheritLiveMemoryState(db, row, existing, now);
        if (!existing || !change || change === "unchanged") {
            skipped += 1;
            continue;
        }
        merged += 1;
        const existingId = existing.id as number;
        if (change === "revived") replaceMemoryVerifications(db, existingId);
        copyEmbeddingStmt.run(existingId, id);
    }
    return { relocated, merged, skipped };
}
