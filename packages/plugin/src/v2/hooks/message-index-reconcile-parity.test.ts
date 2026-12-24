import { expect, spyOn, test } from "bun:test";
import { join } from "node:path";
import {
    getLastIndexedOrdinal,
    markMessageIndexDirty,
} from "../../features/magic-context/message-index";
import {
    __resetMessageIndexAsyncForTests,
    clearSessionTracking,
    getMessageIndexQueueHeapStats,
    isMessageIndexSearchable,
    scheduleClearAndReindex,
    scheduleReconciliation,
} from "../../features/magic-context/message-index-async";
import { createMessageIndexReconciler } from "../../features/magic-context/message-index-reconcile-client";
import * as bootQuiet from "../../plugin/boot-quiet";
import { _resetHarnessForTesting, setHarness } from "../../shared/harness";
import type { Database } from "../../shared/sqlite";
import { openTestDatabase, openTestDb } from "../../shared/test-db";
import { createTestTempDir } from "../../shared/test-temp-dir";
import { V2StoreReader } from "../store-reader";
import { createV2RawMessageReader } from "./store";

async function drain(queued: Array<() => void>) {
    const deadline = performance.now() + 10_000;
    while (queued.length || getMessageIndexQueueHeapStats().queueLength > 0) {
        for (const run of queued.splice(0)) run();
        if (performance.now() >= deadline) {
            throw new Error(
                `FTS queue did not drain: ${JSON.stringify(getMessageIndexQueueHeapStats())}`,
            );
        }
        await Bun.sleep(1);
    }
}

function rows(db: Database, session: string) {
    return [
        db
            .prepare(`SELECT rowid, session_id, message_ordinal, message_id, role, content
            FROM message_history_fts WHERE session_id = ? ORDER BY rowid`)
            .all(session),
        db
            .prepare(`SELECT * FROM message_fts_rowid_map WHERE session_id = ?
            ORDER BY message_ordinal`)
            .all(session),
        db
            .prepare(`SELECT last_indexed_ordinal, dirty_floor_ordinal, harness
            FROM message_history_index WHERE session_id = ?`)
            .all(session),
        db
            .prepare(`SELECT message_id, message_ordinal, source_version, normalized_content_hash, role, harness
            FROM message_history_source WHERE session_id=? ORDER BY message_ordinal`)
            .all(session),
        db
            .prepare(`SELECT key,value FROM schema_migrations_meta WHERE key LIKE ? ORDER BY key`)
            .all(`%${session}%`),
    ];
}

test("worker reconciliation matches the existing index after catch-up, edits and revert", async () => {
    __resetMessageIndexAsyncForTests();
    _resetHarnessForTesting();
    setHarness("opencode2");
    const root = createTestTempDir("fts-worker-differential-");
    const path = join(root.dir, "host.db");
    const raw = openTestDb(path);
    const control = await openTestDatabase(join(root.dir, "control.db"));
    const target = await openTestDatabase(join(root.dir, "target.db"));
    const worker = createMessageIndexReconciler(target, () => false);
    const source = createV2RawMessageReader(() => new V2StoreReader(path), path);
    const offThread = { ...source, reconciliationWorker: worker };
    const queued: Array<() => void> = [];
    const schedule = spyOn(bootQuiet, "scheduleAfterBootQuiet").mockImplementation((work) => {
        queued.push(work);
        return setTimeout(() => {}, 0);
    });
    let clears = 0;
    let dirtyFallbacks = 0;
    const run = async (session: string, clear = false) => {
        for (const [db, reader] of [
            [control, source],
            [target, offThread],
        ] as const) {
            clearSessionTracking(session);
            if (clear) {
                scheduleClearAndReindex(db, session, reader);
                expect(isMessageIndexSearchable(session)).toBe(false);
            } else scheduleReconciliation(db, session, reader);
            await drain(queued);
            expect(isMessageIndexSearchable(session)).toBe(true);
            // The rowid map is not filled here, so a repair has to wait and its run is
            // repeated after a second. That run would count for the next session.
            clearSessionTracking(session);
        }
        if (clear) clears++;
        expect(rows(target, session)).toEqual(rows(control, session));
    };
    try {
        raw.exec(`PRAGMA journal_mode=WAL; CREATE TABLE session_message (
            id TEXT PRIMARY KEY, session_id TEXT, type TEXT, seq INTEGER, time_created INTEGER, data TEXT);
            CREATE INDEX session_message_seq ON session_message(session_id,seq);`);
        const insert = raw.prepare("INSERT INTO session_message VALUES (?,?,?,?,?,?)");
        for (let seed = 1; seed <= 4; seed++) {
            const session = `diff-${seed}`;
            raw.transaction(() => {
                for (let i = 1; i <= 222; i++) {
                    const body = `${seed} ${i} ${"words ".repeat(i % 7 === 0 ? 24500 : 10100)}`;
                    const data =
                        i % 2
                            ? { text: body }
                            : {
                                  content: [
                                      {
                                          type: "tool",
                                          id: `c${i}`,
                                          name: "bash",
                                          state: {
                                              status: "completed",
                                              content: [{ type: "text", text: body }],
                                          },
                                      },
                                  ],
                              };
                    insert.run(
                        `${session}-${i}`,
                        session,
                        i % 2 ? "user" : "assistant",
                        i,
                        i,
                        JSON.stringify(data),
                    );
                }
            }).immediate();
            await run(session);
            expect(getLastIndexedOrdinal(target, session)).toBe(222);
            raw.prepare("UPDATE session_message SET data=? WHERE id=?").run(
                JSON.stringify({ text: "edited" }),
                `${session}-31`,
            );
            markMessageIndexDirty(control, session, 31);
            markMessageIndexDirty(target, session, 31);
            const before = worker.stats().fallbacks;
            await run(session);
            dirtyFallbacks += worker.stats().fallbacks - before;
            raw.prepare("DELETE FROM session_message WHERE session_id=? AND seq>120").run(session);
            await run(session, true);
            expect(getLastIndexedOrdinal(target, session)).toBe(120);
        }
        expect(clears).toBe(4);
        expect(dirtyFallbacks).toBe(4);
        expect(worker.stats().maxBytes).toBeLessThanOrEqual(256 * 1024);
        const sized = "s".repeat(65_536);
        const capped = "cap-dirty";
        insert.run(`${capped}-1`, capped, "user", 1, 1, JSON.stringify({ text: sized }));
        insert.run(`${capped}-2`, capped, "user", 2, 2, JSON.stringify({ text: sized }));
        await run(capped);
        markMessageIndexDirty(control, capped, 1);
        markMessageIndexDirty(target, capped, 1);
        await run(capped);
        // A repair writes no row whose text is still the same, so only the new text counts.
        expect(worker.stats().maxDirtyBytes).toBe(128 * 1024);
        const oldLimit = "cap-old";
        for (let i = 1; i <= 4; i++)
            insert.run(`${oldLimit}-${i}`, oldLimit, "user", i, i, JSON.stringify({ text: sized }));
        await run(oldLimit);
        raw.prepare("UPDATE session_message SET data=? WHERE session_id=?").run(
            JSON.stringify({ text: "replacement" }),
            oldLimit,
        );
        markMessageIndexDirty(control, oldLimit, 1);
        markMessageIndexDirty(target, oldLimit, 1);
        const beforeDirty = worker.stats().fallbacks;
        await run(oldLimit);
        const oldTextFallbacks = worker.stats().fallbacks - beforeDirty;
        // The old text fills more than one page, and each page stays in the worker.
        expect(oldTextFallbacks).toBe(0);
        const over = "cap-raw";
        insert.run(
            `${over}-1`,
            over,
            "user",
            1,
            1,
            JSON.stringify({ text: "b".repeat(8 * 1024 * 1024) }),
        );
        for (let i = 2; i <= 205; i++) {
            insert.run(`${over}-${i}`, over, "user", i, i, JSON.stringify({ text: `word ${i}` }));
        }
        let rawFallbackRows = 0;
        const readPage = offThread.readPage;
        const bounded = {
            ...offThread,
            readPage: (...args: Parameters<NonNullable<typeof readPage>>) => {
                const page = readPage?.(...args) ?? [];
                rawFallbackRows += page.length;
                return page;
            },
        };
        const before = worker.stats().fallbacks;
        scheduleReconciliation(control, over, source);
        await drain(queued);
        clearSessionTracking(over);
        scheduleReconciliation(target, over, bounded);
        await drain(queued);
        clearSessionTracking(over);
        expect(rows(target, over)).toEqual(rows(control, over));
        const rawFallbacks = worker.stats().fallbacks - before;
        expect(rawFallbacks).toBe(1);
        expect(rawFallbackRows).toBe(100);
        expect(getLastIndexedOrdinal(target, over)).toBe(205);
        const shortened = "short-page";
        for (let i = 1; i <= 8; i++)
            insert.run(
                `${shortened}-${i}`,
                shortened,
                "user",
                i,
                i,
                JSON.stringify({ text: `word ${i}` }),
            );
        await run(shortened);
        for (const [db, reader] of [
            [control, source],
            [target, offThread],
        ] as const) {
            clearSessionTracking(shortened);
            raw.prepare("DELETE FROM session_message WHERE session_id=? AND seq>4").run(shortened);
            for (let i = 5; i <= 8; i++)
                insert.run(
                    `${shortened}-${i}`,
                    shortened,
                    "user",
                    i,
                    i,
                    JSON.stringify({ text: `word ${i}` }),
                );
            markMessageIndexDirty(db, shortened, 1);
            const count = reader.getCountAfterRevision;
            scheduleReconciliation(db, shortened, {
                ...reader,
                getCountAfterRevision: (...args) => {
                    const result = count?.(...args) ?? 0;
                    raw.prepare("DELETE FROM session_message WHERE session_id=? AND seq>4").run(
                        shortened,
                    );
                    return result;
                },
            });
            await drain(queued);
        }
        expect(rows(target, shortened)).toEqual(rows(control, shortened));
        console.log(
            JSON.stringify({
                differential: {
                    clears,
                    dirtyFallbacks,
                    oldTextFallbacks,
                    rawFallbacks,
                    rawFallbackRows,
                    ...worker.stats(),
                },
            }),
        );
    } finally {
        schedule.mockRestore();
        for (let seed = 1; seed <= 4; seed++) clearSessionTracking(`diff-${seed}`);
        clearSessionTracking("cap-dirty");
        clearSessionTracking("cap-old");
        clearSessionTracking("cap-raw");
        clearSessionTracking("short-page");
        queued.length = 0;
        await worker.stop();
        raw.close();
        control.close();
        target.close();
        root.cleanup();
        _resetHarnessForTesting();
    }
}, 90_000);
