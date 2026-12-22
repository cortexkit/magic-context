import { afterEach, describe, expect, spyOn, test } from "bun:test";
import * as fs from "node:fs";
import {
    appendFileSync,
    existsSync,
    mkdirSync,
    readFileSync,
    symlinkSync,
    utimesSync,
    writeFileSync,
} from "node:fs";
import { dirname, join } from "node:path";
import { getMagicContextStorageDir } from "../../shared/data-path";
import { Database, withSqliteBackgroundWriter } from "../../shared/sqlite";
import { observeSqliteBusy } from "../../shared/sqlite-busy-test-support";
import { createTestTempDir } from "../../shared/test-temp-dir";
import { indexBoundedMessagePage } from "./message-index";
import { runMigrations } from "./migrations";
import {
    getPiServedArrayBodiesFilePath,
    getPiServedArrayDigestsFilePath,
    getPiServedTagNumbersFilePath,
    PI_SERVED_ARRAY_RETENTION_MS,
    piServedLedgerLockDir,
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

    test("maintenance sweep loads lkg_slots once per sweep, bounds files per tick, and continues on the next tick", async () => {
        await withStorageFixture(async ({ db, storageDir }) => {
            const now = Date.parse("2026-12-18T12:00:00Z");
            const expiredTime = new Date(now - PI_SERVED_ARRAY_RETENTION_MS - 60_000);
            const created: Array<{ id: string; digest: string; body: string }> = [];

            for (let i = 0; i < 4; i++) {
                const id = `ses-bounded-${i}`;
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
                // 4 sessions * 2 dirs = 8 candidates; cap at 5 per tick with batchSize 2.
                const firstTick = await sweepPiServedArrayFiles(db, now, storageDir, {
                    maxFilesPerTick: 5,
                    batchSize: 2,
                    yieldFn: async () => {
                        yields++;
                        await Promise.resolve();
                    },
                });
                expect(firstTick.removedDigests + firstTick.removedBodies).toBe(5);
                expect(fullTableReads).toBe(1);
                expect(yields).toBeGreaterThanOrEqual(2);

                // Because tick 1 was capped before finishing, tick 2 at the same timestamp
                // is NOT throttled and finishes the remaining 3 files with 1 more lkg_slots read.
                const secondTick = await sweepPiServedArrayFiles(db, now, storageDir, {
                    maxFilesPerTick: 5,
                    batchSize: 2,
                    yieldFn: () => Promise.resolve(),
                });
                expect(secondTick.removedDigests + secondTick.removedBodies).toBe(3);
                expect(fullTableReads).toBe(2);

                for (const item of created) {
                    expect(existsSync(item.digest)).toBe(false);
                    expect(existsSync(item.body)).toBe(false);
                }

                // Now that the sweep completed, a third tick within 24h is throttled (0 reads).
                const thirdTick = await sweepPiServedArrayFiles(db, now + 1000, storageDir, {
                    maxFilesPerTick: 5,
                    yieldFn: () => Promise.resolve(),
                });
                expect(thirdTick).toEqual({ removedDigests: 0, removedBodies: 0 });
                expect(fullTableReads).toBe(2);
            } finally {
                prepareSpy.mockRestore();
            }
        });
    });

    test("re-checks lkg_slots per session right before unlink when another SQLite connection commits a slot mid-sweep", async () => {
        await withStorageFixture(async ({ db, storageDir }) => {
            const now = Date.parse("2026-12-18T12:00:00Z");
            const expiredTime = new Date(now - PI_SERVED_ARRAY_RETENTION_MS - 60_000);
            const early = createAllThreePiServedFiles("aaa-early-stale", storageDir);
            const late = createAllThreePiServedFiles("zzz-late-slot", storageDir);
            // Also test a session ID containing characters sanitized in the filename so
            // resolveLedgerSessionId exercises its JSONL header read path.
            const sanitizedId = "pi/session:with spaces";
            const sanitized = createAllThreePiServedFiles(sanitizedId, storageDir);
            writeFileSync(
                sanitized.digest,
                `${JSON.stringify({ version: 1, session_id: sanitizedId })}\n`,
                { mode: 0o600 },
            );
            writeFileSync(
                sanitized.body,
                `${JSON.stringify({ version: 1, session_id: sanitizedId })}\n`,
                { mode: 0o600 },
            );

            for (const f of [early, late, sanitized]) {
                utimesSync(f.digest, expiredTime, expiredTime);
                utimesSync(f.body, expiredTime, expiredTime);
            }

            const peerDb = new Database(join(storageDir, "context.db"));
            let yields = 0;
            let fullTableReads = 0;
            let pointSlotChecks = 0;
            const originalPrepare = db.prepare.bind(db);
            const prepareSpy = spyOn(db, "prepare").mockImplementation(((sql: string) => {
                const trimmed = sql.trim();
                if (trimmed === "SELECT session_id FROM lkg_slots") fullTableReads++;
                if (trimmed === "SELECT 1 FROM lkg_slots WHERE session_id = ?") pointSlotChecks++;
                return originalPrepare(sql);
            }) as typeof db.prepare);

            try {
                const result = await sweepPiServedArrayFiles(db, now, storageDir, {
                    batchSize: 1,
                    yieldFn: async () => {
                        yields++;
                        if (yields === 1) {
                            // Another process commits lkg_slots rows after the initial sweep snapshot.
                            insertLkgSlot(peerDb, "zzz-late-slot", now);
                            insertLkgSlot(peerDb, sanitizedId, now);
                        }
                        await Promise.resolve();
                    },
                });
                expect(result).toEqual({ removedDigests: 1, removedBodies: 1 });
                expect(fullTableReads).toBe(1);
                expect(pointSlotChecks).toBe(1);
                expect(existsSync(early.digest)).toBe(false);
                expect(existsSync(early.body)).toBe(false);
                expect(existsSync(late.digest)).toBe(true);
                expect(existsSync(late.body)).toBe(true);
                expect(existsSync(sanitized.digest)).toBe(true);
                expect(existsSync(sanitized.body)).toBe(true);
            } finally {
                prepareSpy.mockRestore();
                peerDb.close();
            }
        });
    });

    test("capped sweep carries cursor across ticks past kept fresh digests to reach stale bodies", async () => {
        await withStorageFixture(async ({ db, storageDir }) => {
            const now = Date.parse("2026-12-18T12:00:00Z");
            const expiredTime = new Date(now - PI_SERVED_ARRAY_RETENTION_MS - 60_000);
            const freshTime = new Date(now - 60_000);

            // Fresh digest without an lkg_slots row stays in place across ticks;
            // stale body comes after digests and must still be reached with cap = 1.
            const freshDigestOnly = createAllThreePiServedFiles("aaa-fresh-keeper", storageDir);
            utimesSync(freshDigestOnly.digest, freshTime, freshTime);
            utimesSync(freshDigestOnly.body, freshTime, freshTime);

            const staleTarget = createAllThreePiServedFiles("zzz-stale-target", storageDir);
            utimesSync(staleTarget.digest, freshTime, freshTime);
            utimesSync(staleTarget.body, expiredTime, expiredTime);

            const originalReaddir = fs.readdirSync;
            let digestReaddirs = 0;
            let bodyReaddirs = 0;
            const digestDir = dirname(freshDigestOnly.digest);
            const bodyDir = dirname(freshDigestOnly.body);
            const readdirSpy = spyOn(fs, "readdirSync").mockImplementation(((
                ...args: Parameters<typeof fs.readdirSync>
            ) => {
                const target = String(args[0]);
                if (target === digestDir) digestReaddirs++;
                else if (target === bodyDir) bodyReaddirs++;
                return originalReaddir(...args);
            }) as typeof fs.readdirSync);

            try {
                // Candidates in sorted order:
                //   digests: aaa-fresh-keeper, zzz-stale-target
                //   bodies:  aaa-fresh-keeper, zzz-stale-target
                // With maxFilesPerTick = 1, ticks 1-3 inspect kept fresh files, tick 4 removes stale body.
                // Each directory is read once and reused across continuation ticks.
                const t1 = await sweepPiServedArrayFiles(db, now, storageDir, {
                    maxFilesPerTick: 1,
                    yieldFn: () => Promise.resolve(),
                });
                const t2 = await sweepPiServedArrayFiles(db, now, storageDir, {
                    maxFilesPerTick: 1,
                    yieldFn: () => Promise.resolve(),
                });
                const t3 = await sweepPiServedArrayFiles(db, now, storageDir, {
                    maxFilesPerTick: 1,
                    yieldFn: () => Promise.resolve(),
                });
                const t4 = await sweepPiServedArrayFiles(db, now, storageDir, {
                    maxFilesPerTick: 1,
                    yieldFn: () => Promise.resolve(),
                });

                expect(t1).toEqual({ removedDigests: 0, removedBodies: 0 });
                expect(t2).toEqual({ removedDigests: 0, removedBodies: 0 });
                expect(t3).toEqual({ removedDigests: 0, removedBodies: 0 });
                expect(t4).toEqual({ removedDigests: 0, removedBodies: 1 });
                expect(digestReaddirs).toBe(1);
                expect(bodyReaddirs).toBe(1);
            } finally {
                readdirSpy.mockRestore();
            }

            expect(existsSync(freshDigestOnly.digest)).toBe(true);
            expect(existsSync(freshDigestOnly.body)).toBe(true);
            expect(existsSync(staleTarget.digest)).toBe(true);
            expect(existsSync(staleTarget.body)).toBe(false);
        });
    });

    test("body sweep skips unlinking when a fresh append lands between initial stale check and final unlink", async () => {
        await withStorageFixture(async ({ db, storageDir }) => {
            const now = Date.parse("2026-12-18T12:00:00Z");
            const expiredTime = new Date(now - PI_SERVED_ARRAY_RETENTION_MS - 60_000);
            const files = createAllThreePiServedFiles("ses-body-race", storageDir);
            utimesSync(files.body, expiredTime, expiredTime);
            // Keep digest fresh so only the body file reaches the unlink path.
            utimesSync(files.digest, new Date(now), new Date(now));

            const originalLstat = fs.lstatSync;
            let bodyLstats = 0;
            const racing = spyOn(fs, "lstatSync").mockImplementation(((
                ...args: Parameters<typeof fs.lstatSync>
            ) => {
                if (String(args[0]) === files.body && ++bodyLstats === 2) {
                    // Simulate a peer appending a fresh record right before the final lstat/unlink.
                    appendFileSync(files.body, '{"version":1,"fresh":true}\n');
                    utimesSync(files.body, new Date(now), new Date(now));
                }
                return originalLstat(...args);
            }) as typeof fs.lstatSync);

            try {
                const result = await sweepPiServedArrayFiles(db, now, storageDir, {
                    yieldFn: () => Promise.resolve(),
                });
                expect(bodyLstats).toBe(2);
                expect(result.removedBodies).toBe(0);
                expect(existsSync(files.body)).toBe(true);
                expect(readFileSync(files.body, "utf8")).toContain('"fresh":true');
            } finally {
                racing.mockRestore();
            }
        });
    });

    test("body sweep takes the shared ledger mutex before unlinking so concurrent body writers serialize", async () => {
        await withStorageFixture(async ({ db, storageDir }) => {
            const now = Date.parse("2026-12-18T12:00:00Z");
            const expiredTime = new Date(now - PI_SERVED_ARRAY_RETENTION_MS - 60_000);
            const files = createAllThreePiServedFiles("ses-body-mutex", storageDir);
            utimesSync(files.body, expiredTime, expiredTime);
            utimesSync(files.digest, new Date(now), new Date(now));

            const lockDir = piServedLedgerLockDir(files.body);
            let sawLockDirDuringUnlink = false;
            const originalUnlink = fs.unlinkSync;
            const unlinkSpy = spyOn(fs, "unlinkSync").mockImplementation(((target: fs.PathLike) => {
                if (String(target) === files.body) {
                    sawLockDirDuringUnlink = existsSync(lockDir);
                }
                return originalUnlink(target);
            }) as typeof fs.unlinkSync);

            try {
                const result = await sweepPiServedArrayFiles(db, now, storageDir, {
                    yieldFn: () => Promise.resolve(),
                });
                expect(result.removedBodies).toBe(1);
                expect(sawLockDirDuringUnlink).toBe(true);
                expect(existsSync(files.body)).toBe(false);
                expect(existsSync(lockDir)).toBe(false);
            } finally {
                unlinkSpy.mockRestore();
            }
        });
    });

    test("slot check and unlink run atomically under BEGIN IMMEDIATE, blocking a peer commit at the final stat and skipping when SQLite is busy", async () => {
        await withStorageFixture(async ({ db, storageDir }) => {
            const now = Date.parse("2026-12-18T12:00:00Z");
            const expiredTime = new Date(now - PI_SERVED_ARRAY_RETENTION_MS - 60_000);
            const atomicFiles = createAllThreePiServedFiles("ses-atomic-stat", storageDir);
            utimesSync(atomicFiles.digest, expiredTime, expiredTime);
            utimesSync(atomicFiles.body, new Date(now), new Date(now));

            const peerDb = new Database(join(storageDir, "context.db"));
            peerDb.exec("PRAGMA busy_timeout = 0");
            const originalLstat = fs.lstatSync;
            let digestLstats = 0;
            let peerInsertBlockedAtFinalStat = false;
            const lstatSpy = spyOn(fs, "lstatSync").mockImplementation(((
                ...args: Parameters<typeof fs.lstatSync>
            ) => {
                if (String(args[0]) === atomicFiles.digest && ++digestLstats === 2) {
                    // Attempt to commit a new lkg_slots row on a second connection right
                    // at the final lstat before unlink. Because the sweep holds
                    // BEGIN IMMEDIATE across the point check and unlink, the peer write
                    // must fail with SQLITE_BUSY rather than racing into existence while
                    // the digest is deleted.
                    try {
                        insertLkgSlot(peerDb, "ses-atomic-stat", now);
                    } catch {
                        peerInsertBlockedAtFinalStat = true;
                    }
                }
                return originalLstat(...args);
            }) as typeof fs.lstatSync);

            try {
                const res = await sweepPiServedArrayFiles(db, now, storageDir, {
                    yieldFn: () => Promise.resolve(),
                });
                expect(digestLstats).toBe(2);
                expect(peerInsertBlockedAtFinalStat).toBe(true);
                expect(res.removedDigests).toBe(1);
                expect(existsSync(atomicFiles.digest)).toBe(false);
                // Confirm no orphan lkg_slots row exists for the removed digest.
                expect(
                    db
                        .prepare("SELECT 1 FROM lkg_slots WHERE session_id = ?")
                        .get("ses-atomic-stat"),
                ).toBeNull();
            } finally {
                lstatSpy.mockRestore();
            }

            // Now verify the opposite direction: when a peer holds the SQLite write lock
            // (e.g. committing a new slot), the sweep skips immediately without waiting
            // (effective busy_timeout at native BEGIN IMMEDIATE is 0, not 25ms) and
            // restores the caller's busy_timeout afterward.
            const probe = observeSqliteBusy(
                (sql, method) => method === "exec" && sql.trim() === "BEGIN IMMEDIATE",
            );
            const observedDb = new Database(join(storageDir, "context.db"));
            try {
                resetPiServedArraySweepThrottleForTests();
                const busyFiles: Array<{ digest: string; body: string }> = [];
                for (let i = 0; i < 4; i++) {
                    const files = createAllThreePiServedFiles(`ses-busy-skip-${i}`, storageDir);
                    utimesSync(files.digest, expiredTime, expiredTime);
                    utimesSync(files.body, new Date(now), new Date(now));
                    busyFiles.push(files);
                }
                observedDb.exec("PRAGMA busy_timeout = 5000");

                peerDb.exec("BEGIN IMMEDIATE");
                try {
                    const res = await sweepPiServedArrayFiles(observedDb, now, storageDir, {
                        yieldFn: () => Promise.resolve(),
                    });
                    expect(res.removedDigests).toBe(0);
                    expect(probe.timeouts).toEqual([0, 0, 0, 0]);
                    for (const files of busyFiles) {
                        expect(existsSync(files.digest)).toBe(true);
                    }
                    // Caller's busy_timeout must be restored after the nonwaiting attempts.
                    const restored = observedDb.prepare("PRAGMA busy_timeout").get() as Record<
                        string,
                        number
                    >;
                    expect(Object.values(restored)[0]).toBe(5000);
                } finally {
                    peerDb.exec("ROLLBACK");
                }

                // Control: ordinary background writers whose connection starts at
                // busy_timeout=0 (such as the FTS worker's indexBoundedMessagePage)
                // must still use SHORT_BUSY_TIMEOUT_MS (25ms), not 0.
                probe.timeouts.length = 0;
                observedDb.exec("PRAGMA busy_timeout = 0");
                withSqliteBackgroundWriter(() =>
                    indexBoundedMessagePage(observedDb, "ses-fts-control", [], 1, {
                        current: () => false,
                        start: 0,
                        dirtyFloor: null,
                        maxBytes: 256 * 1024,
                    }),
                );
                expect(probe.timeouts).toEqual([25]);
            } finally {
                observedDb.close();
                probe.restore();
                peerDb.close();
            }
        });
    });

    test("maintenance sweep skips a ledger whose file mutex is held without waiting", async () => {
        await withStorageFixture(async ({ db, storageDir }) => {
            const now = Date.parse("2026-12-18T12:00:00Z");
            const expiredTime = new Date(now - PI_SERVED_ARRAY_RETENTION_MS - 60_000);
            const busyFiles = createAllThreePiServedFiles("ses-mutex-busy", storageDir);
            const freeFiles = createAllThreePiServedFiles("ses-mutex-free", storageDir);
            utimesSync(busyFiles.digest, expiredTime, expiredTime);
            utimesSync(busyFiles.body, new Date(now), new Date(now));
            utimesSync(freeFiles.digest, expiredTime, expiredTime);
            utimesSync(freeFiles.body, new Date(now), new Date(now));

            // Simulate a live peer holding a valid lock ticket on `busyFiles.digest`.
            const lockDir = piServedLedgerLockDir(busyFiles.digest);
            mkdirSync(lockDir, { recursive: true, mode: 0o700 });
            const peerTicketName = `${process.pid}-00000000-0000-4000-8000-000000000001.lock`;
            writeFileSync(
                join(lockDir, peerTicketName),
                JSON.stringify({
                    choosing: true,
                    number: 0,
                    birth: null,
                    checksum: "0".repeat(64),
                }),
                { mode: 0o600 },
            );

            const waitSpy = spyOn(Atomics, "wait");
            try {
                resetPiServedArraySweepThrottleForTests();
                const res = await sweepPiServedArrayFiles(db, now, storageDir, {
                    yieldFn: () => Promise.resolve(),
                });
                // Busy file is left intact without invoking Atomics.wait; free file is removed.
                expect(waitSpy).not.toHaveBeenCalled();
                expect(res.removedDigests).toBe(1);
                expect(existsSync(busyFiles.digest)).toBe(true);
                expect(existsSync(freeFiles.digest)).toBe(false);
            } finally {
                waitSpy.mockRestore();
            }
        });
    });

    test("unreadable session IDs are left untouched without per-file lkg_slots table scans", async () => {
        await withStorageFixture(async ({ db, storageDir }) => {
            const now = Date.parse("2026-12-18T12:00:00Z");
            const expiredTime = new Date(now - PI_SERVED_ARRAY_RETENTION_MS - 60_000);
            const unreadablePaths: string[] = [];
            for (let i = 0; i < 5; i++) {
                // Sanitized session IDs whose file body lacks a matching session_id header.
                const files = createAllThreePiServedFiles(`pi/unreadable:${i}`, storageDir);
                writeFileSync(files.digest, "not-json-header\n", { mode: 0o600 });
                utimesSync(files.digest, expiredTime, expiredTime);
                utimesSync(files.body, new Date(now), new Date(now));
                unreadablePaths.push(files.digest);
            }

            let fullTableReads = 0;
            const originalPrepare = db.prepare.bind(db);
            const prepareSpy = spyOn(db, "prepare").mockImplementation(((sql: string) => {
                if (sql.trim() === "SELECT session_id FROM lkg_slots") fullTableReads++;
                return originalPrepare(sql);
            }) as typeof db.prepare);

            try {
                const res = await sweepPiServedArrayFiles(db, now, storageDir, {
                    yieldFn: () => Promise.resolve(),
                });
                expect(res.removedDigests).toBe(0);
                expect(fullTableReads).toBe(1);
                for (const p of unreadablePaths) {
                    expect(existsSync(p)).toBe(true);
                }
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
