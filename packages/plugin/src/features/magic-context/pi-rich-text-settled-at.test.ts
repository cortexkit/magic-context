import { afterEach, describe, expect, test } from "bun:test";
import { Database } from "../../shared/sqlite";
import { runMigrations } from "./migrations";
import {
    movePiRichTextRowsSettledAt,
    piRichTextRowsSettledAtKey,
    readPiRichTextRowsSettledAt,
    recordPiRichTextRowsSettledAt,
} from "./pi-rich-text-settled-at";
import { initializeDatabase } from "./storage-db";
import { getMergedReasoningStrippedIds } from "./storage-meta-persisted";
import { clearSession } from "./storage-meta-session";

let db: Database;
afterEach(() => db?.close());
function setup(): Database {
    db = new Database(":memory:");
    initializeDatabase(db);
    runMigrations(db);
    return db;
}

describe("the moment a Pi session's rich-text rows were first settled", () => {
    test("is written once and read by its exact key", () => {
        const db = setup();
        expect(readPiRichTextRowsSettledAt(db, "s1")).toBeUndefined();
        expect(recordPiRichTextRowsSettledAt(db, "s1", 1_000)).toBe(true);
        expect(recordPiRichTextRowsSettledAt(db, "s1", 2_000)).toBe(true);
        expect(readPiRichTextRowsSettledAt(db, "s1")).toBe(1_000);
        expect(readPiRichTextRowsSettledAt(db, "s2")).toBeUndefined();
        expect(
            db
                .prepare("SELECT value FROM schema_migrations_meta WHERE key = ?")
                .get(piRichTextRowsSettledAtKey("s1")),
        ).toEqual({ value: "1000" });
        // Never in the thinking-strip ledger.
        expect([...getMergedReasoningStrippedIds(db, "s1")]).toEqual([]);
    });

    test("a move replaces the stored moment, or writes one where none is stored", () => {
        const db = setup();
        expect(movePiRichTextRowsSettledAt(db, "s1", 3_000.7)).toBe(true);
        expect(readPiRichTextRowsSettledAt(db, "s1")).toBe(3_000);
        expect(recordPiRichTextRowsSettledAt(db, "s1", 1_000)).toBe(true);
        expect(readPiRichTextRowsSettledAt(db, "s1")).toBe(3_000);
        expect(movePiRichTextRowsSettledAt(db, "s1", 5_000)).toBe(true);
        expect(readPiRichTextRowsSettledAt(db, "s1")).toBe(5_000);
        expect(movePiRichTextRowsSettledAt(db, "s1", 0)).toBe(false);
        expect(readPiRichTextRowsSettledAt(db, "s1")).toBe(5_000);
        expect(readPiRichTextRowsSettledAt(db, "s2")).toBeUndefined();
    });

    test("a move is confirmed only when its own value reads back", () => {
        const db = setup();
        expect(movePiRichTextRowsSettledAt(db, "s1", 3_000)).toBe(true);
        // Another process writes its own moment right after this one's write.
        db.exec(
            `CREATE TRIGGER other_process AFTER UPDATE ON schema_migrations_meta WHEN NEW.key = '${piRichTextRowsSettledAtKey("s1")}' AND NEW.value = '5000' BEGIN UPDATE schema_migrations_meta SET value = '7000' WHERE key = NEW.key; END`,
        );
        expect(movePiRichTextRowsSettledAt(db, "s1", 5_000)).toBe(false);
        expect(readPiRichTextRowsSettledAt(db, "s1")).toBe(7_000);
    });

    test("an unreadable value counts as none", () => {
        const db = setup();
        db.prepare("INSERT INTO schema_migrations_meta (key, value) VALUES (?, 'x')").run(
            piRichTextRowsSettledAtKey("s1"),
        );
        expect(readPiRichTextRowsSettledAt(db, "s1")).toBeUndefined();
    });

    test("session deletion removes it, and only that session's", () => {
        const db = setup();
        recordPiRichTextRowsSettledAt(db, "s1", 1_000);
        recordPiRichTextRowsSettledAt(db, "s2", 2_000);
        clearSession(db, "s1");
        expect(readPiRichTextRowsSettledAt(db, "s1")).toBeUndefined();
        expect(readPiRichTextRowsSettledAt(db, "s2")).toBe(2_000);
    });
});
