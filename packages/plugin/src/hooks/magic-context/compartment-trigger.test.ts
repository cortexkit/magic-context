/// <reference types="bun-types" />

import { afterEach, describe, expect, it, spyOn } from "bun:test";
import { mkdirSync, readFileSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { appendCompartments } from "../../features/magic-context/compartment-storage";
import {
    markHistoryGapAfterCoverageChange,
    readHistoryGapMark,
    readSummaryCoverage,
} from "../../features/magic-context/history-gap-recovery";
import { sessionDecisionCalibration } from "../../features/magic-context/session-decision-calibration";
import {
    closeDatabase,
    getHistorianFailureState,
    getPendingOps,
    getTagsBySession,
    insertTag,
    markProtectedTailPolicyV3Seeded,
    openDatabase,
    queuePendingOp,
} from "../../features/magic-context/storage";
import {
    incrementHistorianFailure,
    recordHistorianDrainFailure,
    recordOverflowDetected,
    reserveProtectedTailDrainTokens,
} from "../../features/magic-context/storage-meta-persisted";
import type { SessionMeta } from "../../features/magic-context/types";
import * as logger from "../../shared/logger";
import { Database, getSqliteDatabasePath } from "../../shared/sqlite";
import { closeQuietly } from "../../shared/sqlite-helpers";
import { createTestTempDirFromPath } from "../../shared/test-temp-dir";
import { applyPendingOperations } from "./apply-operations";
import {
    checkCompartmentTrigger,
    formatProjectedPostDropPercentage,
    type InMemoryTailSource,
} from "./compartment-trigger";
import { projectLkgEntry } from "./lkg-replay";
import {
    capturePendingDropEligibility,
    createPendingDropEligibilityCache,
    pendingDropEligibilityKey,
} from "./pending-drop-eligibility";
import { resolveOpenCodeProtectedTailBoundary, selectPerRunCap } from "./protected-tail-boundary";
import { withRawMessageProvider } from "./read-session-chunk";
import type { RawMessage } from "./read-session-raw";
import type { TagTarget } from "./tag-messages";
import { prewarmTagOwners } from "./tag-owner-warmup";

function withHistoryGapTrigger(
    run: (fixture: {
        db: Database;
        sessionId: string;
        mark: (inspection?: { checkedAt: number; inspectedCount: number }) => void;
        pending: () => boolean;
        check: (length: number) => ReturnType<typeof checkCompartmentTrigger>;
        fullInspections: () => number;
    }) => void,
    contextLimit = 25_000,
    textRepetitions = 65,
) {
    useTempDataHome("history-gap-trigger-");
    const db = openDatabase();
    const sessionId = "history-gap-trigger";
    seedTriggerPolicy(db, sessionId);
    appendCompartments(db, sessionId, [
        {
            sequence: 0,
            startMessage: 1,
            endMessage: 2,
            startMessageId: "m1",
            endMessageId: "m2",
            title: "Earlier",
            content: "Earlier",
        },
    ]);
    const mark = (inspection?: { checkedAt: number; inspectedCount: number }) => {
        db.prepare(
            "UPDATE session_meta SET deferred_execute_state = json_set(COALESCE(deferred_execute_state, '{}'), '$.historyGapRecovery', json(?)) WHERE session_id = ?",
        ).run(JSON.stringify({ id: "test-gap", endOrdinal: 2, ...inspection }), sessionId);
    };
    const pending = () =>
        !!db
            .prepare(
                "SELECT 1 FROM session_meta WHERE session_id = ? AND json_type(deferred_execute_state, '$.historyGapRecovery') = 'object'",
            )
            .get(sessionId);
    for (let ordinal = 1; ordinal <= 80; ordinal++)
        insertCoveredMessageTag(db, sessionId, `m${ordinal}`, ordinal, 300);
    let fullInspections = 0;
    const check = (length: number) => {
        const messages = Array.from({ length }, (_, index) =>
            rawTextMessage(
                index + 1,
                `m${index + 1}`,
                index % 2 === 0 ? "user" : "assistant",
                "details about the plan ".repeat(textRepetitions),
            ),
        );
        const oldNodeEnv = process.env.NODE_ENV;
        process.env.NODE_ENV = "production";
        try {
            return withRawMessageProvider(
                sessionId,
                {
                    getMessageCount: () => length,
                    readMessages: () => {
                        fullInspections++;
                        return messages;
                    },
                },
                () =>
                    checkCompartmentTrigger(
                        db,
                        sessionId,
                        makeSessionMeta(sessionId, 1),
                        { percentage: 1, inputTokens: 1000 },
                        1,
                        65,
                        30_000,
                        undefined,
                        { enabled: false, min_clusters: 3 },
                        [],
                        contextLimit,
                    ),
            );
        } finally {
            if (oldNodeEnv === undefined) delete process.env.NODE_ENV;
            else process.env.NODE_ENV = oldNodeEnv;
        }
    };
    run({ db, sessionId, mark, pending, check, fullInspections: () => fullInspections });
}

it("keeps a gap while protected and starts recovery once later messages make it eligible", () => {
    withHistoryGapTrigger(({ mark, pending, check }) => {
        const now = Date.now();
        const clock = spyOn(Date, "now").mockReturnValue(now);
        try {
            mark();
            expect(check(80).shouldFire).toBe(false);
            expect(pending()).toBe(true);
            clock.mockReturnValue(now + 60_000);
            const grown = check(300);
            expect(grown.reason).toBe("history_gap");
            expect(grown.boundarySnapshot?.offset).toBe(3);
        } finally {
            clock.mockRestore();
        }
    }, 200_000);
});

it("a waiting gap with one new message each second inspects at most ten times in ten minutes", () => {
    withHistoryGapTrigger(
        ({ mark, pending, check, fullInspections }) => {
            const now = Date.now();
            const clock = spyOn(Date, "now").mockReturnValue(now);
            try {
                mark();
                for (let second = 0; second < 600; second++) {
                    clock.mockReturnValue(now + second * 1000);
                    expect(check(3 + second).shouldFire).toBe(false);
                }
                expect(fullInspections()).toBe(10);
                expect(pending()).toBe(true);
                clock.mockReturnValue(now + 660_000);
                expect(check(602).shouldFire).toBe(false);
                expect(fullInspections()).toBe(11);
                clock.mockReturnValue(now + 720_000);
                expect(check(602).shouldFire).toBe(false);
                expect(fullInspections()).toBe(11);
            } finally {
                clock.mockRestore();
            }
        },
        200_000,
        1,
    );
});

it("a coverage gap starts the historian below ordinary thresholds", () => {
    withHistoryGapTrigger(({ mark, pending, check }) => {
        expect(check(80).shouldFire).toBe(false);
        mark();
        const decision = check(80);
        expect(decision.reason).toBe("history_gap");
        expect(decision.boundarySnapshot?.offset).toBe(3);
        expect(decision.boundarySnapshot?.protectedTailStart).toBeLessThan(80);
        expect(pending()).toBe(true);
    });
});

it("an unresolved last compartment still covers history for gap admission", () => {
    withHistoryGapTrigger(({ db, sessionId, pending, check }) => {
        appendCompartments(db, sessionId, [
            {
                sequence: 1,
                startMessage: 3,
                endMessage: 6,
                startMessageId: "m3",
                endMessageId: "former-end",
                title: "Stale",
                content: "Still narrated",
            },
        ]);
        db.transaction(() => {
            const before = readSummaryCoverage(db, sessionId);
            db.prepare(
                "UPDATE compartments SET rebase_status = 'unresolved' WHERE session_id = ? AND sequence = 1",
            ).run(sessionId);
            markHistoryGapAfterCoverageChange(db, sessionId, before, true);
        }).immediate();
        expect(check(80).shouldFire).toBe(false);
        expect(pending()).toBe(false);
    });
});

it("discards a revived gap before it can inspect the tail or start a historian", () => {
    withHistoryGapTrigger(({ db, sessionId, mark, pending, check, fullInspections }) => {
        mark();
        const retired = readHistoryGapMark(db, sessionId);
        expect(retired?.endOrdinal).toBe(2);
        const path = getSqliteDatabasePath(db);
        if (!path) throw new Error("Expected a file-backed context store");
        const sibling = new Database(path, { fileMustExist: true });
        try {
            appendCompartments(sibling, sessionId, [
                {
                    sequence: 1,
                    startMessage: 3,
                    endMessage: 5,
                    startMessageId: "m3",
                    endMessageId: "m5",
                    title: "Recovered",
                    content: "Recovered",
                },
            ]);
            expect(pending()).toBe(false);
            expect(check(80).shouldFire).toBe(false);
            for (const alreadyInspected of [false, true]) {
                const revived = alreadyInspected
                    ? { ...retired, checkedAt: Date.now(), inspectedCount: 80 }
                    : retired;
                sibling
                    .prepare(`UPDATE session_meta SET deferred_execute_state =
                    json_set(COALESCE(deferred_execute_state, '{}'), '$.historyGapRecovery', json(?))
                    WHERE session_id = ?`)
                    .run(JSON.stringify(revived), sessionId);
                expect(readHistoryGapMark(db, sessionId)?.id).toBe(retired?.id);
                expect(check(80).shouldFire).toBe(false);
                expect(fullInspections()).toBe(0);
                expect(pending()).toBe(false);
            }
        } finally {
            closeQuietly(sibling);
        }
    });
});

it("clears a coverage gap when no raw messages remain past the summary", () => {
    withHistoryGapTrigger(({ mark, pending, check }) => {
        mark();
        expect(check(2).shouldFire).toBe(false);
        expect(pending()).toBe(false);
    });
});

it("the trigger clears a gap passed by a no-content boundary without inspecting", () => {
    withHistoryGapTrigger(({ db, sessionId, mark, pending, check, fullInspections }) => {
        mark();
        appendCompartments(db, sessionId, [
            {
                sequence: 1,
                startMessage: 3,
                endMessage: 5,
                startMessageId: "m3",
                endMessageId: "m5",
                title: "",
                content: "",
                episodeType: "filtered-noise",
            },
        ]);
        expect(pending()).toBe(true);
        expect(check(80).shouldFire).toBe(false);
        expect(pending()).toBe(false);
        expect(fullInspections()).toBe(0);
    });
});

it("allows a gap inspection after the clock moves behind checkedAt", () => {
    withHistoryGapTrigger(({ mark, check }) => {
        const now = 1_800_000_000_000;
        const clock = spyOn(Date, "now").mockReturnValue(now);
        try {
            mark({ checkedAt: now + 3600_000, inspectedCount: 10 });
            expect(check(80).reason).toBe("history_gap");
        } finally {
            clock.mockRestore();
        }
    });
});

it("resets a waiting gap's inspected frontier when raw history shrinks", () => {
    withHistoryGapTrigger(({ db, sessionId, mark, check, fullInspections }) => {
        const now = 1_800_000_000_000;
        const clock = spyOn(Date, "now").mockReturnValue(now);
        try {
            mark({ checkedAt: now - 120_000, inspectedCount: 80 });
            expect(check(60).shouldFire).toBe(false);
            expect(fullInspections()).toBe(0);
            expect(readHistoryGapMark(db, sessionId)?.inspectedCount).toBe(60);
            clock.mockReturnValue(now + 120_000);
            expect(check(79).reason).toBe("history_gap");
        } finally {
            clock.mockRestore();
        }
    });
});

it("backs off a failed gap run across passes and retries after one minute", () => {
    withHistoryGapTrigger(({ db, sessionId, mark, pending, check }) => {
        mark();
        const now = Date.now();
        const clock = spyOn(Date, "now").mockReturnValue(now);
        try {
            expect(check(80).reason).toBe("history_gap");
            incrementHistorianFailure(db, sessionId, "failed model response");
            expect(check(80).shouldFire).toBe(false);
            clock.mockReturnValue(now + 59_999);
            expect(check(80).shouldFire).toBe(false);
            expect(pending()).toBe(true);
            clock.mockReturnValue(now + 60_000);
            expect(check(81).reason).toBe("history_gap");
        } finally {
            clock.mockRestore();
        }
    });
});

for (const budget of [false, true]) {
    it(`limits a permanently failing gap historian to two runs ${budget ? "with" : "without"} the drain budget`, () => {
        withHistoryGapTrigger(({ db, sessionId, mark, pending, check }) => {
            const start = 1_800_000_000_000;
            const clock = spyOn(Date, "now").mockReturnValue(start);
            let runs = 0;
            try {
                mark();
                for (let second = 0; second < 1800; second++) {
                    clock.mockReturnValue(start + second * 1000);
                    const result = check(81 + second);
                    if (result.reason !== "history_gap" || !result.boundarySnapshot) continue;
                    const snapshot = result.boundarySnapshot;
                    if (budget) {
                        const reserved = reserveProtectedTailDrainTokens({
                            db,
                            sessionId,
                            runId: `failed-gap-${second}`,
                            trueRawTokens: snapshot.summaryRemovedEligibleTokens,
                            usagePercentage: snapshot.usagePercentage,
                            usable: Math.max(
                                1,
                                Math.round(
                                    (snapshot.contextLimit * snapshot.executeThresholdPercentage) /
                                        100,
                                ),
                            ),
                            perRunCap: selectPerRunCap(snapshot),
                            executeThresholdPercentage: snapshot.executeThresholdPercentage,
                        });
                        if (!reserved.ok) continue;
                        recordHistorianDrainFailure(db, sessionId);
                    }
                    runs++;
                    incrementHistorianFailure(db, sessionId, "model failed");
                }
                expect(runs).toBe(2);
                expect(pending()).toBe(false);
            } finally {
                clock.mockRestore();
            }
        });
    });
}

it("does not fire at 88.3% for a tiny capped head even when later eligible history is large", () => {
    useTempDataHome("compartment-trigger-capped-head-");
    const db = openDatabase();
    const sessionId = "ses-capped-299";
    seedTriggerPolicy(db, sessionId);
    appendCompartments(db, sessionId, [
        {
            sequence: 0,
            startMessage: 1,
            endMessage: 298,
            startMessageId: "m1",
            endMessageId: "m298",
            title: "Earlier history",
            content: "Earlier history",
        },
    ]);
    const messages = Array.from({ length: 473 }, (_, index) =>
        rawTextMessage(
            index + 1,
            `m${index + 1}`,
            index === 0 || index === 472 ? "user" : "assistant",
            index === 298
                ? "small ".repeat(250)
                : index === 299
                  ? "large ".repeat(100_000)
                  : "history ".repeat(400),
        ),
    );
    for (const message of messages) {
        insertCoveredMessageTag(
            db,
            sessionId,
            message.id,
            message.ordinal,
            message.ordinal === 299 ? 258 : message.ordinal === 300 ? 100_000 : 400,
        );
    }
    const oldNodeEnv = process.env.NODE_ENV;
    process.env.NODE_ENV = "production";
    try {
        withRawMessageProvider(sessionId, { readMessages: () => messages }, () => {
            const usage = { percentage: 88.3, inputTokens: 180_138 };
            const boundary = resolveOpenCodeProtectedTailBoundary({
                db,
                sessionId,
                mode: "trigger",
                contextLimit: 204_000,
                executeThresholdPercentage: 90,
                usage,
                usageSource: "live",
            });
            expect(boundary.eligibleEndOrdinal).toBe(300);
            for (let turn = 0; turn < 2; turn++) {
                const result = checkCompartmentTrigger(
                    db,
                    sessionId,
                    makeSessionMeta(sessionId, 88.3),
                    usage,
                    88.3,
                    90,
                    20_000,
                    undefined,
                    { enabled: false, min_clusters: 3 },
                    [],
                    204_000,
                );
                expect(result.shouldFire).toBe(false);
            }
            expect(getHistorianFailureState(db, sessionId).failureCount).toBe(0);
        });
    } finally {
        if (oldNodeEnv === undefined) delete process.env.NODE_ENV;
        else process.env.NODE_ENV = oldNodeEnv;
    }
});

it.each([
    { name: "routine small head", words: 300, percentage: 87, recovery: false, fires: false },
    {
        name: "enough removable history",
        words: 3_000,
        percentage: 87,
        recovery: false,
        fires: true,
    },
    { name: "95% emergency", words: 300, percentage: 95, recovery: false, fires: true },
    { name: "overflow latch", words: 300, percentage: 87, recovery: true, fires: true },
])("force trigger uses removable history for $name", ({
    name,
    words,
    percentage,
    recovery,
    fires,
}) => {
    useTempDataHome("compartment-trigger-force-minimum-");
    const db = openDatabase();
    const sessionId = `ses-force-minimum-${name}`;
    seedTriggerPolicy(db, sessionId);
    if (recovery) recordOverflowDetected(db, sessionId, undefined);
    const messages: RawMessage[] = [
        rawTextMessage(1, "older", "user", "earlier ".repeat(words)),
        {
            ordinal: 2,
            id: "result",
            role: "assistant",
            parts: [
                {
                    type: "tool",
                    tool: "read",
                    callID: "read-file",
                    state: {
                        status: "completed",
                        input: { path: "file.txt" },
                        output: "tool output ".repeat(20_000),
                    },
                },
            ],
        },
        rawTextMessage(3, "current", "user", "protected ".repeat(8_000)),
    ];
    const oldNodeEnv = process.env.NODE_ENV;
    process.env.NODE_ENV = "production";
    try {
        withRawMessageProvider(sessionId, { readMessages: () => messages }, () => {
            const result = checkCompartmentTrigger(
                db,
                sessionId,
                makeSessionMeta(sessionId, percentage),
                { percentage, inputTokens: percentage * 1_000 },
                percentage,
                65,
                20_000,
                undefined,
                { enabled: false, min_clusters: 3 },
                [],
                100_000,
            );
            expect(result.shouldFire).toBe(fires);
            if (fires) {
                expect(result.reason).toBe("force_band");
                if (recovery) expect(result.boundarySnapshot?.recovery).toBe(true);
            }
        });
    } finally {
        if (oldNodeEnv === undefined) delete process.env.NODE_ENV;
        else process.env.NODE_ENV = oldNodeEnv;
    }
});

it("formats an unavailable post-drop projection without a percent suffix", () => {
    expect(formatProjectedPostDropPercentage(null)).toBe("none");
    expect(formatProjectedPostDropPercentage(67.54)).toBe("67.5%");
});

it("keeps both historian redundancy skip log sites named and actionable", () => {
    const source = readFileSync(join(import.meta.dir, "compartment-trigger.ts"), "utf8");
    expect(
        source.match(/historian redundancy skip: summarizer not needed this pass/g),
    ).toHaveLength(2);
    expect(source).toContain(
        "queued/automatic drops are projected to reclaim to ${projectedPostDropPercentage.toFixed(1)}%",
    );
    expect(source).not.toContain("compartment trigger: skipping force band");
    expect(source).not.toContain("because projected post-drop usage is");
});

const tempDirs: string[] = [];
const originalXdgDataHome = process.env.XDG_DATA_HOME;

afterEach(() => {
    closeDatabase();
    if (originalXdgDataHome === undefined) delete process.env.XDG_DATA_HOME;
    else process.env.XDG_DATA_HOME = originalXdgDataHome;
    for (const dir of tempDirs) {
        try {
            rmSync(dir, { recursive: true, force: true, maxRetries: 10, retryDelay: 100 });
        } catch {
            /* Ignore EBUSY on Windows */
        }
    }
    tempDirs.length = 0;
});

function useTempDataHome(prefix: string): void {
    const dir = createTestTempDirFromPath(join(tmpdir(), prefix));
    tempDirs.push(dir);
    process.env.XDG_DATA_HOME = dir;
}

function createOpenCodeDb(
    sessionId: string,
    messages: Array<{ id: string; role: string; text?: string }>,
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

        messages.forEach((message, index) => {
            const timestamp = index + 1;
            insertMessage.run(
                message.id,
                sessionId,
                timestamp,
                timestamp,
                JSON.stringify({ id: message.id, role: message.role, sessionID: sessionId }),
            );
            if (message.text) {
                insertPart.run(
                    message.id,
                    sessionId,
                    timestamp,
                    timestamp,
                    JSON.stringify({ type: "text", text: message.text }),
                );
            }
        });
    } finally {
        closeQuietly(db);
    }
}

function makeSessionMeta(sessionId: string, lastContextPercentage: number): SessionMeta {
    return {
        sessionId,
        counter: 0,
        cacheTtl: "5m",
        lastResponseTime: 0,
        lastNudgeTokens: 0,
        lastNudgeBand: null,
        isSubagent: false,
        lastContextPercentage,
        lastInputTokens: 0,
        observedSafeInputTokens: 0,
        cacheAlertSent: false,
        timesExecuteThresholdReached: 0,
        compartmentInProgress: false,
        lastTransformError: null,
        systemPromptHash: "",
        systemPromptTokens: 0,
        conversationTokens: 0,
        toolCallTokens: 0,
        clearedReasoningThroughTag: 0,
        lastTodoState: "",
    };
}

function rawTextMessage(ordinal: number, id: string, role: string, text: string): RawMessage {
    return {
        ordinal,
        id,
        role,
        parts: [{ type: "text", text }],
        version: null,
    };
}

function observedRawTextMessage(
    ordinal: number,
    id: string,
    role: string,
    text: string,
): { message: RawMessage; partReads: () => number } {
    let reads = 0;
    const message = {
        ordinal,
        id,
        role,
        get parts() {
            reads += 1;
            return [{ type: "text", text }];
        },
        version: null,
    } as RawMessage;
    return { message, partReads: () => reads };
}

function inMemoryTail(messages: RawMessage[], absoluteMessageCount?: number): InMemoryTailSource {
    return {
        messages,
        absoluteMessageCount:
            absoluteMessageCount ?? Math.max(0, ...messages.map((message) => message.ordinal)),
    };
}

function seedTriggerPolicy(db: Database, sessionId: string): void {
    markProtectedTailPolicyV3Seeded(db, sessionId, 1);
}

function insertCoveredMessageTag(
    db: Database,
    sessionId: string,
    messageId: string,
    tagNumber: number,
    tokenCount: number | null,
): void {
    insertTag(
        db,
        sessionId,
        messageId,
        "message",
        Math.max(1, tokenCount ?? 1),
        tagNumber,
        0,
        null,
        0,
        null,
        null,
        {
            tokenCount,
            inputTokenCount: 0,
            reasoningTokenCount: 0,
        },
    );
}

describe("checkCompartmentTrigger", () => {
    it("cheap-skips the in-memory tail below the proactive floor when persisted plus untagged tokens are under budget", () => {
        useTempDataHome("compartment-trigger-memory-skip-");
        const db = openDatabase();
        const triggerBudget = 1_000;

        const fullSessionId = "ses-memory-under-full";
        seedTriggerPolicy(db, fullSessionId);
        insertCoveredMessageTag(db, fullSessionId, "m-full-1", 1, null);
        const fullResult = checkCompartmentTrigger(
            db,
            fullSessionId,
            makeSessionMeta(fullSessionId, 25),
            { percentage: 25, inputTokens: 50_000 },
            25,
            65,
            triggerBudget,
            undefined,
            undefined,
            undefined,
            undefined,
            inMemoryTail([
                rawTextMessage(1, "m-full-1", "user", "small tail"),
                rawTextMessage(2, "m-full-2", "assistant", "small response"),
            ]),
        );
        expect(fullResult).toEqual({ shouldFire: false });

        const skippedSessionId = "ses-memory-under-skip";
        seedTriggerPolicy(db, skippedSessionId);
        const first = observedRawTextMessage(1, "m-skip-1", "user", "small tail");
        const second = observedRawTextMessage(2, "m-skip-2", "assistant", "small response");
        insertCoveredMessageTag(db, skippedSessionId, "m-skip-1", 1, 100);
        insertCoveredMessageTag(db, skippedSessionId, "m-skip-2", 2, 50);

        const result = checkCompartmentTrigger(
            db,
            skippedSessionId,
            makeSessionMeta(skippedSessionId, 25),
            { percentage: 25, inputTokens: 50_000 },
            25,
            65,
            triggerBudget,
            undefined,
            undefined,
            undefined,
            undefined,
            inMemoryTail([first.message, second.message], 50_000),
        );

        expect(result).toEqual(fullResult);
        expect(first.partReads()).toBe(0);
        expect(second.partReads()).toBe(0);
    });

    it("treats a message as tag-covered when its text tags carry content-derived ids", () => {
        // Pi re-keys a drifted message's text tags by content instead of by part
        // position; the cheap gate must still see that message as covered.
        useTempDataHome("compartment-trigger-memory-text-tag-ids-");
        const db = openDatabase();
        const sessionId = "ses-memory-text-tag-ids";
        seedTriggerPolicy(db, sessionId);
        const first = observedRawTextMessage(1, "m-text-1", "user", "small tail");
        const second = observedRawTextMessage(2, "m-text-2", "assistant", "small response");
        const digests = `${"a".repeat(64)}:${"b".repeat(64)}`;
        insertCoveredMessageTag(db, sessionId, `m-text-1:mc-text-v1:${digests}:o0`, 1, 100);
        insertCoveredMessageTag(db, sessionId, `m-text-2:mc-text-v1:${digests}:o0`, 2, 50);

        const result = checkCompartmentTrigger(
            db,
            sessionId,
            makeSessionMeta(sessionId, 25),
            { percentage: 25, inputTokens: 50_000 },
            25,
            65,
            1_000,
            undefined,
            undefined,
            undefined,
            undefined,
            inMemoryTail([first.message, second.message], 50_000),
        );

        expect(result).toEqual({ shouldFire: false });
        // A covered message is never re-estimated from its parts.
        expect(first.partReads()).toBe(0);
        expect(second.partReads()).toBe(0);
    });

    it("falls through when a large untagged in-memory message pushes the upper bound over budget", () => {
        useTempDataHome("compartment-trigger-memory-large-untagged-");
        const db = openDatabase();
        const sessionId = "ses-memory-large-untagged";
        const triggerBudget = 1_000;
        seedTriggerPolicy(db, sessionId);
        const covered = observedRawTextMessage(1, "m-covered", "user", "covered prefix");
        insertCoveredMessageTag(db, sessionId, "m-covered", 1, 100);

        const result = checkCompartmentTrigger(
            db,
            sessionId,
            makeSessionMeta(sessionId, 25),
            { percentage: 25, inputTokens: 50_000 },
            25,
            65,
            triggerBudget,
            undefined,
            undefined,
            undefined,
            undefined,
            inMemoryTail([
                covered.message,
                rawTextMessage(2, "m-new-large", "assistant", "large paste ".repeat(8_000)),
            ]),
        );

        expect(result.shouldFire).toBe(false);
        expect(covered.partReads()).toBeGreaterThan(0);
    });

    it("does NOT cheap-skip below-floor tags when inMemoryTail is undefined (no historian suppression)", () => {
        // Regression: with NO in-memory tail (post-restart / marker-drain lag),
        // the cheap-gate cannot account for below-floor tags via
        // estimateUntaggedInMemoryTailUpperBound (that path needs the tail). If a
        // collapsed floor sits ABOVE live eligible tags, a SCOPED bound would
        // exclude their tokens → falsely cheap-skip a needed historian fire. The
        // fix uses floor 0 for the bound when inMemoryTail is undefined, so the
        // gate stays conservative and falls through to the authoritative path,
        // which then fires on the meaningful eligible head.
        useTempDataHome("compartment-trigger-belowfloor-undefined-tail-");
        const sessionId = "ses-belowfloor-undefined";
        // Big narratable eligible head (m-1..m-6) + protected tail (m-7..m-11).
        createOpenCodeDb(sessionId, [
            { id: "m-1", role: "user", text: "a ".repeat(3500) },
            { id: "m-2", role: "assistant", text: "done" },
            { id: "m-3", role: "user", text: "b ".repeat(3500) },
            { id: "m-4", role: "assistant", text: "done" },
            { id: "m-5", role: "user", text: "c ".repeat(3500) },
            { id: "m-6", role: "assistant", text: "done" },
            { id: "m-7", role: "user", text: "protected 1" },
            { id: "m-8", role: "user", text: "protected 2" },
            { id: "m-9", role: "user", text: "protected 3" },
            { id: "m-10", role: "user", text: "protected 4" },
            { id: "m-11", role: "user", text: "protected 5" },
        ]);
        const db = openDatabase();
        // Tag the eligible head at LOW tag_numbers (1..3) carrying real tokens.
        insertCoveredMessageTag(db, sessionId, "m-1", 1, 3500);
        insertCoveredMessageTag(db, sessionId, "m-3", 2, 3500);
        insertCoveredMessageTag(db, sessionId, "m-5", 3, 3500);

        // Pass a taggerFloorOverride ABOVE every tag (simulating a collapsed
        // floor) with NO in-memory tail. Pre-fix: the scoped bound excludes tags
        // 1..3 (bound 0, nullCount 0) → cheap-skip → shouldFire:false (WRONG).
        // Post-fix: floor 0 includes them → bound >> budget → fall through →
        // tail_size fires on the eligible head.
        const result = checkCompartmentTrigger(
            db,
            sessionId,
            makeSessionMeta(sessionId, 25),
            { percentage: 25, inputTokens: 50_000 },
            25,
            65,
            1_000,
            undefined,
            undefined,
            undefined,
            undefined,
            undefined, // inMemoryTail undefined — the regressing condition
            10_000, // taggerFloorOverride well above the tags' numbers (1..3)
        );

        expect(result.shouldFire).toBe(true);
    });

    it("falls through when the in-memory upper bound equals the trigger budget", () => {
        useTempDataHome("compartment-trigger-memory-equality-");
        const db = openDatabase();
        const sessionId = "ses-memory-equality";
        const triggerBudget = 1_000;
        seedTriggerPolicy(db, sessionId);
        const covered = observedRawTextMessage(1, "m-equal", "user", "covered exact bound");
        insertCoveredMessageTag(db, sessionId, "m-equal", 1, triggerBudget);

        const result = checkCompartmentTrigger(
            db,
            sessionId,
            makeSessionMeta(sessionId, 25),
            { percentage: 25, inputTokens: 50_000 },
            25,
            65,
            triggerBudget,
            undefined,
            undefined,
            undefined,
            undefined,
            inMemoryTail([covered.message]),
        );

        expect(result.shouldFire).toBe(false);
        expect(covered.partReads()).toBeGreaterThan(0);
    });

    it("falls through for an in-memory tail when the persisted token bound has null counts", () => {
        useTempDataHome("compartment-trigger-memory-null-count-");
        const db = openDatabase();
        const sessionId = "ses-memory-null-count";
        seedTriggerPolicy(db, sessionId);
        const covered = observedRawTextMessage(1, "m-null", "user", "covered null count");
        insertCoveredMessageTag(db, sessionId, "m-null", 1, null);

        const result = checkCompartmentTrigger(
            db,
            sessionId,
            makeSessionMeta(sessionId, 25),
            { percentage: 25, inputTokens: 50_000 },
            25,
            65,
            1_000,
            undefined,
            undefined,
            undefined,
            undefined,
            inMemoryTail([covered.message]),
        );

        expect(result.shouldFire).toBe(false);
        expect(covered.partReads()).toBeGreaterThan(0);
    });

    it("keeps above-proactive-floor in-memory behavior unchanged by always running the full inspection", () => {
        useTempDataHome("compartment-trigger-memory-above-floor-");
        const db = openDatabase();
        const sessionId = "ses-memory-above-floor";
        seedTriggerPolicy(db, sessionId);
        const covered = observedRawTextMessage(1, "m-above", "user", "covered tiny tail");
        insertCoveredMessageTag(db, sessionId, "m-above", 1, 10);

        const result = checkCompartmentTrigger(
            db,
            sessionId,
            makeSessionMeta(sessionId, 64),
            { percentage: 64, inputTokens: 128_000 },
            64,
            65,
            1_000,
            undefined,
            undefined,
            undefined,
            undefined,
            inMemoryTail([covered.message]),
        );

        expect(result.shouldFire).toBe(false);
        expect(covered.partReads()).toBeGreaterThan(0);
    });
    it("fires proactively near the execute threshold when pending drops are insufficient and the unsummarized tail is meaningful", () => {
        useTempDataHome("compartment-trigger-proactive-");
        createOpenCodeDb("ses-proactive", [
            { id: "m-1", role: "user", text: "setup" },
            { id: "m-2", role: "assistant", text: "done" },
            { id: "m-3", role: "user", text: "a ".repeat(7000) },
            { id: "m-4", role: "assistant", text: "b ".repeat(7000) },
            { id: "m-5", role: "user", text: "protected tail 1" },
            { id: "m-6", role: "user", text: "protected tail 2" },
            { id: "m-7", role: "user", text: "protected tail 3" },
            { id: "m-8", role: "user", text: "protected tail 4" },
            { id: "m-9", role: "user", text: "protected tail 5" },
        ]);
        const db = openDatabase();
        insertTag(db, "ses-proactive", "m-1", "message", 950, 1);
        insertTag(db, "ses-proactive", "m-2", "message", 50, 2);
        queuePendingOp(db, "ses-proactive", 2, "drop", 1);

        const result = checkCompartmentTrigger(
            db,
            "ses-proactive",
            makeSessionMeta("ses-proactive", 62),
            { percentage: 63, inputTokens: 126_000 },
            62,
            65,
            6500,
        );

        expect(result).toMatchObject({ shouldFire: true, reason: "projected_headroom" });
    });

    it("fires on the first eligible pass without a ride, then drops ride its publication", () => {
        useTempDataHome("compartment-trigger-projected-");
        createOpenCodeDb("ses-projected", [
            { id: "m-1", role: "user", text: "a ".repeat(3500) },
            { id: "m-2", role: "assistant", text: "done" },
            { id: "m-3", role: "user", text: "b ".repeat(3500) },
            { id: "m-4", role: "assistant", text: "done" },
            { id: "m-5", role: "user", text: "c ".repeat(3500) },
            { id: "m-6", role: "assistant", text: "done" },
            ...Array.from({ length: 5 }, (_, i) => ({
                id: `m-${i + 7}`,
                role: "user",
                text: `protected ${i}`,
            })),
        ]);
        const db = openDatabase();
        insertTag(db, "ses-projected", "m-1", "message", 800, 1);
        insertTag(db, "ses-projected", "m-2", "message", 200, 2);
        queuePendingOp(db, "ses-projected", 1, "drop", 1);
        let content = "a".repeat(800);
        const targets = new Map<number, TagTarget>([
            [
                1,
                {
                    getContent: () => content,
                    setContent: (replacement) => {
                        content = replacement;
                        return true;
                    },
                },
            ],
        ]);

        const evaluate = (ride: "none" | "publishedHistory" | "explicitFlush") =>
            checkCompartmentTrigger(
                db,
                "ses-projected",
                makeSessionMeta("ses-projected", 60),
                { percentage: 61, inputTokens: 122_000 },
                60,
                63,
                6500,
                undefined,
                undefined,
                undefined,
                undefined,
                undefined,
                undefined,
                undefined,
                {
                    hardFold: false,
                    force: false,
                    explicitFlush: ride === "explicitFlush",
                    publishedHistory: ride === "publishedHistory",
                },
                capturePendingDropEligibility(targets, new Set()),
            );
        const log = spyOn(logger, "sessionLog").mockImplementation(() => {});
        try {
            // The first evaluation requests a history publication without applying queued drops.
            expect(evaluate("none")).toMatchObject({
                shouldFire: true,
                reason: "projected_headroom",
            });
            expect(getPendingOps(db, "ses-projected")).toHaveLength(1);
            // Published history permits the pending drop to apply on the publication pass.
            expect(evaluate("explicitFlush")).toEqual({ shouldFire: false });
            expect(evaluate("publishedHistory")).toEqual({ shouldFire: false });
            applyPendingOperations("ses-projected", db, targets, new Set());
            expect(content).toBe("[dropped §1§]");
            expect(getPendingOps(db, "ses-projected")).toHaveLength(0);
            expect(
                getTagsBySession(db, "ses-projected").find((tag) => tag.tagNumber === 1)?.status,
            ).toBe("dropped");
            expect(
                log.mock.calls.some(
                    ([, message]) =>
                        String(message).includes("historian redundancy skip") &&
                        String(message).includes("ride=publishedHistory"),
                ),
            ).toBe(true);
        } finally {
            log.mockRestore();
        }
    });

    it("the redundancy skip never credits a ride a held pass cannot take", () => {
        useTempDataHome("compartment-trigger-held-ride-");
        createOpenCodeDb("ses-held-ride", [
            { id: "m-1", role: "user", text: "a ".repeat(3500) },
            { id: "m-2", role: "assistant", text: "done" },
            { id: "m-3", role: "user", text: "b ".repeat(3500) },
            { id: "m-4", role: "assistant", text: "done" },
            { id: "m-5", role: "user", text: "c ".repeat(3500) },
            { id: "m-6", role: "assistant", text: "done" },
            ...Array.from({ length: 5 }, (_, i) => ({
                id: `m-${i + 7}`,
                role: "user",
                text: `protected ${i}`,
            })),
        ]);
        const db = openDatabase();
        insertTag(db, "ses-held-ride", "m-1", "message", 800, 1);
        insertTag(db, "ses-held-ride", "m-2", "message", 200, 2);
        queuePendingOp(db, "ses-held-ride", 1, "drop", 1);
        const targets = new Map<number, TagTarget>([
            [1, { getContent: () => "a".repeat(800), setContent: () => true }],
        ]);
        const evaluate = (gate?: { signedThinkingHold: boolean; emergency?: boolean }) =>
            checkCompartmentTrigger(
                db,
                "ses-held-ride",
                makeSessionMeta("ses-held-ride", 60),
                { percentage: 61, inputTokens: 122_000 },
                60,
                63,
                6500,
                undefined,
                undefined,
                undefined,
                undefined,
                undefined,
                undefined,
                undefined,
                {
                    hardFold: false,
                    force: false,
                    explicitFlush: true,
                    publishedHistory: true,
                    ...(gate
                        ? {
                              permission: {
                                  signedThinkingHold: gate.signedThinkingHold,
                                  firstRender: false,
                                  emergency: gate.emergency === true,
                              },
                          }
                        : {}),
                },
                capturePendingDropEligibility(targets, new Set()),
            );
        const log = spyOn(logger, "sessionLog").mockImplementation(() => {});
        try {
            // An unheld pass takes the flush ride, so the queued drop makes the
            // summarizer redundant on this pass.
            expect(evaluate({ signedThinkingHold: false })).toEqual({ shouldFire: false });
            // A held pass cancels its flush and history rides: the drop stays queued,
            // so the skip must not count it and the historian fires.
            expect(evaluate({ signedThinkingHold: true })).toMatchObject({
                shouldFire: true,
                reason: "projected_headroom",
            });
            // Emergency pressure admits work even on a held pass.
            expect(evaluate({ signedThinkingHold: true, emergency: true })).toEqual({
                shouldFire: false,
            });
            expect(getPendingOps(db, "ses-held-ride")).toHaveLength(1);
        } finally {
            log.mockRestore();
        }
    });

    it("projects over-budget reasoning only when the provider can clear it from the wire", async () => {
        // Match issue #274's shape: at 36.8% usage, 70% of tagged bytes are
        // aged reasoning. Counting it as reclaimable projects 11.0%, below the
        // 16.2% post-drop target; a provider that cannot clear it must instead
        // fire the historian at the real 36.8% pressure.
        useTempDataHome("compartment-trigger-unavailable-reasoning-");
        const sessionId = "ses-unavailable-reasoning";
        createOpenCodeDb(sessionId, [
            { id: "m-1", role: "user", text: "a ".repeat(3500) },
            { id: "m-2", role: "assistant", text: "done" },
            { id: "m-3", role: "user", text: "b ".repeat(3500) },
            { id: "m-4", role: "assistant", text: "done" },
            { id: "m-5", role: "user", text: "c ".repeat(3500) },
            { id: "m-6", role: "assistant", text: "done" },
            { id: "m-7", role: "user", text: "protected tail 1" },
            { id: "m-8", role: "user", text: "protected tail 2" },
            { id: "m-9", role: "user", text: "protected tail 3" },
            { id: "m-10", role: "user", text: "protected tail 4" },
            { id: "m-11", role: "user", text: "protected tail 5" },
        ]);
        const db = openDatabase();
        // Total tagged bytes = 1,000; tag 1's 700 reasoning bytes are old
        // enough for clearing because tag 51 establishes the age cutoff.
        insertTag(db, sessionId, "m-1", "message", 299, 1, 700);
        insertTag(db, sessionId, "m-11", "message", 1, 51);
        expect(
            await prewarmTagOwners(
                db,
                sessionId,
                sessionDecisionCalibration(db, sessionId).proseRatio,
            ),
        ).toBe(true);
        const runTrigger = (reasoningProjection: {
            providerID?: string;
            canClearReasoning?: boolean;
        }) =>
            checkCompartmentTrigger(
                db,
                sessionId,
                makeSessionMeta(sessionId, 36.8),
                { percentage: 36.8, inputTokens: 736_000 },
                36.8,
                21.6,
                6500,
                50,
                undefined,
                undefined,
                undefined,
                undefined,
                undefined,
                reasoningProjection,
                { hardFold: false, force: false, explicitFlush: true, publishedHistory: false },
            );

        // Mutation direction: removing the provider gate would count the 700
        // reasoning bytes, project 11.0%, and make this assertion fail.
        expect(runTrigger({ providerID: "opencode" })).toMatchObject({
            shouldFire: true,
            reason: "projected_headroom",
        });
        // Anthropic safely clears reasoning through its empty-content sentinel,
        // so the aged bytes stay projected as reclaimable and suppress this fire.
        expect(runTrigger({ providerID: "anthropic" })).toEqual({ shouldFire: false });
        // Pi clears typed thinking for every provider, so its explicit shared
        // trigger capability retains the same projection on an OpenCode-like id.
        expect(runTrigger({ providerID: "opencode", canClearReasoning: true })).toEqual({
            shouldFire: false,
        });
    });

    it("does not force-fire at 80% when pending drops are enough to bring usage below target", () => {
        useTempDataHome("compartment-trigger-force-skip-");
        createOpenCodeDb("ses-force-skip", [
            { id: "m-1", role: "user", text: "setup" },
            { id: "m-2", role: "assistant", text: "done" },
            { id: "m-3", role: "user", text: "follow-up" },
        ]);
        const db = openDatabase();
        insertTag(db, "ses-force-skip", "m-1", "message", 800, 1);
        insertTag(db, "ses-force-skip", "m-2", "message", 200, 2);
        queuePendingOp(db, "ses-force-skip", 1, "drop", 1);

        const log = spyOn(logger, "sessionLog").mockImplementation(() => {});
        const result = checkCompartmentTrigger(
            db,
            "ses-force-skip",
            makeSessionMeta("ses-force-skip", 79),
            { percentage: 82, inputTokens: 164_000 },
            79,
            65,
            6500,
            undefined,
            undefined,
            undefined,
            undefined,
            undefined,
            undefined,
            undefined,
            { hardFold: false, force: true, explicitFlush: false, publishedHistory: false },
            capturePendingDropEligibility(
                new Map([
                    [
                        1,
                        {
                            getContent: () => "a".repeat(800),
                            setContent: () => true,
                        },
                    ],
                ]),
                new Set(),
            ),
        );

        expect(result).toEqual({ shouldFire: false });
        expect(
            log.mock.calls.some(
                ([, message]) =>
                    String(message).includes("historian redundancy skip") &&
                    String(message).includes("ride=force"),
            ),
        ).toBe(true);
        log.mockRestore();
    });

    it("does not skip the historian at 95% when queued drops are active_thinking or protected", () => {
        useTempDataHome("compartment-trigger-blocked-drops-");
        const sessionId = "ses-blocked-drops";
        createOpenCodeDb(sessionId, [
            { id: "m-1", role: "user", text: "a ".repeat(3500) },
            { id: "m-2", role: "assistant", text: "b ".repeat(3500) },
            { id: "m-3", role: "user", text: "live prompt" },
            { id: "m-4", role: "assistant", text: "live response" },
        ]);
        const db = openDatabase();
        insertTag(db, sessionId, "m-1", "message", 800, 1);
        insertTag(db, sessionId, "m-2", "message", 200, 2);
        queuePendingOp(db, sessionId, 1, "drop", 1);
        queuePendingOp(db, sessionId, 2, "drop", 1);
        const targets = new Map<number, TagTarget>([
            [
                1,
                {
                    thinkingDropProtected: true,
                    getContent: () => "a".repeat(800),
                    setContent: () => false,
                },
            ],
            [2, { getContent: () => "b".repeat(200), setContent: () => false }],
        ]);
        let eligible: ReadonlySet<number> | undefined;
        const diagnostics: Record<string, number>[] = [];
        expect(
            applyPendingOperations(
                sessionId,
                db,
                targets,
                new Set([2]),
                undefined,
                undefined,
                [],
                new Set(),
                undefined,
                (batch) => diagnostics.push(batch.reasons),
                (snapshot) => {
                    eligible = snapshot;
                },
            ),
        ).toBe(false);
        expect(diagnostics).toEqual([{ active_thinking: 1, protected: 1 }]);
        expect(eligible?.size).toBe(0);
        const evaluate = (snapshot?: ReadonlySet<number>) =>
            checkCompartmentTrigger(
                db,
                sessionId,
                makeSessionMeta(sessionId, 95),
                { percentage: 95, inputTokens: 19_000 },
                95,
                75,
                6500,
                undefined,
                undefined,
                undefined,
                20_000,
                undefined,
                undefined,
                { canClearReasoning: false },
                { hardFold: false, force: true, explicitFlush: true, publishedHistory: false },
                snapshot,
            );
        expect(evaluate(eligible)).toMatchObject({ shouldFire: true, reason: "force_band" });
        // Before any apply view exists, an optimistic queue alone cannot suppress history.
        expect(evaluate()).toMatchObject({ shouldFire: true, reason: "force_band" });
    });

    it("invalidates queued-drop credit on a new turn or changed protection inputs", () => {
        useTempDataHome("compartment-trigger-drop-epoch-");
        const db = openDatabase();
        const sessionId = "ses-drop-epoch";
        insertTag(db, sessionId, "m1", "message", 800, 1);
        const input = projectLkgEntry([
            { info: { id: "u1", role: "user" }, parts: [{ type: "text", text: "request" }] },
        ]);
        const nextTurn = projectLkgEntry([
            { info: { id: "u2", role: "user" }, parts: [{ type: "text", text: "next request" }] },
        ]);
        const key = () => pendingDropEligibilityKey(db, sessionId, input, { protectedTools: 3 });
        const cache = createPendingDropEligibilityCache();
        const targets = new Map<number, TagTarget>([
            [1, { getContent: () => "a".repeat(800), setContent: () => true }],
        ]);
        const liveView = capturePendingDropEligibility(targets, new Set());
        expect(liveView.has(1)).toBe(true);
        cache.record(sessionId, key(), liveView);
        expect(cache.read(sessionId, key())?.has(1)).toBe(true);
        expect(
            cache.read(
                sessionId,
                pendingDropEligibilityKey(db, sessionId, nextTurn, { protectedTools: 3 }),
            ),
        ).toBeUndefined();
        // A formerly blocked drop gets credit only after the current apply view admits it.
        cache.record(sessionId, key(), capturePendingDropEligibility(targets, new Set([1])));
        expect(cache.read(sessionId, key())?.has(1)).toBe(false);
        const nextKey = pendingDropEligibilityKey(db, sessionId, nextTurn, { protectedTools: 3 });
        expect(cache.read(sessionId, nextKey)).toBeUndefined();
        cache.record(sessionId, nextKey, capturePendingDropEligibility(targets, new Set()));
        expect(cache.read(sessionId, nextKey)?.has(1)).toBe(true);
        expect(
            cache.read(
                sessionId,
                pendingDropEligibilityKey(db, sessionId, nextTurn, { protectedTools: 4 }),
            ),
        ).toBeUndefined();
        cache.record(sessionId, key(), liveView);
        insertTag(db, sessionId, "tool-owner", "tool", 50, 2);
        expect(cache.read(sessionId, key())).toBeUndefined();
    });

    it("keeps raised-threshold usage below the force band on the proactive ladder", () => {
        useTempDataHome("compartment-trigger-derived-force-band-");
        const sessionId = "ses-derived-force-band";
        createOpenCodeDb(sessionId, [
            { id: "m-1", role: "user", text: "a ".repeat(3500) },
            { id: "m-2", role: "assistant", text: "b ".repeat(3500) },
            { id: "m-3", role: "user", text: "live prompt" },
            { id: "m-4", role: "assistant", text: "live response" },
        ]);
        const db = openDatabase();
        insertCoveredMessageTag(db, sessionId, "m-1", 1, 7_000);

        // With T=90 the force band is 92. Reverting the trigger to literal 80
        // would force-fire this runnable head instead of reaching the proactive floor.
        expect(
            checkCompartmentTrigger(
                db,
                sessionId,
                makeSessionMeta(sessionId, 85),
                { percentage: 86, inputTokens: 17_200 },
                85,
                90,
                6_500,
                undefined,
                undefined,
                undefined,
                20_000,
            ),
        ).toEqual({ shouldFire: false });
    });

    it("force-fires at the unchanged default-config band", () => {
        useTempDataHome("compartment-trigger-default-force-band-");
        const sessionId = "ses-default-force-band";
        createOpenCodeDb(sessionId, [
            { id: "m-1", role: "user", text: "a ".repeat(3500) },
            { id: "m-2", role: "assistant", text: "b ".repeat(3500) },
            { id: "m-3", role: "user", text: "live prompt" },
            { id: "m-4", role: "assistant", text: "live response" },
        ]);
        const db = openDatabase();

        expect(
            checkCompartmentTrigger(
                db,
                sessionId,
                makeSessionMeta(sessionId, 84),
                { percentage: 85, inputTokens: 17_000 },
                84,
                65,
                6_500,
                undefined,
                undefined,
                undefined,
                20_000,
            ),
        ).toMatchObject({ shouldFire: true, reason: "force_band" });
    });

    it("does not fire when only unsummarized history is inside the protected tail", () => {
        //#given: 3 messages, all 3 are user turns so protected tail covers all
        useTempDataHome("compartment-trigger-protected-only-");
        createOpenCodeDb("ses-protected-only", [
            { id: "m-1", role: "user", text: "a".repeat(200) },
            { id: "m-2", role: "user", text: "b".repeat(200) },
            { id: "m-3", role: "user", text: "c".repeat(200) },
        ]);
        const db = openDatabase();

        //#when
        const result = checkCompartmentTrigger(
            db,
            "ses-protected-only",
            makeSessionMeta("ses-protected-only", 62),
            { percentage: 63, inputTokens: 126_000 },
            62,
            65,
            6500,
        );

        //#then: no eligible prefix — should not fire
        expect(result).toEqual({ shouldFire: false });
    });

    it("fires proactively when meaningful eligible history exists before protected tail", () => {
        //#given: 8 user turns with big content — last 5 are protected, first 3 are eligible
        useTempDataHome("compartment-trigger-eligible-prefix-");
        createOpenCodeDb("ses-eligible-prefix", [
            { id: "m-1", role: "user", text: "a ".repeat(3500) },
            { id: "m-2", role: "assistant", text: "done" },
            { id: "m-3", role: "user", text: "b ".repeat(3500) },
            { id: "m-4", role: "assistant", text: "done" },
            { id: "m-5", role: "user", text: "c ".repeat(3500) },
            { id: "m-6", role: "assistant", text: "done" },
            { id: "m-7", role: "user", text: "protected 1" },
            { id: "m-8", role: "user", text: "protected 2" },
            { id: "m-9", role: "user", text: "protected 3" },
            { id: "m-10", role: "user", text: "protected 4" },
            { id: "m-11", role: "user", text: "protected 5" },
        ]);
        const db = openDatabase();

        //#when: no pending drops, percentage above proactive threshold
        const result = checkCompartmentTrigger(
            db,
            "ses-eligible-prefix",
            makeSessionMeta("ses-eligible-prefix", 62),
            { percentage: 63, inputTokens: 126_000 },
            62,
            65,
            6500,
        );

        //#then: fires because the eligible prefix (m-1 to m-6) is meaningful
        expect(result).toMatchObject({ shouldFire: true, reason: "projected_headroom" });
    });

    it("does NOT tail_size-fire a tool-heavy tail whose narratable (TC) content is thin", () => {
        //#given: a low-pressure session whose eligible head is dominated by huge
        // tool OUTPUT (stripped to one-line TC: summaries in the chunked view).
        // True-raw is enormous; the narratable content is a few hundred tokens.
        // Pre-fix, tail_size fired on true-raw at 25% usage and produced a
        // confetti compartment per few file reads (observed live on Pi:
        // spans degraded 155 -> 27 messages/compartment over one session).
        useTempDataHome("compartment-trigger-tool-heavy-");
        const sessionId = "ses-tool-heavy-thin";
        const messages: Array<{ id: string; role: string; text?: string }> = [];
        for (let i = 1; i <= 6; i++) {
            messages.push({ id: `m-u${i}`, role: "user", text: `short question ${i}` });
            // Assistant turn whose part is a tool result carrying ~40K chars of
            // output — counts fully toward true-raw, collapses to a TC: line.
            messages.push({ id: `m-a${i}`, role: "assistant", text: undefined });
        }
        // Protected tail filler.
        for (let i = 1; i <= 5; i++) {
            messages.push({ id: `m-p${i}`, role: "user", text: `protected ${i}` });
        }
        createOpenCodeDb(sessionId, messages);
        // Attach the huge tool outputs as tool parts on the assistant messages.
        const ocPath = join(process.env.XDG_DATA_HOME!, "opencode", "opencode.db");
        const oc = new Database(ocPath);
        try {
            const insertPart = oc.prepare(
                "INSERT INTO part (message_id, session_id, time_created, time_updated, data) VALUES (?, ?, ?, ?, ?)",
            );
            for (let i = 1; i <= 6; i++) {
                insertPart.run(
                    `m-a${i}`,
                    sessionId,
                    i * 2,
                    i * 2,
                    JSON.stringify({
                        type: "tool",
                        callID: `read:${i}`,
                        tool: "read",
                        state: {
                            status: "completed",
                            input: { filePath: `/tmp/file-${i}.ts` },
                            output: `line of file content ${i} `.repeat(1600),
                        },
                    }),
                );
            }
        } finally {
            closeQuietly(oc);
        }
        const db = openDatabase();
        // Tag-token rows so the cheap pre-gate (live-tail upper bound vs
        // triggerBudget) does NOT short-circuit — the point of this test is
        // the tail_size METRIC, which only evaluates past the gate. The tool
        // tags carry the huge output token counts (true-raw axis).
        for (let i = 1; i <= 6; i++) {
            insertTag(
                db,
                sessionId,
                `read:${i}`,
                "tool",
                40_000,
                i,
                0,
                "read",
                64,
                `m-a${i}`,
                null,
                {
                    tokenCount: 10_000,
                    inputTokenCount: 16,
                    reasoningTokenCount: 0,
                },
            );
        }

        //#when: LOW pressure (25%) — far below the proactive floor. The only
        // trigger that could fire is tail_size.
        const result = checkCompartmentTrigger(
            db,
            sessionId,
            makeSessionMeta(sessionId, 25),
            { percentage: 25, inputTokens: 50_000 },
            25,
            65,
            5_000,
        );

        //#then: must NOT fire — the historian has nothing substantial to
        // narrate. Pressure paths (63%/80%) remain the relief for occupancy.
        expect(result.shouldFire).toBe(false);
    });
});
