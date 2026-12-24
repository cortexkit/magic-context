import { join } from "node:path";
import {
    insertMemory,
    insertMemoryIdempotent,
} from "../features/magic-context/memory/storage-memory";
import { runMigrations } from "../features/magic-context/migrations";
import { initializeDatabase } from "../features/magic-context/storage-db";
import { createTagger } from "../features/magic-context/tagger";
import { Database, detectSqliteRuntime } from "./sqlite";

/**
 * Two connections on one store, as two processes have them. Each case commits
 * the second connection's row after the first has chosen its own and before
 * the first writes it, so the first always meets the UNIQUE index.
 */
export function runUniqueConstraintRaces(directory: string) {
    const path = join(directory, "context.db");
    const db = new Database(path);
    initializeDatabase(db);
    runMigrations(db);
    const other = new Database(path);
    initializeDatabase(other);
    try {
        const tagger = createTagger();
        const otherTagger = createTagger();
        tagger.initFromDb("s", db);
        otherTagger.initFromDb("s", other);
        const exec = db.exec.bind(db);
        let otherTag: number | undefined;
        db.exec = ((sql: string) => {
            if (sql === "BEGIN IMMEDIATE" && otherTag === undefined)
                otherTag = otherTagger.assignTag("s", "other:p0", "message", 1, other);
            return exec(sql);
        }) as typeof db.exec;
        const ownTag = tagger.assignTag("s", "own:p0", "message", 1, db);

        const memory = {
            projectPath: "/project",
            category: "CONSTRAINTS" as const,
            content: "One fact, learned twice.",
        };
        const first = insertMemory(other, memory);
        const second = insertMemoryIdempotent(db, memory);
        return {
            runtime: detectSqliteRuntime(),
            tags: db
                .prepare(
                    "SELECT message_id AS id, tag_number AS n FROM tags WHERE session_id = 's' ORDER BY tag_number",
                )
                .all(),
            returned: { otherTag, ownTag },
            memory: {
                sameRow: second.memory.id === first.id,
                inserted: second.inserted,
                seenCount: second.memory.seenCount,
            },
        };
    } finally {
        other.close();
        db.close();
    }
}
