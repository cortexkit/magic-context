import { afterEach, describe, expect, it, setSystemTime, spyOn } from "bun:test";
import { rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { Database, withSqliteBackgroundWriter } from "../../shared/sqlite";
import { createTestTempDirFromPath } from "../../shared/test-temp-dir";
import { closeDatabase, openDatabase } from "./storage-db";
import { getOrCreateSessionMeta } from "./storage-meta-session";
import { ensureSessionMetaRow } from "./storage-meta-shared";

const CLAIM_LIFETIME_MS = 10 * 60_000;
const roots: string[] = [];
function fixture() {
    const root = createTestTempDirFromPath(join(tmpdir(), "mc-read-admission-"));
    roots.push(root);
    const path = join(root, "context.db");
    const db = openDatabase(path);
    if (!db) throw new Error("fixture failed to open");
    db.exec("PRAGMA busy_timeout=5");
    return { db, path };
}
afterEach(() => {
    setSystemTime();
    closeDatabase();
    for (const root of roots.splice(0)) rmSync(root, { recursive: true, force: true });
});

describe("read-only hot context opens", () => {
    it("cached opens do not attempt a writer when no lease is stale", () => {
        const { db, path } = fixture();
        ensureSessionMetaRow(db, "fresh");
        // Late enough that the open handle is checked again.
        setSystemTime(Date.now() + CLAIM_LIFETIME_MS);
        db.prepare(
            "UPDATE session_meta SET channel2_nudge_state = 'claimed', channel2_nudge_claimed_at = ? WHERE session_id = 'fresh'",
        ).run(Date.now());
        // Open the sibling before spying: opening can fail, and a failure
        // must not leave the exec spy installed for the following tests.
        const sibling = new Database(path);
        const exec = spyOn(db, "exec");
        try {
            sibling.exec("BEGIN IMMEDIATE");
            expect(withSqliteBackgroundWriter(() => openDatabase(path))).toBe(db);
            expect(withSqliteBackgroundWriter(() => openDatabase(path))).toBe(db);
            // Every autocommit writer in this scope changes busy_timeout before
            // admission, even a cached statement whose BUSY error is swallowed.
            expect(
                exec.mock.calls.filter(([sql]) => sql.startsWith("PRAGMA busy_timeout=")),
            ).toHaveLength(0);
            expect(
                db
                    .prepare(
                        "SELECT channel2_nudge_state FROM session_meta WHERE session_id = 'fresh'",
                    )
                    .get(),
            ).toEqual({ channel2_nudge_state: "claimed" });
        } finally {
            exec.mockRestore();
            sibling.exec("ROLLBACK");
            sibling.close();
        }
    });

    it("existing metadata reads do not attempt INSERT OR IGNORE admission", () => {
        const { db, path } = fixture();
        ensureSessionMetaRow(db, "existing", true);
        const sibling = new Database(path);
        const prepare = spyOn(db, "prepare");
        try {
            sibling.exec("BEGIN IMMEDIATE");
            ensureSessionMetaRow(db, "existing", false);
            expect(getOrCreateSessionMeta(db, "existing").isSubagent).toBe(true);
            expect(
                prepare.mock.calls.filter(([sql]) =>
                    sql.startsWith("INSERT OR IGNORE INTO session_meta"),
                ),
            ).toHaveLength(0);
        } finally {
            prepare.mockRestore();
            sibling.exec("ROLLBACK");
            sibling.close();
        }
    });

    it("cached opens heal legacy and expired claims while preserving fresh claims", () => {
        const { db, path } = fixture();
        for (const id of ["legacy", "expired", "fresh"]) ensureSessionMetaRow(db, id);
        setSystemTime(Date.now() + CLAIM_LIFETIME_MS);
        const update = db.prepare(
            "UPDATE session_meta SET channel2_nudge_state = 'claimed', channel2_nudge_claimed_at = ?, channel2_nudge_claim_token = ? WHERE session_id = ?",
        );
        update.run(0, "old", "legacy");
        update.run(Date.now() - 11 * 60_000, "old", "expired");
        update.run(Date.now(), "live", "fresh");
        openDatabase(path);
        expect(
            db
                .prepare(
                    "SELECT session_id, channel2_nudge_state, channel2_nudge_claim_token FROM session_meta ORDER BY session_id",
                )
                .all(),
        ).toEqual([
            { session_id: "expired", channel2_nudge_state: "", channel2_nudge_claim_token: "" },
            {
                session_id: "fresh",
                channel2_nudge_state: "claimed",
                channel2_nudge_claim_token: "live",
            },
            { session_id: "legacy", channel2_nudge_state: "", channel2_nudge_claim_token: "" },
        ]);
    });

    it("an open handle is checked once per claim lifetime, and again when the clock went back", () => {
        const { db, path } = fixture();
        ensureSessionMetaRow(db, "wedged");
        const start = Date.now();
        const wedge = db.prepare(
            "UPDATE session_meta SET channel2_nudge_state = 'claimed', channel2_nudge_claimed_at = 0 WHERE session_id = 'wedged'",
        );
        const state = db.prepare(
            "SELECT channel2_nudge_state AS state FROM session_meta WHERE session_id = 'wedged'",
        );
        const afterOpenAt = (time: number) => {
            wedge.run();
            setSystemTime(time);
            openDatabase(path);
            return (state.get() as { state: string }).state;
        };
        expect(afterOpenAt(start + 1000)).toBe("claimed");
        expect(afterOpenAt(start + CLAIM_LIFETIME_MS - 1000)).toBe("claimed");
        expect(afterOpenAt(start + CLAIM_LIFETIME_MS + 1000)).toBe("");
        // That check starts the next lifetime.
        expect(afterOpenAt(start + CLAIM_LIFETIME_MS + 2000)).toBe("claimed");
        expect(afterOpenAt(start - 60_000)).toBe("");
    });

    it("ensuring a missing row keeps defaults and does not replace an existing row", () => {
        const { db } = fixture();
        ensureSessionMetaRow(db, "new", true);
        db.prepare(
            "UPDATE session_meta SET counter = 71, last_nudge_tokens = 99 WHERE session_id = 'new'",
        ).run();
        ensureSessionMetaRow(db, "new", false);
        const meta = getOrCreateSessionMeta(db, "new");
        expect(meta.isSubagent).toBe(true);
        expect(meta.counter).toBe(71);
        expect(meta.lastNudgeTokens).toBe(99);
    });
});
