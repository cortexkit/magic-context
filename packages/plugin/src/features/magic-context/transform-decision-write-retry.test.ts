import { afterEach, expect, spyOn, test } from "bun:test";
import { join } from "node:path";
import { Database } from "../../shared/sqlite";
import { observeSqliteBusy, startSqliteRetryClock } from "../../shared/sqlite-busy-test-support";
import { startGatedSqliteWriteLocker } from "../../shared/sqlite-write-locker-test-support";
import { createTestTempDir } from "../../shared/test-temp-dir";
import { openDatabase } from "./storage-db";
import {
    __test as decisions,
    recordPendingTransformDecision,
    scheduleOpenCodeTransformDecisionWrite,
} from "./transform-decision-log";

// A decision row is written from a queued timer on its own connection with
// busy_timeout=0, so it never blocks the host's event loop. The host also
// writes context.db from worker threads on their own connections (message
// indexing after a completed reply, embeddings), so that write can meet a
// held write lock. Seen on a real OpenCode host: with a second connection
// holding the lock for 30 ms right after the `/ctx-flush` reply completed, the
// write failed with "database is locked" and the flush pass's decision row was never
// written.

const SESSION = "ses-decision-write-retry";

afterEach(() => decisions.reset());

function stageFlushDecision(): void {
    recordPendingTransformDecision(SESSION, {
        tsMs: 1,
        decision: "defer",
        materialized: true,
        materializeReason: "user_flush",
        systemHashPrev: null,
        systemHashNew: null,
        m0ModelKeyPrev: null,
        m0ModelKeyNew: null,
        emergency: false,
        droppedTokens: 0,
        droppedCount: 1,
        inputTokens: 10_000,
        bustedThisPass: true,
    });
}

async function withLockedStore(
    label: string,
    run: (fixture: {
        db: Database;
        rows: () => string[];
        release: () => Promise<void>;
        advance: (ms: number) => Promise<void>;
        timeouts: number[];
        errors: unknown[];
    }) => Promise<void>,
): Promise<void> {
    const { dir, cleanup } = createTestTempDir(label);
    const path = join(dir, "context.db");
    const db = openDatabase(path);
    if (!db) throw new Error("throwaway database unavailable");
    const locker = await startGatedSqliteWriteLocker(path);
    const release = async () => {
        locker.release();
        expect(await locker.exited).toBe(0);
    };
    const probe = observeSqliteBusy(
        (sql, method) =>
            method === "run" && sql.startsWith("INSERT OR REPLACE INTO transform_decisions"),
    );
    const clock = startSqliteRetryClock();
    const rows = () =>
        (
            db
                .prepare(
                    "SELECT message_id, materialize_reason FROM transform_decisions WHERE session_id = ?",
                )
                .all(SESSION) as { message_id: string; materialize_reason: string }[]
        ).map((row) => `${row.message_id}:${row.materialize_reason}`);
    try {
        await run({ db, rows, release, advance: clock.advance, ...probe });
    } finally {
        decisions.reset();
        clock.restore();
        probe.restore();
        locker.release();
        await locker.exited;
        db.close();
        cleanup();
    }
}

test("each queued decision writer connection sets busy_timeout once before WAL setup", async () => {
    const { dir, cleanup } = createTestTempDir("mc-decision-writer-pragmas-");
    const path = join(dir, "context.db");
    const db = openDatabase(path);
    if (!db) throw new Error("throwaway database unavailable");
    const exec = spyOn(Database.prototype, "exec");
    const prepare = spyOn(Database.prototype, "prepare");
    try {
        for (const messageId of ["msg_first", "msg_second"]) {
            stageFlushDecision();
            expect(
                scheduleOpenCodeTransformDecisionWrite({
                    db,
                    sessionId: SESSION,
                    messageId,
                    inputTokens: 10_000,
                }),
            ).toBe(true);
            await decisions.waitForWrites(SESSION);
        }
        expect(
            db.prepare("SELECT message_id FROM transform_decisions ORDER BY message_id").all(),
        ).toEqual([{ message_id: "msg_first" }, { message_id: "msg_second" }]);
        const connections = prepare.mock.contexts.filter(
            (_, index) => prepare.mock.calls[index]?.[0] === "PRAGMA journal_mode=WAL",
        );
        expect(new Set(connections).size).toBe(2);
        for (const connection of connections) {
            const timeouts = exec.mock.calls.filter(
                ([sql], index) =>
                    exec.mock.contexts[index] === connection && /^PRAGMA busy_timeout/i.test(sql),
            );
            expect(timeouts).toEqual([["PRAGMA busy_timeout=0"]]);
            const timeoutCall = exec.mock.calls.indexOf(timeouts[0]!);
            const walCall = prepare.mock.calls.findIndex(
                ([sql], index) =>
                    sql === "PRAGMA journal_mode=WAL" &&
                    prepare.mock.contexts[index] === connection,
            );
            expect(exec.mock.invocationCallOrder[timeoutCall]!).toBeLessThan(
                prepare.mock.invocationCallOrder[walCall]!,
            );
        }
    } finally {
        prepare.mockRestore();
        exec.mockRestore();
        db.close();
        cleanup();
    }
});

test("a decision row that meets another connection's write lock is written once the lock is released", async () => {
    await withLockedStore(
        "mc-decision-retry-",
        async ({ db, rows, release, advance, timeouts, errors }) => {
            stageFlushDecision();
            expect(
                scheduleOpenCodeTransformDecisionWrite({
                    db,
                    sessionId: SESSION,
                    messageId: "msg_flush",
                    inputTokens: 10_000,
                }),
            ).toBe(true);
            const written = decisions.waitForWrites(SESSION);
            expect(timeouts).toEqual([]);
            await advance(0);
            expect(timeouts).toEqual([0]);
            expect(errors).toEqual([expect.objectContaining({ code: "SQLITE_BUSY" })]);
            expect(rows()).toEqual([]);

            await release();
            await advance(9);
            expect(timeouts).toEqual([0]);
            expect(rows()).toEqual([]);
            await advance(1);
            expect(timeouts).toEqual([0, 0]);
            await written;
            expect(rows()).toEqual(["msg_flush:user_flush"]);
        },
    );
});

test("a decision row whose write lock is never released is dropped after the retries, without blocking", async () => {
    await withLockedStore(
        "mc-decision-retry-exhausted-",
        async ({ db, rows, release, advance, timeouts, errors }) => {
            stageFlushDecision();
            expect(
                scheduleOpenCodeTransformDecisionWrite({
                    db,
                    sessionId: SESSION,
                    messageId: "msg_flush",
                    inputTokens: 10_000,
                }),
            ).toBe(true);
            let settled = false;
            const written = decisions.waitForWrites(SESSION).then(() => {
                settled = true;
            });
            await advance(0);
            const delays = [10, 25, 50, 100, 250, 500, 1000];
            for (const [retry, delay] of delays.entries()) {
                await advance(delay - 1);
                expect(timeouts).toEqual(Array(retry + 1).fill(0));
                expect(settled).toBe(false);
                await advance(1);
                expect(timeouts).toEqual(Array(retry + 2).fill(0));
            }
            expect(settled).toBe(true);
            await written;
            expect(errors).toEqual(Array(8).fill(expect.objectContaining({ code: "SQLITE_BUSY" })));
            expect(rows()).toEqual([]);

            await release();
            await advance(1000);
            expect(timeouts).toHaveLength(8);
            expect(rows()).toEqual([]);
            stageFlushDecision();
            expect(
                scheduleOpenCodeTransformDecisionWrite({
                    db,
                    sessionId: SESSION,
                    messageId: "msg_next",
                    inputTokens: 10_000,
                }),
            ).toBe(true);
            await advance(0);
            expect(timeouts).toEqual(Array(9).fill(0));
            expect(rows()).toEqual(["msg_next:user_flush"]);
        },
    );
});
