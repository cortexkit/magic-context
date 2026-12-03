import { expect, it, spyOn } from "bun:test";
import { join } from "node:path";
import { Database } from "../../shared/sqlite";
import { createTestTempDir } from "../../shared/test-temp-dir";
import { appendCompartments, replaceAllCompartments } from "./compartment-storage";
import { claimHistoryGapCheck, readHistoryGapMark } from "./history-gap-recovery";
import { sessionDecisionCalibration } from "./session-decision-calibration";
import { initializeDatabase } from "./storage-db";
import { getOrCreateSessionMeta } from "./storage-meta";

const sessionId = "calibration-publication-interleave";
const row = (sequence: number, start: number, end: number) => ({
    sequence,
    startMessage: start,
    endMessage: end,
    startMessageId: `m${start}`,
    endMessageId: `m${end}`,
    title: `Coverage ${start}-${end}`,
    content: "Earlier history",
});

function withDatabasePair(run: (db: Database, sibling: Database) => void) {
    const { dir, cleanup } = createTestTempDir("calibration-gap-race");
    const db = new Database(join(dir, "context.db"));
    const sibling = new Database(join(dir, "context.db"));
    try {
        db.exec("PRAGMA journal_mode = WAL");
        db.exec("PRAGMA busy_timeout = 0");
        sibling.exec("PRAGMA busy_timeout = 0");
        initializeDatabase(db);
        getOrCreateSessionMeta(db, sessionId);
        appendCompartments(db, sessionId, [row(0, 1, 2), row(1, 3, 8)]);
        run(db, sibling);
    } finally {
        sibling.close();
        db.close();
        cleanup();
    }
}

function adoptWithSiblingCommit(db: Database, run: () => void) {
    const prepare = db.prepare.bind(db);
    let didInterleave = false;
    const observer = spyOn(db, "prepare").mockImplementation((sql: string) => {
        const statement = prepare(sql);
        if (sql.startsWith("SELECT COALESCE(NULLIF(cached_m0_model_key")) {
            const read = statement.get.bind(statement);
            spyOn(statement, "get").mockImplementation((...params: unknown[]) => {
                const snapshot = read(...params);
                // The other writer commits after calibration took its snapshot.
                if (!didInterleave) {
                    didInterleave = true;
                    run();
                }
                return snapshot;
            });
        }
        return statement;
    });
    try {
        sessionDecisionCalibration(db, sessionId, {
            bustPermitted: true,
            modelKey: "openai/test-calibration",
        });
        expect(didInterleave).toBe(true);
    } finally {
        observer.mockRestore();
    }
}

it("calibration adoption preserves a gap marked after it reads the session", () => {
    withDatabasePair((db, sibling) => {
        expect(readHistoryGapMark(db, sessionId)).toBeNull();
        adoptWithSiblingCommit(db, () => {
            replaceAllCompartments(sibling, sessionId, [row(0, 1, 2)]);
            expect(readHistoryGapMark(sibling, sessionId)?.endOrdinal).toBe(2);
        });
        expect(readHistoryGapMark(db, sessionId)?.endOrdinal).toBe(2);
    });
});

it("calibration adoption cannot revive a gap cleared by a sibling publication", () => {
    for (const alreadyInspected of [false, true]) {
        withDatabasePair((db, sibling) => {
            replaceAllCompartments(db, sessionId, [row(0, 1, 2)]);
            const mark = readHistoryGapMark(db, sessionId);
            if (!mark) throw new Error("Expected the shrink to set a mark");
            if (alreadyInspected)
                expect(claimHistoryGapCheck(db, sessionId, mark, Date.now(), 80)).toBe(true);
            adoptWithSiblingCommit(db, () => {
                appendCompartments(sibling, sessionId, [row(1, 3, 5)]);
                expect(readHistoryGapMark(sibling, sessionId)).toBeNull();
            });
            expect(readHistoryGapMark(db, sessionId)).toBeNull();
        });
    }
});

it("unchanged legacy JSON keeps the calibration writer's exact serialized form", () => {
    withDatabasePair((db) => {
        const legacy =
            '{ "unrelated": {"text":"\\u0061", "ratio":1.00}, "magicContextTokenizerCalibration": {"hygieneUnitsVersion":2} }';
        db.prepare("UPDATE session_meta SET deferred_execute_state = ? WHERE session_id = ?").run(
            legacy,
            sessionId,
        );
        const adopted = sessionDecisionCalibration(db, sessionId, {
            bustPermitted: true,
            modelKey: "openai/test-calibration",
        });
        const expected = JSON.stringify({
            unrelated: { text: "a", ratio: 1 },
            magicContextTokenizerCalibration: {
                active: {
                    revision: adopted.revision,
                    providerId: "openai",
                    modelId: "test-calibration",
                    systemRatio: adopted.systemRatio,
                    toolsRatio: adopted.toolsRatio,
                    proseRatio: adopted.proseRatio,
                    source: adopted.source,
                },
                hygieneUnitsVersion: 2,
            },
        });
        expect(
            db
                .prepare(
                    "SELECT deferred_execute_state AS state FROM session_meta WHERE session_id = ?",
                )
                .get(sessionId)?.state,
        ).toBe(expected);
    });
});

it("stores calibration even when SQLite cannot patch a deeply nested legacy field", () => {
    withDatabasePair((db) => {
        const deep = `${"[".repeat(1100)}1${"]".repeat(1100)}`;
        db.prepare("UPDATE session_meta SET deferred_execute_state = ? WHERE session_id = ?").run(
            `{"deep":${deep},"unrelated":"keep"}`,
            sessionId,
        );
        const adopted = sessionDecisionCalibration(db, sessionId, {
            bustPermitted: true,
            modelKey: "openai/test-calibration",
        });
        const stored = db
            .prepare(
                "SELECT deferred_execute_state AS state FROM session_meta WHERE session_id = ?",
            )
            .get(sessionId)?.state as string;
        expect(stored).toStartWith(
            `{"deep":${deep},"unrelated":"keep","magicContextTokenizerCalibration":`,
        );
        expect(JSON.parse(stored).magicContextTokenizerCalibration.active.revision).toBe(
            adopted.revision,
        );
    });
});

it("preserves a deeply nested namespace added after the calibration read", () => {
    withDatabasePair((db, sibling) => {
        const deep = `${"[".repeat(1100)}1${"]".repeat(1100)}`;
        adoptWithSiblingCommit(db, () => {
            sibling
                .prepare("UPDATE session_meta SET deferred_execute_state = ? WHERE session_id = ?")
                .run(`{"deep":${deep}}`, sessionId);
        });
        const stored = db
            .prepare(
                "SELECT deferred_execute_state AS state FROM session_meta WHERE session_id = ?",
            )
            .get(sessionId)?.state as string;
        expect(stored).toStartWith(`{"deep":${deep},"magicContextTokenizerCalibration":`);
    });
});
