import { expect, spyOn, test } from "bun:test";
import * as chunkWriter from "../../features/magic-context/chunk-embedding-writer";
import {
    getLastIndexedOrdinal,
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
import { reconcileFtsPage } from "../../features/magic-context/message-index-reconcile-worker";
import * as bootQuiet from "../../plugin/boot-quiet";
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
) {
    const reuse = reusableWorker.reuseWorker;
    return spyOn(reusableWorker, "reuseWorker").mockImplementation((entry, options, idle) => {
        if (options.workerData?.job === "fts-reconciliation") {
            const worker = reuse(
                entry,
                { ...options, workerData: { ...options.workerData, writeGate: gate.buffer } },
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
        expect(isMessageIndexSearchable(fixture.session)).toBe(false);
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

test("an undecodable session does not disable another session's worker or its own next run", async () => {
    const fixture = await oc2ContextFixture(1110, { temporal: false, instructions: false });
    const reconciler = createMessageIndexReconciler(fixture.db, () => false);
    const hostPath = getSqliteDatabasePath(fixture.raw)!;
    const bad = { hostPath, sessionId: "bad", cursor: 0, watermark: 1 };
    const good = { ...bad, sessionId: fixture.session };
    try {
        fixture.raw.prepare("INSERT INTO session_message VALUES (?,?,?,?,?,?,?)").run(
            "bad-row", "bad", "user", 1, 1, 1, "{not json",
        );
        const results = [];
        for (let run = 0; run < 3; run++) results.push((await reconciler.page(bad)).kind);
        expect((await reconciler.page(good)).kind).toBe("committed");
        expect(results).toEqual(["error", "error", "error"]);
        fixture.raw.prepare("UPDATE session_message SET data = ? WHERE id = ?").run(
            JSON.stringify({ text: "recovered" }), "bad-row",
        );
        expect((await reconciler.page(bad)).kind).toBe("committed");
    } finally {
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
            const hook = spyOn(proto, "readReconciliationRow").mockImplementation(
                function (this: V2StoreReader, ...args) {
                    const row = original.apply(this, args);
                    if (mode !== "quiet") {
                        const n = 300 + ++reads;
                        insert.run(`${mode}-${n}`, mode === "peer" ? "other" : mode, "user", n, n, n, '{"text":"appended"}');
                    }
                    return row;
                },
            );
            try {
                let cursor = 0;
                const kinds = [];
                for (let page = 0; page < 3; page++) {
                    const result = await reconcileFtsPage(fixture.db, {
                        hostPath, sessionId: mode, cursor, watermark: 300,
                        cancelled: new SharedArrayBuffer(4), ...indexCoordinationInput(),
                    });
                    kinds.push(result.kind);
                    if (result.kind === "committed") cursor = result.cursor;
                }
                counts.push({ kinds, cursor });
            } finally {
                hook.mockRestore();
            }
        }
        expect(counts).toEqual(Array.from({ length: 3 }, () => ({
            kinds: ["committed", "committed", "committed"], cursor: 300,
        })));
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
    const leases: Promise<void>[] = [];
    const workers = spyOn(reusableWorker, "reuseWorker").mockImplementation((...args) => {
        const lease = reuse(...args);
        if (args[1].workerData?.job === "fts-reconciliation")
            leases.push(new Promise((resolve) => lease.once("online", resolve)));
        return lease;
    });
    try {
        first.begin();
        const input = { hostPath, sessionId: fixture.session, cursor: 0, watermark: 1 };
        expect((await first.page(input)).kind).toBe("committed");
        expect(leases).toHaveLength(1);
        const page = second.page({ ...input, cursor: 1, watermark: 2 });
        const observed = await Promise.race([
            leases[1]!.then(() => "admitted"),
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
    let stale = 0;
    const starts = spyOn(chunkWriter, "createChunkEmbeddingWriter").mockImplementation(
        () => ({
            reconcile: async () => {
                if (++stale === 5) reconciler.cancelAll();
                return { kind: "stale" };
            },
            close: async () => {},
        }) as ReturnType<typeof chunkWriter.createChunkEmbeddingWriter>,
    );
    try {
        scheduleClearAndReindex(fixture.db, fixture.session, { ...source, reconciliationWorker: reconciler });
        expect(isMessageIndexSearchable(fixture.session)).toBe(false);
        await drainIndex();
        expect(stale).toBe(3);
        expect(getLastIndexedOrdinal(fixture.db, fixture.session)).toBe(fixture.rows.length);
        expect(isMessageIndexSearchable(fixture.session)).toBe(true);
    } finally {
        starts.mockRestore();
        await reconciler.stop();
        await fixture.cleanup();
        __resetMessageIndexAsyncForTests();
    }
});

async function waitForIndexGate(gate: Int32Array<SharedArrayBuffer>, slot: number) {
    while (!Atomics.load(gate, slot) && getMessageIndexQueueHeapStats().queueLength > 0)
        await new Promise<void>((resolve) => setImmediate(resolve));
    expect(Atomics.load(gate, slot)).toBe(1);
}

async function drainIndex(queued: Array<() => void> = []): Promise<void> {
    while (getMessageIndexQueueHeapStats().queueLength > 0) {
        for (const work of queued.splice(0)) work();
        await new Promise<void>((resolve) => setImmediate(resolve));
    }
}

test("changing a dirty floor above progress rejects the projected page", async () => {
    __resetMessageIndexAsyncForTests();
    const fixture = await oc2ContextFixture(1101, { temporal: false, instructions: false });
    bootQuiet.setBootQuietPeriodForTests(null);
    const gate = new Int32Array(new SharedArrayBuffer(12));
    const replies: string[] = [];
    const worker = holdIndexWorker(gate, undefined, (reply) => {
        if (reply.value?.kind) replies.push(reply.value.kind);
    });
    try {
        markMessageIndexDirty(fixture.db, fixture.session, 15);
        await fixture.pass();
        await waitForIndexGate(gate, 2);
        markMessageIndexDirty(fixture.db, fixture.session, 12);
        Atomics.store(gate, 1, 1);
        await drainIndex();
        expect(replies[0]).toBe("stale");
        expect(getLastIndexedOrdinal(fixture.db, fixture.session)).toBe(fixture.rows.length);
    } finally {
        Atomics.store(gate, 1, 1);
        await drainIndex();
        worker.mockRestore();
        await fixture.cleanup();
        __resetMessageIndexAsyncForTests();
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

test("a scheduled clear survives disposal until replacement catch-up", async () => {
    __resetMessageIndexAsyncForTests();
    const fixture = await oc2ContextFixture(1104, { temporal: false, instructions: false });
    const path = getSqliteDatabasePath(fixture.raw)!;
    const source = createV2RawMessageReader(() => new V2StoreReader(path), path);
    const old = createMessageIndexReconciler(fixture.db, () => false);
    const queued: Array<() => void> = [];
    const schedule = spyOn(bootQuiet, "scheduleAfterBootQuiet").mockImplementation((work) => {
        queued.push(work);
        return setTimeout(() => {}, 0);
    });
    try {
        await fixture.pass();
        await drainIndex(queued);
        scheduleClearAndReindex(fixture.db, fixture.session, {
            ...source,
            reconciliationWorker: old,
        });
        await old.stop();
        await drainIndex(queued);
        expect(isMessageIndexSearchable(fixture.session)).toBe(false);
        scheduleReconciliation(fixture.db, fixture.session, source);
        expect(queued).toHaveLength(1);
        await drainIndex(queued);
        expect(isMessageIndexSearchable(fixture.session)).toBe(true);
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
    __resetMessageIndexAsyncForTests();
    const fixture = await oc2ContextFixture(1093, { temporal: false, instructions: false });
    bootQuiet.setBootQuietPeriodForTests(null);
    const gate = new Int32Array(new SharedArrayBuffer(12));
    const workers = holdIndexWorker(gate);
    try {
        await fixture.pass();
        await waitForIndexGate(gate, 2);
        const id = fixture.rows[0]!.id;
        fixture.raw
            .prepare("UPDATE session_message SET data=? WHERE id=?")
            .run(JSON.stringify({ text: "editedwitness retained in FTS" }), id);
        expect(getLastIndexedOrdinal(fixture.db, fixture.session)).toBe(0);
        Atomics.store(gate, 1, 1);
        Atomics.notify(gate, 1);
        await drainIndex();
        expect(getLastIndexedOrdinal(fixture.db, fixture.session)).toBe(fixture.rows.length);
        expect(
            fixture.db
                .prepare(
                    "SELECT message_id FROM message_history_fts WHERE message_history_fts MATCH 'editedwitness'",
                )
                .all(),
        ).toEqual([{ message_id: id }]);
    } finally {
        Atomics.store(gate, 1, 1);
        Atomics.notify(gate, 1);
        await drainIndex();
        workers.mockRestore();
        await fixture.cleanup();
        bootQuiet.setBootQuietPeriodForTests(null);
        __resetMessageIndexAsyncForTests();
    }
});

test("another session's write after projection does not invalidate a page", async () => {
    __resetMessageIndexAsyncForTests();
    const fixture = await oc2ContextFixture(1097, { temporal: false, instructions: false });
    bootQuiet.setBootQuietPeriodForTests(null);
    const gate = new Int32Array(new SharedArrayBuffer(12));
    const replies: string[] = [];
    const workers = holdIndexWorker(gate, undefined, (reply) => {
        if (reply.value?.kind) replies.push(reply.value.kind);
    });
    try {
        await fixture.pass();
        await waitForIndexGate(gate, 2);
        fixture.raw
            .prepare(
                "INSERT INTO session_message (id,session_id,type,seq,time_created,data) VALUES (?,?,?,?,?,?)",
            )
            .run("peer-row", "peer-session", "user", 1, 1, JSON.stringify({ text: "peer write" }));
        Atomics.store(gate, 1, 1);
        Atomics.notify(gate, 1);
        await drainIndex();
        expect(replies[0]).toBe("committed");
        expect(getLastIndexedOrdinal(fixture.db, fixture.session)).toBe(fixture.rows.length);
    } finally {
        Atomics.store(gate, 1, 1);
        Atomics.notify(gate, 1);
        await drainIndex();
        workers.mockRestore();
        await fixture.cleanup();
        __resetMessageIndexAsyncForTests();
    }
});

test("an edit to stored split-part text invalidates the projected page", async () => {
    __resetMessageIndexAsyncForTests();
    const fixture = await oc2ContextFixture(1099, { temporal: false, instructions: false });
    bootQuiet.setBootQuietPeriodForTests(null);
    const gate = new Int32Array(new SharedArrayBuffer(12));
    const replies: string[] = [];
    const workers = holdIndexWorker(gate, undefined, (reply) => {
        if (reply.value?.kind) replies.push(reply.value.kind);
    });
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
        await fixture.pass();
        await waitForIndexGate(gate, 2);
        fixture.raw
            .prepare("UPDATE session_part SET data=? WHERE message_id=?")
            .run(JSON.stringify({ type: "text", text: "edited" }), row.id);
        Atomics.store(gate, 1, 1);
        Atomics.notify(gate, 1);
        await drainIndex();
        expect(replies[0]).toBe("stale");
        expect(replies[1]).toBe("committed");
    } finally {
        Atomics.store(gate, 1, 1);
        Atomics.notify(gate, 1);
        await drainIndex();
        workers.mockRestore();
        await fixture.cleanup();
        __resetMessageIndexAsyncForTests();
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
        expect(starts).toBe(3);
        fixture.user("fallback append witness", 1000);
        await fixture.pass();
        await drainIndex(queued);
        expect(getLastIndexedOrdinal(fixture.db, fixture.session)).toBe(fixture.rows.length);
        expect(starts).toBe(3);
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
