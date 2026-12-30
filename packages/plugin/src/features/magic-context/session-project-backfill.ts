import { randomUUID } from "node:crypto";
import { existsSync } from "node:fs";
import { getHarness } from "../../shared/harness";
import { log } from "../../shared/logger";
import type { Database } from "../../shared/sqlite";
import { withoutSqliteTransformPass, withSqliteBackgroundWriter } from "../../shared/sqlite";
import { logSlowWriteTransaction } from "../../shared/write-transaction-timing";
import { isUserHomeDirectory, resolveProjectIdentityForSession } from "./memory/project-identity";
import { backfillSessionProjectIdentity } from "./session-project-storage";

const LEASE_TTL_MS = 10 * 60 * 1000;
const DEAD_DIRECTORY_RECHECK_MS = 24 * 60 * 60 * 1000;
const SESSION_PAGE_SIZE = 100;
const SESSION_QUERY_CHUNK_SIZE = 250;
const YIELD_EVERY_PROCESSED_SESSIONS = 25;
const YIELD_EVERY_IDENTITY_RESOLUTIONS = 2;

export interface SessionProjectBackfillSession {
    sessionId: string;
    directory: string;
}

export type SessionProjectBackfillSource =
    | readonly SessionProjectBackfillSession[]
    | ((
          afterSessionId: string | null,
          limit: number,
      ) =>
          | readonly SessionProjectBackfillSession[]
          | Promise<readonly SessionProjectBackfillSession[]>);

export interface BackfillResult {
    status: "completed" | "already_completed" | "blocked_by_lease" | "lost_lease" | "retry_pending";
    totalSessions: number;
    alreadyMappedSessions: number;
    unmappedSessions: number;
    backfilledSessions: number;
    skippedDeadDirectories: number;
    skippedEmptyDirectories: number;
    durationMs: number;
}

export interface SessionProjectBackfillStateRow {
    harness: string;
    status: "running" | "completed";
    holder_id: string | null;
    started_at: number | null;
    lease_expires_at: number | null;
    completed_at: number | null;
}

interface RunSessionProjectBackfillOptions {
    resolveIdentity?: (directory: string) => string | undefined | Promise<string | undefined>;
    now?: () => number;
    yieldFn?: () => Promise<void>;
    holderId?: string;
    /** Separate a new one-time discovery pass from an older completed pass. */
    leaseKey?: string;
    allowHomeProject?: boolean;
    signal?: AbortSignal;
}

function ensureBackfillStateTable(db: Database): void {
    db.exec(`
        CREATE TABLE IF NOT EXISTS session_project_backfill_state (
            harness TEXT PRIMARY KEY,
            status TEXT NOT NULL CHECK (status IN ('running', 'completed')),
            holder_id TEXT,
            started_at INTEGER,
            lease_expires_at INTEGER,
            completed_at INTEGER
        );
    `);
    const columns = db.prepare("PRAGMA table_info(session_project_backfill_state)").all() as Array<{
        name?: string;
    }>;
    if (!columns.some((column) => column.name === "holder_id")) {
        try {
            db.exec("ALTER TABLE session_project_backfill_state ADD COLUMN holder_id TEXT");
        } catch (error) {
            if (!/duplicate column name/i.test(String(error))) throw error;
        }
    }
}

function withImmediateTransaction<T>(db: Database, fn: () => T): T {
    withoutSqliteTransformPass(() => withSqliteBackgroundWriter(() => db.exec("BEGIN IMMEDIATE")));
    // BEGIN has acquired the write lock; exclude time waiting for other writers.
    const transactionStartedAt = performance.now();
    try {
        const result = fn();
        db.exec("COMMIT");
        logSlowWriteTransaction("session_project_backfill", transactionStartedAt);
        return result;
    } catch (error) {
        try {
            db.exec("ROLLBACK");
        } catch {
            // Ignore rollback failures: the original error is the actionable one.
        }
        throw error;
    }
}

function defaultYieldFn(): Promise<void> {
    return new Promise((resolve) => setTimeout(resolve, 0));
}

function readBackfillLease(db: Database, harness: string) {
    return db
        .prepare(
            `SELECT status, lease_expires_at
             FROM session_project_backfill_state
             WHERE harness = ?`,
        )
        .get(harness) as Pick<SessionProjectBackfillStateRow, "status" | "lease_expires_at"> | null;
}

function isCompletedAndNotDue(lease: ReturnType<typeof readBackfillLease>, now: number): boolean {
    return (
        lease?.status === "completed" &&
        (lease.lease_expires_at === null || lease.lease_expires_at > now)
    );
}

function acquireBackfillLease(
    db: Database,
    harness: string,
    holderId: string,
    now: number,
): "acquired" | "already_completed" | "blocked_by_lease" {
    // Refusing a completed pass needs only a primary-key read, not a write lock.
    // The table is created lazily, so a fresh store falls through to setup.
    try {
        if (isCompletedAndNotDue(readBackfillLease(db, harness), now)) return "already_completed";
    } catch (error) {
        if (
            !(error instanceof Error) ||
            error.message !== "no such table: session_project_backfill_state"
        ) {
            throw error;
        }
    }
    ensureBackfillStateTable(db);
    return withImmediateTransaction(db, () => {
        const current = readBackfillLease(db, harness);

        if (isCompletedAndNotDue(current, now)) return "already_completed";
        if (
            current?.status === "running" &&
            current.lease_expires_at !== null &&
            current.lease_expires_at > now
        ) {
            return "blocked_by_lease";
        }

        db.prepare(
            `INSERT INTO session_project_backfill_state(
                harness,
                status,
                holder_id,
                started_at,
                lease_expires_at,
                completed_at
            )
             VALUES (?, 'running', ?, ?, ?, NULL)
             ON CONFLICT(harness) DO UPDATE SET
                status = 'running',
                holder_id = excluded.holder_id,
                started_at = excluded.started_at,
                lease_expires_at = excluded.lease_expires_at,
                completed_at = NULL`,
        ).run(harness, holderId, now, now + LEASE_TTL_MS);

        return "acquired";
    });
}

function renewBackfillLease(db: Database, harness: string, holderId: string, now: number): boolean {
    ensureBackfillStateTable(db);
    return (
        db
            .prepare(
                `UPDATE session_project_backfill_state
                 SET lease_expires_at = ?
                 WHERE harness = ? AND status = 'running' AND holder_id = ?`,
            )
            .run(now + LEASE_TTL_MS, harness, holderId).changes === 1
    );
}

function markBackfillCompleted(
    db: Database,
    harness: string,
    holderId: string,
    now: number,
    recheckAt: number | null,
): boolean {
    ensureBackfillStateTable(db);
    return (
        db
            .prepare(
                `UPDATE session_project_backfill_state
                 SET status = 'completed', lease_expires_at = ?, completed_at = ?
                 WHERE harness = ? AND status = 'running' AND holder_id = ?`,
            )
            .run(recheckAt, now, harness, holderId).changes === 1
    );
}

function markBackfillRetryPending(
    db: Database,
    harness: string,
    holderId: string,
    now: number,
): boolean {
    ensureBackfillStateTable(db);
    return (
        db
            .prepare(
                `UPDATE session_project_backfill_state
                 SET lease_expires_at = ?
                 WHERE harness = ? AND status = 'running' AND holder_id = ?`,
            )
            .run(now, harness, holderId).changes === 1
    );
}

function dedupeSessions(
    sessions: readonly SessionProjectBackfillSession[],
): SessionProjectBackfillSession[] {
    const sessionsById = new Map<string, SessionProjectBackfillSession>();
    for (const session of sessions) {
        if (!session.sessionId) continue;
        const existing = sessionsById.get(session.sessionId);
        if (!existing || (!existing.directory && session.directory)) {
            sessionsById.set(session.sessionId, {
                sessionId: session.sessionId,
                directory: session.directory,
            });
        }
    }
    return [...sessionsById.values()];
}

function getMappedSessionIds(
    db: Database,
    harness: string,
    sessions: readonly SessionProjectBackfillSession[],
): Set<string> {
    const mapped = new Set<string>();
    for (let index = 0; index < sessions.length; index += SESSION_QUERY_CHUNK_SIZE) {
        const chunk = sessions.slice(index, index + SESSION_QUERY_CHUNK_SIZE);
        if (chunk.length === 0) continue;
        const placeholders = chunk.map(() => "?").join(", ");
        const rows = db
            .prepare(
                `SELECT session_id
                 FROM session_projects
                 WHERE harness = ?
                   AND session_id IN (${placeholders})`,
            )
            .all(harness, ...chunk.map((session) => session.sessionId)) as Array<{
            session_id: string;
        }>;
        for (const row of rows) mapped.add(row.session_id);
    }
    return mapped;
}

function createPageReader(
    source: SessionProjectBackfillSource,
): (
    afterSessionId: string | null,
    limit: number,
) => Promise<readonly SessionProjectBackfillSession[]> {
    if (typeof source === "function") {
        return async (afterSessionId, limit) => source(afterSessionId, limit);
    }

    let sessions: SessionProjectBackfillSession[] | undefined;
    let offset = 0;
    return async (_afterSessionId, limit) => {
        sessions ??= dedupeSessions(source);
        const page = sessions.slice(offset, offset + limit);
        offset += page.length;
        return page;
    };
}

export async function runSessionProjectBackfill(
    db: Database,
    source: SessionProjectBackfillSource,
    options: RunSessionProjectBackfillOptions = {},
): Promise<BackfillResult> {
    // Every write in discovery, including implicit upserts, is background work.
    // A busy acquisition leaves the lease/state available for the next pass.
    return withoutSqliteTransformPass(() =>
        withSqliteBackgroundWriter(() => runSessionProjectBackfillPass(db, source, options)),
    );
}

async function runSessionProjectBackfillPass(
    db: Database,
    source: SessionProjectBackfillSource,
    options: RunSessionProjectBackfillOptions = {},
): Promise<BackfillResult> {
    const startedAt = performance.now();
    const harness = getHarness();
    const now = options.now ?? Date.now;
    const resolveIdentity =
        options.resolveIdentity ??
        ((directory: string) =>
            resolveProjectIdentityForSession(directory, options.allowHomeProject));
    const yieldFn = options.yieldFn ?? defaultYieldFn;
    const holderId = options.holderId ?? randomUUID();

    const result: BackfillResult = {
        status: "completed",
        totalSessions: 0,
        alreadyMappedSessions: 0,
        unmappedSessions: 0,
        backfilledSessions: 0,
        skippedDeadDirectories: 0,
        skippedEmptyDirectories: 0,
        durationMs: 0,
    };

    const baseLeaseKey = options.leaseKey ?? harness;
    // An opted-in pass can map home sessions that a completed default pass skipped.
    const leaseKey = options.allowHomeProject ? `${baseLeaseKey}:allow-home-project` : baseLeaseKey;
    const cancelled = () => {
        result.status = "retry_pending";
        result.durationMs = performance.now() - startedAt;
        return result;
    };
    if (options.signal?.aborted) return cancelled();
    const leaseStatus = acquireBackfillLease(db, leaseKey, holderId, now());
    if (leaseStatus !== "acquired") {
        result.status = leaseStatus;
        result.durationMs = performance.now() - startedAt;
        return result;
    }
    const readPage = createPageReader(source);
    const releaseCancelled = () => {
        markBackfillRetryPending(db, leaseKey, holderId, now());
        return cancelled();
    };

    const finishWithLostLease = (): BackfillResult => {
        result.status = "lost_lease";
        result.durationMs = performance.now() - startedAt;
        return result;
    };
    const yieldAndRenew = async (): Promise<boolean> => {
        if (!renewBackfillLease(db, leaseKey, holderId, now())) return false;
        await yieldFn();
        if (options.signal?.aborted) return false;
        return renewBackfillLease(db, leaseKey, holderId, now());
    };

    const existenceCache = new Map<string, boolean>();
    const identityCache = new Map<string, string>();
    const seenSessionIds = new Set<string>();
    let processedSinceYield = 0;
    let identityResolutionsSinceYield = 0;
    let afterSessionId: string | null = null;

    for (;;) {
        let sourcePage: readonly SessionProjectBackfillSession[];
        try {
            sourcePage = await readPage(afterSessionId, SESSION_PAGE_SIZE);
        } catch (error) {
            if (options.signal?.aborted) return releaseCancelled();
            try {
                if (!markBackfillRetryPending(db, leaseKey, holderId, now())) {
                    log("[session-projects] backfill lease changed before failure cleanup");
                }
            } catch (releaseError) {
                log(
                    `[session-projects] failed to make backfill lease retryable after discovery failed: ${releaseError}`,
                );
            }
            throw error;
        }
        if (options.signal?.aborted) return releaseCancelled();
        if (sourcePage.length === 0) break;
        afterSessionId = sourcePage.at(-1)?.sessionId ?? afterSessionId;
        const page = dedupeSessions(sourcePage).filter((session) => {
            if (seenSessionIds.has(session.sessionId)) return false;
            seenSessionIds.add(session.sessionId);
            return true;
        });
        const mappedSessionIds = getMappedSessionIds(db, harness, page);

        for (const session of page) {
            result.totalSessions += 1;
            processedSinceYield += 1;

            if (mappedSessionIds.has(session.sessionId)) {
                result.alreadyMappedSessions += 1;
            } else {
                result.unmappedSessions += 1;
                if (
                    !session.directory ||
                    (!options.allowHomeProject && isUserHomeDirectory(session.directory))
                ) {
                    result.skippedEmptyDirectories += 1;
                } else {
                    const stillExists =
                        existenceCache.get(session.directory) ?? existsSync(session.directory);
                    existenceCache.set(session.directory, stillExists);
                    if (!stillExists) {
                        result.skippedDeadDirectories += 1;
                    } else {
                        let identity = identityCache.get(session.directory);
                        if (!identity) {
                            if (identityResolutionsSinceYield >= YIELD_EVERY_IDENTITY_RESOLUTIONS) {
                                if (!(await yieldAndRenew()))
                                    return options.signal?.aborted
                                        ? releaseCancelled()
                                        : finishWithLostLease();
                                processedSinceYield = 0;
                                identityResolutionsSinceYield = 0;
                            }
                            try {
                                identity = await resolveIdentity(session.directory);
                            } catch (error) {
                                if (options.signal?.aborted) return releaseCancelled();
                                throw error;
                            }
                            if (options.signal?.aborted) return releaseCancelled();
                            identityResolutionsSinceYield += 1;
                            // A synchronous resolver can block past the lease deadline.
                            // Revalidate ownership before persisting its result.
                            if (!renewBackfillLease(db, leaseKey, holderId, now())) {
                                return finishWithLostLease();
                            }
                            if (identity) identityCache.set(session.directory, identity);
                        }
                        const outcome = backfillSessionProjectIdentity(
                            db,
                            session.sessionId,
                            identity,
                        );
                        if (outcome === "inserted") {
                            result.backfilledSessions += 1;
                        } else if (outcome === "mapped") {
                            result.unmappedSessions -= 1;
                            result.alreadyMappedSessions += 1;
                        } else {
                            result.skippedEmptyDirectories += 1;
                        }
                    }
                }
            }

            if (processedSinceYield >= YIELD_EVERY_PROCESSED_SESSIONS) {
                if (!(await yieldAndRenew()))
                    return options.signal?.aborted ? releaseCancelled() : finishWithLostLease();
                processedSinceYield = 0;
                identityResolutionsSinceYield = 0;
            }
        }

        if (sourcePage.length < SESSION_PAGE_SIZE) break;
    }

    const completedAt = now();
    // A completed row uses the expiry as a recheck time only for missing directories.
    const recheckAt =
        result.skippedDeadDirectories > 0 ? completedAt + DEAD_DIRECTORY_RECHECK_MS : null;
    if (!markBackfillCompleted(db, leaseKey, holderId, completedAt, recheckAt)) {
        return finishWithLostLease();
    }

    result.durationMs = performance.now() - startedAt;
    log(
        `[session-projects] backfilled ${result.backfilledSessions} of ${result.unmappedSessions} unmapped sessions (skipped ${result.skippedDeadDirectories} dead dirs) in ${Math.round(result.durationMs)}ms`,
    );
    return result;
}

export function _getSessionProjectBackfillState(
    db: Database,
    harness = getHarness(),
): SessionProjectBackfillStateRow | null {
    ensureBackfillStateTable(db);
    const row = db
        .prepare("SELECT * FROM session_project_backfill_state WHERE harness = ?")
        .get(harness);
    if (row === null || row === undefined) return null;
    return row as SessionProjectBackfillStateRow;
}
