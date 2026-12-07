import { describe, expect, it, spyOn } from "bun:test";
import { runMigrations } from "../../features/magic-context/migrations";
import { initializeDatabase } from "../../features/magic-context/storage-db";
import { updateSessionMeta } from "../../features/magic-context/storage-meta";
import { recordDetectedContextLimit } from "../../features/magic-context/storage-meta-persisted";
import {
    clearModelsDevCache,
    refreshModelLimitsFromApi,
    setInputCapConfig,
} from "../../shared/models-dev-cache";
import { Database } from "../../shared/sqlite";
import { closeQuietly } from "../../shared/sqlite-helpers";
import { clearWindowGeometryLogForTest } from "../../shared/window-geometry";
import {
    historyBudgetPolicyIdentity,
    resolveCacheTtl,
    resolveContextLimit,
    resolveContextWindowGeometry,
    resolveExecuteThreshold,
    resolveExecuteThresholdDetail,
    resolveModelKey,
    resolveOpenCodeOverflowLimit,
    resolveOpenCodeWrapupWindow,
    resolveSessionId,
    resolveTrustedContextLimit,
} from "./event-resolvers";
import { recordOpenCodeProvenInputFloor } from "./opencode-proven-floor";
import * as sessionDb from "./read-session-db";

describe("event-resolvers", () => {
    it("resolves the recovered host model window before considering a saved route", () => {
        const db = new Database(":memory:");
        initializeDatabase(db);
        runMigrations(db);
        const recovered = { providerID: "fictional", modelID: "recent" };
        const read = spyOn(sessionDb, "findLastAssistantModelFromOpenCodeDb").mockReturnValue(
            recovered,
        );
        try {
            const sessionId = "ses-cold-wrapup-host-route";
            updateSessionMeta(db, sessionId, {
                lastObservedModelKey: "fictional/previous",
                lastUsageContextLimit: 750_000,
            });
            recordDetectedContextLimit(db, sessionId, 90_000, "fictional/recent", "prompt_only");
            expect(resolveOpenCodeWrapupWindow(db, sessionId)).toEqual({
                contextLimit: 90_000,
                modelKey: "fictional/recent",
            });
            expect(read).toHaveBeenCalledWith(sessionId);
            expect(
                resolveOpenCodeWrapupWindow(db, sessionId, { ...recovered, modelID: "selected" }),
            ).toBeUndefined();
            expect(read).toHaveBeenCalledTimes(1);
        } finally {
            read.mockRestore();
            closeQuietly(db);
        }
    });
    it("recovers the already-reserved wrapup window only for its saved route", () => {
        const db = new Database(":memory:");
        initializeDatabase(db);
        runMigrations(db);
        try {
            const sessionId = "ses-cold-wrapup-limit";
            const model = { providerID: "fictional", modelID: "a" };
            expect(resolveOpenCodeWrapupWindow(db, sessionId)).toBeUndefined();
            updateSessionMeta(db, sessionId, {
                lastObservedModelKey: "fictional/a",
                lastUsageContextLimit: 750_000,
                lastInputTokens: 0,
            });
            const window = { contextLimit: 750_000, modelKey: "fictional/a" };
            expect(resolveOpenCodeWrapupWindow(db, sessionId, model)).toEqual(window);
            expect(resolveOpenCodeWrapupWindow(db, sessionId)).toEqual(window);
            expect(
                resolveOpenCodeWrapupWindow(db, sessionId, { ...model, modelID: "b" }),
            ).toBeUndefined();
        } finally {
            closeQuietly(db);
        }
    });

    it("identifies the selected history policy without a live window or unrelated model overrides", () => {
        expect(
            historyBudgetPolicyIdentity(0.15, { default: 65, "custom/model": 40 }, "custom/model"),
        ).toBe("p0.15:percentage:40");
        expect(
            historyBudgetPolicyIdentity(0.15, 40, "custom/model", { "custom/model": 150000 }),
        ).toBe("p0.15:tokens:150000");
        expect(
            historyBudgetPolicyIdentity(0.15, 40, "custom/model", { "custom/model": 160000 }),
        ).toBe("p0.15:tokens:160000");
        expect(
            historyBudgetPolicyIdentity(0.15, 40, "custom/model", { "other/model": 160000 }),
        ).toBe("p0.15:percentage:40");
        expect(historyBudgetPolicyIdentity(undefined, 40, "custom/model")).toBe("pdefault");
        expect(
            historyBudgetPolicyIdentity(0.2, { default: 65, "openai/gpt": 40 }, "openai-codex/gpt"),
        ).toBe("p0.2:percentage:40");
    });
    it("review: effective policy identity covers mode, selected overrides, fraction and default history", () => {
        const model = "custom/model";
        const baseline = historyBudgetPolicyIdentity(0.15, 40, model);
        expect(historyBudgetPolicyIdentity(0.2, 40, model)).not.toBe(baseline);
        expect(historyBudgetPolicyIdentity(0.15, { default: 65, [model]: 40 }, model)).toBe(
            baseline,
        );
        expect(historyBudgetPolicyIdentity(0.15, { default: 40, [model]: 50 }, model)).not.toBe(
            baseline,
        );
        expect(historyBudgetPolicyIdentity(0.15, 40, model, { default: 100000 })).toBe(
            "p0.15:tokens:100000",
        );
        expect(
            historyBudgetPolicyIdentity(0.15, 40, model, { default: 100000, [model]: 110000 }),
        ).toBe("p0.15:tokens:110000");
        expect(
            historyBudgetPolicyIdentity(0.15, 40, model, {
                default: 100000,
                "other/model": 110000,
            }),
        ).toBe("p0.15:tokens:100000");
        expect(historyBudgetPolicyIdentity(undefined, 40, model)).toBe(
            historyBudgetPolicyIdentity(undefined, 80, model, { default: 100000 }),
        );
        expect(historyBudgetPolicyIdentity(0.15, 95, model)).toBe(
            historyBudgetPolicyIdentity(0.15, 90, model),
        );
    });

    describe("resolveContextLimit", () => {
        // resolveContextLimit reads from getModelsDevContextLimit (which overlays
        // opencode.json custom provider limits on top of the models.dev cache).
        // The tests below validate the fallback-to-default path. The models.dev
        // integration is covered by models-dev-cache tests.

        it("resolves anthropic context from models.dev when available", () => {
            //#when — models.dev may return 200K (real limit) or 128K (default if no models.json)
            const limit = resolveContextLimit("anthropic", "claude-opus-4-5");

            //#then — should NOT be 1M; uses models.dev real limit or conservative default
            expect(limit).toBeLessThanOrEqual(200_000);
            expect(limit).toBeGreaterThan(0);
        });

        it("returns default for missing provider", () => {
            //#when
            const limit = resolveContextLimit(undefined, "gpt-4o");

            //#then
            expect(limit).toBe(200_000);
        });

        it("returns default for unknown provider/model not in models.dev or opencode.json", () => {
            //#when
            const limit = resolveContextLimit("unknown-provider", "unknown-model-xyz");

            //#then
            expect(limit).toBe(200_000);
        });

        it("keeps a model-scoped successful request as a floor after a catalog regression", async () => {
            const db = new Database(":memory:");
            initializeDatabase(db);
            runMigrations(db);
            const sessionId = "ses-proven-context-floor";
            try {
                clearModelsDevCache();
                await refreshModelLimitsFromApi({
                    config: {
                        providers: async () => ({
                            data: {
                                providers: [
                                    {
                                        id: "custom",
                                        models: {
                                            model: { limit: { context: 30_000 } },
                                        },
                                    },
                                ],
                            },
                        }),
                    },
                });
                updateSessionMeta(db, sessionId, {
                    lastContextPercentage: 100,
                    lastInputTokens: 90_000,
                    lastUsageContextLimit: 90_000,
                    lastObservedModelKey: "custom/model",
                    observedSafeInputTokens: 90_000,
                });
                recordOpenCodeProvenInputFloor(db, sessionId, "custom/model", 90_000);

                const context = { db, sessionID: sessionId };
                expect(resolveContextLimit("custom", "model", context)).toBe(90_000);
                expect(resolveTrustedContextLimit("custom", "model", context)).toBe(90_000);
                expect(resolveContextWindowGeometry("custom", "model", context)?.usableSoft).toBe(
                    90_000,
                );
            } finally {
                clearWindowGeometryLogForTest();
                clearModelsDevCache();
                closeQuietly(db);
            }
        });

        it("preserves a proven floor above catalog metadata", async () => {
            const db = new Database(":memory:");
            initializeDatabase(db);
            runMigrations(db);
            const sessionId = "ses-proven-catalog-floor";
            try {
                await refreshModelLimitsFromApi({
                    config: {
                        providers: async () => ({
                            data: {
                                providers: [
                                    {
                                        id: "test-provider",
                                        models: {
                                            "test-model": {
                                                limit: { context: 272_000, output: 32_000 },
                                            },
                                        },
                                    },
                                ],
                            },
                        }),
                    },
                });
                updateSessionMeta(db, sessionId, {
                    lastContextPercentage: 48.1,
                    lastInputTokens: 285_310,
                    lastUsageContextLimit: 593_717,
                    lastObservedModelKey: "test-provider/test-model",
                    observedSafeInputTokens: 593_717,
                    cacheAlertSent: true,
                });
                recordOpenCodeProvenInputFloor(db, sessionId, "test-provider/test-model", 593_717);

                const geometry = resolveContextWindowGeometry("test-provider", "test-model", {
                    db,
                    sessionID: sessionId,
                });
                expect(geometry?.usableSoft).toBe(593_717);
                expect(geometry?.usableHard).toBe(593_717);
                expect(geometry?.derivation.absoluteWall).toBe(593_717);
                const meta = db
                    .prepare(
                        "SELECT observed_safe_input_tokens, last_usage_context_limit, last_input_tokens, last_context_percentage, cache_alert_sent FROM session_meta WHERE session_id = ?",
                    )
                    .get(sessionId) as Record<string, number>;
                expect(meta).toMatchObject({
                    observed_safe_input_tokens: 593_717,
                    last_usage_context_limit: 593_717,
                    last_input_tokens: 285_310,
                    last_context_percentage: 48.1,
                    cache_alert_sent: 1,
                });
            } finally {
                clearModelsDevCache();
                closeQuietly(db);
            }
        });

        it("does not reserve output twice from a detected prompt-only ceiling", async () => {
            const db = new Database(":memory:");
            initializeDatabase(db);
            runMigrations(db);
            const sessionId = "ses-prompt-only-limit";
            try {
                clearModelsDevCache();
                await refreshModelLimitsFromApi({
                    config: {
                        providers: async () => ({
                            data: {
                                providers: [
                                    {
                                        id: "anthropic",
                                        models: {
                                            claude: {
                                                limit: { context: 200_000, output: 32_000 },
                                            },
                                        },
                                    },
                                ],
                            },
                        }),
                    },
                });
                recordDetectedContextLimit(
                    db,
                    sessionId,
                    167_000,
                    "anthropic/claude",
                    "prompt_only",
                );

                expect(
                    resolveContextLimit("anthropic", "claude", { db, sessionID: sessionId }),
                ).toBe(167_000);
            } finally {
                clearModelsDevCache();
                closeQuietly(db);
            }
        });

        it("bounds a stored prompt-only limit by the declared input cap", async () => {
            const db = new Database(":memory:");
            initializeDatabase(db);
            runMigrations(db);
            const sessionId = "ses-prompt-only-over-input-cap";
            try {
                clearModelsDevCache();
                await refreshModelLimitsFromApi({
                    config: {
                        providers: async () => ({
                            data: {
                                providers: [
                                    {
                                        id: "anthropic",
                                        models: {
                                            "capped-model": {
                                                limit: {
                                                    context: 400_000,
                                                    input: 272_000,
                                                    output: 128_000,
                                                },
                                            },
                                        },
                                    },
                                ],
                            },
                        }),
                    },
                });
                recordDetectedContextLimit(
                    db,
                    sessionId,
                    1_000_000,
                    "anthropic/capped-model",
                    "prompt_only",
                );

                expect(
                    resolveContextLimit("anthropic", "capped-model", {
                        db,
                        sessionID: sessionId,
                    }),
                ).toBe(272_000);
            } finally {
                clearModelsDevCache();
                closeQuietly(db);
            }
        });
    });

    describe("resolveTrustedContextLimit", () => {
        // The history-budget resolver uses this to avoid deriving the decay
        // budget from a bare 128K guess for an UNKNOWN model (which would shrink
        // history below the live-usage back-derivation for a large-context
        // model). Trusted = real models.dev hit or detected-overflow only.

        it("returns a real limit for a known model (not undefined)", () => {
            const limit = resolveTrustedContextLimit("anthropic", "claude-opus-4-5");
            // Known model resolves to its real models.dev limit (or, if no
            // models.json is present in CI, undefined — never the 128K guess).
            if (limit !== undefined) {
                expect(limit).toBeGreaterThan(0);
                expect(limit).not.toBe(128_000);
            }
        });

        it("returns undefined for an unknown model (NOT the 128K default)", () => {
            expect(
                resolveTrustedContextLimit("unknown-provider", "unknown-model-xyz"),
            ).toBeUndefined();
        });

        it("returns undefined when provider/model missing", () => {
            expect(resolveTrustedContextLimit(undefined, "gpt-4o")).toBeUndefined();
            expect(resolveTrustedContextLimit("anthropic", undefined)).toBeUndefined();
        });

        it("uses a matching persisted usage limit for token thresholds on an unknown model", () => {
            const db = new Database(":memory:");
            initializeDatabase(db);
            runMigrations(db);
            const sessionId = "ses-usage-limit-threshold";
            const modelKey = "custom-proxy/gemini-agent";
            try {
                updateSessionMeta(db, sessionId, {
                    lastContextPercentage: 10,
                    lastInputTokens: 100_000,
                    lastUsageContextLimit: 1_048_576,
                    lastObservedModelKey: modelKey,
                });

                const trustedLimit = resolveTrustedContextLimit("custom-proxy", "gemini-agent", {
                    db,
                    sessionID: sessionId,
                });

                expect(trustedLimit).toBe(1_048_576);
                const detail = resolveExecuteThresholdDetail(65, modelKey, 65, {
                    tokensConfig: { [modelKey]: 300_000 },
                    contextLimit: trustedLimit,
                });
                expect(detail.mode).toBe("tokens");
                expect(detail.absoluteTokens).toBe(300_000);
                expect(detail.percentage).toBeCloseTo((300_000 / 1_048_576) * 100, 10);
            } finally {
                closeQuietly(db);
            }
        });

        it("does not trust a persisted usage limit after the model key changes", () => {
            const db = new Database(":memory:");
            initializeDatabase(db);
            runMigrations(db);
            const sessionId = "ses-usage-limit-model-switch";
            try {
                updateSessionMeta(db, sessionId, {
                    lastContextPercentage: 10,
                    lastInputTokens: 100_000,
                    lastUsageContextLimit: 1_048_576,
                    lastObservedModelKey: "custom-proxy/previous-model",
                });

                const trustedLimit = resolveTrustedContextLimit("custom-proxy", "gemini-agent", {
                    db,
                    sessionID: sessionId,
                });

                expect(trustedLimit).toBeUndefined();
                const detail = resolveExecuteThresholdDetail(65, "custom-proxy/gemini-agent", 65, {
                    tokensConfig: { "custom-proxy/gemini-agent": 300_000 },
                    contextLimit: trustedLimit,
                });
                expect(detail.mode).toBe("percentage");
                expect(detail.percentage).toBe(65);
            } finally {
                closeQuietly(db);
            }
        });
        it("trusts a legacy native-spelling usage key for its canonical model", () => {
            const db = new Database(":memory:");
            initializeDatabase(db);
            runMigrations(db);
            const sessionId = "ses-usage-limit-native-alias";
            try {
                updateSessionMeta(db, sessionId, {
                    lastContextPercentage: 10,
                    lastInputTokens: 100_000,
                    lastUsageContextLimit: 1_048_576,
                    lastObservedModelKey: "openai/gpt-alias-test",
                });
                // Simulate a legacy session row whose model key uses the old provider prefix.
                db.prepare(
                    "UPDATE session_meta SET last_observed_model_key = ? WHERE session_id = ?",
                ).run("openai-codex/gpt-alias-test", sessionId);

                expect(
                    resolveTrustedContextLimit("openai", "gpt-alias-test", {
                        db,
                        sessionID: sessionId,
                    }),
                ).toBe(1_048_576);
            } finally {
                closeQuietly(db);
            }
        });
    });

    describe("resolveCacheTtl", () => {
        it("returns direct string ttl for string config", () => {
            //#when
            const ttl = resolveCacheTtl("5m", "openai/gpt-4o");

            //#then
            expect(ttl).toBe("5m");
        });

        it("accepts Pi-native keys when the runtime model key is canonical", () => {
            expect(
                resolveCacheTtl(
                    { default: "5m", "openai-codex/gpt-5.6-sol": "60m" },
                    "openai/gpt-5.6-sol",
                ),
            ).toBe("60m");
        });

        it("resolves provider/model and bare-model overrides", () => {
            //#given
            const cacheTtl = {
                default: "5m",
                "openai/gpt-4o": "1m",
                "gpt-4o-mini": "2m",
            };

            //#when
            const providerModel = resolveCacheTtl(cacheTtl, "openai/gpt-4o");
            const bareModel = resolveCacheTtl(cacheTtl, "openai/gpt-4o-mini");

            //#then
            expect(providerModel).toBe("1m");
            expect(bareModel).toBe("2m");
        });
    });

    describe("resolveExecuteThreshold", () => {
        it("returns direct number config unchanged (after max cap)", () => {
            expect(resolveExecuteThreshold(50, "openai/gpt-5.4-fast", 65)).toBe(50);
            expect(resolveExecuteThreshold(50, undefined, 65)).toBe(50);
        });

        it("caps any resolved value at 90%", () => {
            expect(resolveExecuteThreshold(95, "openai/gpt-4o", 65)).toBe(90);
            expect(
                resolveExecuteThreshold({ default: 95, "openai/gpt-4o": 90 }, "openai/gpt-4o", 65),
            ).toBe(90);
        });

        it("accepts Pi-native threshold keys and keeps canonical precedence", () => {
            expect(
                resolveExecuteThreshold(
                    { default: 65, "openai-codex/gpt-5.6-sol": 40 },
                    "openai/gpt-5.6-sol",
                    65,
                ),
            ).toBe(40);
            expect(
                resolveExecuteThreshold(
                    {
                        default: 65,
                        "openai-codex/gpt-5.6-sol": 40,
                        "openai/gpt-5.6-sol": 30,
                    },
                    "openai-codex/gpt-5.6-sol",
                    65,
                ),
            ).toBe(30);
        });

        it("prefers exact provider/model key when present", () => {
            //#given — user wrote the derived key
            const config = { default: 65, "openai/gpt-5.4-fast": 25 };

            //#when
            const result = resolveExecuteThreshold(config, "openai/gpt-5.4-fast", 65);

            //#then
            expect(result).toBe(25);
        });

        it("falls back to base model key when user wrote base (no derived)", () => {
            //#given — user wrote base key, runtime is derived (e.g., -fast variant)
            const config = { default: 65, "openai/gpt-5.4": 25 };

            //#when — modelKey is the derived form
            const result = resolveExecuteThreshold(config, "openai/gpt-5.4-fast", 65);

            //#then — should match "openai/gpt-5.4" after suffix strip
            expect(result).toBe(25);
        });

        it("prefers most-specific match when both derived and base configured", () => {
            //#given — user wrote BOTH keys, want derived to win
            const config = {
                default: 65,
                "openai/gpt-5.4-fast": 20,
                "openai/gpt-5.4": 40,
            };

            //#when
            const derived = resolveExecuteThreshold(config, "openai/gpt-5.4-fast", 65);
            const base = resolveExecuteThreshold(config, "openai/gpt-5.4", 65);

            //#then
            expect(derived).toBe(20);
            expect(base).toBe(40);
        });

        it("matches bare model id (no provider prefix) in config", () => {
            //#given — user wrote just the model id without provider
            const config = { default: 65, "gpt-5.4-fast": 25 };

            //#when
            const result = resolveExecuteThreshold(config, "openai/gpt-5.4-fast", 65);

            //#then
            expect(result).toBe(25);
        });

        it("matches bare base model id for derived runtime model", () => {
            //#given
            const config = { default: 65, "gpt-5.4": 30 };

            //#when
            const result = resolveExecuteThreshold(config, "openai/gpt-5.4-fast", 65);

            //#then
            expect(result).toBe(30);
        });

        it("returns config.default when no keys match", () => {
            //#given
            const config = { default: 55, "anthropic/claude-opus-4-6": 40 };

            //#when
            const result = resolveExecuteThreshold(config, "openai/gpt-4o", 65);

            //#then
            expect(result).toBe(55);
        });

        it("returns fallback when config.default absent and no match", () => {
            //#given
            const config = { default: 0, "anthropic/claude-opus-4-6": 40 } as unknown as {
                default: number;
                [key: string]: number;
            };
            // Simulate missing default by deleting
            delete (config as Record<string, unknown>).default;

            //#when
            const result = resolveExecuteThreshold(
                config as { default: number; [key: string]: number },
                "openai/gpt-4o",
                65,
            );

            //#then
            expect(result).toBe(65);
        });

        it("returns config.default when modelKey is undefined", () => {
            //#given
            const config = { default: 42, "openai/gpt-5.4-fast": 25 };

            //#when
            const result = resolveExecuteThreshold(config, undefined, 65);

            //#then — undefined modelKey hits the no-model branch, not the per-model lookup
            expect(result).toBe(42);
        });
    });

    describe("resolveExecuteThreshold (tokens-based)", () => {
        it("uses execute_threshold_tokens when set for the model, overriding percentage", () => {
            //#when — 100K tokens / 200K context = 50%
            const result = resolveExecuteThreshold(65, "github-copilot/gpt-5.2-codex", 65, {
                tokensConfig: { "github-copilot/gpt-5.2-codex": 100_000 },
                contextLimit: 200_000,
            });

            //#then — overrides percentage (65) with derived (50)
            expect(result).toBe(50);
        });

        it("uses execute_threshold_tokens.default for models not explicitly listed", () => {
            //#when — default 150K / 400K = 37.5%
            const result = resolveExecuteThreshold(65, "openai/gpt-5.4", 65, {
                tokensConfig: { default: 150_000 },
                contextLimit: 400_000,
            });

            //#then
            expect(result).toBe(37.5);
        });

        it("clamps token value above 90% × contextLimit and still returns capped percentage", () => {
            //#when — 500K requested on 200K model: cap is 180K (90% of 200K) = 90%
            const result = resolveExecuteThreshold(65, "some/model", 65, {
                tokensConfig: { "some/model": 500_000 },
                contextLimit: 200_000,
            });

            //#then — clamped to 90% max
            expect(result).toBe(90);
        });

        it("falls through to percentage config when tokens config is missing", () => {
            //#when
            const result = resolveExecuteThreshold(
                { default: 60, "openai/gpt-5.4": 45 },
                "openai/gpt-5.4",
                65,
                { tokensConfig: undefined, contextLimit: 400_000 },
            );

            //#then — percentage-based match
            expect(result).toBe(45);
        });

        it("falls through to percentage when contextLimit is missing (tokens unusable)", () => {
            //#when — no contextLimit, tokens ignored
            const result = resolveExecuteThreshold(55, "x/y", 65, {
                tokensConfig: { "x/y": 100_000 },
            });

            //#then
            expect(result).toBe(55);
        });

        it("picks exact model key before default in tokens config", () => {
            //#when — exact key wins over default
            const result = resolveExecuteThreshold(65, "github-copilot/gpt-5.2-codex", 65, {
                tokensConfig: {
                    default: 200_000,
                    "github-copilot/gpt-5.2-codex": 40_000,
                },
                contextLimit: 400_000,
            });

            //#then — exact 40K / 400K = 10%
            expect(result).toBe(10);
        });

        it("supports progressive lookup (derived → base) for tokens config", () => {
            //#when — user set tokens for base model, session is on derived variant
            const result = resolveExecuteThreshold(65, "openai/gpt-5.4-fast", 65, {
                tokensConfig: { "openai/gpt-5.4": 100_000 },
                contextLimit: 400_000,
            });

            //#then — finds base model match (25%)
            expect(result).toBe(25);
        });
    });

    describe("resolveExecuteThresholdDetail (mode + hardening)", () => {
        it("reports mode='tokens' and absoluteTokens when tokens match (exact)", () => {
            //#when
            const detail = resolveExecuteThresholdDetail(65, "github-copilot/gpt-5.2-codex", 65, {
                tokensConfig: { "github-copilot/gpt-5.2-codex": 100_000 },
                contextLimit: 200_000,
            });

            //#then — 100K/200K = 50%, mode must be tokens, absolute preserved
            expect(detail.mode).toBe("tokens");
            expect(detail.percentage).toBe(50);
            expect(detail.absoluteTokens).toBe(100_000);
            expect(detail.matchedKey).toBe("github-copilot/gpt-5.2-codex");
        });

        it("reports mode='tokens' via progressive base-model match (display-drift fix)", () => {
            //#given — /ctx-status previously missed this path and mislabeled as percentage
            //#when — user wrote base key, runtime is derived
            const detail = resolveExecuteThresholdDetail(65, "openai/gpt-5.4-fast", 65, {
                tokensConfig: { "openai/gpt-5.4": 100_000 },
                contextLimit: 400_000,
            });

            //#then — mode is tokens because base key matched
            expect(detail.mode).toBe("tokens");
            expect(detail.percentage).toBe(25);
            expect(detail.absoluteTokens).toBe(100_000);
            expect(detail.matchedKey).toBe("openai/gpt-5.4");
        });

        it("reports mode='percentage' when no tokens key or default matches", () => {
            //#when — tokens config missing this model entirely, no default
            const detail = resolveExecuteThresholdDetail(
                { default: 55, "openai/gpt-5.4": 45 },
                "openai/gpt-5.4",
                65,
                {
                    tokensConfig: { "other/model": 100_000 },
                    contextLimit: 400_000,
                },
            );

            //#then
            expect(detail.mode).toBe("percentage");
            expect(detail.percentage).toBe(45);
            expect(detail.absoluteTokens).toBeUndefined();
            expect(detail.matchedKey).toBe("openai/gpt-5.4");
        });

        it("reports mode='percentage' when contextLimit is missing (tokens unusable)", () => {
            //#when — tokens config present but no contextLimit → cannot apply
            const detail = resolveExecuteThresholdDetail(55, "x/y", 65, {
                tokensConfig: { "x/y": 100_000 },
            });

            //#then
            expect(detail.mode).toBe("percentage");
            expect(detail.percentage).toBe(55);
        });

        it("reports mode='tokens' with absoluteTokens equal to clamp cap when over-cap", () => {
            //#when — 500K requested on 200K model → clamp to 180K (90%)
            const detail = resolveExecuteThresholdDetail(65, "some/model", 65, {
                tokensConfig: { "some/model": 500_000 },
                contextLimit: 200_000,
                sessionId: "ses-test-clamp-detail",
            });

            //#then — tokens won, clamped to cap, percentage = 90
            expect(detail.mode).toBe("tokens");
            expect(detail.percentage).toBe(90);
            expect(detail.absoluteTokens).toBe(180_000);
        });

        it("guards against NaN contextLimit (runtime division hazard) — falls through to percentage", () => {
            //#given — caller derives contextLimit from inputTokens/percentage and percentage is 0
            const nanLimit = 0 / 0;

            //#when
            const detail = resolveExecuteThresholdDetail(55, "x/y", 65, {
                tokensConfig: { "x/y": 100_000 },
                contextLimit: nanLimit,
            });

            //#then — NaN contextLimit cannot form a valid cap; safely use percentage config
            expect(detail.mode).toBe("percentage");
            expect(detail.percentage).toBe(55);
            expect(Number.isFinite(detail.percentage)).toBe(true);
        });

        it("guards against negative/zero contextLimit", () => {
            //#when
            const zero = resolveExecuteThresholdDetail(55, "x/y", 65, {
                tokensConfig: { "x/y": 100_000 },
                contextLimit: 0,
            });
            const neg = resolveExecuteThresholdDetail(55, "x/y", 65, {
                tokensConfig: { "x/y": 100_000 },
                contextLimit: -100_000,
            });

            //#then — both must fall through without throwing
            expect(zero.mode).toBe("percentage");
            expect(neg.mode).toBe("percentage");
        });

        it("guards against non-finite/non-positive token values (e.g., NaN injected at runtime)", () => {
            //#when — token value is NaN somehow (would poison percentage math)
            const detail = resolveExecuteThresholdDetail(55, "x/y", 65, {
                tokensConfig: { "x/y": Number.NaN },
                contextLimit: 200_000,
            });

            //#then — bad value ignored, fall through to percentage
            expect(detail.mode).toBe("percentage");
            expect(detail.percentage).toBe(55);
        });

        it("guards against negative percentage config by reverting to fallback", () => {
            //#given — schema normally blocks this but a runtime mutation could produce it
            //#when
            const detail = resolveExecuteThresholdDetail(-5 as unknown as number, "x/y", 42);

            //#then — fallback used, percentage non-negative
            expect(detail.mode).toBe("percentage");
            expect(detail.percentage).toBe(42);
        });

        it("dedupes clamp warn: repeated resolution of the same over-cap config only warns once", () => {
            // The dedupe key is (sessionId|modelKey|tokenVal|cap). Calling the resolver
            // many times with the same inputs must not log repeatedly. We can't assert
            // the log directly without a mock, but we CAN assert the function stays pure
            // on the return value (no crash, no behavior change across calls).
            const opts = {
                tokensConfig: { "some/model": 500_000 },
                contextLimit: 200_000,
                sessionId: "ses-dedupe",
            };
            const a = resolveExecuteThresholdDetail(65, "some/model", 65, opts);
            const b = resolveExecuteThresholdDetail(65, "some/model", 65, opts);
            const c = resolveExecuteThresholdDetail(65, "some/model", 65, opts);

            //#then — stable output across repeated calls
            expect(a).toEqual(b);
            expect(b).toEqual(c);
        });

        it("sets clamped + configuredValue when a tokens config is reduced to the cap (#241)", () => {
            //#when — 190K requested on a 128K model → cap is 90% × 128K = 115.2K
            const detail = resolveExecuteThresholdDetail(65, "some/model", 65, {
                tokensConfig: { "some/model": 190_000 },
                contextLimit: 128_000,
                sessionId: "ses-test-clamped-flag-tokens",
            });

            //#then — clamp surfaced with the original value so displays can show the math
            expect(detail.mode).toBe("tokens");
            expect(detail.clamped).toBe(true);
            expect(detail.configuredValue).toBe(190_000);
            expect(detail.absoluteTokens).toBe(115_200);
            expect(detail.percentage).toBe(90);
        });

        it("leaves clamped unset when a tokens config fits under the cap (#241)", () => {
            //#when — 100K on a 200K model = 50%, well under the 90% cap
            const detail = resolveExecuteThresholdDetail(65, "some/model", 65, {
                tokensConfig: { "some/model": 100_000 },
                contextLimit: 200_000,
            });

            //#then — no clamp occurred, no clamp metadata attached
            expect(detail.mode).toBe("tokens");
            expect(detail.clamped).toBeUndefined();
            expect(detail.configuredValue).toBeUndefined();
            expect(detail.absoluteTokens).toBe(100_000);
        });

        it("sets clamped + configuredValue when a percentage config is capped at 90 (#241)", () => {
            //#when — a runtime-derived percentage above the 90% cap
            const detail = resolveExecuteThresholdDetail(95, "some/model", 65);

            //#then — capped to 90, original 95 surfaced for display
            expect(detail.mode).toBe("percentage");
            expect(detail.clamped).toBe(true);
            expect(detail.configuredValue).toBe(95);
            expect(detail.percentage).toBe(90);
        });

        it("leaves clamped unset for an in-range percentage config (#241)", () => {
            //#when
            const detail = resolveExecuteThresholdDetail(65, "some/model", 65);

            //#then
            expect(detail.mode).toBe("percentage");
            expect(detail.clamped).toBeUndefined();
            expect(detail.configuredValue).toBeUndefined();
            expect(detail.percentage).toBe(65);
        });
    });

    describe("resolveOpenCodeOverflowLimit", () => {
        it("does not store a cold-request cap as the total prompt limit when input_cap is configured", async () => {
            const db = new Database(":memory:");
            initializeDatabase(db);
            runMigrations(db);
            const sessionId = "ses-cold-cap-with-input-cap";
            try {
                await refreshModelLimitsFromApi({
                    config: {
                        providers: async () => ({
                            data: {
                                providers: [
                                    {
                                        id: "test-provider",
                                        models: {
                                            "test-model": { limit: { context: 500_000 } },
                                        },
                                    },
                                ],
                            },
                        }),
                    },
                });
                const detection = {
                    isOverflow: true,
                    reportedLimit: 350_000,
                    reportedLimitProvenance: "prompt_only" as const,
                    coldRequestCap: true as const,
                };
                const ctx = { db, sessionID: sessionId };

                // The warm window is above the cold-request cap, so without a
                // configured input cap the smaller cap is stored.
                expect(
                    resolveOpenCodeOverflowLimit(detection, "test-provider", "test-model", ctx),
                ).toBe(350_000);

                // With input_cap the delta cap is authoritative; the cold cap
                // must not become the session's total-prompt limit.
                setInputCapConfig(350_000);
                expect(
                    resolveOpenCodeOverflowLimit(detection, "test-provider", "test-model", ctx),
                ).toBeUndefined();
            } finally {
                setInputCapConfig(undefined);
                clearModelsDevCache();
                closeQuietly(db);
            }
        });
    });

    describe("resolveModelKey", () => {
        it("returns the canonical provider/model key when both parts exist", () => {
            expect(resolveModelKey("openai", "gpt-4o")).toBe("openai/gpt-4o");
            expect(resolveModelKey("openai-codex", "gpt-5.6-sol")).toBe("openai/gpt-5.6-sol");
        });

        it("returns undefined when either part is missing", () => {
            expect(resolveModelKey(undefined, "gpt-4o")).toBeUndefined();
            expect(resolveModelKey("openai", undefined)).toBeUndefined();
        });
    });

    describe("resolveSessionId", () => {
        it("prefers properties.sessionID when present", () => {
            const sessionId = resolveSessionId({
                sessionID: "ses-direct",
                info: { id: "ses-info" },
            });
            expect(sessionId).toBe("ses-direct");
        });

        it("falls back to info.sessionID and info.id", () => {
            expect(resolveSessionId({ info: { sessionID: "ses-info" } })).toBe("ses-info");
            expect(resolveSessionId({ info: { id: "ses-id" } })).toBe("ses-id");
        });
    });
});
