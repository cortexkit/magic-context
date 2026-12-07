import { expect, spyOn, test } from "bun:test";
import { getLastIndexedOrdinal } from "../../features/magic-context/message-index";
import {
    __resetMessageIndexAsyncForTests,
    getMessageIndexQueueHeapStats,
} from "../../features/magic-context/message-index-async";
import * as bootQuiet from "../../plugin/boot-quiet";
import * as reusableWorker from "../../shared/reusable-worker";
import { indexCoordinationInput, withSqliteTransformPass } from "../../shared/sqlite";
import { V2StoreReader } from "../store-reader";
import { lkgEvents, oc2ContextFixture } from "./__tests__/oc2-context.fixture";

function holdIndexWorker(
    gate: Int32Array<SharedArrayBuffer>,
    observe?: (flag: Int32Array<SharedArrayBuffer>) => void,
) {
    const reuse = reusableWorker.reuseWorker;
    return spyOn(reusableWorker, "reuseWorker").mockImplementation((entry, options, idle) => {
        if (options.workerData?.job === "fts-reconciliation") {
            const worker = reuse(
                entry,
                { ...options, workerData: { ...options.workerData, writeGate: gate.buffer } },
                idle,
            );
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
        await new Promise<void>((resolve) => setImmediate(resolve));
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
        release.resolve();
        await pass;
        await drainIndex();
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
        await fixture.pass();
        for (const work of queued.splice(0)) work();
        await waitForIndexGate(gate, 0);
        expect(getLastIndexedOrdinal(fixture.db, fixture.session)).toBe(0);
        const coordination = new Int32Array(indexCoordinationInput().indexCoordination);
        expect(Atomics.load(coordination, 1)).toBeGreaterThan(0);
        let completed = false;
        const foreground = fixture
            .pass((draft) => {
                draft.messages.push({
                    role: "user",
                    id: "foreground-1090",
                    content: [{ type: "text", text: "distinct foreground request" }],
                });
            })
            .then((result) => {
                completed = true;
                return result;
            });
        await Promise.resolve();
        expect(completed).toBe(false);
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
        await fixture.disposeHook();
        expect(cancellation && Atomics.load(cancellation, 0)).toBe(1);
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
