/// <reference types="bun-types" />

import { afterEach, describe, expect, spyOn, test } from "bun:test";
import { createHash } from "node:crypto";
import { rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { _resetHarnessForTesting, setHarness } from "../../../shared/harness";
import { Database } from "../../../shared/sqlite";
import { closeQuietly } from "../../../shared/sqlite-helpers";
import { createTestTempDirFromPath } from "../../../shared/test-temp-dir";
import {
    getMemoriesByProject,
    getUnclassifiedMemoryIds,
    insertMemory,
    recordMemoryVerifications,
    setMemoryClassification,
} from "../memory";
import { indexSingleMessage } from "../message-index";
import { runMigrations } from "../migrations";
import { advanceSessionActivity } from "../session-activity";
import { recordSessionProjectIdentity } from "../session-project-storage";
import { initializeDatabase } from "../storage-db";
import { setDreamState } from "./storage-dream-state";
import {
    evaluateTaskGate,
    getDreamTaskBacklog,
    getDreamTaskBacklogs,
    identityHasProjectInput,
    SCHEDULE_ACTIVITY_WINDOW_MS,
    taskHasSchedulableInput,
} from "./task-gates";
import { formatDreamTaskBacklogs, processedDreamTaskItems } from "./task-registry";

let db: Database | null = null;

afterEach(() => {
    _resetHarnessForTesting();
    if (db) closeQuietly(db);
    db = null;
});

function freshDb(): Database {
    const database = new Database(":memory:");
    initializeDatabase(database);
    runMigrations(database);
    return database;
}

function indexedSession(
    database: Database,
    sessionId: string,
    harness: string,
    project: string,
    indexedAt: number,
): void {
    database
        .prepare(
            "INSERT INTO session_projects (session_id, harness, project_path, updated_at) VALUES (?, ?, ?, ?)",
        )
        .run(sessionId, harness, project, 1);
    database
        .prepare(
            "INSERT INTO message_history_index (session_id, harness, last_indexed_ordinal, updated_at) VALUES (?, ?, ?, ?)",
        )
        .run(sessionId, harness, 1, indexedAt);
}

describe("dream task backlog probes", () => {
    test.each([
        "opencode",
        "opencode2",
        "pi",
        "omp",
    ] as const)("retrospective counts only active-harness roots for %s, before and after a watermark", (harness) => {
        setHarness(harness);
        db = freshDb();
        const project = "git:root-scope";
        indexedSession(db, "root-ledger", harness, project, 100);
        indexedSession(db, "root-index", harness, project, 400);
        indexedSession(db, "child", harness, project, 900);
        indexedSession(db, "foreign", harness === "opencode" ? "pi" : "opencode", project, 900);
        db.prepare(
            "INSERT INTO session_meta (session_id, harness, is_subagent) VALUES (?, ?, ?)",
        ).run("root-ledger", harness, 0);
        db.prepare(
            "INSERT INTO session_meta (session_id, harness, is_subagent) VALUES (?, ?, ?)",
        ).run("child", harness, 1);
        advanceSessionActivity(db, "root-ledger", 300);
        advanceSessionActivity(db, "child", 900);
        for (const watermark of [null, 200]) {
            expect(
                getDreamTaskBacklog(db, project, "retrospective", {
                    retrospectiveWatermarkMs: watermark,
                }),
            ).toEqual({ pending: 2, total: 2 });
            expect(
                getDreamTaskBacklogs(db, project, ["retrospective"], {
                    retrospectiveWatermarkMs: watermark,
                }).retrospective,
            ).toEqual({ pending: 2, total: 2 });
            expect(
                evaluateTaskGate("retrospective", {
                    db,
                    projectIdentity: project,
                    lastRunAt: null,
                    retrospectiveWatermarkMs: watermark,
                    promotionThreshold: 3,
                }),
            ).toBe(true);
        }
        db.prepare(
            "DELETE FROM session_projects WHERE session_id IN ('root-ledger', 'root-index')",
        ).run();
        for (const watermark of [null, 200]) {
            expect(
                getDreamTaskBacklog(db, project, "retrospective", {
                    retrospectiveWatermarkMs: watermark,
                }),
            ).toEqual({ pending: 0, total: 0 });
            expect(
                evaluateTaskGate("retrospective", {
                    db,
                    projectIdentity: project,
                    lastRunAt: null,
                    retrospectiveWatermarkMs: watermark,
                    promotionThreshold: 3,
                }),
            ).toBe(false);
        }
    });

    test("display polls reuse counts across unrelated writes and expire within sixty seconds", () => {
        db = freshDb();
        const project = "git:display-backlog";
        indexedSession(db, "display-session", "opencode", project, 1);
        const clock = spyOn(Date, "now").mockReturnValue(100_000);
        const prepare = spyOn(db, "prepare");
        const read = (display = true) =>
            getDreamTaskBacklogs(db!, project, ["maintain-docs", "retrospective"], { display });
        const countQueries = () =>
            prepare.mock.calls.filter(([sql]) =>
                /SELECT COUNT\(\*\) AS cnt\s+FROM (compartments c|session_projects)/.test(sql),
            ).length;
        try {
            expect(read()["maintain-docs"]?.total).toBe(0);
            for (let poll = 0; poll < 10; poll++) {
                db.prepare(
                    "INSERT OR REPLACE INTO schema_migrations_meta(key, value) VALUES ('unrelated', ?)",
                ).run(String(poll));
                clock.mockReturnValue(100_000 + poll * 1_000);
                expect(read()["maintain-docs"]?.total).toBe(0);
            }
            expect(countQueries()).toBe(3);
            db.prepare(
                "INSERT INTO compartments (session_id, sequence, start_message, end_message, title, content, created_at) VALUES (?, 1, 1, 1, 'new', 'summary', 1)",
            ).run("display-session");
            // Scheduling is exact even while a display snapshot is still fresh.
            expect(read(false)["maintain-docs"]?.total).toBe(1);
            clock.mockReturnValue(159_999);
            const snapshot = read();
            expect(snapshot["maintain-docs"]?.total).toBe(0);
            snapshot["maintain-docs"]!.total = 999;
            expect(read()["maintain-docs"]?.total).toBe(0);
            clock.mockReturnValue(160_000);
            expect(read()["maintain-docs"]?.total).toBe(1);
            expect(countQueries()).toBe(9);
        } finally {
            prepare.mockRestore();
            clock.mockRestore();
        }
    });

    test("an empty task registry returns without requiring memory tables", () => {
        db = new Database(":memory:");
        expect(getDreamTaskBacklogs(db, "empty", [])).toEqual({});
    });

    test("backlog memo distinguishes non-finite watermarks from null", () => {
        db = freshDb();
        db.prepare(
            "INSERT INTO session_projects (session_id, harness, project_path, updated_at) VALUES (?, ?, ?, ?)",
        ).run("watermark-session", "opencode", "watermark-project", 1);
        for (const value of [Number.POSITIVE_INFINITY, Number.NaN, null]) {
            const options = { retrospectiveWatermarkMs: value };
            expect(
                getDreamTaskBacklogs(db, "watermark-project", ["retrospective"], options)
                    .retrospective,
            ).toEqual(getDreamTaskBacklog(db, "watermark-project", "retrospective", options));
        }
    });
    test("backlog memo observes own and external writes, isolates handles and does not retain caller mutations", () => {
        const dir = createTestTempDirFromPath(join(tmpdir(), "backlog-cache-"));
        const reader = new Database(join(dir, "copy.db"));
        initializeDatabase(reader);
        runMigrations(reader);
        const writer = new Database(join(dir, "copy.db"));
        const other = freshDb();
        const project = "git:backlog-cache";
        const read = (database: Database) =>
            getDreamTaskBacklogs(database, project, ["map-memories"]);
        const add = (database: Database, content: string) =>
            insertMemory(database, { projectPath: project, category: "ARCHITECTURE", content });
        try {
            add(reader, "first");
            const first = read(reader);
            expect(first["map-memories"]).toEqual({ pending: 1, total: 1 });
            if (first["map-memories"]) first["map-memories"].total = 999;
            expect(read(reader)["map-memories"]).toEqual({ pending: 1, total: 1 });
            add(reader, "second");
            expect(read(reader)["map-memories"]).toEqual({ pending: 2, total: 2 });
            add(writer, "third");
            expect(read(reader)["map-memories"]).toEqual({ pending: 3, total: 3 });
            expect(read(other)["map-memories"]).toEqual({ pending: 0, total: 0 });
        } finally {
            reader.close();
            writer.close();
            other.close();
            rmSync(dir, { recursive: true, force: true });
        }
    });

    test("backlog memo bypasses expiring pools even when no database write occurs", () => {
        db = freshDb();
        const originalNow = Date.now;
        try {
            Date.now = () => 1000;
            insertMemory(db, {
                projectPath: "git:expiry-cache",
                category: "ARCHITECTURE",
                content: "expires",
                expiresAt: 2000,
            });
            expect(
                getDreamTaskBacklogs(db, "git:expiry-cache", ["map-memories"])["map-memories"],
            ).toEqual({ pending: 1, total: 1 });
            Date.now = () => 2000;
            expect(
                getDreamTaskBacklogs(db, "git:expiry-cache", ["map-memories"])["map-memories"],
            ).toEqual({ pending: 0, total: 0 });
        } finally {
            Date.now = originalNow;
        }
    });

    test.each([
        "time",
        "text",
        "category",
    ] as const)("a deferred mapping only opens the gate and backlog when %s makes it eligible", (reset) => {
        db = freshDb();
        const project = "git:map-retry-gate";
        let now = Date.now();
        const clock = spyOn(Date, "now").mockImplementation(() => now);
        try {
            const content = "Mapping will try again once eligible.";
            const memory = insertMemory(db, {
                projectPath: project,
                category: "ARCHITECTURE",
                content,
            });
            const context = {
                db,
                projectIdentity: project,
                lastRunAt: null,
                promotionThreshold: 3,
            };
            const deferUntil = now + 3_600_000;
            setDreamState(
                db,
                `map-memories:retry:${project}`,
                JSON.stringify({
                    [memory.id]: {
                        content: createHash("sha256")
                            .update(`ARCHITECTURE\n${content}`)
                            .digest("hex"),
                        failures: 2,
                        deferUntil,
                    },
                }),
            );
            const backlog = () =>
                getDreamTaskBacklogs(db!, project, ["map-memories"])["map-memories"];
            expect(backlog()).toEqual({ pending: 0, total: 1 });
            expect(evaluateTaskGate("map-memories", context)).toBe(false);

            if (reset === "time") {
                now = deferUntil - 1;
                expect(backlog()).toEqual({ pending: 0, total: 1 });
                now = deferUntil;
            } else if (reset === "text") {
                db.prepare("UPDATE memories SET content = ? WHERE id = ?").run(
                    `${content} Edited.`,
                    memory.id,
                );
            } else {
                db.prepare("UPDATE memories SET category = ? WHERE id = ?").run(
                    "PROJECT_RULES",
                    memory.id,
                );
            }
            expect(backlog()).toEqual({ pending: 1, total: 1 });
            expect(evaluateTaskGate("map-memories", context)).toBe(true);
        } finally {
            clock.mockRestore();
        }
    });
    test("map and classify probes match seeded candidate counts", () => {
        db = freshDb();
        const projectIdentity = "/repo/project";
        const first = insertMemory(db, {
            projectPath: projectIdentity,
            category: "PROJECT_RULES",
            content: "Keep the first memory mapped.",
        });
        insertMemory(db, {
            projectPath: projectIdentity,
            category: "ARCHITECTURE",
            content: "The second memory still needs mapping and classification.",
        });
        recordMemoryVerifications(db, first.id, ["src/first.ts"], Date.now());

        expect(getDreamTaskBacklog(db, projectIdentity, "map-memories")).toEqual({
            pending: 1,
            total: 2,
        });
        for (let index = 0; index < 8; index += 1) {
            const memory = insertMemory(db, {
                projectPath: projectIdentity,
                category: "PROJECT_RULES",
                content: `An existing classified rule ${index}.`,
            });
            setMemoryClassification(db, memory.id, { importance: 70 });
        }
        expect(getDreamTaskBacklog(db, projectIdentity, "classify-memories")).toEqual({
            pending: 2,
            total: 10,
        });

        setMemoryClassification(db, first.id, { importance: 80 });
        expect(getDreamTaskBacklog(db, projectIdentity, "classify-memories")).toEqual({
            pending: 1,
            total: 10,
        });
    });

    test("uses the executor's live pool for reporter backlog counts", () => {
        db = freshDb();
        const projectIdentity = "/repo/expiry-backlog";
        const now = Date.now();

        const classifiedLive = insertMemory(db, {
            projectPath: projectIdentity,
            category: "ARCHITECTURE",
            content: "A classified live memory.",
        });
        setMemoryClassification(db, classifiedLive.id, { importance: 70 });
        for (let index = 0; index < 2; index += 1) {
            insertMemory(db, {
                projectPath: projectIdentity,
                category: "PROJECT_RULES",
                content: `Unclassified live memory ${index}.`,
            });
        }
        const expiredActive = [];
        for (let index = 0; index < 3; index += 1) {
            expiredActive.push(
                insertMemory(db, {
                    projectPath: projectIdentity,
                    category: "KNOWN_ISSUES",
                    content: `Expired active memory ${index}.`,
                    expiresAt: now - 1,
                }),
            );
        }
        recordMemoryVerifications(db, classifiedLive.id, ["src/live.ts"], 0);
        recordMemoryVerifications(db, expiredActive[0]!.id, ["src/expired.ts"], 0);

        const sidebarSqlCount = (
            db
                .prepare(
                    `SELECT COUNT(*) AS count FROM memories
                      WHERE project_path = ?
                        AND status IN ('active','permanent')
                        AND classified_at IS NULL`,
                )
                .get(projectIdentity) as { count: number }
        ).count;
        const liveIds = getMemoriesByProject(db, projectIdentity).map((memory) => memory.id);
        const executorCandidates = getUnclassifiedMemoryIds(db, liveIds);
        const expiredActiveCount = (
            db
                .prepare(
                    `SELECT COUNT(*) AS count FROM memories
                      WHERE project_path = ?
                        AND status = 'active'
                        AND expires_at IS NOT NULL
                        AND expires_at <= ?`,
                )
                .get(projectIdentity, now) as { count: number }
        ).count;

        expect(sidebarSqlCount).toBe(5);
        expect(expiredActiveCount).toBe(3);
        expect(executorCandidates).toHaveLength(2);
        expect(getDreamTaskBacklog(db, projectIdentity, "map-memories")).toEqual({
            pending: 2,
            total: 3,
        });
        expect(getDreamTaskBacklog(db, projectIdentity, "verify")).toEqual({
            pending: 1,
            total: 1,
        });
        expect(getDreamTaskBacklog(db, projectIdentity, "verify-broad")).toEqual({
            pending: 1,
            total: 1,
        });
        const curateBacklog = getDreamTaskBacklog(db, projectIdentity, "curate");
        expect(curateBacklog).toEqual({
            pending: 2,
            total: 2,
            category: "PROJECT_RULES",
        });
        expect(formatDreamTaskBacklogs({ curate: curateBacklog }, ["curate"])).toBe(
            "- curate: PROJECT_RULES (2)",
        );
        expect(getDreamTaskBacklog(db, projectIdentity, "compress-cues")).toEqual({
            pending: 3,
            total: 3,
        });
        for (let index = 0; index < 7; index += 1) {
            const memory = insertMemory(db, {
                projectPath: projectIdentity,
                category: "ARCHITECTURE",
                content: `An existing classified architecture memory ${index}.`,
            });
            setMemoryClassification(db, memory.id, { importance: 70 });
        }
        expect(getDreamTaskBacklog(db, projectIdentity, "classify-memories")).toEqual({
            pending: executorCandidates.length,
            total: 10,
        });
    });

    test("verify probe counts only mapped memories that are still unverified", () => {
        db = freshDb();
        const projectIdentity = "/repo/project";
        const pending = insertMemory(db, {
            projectPath: projectIdentity,
            category: "PROJECT_RULES",
            content: "This mapped memory still needs verification.",
        });
        const verified = insertMemory(db, {
            projectPath: projectIdentity,
            category: "ARCHITECTURE",
            content: "This mapped memory has already been verified.",
        });
        recordMemoryVerifications(db, pending.id, ["src/pending.ts"], Date.now());
        recordMemoryVerifications(db, verified.id, ["src/verified.ts"], Date.now());
        db.prepare("UPDATE memory_verifications SET verified_at = ? WHERE memory_id = ?").run(
            0,
            pending.id,
        );

        expect(getDreamTaskBacklog(db, projectIdentity, "verify")).toEqual({
            pending: 1,
            total: 2,
        });
    });

    test("uses persisted task watermarks unless an explicit value is supplied", () => {
        db = freshDb();
        const project = "/repo/watermarks";
        db.prepare(
            "INSERT INTO session_projects (session_id, harness, project_path, updated_at) VALUES (?, ?, ?, ?)",
        ).run("old", "opencode", project, 100);
        db.prepare(
            "INSERT INTO session_projects (session_id, harness, project_path, updated_at) VALUES (?, ?, ?, ?)",
        ).run("new", "opencode", project, 300);
        db.prepare(
            "INSERT INTO task_schedule_state (project_path, task, retrospective_watermark_ms, last_run_at) VALUES (?, ?, ?, ?)",
        ).run(project, "retrospective", 200, null);
        advanceSessionActivity(db, "old", 100);
        advanceSessionActivity(db, "new", 300);
        expect(getDreamTaskBacklog(db, project, "retrospective").pending).toBe(1);
        expect(
            getDreamTaskBacklog(db, project, "retrospective", { retrospectiveWatermarkMs: null })
                .pending,
        ).toBe(2);
        expect(
            getDreamTaskBacklog(db, project, "retrospective", { retrospectiveWatermarkMs: 200 })
                .pending,
        ).toBe(1);
        db.prepare(
            "UPDATE task_schedule_state SET retrospective_watermark_ms = ? WHERE project_path = ? AND task = ?",
        ).run(300, project, "retrospective");
        expect(getDreamTaskBacklog(db, project, "retrospective").pending).toBe(0);

        db.prepare(
            "INSERT INTO session_projects (session_id, harness, project_path, updated_at) VALUES (?, ?, ?, ?)",
        ).run("docs-session", "opencode", project, 500);
        db.prepare(
            "INSERT INTO compartments (session_id, sequence, start_message, end_message, title, content, created_at) VALUES (?, ?, ?, ?, ?, ?, ?)",
        ).run("docs-session", 1, 0, 1, "old doc", "old", 100);
        db.prepare(
            "INSERT INTO compartments (session_id, sequence, start_message, end_message, title, content, created_at) VALUES (?, ?, ?, ?, ?, ?, ?)",
        ).run("docs-session", 2, 2, 3, "new doc", "new", 300);
        db.prepare(
            "INSERT INTO task_schedule_state (project_path, task, last_run_at) VALUES (?, ?, ?)",
        ).run(project, "maintain-docs", 200);
        expect(getDreamTaskBacklog(db, project, "maintain-docs").pending).toBe(1);
        expect(getDreamTaskBacklog(db, project, "maintain-docs", { lastRunAt: null }).pending).toBe(
            2,
        );
    });

    test("SDK retrospective backlog uses indexed activity without a ledger", () => {
        db = freshDb();
        const project = "git:bridge-backlog";
        indexedSession(db, "old", "opencode", project, 100);
        indexedSession(db, "at-watermark", "opencode", project, 200);
        indexedSession(db, "fresh", "opencode", project, 300);
        indexedSession(db, "newest", "opencode", project, 400);
        indexedSession(db, "foreign", "opencode", "git:other", 500);
        // Binding changes without messages are not session activity.
        db.prepare(
            "INSERT INTO session_projects (session_id, harness, project_path, updated_at) VALUES (?, ?, ?, ?)",
        ).run("unindexed", "opencode", project, 9999);
        db.prepare(
            "INSERT INTO task_schedule_state (project_path, task, retrospective_watermark_ms) VALUES (?, ?, ?)",
        ).run(project, "retrospective", 200);

        expect(getDreamTaskBacklog(db, project, "retrospective")).toEqual({ pending: 2, total: 2 });
        expect(getDreamTaskBacklogs(db, project, ["retrospective"]).retrospective).toEqual({
            pending: 2,
            total: 2,
        });
        // A bounded scan must leave the later session pending, rather than report zero.
        expect(
            getDreamTaskBacklog(db, project, "retrospective", {
                retrospectiveWatermarkMs: 300,
            }),
        ).toEqual({ pending: 1, total: 1 });
        expect(
            getDreamTaskBacklog(db, project, "retrospective", {
                retrospectiveWatermarkMs: 400,
            }),
        ).toEqual({ pending: 0, total: 0 });
    });

    test("Pi retrospective backlog keeps ledger precision with mixed indexed sessions", () => {
        setHarness("pi");
        db = freshDb();
        const project = "git:pi-backlog";
        indexedSession(db, "idle-pi", "pi", project, 9999);
        indexedSession(db, "active-pi", "pi", project, 100);
        indexedSession(db, "bridge", "hermes", project, 300);
        advanceSessionActivity(db, "idle-pi", 200);
        advanceSessionActivity(db, "active-pi", 300);

        expect(
            getDreamTaskBacklog(db, project, "retrospective", {
                retrospectiveWatermarkMs: 200,
            }),
        ).toEqual({ pending: 1, total: 1 });
        expect(
            getDreamTaskBacklog(db, project, "retrospective", {
                retrospectiveWatermarkMs: 300,
            }),
        ).toEqual({ pending: 0, total: 0 });
    });

    test("processed count is the start-to-end backlog reduction", () => {
        expect(processedDreamTaskItems(17, 5)).toBe(12);
        expect(processedDreamTaskItems(5, 7)).toBe(0);
    });
});

describe("evaluateTaskGate", () => {
    test("SDK retrospective scheduling retains old bindings with fresh indexed activity", () => {
        db = freshDb();
        const project = "git:bridge-schedule";
        const now = SCHEDULE_ACTIVITY_WINDOW_MS + 200;
        indexedSession(db, "bridge", "opencode", project, 200);
        expect(taskHasSchedulableInput("retrospective", db, project, now)).toBe(false);
        expect(identityHasProjectInput(db, project, now)).toBe(false);
        db.prepare("UPDATE message_history_index SET updated_at = 300 WHERE session_id = ?").run(
            "bridge",
        );
        expect(taskHasSchedulableInput("retrospective", db, project, now)).toBe(true);
        expect(identityHasProjectInput(db, project, now)).toBe(true);
    });

    test("SDK retrospective gate reopens on indexed turns without host events", () => {
        db = freshDb();
        const projectIdentity = "git:bridge-gate";
        const originalNow = Date.now;
        const context = {
            db,
            projectIdentity,
            lastRunAt: 9999,
            retrospectiveWatermarkMs: 200,
            promotionThreshold: 3,
        };
        try {
            Date.now = () => 100;
            recordSessionProjectIdentity(db, "bridge", projectIdentity);
            Date.now = () => 300;
            recordSessionProjectIdentity(db, "bridge", projectIdentity);
            indexSingleMessage(db, "bridge", {
                id: "first",
                ordinal: 1,
                role: "user",
                parts: [{ type: "text", text: "First turn" }],
                createdAt: 300,
            });
            expect(
                db
                    .prepare("SELECT updated_at FROM session_projects WHERE session_id = ?")
                    .get("bridge"),
            ).toEqual({ updated_at: 100 });
            expect(
                db
                    .prepare(
                        "SELECT 1 FROM schema_migrations_meta WHERE key LIKE 'retrospective_activity:%'",
                    )
                    .get(),
            ).toBeNull();
            expect(evaluateTaskGate("retrospective", context)).toBe(true);
            // One index write changes the row more than once, and each change raises its time
            // by at least a millisecond, also while the clock stands still.
            const indexed = db
                .prepare("SELECT updated_at FROM message_history_index WHERE session_id = ?")
                .get("bridge") as { updated_at: number };
            expect(indexed.updated_at).toBeLessThan(400);
            context.retrospectiveWatermarkMs = indexed.updated_at;
            expect(evaluateTaskGate("retrospective", context)).toBe(false);

            Date.now = () => 400;
            const second = {
                id: "second",
                ordinal: 2,
                role: "user",
                parts: [{ type: "text", text: "Second turn" }],
                createdAt: 400,
            };
            indexSingleMessage(db, "bridge", second, undefined, undefined, undefined, "first");
            expect(evaluateTaskGate("retrospective", context)).toBe(true);
        } finally {
            Date.now = originalNow;
        }
    });

    test("Pi retrospective gate prefers ledger timestamps over index maintenance", () => {
        setHarness("pi");
        db = freshDb();
        const projectIdentity = "git:pi-gate";
        indexedSession(db, "pi-session", "pi", projectIdentity, 9999);
        advanceSessionActivity(db, "pi-session", 200);
        const context = {
            db,
            projectIdentity,
            lastRunAt: 9999,
            retrospectiveWatermarkMs: 200,
            promotionThreshold: 3,
        };
        expect(evaluateTaskGate("retrospective", context)).toBe(false);
        advanceSessionActivity(db, "pi-session", 201);
        expect(evaluateTaskGate("retrospective", context)).toBe(true);
        context.retrospectiveWatermarkMs = 201;
        expect(evaluateTaskGate("retrospective", context)).toBe(false);
    });

    test("classify-memories gates on the live pool irrespective of the last run time", () => {
        db = freshDb();
        const projectIdentity = "/repo/project";
        expect(
            evaluateTaskGate("classify-memories", {
                db,
                projectIdentity,
                lastRunAt: null,
                promotionThreshold: 3,
            }),
        ).toBe(false);

        for (let index = 0; index < 10; index += 1) {
            insertMemory(db, {
                projectPath: projectIdentity,
                category: "PROJECT_RULES",
                content: `A live project rule ${index}.`,
            });
        }

        expect(
            evaluateTaskGate("classify-memories", {
                db,
                projectIdentity,
                lastRunAt: Date.now(),
                promotionThreshold: 3,
            }),
        ).toBe(true);
    });

    test("classify-memories gate stays closed below the ten-live-memory floor", () => {
        db = freshDb();
        const projectIdentity = "/repo/classify-gate-floor";
        const context = { db, projectIdentity, lastRunAt: null, promotionThreshold: 3 };
        for (let index = 0; index < 9; index += 1) {
            const memory = insertMemory(db, {
                projectPath: projectIdentity,
                category: "PROJECT_RULES",
                content: `Already classified rule ${index}.`,
            });
            setMemoryClassification(db, memory.id, { importance: 70 });
        }
        expect(evaluateTaskGate("classify-memories", context)).toBe(false);

        insertMemory(db, {
            projectPath: projectIdentity,
            category: "PROJECT_RULES",
            content: "The tenth live memory is awaiting classification.",
        });
        expect(evaluateTaskGate("classify-memories", context)).toBe(true);
    });

    test("classify-memories backlog excludes pools below the ten-live-memory floor", () => {
        db = freshDb();
        const project = "/repo/classify-backlog-floor";
        for (let index = 0; index < 8; index += 1) {
            const memory = insertMemory(db, {
                projectPath: project,
                category: "PROJECT_RULES",
                content: `Already classified rule ${index}.`,
            });
            setMemoryClassification(db, memory.id, { importance: 70 });
        }
        insertMemory(db, {
            projectPath: project,
            category: "PROJECT_RULES",
            content: "One live memory is awaiting classification.",
        });
        insertMemory(db, {
            projectPath: project,
            category: "PROJECT_RULES",
            content: "An expired memory does not count toward the floor.",
            expiresAt: Date.now() - 1,
        });
        expect(
            getDreamTaskBacklogs(db, project, ["classify-memories"])["classify-memories"],
        ).toEqual({
            pending: 0,
            total: 9,
        });

        const tenth = insertMemory(db, {
            projectPath: project,
            category: "PROJECT_RULES",
            content: "The tenth live memory has already been classified.",
        });
        setMemoryClassification(db, tenth.id, { importance: 70 });
        expect(
            getDreamTaskBacklogs(db, project, ["classify-memories"])["classify-memories"],
        ).toEqual({
            pending: 1,
            total: 10,
        });
    });

    test("only curate opens the memory lease for an expired-only pool", () => {
        db = freshDb();
        const projectIdentity = "/repo/expired-only";
        insertMemory(db, {
            projectPath: projectIdentity,
            category: "KNOWN_ISSUES",
            content: "An expired legacy issue needs a lifecycle transition, not task work.",
            expiresAt: Date.now() - 1,
        });
        const context = {
            db,
            projectIdentity,
            lastRunAt: null,
            promotionThreshold: 3,
        };

        expect(getDreamTaskBacklog(db, projectIdentity, "classify-memories")).toEqual({
            pending: 0,
            total: 0,
        });
        expect(evaluateTaskGate("map-memories", context)).toBe(false);
        expect(evaluateTaskGate("verify", context)).toBe(false);
        expect(evaluateTaskGate("verify-broad", context)).toBe(false);
        expect(evaluateTaskGate("compress-cues", context)).toBe(false);
        expect(evaluateTaskGate("classify-memories", context)).toBe(false);
        expect(evaluateTaskGate("curate", context)).toBe(true);
    });

    test("retrospective gates on the CONTENT watermark, not lastRunAt", () => {
        db = freshDb();
        const projectIdentity = "/repo/project";
        db.prepare(
            "INSERT INTO session_projects (session_id, harness, project_path, updated_at) VALUES (?, ?, ?, ?)",
        ).run("s1", "opencode", projectIdentity, 200);
        advanceSessionActivity(db, "s1", 200);

        // Never scanned → runs.
        expect(
            evaluateTaskGate("retrospective", {
                db,
                projectIdentity,
                lastRunAt: null,
                retrospectiveWatermarkMs: null,
                promotionThreshold: 3,
            }),
        ).toBe(true);
        // Message activity newer than watermark runs even if lastRunAt is newer.
        expect(
            evaluateTaskGate("retrospective", {
                db,
                projectIdentity,
                lastRunAt: 9999,
                retrospectiveWatermarkMs: 100,
                promotionThreshold: 3,
            }),
        ).toBe(true);
        // Watermark at/after the last message → nothing new → skip.
        expect(
            evaluateTaskGate("retrospective", {
                db,
                projectIdentity,
                lastRunAt: null,
                retrospectiveWatermarkMs: 300,
                promotionThreshold: 3,
            }),
        ).toBe(false);
    });
});
