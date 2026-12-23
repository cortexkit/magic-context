import { expect, spyOn, test } from "bun:test";
import { join } from "node:path";
import { Database } from "../shared/sqlite";
import { canCountFileReads, countPageReads } from "../shared/sqlite-read-count-test-support";
import { createTestTempDir } from "../shared/test-temp-dir";
import { USER_ACTIVITY_ROW_LIMIT, V2StoreReader } from "./store-reader";

// Every OpenCode 2 release this plugin supports creates these four indexes.
const HOST_SCHEMA = `CREATE TABLE session_v2 (id text PRIMARY KEY, parent_id text, metadata text);
CREATE TABLE session_message (
    id text PRIMARY KEY, session_id text NOT NULL, type text NOT NULL, seq integer NOT NULL,
    time_created integer NOT NULL, time_updated integer NOT NULL, data text NOT NULL);
CREATE UNIQUE INDEX session_message_session_seq_idx ON session_message (session_id, seq);
CREATE INDEX session_message_session_time_created_id_idx ON session_message (session_id, time_created, id);
CREATE INDEX session_message_session_type_seq_idx ON session_message (session_id, type, seq);
CREATE INDEX session_message_time_created_idx ON session_message (time_created);`;

type Row = { type: "user" | "assistant" | "idle"; time: number };

function withStore(sessions: Record<string, Row[]>, run: (path: string) => void, data = "{}") {
    const { dir, cleanup } = createTestTempDir("v2-activity-");
    const path = join(dir, "opencode.db");
    try {
        const db = new Database(path);
        db.exec(HOST_SCHEMA);
        const session = db.prepare("INSERT INTO session_v2 VALUES (?, NULL, NULL)");
        const message = db.prepare("INSERT INTO session_message VALUES (?, ?, ?, ?, ?, ?, ?)");
        db.transaction(() => {
            for (const [id, rows] of Object.entries(sessions)) {
                session.run(id);
                rows.forEach((row, seq) => {
                    message.run(`${id}-${seq}`, id, row.type, seq, row.time, row.time, data);
                });
            }
        })();
        db.close();
        run(path);
    } finally {
        cleanup();
    }
}

function activity(path: string, ids: string[]): Map<string, number> {
    const reader = new V2StoreReader(path);
    try {
        return reader.rootSessionActivity(ids);
    } finally {
        reader.close();
    }
}

/** `turns` user messages, two assistant rows after each, then `tail` assistant rows. */
function session(turns: number, tail: number): Row[] {
    const types: Row["type"][] = [];
    for (let turn = 0; turn < turns; turn++) types.push("user", "assistant", "assistant");
    for (let row = 0; row < tail; row++) types.push("assistant");
    return types.map((type, index) => ({ type, time: 1000 + index }));
}

const newestUserTime = (rows: Row[]) =>
    Math.max(...rows.filter((row) => row.type === "user").map((row) => row.time));

test("the last user activity is read through the host's time and type indexes", () => {
    withStore({ s: session(20, 40) }, (path) => {
        const reader = new V2StoreReader(path);
        const prepare = spyOn(reader as unknown as { prepare(sql: string): unknown }, "prepare");
        reader.rootSessionActivity(["s"]);
        const sql = prepare.mock.calls[0]?.[0] ?? "";
        reader.close();
        const db = new Database(path);
        const plan = (
            db.prepare(`EXPLAIN QUERY PLAN ${sql}`).all("s") as Array<{ detail: string }>
        ).map((row) => row.detail);
        db.close();
        expect(plan.filter((step) => step.includes(" session_message "))).toEqual([
            "SEARCH session_message USING INDEX session_message_session_time_created_id_idx (session_id=?)",
            "SEARCH session_message USING INDEX session_message_session_type_seq_idx (session_id=? AND type=?)",
        ]);
        expect(plan.join("\n")).not.toContain("TEMP B-TREE");
    });
});

test.skipIf(!canCountFileReads)(
    "assistant rows after the last user message don't add page reads",
    () => {
        const measure = (tail: number, ids: string[]) => {
            let reads = 0;
            withStore(
                Object.fromEntries(ids.map((id) => [id, session(20, tail)])),
                (path) => {
                    const sql = (() => {
                        const reader = new V2StoreReader(path);
                        const prepare = spyOn(
                            reader as unknown as { prepare(sql: string): unknown },
                            "prepare",
                        );
                        reader.rootSessionActivity(ids);
                        reader.close();
                        return prepare.mock.calls[0]?.[0] ?? "";
                    })();
                    reads = countPageReads(path, (db) => db.prepare(sql).all(...ids)).reads;
                },
                // About one row per page, as in a real store.
                JSON.stringify({ text: "x".repeat(3000) }),
            );
            return reads;
        };
        const short = measure(100, ["s"]);
        const long = measure(50_000, ["s"]);
        // Two bounded reads plus the levels of three index trees.
        expect(short).toBeLessThan(2 * USER_ACTIVITY_ROW_LIMIT + 20);
        expect(long).toBeLessThan(short + 10);
        // The retrospective task asks for up to 500 sessions at once.
        const ids = Array.from({ length: 40 }, (_, index) => `s${index}`);
        const shortPage = measure(100, ids);
        const longPage = measure(1000, ids);
        expect(longPage).toBeLessThan(shortPage * 1.3);
        expect(shortPage).toBeLessThan(ids.length * (2 * USER_ACTIVITY_ROW_LIMIT + 10));
    },
    120_000,
);

test("a session whose rows are in the order of time gets its newest user message", () => {
    const sessions: Record<string, Row[]> = {};
    const limit = USER_ACTIVITY_ROW_LIMIT;
    for (const turns of [1, 2, limit - 1, limit, limit + 1, 40])
        for (const tail of [0, 1, limit - 3, limit - 2, limit - 1, limit, 60])
            sessions[`t${turns}-${tail}`] = session(turns, tail);
    withStore({ ...sessions, silent: [{ type: "assistant", time: 5 }], empty: [] }, (path) => {
        const found = activity(path, [...Object.keys(sessions), "silent", "empty", "unknown"]);
        for (const [id, rows] of Object.entries(sessions))
            expect([id, found.get(id)]).toEqual([id, newestUserTime(rows)]);
        expect(found.size).toBe(Object.keys(sessions).length);
    });
});

test("rows out of time order keep the newest user time unless it is far back on both paths", () => {
    // The system clock ran a day ahead and was then set back: the newest rows by
    // time lie before the newest rows by sequence.
    const ahead = 86_400_000;
    const clockSetBack = (assistantRows: number, laterTurns: number): Row[] => [
        ...session(3, 0),
        { type: "user", time: ahead },
        ...Array.from({ length: assistantRows }, (_, index) => ({
            type: "assistant" as const,
            time: ahead + 1 + index,
        })),
        ...session(laterTurns, 0).map((row) => ({ ...row, time: row.time + 5000 })),
    ];
    const limit = USER_ACTIVITY_ROW_LIMIT;
    withStore(
        {
            byTime: clockSetBack(limit - 1, 60),
            bySequence: clockSetBack(200, limit - 1),
            farOnBoth: clockSetBack(limit, limit),
        },
        (path) => {
            const found = activity(path, ["byTime", "bySequence", "farOnBoth"]);
            expect(found.get("byTime")).toBe(ahead);
            expect(found.get("bySequence")).toBe(ahead);
            // The accepted limit: the answer is the newest user message of the
            // corrected clock, not the one with the time that never was.
            expect(found.get("farOnBoth")).toBe(6000 + (limit - 1) * 3);
        },
    );
});
