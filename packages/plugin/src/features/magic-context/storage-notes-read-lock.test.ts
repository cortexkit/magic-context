/// <reference types="bun-types" />

import { afterEach, describe, expect, it } from "bun:test";
import { rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { Database } from "../../shared/sqlite";
import { observeSqliteBusy } from "../../shared/sqlite-busy-test-support";
import { closeQuietly } from "../../shared/sqlite-helpers";
import { startGatedSqliteWriteLocker } from "../../shared/sqlite-write-locker-test-support";
import { createTestTempDirFromPath } from "../../shared/test-temp-dir";
import { runMigrations } from "./migrations";
import { initializeDatabase } from "./storage-db";
import { addNote, getNoteByIdInScope, getNotes, getSessionNotes } from "./storage-notes";

const SESSION = "ses_notes";
const cleanups: Array<() => void> = [];

afterEach(() => {
    for (const cleanup of cleanups.splice(0).reverse()) cleanup();
});

async function withHeldNoteWriter(
    parkFirstNote: boolean,
    run: (
        reader: Database,
        probe: ReturnType<typeof observeSqliteBusy>,
        release: () => Promise<void>,
    ) => Promise<void>,
) {
    const dir = createTestTempDirFromPath(join(tmpdir(), "notes-read-lock-"));
    cleanups.push(() => rmSync(dir, { recursive: true, force: true }));
    const path = join(dir, "context.db");
    const probe = observeSqliteBusy(
        (sql, method) =>
            (method === "run" && sql.startsWith("UPDATE notes SET status = 'active'")) ||
            (method === "exec" && sql === "BEGIN IMMEDIATE"),
    );
    cleanups.push(probe.restore);
    const reader = new Database(path);
    cleanups.push(() => closeQuietly(reader));
    initializeDatabase(reader);
    runMigrations(reader);
    addNote(reader, "session", { sessionId: SESSION, content: "remember this" });
    if (parkFirstNote) {
        reader
            .prepare(
                "UPDATE notes SET status = 'pending', surface_condition = 'orphan' WHERE id = 1",
            )
            .run();
    }
    probe.timeouts.length = 0;
    const locker = await startGatedSqliteWriteLocker(path);
    const release = async () => {
        locker.release();
        expect(await locker.exited).toBe(0);
    };
    try {
        await run(reader, probe, release);
    } finally {
        locker.release();
        await locker.exited;
    }
}

describe("note reads", () => {
    it("read notes while another connection holds the write lock", async () => {
        await withHeldNoteWriter(false, async (reader, { timeouts }, release) => {
            // A write from this connection really would be refused. Neither
            // read should try to heal a note that is already active.
            expect(() => reader.exec("BEGIN IMMEDIATE")).toThrow(
                expect.objectContaining({ code: "SQLITE_BUSY" }),
            );
            timeouts.length = 0;
            expect(getSessionNotes(reader, SESSION).map((note) => note.content)).toEqual([
                "remember this",
            ]);
            expect(
                getNoteByIdInScope(reader, 1, { sessionId: SESSION, projectPath: "/project" })
                    ?.content,
            ).toBe("remember this");
            expect(timeouts).toEqual([]);
            await release();
            expect(() => reader.exec("BEGIN IMMEDIATE; ROLLBACK")).not.toThrow();
        });
    });

    it("read a parked note while another connection holds the write lock", async () => {
        await withHeldNoteWriter(true, async (reader, { timeouts, errors }, release) => {
            reader.exec("PRAGMA busy_timeout=5000");
            const notes = () =>
                getNotes(reader, { sessionId: SESSION }).map((note) => [note.content, note.status]);

            // The heal meets BUSY but must not hide the still-pending note.
            expect(notes()).toEqual([["remember this", "pending"]]);
            expect(timeouts).toEqual([5000]);
            expect(errors).toEqual([expect.objectContaining({ code: "SQLITE_BUSY" })]);
            await release();
            expect(notes()).toEqual([["remember this", "active"]]);
            expect(timeouts).toEqual([5000, 5000]);
        });
    });

    it("still heal a session note an older build parked as pending", () => {
        const dir = createTestTempDirFromPath(join(tmpdir(), "notes-heal-"));
        cleanups.push(() => rmSync(dir, { recursive: true, force: true }));
        const db = new Database(join(dir, "context.db"));
        cleanups.push(() => closeQuietly(db));
        initializeDatabase(db);
        runMigrations(db);
        const note = addNote(db, "session", { sessionId: SESSION, content: "parked" });
        db.prepare(
            "UPDATE notes SET status = 'pending', surface_condition = 'orphan' WHERE id = ?",
        ).run(note.id);

        const [healed] = getNotes(db, { sessionId: SESSION });

        expect(healed?.status).toBe("active");
        expect(healed?.surfaceCondition).toBeNull();
    });
});
