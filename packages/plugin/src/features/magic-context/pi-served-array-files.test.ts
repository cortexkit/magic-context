import { afterEach, describe, expect, spyOn, test } from "bun:test";
import { existsSync, mkdirSync, symlinkSync, utimesSync, writeFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { getMagicContextStorageDir } from "../../shared/data-path";
import { Database } from "../../shared/sqlite";
import { createTestTempDir } from "../../shared/test-temp-dir";
import { runMigrations } from "./migrations";
import {
    getPiServedArrayBodiesFilePath,
    getPiServedArrayDigestsFilePath,
    getPiServedTagNumbersFilePath,
    PI_SERVED_ARRAY_RETENTION_MS,
    registerPiServedSessionRemovalHook,
    removePiServedArrayFiles,
    resetPiServedArraySweepThrottleForTests,
    sweepPiServedArrayFiles,
} from "./pi-served-array-files";
import { initializeDatabase } from "./storage-db";
import { clearSession } from "./storage-meta-session";
import { deleteSessionScopedRows } from "./storage-session-tables";

function writeFileWithParent(filePath: string, content: string): void {
    mkdirSync(dirname(filePath), { recursive: true });
    writeFileSync(filePath, content, { mode: 0o600 });
}

function createAllThreePiServedFiles(
    sessionId: string,
    storageDir: string,
): {
    digest: string;
    body: string;
    tagNumbers: string;
} {
    const digest = getPiServedArrayDigestsFilePath(sessionId, storageDir);
    const body = getPiServedArrayBodiesFilePath(sessionId, storageDir);
    const tagNumbers = getPiServedTagNumbersFilePath(sessionId, storageDir);
    writeFileWithParent(digest, '{"version":1}\n');
    writeFileWithParent(body, '{"version":1}\n');
    writeFileWithParent(tagNumbers, '{"version":1}\n');
    return { digest, body, tagNumbers };
}

function insertLkgSlot(db: Database, sessionId: string, capturedAt: number): void {
    db.prepare(
        `INSERT INTO lkg_slots (
            session_id, json_prefix_chars, json_prefix_chunks, json_prefix_hash,
            input_id_seq, input_content_digests, last_input_message_id, captured_at
        ) VALUES (?, 2, 0, 'hash', '[]', '[]', 'm-1', ?)`,
    ).run(sessionId, capturedAt);
}

function insertSessionRow(db: Database, sessionId: string, harness = "pi"): void {
    db.prepare(
        `INSERT INTO session_projects (session_id, project_path, harness, updated_at)
         VALUES (?, '/tmp/project', ?, ?)`,
    ).run(sessionId, harness, Date.now());
}

async function withStorageFixture(
    run: (ctx: { db: Database; storageDir: string }) => void | Promise<void>,
): Promise<void> {
    const tmp = createTestTempDir("pi-served-array-files-");
    const prevStorage = process.env.MAGIC_CONTEXT_STORAGE_DIR;
    const prevXdg = process.env.XDG_DATA_HOME;
    const storageDir = join(tmp.dir, "storage");
    mkdirSync(storageDir, { recursive: true, mode: 0o700 });
    process.env.MAGIC_CONTEXT_STORAGE_DIR = storageDir;
    process.env.XDG_DATA_HOME = tmp.dir;
    const resolvedStorageDir = getMagicContextStorageDir();
    mkdirSync(resolvedStorageDir, { recursive: true, mode: 0o700 });
    const db = new Database(join(resolvedStorageDir, "context.db"));
    initializeDatabase(db);
    runMigrations(db);
    resetPiServedArraySweepThrottleForTests();
    try {
        await run({ db, storageDir: resolvedStorageDir });
    } finally {
        resetPiServedArraySweepThrottleForTests();
        db.close();
        if (prevStorage === undefined) delete process.env.MAGIC_CONTEXT_STORAGE_DIR;
        else process.env.MAGIC_CONTEXT_STORAGE_DIR = prevStorage;
        if (prevXdg === undefined) delete process.env.XDG_DATA_HOME;
        else process.env.XDG_DATA_HOME = prevXdg;
        tmp.cleanup();
    }
}

afterEach(() => {
    resetPiServedArraySweepThrottleForTests();
});

describe("Pi served-array file retention (#1148)", () => {
    test("clearSession removes a session's files across all three pi-served-* directories", async () => {
        await withStorageFixture(({ db, storageDir }) => {
            const victim = createAllThreePiServedFiles("ses-clear-victim", storageDir);
            const survivor = createAllThreePiServedFiles("ses-clear-survivor", storageDir);
            insertSessionRow(db, "ses-clear-victim", "pi");
            insertSessionRow(db, "ses-clear-survivor", "pi");

            const removedByHook: string[] = [];
            const unregister = registerPiServedSessionRemovalHook((id) => {
                removedByHook.push(id);
            });
            try {
                clearSession(db, "ses-clear-victim", false, true);
            } finally {
                unregister();
            }

            expect(removedByHook).toEqual(["ses-clear-victim"]);
            expect(existsSync(victim.digest)).toBe(false);
            expect(existsSync(victim.body)).toBe(false);
            expect(existsSync(victim.tagNumbers)).toBe(false);
            expect(existsSync(survivor.digest)).toBe(true);
            expect(existsSync(survivor.body)).toBe(true);
            expect(existsSync(survivor.tagNumbers)).toBe(true);
        });
    });

    test("clearSession preserves pi-served-tag-numbers on recoverable reset (permanentlyDeleted=false) and removes all three on permanent deletion", async () => {
        await withStorageFixture(({ db, storageDir }) => {
            const resetFiles = createAllThreePiServedFiles("ses-reset-recoverable", storageDir);
            insertSessionRow(db, "ses-reset-recoverable", "pi");

            clearSession(db, "ses-reset-recoverable", false, false);
            expect(existsSync(resetFiles.digest)).toBe(false);
            expect(existsSync(resetFiles.body)).toBe(false);
            // Recoverable reset must keep tag-numbers so a resumed session cannot reuse served tags.
            expect(existsSync(resetFiles.tagNumbers)).toBe(true);

            // Permanent deletion removes tag-numbers as well.
            insertSessionRow(db, "ses-reset-recoverable", "pi");
            clearSession(db, "ses-reset-recoverable", false, true);
            expect(existsSync(resetFiles.tagNumbers)).toBe(false);
        });
    });

    test("deleteSessionScopedRows removes all three pi-served-* files when not deferred", async () => {
        await withStorageFixture(({ db, storageDir }) => {
            const piFiles = createAllThreePiServedFiles("ses-scoped-pi", storageDir);
            const opencodeFiles = createAllThreePiServedFiles("ses-scoped-oc", storageDir);
            insertSessionRow(db, "ses-scoped-pi", "pi");
            insertSessionRow(db, "ses-scoped-oc", "opencode");

            // Deleting an opencode-scoped session does not touch Pi served files.
            deleteSessionScopedRows(db, ["ses-scoped-oc"], "opencode");
            expect(existsSync(opencodeFiles.digest)).toBe(true);
            expect(existsSync(opencodeFiles.tagNumbers)).toBe(true);

            // Deleting a pi-scoped session removes all three files.
            deleteSessionScopedRows(db, ["ses-scoped-pi"], "pi");
            expect(existsSync(piFiles.digest)).toBe(false);
            expect(existsSync(piFiles.body)).toBe(false);
            expect(existsSync(piFiles.tagNumbers)).toBe(false);
        });
    });

    test("maintenance sweep removes stale digests/bodies without an lkg_slots row, keeps active-slot files of any age, and never removes tag-numbers by age", async () => {
        await withStorageFixture(async ({ db, storageDir }) => {
            const now = Date.parse("2026-12-18T12:00:00Z");
            const expiredTime = new Date(now - PI_SERVED_ARRAY_RETENTION_MS - 60_000);
            const veryOldTime = new Date(now - 90 * 24 * 60 * 60 * 1000);
            const freshTime = new Date(now - 2 * 24 * 60 * 60 * 1000);

            // 1. Expired without an lkg_slots row -> digest & body removed, tag-numbers kept.
            const orphan = createAllThreePiServedFiles("ses-orphan-stale", storageDir);
            utimesSync(orphan.digest, expiredTime, expiredTime);
            utimesSync(orphan.body, expiredTime, expiredTime);
            utimesSync(orphan.tagNumbers, veryOldTime, veryOldTime);

            // 2. Very old WITH an lkg_slots row -> digest, body, and tag-numbers ALL kept.
            const activeSlot = createAllThreePiServedFiles("ses-active-slot", storageDir);
            utimesSync(activeSlot.digest, veryOldTime, veryOldTime);
            utimesSync(activeSlot.body, veryOldTime, veryOldTime);
            utimesSync(activeSlot.tagNumbers, veryOldTime, veryOldTime);
            insertLkgSlot(db, "ses-active-slot", veryOldTime.getTime());

            // 3. Recent without an lkg_slots row -> all kept.
            const recent = createAllThreePiServedFiles("ses-recent-noslot", storageDir);
            utimesSync(recent.digest, freshTime, freshTime);
            utimesSync(recent.body, freshTime, freshTime);
            utimesSync(recent.tagNumbers, freshTime, freshTime);

            // 4. Unrelated file inside the directory -> untouched even if old.
            const unrelated = join(dirname(orphan.digest), "notes.txt");
            writeFileSync(unrelated, "keep me", { mode: 0o600 });
            utimesSync(unrelated, veryOldTime, veryOldTime);

            const result = await sweepPiServedArrayFiles(db, now, storageDir, {
                yieldFn: () => Promise.resolve(),
            });
            expect(result).toEqual({ removedDigests: 1, removedBodies: 1 });

            expect(existsSync(orphan.digest)).toBe(false);
            expect(existsSync(orphan.body)).toBe(false);
            expect(existsSync(orphan.tagNumbers)).toBe(true);

            expect(existsSync(activeSlot.digest)).toBe(true);
            expect(existsSync(activeSlot.body)).toBe(true);
            expect(existsSync(activeSlot.tagNumbers)).toBe(true);

            expect(existsSync(recent.digest)).toBe(true);
            expect(existsSync(recent.body)).toBe(true);
            expect(existsSync(recent.tagNumbers)).toBe(true);

            expect(existsSync(unrelated)).toBe(true);
        });
    });

    test("maintenance sweep yields between bounded batches and avoids repeated full lkg_slots scans unless slots change", async () => {
        await withStorageFixture(async ({ db, storageDir }) => {
            const now = Date.parse("2026-12-18T12:00:00Z");
            const expiredTime = new Date(now - PI_SERVED_ARRAY_RETENTION_MS - 60_000);
            const lateResumedId = "ses-batch-late-slot";
            const created: Array<{ id: string; digest: string; body: string }> = [];

            for (let i = 0; i < 5; i++) {
                const id = i === 4 ? lateResumedId : `ses-batch-${i}`;
                const files = createAllThreePiServedFiles(id, storageDir);
                utimesSync(files.digest, expiredTime, expiredTime);
                utimesSync(files.body, expiredTime, expiredTime);
                created.push({ id, digest: files.digest, body: files.body });
            }

            let fullTableReads = 0;
            const originalPrepare = db.prepare.bind(db);
            const prepareSpy = spyOn(db, "prepare").mockImplementation(((sql: string) => {
                if (sql.trim() === "SELECT session_id FROM lkg_slots") {
                    fullTableReads++;
                }
                return originalPrepare(sql);
            }) as typeof db.prepare);

            let yields = 0;
            try {
                const result = await sweepPiServedArrayFiles(db, now, storageDir, {
                    batchSize: 2,
                    yieldFn: async () => {
                        yields++;
                        // Simulate a session committing an lkg_slots row between batches.
                        if (yields === 1) {
                            insertLkgSlot(db, lateResumedId, now);
                        }
                        await Promise.resolve();
                    },
                });
                // 5 sessions * 2 dirs = 10 candidates -> 4 batches (2 each) + final batch -> multiple yields.
                expect(yields).toBeGreaterThanOrEqual(4);
                // Initial scan (1) + single reload when watermark changed after batch 1 (1) = 2 full reads,
                // NOT one per file (which would be 11).
                expect(fullTableReads).toBe(2);
                // The 4 other sessions were swept; lateResumedId kept any file not yet reached before its slot landed.
                expect(result.removedDigests + result.removedBodies).toBeLessThan(10);
                // At minimum the body (collected after digests) for lateResumedId must still exist.
                expect(existsSync(created[4].body)).toBe(true);
            } finally {
                prepareSpy.mockRestore();
            }
        });
    });

    test.skipIf(process.platform === "win32")(
        "file operations stay inside the storage directory and refuse symlinked subdirectories",
        async () => {
            await withStorageFixture(async ({ db, storageDir }) => {
                const outside = createTestTempDir("pi-served-outside-");
                try {
                    const targetFile = join(
                        outside.dir,
                        `${getPiServedArrayDigestsFilePath("ses-link", storageDir).split("/").pop()}`,
                    );
                    writeFileSync(targetFile, '{"version":1}\n', { mode: 0o600 });
                    const oldTime = new Date(Date.now() - 30 * 24 * 60 * 60 * 1000);
                    utimesSync(targetFile, oldTime, oldTime);

                    symlinkSync(outside.dir, join(storageDir, "pi-served-array-digests"));
                    removePiServedArrayFiles("ses-link", storageDir);
                    await sweepPiServedArrayFiles(db, Date.now(), storageDir, {
                        yieldFn: () => Promise.resolve(),
                    });

                    expect(existsSync(targetFile)).toBe(true);
                } finally {
                    outside.cleanup();
                }
            });
        },
    );
});
