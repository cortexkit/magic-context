import { afterEach, beforeEach, describe, expect, test } from "bun:test";
import { rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { Database } from "../../../shared/sqlite";
import { createTestTempDirFromPath } from "../../../shared/test-temp-dir";
import { applyRetrospectiveLearnings } from "../dreamer/retrospective-learnings";
import { runMigrations } from "../migrations";
import { initializeDatabase } from "../storage-db";
import { beforeNextMemoryInsert } from "./memory-insert-race.test-support";
import { promoteSessionFactsDurable } from "./promotion";
import { archiveMemory, getMemoryById, getMemoryCount, insertMemory } from "./storage-memory";

const PROJECT = "git:insert-race";
const CATEGORY = "CONSTRAINTS" as const;
const CONTENT = "The provider limits bulk calls.";

let directory: string;
let db: Database;
let other: Database;

beforeEach(() => {
    directory = createTestTempDirFromPath(join(tmpdir(), "memory-insert-race-"));
    const path = join(directory, "context.db");
    db = new Database(path);
    initializeDatabase(db);
    runMigrations(db);
    other = new Database(path);
    initializeDatabase(other);
});

afterEach(() => {
    other.close();
    db.close();
    rmSync(directory, { recursive: true, force: true });
});

/** The other process stores the same memory first, and may have archived it already. */
function otherProcessStores(status: "active" | "archived") {
    let id = 0;
    const ran = beforeNextMemoryInsert(db, () => {
        id = insertMemory(other, {
            projectPath: PROJECT,
            category: CATEGORY,
            content: CONTENT,
        }).id;
        if (status === "archived") archiveMemory(other, id);
    });
    return {
        /** The only row is the other process's, seen twice, with its status unchanged. */
        expectSeenAgain: () => {
            expect(ran()).toBe(true);
            expect(getMemoryCount(db, PROJECT)).toBe(1);
            expect(getMemoryById(db, id)).toMatchObject({ seenCount: 2, status });
        },
    };
}

for (const status of ["active", "archived"] as const)
    describe(`another process stores the same memory (${status}) after the lookup`, () => {
        test("a promoted fact counts it as seen again and leaves its embedding to that process", () => {
            const race = otherProcessStores(status);
            const result = promoteSessionFactsDurable(db, "ses-1", PROJECT, [
                { category: CATEGORY, content: CONTENT },
                { category: CATEGORY, content: "A second fact." },
            ]);
            const second = db
                .prepare("SELECT id FROM memories WHERE content = 'A second fact.'")
                .get() as { id: number };
            expect(result).toEqual({
                newMemoryRefs: [{ memoryId: second.id, content: "A second fact." }],
                factsPromoted: 2,
            });
            db.prepare("DELETE FROM memories WHERE id = ?").run(second.id);
            race.expectSeenAgain();
        });

        test("a retrospective learning counts it as seen again and reports nothing written", () => {
            const race = otherProcessStores(status);
            const result = applyRetrospectiveLearnings({
                db,
                projectIdentity: PROJECT,
                sourceSessionId: "ses-1",
                learnings: [{ route: "memory", category: CATEGORY, content: CONTENT }],
                userMemoryCollectionEnabled: false,
            });
            expect(result).toMatchObject({ memoryWritten: 0, rejected: [] });
            race.expectSeenAgain();
        });
    });
