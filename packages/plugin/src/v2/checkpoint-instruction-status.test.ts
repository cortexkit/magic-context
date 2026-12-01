import { expect, test } from "bun:test";
import { openTestDb } from "../shared/test-db";
import {
    readCheckpointInstructionEstimate,
    scanCheckpointInstructionEstimates,
} from "./checkpoint-instruction-status";

const update = (text: string) =>
    JSON.stringify({
        text,
        metadata: { notice: "instructions", instructionSources: ["core/instructions"] },
    });
const cut = (status: string) => JSON.stringify({ status });

test("the instruction estimate starts after the newest completed checkpoint and counts only marked updates", () => {
    const db = openTestDb(":memory:");
    try {
        db.exec(
            `CREATE TABLE session_message (session_id TEXT, seq INTEGER, type TEXT, data TEXT)`,
        );
        const put = db.prepare("INSERT INTO session_message VALUES (?, ?, ?, ?)");
        put.run("s", 1, "system", update("stale project instructions"));
        put.run("s", 2, "compaction", cut("completed"));
        put.run("s", 3, "system", update("hello"));
        put.run("s", 4, "system", JSON.stringify({ text: "not marked" }));
        put.run("s", 5, "compaction", cut("failed"));
        put.run("s", 6, "system", update("world"));
        put.run("s", 7, "compaction", cut("running"));
        put.run("another", 1, "system", update("different session"));
        expect(readCheckpointInstructionEstimate(db, "s")).toEqual({ rows: 2, tokens: 2 });
        expect(readCheckpointInstructionEstimate(db, "no rows")).toEqual({ rows: 0, tokens: 0 });
    } finally {
        db.close();
    }
});

test("the doctor estimate scans many sessions, skips unreadable ones, and keeps only the ten largest above 20,000 tokens", () => {
    const db = openTestDb(":memory:");
    try {
        db.exec(`CREATE TABLE session_message (session_id TEXT, seq INTEGER, type TEXT, data TEXT);
                 CREATE INDEX session_message_seq ON session_message(session_id, seq);
                 CREATE TABLE session_v2 (id TEXT PRIMARY KEY, title TEXT);`);
        const put = db.prepare("INSERT INTO session_message VALUES (?, ?, ?, ?)");
        const name = db.prepare("INSERT INTO session_v2 VALUES (?, ?)");
        put.run("at-threshold", 1, "system", update(`${"hello ".repeat(19_999)}hello`));
        expect(scanCheckpointInstructionEstimates(db).sessions).toEqual([]);
        for (let n = 0; n < 30_000; n++) {
            const id = `short-${n}`;
            put.run(id, 1, "user", '{"text":"ordinary user history"}');
            put.run(id, 2, "system", update("small instruction"));
        }
        for (let n = 0; n < 12; n++) {
            const id = `large-${n}`;
            put.run(id, 1, "system", update("hello ".repeat(20_001 + n)));
            name.run(id, `Title ${n}`);
        }
        put.run("unreadable", 1, "system", "not JSON");
        put.run("before-cut", 1, "system", update("hello ".repeat(30_000)));
        put.run("before-cut", 2, "compaction", cut("completed"));
        const start = performance.now();
        const report = scanCheckpointInstructionEstimates(db);
        console.log(
            `checkpoint instruction estimate: 30,015 sessions in ${(performance.now() - start).toFixed(1)} ms`,
        );
        expect(report.skipped).toBe(1);
        expect(report.sessions.map(({ id }) => id)).toEqual(
            Array.from({ length: 10 }, (_, n) => `large-${11 - n}`),
        );
        expect(report.sessions[0]).toMatchObject({ title: "Title 11", rows: 1 });
        expect(report.sessions.at(-1)!.tokens).toBeGreaterThan(20_000);
    } finally {
        db.close();
    }
});
