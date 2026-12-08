/// <reference types="bun-types" />

import { afterEach, describe, expect, it } from "bun:test";
import { initializeDatabase } from "../../features/magic-context/storage-db";
import { Database } from "../../shared/sqlite";
import { closeQuietly } from "../../shared/sqlite-helpers";
import {
    deriveProtectedTailTokenTarget,
    resolveBoundaryContext,
    resolveProtectedTailBoundary,
} from "./protected-tail-boundary";
import type { RawMessage } from "./read-session-raw";
import { setRawMessageProvider } from "./read-session-chunk";

const openDbs: Database[] = [];
const unregisterProviders: Array<() => void> = [];

afterEach(() => {
    for (const unregister of unregisterProviders.splice(0)) {
        unregister();
    }
    for (const db of openDbs.splice(0)) {
        closeQuietly(db);
    }
});

describe("protected_tail_tokens (issue #1078)", () => {
    it("preserves default ABS_CAP=96k and (1 - usage) scaling when protectedTailTokens is omitted", () => {
        const at85 = deriveProtectedTailTokenTarget({
            contextLimit: 1_000_000,
            executeThresholdPercentage: 85,
            usagePercentage: 85,
        });
        expect(at85.ceilingN).toBe(96_000);
        expect(at85.N).toBe(38_250);

        const at50 = deriveProtectedTailTokenTarget({
            contextLimit: 1_000_000,
            executeThresholdPercentage: 85,
            usagePercentage: 50,
        });
        expect(at50.N).toBe(96_000);
    });

    it("keeps configured protectedTailTokens verbatim across usage percentages without ABS_CAP or (1 - usage) decay", () => {
        for (const usagePercentage of [50, 60, 75, 85, 90]) {
            const target = deriveProtectedTailTokenTarget({
                contextLimit: 1_000_000,
                executeThresholdPercentage: 85,
                usagePercentage,
                protectedTailTokens: 300_000,
            });
            expect(target.N).toBe(300_000);
            expect(target.effectiveFloor).toBe(300_000);
            expect(target.ceilingN).toBe(target.usable - target.headroom);
            expect(target.clamped).toBeUndefined();
        }
    });

    it("clamps to usable - headroom and marks clamped when protectedTailTokens exceeds the window", () => {
        const target = deriveProtectedTailTokenTarget({
            contextLimit: 128_000,
            executeThresholdPercentage: 65,
            usagePercentage: 65,
            protectedTailTokens: 300_000,
            sessionId: "ses-clamp-test-1078",
        });

        const expectedCeiling = target.usable - target.headroom;
        expect(target.ceilingN).toBe(expectedCeiling);
        expect(target.N).toBe(expectedCeiling);
        expect(target.clamped).toBe(true);
        expect(target.requestedFloor).toBe(300_000);
    });

    it("keeps the configured tail floor across resolveProtectedTailBoundary passes", () => {
        const sessionId = "ses-boundary-1078";
        const db = new Database(":memory:");
        initializeDatabase(db);
        openDbs.push(db);

        // Build 20 messages of ~25k tokens each (~500k tokens total).
        const bigText = "word ".repeat(25_000);
        const messages: RawMessage[] = [];
        for (let i = 1; i <= 20; i++) {
            messages.push({
                ordinal: i,
                id: `msg-${i}`,
                role: i % 2 === 1 ? "user" : "assistant",
                parts: [{ type: "text", text: bigText }],
            });
        }

        unregisterProviders.push(
            setRawMessageProvider(sessionId, {
                readMessages: () => messages,
            }),
        );

        const ctx = resolveBoundaryContext({
            db,
            sessionId,
            mode: "pi-trigger",
            contextLimit: 1_000_000,
            executeThresholdPercentage: 85,
            protectedTailTokens: 300_000,
            usage: { percentage: 85, inputTokens: 850_000 },
            usageSource: "live",
            providerShapeVersion: "pi-folded-v1",
            cacheNamespace: `pi:${sessionId}`,
        });

        const snapshot = resolveProtectedTailBoundary(ctx);
        expect(snapshot.N).toBe(300_000);
        expect(snapshot.protectedTailTokens).toBe(300_000);
        // With ~31k tokens/message and N=300k, at least 10 messages (~312k tokens) stay in the protected tail.
        const keptMessages = messages.length - snapshot.protectedTailStart + 1;
        expect(keptMessages).toBeGreaterThanOrEqual(10);
        expect(snapshot.eligibleEndOrdinal).toBeLessThanOrEqual(snapshot.protectedTailStart);

        // Compare against omitted protectedTailTokens at 85% usage (N = 38,250 -> ~2 messages kept).
        const defaultSnapshot = resolveProtectedTailBoundary(
            resolveBoundaryContext({
                db,
                sessionId,
                mode: "pi-trigger",
                contextLimit: 1_000_000,
                executeThresholdPercentage: 85,
                usage: { percentage: 85, inputTokens: 850_000 },
                usageSource: "live",
                providerShapeVersion: "pi-folded-v1",
                cacheNamespace: `pi:${sessionId}`,
            }),
        );
        expect(defaultSnapshot.N).toBe(38_250);
        expect(messages.length - defaultSnapshot.protectedTailStart + 1).toBeLessThan(keptMessages);
    });
});
