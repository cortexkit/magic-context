/// <reference types="bun-types" />

import { afterEach, beforeEach, describe, expect, it, spyOn } from "bun:test";

import type { RawMessage } from "../../hooks/magic-context/read-session-raw";
import { BOOT_QUIET_MS, setBootQuietPeriodForTests } from "../../plugin/boot-quiet";
import * as logger from "../../shared/logger";
import { Database } from "../../shared/sqlite";
import { closeQuietly } from "../../shared/sqlite-helpers";
import {
    getDirtyIndexFloor,
    getLastIndexedOrdinal,
    indexMessagesAfterOrdinal,
} from "./message-index";
import {
    __resetMessageIndexAsyncForTests,
    clearSessionTracking,
    getMessageIndexQueueHeapStats,
    isSessionReconciled,
    releaseReconciliationSource,
    scheduleClearAndReindex,
    scheduleIncrementalIndex,
    scheduleReconciliation,
} from "./message-index-async";
import type { createMessageIndexReconciler } from "./message-index-reconcile-client";
import { initializeDatabase } from "./storage-db";

function createTestDb(): Database {
    const db = new Database(":memory:");
    initializeDatabase(db);
    return db;
}

function message(
    id: string,
    ordinal: number,
    text: string,
    version: string | number | null = null,
): RawMessage {
    return {
        id,
        ordinal,
        role: "user",
        parts: text.length > 0 ? [{ type: "text", text }] : [],
        version,
    };
}

function pagedReader(
    messages: RawMessage[],
    onPage?: (afterOrdinal: number) => void,
): ((sessionId: string) => RawMessage[]) & {
    getCount: (sessionId: string) => number;
    readPage: (
        sessionId: string,
        afterOrdinal: number,
        limit: number,
        finalWatermark: number,
    ) => RawMessage[];
} {
    return Object.assign((_sessionId: string) => messages, {
        getCount: (_sessionId: string) => messages.length,
        readPage: (
            _sessionId: string,
            afterOrdinal: number,
            limit: number,
            finalWatermark: number,
        ) => {
            onPage?.(afterOrdinal);
            return messages
                .filter((entry) => entry.ordinal > afterOrdinal && entry.ordinal <= finalWatermark)
                .slice(0, limit);
        },
    });
}

const watchdogTime = Date.now.bind(Date);
const watchdogTimeout = setTimeout;

async function waitUntil(predicate: () => boolean): Promise<void> {
    const deadline = watchdogTime() + 10_000;
    while (!predicate()) {
        if (watchdogTime() >= deadline) throw new Error(`message index did not reach ${predicate}`);
        await new Promise<void>((resolve) => watchdogTimeout(resolve, 10));
    }
}

const waitForCondition = waitUntil;
const queueIsEmpty = () => getMessageIndexQueueHeapStats().queueLength === 0;

/** Hold just the named timer lane; other queues still deliver their real events. */
function holdTimeouts(delayMs: number, onSchedule: (fire: () => void) => void) {
    const schedule = setTimeout;
    return spyOn(globalThis, "setTimeout").mockImplementation(((fn, delay, ...args) => {
        if (delay !== delayMs) return schedule(fn, delay, ...args);
        onSchedule(() => fn(...args));
        return { unref() {} };
    }) as typeof setTimeout);
}

function countRows(db: Database, sessionId: string): number {
    const row = db
        .prepare("SELECT COUNT(*) AS count FROM message_history_fts WHERE session_id = ?")
        .get(sessionId) as { count?: number } | null;
    return typeof row?.count === "number" ? row.count : 0;
}

function countMessageRows(db: Database, sessionId: string, messageId: string): number {
    const row = db
        .prepare(
            "SELECT COUNT(*) AS count FROM message_history_fts WHERE session_id = ? AND message_id = ?",
        )
        .get(sessionId, messageId) as { count?: number } | null;
    return typeof row?.count === "number" ? row.count : 0;
}

function searchMessageIds(db: Database, sessionId: string, ftsQuery: string): string[] {
    return (
        db
            .prepare(
                "SELECT message_id FROM message_history_fts WHERE session_id = ? AND message_history_fts MATCH ? ORDER BY bm25(message_history_fts), CAST(message_ordinal AS INTEGER) ASC",
            )
            .all(sessionId, ftsQuery) as Array<{ message_id: string }>
    ).map((row) => row.message_id);
}

describe("message-index-async", () => {
    let db: Database;

    beforeEach(() => {
        setBootQuietPeriodForTests(null);
        __resetMessageIndexAsyncForTests();
        db = createTestDb();
    });

    afterEach(() => {
        setBootQuietPeriodForTests(null);
        closeQuietly(db);
        __resetMessageIndexAsyncForTests();
    });

    it("retries a legacy busy write through the scheduler outside the session lock", async () => {
        const exec = db.exec.bind(db);
        let starts = 0;
        let retry: (() => void) | undefined;
        let attemptedInsideLock = false;
        const clock = holdTimeouts(1000, (fire) => {
            attemptedInsideLock = getMessageIndexQueueHeapStats().activeSessionLocks > 0;
            retry = fire;
        });
        try {
            db.exec = ((sql) => {
                if (sql === "BEGIN IMMEDIATE" && ++starts === 1)
                    throw new Error("database is locked");
                return exec(sql);
            }) as typeof db.exec;
            scheduleReconciliation(db, "legacy", () => [message("m-1", 1, "alpha")]);
            await waitUntil(() => retry !== undefined || starts === 2);
            expect(retry).toBeDefined();
            expect(attemptedInsideLock).toBe(false);
            retry?.();
            await waitUntil(queueIsEmpty);
            expect(starts).toBe(2);
            expect(getLastIndexedOrdinal(db, "legacy")).toBe(1);
        } finally {
            clock.mockRestore();
            db.exec = exec;
        }
    });

    it("dedupes concurrent reconciliation schedules for one session", async () => {
        const messages = [message("m-1", 1, "alpha")];
        let reads = 0;

        scheduleReconciliation(db, "ses-async", () => {
            reads++;
            return messages;
        });
        scheduleReconciliation(db, "ses-async", () => {
            reads++;
            return messages;
        });

        // Poll for completion instead of a fixed wall-clock wait: the async
        // reconciler's scheduling latency is unbounded under CI load, while the
        // property under test (two schedules dedupe to ONE read) is load-independent
        // once the work has actually run.
        await waitForCondition(() => isSessionReconciled("ses-async"));

        expect(reads).toBe(1);
        expect(countRows(db, "ses-async")).toBe(1);
        expect(isSessionReconciled("ses-async")).toBe(true);
    });

    it("does not double-insert when incremental indexing overlaps reconciliation", async () => {
        const messages = [message("m-1", 1, "alpha overlap")];
        const preparing = Promise.withResolvers<void>();
        const prepared = Promise.withResolvers<boolean>();
        const source = Object.assign(() => messages[0] ?? null, {
            prepare: () => {
                preparing.resolve();
                return prepared.promise;
            },
        });
        scheduleIncrementalIndex(db, "ses-overlap", "m-1", source);
        await preparing.promise;
        try {
            scheduleReconciliation(db, "ses-overlap", () => messages);
            await waitUntil(() => isSessionReconciled("ses-overlap"));
        } finally {
            prepared.resolve(true);
        }
        await waitUntil(queueIsEmpty);
        expect(countMessageRows(db, "ses-overlap", "m-1")).toBe(1);
    });

    it("replays the same source revision without replacing its FTS row", async () => {
        const converted = message("m-direct", 1, "direct source", 1);
        scheduleIncrementalIndex(db, "ses-watermark", converted.id, converted);
        await waitUntil(() => countMessageRows(db, "ses-watermark", converted.id) === 1);
        const before = db
            .prepare(
                "SELECT rowid FROM message_history_fts WHERE session_id = ? AND message_id = ?",
            )
            .get("ses-watermark", converted.id) as { rowid: number };
        // Keep a higher FTS rowid occupied, so delete/reinsert cannot reuse the
        // replayed message's rowid and look like an untouched document.
        scheduleReconciliation(db, "ses-other", () => [message("m-other", 1, "other bytes")]);
        await waitUntil(() => isSessionReconciled("ses-other"));

        scheduleIncrementalIndex(db, "ses-watermark", converted.id, () => converted);
        await waitUntil(queueIsEmpty);

        const after = db
            .prepare(
                "SELECT rowid FROM message_history_fts WHERE session_id = ? AND message_id = ?",
            )
            .get("ses-watermark", converted.id) as { rowid: number };
        expect(after.rowid).toBe(before.rowid);
        expect(countMessageRows(db, "ses-watermark", converted.id)).toBe(1);
    });

    it("re-indexes a terminal same-ID edit", async () => {
        const original = message("m-edit", 1, "original searchable bytes", 1);
        scheduleReconciliation(db, "ses-edit", () => [original]);
        await waitUntil(() => isSessionReconciled("ses-edit"));

        const edited = message("m-edit", 1, "replacement searchable bytes", 2);
        scheduleIncrementalIndex(db, "ses-edit", edited.id, edited);
        await waitUntil(() => searchMessageIds(db, "ses-edit", "replacement").length === 1);

        expect(searchMessageIds(db, "ses-edit", "original")).toEqual([]);
        expect(searchMessageIds(db, "ses-edit", "replacement")).toEqual(["m-edit"]);
        expect(countMessageRows(db, "ses-edit", "m-edit")).toBe(1);
    });

    it("deletes the indexed row when a same-ID message is redacted to empty", async () => {
        const original = message("m-redact", 1, "secret redaction target", 1);
        scheduleReconciliation(db, "ses-redact", () => [original]);
        await waitUntil(() => isSessionReconciled("ses-redact"));

        const redacted = message("m-redact", 1, "", 2);
        scheduleIncrementalIndex(db, "ses-redact", redacted.id, redacted);
        await waitUntil(() => countMessageRows(db, "ses-redact", "m-redact") === 0);

        expect(searchMessageIds(db, "ses-redact", "secret")).toEqual([]);
        expect(countMessageRows(db, "ses-redact", "m-redact")).toBe(0);
    });

    it("reconciles a same-ID replacement after its transaction fails", async () => {
        const original = message("m-retry-edit", 1, "stale before retry", 1);
        const edited = message("m-retry-edit", 1, "fresh after retry", 2);
        let present = original;
        scheduleReconciliation(db, "ses-retry-edit", () => [present]);
        await waitUntil(() => isSessionReconciled("ses-retry-edit"));

        const originalExec = db.exec.bind(db);
        let failCommit = true;
        (db as unknown as { exec: typeof db.exec }).exec = ((sql: string) => {
            if (failCommit && sql === "COMMIT") {
                failCommit = false;
                throw new Error("synthetic replace commit failure");
            }
            return originalExec(sql);
        }) as typeof db.exec;

        present = edited;
        scheduleIncrementalIndex(db, "ses-retry-edit", edited.id, edited);
        await waitUntil(() => !failCommit);
        // The failed write asks for a reconciliation itself. No other event follows.
        await waitUntil(queueIsEmpty);
        (db as unknown as { exec: typeof db.exec }).exec = originalExec;

        expect(getDirtyIndexFloor(db, "ses-retry-edit")).toBeNull();
        expect(searchMessageIds(db, "ses-retry-edit", "stale")).toEqual([]);
        expect(searchMessageIds(db, "ses-retry-edit", "fresh")).toEqual(["m-retry-edit"]);
    });

    it("reconciles a failed incremental hole even after a later incremental success advanced the watermark", async () => {
        const originalPrepare = db.prepare.bind(db);
        let failMessageId: string | null = "m-2";
        (db as unknown as { prepare: typeof db.prepare }).prepare = ((sql: string) => {
            const stmt = originalPrepare(sql);
            if (sql.startsWith("INSERT INTO message_history_fts")) {
                const run = stmt.run.bind(stmt);
                (stmt as unknown as { run: typeof stmt.run }).run = ((...args: unknown[]) => {
                    if (failMessageId !== null && args[2] === failMessageId) {
                        throw new Error("synthetic incremental failure");
                    }
                    return run(...(args as Parameters<typeof stmt.run>));
                }) as typeof stmt.run;
            }
            return stmt;
        }) as typeof db.prepare;

        const fullHistory = [
            message("m-1", 1, "alpha indexed first"),
            message("m-2", 2, "beta hole should come back"),
            message("m-3", 3, "gamma later incremental succeeds"),
        ];
        scheduleReconciliation(db, "ses-hole", () => [fullHistory[0]!]);
        await waitUntil(() => isSessionReconciled("ses-hole"));
        expect(isSessionReconciled("ses-hole")).toBe(true);

        scheduleIncrementalIndex(db, "ses-hole", "m-2", () => fullHistory[1] ?? null);
        await waitUntil(() => getDirtyIndexFloor(db, "ses-hole") === 2);
        expect(countMessageRows(db, "ses-hole", "m-2")).toBe(0);
        expect(getDirtyIndexFloor(db, "ses-hole")).toBe(2);
        expect(isSessionReconciled("ses-hole")).toBe(false);

        failMessageId = null;
        scheduleIncrementalIndex(db, "ses-hole", "m-3", () => fullHistory[2] ?? null);
        await waitUntil(queueIsEmpty);
        expect(countMessageRows(db, "ses-hole", "m-3")).toBe(0);

        scheduleReconciliation(db, "ses-hole", () => fullHistory);
        await waitUntil(() => isSessionReconciled("ses-hole"));

        expect(searchMessageIds(db, "ses-hole", "beta")).toEqual(["m-2"]);
        expect(countMessageRows(db, "ses-hole", "m-3")).toBe(1);
        expect(isSessionReconciled("ses-hole")).toBe(true);
    });

    it("yields a loop turn between bounded reconciliation pages", async () => {
        const messages = Array.from({ length: 201 }, (_, index) =>
            message(`m-${index + 1}`, index + 1, `message ${index + 1}`),
        );
        // The peer immediate queued from page one runs before the indexer resumes for page two.
        // A zero-delay timer might not be due until after all three pages, so it cannot witness the yield.
        let peerPage: number | null = null;
        let observedBufferBytes = 0;
        let observedBufferMessages = 0;
        let pageCount = 0;
        const reader = pagedReader(messages, () => {
            pageCount += 1;
            if (pageCount === 1) {
                setImmediate(() => {
                    peerPage = pageCount;
                    const stats = getMessageIndexQueueHeapStats();
                    observedBufferBytes = stats.activeBufferBytes;
                    observedBufferMessages = stats.activeBufferMessages;
                });
            }
        });

        scheduleReconciliation(db, "ses-pages", reader);
        await waitUntil(() => isSessionReconciled("ses-pages"));

        expect(pageCount).toBe(3);
        expect(peerPage).toBe(1);
        expect(observedBufferBytes).toBeGreaterThan(0);
        expect(observedBufferMessages).toBeGreaterThan(0);
        expect(observedBufferMessages).toBeLessThanOrEqual(100);
        expect(getMessageIndexQueueHeapStats().activeBufferBytes).toBe(0);
        expect(countRows(db, "ses-pages")).toBe(201);
        expect(isSessionReconciled("ses-pages")).toBe(true);
    });

    it("clears the reconciliation latch when the pre-write dirty marker fails", async () => {
        const history = [
            message("m-1", 1, "first"),
            message("m-2", 2, "recovered after marker failure"),
        ];
        let stored = 1;
        scheduleReconciliation(db, "ses-marker-failure", () => history.slice(0, stored));
        await waitUntil(() => isSessionReconciled("ses-marker-failure"));
        expect(isSessionReconciled("ses-marker-failure")).toBe(true);

        const originalPrepare = db.prepare.bind(db);
        let failures = 0;
        (db as unknown as { prepare: typeof db.prepare }).prepare = ((sql: string) => {
            if (
                sql.includes("dirty_floor_ordinal") &&
                sql.includes("CASE WHEN message_history_index.dirty_floor_ordinal")
            ) {
                failures++;
                throw new Error("synthetic dirty marker failure");
            }
            return originalPrepare(sql);
        }) as typeof db.prepare;

        stored = 2;
        scheduleIncrementalIndex(db, "ses-marker-failure", "m-2", () => history[1] ?? null);
        await waitUntil(() => failures > 0);
        // The failed write asks for a run. If the session still counted as reconciled, that
        // run would do nothing.
        await waitUntil(() => countMessageRows(db, "ses-marker-failure", "m-2") === 1);
        expect(countMessageRows(db, "ses-marker-failure", "m-2")).toBe(1);
        (db as unknown as { prepare: typeof db.prepare }).prepare = originalPrepare;
    });

    it("does not advance past out-of-order live events", async () => {
        const history = [
            message("m-1", 1, "first ordinal"),
            message("m-2", 2, "second ordinal"),
            message("m-3", 3, "third ordinal"),
        ];

        scheduleIncrementalIndex(db, "ses-out-of-order", "m-3", history[2]!);
        scheduleIncrementalIndex(db, "ses-out-of-order", "m-1", history[0]!);
        scheduleIncrementalIndex(db, "ses-out-of-order", "m-2", history[1]!);
        await waitUntil(() => countMessageRows(db, "ses-out-of-order", "m-1") === 1);
        await waitUntil(queueIsEmpty);

        // Nothing shows what the host has in front of the second and third message.
        expect(countMessageRows(db, "ses-out-of-order", "m-2")).toBe(0);
        expect(countMessageRows(db, "ses-out-of-order", "m-3")).toBe(0);
        scheduleReconciliation(db, "ses-out-of-order", () => history);
        await waitUntil(() => isSessionReconciled("ses-out-of-order"));

        expect(countRows(db, "ses-out-of-order")).toBe(3);
        expect(isSessionReconciled("ses-out-of-order")).toBe(true);
    });

    it("clears and rebuilds after a removed message", async () => {
        const first = [message("m-1", 1, "old"), message("m-2", 2, "keep")];
        scheduleReconciliation(db, "ses-clear", () => first);
        await waitUntil(() => isSessionReconciled("ses-clear"));

        const rebuilt = [message("m-2", 1, "keep")];
        scheduleClearAndReindex(db, "ses-clear", () => rebuilt);
        await waitUntil(
            () =>
                countMessageRows(db, "ses-clear", "m-1") === 0 &&
                countMessageRows(db, "ses-clear", "m-2") === 1 &&
                isSessionReconciled("ses-clear"),
        );

        expect(countMessageRows(db, "ses-clear", "m-1")).toBe(0);
        expect(countMessageRows(db, "ses-clear", "m-2")).toBe(1);
        expect(isSessionReconciled("ses-clear")).toBe(true);
    });

    it("coalesces a removal burst into one authoritative rebuild", async () => {
        let clears = 0;
        const prepare = db.prepare.bind(db);
        db.prepare = ((sql: string) => {
            const stmt = prepare(sql);
            if (!sql.startsWith("DELETE FROM message_fts_rowid_map")) return stmt;
            return new Proxy(stmt, {
                get(target, property) {
                    const value = Reflect.get(target, property);
                    if (property === "run")
                        return (...args: unknown[]) => {
                            clears++;
                            return Reflect.apply(value, target, args);
                        };
                    return typeof value === "function" ? value.bind(target) : value;
                },
            });
        }) as typeof db.prepare;
        const survivors = [message("survivor", 1, "unchanged searchable bytes")];
        for (let i = 0; i < 8; i++) scheduleClearAndReindex(db, "burst", pagedReader(survivors));
        await waitForCondition(() => isSessionReconciled("burst"));
        expect(clears).toBe(1);
        expect(countMessageRows(db, "burst", "survivor")).toBe(1);
    });

    it("does not restart an obsolete incremental prepare retry after a rebuild", async () => {
        const scheduled = Promise.withResolvers<() => void>();
        const retry = holdTimeouts(60_000, scheduled.resolve);
        const sessionId = "prepare-retry-branch";
        let prepares = 0;
        const old = message("abandoned", 2, "abandoned retry bytes");
        const source = Object.assign(() => old, {
            prepare: async () => ++prepares > 1,
        });
        try {
            scheduleIncrementalIndex(db, sessionId, old.id, source);
            const fireRetry = await scheduled.promise;
            expect(prepares).toBe(1);
            scheduleClearAndReindex(db, sessionId, () => [
                message("keep", 1, "legitimate archive"),
                message("replacement", 2, "active branch"),
            ]);
            await waitUntil(() => isSessionReconciled(sessionId));
            fireRetry();
            await waitUntil(queueIsEmpty);
            expect(prepares).toBe(1);
            expect(countMessageRows(db, sessionId, "abandoned")).toBe(0);
            expect(countMessageRows(db, sessionId, "replacement")).toBe(1);
        } finally {
            retry.mockRestore();
        }
    });

    it("rebuilds again when a removal lands during paged reconciliation", async () => {
        let messages = Array.from({ length: 250 }, (_, i) => message(`m-${i}`, i + 1, `text ${i}`));
        let removed = false;
        const reader = Object.assign((_session: string) => messages, {
            getCount: () => messages.length,
            readPage: (_session: string, cursor: number, limit: number) => {
                const page = messages.filter((m) => m.ordinal > cursor).slice(0, limit);
                if (!removed) {
                    removed = true;
                    messages = messages.slice(1).map((m, i) => ({ ...m, ordinal: i + 1 }));
                    scheduleClearAndReindex(db, "during", reader);
                }
                return page;
            },
        });
        scheduleClearAndReindex(db, "during", reader);
        await waitForCondition(
            () => isSessionReconciled("during") && countMessageRows(db, "during", "m-0") === 0,
        );
        expect(countMessageRows(db, "during", "m-249")).toBe(1);
    });

    it("rebuilds when removal overtakes a boot-quiet reconciliation", async () => {
        const sessionId = "ses-boot-clear";
        const surviving = [message("m-survivor", 1, "surviving searchable bytes")];
        let reads = 0;
        const readSurviving = () => {
            reads++;
            return surviving;
        };
        let clock = Date.now();
        const time = spyOn(Date, "now").mockImplementation(() => clock);
        const queued: (() => void)[] = [];
        const quiet = holdTimeouts(BOOT_QUIET_MS, (fire) => queued.push(fire));
        try {
            setBootQuietPeriodForTests(clock);
            scheduleReconciliation(db, sessionId, readSurviving);
            scheduleClearAndReindex(db, sessionId, readSurviving);
            expect(queued).toHaveLength(2);
            expect(reads).toBe(0);
            expect(isSessionReconciled(sessionId)).toBe(false);
            clock += BOOT_QUIET_MS;
            for (const fire of queued) fire();
            await waitUntil(queueIsEmpty);
        } finally {
            quiet.mockRestore();
            time.mockRestore();
        }

        // Wait for the observable outcome, not a scheduling order. Both queued
        // callbacks fire after the same boot-quiet deadline and may run in
        // either order, and both interleaves are correct by design:
        //   reconcile -> clear+rebuild: the clear invalidates the finished
        //     reconciliation under the session lock and rebuilds (reads = 2);
        //   clear+rebuild -> reconcile: the rebuild marks the session
        //     reconciled and the stale reconciliation hits the idempotency
        //     guard and skips (reads = 1).
        // Pinning reads === 2 encoded the first order only, so the second
        // (legal) interleave timed out with a perfectly correct index. The
        // contract is the end state: the survivor row is indexed and the
        // session is re-marked reconciled.
        expect(reads).toBeGreaterThanOrEqual(1);
        expect(reads).toBeLessThanOrEqual(2);
        expect(countMessageRows(db, sessionId, "m-survivor")).toBe(1);
        expect(isSessionReconciled(sessionId)).toBe(true);
    });

    it("catches indexing errors without propagating", async () => {
        let entered = false;
        const reader = () => {
            entered = true;
            throw new Error("boom");
        };
        expect(() => scheduleReconciliation(db, "ses-error", reader)).not.toThrow();
        await waitUntil(queueIsEmpty);
        expect(entered).toBe(true);
        expect(isSessionReconciled("ses-error")).toBe(false);
    });

    it("clearSessionTracking releases module state", async () => {
        scheduleReconciliation(db, "ses-track", () => [message("m-1", 1, "alpha")]);
        await waitUntil(() => isSessionReconciled("ses-track"));
        expect(isSessionReconciled("ses-track")).toBe(true);

        clearSessionTracking("ses-track");

        expect(isSessionReconciled("ses-track")).toBe(false);
    });

    it("releasing a source keeps the one another folder brought for the same session", async () => {
        const closing = pagedReader([message("m-1", 1, "alpha")]);
        const open = pagedReader([message("m-1", 1, "alpha")]);
        for (const session of ["ses-closing", "ses-shared"])
            scheduleReconciliation(db, session, closing);
        scheduleReconciliation(db, "ses-shared", open);
        // A second request while the first is scheduled runs again afterwards.
        scheduleReconciliation(db, "ses-closing", closing);

        releaseReconciliationSource(closing);

        expect(getMessageIndexQueueHeapStats().sources).toBe(1);
        await waitUntil(queueIsEmpty);
        expect(getMessageIndexQueueHeapStats().sources).toBe(1);
        releaseReconciliationSource(open);
        expect(getMessageIndexQueueHeapStats().sources).toBe(0);
    });

    it("backfills a stalled durable prefix from its watermark in bounded pages", async () => {
        const messages = Array.from({ length: 305 }, (_, i) => ({
            ...message(`m-${i + 1}`, i + 1, `backfill ${i + 1}`),
            createdAt: i,
        }));
        indexMessagesAfterOrdinal(db, "stalled", messages.slice(0, 2), 0, 2);
        const pages: number[] = [];
        const reader = Object.assign(
            pagedReader(messages, (after) => pages.push(after)),
            {
                getRevision: () => 305,
            },
        );
        scheduleReconciliation(db, "stalled", reader);
        await waitUntil(() => getLastIndexedOrdinal(db, "stalled") === 305);
        // The first read is the single message that proves the index end is still current.
        expect(pages).toEqual([1, 2, 102, 202, 302]);
        expect(searchMessageIds(db, "stalled", '"backfill 305"')).toEqual(["m-305"]);
    });

    it("catches appends that arrive while a revision-aware reconciliation is queued", async () => {
        const messages = [message("first", 1, "first bytes")];
        let appended = false;
        const reader = Object.assign(
            pagedReader(messages, () => {
                if (!appended) {
                    appended = true;
                    messages.push(message("second", 2, "second bytes"));
                    scheduleReconciliation(db, "coalesced-append", reader);
                }
            }),
            { getRevision: () => messages.length },
        );
        scheduleReconciliation(db, "coalesced-append", reader);
        await waitUntil(() => getLastIndexedOrdinal(db, "coalesced-append") === 2);
        expect(searchMessageIds(db, "coalesced-append", "second")).toEqual(["second"]);
    });

    it("does not spin on a gap after an earlier successful snapshot", async () => {
        let count = 1;
        let pages = 0;
        const reader = {
            getRevision: () => count,
            getCount: () => count,
            readPage: () => {
                pages++;
                return count === 1 ? [{ ...message("first", 1, "first bytes"), createdAt: 1 }] : [];
            },
        };
        scheduleReconciliation(db, "cached-gap", reader);
        await waitUntil(() => getMessageIndexQueueHeapStats().queueLength === 0);
        expect(getLastIndexedOrdinal(db, "cached-gap")).toBe(1);
        count = 2;
        pages = 0;
        scheduleReconciliation(db, "cached-gap", reader);
        await waitUntil(() => getMessageIndexQueueHeapStats().queueLength === 0);
        expect(getLastIndexedOrdinal(db, "cached-gap")).toBe(1);
        // One read compares the end of the index with the host, and one asks for the page.
        expect(pages).toBe(2);
    });

    it("limits distinct reconciliation stalls and clears the limit with session tracking", async () => {
        const diagnostic = spyOn(logger, "sessionLog").mockImplementation(() => {});
        const session = "moving-gap";
        const stalls = () =>
            diagnostic.mock.calls.filter(
                ([id, line]) =>
                    id === session && line.startsWith("message FTS reconciliation stalled:"),
            );
        let count = 1;
        let pages = 0;
        const reader = {
            getRevision: () => count,
            getCount: () => count,
            readPage: (_sessionId: string, after: number) => {
                pages++;
                return Array.from({ length: count - 1 - after }, (_, index) =>
                    message(`m-${after + index + 1}`, after + index + 1, "indexed text"),
                );
            },
        };
        const run = async () => {
            const before = pages;
            scheduleReconciliation(db, session, reader);
            await waitUntil(() => pages > before && queueIsEmpty());
        };
        try {
            await run();
            await run();
            expect(stalls()).toHaveLength(1);
            for (count = 2; count <= 16; count++) await run();
            expect(getLastIndexedOrdinal(db, session)).toBe(15);
            expect(stalls()).toHaveLength(8);
            clearSessionTracking(session);
            await run();
            expect(stalls()).toHaveLength(9);
        } finally {
            diagnostic.mockRestore();
        }
    });

    it.each([
        "reader error",
        "revision error",
        "count error",
        "gap",
    ])("logs a reconciliation %s once per session and retries", async (failure) => {
        const diagnostic = spyOn(logger, "sessionLog").mockImplementation(() => {});
        // A slow machine adds lines about slow writes.
        const stalls = () =>
            diagnostic.mock.calls.filter(([, line]) => line.includes("reconciliation"));
        let broken = true;
        const reader = {
            getRevision: () => {
                if (broken && failure === "revision error")
                    throw new Error("host sequence unavailable");
                return 1;
            },
            getCount: () => 1,
            getCountAfterRevision: () => {
                if (broken && failure === "count error") throw new Error("host count unavailable");
                return 1;
            },
            readPage: () => {
                if (!broken) return [message("recovered", 1, "recovered bytes")];
                if (failure === "reader error") throw new Error("host reader unavailable");
                return [];
            },
        };
        try {
            for (let attempt = 0; attempt < 2; attempt++) {
                scheduleReconciliation(db, "stalled-log", reader);
                await waitUntil(() => getMessageIndexQueueHeapStats().queueLength === 0);
            }
            expect(stalls()).toHaveLength(1);
            expect(stalls()[0]?.[1]).toContain(
                {
                    "reader error": "host reader unavailable",
                    "revision error": "host sequence unavailable",
                    "count error": "host count unavailable",
                    gap: "gap after ordinal 0 (store count 1)",
                }[failure],
            );
            broken = false;
            scheduleReconciliation(db, "stalled-log", reader);
            await waitUntil(() => getLastIndexedOrdinal(db, "stalled-log") === 1);
            expect(stalls()).toHaveLength(1);
            expect(searchMessageIds(db, "stalled-log", "recovered")).toEqual(["recovered"]);
        } finally {
            diagnostic.mockRestore();
        }
    });
});

/**
 * A stand-in for the off-thread writer, with one retirement that waits for the test.
 * An undo retires the writer once after it removed its rows, and the run after it again.
 * Retirement runs after a run has published its result, which is the window the
 * tests below use to deliver a transform's request.
 */
function heldRetireWorker(heldRetirement = 1) {
    let enter!: () => void;
    let release!: () => void;
    const retiring = new Promise<void>((resolve) => {
        enter = resolve;
    });
    const held = new Promise<void>((resolve) => {
        release = resolve;
    });
    let retires = 0;
    const worker = {
        disposed: false,
        runs: 0,
        begin() {
            worker.runs++;
        },
        cancel() {},
        logFallback() {},
        // No worker thread: the undo removal runs its steps on this thread instead.
        removeUndone: async () => ({ kind: "unavailable" as const }),
        async retire() {
            if (++retires !== heldRetirement) return;
            enter();
            await held;
        },
    };
    return { worker, retiring, release };
}

function storeSource(
    messages: RawMessage[],
    worker: ReturnType<typeof heldRetireWorker>["worker"],
    readable = () => messages.length,
) {
    return {
        getRevision: () => messages.length,
        getCount: () => messages.length,
        readPage: (_sessionId: string, after: number, limit: number, finalWatermark: number) =>
            messages
                .filter(
                    (entry) =>
                        entry.ordinal > after &&
                        entry.ordinal <= Math.min(finalWatermark, readable()),
                )
                .slice(0, limit),
        reconciliationWorker: worker as unknown as ReturnType<typeof createMessageIndexReconciler>,
    };
}

const stored = (id: string, ordinal: number, text: string): RawMessage => ({
    ...message(id, ordinal, text),
    createdAt: ordinal,
});

/** Lets every queued timer, immediate and promise continuation run several times. */
async function settleTurns(): Promise<void> {
    for (let turn = 0; turn < 20; turn++)
        await new Promise<void>((resolve) => watchdogTimeout(resolve, 0));
}

describe("message-index-async requests dropped while a run is in flight", () => {
    let db: Database;

    beforeEach(() => {
        setBootQuietPeriodForTests(null);
        __resetMessageIndexAsyncForTests();
        db = createTestDb();
    });

    afterEach(() => {
        setBootQuietPeriodForTests(null);
        closeQuietly(db);
        __resetMessageIndexAsyncForTests();
    });

    it("indexes a message a transform requests while a revert rebuild retires its writer", async () => {
        const session = "rebuild-retire";
        const messages = [stored("kept-1", 1, "kept one"), stored("kept-2", 2, "kept two")];
        const held = heldRetireWorker(2);
        const source = storeSource(messages, held.worker);
        scheduleClearAndReindex(db, session, source);
        await held.retiring;
        expect(getLastIndexedOrdinal(db, session)).toBe(2);
        messages.push(stored("replacement", 3, "replacement after revert"));
        scheduleReconciliation(db, session, source);
        held.release();
        await waitUntil(queueIsEmpty);
        expect(getLastIndexedOrdinal(db, session)).toBe(3);
        expect(searchMessageIds(db, session, "replacement")).toEqual(["replacement"]);
        await settleTurns();
        // The removal, the run after it, and the replay.
        expect(held.worker.runs).toBe(3);
        expect(queueIsEmpty()).toBe(true);
    });

    it("retries after a gap when a transform asks while the catch-up retires its writer", async () => {
        const session = "catch-up-retire";
        const messages = [stored("first", 1, "first bytes"), stored("second", 2, "second bytes")];
        // The host counts the second message before its row is readable.
        let readable = 1;
        const held = heldRetireWorker();
        const source = storeSource(messages, held.worker, () => readable);
        scheduleReconciliation(db, session, source);
        await held.retiring;
        expect(getLastIndexedOrdinal(db, session)).toBe(1);
        readable = 2;
        scheduleReconciliation(db, session, source);
        held.release();
        await waitUntil(queueIsEmpty);
        expect(getLastIndexedOrdinal(db, session)).toBe(2);
        expect(searchMessageIds(db, session, "second")).toEqual(["second"]);
        await settleTurns();
        expect(held.worker.runs).toBe(2);
    });

    it("replays a dropped request once and then settles when nothing is new", async () => {
        const session = "quiet-replay";
        const messages = [stored("only", 1, "only bytes")];
        const held = heldRetireWorker(2);
        const source = storeSource(messages, held.worker);
        scheduleClearAndReindex(db, session, source);
        await held.retiring;
        scheduleReconciliation(db, session, source);
        scheduleReconciliation(db, session, source);
        held.release();
        await waitUntil(queueIsEmpty);
        await settleTurns();
        // The removal, the run after it, and the replay.
        expect(held.worker.runs).toBe(3);
        expect(queueIsEmpty()).toBe(true);
        expect(getLastIndexedOrdinal(db, session)).toBe(1);
    });

    it("forgets a dropped request when the session's tracking is cleared", async () => {
        const session = "deleted-replay";
        const messages = [stored("only", 1, "only bytes")];
        const held = heldRetireWorker();
        const source = storeSource(messages, held.worker);
        scheduleReconciliation(db, session, source);
        await held.retiring;
        scheduleReconciliation(db, session, source);
        clearSessionTracking(session);
        held.release();
        await settleTurns();
        expect(held.worker.runs).toBe(1);
        // A later run must not carry the cleared request with it.
        scheduleReconciliation(db, session, source);
        await waitUntil(queueIsEmpty);
        await settleTurns();
        expect(held.worker.runs).toBe(2);
        expect(queueIsEmpty()).toBe(true);
    });

    it("schedules no work for a dropped request after the worker is disposed", async () => {
        const session = "disposed-replay";
        const messages = [stored("only", 1, "only bytes")];
        const held = heldRetireWorker(2);
        const source = storeSource(messages, held.worker);
        scheduleClearAndReindex(db, session, source);
        await held.retiring;
        messages.push(stored("late", 2, "late bytes"));
        scheduleReconciliation(db, session, source);
        held.worker.disposed = true;
        held.release();
        await waitUntil(queueIsEmpty);
        await settleTurns();
        // The removal and the run after it.
        expect(held.worker.runs).toBe(2);
        expect(getMessageIndexQueueHeapStats()).toMatchObject({
            queueLength: 0,
            activeSessionLocks: 0,
        });
    });
});
