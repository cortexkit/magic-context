import { expect, test } from "bun:test";
import { statSync } from "node:fs";
import { join } from "node:path";
import { Database } from "../../shared/sqlite";
import { createTestTempDir } from "../../shared/test-temp-dir";
import { seedSessionMeta } from "./__tests__/session-meta-fixture";
import { runMigrations } from "./migrations";
import {
    getPersistedSchemaVersion,
    initializeDatabase,
    LATEST_SUPPORTED_VERSION,
} from "./storage-db";
import { appendAutoSearchHintDecision, getAutoSearchHintDecisions } from "./storage-meta-persisted";

test("an in-step hint write on a 40,000-entry reasoning ledger adds at most four WAL pages", () => {
    const { dir, cleanup } = createTestTempDir("mc-hint-wal-");
    const path = join(dir, "context.db");
    const db = new Database(path);
    try {
        db.exec("PRAGMA page_size=4096");
        initializeDatabase(db);
        runMigrations(db);
        db.exec("PRAGMA wal_autocheckpoint=0");
        const schema = getPersistedSchemaVersion(db);
        const version = db.prepare("SELECT sqlite_version() AS version").get() as {
            version: string;
        };
        console.log({ schema, sqlite: version.version });
        expect(schema).toBe(LATEST_SUPPORTED_VERSION);

        const assistants = Array.from(
            { length: 32_000 },
            (_, i) => `msg_${i.toString(36).padStart(37, "0")}`,
        );
        const frozen = assistants.slice(0, 8_000).map((id) => {
            const part = id.replace("msg_", "prt_");
            return `__merged_reasoning_parts_v1__:${JSON.stringify([id, [part]])}`;
        });
        const session = "synthetic-session";
        seedSessionMeta(db, {
            session_id: session,
            cached_m0_bytes: Buffer.alloc(150_000, 0x61),
            merged_reasoning_stripped_ids: JSON.stringify([...assistants, ...frozen]),
        });

        const first = { messageId: "prompt-1", decision: "hint", text: "résumé" } as const;
        const second = { messageId: "prompt-2", decision: "no-hint", reason: "empty" } as const;
        expect(appendAutoSearchHintDecision(db, session, first).ok).toBe(true);
        db.exec("PRAGMA wal_checkpoint(TRUNCATE)");
        expect(statSync(`${path}-wal`).size).toBe(0);
        expect(appendAutoSearchHintDecision(db, session, second).ok).toBe(true);
        expect(getAutoSearchHintDecisions(db, session)).toEqual([first, second]);

        const walBytes = statSync(`${path}-wal`).size;
        console.log({ walBytes });
        expect(walBytes).toBeGreaterThan(0);
        expect(walBytes).toBeLessThanOrEqual(32 + 4 * (4096 + 24));
    } finally {
        db.close();
        cleanup();
    }
});
