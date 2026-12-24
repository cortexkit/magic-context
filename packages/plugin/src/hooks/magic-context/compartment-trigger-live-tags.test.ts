import { expect, test } from "bun:test";
import { join } from "node:path";
import { runMigrations } from "../../features/magic-context/migrations";
import {
    getOrCreateSessionMeta,
    markProtectedTailPolicyV3Seeded,
} from "../../features/magic-context/storage";
import { initializeDatabase } from "../../features/magic-context/storage-db";
import { getTriggerTagTokenUpperBound } from "../../features/magic-context/storage-tags";
import { Database } from "../../shared/sqlite";
import { canCountFileReads, countPageReads } from "../../shared/sqlite-read-count-test-support";
import { createTestTempDir } from "../../shared/test-temp-dir";
import { checkCompartmentTrigger } from "./compartment-trigger";
import type { RawMessage } from "./read-session-raw";

const SESSION = "s";

/** `compacted` retired tags, then 200 tags of 10 tokens that are active or dropped. */
function fillStore(db: Database, compacted: number): void {
    initializeDatabase(db);
    runMigrations(db);
    getOrCreateSessionMeta(db, SESSION);
    markProtectedTailPolicyV3Seeded(db, SESSION, 1);
    const insert = db.prepare(
        `INSERT INTO tags(session_id, tag_number, message_id, type, status, byte_size, token_count, input_token_count, reasoning_token_count)
         VALUES (?, ?, ?, 'message', ?, 40, ?, 0, 0)`,
    );
    db.transaction(() => {
        for (let number = 1; number <= compacted; number++)
            insert.run(
                SESSION,
                number,
                `msg_${String(number).padStart(26, "0")}:p0`,
                "compacted",
                10,
            );
        for (let number = 1; number <= 200; number++)
            insert.run(
                SESSION,
                compacted + number,
                `live${number}:p0`,
                number % 2 ? "active" : "dropped",
                10,
            );
    })();
}

/** Run the historian check on an idle session with this one message in the request. */
function check(db: Database, message: RawMessage, triggerBudget: number): boolean {
    let inspected = false;
    const parts = message.parts;
    const observed = Object.defineProperty({ ...message }, "parts", {
        enumerable: true,
        get: () => {
            inspected = true;
            return parts;
        },
    });
    checkCompartmentTrigger(
        db,
        SESSION,
        getOrCreateSessionMeta(db, SESSION),
        { percentage: 25, inputTokens: 50_000 },
        25,
        65,
        triggerBudget,
        undefined,
        undefined,
        undefined,
        undefined,
        { messages: [observed], absoluteMessageCount: 1 },
    );
    return inspected;
}

const messageOf = (id: string): RawMessage => ({
    id,
    ordinal: 1,
    role: "user",
    parts: [{ type: "text", text: "hello" }],
});

test.skipIf(!canCountFileReads).each([
    [
        "the tag sum of the historian check",
        (db: Database) => {
            expect(getTriggerTagTokenUpperBound(db, SESSION)).toEqual({
                bound: 2_000,
                nullCount: 0,
            });
        },
    ],
    [
        "the whole historian check",
        (db: Database) => {
            check(db, messageOf("new"), 12_600);
        },
    ],
])(
    "compacted tags don't add page reads to %s",
    (_name, read) => {
        const { dir, cleanup } = createTestTempDir("trigger-tags-reads-");
        const measure = (compacted: number) => {
            const path = join(dir, `${compacted}.db`);
            const db = new Database(path);
            fillStore(db, compacted);
            db.close();
            return countPageReads(path, read).reads;
        };
        try {
            const few = measure(100);
            const many = measure(50_000);
            expect(many).toBeLessThan(few + 20);
        } finally {
            cleanup();
        }
    },
    120_000,
);

test("the check counts active and dropped tags, with and without the live-tag indexes", () => {
    const db = new Database(":memory:");
    try {
        fillStore(db, 100);
        const results = () => ({
            all: getTriggerTagTokenUpperBound(db, SESSION),
            fromFloor: getTriggerTagTokenUpperBound(db, SESSION, 201),
            // The check reads a message only when no active or dropped tag covers it.
            readsActive: check(db, messageOf("live1"), 12_600),
            readsDropped: check(db, messageOf("live2"), 12_600),
            readsUntagged: check(db, messageOf("new"), 12_600),
        });
        const expected = {
            all: { bound: 2_000, nullCount: 0 },
            fromFloor: { bound: 1_000, nullCount: 0 },
            readsActive: false,
            readsDropped: false,
            readsUntagged: true,
        };
        expect(results()).toEqual(expected);
        db.exec("DROP INDEX idx_tags_dropped_session_tag_number");
        expect(results()).toEqual(expected);
    } finally {
        db.close();
    }
});
