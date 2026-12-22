import { drainNotifications } from "../../shared/rpc-notifications";
import { createTestTempDirFromPath } from "../../shared/test-temp-dir";
/// <reference types="bun-types" />

import { afterEach, beforeEach, describe, expect, it, jest, mock, spyOn } from "bun:test";
import { createHash } from "node:crypto";
import { mkdirSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import {
    appendCompartments,
    getCompartments,
    getLastCompartmentEndMessage,
} from "../../features/magic-context/compartment-storage";
import {
    closeDatabase,
    getOrCreateSessionMeta,
    insertTag,
    openDatabase,
    updateSessionMeta,
} from "../../features/magic-context/storage";
import { DRAIN_WINDOW_MS } from "../../features/magic-context/storage-meta-persisted";
import type { PluginContext } from "../../plugin/types";
import * as logger from "../../shared/logger";
import { Database } from "../../shared/sqlite";
import { closeQuietly } from "../../shared/sqlite-helpers";
import * as runner from "./compartment-runner";
import { getActiveCompartmentRun, registerActiveCompartmentRun } from "./compartment-runner";
import { checkCompartmentTrigger } from "./compartment-trigger";
import type { ProtectedTailBoundarySnapshot } from "./protected-tail-boundary";
import { createDefaultBoundarySnapshotForTests } from "./protected-tail-boundary";
import * as rawHistory from "./read-session-chunk";
import { __ignoredNotificationTest } from "./send-session-notification";
import {
    HISTORIAN_INLINE_JOIN_BUDGET_MS,
    historianJoinFailClosedMessage,
    resolveHistorianInlineJoinBudget,
    runCompartmentPhase,
} from "./transform-compartment-phase";

function createOpenCodeDb(
    sessionId: string,
    messages: Array<{ id: string; role: string; text: string }>,
): void {
    const dbPath = join(process.env.XDG_DATA_HOME!, "opencode", "opencode.db");
    mkdirSync(dirname(dbPath), { recursive: true });
    const db = new Database(dbPath);
    try {
        db.exec(`
            CREATE TABLE IF NOT EXISTS message (
                id TEXT PRIMARY KEY,
                session_id TEXT NOT NULL,
                time_created INTEGER NOT NULL,
                time_updated INTEGER NOT NULL,
                data TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS part (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                message_id TEXT NOT NULL,
                session_id TEXT NOT NULL,
                time_created INTEGER NOT NULL,
                time_updated INTEGER NOT NULL,
                data TEXT NOT NULL
            );
        `);
        const insertMessage = db.prepare(
            "INSERT INTO message (id, session_id, time_created, time_updated, data) VALUES (?, ?, ?, ?, ?)",
        );
        const insertPart = db.prepare(
            "INSERT INTO part (message_id, session_id, time_created, time_updated, data) VALUES (?, ?, ?, ?, ?)",
        );
        messages.forEach((m, idx) => {
            const ts = idx + 1;
            insertMessage.run(
                m.id,
                sessionId,
                ts,
                ts,
                JSON.stringify({ id: m.id, role: m.role, sessionID: sessionId }),
            );
            insertPart.run(m.id, sessionId, ts, ts, JSON.stringify({ type: "text", text: m.text }));
        });
    } finally {
        closeQuietly(db);
    }
}

let tempDir: string | undefined;
const originalXdgDataHome = process.env.XDG_DATA_HOME;

beforeEach(() => {
    tempDir = createTestTempDirFromPath(join(tmpdir(), "mc-compartment-phase-"));
    process.env.XDG_DATA_HOME = tempDir;
    __ignoredNotificationTest.setHoldDetector(() => false);
});

afterEach(() => {
    __ignoredNotificationTest.reset();
    closeDatabase();
    if (originalXdgDataHome === undefined) delete process.env.XDG_DATA_HOME;
    else process.env.XDG_DATA_HOME = originalXdgDataHome;
    if (tempDir)
        try {
            rmSync(tempDir, { recursive: true, force: true, maxRetries: 10, retryDelay: 100 });
        } catch {
            /* Ignore EBUSY on Windows */
        }
});

describe("runCompartmentPhase boundary handoff", () => {
    it("spent drain budget suppresses a firing trigger and all compartment startup work until reset", async () => {
        const sessionId = "ses-spent-drain-hot-path";
        const raw = [
            { id: "m1", role: "user", text: "a ".repeat(3500) },
            { id: "m2", role: "assistant", text: "done" },
            { id: "m3", role: "user", text: "b ".repeat(3500) },
            { id: "m4", role: "assistant", text: "done" },
            { id: "m5", role: "user", text: "c ".repeat(3500) },
            { id: "m6", role: "assistant", text: "done" },
            ...Array.from({ length: 5 }, (_, i) => ({
                id: `m${i + 7}`,
                role: "user",
                text: "protected",
            })),
        ];
        createOpenCodeDb(sessionId, raw);
        const db = openDatabase();
        for (const [i, id] of ["m1", "m3", "m5"].entries())
            insertTag(db, sessionId, id, "message", 3500, i + 1);
        const usage = { percentage: 25, inputTokens: 50_000 };
        const trigger = () =>
            checkCompartmentTrigger(
                db,
                sessionId,
                getOrCreateSessionMeta(db, sessionId),
                usage,
                25,
                65,
                1000,
                undefined,
                undefined,
                undefined,
                200_000,
            );
        expect(trigger().shouldFire).toBe(true);
        const startedAt = Date.now();
        db.prepare(
            "UPDATE session_meta SET protected_tail_drain_window_started_at = ?, protected_tail_drain_tokens = 500000 WHERE session_id = ?",
        ).run(startedAt, sessionId);
        const start = spyOn(runner, "startCompartmentAgent").mockImplementation(() => {});
        const prime = spyOn(rawHistory, "primeTailRawMessageCache");
        const log = spyOn(logger, "sessionLog");
        const messages = raw.map((m) => ({
            info: { id: m.id, role: m.role },
            parts: [{ type: "text", text: m.text }],
        }));
        const bytes = JSON.stringify(messages);
        const phase = (intent: boolean) =>
            runCompartmentPhase({
                canRunCompartments: true,
                fullFeatureMode: true,
                sessionMeta: { compartmentInProgress: intent },
                contextUsage: usage,
                boundaryContextLimit: 200_000,
                boundaryExecuteThresholdPercentage: 65,
                boundaryUsage: usage,
                boundaryUsageSource: "live",
                db,
                sessionId,
                resolvedSessionId: sessionId,
                historianChunkTokens: 20_000,
                language: "zh",
                compartmentDirectory: "/tmp",
                messages,
                coveredInstructions: [],
                pendingCompartmentInjection: null,
                deferredHistoryRefreshSessions: new Set(),
                client: {} as PluginContext["client"],
            });
        try {
            for (let i = 0; i < 3; i++) {
                const decision = trigger();
                expect(decision.shouldFire).toBe(false);
                await phase(decision.shouldFire);
                expect(JSON.stringify(messages)).toBe(bytes);
            }
            // Recovery and mode transitions can leave an intent without going through the trigger.
            updateSessionMeta(db, sessionId, { compartmentInProgress: true });
            expect((await phase(true)).compartmentInProgress).toBe(false);
            expect(getOrCreateSessionMeta(db, sessionId).compartmentInProgress).toBe(false);
            expect(start).not.toHaveBeenCalled();
            expect(prime).not.toHaveBeenCalled();
            expect(
                log.mock.calls.filter(
                    ([id, text]) => id === sessionId && String(text).includes("next eligible at"),
                ),
            ).toHaveLength(1);
            expect(
                log.mock.calls.some(([, text]) =>
                    String(text).includes(new Date(startedAt + DRAIN_WINDOW_MS).toISOString()),
                ),
            ).toBe(true);
            db.prepare(
                "UPDATE session_meta SET protected_tail_drain_window_started_at = ? WHERE session_id = ?",
            ).run(Date.now() - DRAIN_WINDOW_MS, sessionId);
            const resumed = trigger();
            expect(resumed.shouldFire).toBe(true);
            await phase(resumed.shouldFire);
            expect(start).toHaveBeenCalledTimes(1);
            expect(start.mock.calls[0]?.[0]?.language).toBe("zh");
        } finally {
            start.mockRestore();
            prime.mockRestore();
            log.mockRestore();
        }
    });

    it("ordinary compartment phase returns before raw-history startup even without a trigger snapshot", async () => {
        const sessionId = "ses-deferred-compartment-startup";
        createOpenCodeDb(
            sessionId,
            Array.from({ length: 12 }, (_, i) => ({
                id: `m${i}`,
                role: i % 2 ? "assistant" : "user",
                text: "history",
            })),
        );
        const db = openDatabase();
        const prime = spyOn(rawHistory, "primeTailRawMessageCache");
        try {
            const result = await runCompartmentPhase({
                canRunCompartments: true,
                fullFeatureMode: true,
                sessionMeta: { compartmentInProgress: true },
                contextUsage: { percentage: 25 },
                boundaryContextLimit: 200_000,
                boundaryExecuteThresholdPercentage: 65,
                boundaryUsage: { percentage: 25, inputTokens: 50_000 },
                boundaryUsageSource: "live",
                db,
                sessionId,
                resolvedSessionId: sessionId,
                historianChunkTokens: 20_000,
                compartmentDirectory: "/tmp",
                messages: [],
                coveredInstructions: [],
                pendingCompartmentInjection: null,
                deferredHistoryRefreshSessions: new Set(),
                client: {} as PluginContext["client"],
            });
            expect(result.awaitedCompartmentRun).toBe(false);
            expect(getActiveCompartmentRun(sessionId)).toBeDefined();
            expect(prime).not.toHaveBeenCalled();
            await getActiveCompartmentRun(sessionId)?.promise;
            expect(prime).toHaveBeenCalledTimes(1);
        } finally {
            prime.mockRestore();
        }
    });

    it("reuses the trigger boundary anchor without rereading the compartment row", async () => {
        const sessionId = "ses-boundary-handoff";
        createOpenCodeDb(
            sessionId,
            Array.from({ length: 6 }, (_, index) => ({
                id: `m${index + 1}`,
                role: index % 2 === 0 ? "user" : "assistant",
                text: `message ${index + 1}`,
            })),
        );
        const realDb = openDatabase();
        appendCompartments(realDb, sessionId, [
            {
                sequence: 1,
                startMessage: 1,
                endMessage: 2,
                startMessageId: "m1",
                endMessageId: "m2",
                title: "one",
                content: "summary",
            },
        ]);
        const preparedSql: string[] = [];
        const db = new Proxy(realDb, {
            get(target, prop, receiver) {
                if (prop === "prepare") {
                    return (sql: string) => {
                        preparedSql.push(sql);
                        return target.prepare.call(target, sql);
                    };
                }
                const value = Reflect.get(target, prop, receiver);
                return typeof value === "function" ? value.bind(target) : value;
            },
        }) as typeof realDb;
        const input = [{ info: { id: "m6", role: "assistant" }, parts: [] }];
        const run = async () => {
            const messages = structuredClone(input);
            await runCompartmentPhase({
                canRunCompartments: true,
                fullFeatureMode: true,
                sessionMeta: { compartmentInProgress: true },
                contextUsage: { percentage: 20 },
                boundaryContextLimit: 12_000,
                boundaryExecuteThresholdPercentage: 65,
                boundaryUsage: { percentage: 20, inputTokens: 1_000 },
                boundaryUsageSource: "live",
                db,
                sessionId,
                resolvedSessionId: sessionId,
                historianChunkTokens: 25_000,
                compartmentDirectory: "/tmp",
                messages: messages as never,
                coveredInstructions: [],
                pendingCompartmentInjection: null,
                deferredHistoryRefreshSessions: new Set(),
                preResolvedBoundarySnapshot: {
                    ...createDefaultBoundarySnapshotForTests(sessionId),
                    mode: "transform-force",
                    offset: 3,
                    lastCompartmentEndMessageId: "m2",
                    protectedTailStart: 5,
                    eligibleEndOrdinal: 5,
                    rawMessageCountAtTrigger: 6,
                },
            });
            return messages;
        };
        const first = await run();
        const second = await run();
        const digest = (value: unknown) =>
            createHash("sha256").update(JSON.stringify(value)).digest("hex");

        expect(digest(second)).toBe(digest(first));
        expect(
            preparedSql.some(
                (sql) =>
                    sql.includes("MAX(end_message)") ||
                    (sql.includes("SELECT end_message_id") && sql.includes("ORDER BY sequence")),
            ),
        ).toBe(false);
    });
});

describe("runCompartmentPhase - 95% emergency notification idempotency", () => {
    afterEach(() => jest.useRealTimers());

    // High pressure may survive many transform passes. Publish one RPC status
    // per active historian run, never a user row that could extend that run.
    it("sends the 95% comparting notification at most once per active compartment run", async () => {
        const sessionId = "ses-notification-guard";

        // Create an OpenCode DB with enough messages so hasEligibleHistoryForCompartment
        // returns true (need raw history beyond any existing compartment end).
        createOpenCodeDb(
            sessionId,
            Array.from({ length: 12 }, (_, i) => ({
                id: `m-${i + 1}`,
                role: i % 2 === 0 ? "user" : "assistant",
                text: `message ${i + 1}`,
            })),
        );

        const db = openDatabase();

        // A status update must never call the prompt transport.
        const promptMock = mock(async () => ({ data: {} }));
        const client = {
            session: {
                prompt: promptMock,
            },
        } as unknown as PluginContext["client"];

        // Register a never-resolving active compartment run so the phase sees
        // an in-flight run on every pass. Using registerActiveCompartmentRun
        // directly avoids depending on runCompartmentAgent's network paths.
        const neverResolves = new Promise<void>(() => {});
        registerActiveCompartmentRun(sessionId, neverResolves);

        const activeRun = getActiveCompartmentRun(sessionId);
        expect(activeRun).toBeDefined();
        expect(activeRun?.notificationSent).toBeFalsy();

        const baseArgs = {
            canRunCompartments: true,
            fullFeatureMode: true,
            sessionMeta: { compartmentInProgress: false },
            contextUsage: { percentage: 97 }, // >= 95% triggers the notification path
            boundaryContextLimit: 12_000,
            boundaryExecuteThresholdPercentage: 65,
            boundaryUsage: { percentage: 97, inputTokens: 7_600 },
            boundaryUsageSource: "live" as const,
            client,
            db,
            sessionId,
            resolvedSessionId: sessionId,
            historianChunkTokens: 25_000,
            compartmentDirectory: "/tmp",
            messages: [],
            coveredInstructions: [],
            pendingCompartmentInjection: null,
            deferredHistoryRefreshSessions: new Set<string>(),
            // historianTimeoutMs short so the await returns "timed_out" quickly
            // (the registered activeRun never resolves on its own).
            historianTimeoutMs: 50,
        };

        // Pass 1: pressure is high, activeRun exists with notificationSent=false.
        // The notification should fire exactly once and flip notificationSent=true.
        await runCompartmentPhase(baseArgs);
        expect(promptMock).not.toHaveBeenCalled();
        expect(
            drainNotifications(0, sessionId).filter((n) =>
                String(n.payload.message).includes("Context at 97%"),
            ),
        ).toHaveLength(1);
        expect(activeRun?.notificationSent).toBe(true);

        // Pass 2: same activeRun, still notificationSent=true → no additional call.
        await runCompartmentPhase(baseArgs);
        expect(promptMock).not.toHaveBeenCalled();
        expect(
            drainNotifications(0, sessionId).filter((n) =>
                String(n.payload.message).includes("Context at 97%"),
            ),
        ).toHaveLength(1);

        // Pass 3: still 1 — never re-fires while the same run is active.
        await runCompartmentPhase(baseArgs);
        expect(promptMock).not.toHaveBeenCalled();
        expect(
            drainNotifications(0, sessionId).filter((n) =>
                String(n.payload.message).includes("Context at 97%"),
            ),
        ).toHaveLength(1);

        // Verify message text
        const notifText = drainNotifications(0, sessionId)
            .map((notice) => String(notice.payload.message))
            .find((text) => text.includes("comparting history"));
        expect(notifText).toBeDefined();
        expect(notifText).toContain("Context at 97%");
    });
    it("passes language to the emergency historian start", async () => {
        const sessionId = "ses-emergency-language";
        createOpenCodeDb(
            sessionId,
            Array.from({ length: 12 }, (_, i) => ({
                id: `m-${i + 1}`,
                role: i % 2 === 0 ? "user" : "assistant",
                text: `message ${i + 1}`,
            })),
        );
        const db = openDatabase();
        const start = spyOn(runner, "startCompartmentAgent").mockImplementation(() => {});
        try {
            await runCompartmentPhase({
                canRunCompartments: true,
                fullFeatureMode: true,
                sessionMeta: { compartmentInProgress: false },
                contextUsage: { percentage: 97 },
                boundaryContextLimit: 200_000,
                boundaryExecuteThresholdPercentage: 65,
                boundaryUsage: { percentage: 97, inputTokens: 194_000 },
                boundaryUsageSource: "live",
                language: "zh",
                preResolvedBoundarySnapshot: createDefaultBoundarySnapshotForTests(sessionId),
                client: {} as PluginContext["client"],
                db,
                sessionId,
                resolvedSessionId: sessionId,
                historianChunkTokens: 25_000,
                compartmentDirectory: "/tmp",
                messages: [],
                coveredInstructions: [],
                pendingCompartmentInjection: null,
                deferredHistoryRefreshSessions: new Set<string>(),
            });
            expect(start).toHaveBeenCalled();
            expect(start.mock.calls[0]?.[0]?.language).toBe("zh");
        } finally {
            start.mockRestore();
        }
    });

    it("bounds a stuck historian join at 60 seconds and adopts its later publication", async () => {
        jest.useFakeTimers({ doNotFake: ["setImmediate"] });
        jest.setSystemTime(new Date("2026-08-11T12:00:00Z"));
        const log = spyOn(logger, "sessionLog").mockImplementation(() => {});
        const sessionId = "ses-bounded-historian-join";
        const db = openDatabase();
        const deferredHistoryRefreshSessions = new Set<string>();
        let finishHistorian!: () => void;
        const historian = new Promise<void>((resolve) => {
            finishHistorian = resolve;
        });
        const activeRun = registerActiveCompartmentRun(sessionId, historian);
        const args = {
            canRunCompartments: true,
            fullFeatureMode: true,
            sessionMeta: { compartmentInProgress: true },
            contextUsage: { percentage: 97 },
            boundaryContextLimit: 100_000,
            boundaryExecuteThresholdPercentage: 65,
            boundaryUsage: { percentage: 97, inputTokens: 97_000 },
            boundaryUsageSource: "live" as const,
            db,
            sessionId,
            resolvedSessionId: sessionId,
            historianChunkTokens: 25_000,
            historianTimeoutMs: 15,
            skipAwaitForThisPass: true,
            compartmentDirectory: "/tmp",
            messages: [
                { info: { id: "m1", role: "user" }, parts: [] },
                { info: { id: "m2", role: "assistant" }, parts: [] },
                { info: { id: "m3", role: "user" }, parts: [] },
            ],
            coveredInstructions: [],
            pendingCompartmentInjection: null,
            deferredHistoryRefreshSessions,
        };

        try {
            expect(resolveHistorianInlineJoinBudget(600_000)).toBe(HISTORIAN_INLINE_JOIN_BUDGET_MS);
            let settled = false;
            const joined = runCompartmentPhase(args).then((result) => {
                settled = true;
                return result;
            });
            await new Promise<void>((resolve) => setImmediate(resolve));
            jest.advanceTimersByTime(14);
            await new Promise<void>((resolve) => setImmediate(resolve));
            expect(settled).toBe(false);
            jest.advanceTimersByTime(1);
            await new Promise<void>((resolve) => setImmediate(resolve));
            expect(settled).toBe(true);
            const timedOut = await joined;
            expect(timedOut.historianJoinTimedOut).toBe(true);
            expect(timedOut.historianJoinBudgetMs).toBe(15);
            const lines = log.mock.calls.map((call) => String(call[1]));
            expect(lines).toContain(
                "transform: historian join timed out — reclaim and final fit checks continue; historian keeps running in the background",
            );
            expect(lines.some((line) => line.includes("proceeding after 95% timeout"))).toBe(false);

            appendCompartments(db, sessionId, [
                {
                    sequence: 0,
                    startMessage: 1,
                    endMessage: 2,
                    startMessageId: "m1",
                    endMessageId: "m2",
                    title: "Published later",
                    content: "The background historian completed after the inline join budget.",
                },
            ]);
            activeRun.published = true;
            deferredHistoryRefreshSessions.add(sessionId);
            finishHistorian();

            // Start the next pass before the completed historian run leaves the active registry.
            // That pass adopts the publication inline; the run's finally-handler then clears it.
            const nextPass = await runCompartmentPhase({ ...args, messages: [...args.messages] });
            expect(nextPass.awaitedCompartmentRun).toBe(true);
            expect(nextPass.justAwaitedPublication).toBe(true);
            expect(nextPass.pendingCompartmentInjection?.block).toContain("Published later");
        } finally {
            finishHistorian();
            log.mockRestore();
        }
    });

    it("does not repeat an exhausted inline join while the same historian run remains in flight", async () => {
        const sessionId = "ses-once-per-run-inline-join";
        const db = openDatabase();
        let finish!: () => void;
        const first = registerActiveCompartmentRun(
            sessionId,
            new Promise<void>((resolve) => {
                finish = resolve;
            }),
        );
        const args = {
            canRunCompartments: true,
            fullFeatureMode: true,
            sessionMeta: { compartmentInProgress: true },
            contextUsage: { percentage: 97 },
            boundaryContextLimit: 100_000,
            boundaryExecuteThresholdPercentage: 65,
            boundaryUsage: { percentage: 97, inputTokens: 97_000 },
            boundaryUsageSource: "live" as const,
            db,
            sessionId,
            resolvedSessionId: sessionId,
            historianChunkTokens: 25_000,
            historianTimeoutMs: 13,
            compartmentDirectory: "/tmp",
            messages: [],
            coveredInstructions: [],
            pendingCompartmentInjection: null,
            deferredHistoryRefreshSessions: new Set<string>(),
        };
        const timers = spyOn(globalThis, "setTimeout");
        const joinTimerCount = () =>
            timers.mock.calls.filter(([, budget]) => budget === 13 || budget === 17).length;
        let second: ReturnType<typeof registerActiveCompartmentRun> | undefined;
        let finishSecond: (() => void) | undefined;
        try {
            const initial = await runCompartmentPhase(args);
            expect(initial.historianJoinTimedOut).toBe(true);
            expect(joinTimerCount()).toBe(1);
            const repeated = await runCompartmentPhase({ ...args, historianTimeoutMs: 17 });
            expect(joinTimerCount()).toBe(1);
            expect(repeated.historianJoinTimedOut).toBe(true);
            expect(repeated.historianJoinBudgetMs).toBe(13);
            expect(repeated.awaitedCompartmentRun).toBe(false);
            expect(repeated.compartmentInProgress).toBe(true);
            expect(
                historianJoinFailClosedMessage({
                    timedOut: repeated.historianJoinTimedOut,
                    budgetMs: repeated.historianJoinBudgetMs,
                    contextLimitTokens: 100_000,
                    finalWireEstimate: { trusted: true, tokens: 90_000 },
                }),
            ).toBeNull();
            expect(
                historianJoinFailClosedMessage({
                    timedOut: repeated.historianJoinTimedOut,
                    budgetMs: repeated.historianJoinBudgetMs,
                    contextLimitTokens: 100_000,
                    finalWireEstimate: { trusted: false, tokens: 90_000 },
                }),
            ).toContain("This turn was not sent");
            expect(
                historianJoinFailClosedMessage({
                    timedOut: repeated.historianJoinTimedOut,
                    budgetMs: repeated.historianJoinBudgetMs,
                    contextLimitTokens: 100_000,
                    finalWireEstimate: { trusted: true, tokens: 101_000 },
                }),
            ).toContain("This turn was not sent");
            // The pass that did not wait again still names the run it joined.
            expect(repeated.historianJoinedRun).toBe(first);
            finish();
            await first.promise;
            second = registerActiveCompartmentRun(
                sessionId,
                new Promise<void>((resolve) => {
                    finishSecond = resolve;
                }),
            );
            const nextRun = await runCompartmentPhase(args);
            expect(nextRun.historianJoinTimedOut).toBe(true);
            expect(joinTimerCount()).toBe(2);
        } finally {
            timers.mockRestore();
            finish();
            finishSecond?.();
            await first.promise;
            await second?.promise;
        }
    });

    it("does not put off a join that already timed out", async () => {
        const sessionId = "ses-put-off-exhausted-join";
        let finish!: () => void;
        const run = registerActiveCompartmentRun(
            sessionId,
            new Promise<void>((resolve) => {
                finish = resolve;
            }),
        );
        const pass = () =>
            runCompartmentPhase({
                canRunCompartments: true,
                fullFeatureMode: true,
                sessionMeta: { compartmentInProgress: true },
                contextUsage: { percentage: 97 },
                boundaryContextLimit: 100_000,
                boundaryExecuteThresholdPercentage: 65,
                boundaryUsage: { percentage: 97, inputTokens: 97_000 },
                boundaryUsageSource: "live",
                db: openDatabase(),
                sessionId,
                resolvedSessionId: sessionId,
                historianChunkTokens: 25_000,
                compartmentDirectory: "/tmp",
                messages: [],
                coveredInstructions: [],
                pendingCompartmentInjection: null,
                deferredHistoryRefreshSessions: new Set(),
                deferJoin: true,
            });
        try {
            const first = await pass();
            expect(first.deferredJoin).toBe(run);
            expect(first.historianJoinTimedOut).toBe(false);
            // An earlier pass has used up this run's wait. There is none left to
            // put off, so the pass must not be prepared a second time for it.
            run.inlineJoinTimedOutBudgetMs = 60_000;
            const second = await pass();
            expect(second.deferredJoin).toBeUndefined();
            expect(second.historianJoinTimedOut).toBe(true);
            expect(second.historianJoinedRun).toBe(run);
        } finally {
            finish();
            await run.promise;
        }
    });

    it("proceeds only when post-timeout emergency reclaim proves the wire fits", () => {
        const now = new Date(2026, 10, 15, 15, 51, 22).getTime();
        const failures = {
            count: 1,
            lastError: "provider is slow",
            lastFailureAt: now - 80_000,
            since: now - 80_000,
        };
        const joinedRun = { startedAt: now - 60_000, chunk: { start: 407, end: 443 } };
        expect(
            historianJoinFailClosedMessage({
                timedOut: true,
                budgetMs: HISTORIAN_INLINE_JOIN_BUDGET_MS,
                finalWireEstimate: { tokens: 64_000, trusted: true },
                contextLimitTokens: 100_000,
                joinedRun,
                failures,
                usagePercentage: 96,
                now,
            }),
        ).toBeNull();
        expect(
            historianJoinFailClosedMessage({
                timedOut: true,
                budgetMs: HISTORIAN_INLINE_JOIN_BUDGET_MS,
                finalWireEstimate: { tokens: 104_000, trusted: true },
                contextLimitTokens: 100_000,
                joinedRun,
                failures,
                usagePercentage: 96,
                now,
            }),
        ).toBe(
            "This turn was not sent: context is at 96% of the window, and Magic Context waited 60 s for a history summary that did not finish in time. The summary of messages 407-443 is still running after 60 s. The previous run failed at 15:50:02: provider is slow. Summary runs failed in a row: 1, since 15:50:02. What to do: run /ctx-status for detail; change the historian model or its fallback models in magic-context.jsonc (user or project config); or run /ctx-recomp to rebuild the history.",
        );
        expect(
            historianJoinFailClosedMessage({
                timedOut: true,
                budgetMs: HISTORIAN_INLINE_JOIN_BUDGET_MS,
                finalWireEstimate: { tokens: 64_000, trusted: false },
                contextLimitTokens: 100_000,
                now,
            }),
        ).toBe(
            "This turn was not sent: context is nearly full, and Magic Context waited 60 s for a history summary that did not finish in time. What to do: run /ctx-status for detail; change the historian model or its fallback models in magic-context.jsonc (user or project config); or run /ctx-recomp to rebuild the history.",
        );
    });

    it("keeps an in-budget historian completion on the inline fold path", async () => {
        const sessionId = "ses-fast-historian-join";
        const db = openDatabase();
        let finishHistorian!: () => void;
        const activeRun = registerActiveCompartmentRun(
            sessionId,
            new Promise<void>((resolve) => {
                finishHistorian = resolve;
            }),
        );
        appendCompartments(db, sessionId, [
            {
                sequence: 0,
                startMessage: 1,
                endMessage: 2,
                startMessageId: "m1",
                endMessageId: "m2",
                title: "Fast fold",
                content: "The historian completed within the inline join budget.",
            },
        ]);
        activeRun.published = true;
        const deferredHistoryRefreshSessions = new Set([sessionId]);
        const pass = runCompartmentPhase({
            canRunCompartments: true,
            fullFeatureMode: true,
            sessionMeta: { compartmentInProgress: true },
            contextUsage: { percentage: 97 },
            boundaryContextLimit: 100_000,
            boundaryExecuteThresholdPercentage: 65,
            boundaryUsage: { percentage: 97, inputTokens: 97_000 },
            boundaryUsageSource: "live",
            db,
            sessionId,
            resolvedSessionId: sessionId,
            historianChunkTokens: 25_000,
            historianTimeoutMs: 600_000,
            skipAwaitForThisPass: true,
            compartmentDirectory: "/tmp",
            messages: [
                { info: { id: "m1", role: "user" }, parts: [] },
                { info: { id: "m2", role: "assistant" }, parts: [] },
                { info: { id: "m3", role: "user" }, parts: [] },
            ],
            coveredInstructions: [],
            pendingCompartmentInjection: null,
            deferredHistoryRefreshSessions,
        });
        finishHistorian();
        const result = await pass;
        expect(result.awaitedCompartmentRun).toBe(true);
        expect(result.historianJoinTimedOut).toBe(false);
        expect(result.justAwaitedPublication).toBe(true);
        expect(result.pendingCompartmentInjection?.block).toContain("Fast fold");
    });

    it("does not start independent compressor when historian is disabled", async () => {
        const sessionId = "ses-compressor-disabled";
        const db = openDatabase();
        appendCompartments(db, sessionId, [
            {
                sequence: 1,
                startMessage: 1,
                endMessage: 10,
                startMessageId: "m1",
                endMessageId: "m10",
                title: "one",
                content: "large content ".repeat(200),
            },
            {
                sequence: 2,
                startMessage: 11,
                endMessage: 20,
                startMessageId: "m11",
                endMessageId: "m20",
                title: "two",
                content: "large content ".repeat(200),
            },
        ]);
        const promptMock = mock(async () => ({ data: {} }));
        const client = { session: { prompt: promptMock } } as unknown as PluginContext["client"];

        await runCompartmentPhase({
            canRunCompartments: false,
            fullFeatureMode: true,
            historianRunnable: false,
            sessionMeta: { compartmentInProgress: false },
            contextUsage: { percentage: 20 },
            boundaryContextLimit: 12_000,
            boundaryExecuteThresholdPercentage: 65,
            boundaryUsage: { percentage: 20, inputTokens: 1_000 },
            boundaryUsageSource: "live",
            client,
            db,
            sessionId,
            resolvedSessionId: sessionId,
            historianChunkTokens: 25_000,
            historyBudgetTokens: 1,
            compartmentDirectory: "/tmp",
            messages: [],
            coveredInstructions: [],
            pendingCompartmentInjection: null,
            deferredHistoryRefreshSessions: new Set<string>(),
            safeForBackgroundCompression: true,
        });

        expect(getActiveCompartmentRun(sessionId)).toBeUndefined();
        expect(promptMock).not.toHaveBeenCalled();
    });
});

describe("runCompartmentPhase - recovery keeps summarizing until the request fits", () => {
    beforeEach(() => {
        jest.useFakeTimers({ doNotFake: ["setImmediate"] });
        jest.setSystemTime(new Date("2026-08-11T12:00:00Z"));
    });
    afterEach(() => {
        jest.useRealTimers();
    });

    function flushJoins(): Promise<void> {
        // Let publication and join promises settle before stepping to the next deadline.
        return new Promise<void>((resolve) => setImmediate(resolve));
    }

    async function advance(ms: number): Promise<void> {
        jest.advanceTimersByTime(ms);
        await flushJoins();
    }

    // On a pass in overflow or model-shrink recovery, one historian run can
    // leave the request far over the window. The blocking join keeps starting
    // the historian on the next eligible chunk while the request it would send
    // is over the line, within the one inline join budget.
    type RunBehavior = "publish" | "nothing" | "hang" | { publishAfterMs: number };

    function recoveryHarness(
        sessionId: string,
        behaviors: RunBehavior[],
        tokens: number[],
        boundaryOverrides: Partial<ProtectedTailBoundarySnapshot> = {},
        quotaWitness?: "phase" | "chain" | "history-remains",
    ) {
        createOpenCodeDb(
            sessionId,
            Array.from({ length: 12 }, (_, i) => ({
                id: `m${i + 1}`,
                role: i % 2 === 0 ? "user" : "assistant",
                text: `message ${i + 1}`,
            })),
        );
        const db = openDatabase();
        const lastEnd = () => Math.max(0, getLastCompartmentEndMessage(db, sessionId));
        const publish = (run: { published: boolean }) => {
            const end = lastEnd();
            appendCompartments(db, sessionId, [
                {
                    sequence: getCompartments(db, sessionId).length,
                    startMessage: end + 1,
                    endMessage: end + 2,
                    startMessageId: `m${end + 1}`,
                    endMessageId: `m${end + 2}`,
                    title: `chunk ${end / 2}`,
                    content: "Summarized chunk.",
                },
            ]);
            run.published = true;
        };
        const hanging: Array<() => void> = [];
        const started: number[] = [];
        const start = spyOn(runner, "startCompartmentAgent").mockImplementation((deps) => {
            started.push(deps.boundarySnapshot?.offset ?? -1);
            const behavior = behaviors[started.length - 1] ?? "nothing";
            let finish!: () => void;
            const run = registerActiveCompartmentRun(
                deps.sessionId,
                new Promise<void>((resolve) => {
                    finish = resolve;
                }),
            );
            if (behavior === "publish") publish(run);
            if (behavior === "hang") hanging.push(finish);
            else if (typeof behavior === "object")
                setTimeout(() => {
                    publish(run);
                    finish();
                }, behavior.publishAfterMs);
            else finish();
        });
        const projected: number[] = [];
        const projectRecoveryRequest = mock(() => {
            const next = tokens[projected.length] ?? tokens.at(-1)!;
            projected.push(next);
            return { tokens: next, lineTokens: 9_500 };
        });
        const resolveRecoveryBoundary = mock(() => ({
            ...createDefaultBoundarySnapshotForTests(sessionId),
            mode: "transform-force" as const,
            offset: lastEnd() + 1,
            protectedTailStart: 11,
            eligibleEndOrdinal: 11,
            rawMessageCountAtTrigger: 12,
            usagePercentage: 97,
            executeThresholdPercentage: 65,
            ...boundaryOverrides,
        }));
        // The run the pass first joins publishes the first chunk.
        let finishFirst!: () => void;
        if (quotaWitness !== "phase") {
            const first = registerActiveCompartmentRun(
                sessionId,
                new Promise<void>((resolve) => {
                    finishFirst = resolve;
                }),
            );
            publish(first);
        }
        if (quotaWitness) {
            getOrCreateSessionMeta(db, sessionId);
            db.prepare(
                "UPDATE session_meta SET protected_tail_drain_window_started_at = ?, protected_tail_drain_tokens = ? WHERE session_id = ?",
            ).run(Date.now(), 500_000, sessionId);
        }
        const args = (historianTimeoutMs: number) => ({
            canRunCompartments: true,
            fullFeatureMode: true,
            sessionMeta: { compartmentInProgress: quotaWitness !== "phase" },
            contextUsage: { percentage: 97 },
            boundaryContextLimit: 10_000,
            boundaryExecuteThresholdPercentage: 65,
            boundaryUsage: quotaWitness
                ? { percentage: 61.5, inputTokens: 6_150 }
                : { percentage: 97, inputTokens: 9_700 },
            drainBudgetUsagePercentage: quotaWitness ? 95 : undefined,
            boundaryUsageSource: "live" as const,
            db,
            sessionId,
            resolvedSessionId: sessionId,
            historianChunkTokens: 25_000,
            historianTimeoutMs,
            compartmentDirectory: "/tmp",
            // The runner start is mocked; an executor only marks the historian
            // as able to run, as it is in production.
            hiddenCompletionExecutor: {} as never,
            messages: Array.from({ length: 12 }, (_, i) => ({
                info: { id: `m${i + 1}`, role: i % 2 === 0 ? "user" : "assistant" },
                parts: [],
            })),
            coveredInstructions: [],
            pendingCompartmentInjection: null,
            deferredHistoryRefreshSessions: new Set([sessionId]),
            projectRecoveryRequest,
            resolveRecoveryBoundary,
            preResolvedBoundarySnapshot:
                quotaWitness === "phase" ? resolveRecoveryBoundary() : undefined,
        });
        return {
            run(historianTimeoutMs = 600_000) {
                const pass = runCompartmentPhase(args(historianTimeoutMs));
                finishFirst?.();
                return pass;
            },
            started,
            projected,
            cleanup() {
                start.mockRestore();
                for (const finish of hanging) finish();
            },
        };
    }

    it("the phase gate admits an initial recovery run despite the spent stored-reading budget", async () => {
        const harness = recoveryHarness("recovery-phase-quota", ["nothing"], [9_000], {}, "phase");
        try {
            const result = await harness.run();
            expect(harness.started).toEqual([1]);
            expect(result.awaitedCompartmentRun).toBe(true);
        } finally {
            harness.cleanup();
        }
    });

    it("the chain check admits another recovery run despite the spent stored-reading budget", async () => {
        const harness = recoveryHarness(
            "recovery-chain-quota",
            ["publish"],
            [30_000, 9_000],
            {},
            "chain",
        );
        try {
            const result = await harness.run();
            expect(harness.started).toEqual([3]);
            expect(result.chainedRecoveryRuns).toBe(1);
        } finally {
            harness.cleanup();
        }
    });

    it("the post-join check counts older history as still eligible despite the spent stored-reading budget", async () => {
        const harness = recoveryHarness(
            "recovery-remaining-quota",
            [],
            [9_000],
            {},
            "history-remains",
        );
        try {
            const result = await harness.run();
            expect(harness.started).toEqual([]);
            expect(result.recoveryHistoryRemains).toBe(true);
        } finally {
            harness.cleanup();
        }
    });

    it("starts the historian on the next chunk until the request fits, then folds once", async () => {
        const sessionId = "ses-recovery-chain-fits";
        const log = spyOn(logger, "sessionLog");
        const harness = recoveryHarness(sessionId, ["publish", "publish"], [30_000, 20_000, 9_000]);
        try {
            const result = await harness.run();
            // Two more runs, each on the chunk after the last publication.
            expect(harness.started).toEqual([3, 5]);
            expect(harness.projected).toEqual([30_000, 20_000, 9_000]);
            expect(result.chainedRecoveryRuns).toBe(2);
            expect(result.awaitedCompartmentRun).toBe(true);
            expect(result.justAwaitedPublication).toBe(true);
            expect(result.historianJoinTimedOut).toBe(false);
            // The history injection is prepared once, after the chain, with all three chunks.
            const lines = log.mock.calls.map((call) => String(call[1]));
            expect(
                lines.filter((line) => line.includes("refreshing compartment coverage")),
            ).toHaveLength(1);
            expect(result.pendingCompartmentInjection?.compartmentCount).toBe(3);
            expect(
                lines.some((line) =>
                    line.includes("recovery chain done: the request is about 9000 tokens"),
                ),
            ).toBe(true);
        } finally {
            harness.cleanup();
            log.mockRestore();
        }
    });

    it("keeps model-shrink recovery chaining through heads below the force minimum", async () => {
        const harness = recoveryHarness(
            "ses-recovery-chain-small-head",
            ["publish", "publish"],
            [30_000, 20_000, 9_000],
            { usagePercentage: 87, summaryRemovedEligibleTokens: 1 },
        );
        try {
            const result = await harness.run();
            expect(harness.started).toEqual([3, 5]);
            expect(result.chainedRecoveryRuns).toBe(2);
            expect(harness.projected).toEqual([30_000, 20_000, 9_000]);
        } finally {
            harness.cleanup();
        }
    });

    it("stops when a run makes no progress", async () => {
        const sessionId = "ses-recovery-chain-no-progress";
        const log = spyOn(logger, "sessionLog");
        const harness = recoveryHarness(sessionId, ["publish", "nothing", "publish"], [30_000]);
        try {
            const result = await harness.run();
            expect(harness.started).toEqual([3, 5]);
            expect(result.chainedRecoveryRuns).toBe(2);
            expect(result.historianJoinTimedOut).toBe(false);
            expect(result.justAwaitedPublication).toBe(true);
            // Eligible history is left, so the final check keeps the 95% line.
            expect(result.recoveryHistoryRemains).toBe(true);
            expect(
                log.mock.calls.some(([, text]) =>
                    String(text).includes(
                        "recovery chain stops: the last historian run published nothing",
                    ),
                ),
            ).toBe(true);
        } finally {
            harness.cleanup();
            log.mockRestore();
        }
    });

    it("stops at the inline join budget and keeps the timed-out run in the background", async () => {
        const sessionId = "ses-recovery-chain-budget";
        const harness = recoveryHarness(sessionId, ["publish", "hang"], [30_000]);
        try {
            const pass = harness.run(400);
            await flushJoins();
            expect(harness.started).toEqual([3, 5]);
            await advance(399);
            expect(getActiveCompartmentRun(sessionId)?.inlineJoinTimedOutBudgetMs).toBeUndefined();
            await advance(1);
            expect(getActiveCompartmentRun(sessionId)?.inlineJoinTimedOutBudgetMs).toBe(400);
            const result = await pass;
            expect(result.historianJoinTimedOut).toBe(true);
            expect(result.historianJoinBudgetMs).toBe(400);
            // The chunks already published are still adopted on this pass.
            expect(result.awaitedCompartmentRun).toBe(true);
            expect(result.pendingCompartmentInjection?.compartmentCount).toBe(2);
            // The timed-out run is still active, and the pass reports it so.
            expect(result.compartmentInProgress).toBe(true);
            expect(result.recoveryHistoryRemains).toBe(true);
        } finally {
            harness.cleanup();
        }
    });

    it("gives the whole chain one join budget: a later run waits only for what is left", async () => {
        const sessionId = "ses-recovery-chain-one-budget";
        const log = spyOn(logger, "sessionLog");
        // The first chained run takes 600 ms of the 2 s budget; the next one
        // hangs and may wait only for what is left of the same budget.
        const harness = recoveryHarness(sessionId, [{ publishAfterMs: 600 }, "hang"], [30_000]);
        try {
            const pass = harness.run(2_000);
            await flushJoins();
            expect(harness.started).toEqual([3]);
            await advance(600);
            expect(harness.started).toEqual([3, 5]);
            await advance(1_399);
            expect(getActiveCompartmentRun(sessionId)?.inlineJoinTimedOutBudgetMs).toBeUndefined();
            await advance(1);
            expect(getActiveCompartmentRun(sessionId)?.inlineJoinTimedOutBudgetMs).toBe(2_000);
            const result = await pass;
            expect(result.historianJoinTimedOut).toBe(true);
            const waited = log.mock.calls
                .map(([, text]) => String(text).match(/compartment await timed out after (\d+)ms/))
                .find((match) => match !== null);
            expect(waited?.[1]).toBe("1400");
        } finally {
            harness.cleanup();
            log.mockRestore();
        }
    });

    it("does not start a chained run with less than a quarter of a short budget left", async () => {
        const sessionId = "ses-recovery-chain-min-budget";
        const log = spyOn(logger, "sessionLog");
        // A 2 s budget needs 500 ms left to start a chained run; the first
        // chained run leaves exactly 300 ms.
        const harness = recoveryHarness(sessionId, [{ publishAfterMs: 1_700 }], [30_000]);
        try {
            const pass = harness.run(2_000);
            await flushJoins();
            await advance(1_700);
            const result = await pass;
            expect(harness.started).toEqual([3]);
            expect(result.historianJoinTimedOut).toBe(false);
            expect(result.compartmentInProgress).toBe(false);
            expect(
                log.mock.calls.some(([, text]) =>
                    String(text).includes(
                        "recovery chain stops: 300ms of the 2000ms inline join budget is left, under the 500ms a chained run needs",
                    ),
                ),
            ).toBe(true);
        } finally {
            harness.cleanup();
            log.mockRestore();
        }
    });

    it("stops when the historian's drain budget is spent", async () => {
        const sessionId = "ses-recovery-chain-drain-budget";
        const log = spyOn(logger, "sessionLog");
        const harness = recoveryHarness(sessionId, ["publish"], [30_000]);
        try {
            const db = openDatabase();
            getOrCreateSessionMeta(db, sessionId);
            // At emergency pressure the drain budget binds only during the
            // backoff after a failed drain run.
            const now = Date.now();
            db.prepare(
                "UPDATE session_meta SET protected_tail_drain_window_started_at = ?, protected_tail_drain_tokens = 500000, historian_drain_failure_at = ? WHERE session_id = ?",
            ).run(now, now, sessionId);
            const result = await harness.run();
            expect(harness.started).toEqual([]);
            expect(result.chainedRecoveryRuns).toBe(0);
            expect(result.recoveryHistoryRemains).toBe(false);
            expect(
                log.mock.calls.some(([, text]) =>
                    String(text).includes(
                        "recovery chain stops: the historian's drain budget is spent",
                    ),
                ),
            ).toBe(true);
        } finally {
            harness.cleanup();
            log.mockRestore();
        }
    });

    it("stops when no eligible history is left before the protected tail", async () => {
        const sessionId = "ses-recovery-chain-no-history";
        const harness = recoveryHarness(sessionId, [], [30_000]);
        try {
            // Everything up to the protected tail is already summarized.
            const db = openDatabase();
            for (let i = 0; i < 4; i++) {
                appendCompartments(db, sessionId, [
                    {
                        sequence: i + 1,
                        startMessage: 3 + i * 2,
                        endMessage: 4 + i * 2,
                        startMessageId: `m${3 + i * 2}`,
                        endMessageId: `m${4 + i * 2}`,
                        title: `older ${i}`,
                        content: "Summarized chunk.",
                    },
                ]);
            }
            const result = await harness.run();
            expect(harness.started).toEqual([]);
            expect(result.chainedRecoveryRuns).toBe(0);
            expect(result.awaitedCompartmentRun).toBe(true);
            // Nothing left for the historian, so the final check may send a
            // request up to the whole window.
            expect(result.recoveryHistoryRemains).toBe(false);
        } finally {
            harness.cleanup();
        }
    });

    it("joins one run, as before, on a pass that is not in recovery", async () => {
        const sessionId = "ses-recovery-chain-not-offered";
        const start = spyOn(runner, "startCompartmentAgent");
        const db = openDatabase();
        let finishHistorian!: () => void;
        const activeRun = registerActiveCompartmentRun(
            sessionId,
            new Promise<void>((resolve) => {
                finishHistorian = resolve;
            }),
        );
        activeRun.published = true;
        try {
            const pass = runCompartmentPhase({
                canRunCompartments: true,
                fullFeatureMode: true,
                sessionMeta: { compartmentInProgress: true },
                contextUsage: { percentage: 97 },
                boundaryContextLimit: 100_000,
                boundaryExecuteThresholdPercentage: 65,
                boundaryUsage: { percentage: 97, inputTokens: 97_000 },
                boundaryUsageSource: "live",
                db,
                sessionId,
                resolvedSessionId: sessionId,
                historianChunkTokens: 25_000,
                compartmentDirectory: "/tmp",
                messages: [],
                coveredInstructions: [],
                pendingCompartmentInjection: null,
                deferredHistoryRefreshSessions: new Set([sessionId]),
            });
            finishHistorian();
            const result = await pass;
            expect(result.awaitedCompartmentRun).toBe(true);
            expect(result.chainedRecoveryRuns).toBe(0);
            expect(start).not.toHaveBeenCalled();
        } finally {
            start.mockRestore();
        }
    });
});
