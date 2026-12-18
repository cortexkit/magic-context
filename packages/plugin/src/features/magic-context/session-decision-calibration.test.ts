/// <reference types="bun-types" />

import { describe, expect, it } from "bun:test";
import { CALIBRATION_TABLE_REVISION } from "../../hooks/magic-context/tokenizer-calibration";
import calibrationSeeds from "../../hooks/magic-context/tokenizer-calibration-seeds.json";
import { Database } from "../../shared/sqlite";
import {
    HYGIENE_PROVIDER_UNITS_VERSION,
    runWithRequestOnlyCalibration,
    sessionDecisionCalibration,
    sessionHygieneUnitsVersion,
    transitionSessionHygieneUnits,
} from "./session-decision-calibration";

function createDb(): Database {
    const db = new Database(":memory:");
    db.exec(`
        CREATE TABLE session_meta (
            session_id TEXT PRIMARY KEY,
            cached_m0_model_key TEXT,
            last_observed_model_key TEXT,
            deferred_execute_state TEXT,
            last_nudge_undropped INTEGER DEFAULT 0,
            last_nudge_level TEXT DEFAULT ''
        )
    `);
    return db;
}

function protectedCount(ratio: number): { count: number; cutoff: number } {
    let count = 3;
    while (count < 40 && Math.ceil(count * 1_000 * ratio) < 30_000) count += 1;
    return { count, cutoff: 41 - count };
}

function frozenFableState(): string {
    return JSON.stringify({
        unrelatedLegacyKey: { retained: true },
        magicContextTokenizerCalibration: {
            active: {
                revision: "frozen-family-v1",
                providerId: "anthropic",
                modelId: "claude-fable-5-1",
                systemRatio: 1.511497,
                toolsRatio: 1.551639,
                proseRatio: 1.571778,
                source: "seed",
            },
        },
    });
}

const neutralRatios = { systemRatio: 1, toolsRatio: 1, proseRatio: 1 };

function ratios({ systemRatio, toolsRatio, proseRatio }: typeof neutralRatios) {
    return { systemRatio, toolsRatio, proseRatio };
}

function readState(db: Database, sessionId: string): string {
    return db
        .prepare("SELECT deferred_execute_state FROM session_meta WHERE session_id = ?")
        .get(sessionId)!.deferred_execute_state as string;
}

describe("model-name calibration readback", () => {
    it("keeps every listed ratio and reuses the ratio adopted for unlisted providers", () => {
        // Expected values for unlisted providers come from the named seed, not the resolver.
        const unlisted = [
            ["gateway/gemini-3.9-flash", "google/gemini-3.8-flash"],
            ["azure/gpt-6.2-sol", "openai/gpt-6.1-sol"],
            ["google-vertex/claude-fable-5-2", "anthropic/claude-fable-5-1"],
            ["opencode-zen/claude-opus-5", "anthropic/claude-opus-5"],
            ["gateway/claude-sonnet-5", "anthropic/claude-sonnet-5"],
            ["gateway/claude-haiku-4-5", "anthropic/claude-haiku-4-5"],
            ["gateway/grok-4-latest", "xai/grok-4-latest"],
            ["gateway/grok-code-fast-1", "xai/grok-code-fast-1"],
            ["gateway/qwen-3-235b", "cerebras/qwen-3-235b"],
            ["gateway/zai-glm-4.7", "cerebras/zai-glm-4.7"],
            ["gateway/gpt-oss-120b", "cerebras/gpt-oss-120b"],
            [
                "gateway/accounts/fireworks/models/glm-5p1",
                "fireworks-ai/accounts/fireworks/models/glm-5p1",
            ],
            [
                "gateway/accounts/fireworks/models/deepseek-v3p2",
                "fireworks-ai/accounts/fireworks/models/deepseek-v3p2",
            ],
            ["gateway/glm-4.7", "zai/glm-4.7"],
            ["gateway/kimi-k2.6", "opencode-go/kimi-k2.6"],
            ["gateway/kimi-for-coding", "moonshot/kimi-for-coding"],
            ["gateway/muse-spark", "meta/muse-spark"],
        ] as const;
        const table = new Map(
            calibrationSeeds.map((seed) => [
                seed.prefix,
                ratios({ ...seed, proseRatio: seed.proseRatio ?? 1 }),
            ]),
        );
        const cases = [
            ...table,
            ...unlisted.map(([modelKey, seed]) => {
                const expected = table.get(seed);
                if (!expected) throw new Error(`Missing expected calibration seed: ${seed}`);
                return [modelKey, expected] as const;
            }),
            ["gateway/unknown-model", neutralRatios] as const,
            // Listed providers with no matching model and prefixed Bedrock ids stay neutral.
            ["opencode/claude-opus-5", neutralRatios] as const,
            ["opencode/gpt-6-astra", neutralRatios] as const,
            ["amazon-bedrock/anthropic.claude-opus-5", neutralRatios] as const,
            ["google/claude-opus-5", neutralRatios] as const,
            ["github-copilot/gpt-6-astra", neutralRatios] as const,
            ["openrouter/gpt-6-astra", neutralRatios] as const,
        ];
        const db = createDb();
        try {
            const insert = db.prepare("INSERT INTO session_meta (session_id) VALUES (?)");
            const actual = cases.map(([modelKey]) => {
                insert.run(modelKey);
                const before = sessionDecisionCalibration(db, modelKey);
                const adopted = sessionDecisionCalibration(db, modelKey, {
                    modelKey,
                    bustPermitted: true,
                });
                const after = sessionDecisionCalibration(db, modelKey);
                return {
                    modelKey,
                    before: ratios(before),
                    adopted: ratios(adopted),
                    after: ratios(after),
                };
            });
            expect(actual).toEqual(
                cases.map(([modelKey, expected]) => ({
                    modelKey,
                    before: neutralRatios,
                    adopted: expected,
                    after: expected,
                })),
            );
            db.exec(`CREATE TRIGGER reject_state_rewrite
                BEFORE UPDATE OF deferred_execute_state ON session_meta
                BEGIN SELECT RAISE(FAIL, 'calibration state was rewritten'); END`);
            for (const [modelKey] of cases) {
                sessionDecisionCalibration(db, modelKey, { bustPermitted: true, modelKey });
            }
        } finally {
            db.close();
        }
    });

    it("does not read or rewrite an unmarked model-name entry on defer", () => {
        const db = createDb();
        try {
            const state = frozenFableState()
                .replace('"anthropic"', '"gateway"')
                .replace('"seed"', '"model-id"');
            const modelKey = "gateway/claude-fable-5-1";
            db.prepare(
                "INSERT INTO session_meta (session_id, cached_m0_model_key, deferred_execute_state) VALUES (?, ?, ?)",
            ).run("session", modelKey, state);
            const defer = sessionDecisionCalibration(db, "session", {
                bustPermitted: false,
                modelKey,
            });
            expect(ratios(defer)).toEqual(neutralRatios);
            expect(readState(db, "session")).toBe(state);
        } finally {
            db.close();
        }
    });

    it("logs the first adoption of a known ratio once", () => {
        const db = createDb();
        try {
            const logs: string[] = [];
            for (const modelKey of ["anthropic/claude-fable-5-1", "gateway/claude-fable-5-1"]) {
                db.prepare("INSERT INTO session_meta (session_id) VALUES (?)").run(modelKey);
                const pass = {
                    bustPermitted: true,
                    modelKey,
                    bustReason: "force",
                    onAdopt: (message: string) => logs.push(message),
                };
                sessionDecisionCalibration(db, modelKey, pass);
                expect(logs.splice(0)).toEqual([
                    `calibration revision unfrozen → ${CALIBRATION_TABLE_REVISION} adopted (bust=force)`,
                ]);
            }
        } finally {
            db.close();
        }
    });
});

describe("session decision calibration freeze", () => {
    it("replays the frozen revision across defer restart and adopts the table only on bust", () => {
        const db = createDb();
        db.prepare(
            "INSERT INTO session_meta (session_id, cached_m0_model_key, deferred_execute_state) VALUES (?, ?, ?)",
        ).run("session", "unknown/new-model", frozenFableState());

        const firstDefer = sessionDecisionCalibration(db, "session");
        const restartedDefer = sessionDecisionCalibration(db, "session");
        expect(firstDefer.revision).toBe("frozen-family-v1");
        expect(restartedDefer.revision).toBe("frozen-family-v1");
        expect(protectedCount(firstDefer.toolsRatio)).toEqual({ count: 20, cutoff: 21 });
        expect(protectedCount(restartedDefer.toolsRatio)).toEqual({ count: 20, cutoff: 21 });

        const logs: string[] = [];
        const bust = sessionDecisionCalibration(db, "session", {
            bustPermitted: true,
            modelKey: "unknown/new-model",
            bustReason: "force",
            onAdopt: (message) => logs.push(message),
        });
        expect(bust.revision).toBe(CALIBRATION_TABLE_REVISION);
        expect(protectedCount(bust.toolsRatio)).toEqual({ count: 30, cutoff: 11 });
        expect(logs).toEqual([
            `calibration revision frozen-family-v1 → ${CALIBRATION_TABLE_REVISION} adopted (bust=force)`,
        ]);

        const persisted = JSON.parse(
            db
                .prepare("SELECT deferred_execute_state FROM session_meta WHERE session_id = ?")
                .get("session")!.deferred_execute_state as string,
        );
        expect(persisted.unrelatedLegacyKey).toEqual({ retained: true });
    });

    it("keeps v1 watermarks on defer then converts them exactly once on the priced pass", () => {
        const db = createDb();
        db.prepare(
            "INSERT INTO session_meta (session_id, cached_m0_model_key, deferred_execute_state, last_nudge_undropped, last_nudge_level) VALUES (?, ?, ?, ?, ?)",
        ).run(
            "session",
            "anthropic/claude-fable-5-1",
            frozenFableState(),
            20_000,
            JSON.stringify({
                level: "firm",
                ordinal: 4,
                postReduceGraceBaselineU: 10_000,
            }),
        );
        const calibration = sessionDecisionCalibration(db, "session");

        expect(transitionSessionHygieneUnits(db, "session", false, calibration)).toBe(1);
        let row = db
            .prepare(
                "SELECT last_nudge_undropped, last_nudge_level FROM session_meta WHERE session_id = ?",
            )
            .get("session")! as { last_nudge_undropped: number; last_nudge_level: string };
        expect(row.last_nudge_undropped).toBe(20_000);
        expect(JSON.parse(row.last_nudge_level).postReduceGraceBaselineU).toBe(10_000);

        expect(transitionSessionHygieneUnits(db, "session", true, calibration)).toBe(
            HYGIENE_PROVIDER_UNITS_VERSION,
        );
        row = db
            .prepare(
                "SELECT last_nudge_undropped, last_nudge_level FROM session_meta WHERE session_id = ?",
            )
            .get("session")! as { last_nudge_undropped: number; last_nudge_level: string };
        expect(row.last_nudge_undropped).toBe(31_033);
        expect(JSON.parse(row.last_nudge_level).postReduceGraceBaselineU).toBe(15_516);
        expect(sessionHygieneUnitsVersion(db, "session")).toBe(2);

        transitionSessionHygieneUnits(db, "session", true, calibration);
        const second = db
            .prepare(
                "SELECT last_nudge_undropped, last_nudge_level FROM session_meta WHERE session_id = ?",
            )
            .get("session")! as { last_nudge_undropped: number; last_nudge_level: string };
        expect(second.last_nudge_undropped).toBe(31_033);
        expect(JSON.parse(second.last_nudge_level).postReduceGraceBaselineU).toBe(15_516);
    });
});

describe("request-only calibration", () => {
    it("sizes another model in memory, writes nothing and ends with its request", async () => {
        const db = createDb();
        for (const id of ["session", "other"]) {
            db.prepare("INSERT INTO session_meta (session_id) VALUES (?)").run(id);
            sessionDecisionCalibration(db, id, { bustPermitted: true, modelKey: "gateway/gpt-5" });
        }
        const stored = readState(db, "session");
        const adoptions: string[] = [];
        let afterRequest: Promise<number> | undefined;
        const inside = await runWithRequestOnlyCalibration(
            "session",
            "gateway/claude-opus-5",
            async () => {
                afterRequest = new Promise((resolve) =>
                    setTimeout(
                        () => resolve(sessionDecisionCalibration(db, "session").toolsRatio),
                        5,
                    ),
                );
                const switched = sessionDecisionCalibration(db, "session", {
                    bustPermitted: true,
                    modelKey: "gateway/claude-opus-5",
                    adoptOnModelSwitch: true,
                    onAdopt: (message) => adoptions.push(message),
                });
                await Promise.resolve();
                return {
                    switched: switched.toolsRatio,
                    plainRead: sessionDecisionCalibration(db, "session").toolsRatio,
                    otherSession: sessionDecisionCalibration(db, "other").toolsRatio,
                };
            },
        );
        expect(inside).toEqual({ switched: 1.551639, plainRead: 1.551639, otherSession: 0.84 });
        expect(adoptions).toEqual([]);
        expect(readState(db, "session")).toBe(stored);
        // Work the request left behind reads the session's own calibration.
        expect(await afterRequest).toBe(0.84);
        const sameModel = await runWithRequestOnlyCalibration(
            "session",
            "gateway/gpt-5",
            async () => sessionDecisionCalibration(db, "session"),
        );
        expect(sameModel).toEqual(sessionDecisionCalibration(db, "session"));
    });
});
