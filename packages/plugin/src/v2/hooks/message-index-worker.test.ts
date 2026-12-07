import { expect, spyOn, test } from "bun:test";
import { getLastIndexedOrdinal } from "../../features/magic-context/message-index";
import {
    __resetMessageIndexAsyncForTests,
    getMessageIndexQueueHeapStats,
} from "../../features/magic-context/message-index-async";
import * as bootQuiet from "../../plugin/boot-quiet";
import { V2StoreReader } from "../store-reader";
import { oc2ContextFixture } from "./__tests__/oc2-context.fixture";

async function drainIndex(): Promise<void> {
    while (getMessageIndexQueueHeapStats().queueLength > 0) {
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
            insert.run(`reconcile-${i}`, fixture.session, "user", 10_000 + i, 10_000 + i,
                JSON.stringify({ text: i % 2 === 0 ? output : `searchable witness ${i}` }));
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
