import { expect, jest, spyOn, test } from "bun:test";
import * as chunkWriter from "../../features/magic-context/chunk-embedding-writer";
import {
    getLastIndexedOrdinal,
    getUndoneIndexBoundary,
    indexBoundedMessagePage,
    markMessageIndexDirty,
} from "../../features/magic-context/message-index";
import {
    __resetMessageIndexAsyncForTests,
    getMessageIndexQueueHeapStats,
    isMessageIndexSearchable,
    scheduleClearAndReindex,
    scheduleReconciliation,
} from "../../features/magic-context/message-index-async";
import { createMessageIndexReconciler } from "../../features/magic-context/message-index-reconcile-client";
import {
    reconcileFtsPage,
    removeUndoneFtsRows,
} from "../../features/magic-context/message-index-reconcile-worker";
import {
    markMessagesUndone,
    removeUndoneRows,
} from "../../features/magic-context/message-index-undo";
import { LATEST_SUPPORTED_VERSION } from "../../features/magic-context/storage-db";
import * as bootQuiet from "../../plugin/boot-quiet";
import * as logger from "../../shared/logger";
import * as reusableWorker from "../../shared/reusable-worker";
import {
    getSqliteDatabasePath,
    indexCoordinationInput,
    withSqliteTransformPass,
} from "../../shared/sqlite";
import { startGatedSqliteWriteLocker } from "../../shared/sqlite-write-locker-test-support";
import {
    getV2StoreReaderDebugCounters,
    resetV2StoreReaderDebugCounters,
    V2StoreReader,
} from "../store-reader";
import { lkgEvents, oc2ContextFixture } from "./__tests__/oc2-context.fixture";
import { createV2RawMessageReader } from "./store";

function holdIndexWorker(
    gate: Int32Array<SharedArrayBuffer>,
    observe?: (flag: Int32Array<SharedArrayBuffer>) => void,
    reply?: (reply: { error?: string; value?: { kind?: string } }) => void,
    opened?: (worker: ReturnType<typeof reusableWorker.reuseWorker>) => void,
) {
    const reuse = reusableWorker.reuseWorker;
    return spyOn(reusableWorker, "reuseWorker").mockImplementation((entry, options, idle) => {
        if (options.workerData?.job === "fts-reconciliation") {
            const worker = reuse(
                new URL("./message-index-gated-worker.fixture.ts", import.meta.url),
                { ...options, workerData: { ...options.workerData, gate: gate.buffer } },
                idle,
            );
            if (reply) worker.on("message", reply);
            if (observe) {
                const post = worker.postMessage.bind(worker);
                worker.postMessage = (message: unknown) => {
                    if (message && typeof message === "object" && "input" in message) {
                        const input = message.input as { cancelled?: SharedArrayBuffer };
                        if (input.cancelled) observe(new Int32Array(input.cancelled));
                    }
                    post(message);
                };
            }
            opened?.(worker);
            return worker;
        }
        return reuse(entry, options, idle);
    });
}

test("busy reconciliation resumes a clear from the durable cursor without another trigger", async () => {
    __resetMessageIndexAsyncForTests();
    const fixture = await oc2ContextFixture(1096, { temporal: false, instructions: false });
    bootQuiet.setBootQuietPeriodForTests(null);
    const reconciler = createMessageIndexReconciler(fixture.db, () => false);
    const path = getSqliteDatabasePath(fixture.raw)!;
    const source = {
        ...createV2RawMessageReader(() => new V2StoreReader(path), path),
        reconciliationWorker: reconciler,
    };
    const gate = new Int32Array(new SharedArrayBuffer(12));
    let failures = 0;
    const workers = holdIndexWorker(gate, undefined, (reply) => {
        if (
            reply.value?.kind === "busy" ||
            /database is locked|SQLITE_BUSY/i.test(reply.error ?? "")
        )
            failures++;
    });
    let locker: Awaited<ReturnType<typeof startGatedSqliteWriteLocker>> | undefined;
    try {
        scheduleClearAndReindex(fixture.db, fixture.session, source);
        await waitForIndexGate(gate, 2);
        locker = await startGatedSqliteWriteLocker(getSqliteDatabasePath(fixture.db)!);
        Atomics.store(gate, 1, 1);
        Atomics.notify(gate, 1);
        while (failures < 3 && getMessageIndexQueueHeapStats().queueLength > 0)
            await new Promise<void>((resolve) => setImmediate(resolve));
        expect(failures).toBeGreaterThanOrEqual(3);
        expect(getLastIndexedOrdinal(fixture.db, fixture.session)).toBe(0);
        // The undo itself is recorded, so search does not wait for the pages.
        expect(isMessageIndexSearchable(fixture.session)).toBe(true);
        locker.release();
        expect(await locker.exited).toBe(0);
        await drainIndex();
        expect(getLastIndexedOrdinal(fixture.db, fixture.session)).toBe(fixture.rows.length);
        expect(isMessageIndexSearchable(fixture.session)).toBe(true);
        const counts = fixture.db
            .prepare(`SELECT count(*) AS total, count(DISTINCT message_id) AS uniqueCount
            FROM message_history_fts WHERE session_id=?`)
            .get(fixture.session) as { total: number; uniqueCount: number };
        expect(counts.total).toBeGreaterThan(0);
        expect(counts.total).toBe(counts.uniqueCount);
    } finally {
        locker?.release();
        await locker?.exited;
        Atomics.store(gate, 1, 1);
        Atomics.notify(gate, 1);
        await reconciler.stop();
        await drainIndex();
        workers.mockRestore();
        await fixture.cleanup();
        __resetMessageIndexAsyncForTests();
    }
});

test("a deadline falls back for one run without disabling the worker", async () => {
    const fixture = await oc2ContextFixture(1098, { temporal: false, instructions: false });
    const reconciler = createMessageIndexReconciler(fixture.db, () => false);
    const start = chunkWriter.createChunkEmbeddingWriter;
    let attempts = 0;
    const mock = spyOn(chunkWriter, "createChunkEmbeddingWriter").mockImplementation((...args) => {
        const result = start(...args);
        if (result && ++attempts === 1)
            result.reconcile = async () => {
                throw new chunkWriter.ReconciliationDeadlineError();
            };
        return result;
    });
    try {
        const input = {
            hostPath: getSqliteDatabasePath(fixture.raw)!,
            sessionId: fixture.session,
            cursor: 0,
            watermark: fixture.rows.length,
        };
        expect(await reconciler.page(input)).toEqual({ kind: "deadline" });
        expect((await reconciler.page(input)).kind).toBe("committed");
        expect(attempts).toBe(2);
    } finally {
        mock.mockRestore();
        await reconciler.stop();
        await fixture.cleanup();
    }
});

test("two deadlines skip two catch-ups for that session and then probe again", async () => {
    const fixture = await oc2ContextFixture(1120, { temporal: false, instructions: false });
    const reconciler = createMessageIndexReconciler(fixture.db, () => false);
    const start = chunkWriter.createChunkEmbeddingWriter;
    let requests = 0;
    const starts = spyOn(chunkWriter, "createChunkEmbeddingWriter").mockImplementation(
        (...args) => {
            const writer = start(...args);
            if (!writer) return writer;
            const reconcile = writer.reconcile;
            writer.reconcile = async (input) => {
                if (++requests <= 2) throw new chunkWriter.ReconciliationDeadlineError();
                return reconcile(input);
            };
            return writer;
        },
    );
    const input = {
        hostPath: getSqliteDatabasePath(fixture.raw)!,
        sessionId: fixture.session,
        cursor: 0,
        watermark: 1,
    };
    const run = async (sessionId = input.sessionId) => {
        reconciler.begin();
        try {
            return (await reconciler.page({ ...input, sessionId })).kind;
        } finally {
            await reconciler.retire();
        }
    };
    try {
        expect(await run()).toBe("deadline");
        expect(await run()).toBe("deadline");
        expect(await run("another-session")).toBe("gap");
        expect([await run(), await run()]).toEqual(["cooldown", "cooldown"]);
        expect(requests).toBe(3);
        expect(await run()).toBe("committed");
        expect(requests).toBe(4);
    } finally {
        starts.mockRestore();
        await reconciler.stop();
        await fixture.cleanup();
    }
});

test("an undecodable session does not disable another session's worker or its own next run", async () => {
    const fixture = await oc2ContextFixture(1110, { temporal: false, instructions: false });
    const reconciler = createMessageIndexReconciler(fixture.db, () => false);
    const hostPath = getSqliteDatabasePath(fixture.raw)!;
    const bad = { hostPath, sessionId: "bad", cursor: 0, watermark: 1 };
    const good = { ...bad, sessionId: fixture.session };
    try {
        fixture.raw
            .prepare("INSERT INTO session_message VALUES (?,?,?,?,?,?,?)")
            .run("bad-row", "bad", "user", 1, 1, 1, "{not json");
        const results = [];
        for (let run = 0; run < 4; run++) results.push((await reconciler.page(bad)).kind);
        expect((await reconciler.page(good)).kind).toBe("committed");
        expect(results).toEqual(["error", "error", "cooldown", "cooldown"]);
        fixture.raw
            .prepare("UPDATE session_message SET data = ? WHERE id = ?")
            .run(JSON.stringify({ text: "recovered" }), "bad-row");
        expect((await reconciler.page(bad)).kind).toBe("committed");
    } finally {
        await reconciler.stop();
        await fixture.cleanup();
    }
});

test("a page that loses its worker can use a replacement on the next run", async () => {
    const fixture = await oc2ContextFixture(1119, { temporal: false, instructions: false });
    const reconciler = createMessageIndexReconciler(fixture.db, () => false);
    const reuse = reusableWorker.reuseWorker;
    const gate = new Int32Array(new SharedArrayBuffer(12));
    const lease = Promise.withResolvers<ReturnType<typeof reuse>>();
    let starts = 0;
    const workers = spyOn(reusableWorker, "reuseWorker").mockImplementation((...args) => {
        const [entry, options, idle] = args;
        if (options.workerData?.job !== "fts-reconciliation" || ++starts !== 1)
            return reuse(entry, options, idle);
        const held = reuse(
            new URL("./message-index-gated-worker.fixture.ts", import.meta.url),
            { ...options, workerData: { ...options.workerData, gate: gate.buffer } },
            idle,
        );
        lease.resolve(held);
        return held;
    });
    const input = {
        hostPath: getSqliteDatabasePath(fixture.raw)!,
        sessionId: fixture.session,
        cursor: 0,
        watermark: 1,
    };
    try {
        const pending = reconciler.page(input);
        const worker = await lease.promise;
        const deadline = performance.now() + 5_000;
        while (!Atomics.load(gate, 2) && performance.now() < deadline) await Bun.sleep(1);
        expect(Atomics.load(gate, 2)).toBe(1);
        await worker.terminate();
        expect((await pending).kind).toBe("error");
        expect(getLastIndexedOrdinal(fixture.db, fixture.session)).toBe(0);
        expect((await reconciler.page(input)).kind).toBe("committed");
        expect(starts).toBe(2);
    } finally {
        Atomics.store(gate, 1, 1);
        Atomics.notify(gate, 1);
        workers.mockRestore();
        await reconciler.stop();
        await fixture.cleanup();
    }
});

test("a 300-row catch-up takes three pages despite host commits during row reads", async () => {
    const fixture = await oc2ContextFixture(1111, { temporal: false, instructions: false });
    const hostPath = getSqliteDatabasePath(fixture.raw)!;
    fixture.raw.exec("PRAGMA journal_mode=WAL");
    const insert = fixture.raw.prepare("INSERT INTO session_message VALUES (?,?,?,?,?,?,?)");
    const proto = V2StoreReader.prototype as unknown as {
        readReconciliationRow: V2StoreReader["reconciliationRow"];
    };
    const original = proto.readReconciliationRow;
    try {
        const counts = [];
        for (const mode of ["quiet", "peer", "append"] as const) {
            for (let n = 1; n <= 300; n++)
                insert.run(`${mode}-${n}`, mode, "user", n, n, n, '{"text":"indexed"}');
            let reads = 0;
            const hook = spyOn(proto, "readReconciliationRow").mockImplementation(function (
                this: V2StoreReader,
                ...args
            ) {
                const row = original.apply(this, args);
                if (mode !== "quiet") {
                    const n = 300 + ++reads;
                    insert.run(
                        `${mode}-${n}`,
                        mode === "peer" ? "other" : mode,
                        "user",
                        n,
                        n,
                        n,
                        '{"text":"appended"}',
                    );
                }
                return row;
            });
            try {
                let cursor = 0;
                const kinds = [];
                for (let page = 0; page < 3; page++) {
                    const result = await reconcileFtsPage(fixture.db, {
                        hostPath,
                        sessionId: mode,
                        cursor,
                        watermark: 300,
                        cancelled: new SharedArrayBuffer(4),
                        ...indexCoordinationInput(),
                    });
                    kinds.push(result.kind);
                    if (result.kind === "committed") cursor = result.cursor;
                }
                counts.push({ kinds, cursor });
                if (mode !== "quiet") expect(reads).toBeGreaterThanOrEqual(300);
            } finally {
                hook.mockRestore();
            }
        }
        expect(counts).toEqual(
            Array.from({ length: 3 }, () => ({
                kinds: ["committed", "committed", "committed"],
                cursor: 300,
            })),
        );
    } finally {
        await fixture.cleanup();
    }
});

test("skipped split-part text still counts toward the raw page limit", async () => {
    const fixture = await oc2ContextFixture(1123, { temporal: false, instructions: false });
    try {
        fixture.raw.exec("CREATE TABLE session_part (message_id TEXT, ordinal INTEGER, data TEXT)");
        const insert = fixture.raw.prepare("INSERT INTO session_message VALUES (?,?,?,?,?,?,?)");
        const part = fixture.raw.prepare("INSERT INTO session_part VALUES (?,1,?)");
        const data = JSON.stringify({ type: "text", text: "x".repeat(2 * 1024 * 1024) });
        for (let i = 1; i <= 6; i++) {
            insert.run(`large-${i}`, "large", "assistant", i, i, i, '{"content":[]}');
            part.run(`large-${i}`, data);
        }
        const page = {
            hostPath: getSqliteDatabasePath(fixture.raw)!,
            sessionId: "large",
            cursor: 0,
            watermark: 6,
            cancelled: new SharedArrayBuffer(4),
            ...indexCoordinationInput(),
        };
        expect(await reconcileFtsPage(fixture.db, page)).toMatchObject({
            kind: "committed",
            cursor: 3,
            bytes: 0,
        });
        expect(await reconcileFtsPage(fixture.db, { ...page, cursor: 3 })).toMatchObject({
            kind: "committed",
            cursor: 6,
            bytes: 0,
        });
        markMessageIndexDirty(fixture.db, "large", 1);
        // A repair ends its page at the same limit and goes on behind it.
        expect(await reconcileFtsPage(fixture.db, page)).toMatchObject({
            kind: "committed",
            cursor: 3,
        });
        expect(getLastIndexedOrdinal(fixture.db, "large")).toBe(3);
    } finally {
        await fixture.cleanup();
    }
});

test("one Location can write while another Location still holds its writer lease", async () => {
    const fixture = await oc2ContextFixture(1112, { temporal: false, instructions: false });
    const hostPath = getSqliteDatabasePath(fixture.raw)!;
    const first = createMessageIndexReconciler(fixture.db, () => false);
    const second = createMessageIndexReconciler(fixture.db, () => false);
    const reuse = reusableWorker.reuseWorker;
    const secondLease = Promise.withResolvers<"admitted">();
    let leases = 0;
    const workers = spyOn(reusableWorker, "reuseWorker").mockImplementation((...args) => {
        const lease = reuse(...args);
        if (args[1].workerData?.job === "fts-reconciliation" && ++leases === 2)
            lease.once("online", () => secondLease.resolve("admitted"));
        return lease;
    });
    try {
        first.begin();
        const input = { hostPath, sessionId: fixture.session, cursor: 0, watermark: 1 };
        expect((await first.page(input)).kind).toBe("committed");
        expect(leases).toBe(1);
        const page = second.page({ ...input, cursor: 1, watermark: 2 });
        const observed = await Promise.race([
            secondLease.promise,
            new Promise<string>((resolve) => setImmediate(() => resolve("queued"))),
        ]);
        expect(observed).toBe("admitted");
        expect((await page).kind).toBe("committed");
    } finally {
        await Promise.all([first.stop(), second.stop()]);
        workers.mockRestore();
        await fixture.cleanup();
    }
});

test("three stale replies hand a reverted page to the serving path", async () => {
    __resetMessageIndexAsyncForTests();
    const fixture = await oc2ContextFixture(1113, { temporal: false, instructions: false });
    bootQuiet.setBootQuietPeriodForTests(null);
    const hostPath = getSqliteDatabasePath(fixture.raw)!;
    const reconciler = createMessageIndexReconciler(fixture.db, () => false);
    const source = createV2RawMessageReader(() => new V2StoreReader(hostPath), hostPath);
    const insert = fixture.raw.prepare("INSERT INTO session_message VALUES (?,?,?,?,?,?,?)");
    for (let i = 1; i <= 205; i++)
        insert.run(`stale-${i}`, fixture.session, "user", 1000 + i, i, i, '{"text":"extra row"}');
    const watermark = fixture.rows.length + 205;
    let stale = 0;
    const blocked: boolean[] = [];
    const change = fixture.raw.prepare("UPDATE session_message SET data=? WHERE id=?");
    const starts = spyOn(chunkWriter, "createChunkEmbeddingWriter").mockImplementation(
        () =>
            ({
                reconcile: (input: Parameters<typeof reconcileFtsPage>[1]) =>
                    reconcileFtsPage(fixture.db, input, {
                        projected() {
                            blocked.push(!isMessageIndexSearchable(fixture.session));
                            // Change one row in the projected page each time it is read.
                            change.run(
                                JSON.stringify({ text: `changing message ${stale + 1}` }),
                                input.cursor === 0
                                    ? fixture.rows[0]!.id
                                    : `stale-${input.cursor - fixture.rows.length + 1}`,
                            );
                            if (++stale === 11) reconciler.cancelAll();
                        },
                    }),
                removeUndone: (input: Parameters<typeof removeUndoneFtsRows>[1]) =>
                    removeUndoneFtsRows(fixture.db, input),
                close: async () => {},
            }) as ReturnType<typeof chunkWriter.createChunkEmbeddingWriter>,
    );
    const read = spyOn(source, "readPage");
    try {
        scheduleClearAndReindex(fixture.db, fixture.session, {
            ...source,
            reconciliationWorker: reconciler,
        });
        expect(isMessageIndexSearchable(fixture.session)).toBe(false);
        await drainIndex();
        const expectedPages = Math.ceil(watermark / 100);
        expect(stale).toBe(3 * expectedPages);
        // Pages of a rebuild are written after the undo is recorded, with search open.
        expect(blocked).toEqual(Array(3 * expectedPages).fill(false));
        expect(getLastIndexedOrdinal(fixture.db, fixture.session)).toBe(watermark);
        expect(isMessageIndexSearchable(fixture.session)).toBe(true);
        expect(read).toHaveBeenCalledTimes(expectedPages);
        const contents = () =>
            fixture.db
                .prepare(
                    "SELECT message_id, content FROM message_history_fts WHERE session_id = ? ORDER BY message_ordinal",
                )
                .all(fixture.session);
        const fallback = contents();
        scheduleClearAndReindex(fixture.db, fixture.session, source);
        await drainIndex();
        expect(contents()).toEqual(fallback);
    } finally {
        read.mockRestore();
        starts.mockRestore();
        await reconciler.stop();
        await fixture.cleanup();
        __resetMessageIndexAsyncForTests();
    }
});

test("the worker reads host rows only outside the write transaction and stops at 100 rows", async () => {
    const fixture = await oc2ContextFixture(1114, { temporal: false, instructions: false });
    const hostPath = getSqliteDatabasePath(fixture.raw)!;
    const proto = V2StoreReader.prototype as unknown as {
        readReconciliationRow: V2StoreReader["reconciliationRow"];
    };
    const original = proto.readReconciliationRow;
    const states: boolean[] = [];
    const reads = spyOn(proto, "readReconciliationRow").mockImplementation(function (
        this: V2StoreReader,
        ...args
    ) {
        states.push(fixture.db.inTransaction);
        return original.apply(this, args);
    });
    try {
        const insert = fixture.raw.prepare("INSERT INTO session_message VALUES (?,?,?,?,?,?,?)");
        for (let i = 1; i <= 150; i++)
            insert.run(`cap-${i}`, "cap", "user", i, i, i, '{"text":"test"}');
        const result = await reconcileFtsPage(fixture.db, {
            hostPath,
            sessionId: "cap",
            cursor: 0,
            watermark: 150,
            cancelled: new SharedArrayBuffer(4),
            ...indexCoordinationInput(),
        });
        expect(result).toMatchObject({ kind: "committed", cursor: 100 });
        expect(states.length).toBeGreaterThanOrEqual(100);
        expect(states).not.toContain(true);
    } finally {
        reads.mockRestore();
        await fixture.cleanup();
    }
});

test("the reconciliation job rejects a context store with a newer schema", async () => {
    const fixture = await oc2ContextFixture(1115, { temporal: false, instructions: false });
    let writer: ReturnType<typeof chunkWriter.createChunkEmbeddingWriter>;
    try {
        fixture.db
            .prepare(
                "INSERT INTO schema_migrations(version, description, applied_at) VALUES (?,?,?)",
            )
            .run(LATEST_SUPPORTED_VERSION + 1, "future schema", Date.now());
        writer = chunkWriter.createChunkEmbeddingWriter(fixture.db, "fts-reconciliation")!;
        const page = writer
            .reconcile({
                hostPath: getSqliteDatabasePath(fixture.raw)!,
                sessionId: fixture.session,
                cursor: 0,
                watermark: 1,
                cancelled: new SharedArrayBuffer(4),
                ...indexCoordinationInput(),
            })
            .then(
                (value) => value.kind,
                () => "rejected",
            );
        expect(await page).toBe("rejected");
        expect(getLastIndexedOrdinal(fixture.db, fixture.session)).toBe(0);
    } finally {
        await writer?.close();
        await fixture.cleanup();
    }
});

test("cancelling after index statements have run rolls back before commit", async () => {
    const fixture = await oc2ContextFixture(1116, { temporal: false, instructions: false });
    let checks = 0;
    let visibleInside = false;
    const progress = fixture.db.prepare(
        "SELECT last_indexed_ordinal FROM message_history_index WHERE session_id = ?",
    );
    try {
        indexBoundedMessagePage(fixture.db, fixture.session, [], 1, {
            current: () => {
                if (++checks === 1) return true;
                visibleInside = fixture.db.inTransaction && progress.get(fixture.session) !== null;
                return false;
            },
            start: 0,
            floor: { floor: null, changedAt: 0 },
            maxBytes: 256 * 1024,
        });
        expect(visibleInside).toBe(true);
        expect(progress.get(fixture.session)).toBeNull();
    } finally {
        await fixture.cleanup();
    }
});

test("worker catch-up with a null time does not read the last row on the serving thread", async () => {
    __resetMessageIndexAsyncForTests();
    bootQuiet.setBootQuietPeriodForTests(null);
    const fixture = await oc2ContextFixture(1117, { temporal: false, instructions: false });
    bootQuiet.setBootQuietPeriodForTests(null);
    const path = getSqliteDatabasePath(fixture.raw)!;
    const reconciler = createMessageIndexReconciler(fixture.db, () => false);
    const reader = createV2RawMessageReader(() => new V2StoreReader(path), path);
    const read = spyOn(reader, "readPage");
    try {
        fixture.raw
            .prepare("INSERT INTO session_message VALUES (?,?,?,?,?,?,?)")
            .run("null-time", "tail", "user", 1, null, null, '{"text":"test"}');
        scheduleReconciliation(
            fixture.db,
            "tail",
            Object.assign(reader, { reconciliationWorker: reconciler }),
        );
        await drainIndex();
        expect(getLastIndexedOrdinal(fixture.db, "tail")).toBe(1);
        expect(reconciler.stats().pages).toBe(1);
        expect(read).not.toHaveBeenCalled();
    } finally {
        read.mockRestore();
        await reconciler.stop();
        await fixture.cleanup();
        __resetMessageIndexAsyncForTests();
    }
});

async function waitForIndexGate(gate: Int32Array<SharedArrayBuffer>, slot: number) {
    const deadline = performance.now() + 10_000;
    while (
        !Atomics.load(gate, slot) &&
        getMessageIndexQueueHeapStats().queueLength > 0 &&
        performance.now() < deadline
    )
        await new Promise<void>((resolve) => setImmediate(resolve));
    expect(Atomics.load(gate, slot)).toBe(1);
}

async function drainIndex(queued: Array<() => void> = []): Promise<void> {
    const deadline = performance.now() + 10_000;
    while (getMessageIndexQueueHeapStats().queueLength > 0) {
        if (performance.now() >= deadline) throw new Error("message index did not drain");
        for (const work of queued.splice(0)) work();
        await new Promise<void>((resolve) => setImmediate(resolve));
    }
}

async function projectedIndexFixture(seed: number) {
    __resetMessageIndexAsyncForTests();
    // Saving a served request for later replay can take context.db's write lock.
    // Registering the Location also schedules backfill writes. Start reconciliation
    // directly so the test's mutation and the worker are the only writers.
    const fixture = await oc2ContextFixture(seed, {
        temporal: false,
        instructions: false,
        registerContextHook: false,
    });
    bootQuiet.setBootQuietPeriodForTests(null);
    const hostPath = getSqliteDatabasePath(fixture.raw)!;
    const reconciler = createMessageIndexReconciler(fixture.db, () => false);
    fixture.onCleanup(() => reconciler.stop());
    const source = {
        ...createV2RawMessageReader(() => new V2StoreReader(hostPath), hostPath),
        reconciliationWorker: reconciler,
    };
    const gate = new Int32Array(new SharedArrayBuffer(12));
    const replies: string[] = [];
    const workers = holdIndexWorker(gate, undefined, (reply) => {
        replies.push(reply.value?.kind ?? reply.error ?? "missing result");
    });
    const finish = async () => {
        Atomics.store(gate, 1, 1);
        Atomics.notify(gate, 1);
        await drainIndex();
    };
    return {
        db: fixture.db,
        raw: fixture.raw,
        session: fixture.session,
        rows: fixture.rows,
        replies,
        async project() {
            scheduleReconciliation(fixture.db, fixture.session, source);
            await waitForIndexGate(gate, 2);
        },
        finish,
        async cleanup() {
            try {
                await finish();
            } finally {
                workers.mockRestore();
                await fixture.cleanup();
                __resetMessageIndexAsyncForTests();
            }
        },
    };
}

test("changing a dirty floor above progress rejects the projected page", async () => {
    const fixture = await projectedIndexFixture(1101);
    try {
        markMessageIndexDirty(fixture.db, fixture.session, 15);
        await fixture.project();
        markMessageIndexDirty(fixture.db, fixture.session, 12);
        await fixture.finish();
        expect(fixture.replies[0]).toBe("stale");
        expect(getLastIndexedOrdinal(fixture.db, fixture.session)).toBe(fixture.rows.length);
    } finally {
        await fixture.cleanup();
    }
});

test("a missing first anchor returns stale without committing from OFFSET", async () => {
    const fixture = await oc2ContextFixture(1102, { temporal: false, instructions: false });
    const reconciler = createMessageIndexReconciler(fixture.db, () => false);
    try {
        markMessageIndexDirty(fixture.db, fixture.session, 1);
        expect(
            await reconciler.page({
                hostPath: getSqliteDatabasePath(fixture.raw)!,
                sessionId: fixture.session,
                cursor: 0,
                watermark: fixture.rows.length,
                after: { id: "removed-anchor", timeCreated: 1 },
            }),
        ).toEqual({ kind: "stale" });
        expect(getLastIndexedOrdinal(fixture.db, fixture.session)).toBe(0);
    } finally {
        await reconciler.stop();
        await fixture.cleanup();
    }
});

test("a queued undo hides old rows after disposal and replacement catch-up deletes them", async () => {
    __resetMessageIndexAsyncForTests();
    const fixture = await oc2ContextFixture(1104, { temporal: false, instructions: false });
    const path = getSqliteDatabasePath(fixture.raw)!;
    const source = createV2RawMessageReader(() => new V2StoreReader(path), path);
    const old = createMessageIndexReconciler(fixture.db, () => false);
    const indexed = () =>
        fixture.db
            .query<{ count: number }, [string]>(
                "SELECT count(*) AS count FROM message_history_fts WHERE session_id = ?",
            )
            .get(fixture.session)?.count;
    const queued: Array<() => void> = [];
    const schedule = spyOn(bootQuiet, "scheduleAfterBootQuiet").mockImplementation((work) => {
        queued.push(work);
        return setTimeout(() => {}, 0);
    });
    try {
        await fixture.pass();
        await drainIndex(queued);
        expect(getLastIndexedOrdinal(fixture.db, fixture.session)).toBe(fixture.rows.length);
        expect(indexed()).toBeGreaterThan(0);
        fixture.revertBefore(fixture.rows[3]!.id);
        scheduleClearAndReindex(fixture.db, fixture.session, {
            ...source,
            reconciliationWorker: old,
        });
        await old.stop();
        expect(isMessageIndexSearchable(fixture.session)).toBe(false);
        const before = indexed();
        await drainIndex(queued);
        expect(getLastIndexedOrdinal(fixture.db, fixture.session)).toBe(3);
        expect(getUndoneIndexBoundary(fixture.db, fixture.session)).toBe(3);
        expect(indexed()).toBe(before);
        expect(isMessageIndexSearchable(fixture.session)).toBe(true);
        scheduleReconciliation(fixture.db, fixture.session, source);
        expect(queued).toHaveLength(1);
        await drainIndex(queued);
        expect(isMessageIndexSearchable(fixture.session)).toBe(true);
        expect(getLastIndexedOrdinal(fixture.db, fixture.session)).toBe(3);
        expect(getUndoneIndexBoundary(fixture.db, fixture.session)).toBeNull();
        expect(indexed()).toBeLessThan(before as number);
    } finally {
        schedule.mockRestore();
        await fixture.cleanup();
        __resetMessageIndexAsyncForTests();
    }
});

test("a closing writer replies to reconciliation before releasing its job", async () => {
    const fixture = await oc2ContextFixture(1103, { temporal: false, instructions: false });
    const gate = new Int32Array(new SharedArrayBuffer(12));
    const workers = holdIndexWorker(gate);
    const writer = chunkWriter.createChunkEmbeddingWriter(fixture.db, "fts-reconciliation")!;
    try {
        const result = writer
            .reconcile({
                hostPath: getSqliteDatabasePath(fixture.raw)!,
                sessionId: fixture.session,
                cursor: 0,
                watermark: fixture.rows.length,
                cancelled: new SharedArrayBuffer(4),
                ...indexCoordinationInput(),
            })
            .then(
                (value) => value.kind,
                () => "closed without a reply",
            );
        while (!Atomics.load(gate, 2)) await new Promise<void>((resolve) => setImmediate(resolve));
        const closing = writer.close();
        expect(await result).toBe("cancelled");
        await closing;
    } finally {
        Atomics.store(gate, 1, 1);
        workers.mockRestore();
        await writer.close();
        await fixture.cleanup();
    }
});

test("a Location that recovers from degraded storage starts the reconciliation worker", async () => {
    __resetMessageIndexAsyncForTests();
    const fixture = await oc2ContextFixture(1105, {
        temporal: false,
        instructions: false,
        degradedStorageBoot: true,
    });
    bootQuiet.setBootQuietPeriodForTests(null);
    const gate = new Int32Array(new SharedArrayBuffer(12));
    Atomics.store(gate, 1, 1);
    const replies: string[] = [];
    const worker = holdIndexWorker(gate, undefined, (reply) => {
        if (reply.value?.kind) replies.push(reply.value.kind);
    });
    try {
        const queued: Array<() => void> = [];
        const schedule = spyOn(bootQuiet, "scheduleAfterBootQuiet").mockImplementation((work) => {
            queued.push(work);
            return setTimeout(() => {}, 0);
        });
        try {
            await fixture.pass();
            await drainIndex(queued);
        } finally {
            schedule.mockRestore();
        }
        expect(replies).toContain("committed");
    } finally {
        worker.mockRestore();
        await fixture.cleanup();
        __resetMessageIndexAsyncForTests();
    }
});

test("checking whether a short page grew does not hydrate the next row", async () => {
    const fixture = await oc2ContextFixture(1106, { temporal: false, instructions: false });
    const reader = new V2StoreReader(getSqliteDatabasePath(fixture.raw)!);
    try {
        resetV2StoreReaderDebugCounters();
        expect(
            reader.matchesReconciliationPage(
                fixture.session,
                0,
                undefined,
                8192,
                [],
                true,
                () => true,
            ),
        ).toBe(false);
        expect(getV2StoreReaderDebugCounters().decodedRows).toBe(0);
    } finally {
        reader.close();
        resetV2StoreReaderDebugCounters();
        await fixture.cleanup();
    }
});

test("OpenCode 2 reconciliation reads no host rows and writes no FTS statements on the serving thread", async () => {
    __resetMessageIndexAsyncForTests();
    const fixture = await oc2ContextFixture(1090, { temporal: false, instructions: false });
    bootQuiet.setBootQuietPeriodForTests(null);
    const queued: Array<() => void> = [];
    const schedule = spyOn(bootQuiet, "scheduleAfterBootQuiet").mockImplementation((work) => {
        queued.push(work);
        return setTimeout(() => {}, 0);
    });
    const read = V2StoreReader.prototype.messagePage;
    let rows = 0;
    const pages = spyOn(V2StoreReader.prototype, "messagePage").mockImplementation(function (
        this: V2StoreReader,
        ...args: Parameters<typeof read>
    ) {
        const result = read.apply(this, args);
        if (args[0] === fixture.session) rows += result.length;
        return result;
    });
    const prepare = fixture.db.prepare.bind(fixture.db);
    let writes = 0;
    fixture.db.prepare = ((sql: string) => {
        const stmt = prepare(sql);
        if (!/^\s*(?:INSERT INTO|DELETE FROM|UPDATE)\s+message_(?:history_|fts_)/i.test(sql))
            return stmt;
        const run = stmt.run.bind(stmt);
        stmt.run = ((...args: Parameters<typeof run>) => {
            writes++;
            return run(...args);
        }) as typeof stmt.run;
        return stmt;
    }) as typeof fixture.db.prepare;
    try {
        const insert = fixture.raw.prepare(
            "INSERT INTO session_message (id,session_id,type,seq,time_created,data) VALUES (?,?,?,?,?,?)",
        );
        const output = "tool output ".repeat(12_250);
        for (let i = 1; i <= 205; i++) {
            insert.run(
                `reconcile-${i}`,
                fixture.session,
                "user",
                10_000 + i,
                10_000 + i,
                JSON.stringify({ text: i % 2 === 0 ? output : `searchable witness ${i}` }),
            );
        }
        await fixture.pass();
        expect(queued.length).toBeGreaterThan(0);
        rows = 0;
        writes = 0;
        for (const work of queued.splice(0)) work();
        await drainIndex();
        expect(getLastIndexedOrdinal(fixture.db, fixture.session)).toBe(fixture.rows.length + 205);
        expect({ rows, writes }).toEqual({ rows: 0, writes: 0 });
    } finally {
        schedule.mockRestore();
        pages.mockRestore();
        fixture.db.prepare = prepare;
        await fixture.cleanup();
        bootQuiet.setBootQuietPeriodForTests(null);
        __resetMessageIndexAsyncForTests();
    }
});

test("OpenCode 2 reconciliation waits for a serving pass and then commits each row once", async () => {
    __resetMessageIndexAsyncForTests();
    const fixture = await oc2ContextFixture(1091, { temporal: false, instructions: false });
    bootQuiet.setBootQuietPeriodForTests(null);
    const queued: Array<() => void> = [];
    const schedule = spyOn(bootQuiet, "scheduleAfterBootQuiet").mockImplementation((work) => {
        queued.push(work);
        return setTimeout(() => {}, 0);
    });
    const release = Promise.withResolvers<void>();
    const admitted = Promise.withResolvers<void>();
    const gate = new Int32Array(new SharedArrayBuffer(16));
    const workers = holdIndexWorker(gate);
    let pass: Promise<void> | undefined;
    try {
        await fixture.pass();
        expect(queued.length).toBeGreaterThan(0);
        pass = withSqliteTransformPass(async () => {
            admitted.resolve();
            await release.promise;
        });
        await admitted.promise;
        for (const work of queued.splice(0)) work();
        await waitForIndexGate(gate, 2);
        Atomics.store(gate, 1, 1);
        Atomics.notify(gate, 1);
        await waitForIndexGate(gate, 3);
        const coordination = new Int32Array(indexCoordinationInput().indexCoordination);
        expect(Atomics.load(coordination, 0)).toBeGreaterThan(0);
        expect(Atomics.load(coordination, 1)).toBe(0);
        expect(getLastIndexedOrdinal(fixture.db, fixture.session)).toBe(0);
        release.resolve();
        await pass;
        await drainIndex();
        expect(getLastIndexedOrdinal(fixture.db, fixture.session)).toBe(fixture.rows.length);
        const documents = fixture.db
            .prepare(`SELECT message_id FROM message_history_fts
            WHERE session_id = ? ORDER BY rowid`)
            .all(fixture.session) as { message_id: string }[];
        expect(documents.length).toBeGreaterThan(0);
        expect(new Set(documents.map((entry) => entry.message_id)).size).toBe(documents.length);
    } finally {
        Atomics.store(gate, 1, 1);
        Atomics.notify(gate, 1);
        release.resolve();
        await pass;
        await drainIndex();
        workers.mockRestore();
        schedule.mockRestore();
        await fixture.cleanup();
        bootQuiet.setBootQuietPeriodForTests(null);
        __resetMessageIndexAsyncForTests();
    }
});

test("a serving pass waits behind an open reconciliation write without replay or refusal", async () => {
    __resetMessageIndexAsyncForTests();
    const fixture = await oc2ContextFixture(1092, { temporal: false, instructions: false });
    bootQuiet.setBootQuietPeriodForTests(null);
    const queued: Array<() => void> = [];
    const schedule = spyOn(bootQuiet, "scheduleAfterBootQuiet").mockImplementation((work) => {
        queued.push(work);
        return setTimeout(() => {}, 0);
    });
    const gate = new Int32Array(new SharedArrayBuffer(8));
    const workers = holdIndexWorker(gate);
    try {
        fixture.raw.prepare("DELETE FROM session_message WHERE session_id=?").run(fixture.session);
        const insert = fixture.raw.prepare(
            "INSERT INTO session_message (id,session_id,type,seq,time_created,data) VALUES (?,?,?,?,?,?)",
        );
        for (let i = 1; i <= 4; i++)
            insert.run(
                `cap-${i}`,
                fixture.session,
                "user",
                i,
                i,
                JSON.stringify({ text: "s".repeat(65_536) }),
            );
        await fixture.pass();
        for (const work of queued.splice(0)) work();
        await waitForIndexGate(gate, 0);
        expect(getLastIndexedOrdinal(fixture.db, fixture.session)).toBe(0);
        const coordination = new Int32Array(indexCoordinationInput().indexCoordination);
        expect(Atomics.load(coordination, 1)).toBeGreaterThan(0);
        const foreground = fixture.pass((draft) => {
            draft.messages.push({
                role: "user",
                id: "foreground-1090",
                content: [{ type: "text", text: "distinct foreground request" }],
            });
        });
        expect(Atomics.load(coordination, 0)).toBeGreaterThan(0);
        Atomics.store(gate, 1, 1);
        Atomics.notify(gate, 1);
        const result = await foreground;
        expect(result.draft.messages.length).toBeGreaterThan(0);
        expect(lkgEvents(result.logs)).not.toMatch(/replay|refus/i);
        expect(result.logs.filter((line) => /database is locked/i.test(line))).toEqual([]);
        for (const work of queued.splice(0)) work();
        await drainIndex(queued);
    } finally {
        Atomics.store(gate, 1, 1);
        Atomics.notify(gate, 1);
        for (const work of queued.splice(0)) work();
        await drainIndex(queued);
        workers.mockRestore();
        schedule.mockRestore();
        await fixture.cleanup();
        bootQuiet.setBootQuietPeriodForTests(null);
        __resetMessageIndexAsyncForTests();
    }
});

test("a host edit after projection invalidates the page before it writes", async () => {
    const fixture = await projectedIndexFixture(1093);
    try {
        await fixture.project();
        const id = fixture.rows[0]!.id;
        fixture.raw
            .prepare("UPDATE session_message SET data=? WHERE id=?")
            .run(JSON.stringify({ text: "editedwitness retained in FTS" }), id);
        expect(getLastIndexedOrdinal(fixture.db, fixture.session)).toBe(0);
        await fixture.finish();
        expect(fixture.replies[0]).toBe("stale");
        expect(getLastIndexedOrdinal(fixture.db, fixture.session)).toBe(fixture.rows.length);
        expect(
            fixture.db
                .prepare(
                    "SELECT message_id FROM message_history_fts WHERE message_history_fts MATCH 'editedwitness'",
                )
                .all(),
        ).toEqual([{ message_id: id }]);
    } finally {
        await fixture.cleanup();
    }
});

test.each([
    "message-with-step-event",
    "split-part-without-event",
] as const)("OpenCode 2 indexes fresh text when a %s edit lands while admission is held", async (mode) => {
    __resetMessageIndexAsyncForTests();
    const handled = Promise.withResolvers<void>();
    const emit = Promise.withResolvers<string>();
    const fixture = await oc2ContextFixture(1121, {
        temporal: false,
        instructions: false,
        async *eventStream({ signal }) {
            const id = await Promise.race([
                emit.promise,
                new Promise<null>((resolve) => {
                    if (signal.aborted) resolve(null);
                    else signal.addEventListener("abort", () => resolve(null), { once: true });
                }),
            ]);
            if (id === null) return;
            yield { type: "session.step.ended", data: { sessionID: id } };
            handled.resolve();
        },
    });
    bootQuiet.setBootQuietPeriodForTests(null);
    const gate = new Int32Array(new SharedArrayBuffer(16));
    const workers = holdIndexWorker(gate);
    const release = Promise.withResolvers<void>();
    const reserved = Promise.withResolvers<void>();
    let pass: Promise<void> | undefined;
    try {
        const part = mode === "split-part-without-event";
        const id = part
            ? (
                  fixture.raw
                      .prepare(
                          "SELECT id FROM session_message WHERE session_id=? AND type='assistant' LIMIT 1",
                      )
                      .get(fixture.session) as { id: string }
              ).id
            : fixture.rows[0]!.id;
        if (part) {
            fixture.raw.exec(
                "CREATE TABLE session_part (message_id TEXT, ordinal INTEGER, data TEXT)",
            );
            fixture.raw
                .prepare("INSERT INTO session_part VALUES (?,1,?)")
                .run(id, '{"type":"text","text":"priorprobe"}');
        } else {
            fixture.raw
                .prepare("UPDATE session_message SET data=? WHERE id=?")
                .run('{"text":"priorprobe"}', id);
        }
        await fixture.pass();
        await waitForIndexGate(gate, 2);
        pass = withSqliteTransformPass(async () => {
            reserved.resolve();
            await release.promise;
        });
        await reserved.promise;
        Atomics.store(gate, 1, 1);
        Atomics.notify(gate, 1);
        await waitForIndexGate(gate, 3);
        expect(getLastIndexedOrdinal(fixture.db, fixture.session)).toBe(0);
        if (part) {
            fixture.raw
                .prepare("UPDATE session_part SET data=? WHERE message_id=?")
                .run('{"type":"text","text":"replacementprobe"}', id);
        } else {
            fixture.raw
                .prepare("UPDATE session_message SET data=? WHERE id=?")
                .run('{"text":"replacementprobe"}', id);
            emit.resolve(fixture.session);
            await handled.promise;
        }
        release.resolve();
        await pass;
        await drainIndex();
        await fixture.pass();
        await drainIndex();
        const hits = (text: string) =>
            fixture.db
                .prepare(
                    "SELECT message_id FROM message_history_fts WHERE message_history_fts MATCH ? AND session_id=?",
                )
                .all(text, fixture.session);
        expect({ old: hits("priorprobe"), fresh: hits("replacementprobe") }).toEqual({
            old: [],
            fresh: [{ message_id: id }],
        });
    } finally {
        release.resolve();
        Atomics.store(gate, 1, 1);
        Atomics.notify(gate, 1);
        await pass;
        workers.mockRestore();
        await fixture.cleanup();
        __resetMessageIndexAsyncForTests();
    }
});

test("another session's write after projection does not invalidate a page", async () => {
    const fixture = await projectedIndexFixture(1097);
    try {
        await fixture.project();
        fixture.raw
            .prepare(
                "INSERT INTO session_message (id,session_id,type,seq,time_created,data) VALUES (?,?,?,?,?,?)",
            )
            .run("peer-row", "peer-session", "user", 1, 1, JSON.stringify({ text: "peer write" }));
        await fixture.finish();
        expect(fixture.replies[0]).toBe("committed");
        expect(getLastIndexedOrdinal(fixture.db, fixture.session)).toBe(fixture.rows.length);
    } finally {
        await fixture.cleanup();
    }
});

test("the worker refuses a projected page after a completed undo even when the host still matches", async () => {
    const fixture = await projectedIndexFixture(1122);
    try {
        await fixture.project();
        expect(getLastIndexedOrdinal(fixture.db, fixture.session)).toBe(0);
        markMessagesUndone(fixture.db, fixture.session, 0);
        expect(removeUndoneRows(fixture.db, fixture.session).done).toBe(true);
        expect(getUndoneIndexBoundary(fixture.db, fixture.session)).toBeNull();
        await fixture.finish();
        expect(fixture.replies[0]).toBe("stale");
        expect(getLastIndexedOrdinal(fixture.db, fixture.session)).toBe(fixture.rows.length);
    } finally {
        await fixture.cleanup();
    }
});

test("an edit to stored split-part text invalidates the projected page", async () => {
    const fixture = await projectedIndexFixture(1099);
    try {
        fixture.raw.exec("CREATE TABLE session_part (message_id TEXT, ordinal INTEGER, data TEXT)");
        const row = fixture.raw
            .prepare(
                "SELECT id FROM session_message WHERE session_id=? AND type='assistant' LIMIT 1",
            )
            .get(fixture.session) as { id: string };
        fixture.raw
            .prepare("INSERT INTO session_part VALUES (?,1,?)")
            .run(row.id, JSON.stringify({ type: "text", text: "before" }));
        await fixture.project();
        fixture.raw
            .prepare("UPDATE session_part SET data=? WHERE message_id=?")
            .run(JSON.stringify({ type: "text", text: "edited" }), row.id);
        await fixture.finish();
        expect(fixture.replies[0]).toBe("stale");
        expect(fixture.replies[1]).toBe("committed");
    } finally {
        await fixture.cleanup();
    }
});

test("disposing a Location cancels a projected page and a replacement catches up", async () => {
    __resetMessageIndexAsyncForTests();
    bootQuiet.setBootQuietPeriodForTests(null);
    const fixture = await oc2ContextFixture(1094, { temporal: false, instructions: false });
    bootQuiet.setBootQuietPeriodForTests(null);
    const queued: Array<() => void> = [];
    const schedule = spyOn(bootQuiet, "scheduleAfterBootQuiet").mockImplementation((work) => {
        queued.push(work);
        return setTimeout(() => {}, 0);
    });
    const gate = new Int32Array(new SharedArrayBuffer(12));
    let cancellation: Int32Array | undefined;
    const workers = holdIndexWorker(gate, (flag) => {
        cancellation = flag;
    });
    try {
        await fixture.pass();
        for (const work of queued.splice(0)) work();
        await waitForIndexGate(gate, 2);
        const disposing = fixture.disposeHook();
        expect(cancellation && Atomics.load(cancellation, 0)).toBe(1);
        await disposing;
        await drainIndex();
        expect(getLastIndexedOrdinal(fixture.db, fixture.session)).toBe(0);
        Atomics.store(gate, 1, 1);
        Atomics.notify(gate, 1);
        await fixture.restart();
        bootQuiet.setBootQuietPeriodForTests(null);
        await fixture.pass();
        await drainIndex(queued);
        expect(getLastIndexedOrdinal(fixture.db, fixture.session)).toBe(fixture.rows.length);
    } finally {
        Atomics.store(gate, 1, 1);
        Atomics.notify(gate, 1);
        workers.mockRestore();
        schedule.mockRestore();
        await fixture.cleanup();
        bootQuiet.setBootQuietPeriodForTests(null);
        __resetMessageIndexAsyncForTests();
    }
});

test("closing a Location releases the source of its sessions", async () => {
    __resetMessageIndexAsyncForTests();
    const fixture = await oc2ContextFixture(4, { temporal: false, instructions: false });
    bootQuiet.setBootQuietPeriodForTests(null);
    try {
        await fixture.pass();
        await drainIndex();
        expect(getMessageIndexQueueHeapStats().sources).toBe(1);
        await fixture.disposeHook();
        expect(getMessageIndexQueueHeapStats().sources).toBe(0);
    } finally {
        await fixture.cleanup();
        bootQuiet.setBootQuietPeriodForTests(null);
        __resetMessageIndexAsyncForTests();
    }
});

test("a held reconciliation worker uses only the remaining shutdown budget", async () => {
    __resetMessageIndexAsyncForTests();
    const fixture = await oc2ContextFixture(1124, { temporal: false, instructions: false });
    bootQuiet.setBootQuietPeriodForTests(null);
    const gate = new Int32Array(new SharedArrayBuffer(12));
    const closing = Promise.withResolvers<void>();
    const exited = Promise.withResolvers<void>();
    let cancelled: Int32Array | undefined;
    let forced = 0;
    const workers = holdIndexWorker(
        gate,
        (flag) => {
            cancelled = flag;
        },
        undefined,
        (worker) => {
            worker.once("exit", () => exited.resolve());
            const post = worker.postMessage.bind(worker);
            worker.postMessage = (message: unknown) => {
                if (
                    message &&
                    typeof message === "object" &&
                    "kind" in message &&
                    message.kind === "close"
                )
                    closing.resolve();
                post(message);
            };
            const terminate = worker.terminate.bind(worker);
            worker.terminate = () => {
                forced++;
                return terminate();
            };
        },
    );
    const logs = spyOn(logger, "log");
    let disposing: Promise<void> | undefined;
    let fakeClock = false;
    try {
        await fixture.pass();
        await waitForIndexGate(gate, 2);
        jest.useFakeTimers({ doNotFake: ["setImmediate"] });
        fakeClock = true;
        disposing = fixture.disposeHook(performance.now() + 100);
        expect(cancelled && Atomics.load(cancelled, 0)).toBe(1);
        await closing.promise;
        expect(forced).toBe(0);
        jest.advanceTimersByTime(100);
        expect(forced).toBe(1);
        await disposing;
        jest.useRealTimers();
        fakeClock = false;
        await exited.promise;
        await drainIndex();
        expect(getLastIndexedOrdinal(fixture.db, fixture.session)).toBe(0);
        expect(
            logs.mock.calls
                .flat()
                .filter((line) => String(line).includes("v2 indexReconciler cleanup")),
        ).toEqual(["[magic-context] v2 indexReconciler cleanup reached the shutdown deadline"]);
    } finally {
        Atomics.store(gate, 1, 1);
        Atomics.notify(gate, 1);
        if (fakeClock) {
            jest.advanceTimersByTime(1500);
            jest.useRealTimers();
        }
        await disposing;
        logs.mockRestore();
        workers.mockRestore();
        await fixture.cleanup();
        bootQuiet.setBootQuietPeriodForTests(null);
        __resetMessageIndexAsyncForTests();
    }
});

test("a worker start failure falls back and logs once for the Location", async () => {
    __resetMessageIndexAsyncForTests();
    bootQuiet.setBootQuietPeriodForTests(null);
    const fixture = await oc2ContextFixture(1095, { temporal: false, instructions: false });
    bootQuiet.setBootQuietPeriodForTests(null);
    const queued: Array<() => void> = [];
    const schedule = spyOn(bootQuiet, "scheduleAfterBootQuiet").mockImplementation((work) => {
        queued.push(work);
        return setTimeout(() => {}, 0);
    });
    const reuse = reusableWorker.reuseWorker;
    let starts = 0;
    const workers = spyOn(reusableWorker, "reuseWorker").mockImplementation(
        (entry, options, idle) => {
            if (options.workerData?.job === "fts-reconciliation") {
                starts++;
                throw new Error("worker start rejected by test");
            }
            return reuse(entry, options, idle);
        },
    );
    try {
        await fixture.pass();
        await drainIndex(queued);
        expect(getLastIndexedOrdinal(fixture.db, fixture.session)).toBe(fixture.rows.length);
        expect(starts).toBe(1);
        fixture.user("fallback append witness", 1000);
        await fixture.pass();
        await drainIndex(queued);
        expect(getLastIndexedOrdinal(fixture.db, fixture.session)).toBe(fixture.rows.length);
        expect(starts).toBe(1);
        expect(
            fixture
                .sessionLogs()
                .filter((line) => line.includes("reconciliation worker unavailable")),
        ).toHaveLength(1);
    } finally {
        workers.mockRestore();
        schedule.mockRestore();
        await fixture.cleanup();
        bootQuiet.setBootQuietPeriodForTests(null);
        __resetMessageIndexAsyncForTests();
    }
});
