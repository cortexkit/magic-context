/// <reference types="bun-types" />

import { afterEach, describe, expect, it, spyOn } from "bun:test";
import type { execFileSync } from "node:child_process";
import { mkdirSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { _resetHarnessForTesting } from "../../shared/harness";
import { Database, withSqliteTransformPass } from "../../shared/sqlite";
import { observeSqliteBusy } from "../../shared/sqlite-busy-test-support";
import { closeQuietly } from "../../shared/sqlite-helpers";
import { startGatedSqliteWriteLocker } from "../../shared/sqlite-write-locker-test-support";
import { createTestTempDirFromPath } from "../../shared/test-temp-dir";
import {
    __resetProjectIdentityForTests,
    __setProjectIdentityTestHooks,
} from "./memory/project-identity";
import { runMigrations } from "./migrations";
import {
    _getSessionProjectBackfillState,
    runSessionProjectBackfill,
} from "./session-project-backfill";
import { recordSessionProjectIdentity } from "./session-project-storage";
import { initializeDatabase } from "./storage-db";

const tempDirs: string[] = [];
const openDatabases: Database[] = [];
const DEFAULT_RESOLVER_ROOT_COMMIT = "abcdef1234567890abcdef1234567890abcdef12";

afterEach(() => {
    _resetHarnessForTesting();
    __resetProjectIdentityForTests();
    for (const db of openDatabases) {
        closeQuietly(db);
    }
    openDatabases.length = 0;
    for (const dir of tempDirs) {
        rmSync(dir, { recursive: true, force: true });
    }
    tempDirs.length = 0;
});

function makeTempDir(prefix: string): string {
    const dir = createTestTempDirFromPath(join(tmpdir(), prefix));
    tempDirs.push(dir);
    return dir;
}

function createDb(): Database {
    const dbPath = join(makeTempDir("session-project-backfill-db-"), "context.db");
    const db = new Database(dbPath);
    openDatabases.push(db);
    initializeDatabase(db);
    runMigrations(db);
    return db;
}

function getStoredProjectPath(db: Database, sessionId: string): string | null {
    const row = db
        .prepare(
            "SELECT project_path FROM session_projects WHERE session_id = ? AND harness = 'opencode'",
        )
        .get(sessionId) as { project_path: string } | null | undefined;
    return row?.project_path ?? null;
}

function seedSessionChunk(db: Database, sessionId: string, projectPath: string): void {
    const compartment = db
        .prepare(
            `INSERT INTO compartments (
                session_id, sequence, start_message, end_message, title, content, created_at
            ) VALUES (?, 1, 1, 1, 'title', 'content', 1)`,
        )
        .run(sessionId);
    db.prepare(
        `INSERT INTO compartment_chunk_embeddings (
            compartment_id, session_id, project_path, harness, window_index,
            start_ordinal, end_ordinal, chunk_hash, model_id, dims, vector, created_at
        ) VALUES (?, ?, ?, 'opencode', 0, 1, 1, 'hash', 'model', 1, X'00', 1)`,
    ).run(Number(compartment.lastInsertRowid), sessionId, projectPath);
}

function makeGitMetadataDirectory(prefix: string): string {
    const dir = makeTempDir(prefix);
    mkdirSync(join(dir, ".git"));
    return dir;
}

function returningRootCommit(rootCommit: string): typeof execFileSync {
    // Keep the real `.git` walk on disk, but route git output through the test
    // seam. Under heavy machine load, launching git can stall while the
    // operating system assesses the binary, which makes direct calls flaky.
    return (() => `${rootCommit}\n`) as typeof execFileSync;
}

describe("runSessionProjectBackfill", () => {
    it("defers a busy background lease without spending the production 5 s timeout", async () => {
        const probe = observeSqliteBusy(
            (sql, method) => method === "exec" && sql === "BEGIN IMMEDIATE",
        );
        const db = createDb();
        await runSessionProjectBackfill(db, [], { leaseKey: "prime", now: () => 1 });
        db.exec("PRAGMA busy_timeout=5000");
        probe.timeouts.length = 0;
        const locker = await startGatedSqliteWriteLocker(db.filename);
        const busy = expect.objectContaining({ code: "SQLITE_BUSY" });
        const rows = () => db.prepare("SELECT * FROM session_project_backfill_state").all();
        const before = rows();
        try {
            await expect(
                runSessionProjectBackfill(db, [], { leaseKey: "blocked", now: () => 1 }),
            ).rejects.toThrow(busy);
            expect(probe.timeouts).toEqual([25]);
            await expect(
                withSqliteTransformPass(() =>
                    runSessionProjectBackfill(db, [], {
                        leaseKey: "foreground-parent",
                        now: () => 1,
                    }),
                ),
            ).rejects.toThrow(busy);
            expect(probe.timeouts).toEqual([25, 25]);
            expect(rows()).toEqual(before);
            expect(db.prepare("PRAGMA busy_timeout").get()).toEqual({ timeout: 5000 });
            locker.release();
            expect(await locker.exited).toBe(0);
            expect(
                (await runSessionProjectBackfill(db, [], { leaseKey: "blocked", now: () => 1 }))
                    .status,
            ).toBe("completed");
        } finally {
            locker.release();
            await locker.exited;
            probe.restore();
        }
    });

    for (const [kind, winner] of [
        ["matching", "git:discovered"],
        ["conflicting", "git:newer"],
    ] as const) {
        it(`preserves a ${kind} binding written during identity resolution`, async () => {
            const db = createDb();
            const directory = makeTempDir("session-project-race-");
            const sessionId = "race";
            const result = await runSessionProjectBackfill(db, [{ sessionId, directory }], {
                resolveIdentity: async () => {
                    recordSessionProjectIdentity(db, sessionId, winner);
                    seedSessionChunk(db, sessionId, "git:old");
                    return "git:discovered";
                },
            });

            expect(getStoredProjectPath(db, sessionId)).toBe(winner);
            expect(result).toMatchObject({
                totalSessions: 1,
                alreadyMappedSessions: 1,
                unmappedSessions: 0,
                backfilledSessions: 0,
            });
            expect(
                db.prepare("SELECT project_path FROM compartment_chunk_embeddings").all(),
            ).toEqual([{ project_path: "git:old" }]);
        });
    }

    it("repairs chunks on insert and allows a later foreground rebind", async () => {
        const db = createDb();
        const directory = makeTempDir("session-project-rebind-");
        const sessionId = "move";
        seedSessionChunk(db, sessionId, "git:old");
        const chunks = db.prepare("SELECT project_path FROM compartment_chunk_embeddings");
        const result = await runSessionProjectBackfill(db, [{ sessionId, directory }], {
            resolveIdentity: () => "git:discovered",
        });
        expect(result.backfilledSessions).toBe(1);
        expect(chunks.all()).toEqual([{ project_path: "git:discovered" }]);

        recordSessionProjectIdentity(db, sessionId, "git:newer");
        expect(getStoredProjectPath(db, sessionId)).toBe("git:newer");
        expect(chunks.all()).toEqual([{ project_path: "git:newer" }]);
    });

    it("does not count a resolved home path as a binding", async () => {
        const db = createDb();
        const directory = makeTempDir("session-project-resolved-");
        const home = makeTempDir("session-project-home-");
        __setProjectIdentityTestHooks({ homeDirectory: () => home });
        const result = await runSessionProjectBackfill(db, [{ sessionId: "home", directory }], {
            resolveIdentity: () => home,
        });
        expect(getStoredProjectPath(db, "home")).toBeNull();
        expect(result).toMatchObject({
            unmappedSessions: 1,
            alreadyMappedSessions: 0,
            backfilledSessions: 0,
            skippedEmptyDirectories: 1,
        });
    });

    it("backfills unmapped sessions and leaves mapped ones untouched", async () => {
        const db = createDb();
        const directory = makeTempDir("session-project-backfill-live-");
        const resolverCalls: string[] = [];

        db.prepare(
            `INSERT INTO session_projects (session_id, harness, project_path, updated_at)
             VALUES (?, 'opencode', ?, ?)`,
        ).run("ses-mapped", "git:keep", 1);

        const result = await runSessionProjectBackfill(
            db,
            [
                { sessionId: "ses-mapped", directory },
                { sessionId: "ses-unmapped-1", directory },
                { sessionId: "ses-unmapped-2", directory },
            ],
            {
                resolveIdentity: (inputDirectory) => {
                    resolverCalls.push(inputDirectory);
                    return "git:shared";
                },
                now: () => 1000,
            },
        );

        expect(result.status).toBe("completed");
        expect(result.alreadyMappedSessions).toBe(1);
        expect(result.unmappedSessions).toBe(2);
        expect(result.backfilledSessions).toBe(2);
        expect(result.skippedDeadDirectories).toBe(0);
        expect(result.skippedEmptyDirectories).toBe(0);
        expect(resolverCalls).toEqual([directory]);
        expect(getStoredProjectPath(db, "ses-mapped")).toBe("git:keep");
        expect(getStoredProjectPath(db, "ses-unmapped-1")).toBe("git:shared");
        expect(getStoredProjectPath(db, "ses-unmapped-2")).toBe("git:shared");
    });

    it("runs a bounded replacement discovery after an older pass was completed", async () => {
        const db = createDb();
        const directory = makeTempDir("session-project-new-pass-");
        await runSessionProjectBackfill(db, [], { now: () => 1000 });
        const sessions = [{ sessionId: "ses-child", directory }];
        const options = {
            leaseKey: "opencode:session-projects-creation-v2",
            resolveIdentity: () => "git:child",
        };
        const first = await runSessionProjectBackfill(db, sessions, options);
        const second = await runSessionProjectBackfill(db, sessions, options);
        expect(first.backfilledSessions).toBe(1);
        expect(second.status).toBe("already_completed");
        expect(getStoredProjectPath(db, "ses-child")).toBe("git:child");
    });

    it("completes with home sessions left unmapped and never reads the source again", async () => {
        const db = createDb();
        const home = makeTempDir("session-project-backfill-home-");
        __setProjectIdentityTestHooks({ homeDirectory: () => home });
        let sourceCalls = 0;
        const source = () => {
            sourceCalls += 1;
            return [{ sessionId: "ses-home", directory: home }];
        };

        const first = await runSessionProjectBackfill(db, source, { now: () => 1000 });
        const completedState = _getSessionProjectBackfillState(db);
        const second = await runSessionProjectBackfill(db, source, { now: () => 2000 });

        expect(sourceCalls).toBe(1);
        expect(first).toMatchObject({ status: "completed", skippedEmptyDirectories: 1 });
        expect(completedState).toMatchObject({ status: "completed", lease_expires_at: null });
        expect(second.status).toBe("already_completed");
        expect(getStoredProjectPath(db, "ses-home")).toBeNull();
    });

    it("rechecks dead directories after 24 hours and maps a restored directory", async () => {
        const db = createDb();
        const liveDirectory = makeTempDir("session-project-backfill-live-");
        const deletedRoot = makeTempDir("session-project-backfill-dead-");
        rmSync(deletedRoot, { recursive: true, force: true });
        const deadDirectory = join(deletedRoot, "repo");
        let resolverCalls = 0;
        let sourceCalls = 0;
        let now = 2000;
        const nextDay = now + 86_400_000;
        const source = () => {
            sourceCalls += 1;
            return [
                { sessionId: "ses-dead", directory: deadDirectory },
                { sessionId: "ses-live", directory: liveDirectory },
            ];
        };
        const options = {
            resolveIdentity: () => {
                resolverCalls += 1;
                return "git:live";
            },
            now: () => now,
        };

        const result = await runSessionProjectBackfill(db, source, options);

        expect(result.status).toBe("completed");
        expect(result.unmappedSessions).toBe(2);
        expect(result.backfilledSessions).toBe(1);
        expect(result.skippedDeadDirectories).toBe(1);
        expect(result.skippedEmptyDirectories).toBe(0);
        expect(resolverCalls).toBe(1);
        expect(getStoredProjectPath(db, "ses-dead")).toBeNull();
        expect(getStoredProjectPath(db, "ses-live")).toBe("git:live");
        expect(_getSessionProjectBackfillState(db)).toMatchObject({
            status: "completed",
            completed_at: now,
            lease_expires_at: nextDay,
        });

        mkdirSync(deadDirectory, { recursive: true });
        now = nextDay - 1;
        expect((await runSessionProjectBackfill(db, source, options)).status).toBe(
            "already_completed",
        );
        expect(sourceCalls).toBe(1);
        expect(getStoredProjectPath(db, "ses-dead")).toBeNull();

        now = nextDay;
        expect(await runSessionProjectBackfill(db, source, options)).toMatchObject({
            status: "completed",
            alreadyMappedSessions: 1,
            backfilledSessions: 1,
        });
        expect(sourceCalls).toBe(2);
        expect(resolverCalls).toBe(2);
        expect(getStoredProjectPath(db, "ses-dead")).toBe("git:live");
        expect(_getSessionProjectBackfillState(db)).toMatchObject({
            status: "completed",
            lease_expires_at: null,
        });
    });

    it("refuses a not-due recheck without a write lock or touching the source", async () => {
        const db = createDb();
        await runSessionProjectBackfill(db, []);
        db.prepare("UPDATE session_project_backfill_state SET lease_expires_at = ?").run(2000);
        const blocker = new Database(db.filename);
        const source = new Proxy([], {
            get() {
                throw new Error("should not inspect a not-due source");
            },
        });
        try {
            blocker.exec("BEGIN IMMEDIATE");
            expect((await runSessionProjectBackfill(db, source, { now: () => 1000 })).status).toBe(
                "already_completed",
            );
        } finally {
            if (blocker.inTransaction) blocker.exec("ROLLBACK");
            blocker.close();
        }
    });

    it("refuses a recheck another connection completed before the write transaction", async () => {
        const db = createDb();
        await runSessionProjectBackfill(db, []);
        db.prepare("UPDATE session_project_backfill_state SET lease_expires_at = ?").run(1000);
        const other = new Database(db.filename);
        const exec = db.exec.bind(db);
        const write = spyOn(db, "exec").mockImplementation((sql) => {
            if (sql === "BEGIN IMMEDIATE") {
                other
                    .prepare("UPDATE session_project_backfill_state SET lease_expires_at = ?")
                    .run(4000);
            }
            return exec(sql);
        });
        try {
            const result = await runSessionProjectBackfill(db, [], { now: () => 2000 });
            expect(result.status).toBe("already_completed");
            expect(_getSessionProjectBackfillState(db)?.lease_expires_at).toBe(4000);
        } finally {
            write.mockRestore();
            other.close();
        }
    });

    it("writes a completed row the released plugin refuses even after the recheck is due", async () => {
        const db = createDb();
        const deadDirectory = join(makeTempDir("session-project-backfill-legacy-"), "absent");
        await runSessionProjectBackfill(db, [{ sessionId: "ses-dead", directory: deadDirectory }], {
            now: () => 2000,
        });

        // v0.49.93 acquireBackfillLease returns before inspecting the expiry for completed rows.
        const current = db
            .prepare(
                `SELECT harness, status, holder_id, started_at, lease_expires_at, completed_at
                 FROM session_project_backfill_state
                 WHERE harness = ?`,
            )
            .get("opencode") as { status: string; lease_expires_at: number | null } | null;
        const now = 90_000_000;
        expect(current?.lease_expires_at).toBeLessThan(now);
        const releasedDecision = () => {
            if (current?.status === "completed") return "already_completed";
            if (
                current?.status === "running" &&
                current.lease_expires_at !== null &&
                current.lease_expires_at > now
            ) {
                return "blocked_by_lease";
            }
            return "acquired";
        };
        expect(releasedDecision()).toBe("already_completed");
    });

    it("is a no-op after the harness backfill is marked completed", async () => {
        const db = createDb();
        const directory = makeTempDir("session-project-backfill-live-");
        let resolverCalls = 0;
        let sourceCalls = 0;
        const first = await runSessionProjectBackfill(db, [{ sessionId: "ses-first", directory }], {
            resolveIdentity: () => {
                resolverCalls += 1;
                return "git:first";
            },
            now: () => 3000,
        });
        const second = await runSessionProjectBackfill(
            db,
            async () => {
                sourceCalls += 1;
                return [{ sessionId: "ses-second", directory }];
            },
            {
                resolveIdentity: () => {
                    resolverCalls += 1;
                    return "git:second";
                },
                now: () => 4000,
            },
        );

        expect(first.status).toBe("completed");
        expect(first.backfilledSessions).toBe(1);
        expect(second.status).toBe("already_completed");
        expect(second.backfilledSessions).toBe(0);
        expect(resolverCalls).toBe(1);
        expect(sourceCalls).toBe(0);
        expect(getStoredProjectPath(db, "ses-first")).toBe("git:first");
        expect(getStoredProjectPath(db, "ses-second")).toBeNull();
        expect(_getSessionProjectBackfillState(db)?.status).toBe("completed");
    });

    it("blocks on an active lease and reclaims an expired lease", async () => {
        const db = createDb();
        const directory = makeTempDir("session-project-backfill-live-");

        await runSessionProjectBackfill(db, [], { now: () => 5000 });
        db.exec("DELETE FROM session_project_backfill_state");
        db.prepare(
            `INSERT INTO session_project_backfill_state(
                harness,
                status,
                started_at,
                lease_expires_at,
                completed_at
            )
             VALUES ('opencode', 'running', ?, ?, NULL)`,
        ).run(5100, 5100 + 60_000);

        const blocked = await runSessionProjectBackfill(
            db,
            [{ sessionId: "ses-lease", directory }],
            {
                resolveIdentity: () => "git:lease",
                now: () => 5200,
            },
        );

        expect(blocked.status).toBe("blocked_by_lease");
        expect(blocked.backfilledSessions).toBe(0);
        expect(getStoredProjectPath(db, "ses-lease")).toBeNull();

        db.prepare(
            "UPDATE session_project_backfill_state SET lease_expires_at = ? WHERE harness = 'opencode'",
        ).run(5199);

        const reclaimed = await runSessionProjectBackfill(
            db,
            [{ sessionId: "ses-lease", directory }],
            {
                resolveIdentity: () => "git:lease",
                now: () => 5200,
            },
        );

        expect(reclaimed.status).toBe("completed");
        expect(reclaimed.backfilledSessions).toBe(1);
        expect(getStoredProjectPath(db, "ses-lease")).toBe("git:lease");
        expect(_getSessionProjectBackfillState(db)?.status).toBe("completed");
    });

    it("releases the backfill lease when an aborted identity resolver rejects", async () => {
        const db = createDb();
        const stop = new AbortController();
        const entered = Promise.withResolvers<void>();
        const identity = Promise.withResolvers<string>();
        const now = () => 5500;
        const pass = runSessionProjectBackfill(
            db,
            [{ sessionId: "ses-aborted-resolver", directory: process.cwd() }],
            {
                holderId: "aborted-resolver",
                now,
                signal: stop.signal,
                resolveIdentity: () => {
                    entered.resolve();
                    return identity.promise;
                },
            },
        );
        await Promise.race([entered.promise, pass]);
        stop.abort();
        identity.reject(new Error("identity unavailable"));
        await expect(pass).resolves.toMatchObject({ status: "retry_pending" });
        expect(getStoredProjectPath(db, "ses-aborted-resolver")).toBeNull();
        expect(_getSessionProjectBackfillState(db)?.lease_expires_at).toBe(now());
        const retry = await runSessionProjectBackfill(db, [], { holderId: "retry-holder", now });
        expect(retry.status).toBe("completed");
    });

    it("makes the lease immediately retryable when page discovery fails", async () => {
        const db = createDb();
        const now = 5_500;

        await expect(
            runSessionProjectBackfill(
                db,
                async () => {
                    throw new Error("session discovery failed");
                },
                { holderId: "failed-holder", now: () => now },
            ),
        ).rejects.toThrow("session discovery failed");

        expect(_getSessionProjectBackfillState(db)).toMatchObject({
            status: "running",
            holder_id: "failed-holder",
            lease_expires_at: now,
        });

        const retry = await runSessionProjectBackfill(db, [], {
            holderId: "retry-holder",
            now: () => now,
        });
        expect(retry.status).toBe("completed");
        expect(_getSessionProjectBackfillState(db)).toMatchObject({
            status: "completed",
            holder_id: "retry-holder",
            lease_expires_at: null,
        });
    });

    it("never expires a replacement holder's lease when the failing runner cleans up", async () => {
        // A runner that loses its lease mid-page must not touch the row of whoever
        // took over: the failure path is fenced on holder_id, and this test is what
        // reddens if that fence is dropped (the retryable-lease test above stays green
        // without it, because there the failing runner is still the holder).
        const db = createDb();
        const now = 5_500;
        const replacementExpiry = 999_999;
        const originalError = new Error("session discovery failed");

        await expect(
            runSessionProjectBackfill(
                db,
                async () => {
                    db.prepare(
                        `UPDATE session_project_backfill_state
                         SET holder_id = 'replacement-holder', lease_expires_at = ?
                         WHERE harness = 'opencode'`,
                    ).run(replacementExpiry);
                    throw originalError;
                },
                { holderId: "failed-holder", now: () => now },
            ),
        ).rejects.toBe(originalError);

        expect(_getSessionProjectBackfillState(db)).toMatchObject({
            status: "running",
            holder_id: "replacement-holder",
            lease_expires_at: replacementExpiry,
        });
    });

    it("completes without a recheck when sessions have no directory or project identity", async () => {
        const db = createDb();
        const directory = makeTempDir("session-project-backfill-no-identity-");
        const resolverCalls: string[] = [];

        const result = await runSessionProjectBackfill(
            db,
            [
                { sessionId: "ses-empty", directory: "" },
                { sessionId: "ses-no-identity", directory },
            ],
            {
                resolveIdentity: (path) => {
                    resolverCalls.push(path);
                    return undefined;
                },
                now: () => 6000,
            },
        );

        expect(result.status).toBe("completed");
        expect(result.unmappedSessions).toBe(2);
        expect(result.backfilledSessions).toBe(0);
        expect(result.skippedEmptyDirectories).toBe(2);
        expect(result.skippedDeadDirectories).toBe(0);
        expect(resolverCalls).toEqual([directory]);
        expect(getStoredProjectPath(db, "ses-empty")).toBeNull();
        expect(getStoredProjectPath(db, "ses-no-identity")).toBeNull();
        expect(_getSessionProjectBackfillState(db)).toMatchObject({
            status: "completed",
            lease_expires_at: null,
        });
    });

    it("yields and renews the lease during long runs", async () => {
        const db = createDb();
        let currentNow = 7000;
        const leaseExpirations: number[] = [];
        const sessions = Array.from({ length: 11 }, (_, index) => ({
            sessionId: `ses-yield-${index}`,
            directory: makeTempDir(`session-project-backfill-yield-${index}-`),
        }));

        const result = await runSessionProjectBackfill(db, sessions, {
            resolveIdentity: (directory) => `git:${directory.split("-").at(-2) ?? "x"}`,
            now: () => {
                const value = currentNow;
                currentNow += 1000;
                return value;
            },
            yieldFn: async () => {
                leaseExpirations.push(_getSessionProjectBackfillState(db)?.lease_expires_at ?? 0);
            },
        });

        expect(result.status).toBe("completed");
        expect(result.backfilledSessions).toBe(11);
        expect(leaseExpirations.length).toBeGreaterThan(1);
        expect(leaseExpirations.every((expiration) => expiration > 7000)).toBe(true);
        expect(_getSessionProjectBackfillState(db)?.status).toBe("completed");
    });

    it("pages discovery and yields while processing many sessions in one directory", async () => {
        const db = createDb();
        const directory = makeTempDir("session-project-backfill-shared-");
        const sessions = Array.from({ length: 205 }, (_, index) => ({
            sessionId: `ses-page-${String(index).padStart(3, "0")}`,
            directory,
        }));
        const pageCalls: Array<{ after: string | null; limit: number }> = [];
        let yields = 0;

        const result = await runSessionProjectBackfill(
            db,
            async (afterSessionId, limit) => {
                pageCalls.push({ after: afterSessionId, limit });
                const start =
                    afterSessionId === null
                        ? 0
                        : sessions.findIndex((session) => session.sessionId === afterSessionId) + 1;
                return sessions.slice(start, start + limit);
            },
            {
                resolveIdentity: () => "git:shared-page",
                now: () => 1,
                yieldFn: async () => {
                    await new Promise<void>((resolve) => setImmediate(resolve));
                    yields += 1;
                },
            },
        );

        expect(result.status).toBe("completed");
        expect(result.totalSessions).toBe(205);
        expect(result.backfilledSessions).toBe(205);
        expect(pageCalls.map((call) => call.limit)).toEqual([100, 100, 100]);
        expect(yields).toBeGreaterThanOrEqual(8);
    });

    it("cannot complete a lease after another holder takes ownership", async () => {
        const db = createDb();
        const directory = makeTempDir("session-project-backfill-fence-");
        const sessions = Array.from({ length: 30 }, (_, index) => ({
            sessionId: `ses-fence-${index}`,
            directory,
        }));
        let replacedHolder = false;

        const result = await runSessionProjectBackfill(db, sessions, {
            holderId: "holder-old",
            resolveIdentity: () => "git:fenced",
            yieldFn: async () => {
                if (replacedHolder) return;
                replacedHolder = true;
                db.prepare(
                    `UPDATE session_project_backfill_state
                     SET holder_id = 'holder-new', lease_expires_at = 999999999
                     WHERE harness = 'opencode'`,
                ).run();
            },
        });

        expect(result.status).toBe("lost_lease");
        expect(_getSessionProjectBackfillState(db)).toMatchObject({
            status: "running",
            holder_id: "holder-new",
        });
    });

    it("uses the default resolver seam for a git-shaped directory", async () => {
        const db = createDb();
        const directory = makeGitMetadataDirectory("session-project-backfill-git-");
        __setProjectIdentityTestHooks({
            execFileSync: returningRootCommit(DEFAULT_RESOLVER_ROOT_COMMIT),
        });

        const result = await runSessionProjectBackfill(db, [{ sessionId: "ses-git", directory }]);

        expect(result.status).toBe("completed");
        expect(result.backfilledSessions).toBe(1);
        expect(getStoredProjectPath(db, "ses-git")).toBe(`git:${DEFAULT_RESOLVER_ROOT_COMMIT}`);
    });
});
