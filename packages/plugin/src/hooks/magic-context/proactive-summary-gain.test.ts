import { expect, test } from "bun:test";
import {
    getOrCreateSessionMeta,
    markProtectedTailPolicyV3Seeded,
} from "../../features/magic-context/storage";
import { initializeDatabase } from "../../features/magic-context/storage-db";
import { recordOverflowDetected } from "../../features/magic-context/storage-meta-persisted";
import { Database } from "../../shared/sqlite";
import { checkCompartmentTrigger } from "./compartment-trigger";
import { withRawMessageProvider } from "./read-session-chunk";
import type { RawMessage } from "./read-session-raw";

const WINDOW = 400_000;
const EXECUTE = 63;
const FLOOR = 61;

const step = (ordinal: number, words: number): RawMessage => ({
    id: `m${ordinal}`,
    ordinal,
    role: "assistant",
    parts: [
        {
            type: "tool",
            callID: `call-${ordinal}`,
            tool: "read",
            state: {
                status: "completed",
                input: { path: `file-${ordinal}` },
                output: "result ".repeat(words),
            },
        },
    ],
});

/** `head` messages of about 3,500 tokens can be summarized; the last message is protected. */
function decide(
    head: number,
    percentage: number,
    {
        recovery = false,
        contextLimit = WINDOW,
        reportedLimit = contextLimit,
        execute = EXECUTE,
        triggerBudget = 12_600,
    }: {
        recovery?: boolean;
        contextLimit?: number;
        /** What the caller knows of the window; 0 when it knows nothing. */
        reportedLimit?: number;
        execute?: number;
        triggerBudget?: number;
    } = {},
) {
    const db = new Database(":memory:");
    const sessionId = "proactive-gain";
    const originalEnv = process.env.NODE_ENV;
    process.env.NODE_ENV = "production";
    try {
        initializeDatabase(db);
        markProtectedTailPolicyV3Seeded(db, sessionId, 1);
        if (recovery) {
            getOrCreateSessionMeta(db, sessionId);
            recordOverflowDetected(db, sessionId, contextLimit);
        }
        const messages = [
            ...Array.from({ length: head }, (_, index) => step(index + 1, 3_450)),
            step(head + 1, 60_000),
        ];
        const result = withRawMessageProvider(sessionId, { readMessages: () => messages }, () =>
            checkCompartmentTrigger(
                db,
                sessionId,
                getOrCreateSessionMeta(db, sessionId),
                { percentage, inputTokens: (contextLimit * percentage) / 100 },
                percentage,
                execute,
                triggerBudget,
                undefined,
                { enabled: false, min_clusters: 3 },
                undefined,
                reportedLimit,
            ),
        );
        return {
            reason: result.reason,
            range: result.boundarySnapshot && [
                result.boundarySnapshot.offset,
                result.boundarySnapshot.eligibleEndOrdinal - 1,
            ],
        };
    } finally {
        if (originalEnv === undefined) delete process.env.NODE_ENV;
        else process.env.NODE_ENV = originalEnv;
        db.close();
    }
}

test("two messages just above the floor wait, and a repeated check does not start a run", () => {
    expect(decide(2, FLOOR + 0.5)).toEqual({ reason: undefined, range: undefined });
    // The decision uses only stored state and this pass, as after a restart.
    expect(decide(2, FLOOR + 1.9)).toEqual({ reason: undefined, range: undefined });
});

test("a range that waited is summarized from its first message with the next one", () => {
    expect(decide(3, FLOOR + 0.6)).toEqual({ reason: "projected_headroom", range: [1, 3] });
});

test.each([
    ["far below the floor", 2, 30, undefined],
    ["30 messages just above the floor", 30, FLOOR + 0.5, "projected_headroom"],
    ["2 messages at the execute threshold", 2, EXECUTE, "projected_headroom"],
] as const)("the smallest gain does not change: %s", (_name, head, percentage, reason) => {
    expect(decide(head, percentage).reason).toBe(reason);
});

test("overflow recovery and a small window do not wait", () => {
    expect(decide(2, FLOOR + 0.5, { recovery: true }).reason).toBe("projected_headroom");
    expect(decide(2, FLOOR + 0.5, { contextLimit: 200_000 }).reason).toBe("projected_headroom");
});

test("an unknown window is taken from the usage reading", () => {
    expect(decide(2, FLOOR + 0.5, { reportedLimit: 0 }).reason).toBeUndefined();
    expect(decide(3, FLOOR + 0.5, { reportedLimit: 0 }).reason).toBe("projected_headroom");
});

// A threshold set in tokens gives a fraction of a percent.
test.each([
    84, 12.5,
])("at a threshold of %d percent a small head waits only below the threshold", (execute) => {
    expect(decide(2, execute - 1, { execute }).reason).toBeUndefined();
    expect(decide(3, execute - 1, { execute }).reason).toBe("projected_headroom");
    expect(decide(2, execute, { execute }).reason).toBe("projected_headroom");
});

test("a head large enough to summarize for its size does not wait for the smallest gain", () => {
    expect(decide(2, FLOOR + 0.5, { triggerBudget: 1 }).reason).toBe("tail_size");
});
