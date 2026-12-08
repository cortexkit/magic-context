import { afterEach, beforeEach, describe, expect, spyOn, test } from "bun:test";
import { readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import {
    resolveHistorianProducerLimits,
    resolveKnownHistorianContextLimit,
} from "../hooks/magic-context/derive-budgets";
import {
    resolveContextLimit,
    resolveExecuteThreshold,
} from "../hooks/magic-context/event-resolvers";
import {
    historianProducerReserve,
    producerInputTokenLimit,
} from "../hooks/magic-context/producer-window-guard";
import { getMagicContextStorageDir } from "./data-path";
import * as harnessState from "./harness";
import * as logger from "./logger";
import {
    clearModelsDevCache,
    getModelsDevCacheState,
    getSdkBelowFloorProducerHint,
    getSdkContextLimit,
    getSdkInputLimit,
    getSdkWindowGeometry,
    inputCapPrefixIdentity,
    refreshModelLimitsAfterAuthOnce,
    refreshModelLimitsFromApi,
    resetAuthRewarmLatchForTest,
    resolveInputCap,
    resolveInputCapAdmission,
    resolveLimit,
    setInputCapConfig,
    setOutputReserveConfig,
    useV2DraftModelLimits,
} from "./models-dev-cache";
import { createTestTempDirFromPath } from "./test-temp-dir";
import {
    capGeometryForInputCap,
    deriveWindowGeometry,
    formatWindowSource,
} from "./window-geometry";

/**
 * Model context limits resolve from OpenCode's SDK only (`config.providers()`),
 * bounded to a sane [20k, 10M] range, with a persisted last-known-good cache for
 * cold start. We no longer read OpenCode's `models.json` file ourselves (a torn
 * read produced impossible limits and a stale copy out-voted the live cap).
 */
describe("input cap", () => {
    afterEach(() => setInputCapConfig(undefined));

    test("resolves a per-model cap and falls back to default", () => {
        setInputCapConfig({ "example/model": 350_000, default: 300_000 });
        expect(resolveInputCap("example", "model")).toBe(350_000);
        expect(resolveInputCap("other", "model")).toBe(300_000);
    });

    test("caps the geometry to the cached prefix plus the new-token cap", () => {
        const geometry = deriveWindowGeometry("example", "model", {
            context: 500_000,
            output: 32_000,
        });
        expect(geometry?.usableSoft).toBe(468_000);
        expect(capGeometryForInputCap(geometry, 350_000, 0, true)?.usableSoft).toBe(350_000);
        expect(capGeometryForInputCap(geometry, 350_000, 100_000, false)?.usableSoft).toBe(450_000);
        expect(capGeometryForInputCap(geometry, 350_000, 200_000, false)?.usableSoft).toBe(468_000);
        expect(capGeometryForInputCap(geometry, undefined, 0, true)?.usableSoft).toBe(468_000);
        // A cap under the geometry floor cannot push the window below 1024.
        expect(capGeometryForInputCap(geometry, 1_000, 0, true)?.usableSoft).toBe(1_024);
    });

    test("resolves cold, warm, and missing admission", () => {
        const now = 1_000_000_000;
        expect(resolveInputCapAdmission(undefined, now, 1_000)).toEqual({
            cachedInputTokens: 0,
            cacheIsCold: true,
        });
        expect(
            resolveInputCapAdmission(
                { updatedAt: now, lastResponseTime: now - 500, cacheReadTokens: 50 },
                now,
                1_000,
            ),
        ).toEqual({ cachedInputTokens: 50, cacheIsCold: false });
        expect(
            resolveInputCapAdmission(
                { updatedAt: now, lastResponseTime: now - 2_000, cacheReadTokens: 50 },
                now,
                1_000,
            ),
        ).toEqual({ cachedInputTokens: 0, cacheIsCold: true });
        expect(
            resolveInputCapAdmission({ updatedAt: now, cacheReadTokens: 50 }, now, 1_000),
        ).toEqual({ cachedInputTokens: 0, cacheIsCold: true });
    });

    test("treats a changed system or tool identity as cold", () => {
        const now = 1_000_000_000;
        const system = inputCapPrefixIdentity("system-a", "tools-a");
        const entry = {
            updatedAt: now,
            lastResponseTime: now - 500,
            cacheReadTokens: 50,
            prefixIdentity: system,
        };
        expect(resolveInputCapAdmission(entry, now, 1_000, system)).toEqual({
            cachedInputTokens: 50,
            cacheIsCold: false,
        });
        expect(
            resolveInputCapAdmission(
                entry,
                now,
                1_000,
                inputCapPrefixIdentity("system-b", "tools-a"),
            ),
        ).toEqual({ cachedInputTokens: 0, cacheIsCold: true });
        expect(
            resolveInputCapAdmission(
                entry,
                now,
                1_000,
                inputCapPrefixIdentity("system-a", "tools-b"),
            ),
        ).toEqual({ cachedInputTokens: 0, cacheIsCold: true });
        // Callers that cannot prove the identity (Pi clears on a rewrite) keep
        // the time-based result instead of forcing every reading cold.
        expect(resolveInputCapAdmission(entry, now, 1_000, undefined)).toEqual({
            cachedInputTokens: 50,
            cacheIsCold: false,
        });
        // A reading from before the identity existed cannot prove warmth.
        expect(
            resolveInputCapAdmission(
                { updatedAt: now, lastResponseTime: now - 500, cacheReadTokens: 50 },
                now,
                1_000,
                system,
            ),
        ).toEqual({ cachedInputTokens: 0, cacheIsCold: true });
        // A pending prefix rewrite forces cold even while the reading is warm.
        expect(resolveInputCapAdmission(entry, now, 1_000, system, true)).toEqual({
            cachedInputTokens: 0,
            cacheIsCold: true,
        });
    });

    test("logs resolved caps and warns on an unmatched key", async () => {
        const log = spyOn(logger, "sessionLog");
        try {
            setInputCapConfig({ "example/model": 350_000, default: 300_000 });
            expect(
                log.mock.calls.some((call) => String(call[1]).includes("example/model=350000")),
            ).toBe(true);

            await refreshModelLimitsFromApi({
                config: {
                    providers: async () => ({
                        data: {
                            providers: [
                                {
                                    id: "example",
                                    models: { model: { limit: { context: 500_000 } } },
                                },
                            ],
                        },
                    }),
                },
            });
            log.mockClear();
            setInputCapConfig({ "missing/model": 350_000 });
            expect(
                log.mock.calls.some((call) => String(call[1]).includes("matches no model")),
            ).toBe(true);
        } finally {
            log.mockRestore();
            clearModelsDevCache();
        }
    });
});

describe("output-token reservation", () => {
    beforeEach(() => setOutputReserveConfig(undefined));

    test("keeps a pre-carved OpenAI catalog input limit unchanged", () => {
        expect(
            resolveLimit(
                { context: 1_050_000, input: 922_000, output: 128_000 },
                "openai",
                "gpt-5.4",
            ),
        ).toBe(922_000);
    });

    test("input equal to context falls through to shared-window reservation", () => {
        expect(
            resolveLimit(
                { context: 372_000, input: 372_000, output: 64_000 },
                "openai",
                "literal-config",
            ),
        ).toBe(308_000);
    });

    test("reserves output for Anthropic shared windows", () => {
        expect(resolveLimit({ context: 1_000_000, output: 64_000 }, "anthropic", "claude")).toBe(
            936_000,
        );
    });

    test("makes the reporter's 95% send safe under the shared provider wall", () => {
        const usable = resolveLimit(
            { context: 122_880, output: 16_384 },
            "openai-compatible",
            "reporter-model",
        );
        expect(usable).toBe(106_496);
        expect((usable ?? 0) * 0.95 + 16_384).toBeLessThanOrEqual(131_072);
    });

    test("caps absurd catalog output at 25% of context", () => {
        expect(
            resolveLimit({ context: 100_000, output: 60_000 }, "anthropic", "absurd-output"),
        ).toBe(75_000);
    });

    test("keeps proven separate-quota Gemini windows unchanged", () => {
        expect(
            resolveLimit({ context: 1_048_576, output: 65_536 }, "google", "gemini-2.5-pro"),
        ).toBe(1_048_576);
        expect(
            resolveLimit(
                { context: 1_048_576, output: 65_536 },
                "google-antigravity",
                "gemini-2.5-pro",
            ),
        ).toBe(1_048_576);
    });

    test("keeps Oh My Pi's antigravity-cli provider at the full window (issue 939)", () => {
        // The agy default model's catalog pair in Oh My Pi 18.22.0.
        expect(
            resolveLimit(
                { context: 1_048_576, output: 262_144 },
                "antigravity-cli",
                "gemini-4-carbon",
            ),
        ).toBe(1_048_576);
    });

    test("output_reserve accepts both harness provider spellings with canonical precedence", () => {
        const limit = { context: 100_000, output: 20_000 };
        expect(
            resolveLimit(limit, "openai-codex", "gpt-5.6-sol", {
                default: 0,
                "openai-codex/gpt-5.6-sol": 8_000,
            }),
        ).toBe(92_000);
        expect(
            resolveLimit(limit, "openai-codex", "gpt-5.6-sol", {
                default: 0,
                "openai-codex/gpt-5.6-sol": 8_000,
                "openai/gpt-5.6-sol": 4_000,
            }),
        ).toBe(96_000);
    });

    test("output_reserve overrides shared and separate quota defaults", () => {
        expect(resolveLimit({ context: 100_000, output: 20_000 }, "anthropic", "claude", 0)).toBe(
            100_000,
        );
        const perModelReserve = { default: 4_000, "google/gemini": 8_000 };
        expect(
            resolveLimit({ context: 100_000, output: 20_000 }, "google", "gemini", perModelReserve),
        ).toBe(92_000);
        expect(
            resolveLimit(
                { context: 100_000, output: 20_000 },
                "google-antigravity",
                "gemini",
                perModelReserve,
            ),
        ).toBe(92_000);
    });

    test("clamps reservation to both the 50% and 1024-token usable floors", () => {
        expect(resolveLimit({ context: 100_000 }, "custom", "tiny", 90_000)).toBe(50_000);
        expect(resolveLimit({ context: 1_200 }, "custom", "micro", 1_000)).toBe(1_024);
    });
});

describe("models-dev-cache (SDK-only)", () => {
    let tempDir: string;
    let originalXdgData: string | undefined;

    function makeClient(providers: Array<unknown>) {
        return { config: { providers: async () => ({ data: { providers } }) } };
    }

    beforeEach(() => {
        tempDir = createTestTempDirFromPath(join(tmpdir(), "mc-models-dev-"));
        // Isolate the persisted-cache file under a temp data dir so tests never
        // touch the real ~/.local/share/cortexkit/magic-context cache.
        originalXdgData = process.env.XDG_DATA_HOME;
        process.env.XDG_DATA_HOME = tempDir;
        setOutputReserveConfig(undefined);
        clearModelsDevCache();
    });

    afterEach(() => {
        if (originalXdgData === undefined) delete process.env.XDG_DATA_HOME;
        else process.env.XDG_DATA_HOME = originalXdgData;
        try {
            rmSync(tempDir, { recursive: true, force: true, maxRetries: 10, retryDelay: 100 });
        } catch {
            /* Ignore EBUSY on Windows */
        }
        clearModelsDevCache();
    });

    test("a draft fills only its own OpenCode 2 window until the next full catalog refresh", async () => {
        const host = spyOn(harnessState, "getHarness").mockReturnValue("opencode2");
        try {
            await refreshModelLimitsFromApi(
                makeClient([
                    {
                        id: "custom",
                        models: {
                            complete: { limit: { context: 80_000, input: 40_000, output: 8000 } },
                            partial: { limit: { context: 80_000 } },
                        },
                    },
                ]),
            );
            const window = (model: string) => getSdkContextLimit("custom", model);
            expect(
                useV2DraftModelLimits("custom", "complete", { context: 90_000, input: 50_000 }),
            ).toBe(true);
            expect(window("complete")).toBe(40_000);
            expect(useV2DraftModelLimits("custom", "complete", { context: 30_000 })).toBe(false);
            expect(window("complete")).toBe(40_000);

            expect(
                useV2DraftModelLimits("custom", "partial", { context: 80_000, input: 30_000 }),
            ).toBe(true);
            expect(window("partial")).toBe(30_000);
            expect(window("partial:tag")).toBe(80_000);
            expect(window("complete")).toBe(40_000);
            for (const harness of ["pi", "opencode"] as const) {
                host.mockReturnValue(harness);
                expect(window("partial")).toBe(80_000);
            }
            host.mockReturnValue("opencode2");

            await refreshModelLimitsFromApi(
                makeClient([{ id: "custom", models: { partial: { limit: { context: 90_000 } } } }]),
            );
            expect(window("partial")).toBe(90_000);
            expect(window("complete")).toBeUndefined();
        } finally {
            host.mockRestore();
        }
    });

    test("a later failed lookup removes an overlay when the draft no longer fills any cached field", async () => {
        const host = spyOn(harnessState, "getHarness").mockReturnValue("opencode2");
        try {
            await refreshModelLimitsFromApi(
                makeClient([
                    { id: "custom", models: { selected: { limit: { context: 80_000 } } } },
                ]),
            );
            expect(
                useV2DraftModelLimits("custom", "selected", { context: 80_000, input: 30_000 }),
            ).toBe(true);
            expect(getSdkContextLimit("custom", "selected")).toBe(30_000);

            expect(useV2DraftModelLimits("custom", "selected", { context: 80_000 })).toBe(true);
            expect(getSdkContextLimit("custom", "selected")).toBe(80_000);
        } finally {
            host.mockRestore();
        }
    });

    test("honors the reporter's default output_reserve on the SDK geometry path", async () => {
        await refreshModelLimitsFromApi(
            makeClient([
                {
                    id: "openai-codex",
                    models: {
                        "gpt-5.6-sol": {
                            limit: { context: 400_000, input: 272_000, output: 128_000 },
                        },
                    },
                },
            ]),
        );
        setOutputReserveConfig({ default: 16_384 });

        const geometry = getSdkWindowGeometry("openai-codex", "gpt-5.6-sol");
        expect(geometry?.usableSoft).toBe(272_000 - 16_384);
        expect(geometry?.derivation).toMatchObject({
            window: 272_000,
            reserve: 16_384,
            reserveSource: "output_config",
        });
    });

    test("resolves from the SDK and prefers limit.input over limit.context", async () => {
        // github-copilot / codex shape: input is the max prompt, context the total
        // window. Pressure math must use the input cap (OpenCode's own overflow.ts
        // does the same), so a 400k-context / 272k-input model resolves to 272k.
        await refreshModelLimitsFromApi(
            makeClient([
                {
                    id: "github-copilot",
                    models: {
                        "gpt-5.3-codex": { limit: { context: 400000, input: 272000 } },
                        "legacy-only-context": { limit: { context: 100000 } },
                    },
                },
            ]),
        );

        expect(getSdkContextLimit("github-copilot", "gpt-5.3-codex")).toBe(272000);
        expect(getSdkInputLimit("github-copilot", "gpt-5.3-codex")).toBe(272000);
        expect(getSdkContextLimit("github-copilot", "legacy-only-context")).toBe(100000);
        expect(getSdkInputLimit("github-copilot", "legacy-only-context")).toBeUndefined();
        expect(getSdkContextLimit("unknown", "unknown")).toBeUndefined();
    });

    test("Codex-OAuth cap is honored: a 400k/272k gpt-5.5 resolves to 272k (not the stale 922k)", async () => {
        // The bug we're fixing: the SDK reports the auth-resolved cap; nothing may
        // out-vote it with a larger stale value.
        await refreshModelLimitsFromApi(
            makeClient([
                {
                    id: "openai",
                    models: { "gpt-5.5": { limit: { context: 400000, input: 272000 } } },
                },
            ]),
        );
        expect(getSdkContextLimit("openai", "gpt-5.5")).toBe(272000);
        expect(getSdkInputLimit("openai", "gpt-5.5")).toBe(272000);
    });

    test("derived experimental.modes inherit the effective (input) limit", async () => {
        await refreshModelLimitsFromApi(
            makeClient([
                {
                    id: "openai",
                    models: {
                        "gpt-5.4": {
                            limit: { context: 1050000, input: 922000 },
                            experimental: { modes: { fast: {}, mini: {} } },
                        },
                    },
                },
            ]),
        );
        expect(getSdkContextLimit("openai", "gpt-5.4")).toBe(922000);
        expect(getSdkContextLimit("openai", "gpt-5.4-fast")).toBe(922000);
        expect(getSdkContextLimit("openai", "gpt-5.4-mini")).toBe(922000);
    });

    test("issue 567: production resolver keeps input cap separate from context reserve", async () => {
        await refreshModelLimitsFromApi(
            makeClient([
                {
                    id: "auth-provider",
                    models: {
                        model: { limit: { context: 400_000, input: 272_000, output: 128_000 } },
                    },
                },
            ]),
        );
        const resolved = getSdkContextLimit("auth-provider", "model", undefined, {
            reservation: "none",
        });
        const limits = resolveHistorianProducerLimits("auth-provider/model");
        const reserve = historianProducerReserve(limits.context, undefined, 128_000);
        expect(resolved).toBe(272_000);
        expect(limits).toEqual({ context: 400_000, input: 272_000 });
        expect(reserve).toBe(100_000);
        expect(producerInputTokenLimit(limits.context, reserve, limits.input)).toBe(263_840);
    });

    test("explicit SDK-resolved config limit wins over a larger catalog or detected value", async () => {
        // OpenCode's config.providers() has already applied opencode.json over its
        // catalog. The cache must preserve that 120K effective value, and a later
        // API-detected 262K value may narrow but never enlarge it.
        await refreshModelLimitsFromApi(
            makeClient([
                {
                    id: "regolo",
                    models: {
                        "qwen3.5-122b": { limit: { context: 120_000, output: 32_000 } },
                    },
                },
            ]),
        );

        expect(
            getSdkContextLimit("regolo", "qwen3.5-122b", 262_144, {
                reservation: "none",
                detectedLimitProvenance: "combined",
            }),
        ).toBe(120_000);
        expect(resolveKnownHistorianContextLimit("regolo/qwen3.5-122b")).toBe(120_000);
    });

    test("narrows raw context with detected wire truth before reserving output", async () => {
        await refreshModelLimitsFromApi(
            makeClient([
                {
                    id: "anthropic",
                    models: {
                        claude: { limit: { context: 200_000, output: 20_000 } },
                    },
                },
            ]),
        );

        expect(
            getSdkContextLimit("anthropic", "claude", 120_000, {
                detectedLimitProvenance: "combined",
            }),
        ).toBe(100_000);
        // A provider-reported prompt ceiling is already pre-carved. Treating it
        // as combined would subtract the 20K output allowance a second time.
        expect(
            getSdkContextLimit("anthropic", "claude", 120_000, {
                detectedLimitProvenance: "prompt_only",
            }),
        ).toBe(120_000);
    });

    test("matches a tagged ollama model against its tag-less SDK entry", async () => {
        await refreshModelLimitsFromApi(
            makeClient([
                {
                    id: "ollama-cloud",
                    models: {
                        "deepseek-v4-pro": { limit: { context: 1048576 } },
                        "gemma3:27b": { limit: { context: 131072 } },
                    },
                },
            ]),
        );
        // Tagged invocation falls back to the tag-less entry.
        expect(getSdkContextLimit("ollama-cloud", "deepseek-v4-pro:cloud")).toBe(1048576);
        // Exact tagged match still wins (no wrongful collapse).
        expect(getSdkContextLimit("ollama-cloud", "gemma3:27b")).toBe(131072);
        // Unknown tagged model with no tag-less base stays undefined.
        expect(getSdkContextLimit("ollama-cloud", "nonexistent:cloud")).toBeUndefined();
    });

    test("keeps below-floor producer hints out of session geometry and persisted limits", async () => {
        await refreshModelLimitsFromApi(
            makeClient([
                {
                    id: "local",
                    models: {
                        small: { limit: { context: 16_384, input: 12_000, output: 2_048 } },
                        tiny: { limit: { input: 1 } },
                    },
                },
            ]),
        );
        expect(getSdkBelowFloorProducerHint("local", "small:latest")).toEqual({
            context: 16_384,
            input: 12_000,
            output: 2_048,
        });
        expect(getSdkBelowFloorProducerHint("local", "tiny")?.input).toBe(1);
        expect(getSdkContextLimit("local", "small")).toBeUndefined();
        expect(getSdkInputLimit("local", "small")).toBeUndefined();
        expect(getSdkWindowGeometry("local", "small")).toBeUndefined();
        expect(resolveHistorianProducerLimits("local/small")).toEqual({});
        clearModelsDevCache();
        expect(getSdkBelowFloorProducerHint("local", "small")).toBeUndefined();
    });

    test("only positive integer context or input values form a below-floor hint", async () => {
        await refreshModelLimitsFromApi(
            makeClient([
                {
                    id: "local",
                    models: {
                        invalid: { limit: { context: 0, input: -1, output: 2_048 } },
                        fractional: { limit: { context: 16_384.5 } },
                        outputOnly: { limit: { output: 2_048 } },
                        "small:exact": { limit: { context: 100_000 } },
                        small: { limit: { context: 16_384 } },
                    },
                },
            ]),
        );
        for (const id of ["invalid", "fractional", "outputOnly", "small:exact"]) {
            expect(getSdkBelowFloorProducerHint("local", id)).toBeUndefined();
        }
    });

    test("latest catalog row replaces a hint without changing sane merge behavior", async () => {
        const publish = (context: number, mode: "merge" | "replace") =>
            refreshModelLimitsFromApi(
                makeClient([
                    { id: "local", models: { model: { limit: { context, output: 2_048 } } } },
                ]),
                { mode },
            );
        await publish(16_384, "replace");
        expect(getSdkBelowFloorProducerHint("local", "model")?.context).toBe(16_384);
        await publish(100_000, "merge");
        expect(getSdkBelowFloorProducerHint("local", "model")).toBeUndefined();
        const geometry = getSdkWindowGeometry("local", "model");
        expect(geometry?.derivation.window).toBe(100_000);
        await publish(6_748, "merge");
        expect(getSdkBelowFloorProducerHint("local", "model")).toBeUndefined();
        expect(getSdkWindowGeometry("local", "model")).toEqual(geometry);
        await publish(0, "merge");
        expect(getSdkBelowFloorProducerHint("local", "model")).toBeUndefined();
        expect(getSdkWindowGeometry("local", "model")).toEqual(geometry);
    });

    test("an exact catalog row owns its key even when a parent declares a mode with that name", async () => {
        const parent = {
            limit: { context: 8_192 },
            experimental: { modes: { fast: {}, slow: {} } },
        };
        const exact = { limit: { context: 9_000 } };
        const publish = (models: Record<string, unknown>, mode: "merge" | "replace") =>
            refreshModelLimitsFromApi(makeClient([{ id: "local", models }]), { mode });
        // The parent arrives after the exact model, both in the same response and on a merge.
        await publish({ "model-fast": exact, model: parent }, "replace");
        expect(getSdkBelowFloorProducerHint("local", "model-fast")?.context).toBe(9_000);
        expect(getSdkBelowFloorProducerHint("local", "model-slow")?.context).toBe(8_192);
        await publish({ model: { ...parent, limit: { context: 7_000 } } }, "merge");
        expect(getSdkBelowFloorProducerHint("local", "model-fast")?.context).toBe(9_000);
        expect(getSdkBelowFloorProducerHint("local", "model-slow")?.context).toBe(7_000);
    });

    test("keeps a sane cached mode when a merge reports its parent below the floor", async () => {
        const publish = (context: number, mode: "merge" | "replace") =>
            refreshModelLimitsFromApi(
                makeClient([
                    {
                        id: "local",
                        models: {
                            model: { limit: { context }, experimental: { modes: { fast: {} } } },
                        },
                    },
                ]),
                { mode },
            );
        await publish(64_000, "replace");
        await publish(8_192, "merge");
        expect(getSdkWindowGeometry("local", "model-fast")?.derivation.window).toBe(64_000);
        expect(getSdkBelowFloorProducerHint("local", "model-fast")).toBeUndefined();
    });

    test("a full refresh removes unlisted exact and mode hints", async () => {
        await refreshModelLimitsFromApi(
            makeClient([
                {
                    id: "local",
                    models: {
                        small: {
                            limit: { context: 16_384 },
                            experimental: { modes: { fast: {} } },
                        },
                    },
                },
            ]),
        );
        for (const id of ["small", "small-fast"])
            expect(getSdkBelowFloorProducerHint("local", id)?.context).toBe(16_384);
        await refreshModelLimitsFromApi(
            makeClient([{ id: "local", models: { different: { limit: { context: 48_000 } } } }]),
        );
        for (const id of ["small", "small-fast"])
            expect(getSdkBelowFloorProducerHint("local", id)).toBeUndefined();
    });

    test("a synthesized draft row is not a host catalog hint", async () => {
        await refreshModelLimitsFromApi(
            makeClient([{ id: "local", models: { small: { limit: { context: 16_384 } } } }]),
            { mode: "merge", draftOnlyModelKey: "local/small" },
        );
        expect(getSdkBelowFloorProducerHint("local", "small")).toBeUndefined();
    });

    describe("sanity bounds [20k, 10M]", () => {
        test("rejects an implausibly small limit (torn-read garbage like 6748)", async () => {
            await refreshModelLimitsFromApi(
                makeClient([
                    {
                        id: "ollama-cloud",
                        // 6748 is smaller than a single system prompt — impossible
                        // as a real limit; must be rejected, not trusted.
                        models: { "deepseek-v4-pro": { limit: { context: 6748 } } },
                    },
                ]),
            );
            expect(getSdkContextLimit("ollama-cloud", "deepseek-v4-pro")).toBeUndefined();
        });

        test("rejects a below-floor 8192 num_ctx default", async () => {
            await refreshModelLimitsFromApi(
                makeClient([{ id: "p", models: { m: { limit: { context: 8192 } } } }]),
            );
            expect(getSdkContextLimit("p", "m")).toBeUndefined();
        });

        test("rejects an impossibly large limit (> 10M)", async () => {
            await refreshModelLimitsFromApi(
                makeClient([{ id: "p", models: { m: { limit: { context: 10_000_001 } } } }]),
            );
            expect(getSdkContextLimit("p", "m")).toBeUndefined();
        });

        test("accepts values exactly on the bounds", async () => {
            await refreshModelLimitsFromApi(
                makeClient([
                    {
                        id: "p",
                        models: {
                            lo: { limit: { context: 20000 } },
                            hi: { limit: { context: 10_000_000 } },
                        },
                    },
                ]),
            );
            expect(getSdkContextLimit("p", "lo")).toBe(20000);
            expect(getSdkContextLimit("p", "hi")).toBe(10_000_000);
        });

        test("accepts and persists a 4,194,304-token OpenCode 1 catalog window", async () => {
            const host = spyOn(harnessState, "getHarness").mockReturnValue("opencode");
            try {
                await refreshModelLimitsFromApi(
                    makeClient([
                        {
                            id: "google",
                            models: { wide: { limit: { context: 4_194_304, output: 4_194_304 } } },
                        },
                    ]),
                );
                expect(resolveContextLimit("google", "wide")).toBe(4_194_304);
                const file = join(
                    getMagicContextStorageDir(),
                    "model-context-limits-opencode.json",
                );
                expect(JSON.parse(readFileSync(file, "utf8"))).toEqual({
                    "google/wide": {
                        limit: 4_194_304,
                        contextLimit: 4_194_304,
                        outputLimit: 4_194_304,
                        vision: false,
                    },
                });
                clearModelsDevCache();
                expect(resolveContextLimit("google", "wide")).toBe(4_194_304);
            } finally {
                host.mockRestore();
            }
        });

        test("summarizes catalog issues once per changed refresh without naming the rows", async () => {
            const logs = spyOn(logger, "sessionLog");
            const models = {
                high: { limit: { context: 10_000_001, input: 19_999 } },
                zero: { limit: { context: 0 } },
                low: { limit: { context: 8192 } },
            };
            const refresh = (rows: typeof models) =>
                refreshModelLimitsFromApi(makeClient([{ id: "summary-catalog", models: rows }]));
            const messages = () => logs.mock.calls.map(([, message]) => message);
            const summary =
                "models-dev-cache: catalog refresh found 3 values outside [20000, 10000000] and 1 with no window (nonpositive or nonfinite)";
            try {
                await refresh(models);
                expect(messages().filter((message) => message.includes("catalog refresh"))).toEqual(
                    [summary],
                );
                expect(messages().some((message) => message.includes("summary-catalog/"))).toBe(
                    false,
                );
                await refresh({ low: models.low, zero: models.zero, high: models.high });
                expect(messages().filter((message) => message === summary)).toHaveLength(1);

                // Changing a value must be noticed even when the counts match.
                await refresh({ ...models, low: { limit: { context: 8193 } } });
                expect(messages().filter((message) => message === summary)).toHaveLength(2);
            } finally {
                logs.mockRestore();
            }
        });

        test("logs each rejected catalog value once when its model is resolved", async () => {
            const logs = spyOn(logger, "sessionLog");
            const client = makeClient([
                {
                    id: "test-catalog",
                    models: {
                        "rejected-both-fields": { limit: { context: 10_000_001, input: 19_999 } },
                        "alternate-input": { limit: { context: 10_000_001, input: 70_000 } },
                    },
                },
            ]);
            const rejectionLines = () =>
                logs.mock.calls
                    .map(([, message]) => message)
                    .filter((message) => message.includes("models-dev-cache: rejected"));
            try {
                await refreshModelLimitsFromApi(client);
                expect(rejectionLines()).toEqual([]);
                for (let attempt = 0; attempt < 2; attempt++) {
                    expect(resolveContextLimit("test-catalog", "rejected-both-fields")).toBe(
                        200_000,
                    );
                    expect(resolveContextLimit("test-catalog", "alternate-input")).toBe(70_000);
                }
                expect(rejectionLines()).toEqual([
                    "models-dev-cache: rejected catalog limit.context 10000001 for test-catalog/rejected-both-fields; using 200000 instead",
                    "models-dev-cache: rejected catalog limit.input 19999 for test-catalog/rejected-both-fields; using 200000 instead",
                    "models-dev-cache: rejected catalog limit.context 10000001 for test-catalog/alternate-input; using 70000 instead",
                ]);
                clearModelsDevCache();
                await refreshModelLimitsFromApi(client);
                expect(resolveContextLimit("test-catalog", "rejected-both-fields")).toBe(200_000);
                expect(rejectionLines()).toHaveLength(3);
            } finally {
                logs.mockRestore();
            }
        });

        test("logs explicit no-window values once when their model is resolved", async () => {
            const logs = spyOn(logger, "sessionLog");
            try {
                const values = [0, -1, NaN, Infinity];
                await refreshModelLimitsFromApi(
                    makeClient([
                        {
                            id: "missing-window",
                            models: Object.fromEntries(
                                values.map((value) => [
                                    `m-${value}`,
                                    { limit: { context: value } },
                                ]),
                            ),
                        },
                    ]),
                );
                const lines = () =>
                    logs.mock.calls
                        .map(([, message]) => message)
                        .filter((message) => message.includes("missing-window/"));
                expect(lines()).toEqual([]);
                for (let attempt = 0; attempt < 2; attempt++) {
                    for (const value of values) {
                        expect(resolveContextLimit("missing-window", `m-${value}`)).toBe(200_000);
                    }
                }
                expect(lines()).toEqual(
                    values.map(
                        (value) =>
                            `models-dev-cache: catalog gives no window for missing-window/m-${value} (catalog limit.context ${value}); using 200000`,
                    ),
                );
            } finally {
                logs.mockRestore();
            }
        });

        test("logs nothing about an accepted model or an outdated rejection", async () => {
            const logs = spyOn(logger, "sessionLog");
            const refresh = (context: number) =>
                refreshModelLimitsFromApi(
                    makeClient([{ id: "accepted-catalog", models: { m: { limit: { context } } } }]),
                );
            try {
                await refresh(10_000_001);
                await refresh(70_000);
                const callsBeforeResolve = logs.mock.calls.length;
                expect(resolveContextLimit("accepted-catalog", "m")).toBe(70_000);
                expect(
                    logs.mock.calls
                        .slice(callsBeforeResolve)
                        .filter(([, message]) => message.startsWith("models-dev-cache:")),
                ).toEqual([]);
            } finally {
                logs.mockRestore();
            }
        });

        test("upholds old-range limits, thresholds and persisted bytes", async () => {
            const host = spyOn(harnessState, "getHarness").mockReturnValue("opencode");
            try {
                await refreshModelLimitsFromApi(
                    makeClient([
                        {
                            id: "openai",
                            models: {
                                low: { limit: { context: 20_000, output: 6_000 } },
                                middle: {
                                    limit: { context: 1_050_000, input: 922_000, output: 128_000 },
                                },
                                high: { limit: { context: 3_000_000 } },
                            },
                        },
                    ]),
                );
                for (const [model, usable, threshold] of [
                    ["low", 15_000, 9_750],
                    ["middle", 922_000, 599_300],
                    ["high", 3_000_000, 1_950_000],
                ] as const) {
                    const actual = resolveContextLimit("openai", model);
                    expect(actual).toBe(usable);
                    expect(
                        (actual * resolveExecuteThreshold(65, `openai/${model}`, 65)) / 100,
                    ).toBe(threshold);
                }
                const file = join(
                    getMagicContextStorageDir(),
                    "model-context-limits-opencode.json",
                );
                expect(readFileSync(file, "utf8")).toBe(
                    '{"openai/low":{"limit":20000,"contextLimit":20000,"outputLimit":6000,"vision":false},' +
                        '"openai/middle":{"limit":1050000,"contextLimit":1050000,"inputLimit":922000,"outputLimit":128000,"vision":false},' +
                        '"openai/high":{"limit":3000000,"contextLimit":3000000,"vision":false}}',
                );
            } finally {
                host.mockRestore();
            }
        });
    });

    describe("persisted cache (cold start)", () => {
        test("remembers a rejected persisted context until the model is resolved", async () => {
            const logs = spyOn(logger, "sessionLog");
            try {
                await refreshModelLimitsFromApi(makeClient([{ id: "fixture", models: {} }]));
                const file = join(
                    getMagicContextStorageDir(),
                    `model-context-limits-${harnessState.getHarness()}.json`,
                );
                writeFileSync(
                    file,
                    JSON.stringify({
                        "offline/example": { limit: 90_000, contextLimit: 10_000_001 },
                    }),
                );
                clearModelsDevCache();
                expect(getSdkContextLimit("offline", "example")).toBe(90_000);
                expect(
                    logs.mock.calls.some(
                        ([, message]) =>
                            message.startsWith("models-dev-cache:") &&
                            message.includes("offline/example"),
                    ),
                ).toBe(false);
                expect(resolveContextLimit("offline", "example")).toBe(90_000);
                expect(logs).toHaveBeenCalledWith(
                    "global",
                    "models-dev-cache: rejected persisted contextLimit 10000001 for offline/example; using 90000 instead",
                );
            } finally {
                logs.mockRestore();
            }
        });
        test("seeds from the persisted file after a clear (restart simulation)", async () => {
            // First run: warm + persist.
            await refreshModelLimitsFromApi(
                makeClient([{ id: "openai", models: { "gpt-5.5": { limit: { input: 272000 } } } }]),
            );
            expect(getSdkContextLimit("openai", "gpt-5.5")).toBe(272000);
            expect(getSdkInputLimit("openai", "gpt-5.5")).toBe(272000);

            // Simulate a restart: in-memory cache gone, but the persisted file
            // remains under XDG_DATA_HOME. The next lookup seeds from disk.
            clearModelsDevCache();
            expect(getModelsDevCacheState().apiLoaded).toBe(false);
            expect(getSdkContextLimit("openai", "gpt-5.5")).toBe(272000);
            // Seeding populated the in-memory cache.
            expect(getModelsDevCacheState().apiLoaded).toBe(true);
        });

        test("does not persist or seed insane values", async () => {
            await refreshModelLimitsFromApi(
                makeClient([
                    {
                        id: "p",
                        models: {
                            good: { limit: { context: 200000 } },
                            bad: { limit: { context: 6748 } },
                        },
                    },
                ]),
            );
            clearModelsDevCache();
            expect(getSdkContextLimit("p", "good")).toBe(200000);
            expect(getSdkContextLimit("p", "bad")).toBeUndefined();
        });
    });

    describe("after-auth re-warm (once per process)", () => {
        // The startup warm can run before provider auth is loaded, caching a raw
        // pre-downshift limit (gpt-5.5 922k) that then survives restarts and is
        // never corrected by the too-low-only recovery. The first usage event
        // proves auth is live; one re-warm there overwrites the stale value.
        function makeCountingClient(input: number) {
            let calls = 0;
            return {
                client: {
                    config: {
                        providers: async () => {
                            calls++;
                            return {
                                data: {
                                    providers: [
                                        {
                                            id: "openai",
                                            models: { "gpt-5.5": { limit: { input } } },
                                        },
                                    ],
                                },
                            };
                        },
                    },
                },
                calls: () => calls,
            };
        }

        test("re-warm overwrites a stale pre-auth limit and runs only once per process", async () => {
            resetAuthRewarmLatchForTest();
            // Pre-auth startup warm cached the raw 922k.
            await refreshModelLimitsFromApi(
                makeClient([{ id: "openai", models: { "gpt-5.5": { limit: { input: 922000 } } } }]),
            );
            expect(getSdkContextLimit("openai", "gpt-5.5")).toBe(922000);

            // First usage: auth is live, providers() now reports the 272k cap.
            const { client, calls } = makeCountingClient(272000);
            await refreshModelLimitsAfterAuthOnce(client);
            expect(getSdkContextLimit("openai", "gpt-5.5")).toBe(272000);
            expect(calls()).toBe(1);

            // Subsequent usage events are a no-op (latch held).
            await refreshModelLimitsAfterAuthOnce(client);
            await refreshModelLimitsAfterAuthOnce(client);
            expect(calls()).toBe(1);
        });

        test("a failed re-warm resets the latch so a later usage event retries", async () => {
            resetAuthRewarmLatchForTest();
            let calls = 0;
            const flaky = {
                config: {
                    providers: async () => {
                        calls++;
                        // First attempt: empty payload (auth still settling) → no warm.
                        if (calls === 1) return { data: { providers: [] } };
                        return {
                            data: {
                                providers: [
                                    {
                                        id: "openai",
                                        models: { "gpt-5.5": { limit: { input: 272000 } } },
                                    },
                                ],
                            },
                        };
                    },
                },
            };
            await refreshModelLimitsAfterAuthOnce(flaky);
            expect(getSdkContextLimit("openai", "gpt-5.5")).toBeUndefined();
            // Latch was reset on failure, so the next event retries and succeeds.
            await refreshModelLimitsAfterAuthOnce(flaky);
            expect(getSdkContextLimit("openai", "gpt-5.5")).toBe(272000);
            expect(calls).toBe(2);
        });
    });

    describe("startup retry", () => {
        test("retries when the provider payload is empty, then succeeds", async () => {
            let calls = 0;
            const client = {
                config: {
                    providers: async () => {
                        calls++;
                        if (calls === 1) return { data: { providers: [] } };
                        return {
                            data: {
                                providers: [
                                    { id: "p", models: { m: { limit: { context: 200000 } } } },
                                ],
                            },
                        };
                    },
                },
            };
            await refreshModelLimitsFromApi(client, { retries: 2, retryDelayMs: 1 });
            expect(calls).toBe(2);
            expect(getSdkContextLimit("p", "m")).toBe(200000);
        });

        test("stops early on first successful load (no wasted retries)", async () => {
            let calls = 0;
            const client = {
                config: {
                    providers: async () => {
                        calls++;
                        return {
                            data: {
                                providers: [
                                    { id: "p", models: { m: { limit: { context: 200000 } } } },
                                ],
                            },
                        };
                    },
                },
            };
            await refreshModelLimitsFromApi(client, { retries: 3, retryDelayMs: 1 });
            expect(calls).toBe(1);
        });
    });

    test("tolerates empty / malformed / thrown responses without populating", async () => {
        await refreshModelLimitsFromApi({
            config: { providers: async () => ({ data: undefined }) },
        });
        expect(getModelsDevCacheState().apiLoaded).toBe(false);

        await refreshModelLimitsFromApi({
            config: { providers: async () => ({ data: { providers: "not an array" } }) },
        });
        expect(getModelsDevCacheState().apiLoaded).toBe(false);

        await refreshModelLimitsFromApi({
            config: {
                providers: async () => {
                    throw new Error("network error");
                },
            },
        });
        expect(getModelsDevCacheState().apiLoaded).toBe(false);
    });

    test("repeated refreshes replace cache state without corruption", async () => {
        const clientA = makeClient([
            {
                id: "p",
                models: {
                    m1: { limit: { context: 200000 } },
                    m2: { limit: { context: 200000 } },
                    m3: { limit: { context: 200000 } },
                },
            },
        ]);
        const clientB = makeClient([
            {
                id: "p",
                models: { m1: { limit: { context: 200000 } }, m2: { limit: { context: 200000 } } },
            },
        ]);

        await refreshModelLimitsFromApi(clientA);
        expect(getModelsDevCacheState().apiCount).toBe(3);
        await refreshModelLimitsFromApi(clientB);
        expect(getModelsDevCacheState().apiCount).toBe(2);
        await refreshModelLimitsFromApi(clientA);
        expect(getModelsDevCacheState().apiCount).toBe(3);

        expect(getSdkContextLimit("p", "m1")).toBe(200000);
        expect(getSdkContextLimit("p", "m3")).toBe(200000);
    });
});

describe("getSdkContextLimit prompt_only pre-carve arm", () => {
    // The v0.34.0 re-verify found no behavioral test for the provenance
    // ternary: a prompt_only detected limit must enter the pre-carved INPUT
    // arm (no output subtraction), while combined detections narrow the raw
    // context BEFORE reservation. A regression routing prompt_only through
    // the context arm double-reserves and these fixtures go red.
    beforeEach(() => clearModelsDevCache());
    afterEach(() => clearModelsDevCache());
    const seed = () =>
        refreshModelLimitsFromApi({
            config: {
                providers: async () => ({
                    data: {
                        providers: [
                            {
                                id: "anthropic",
                                models: {
                                    "prov-model": {
                                        limit: { context: 200000, output: 64000 },
                                    },
                                },
                            },
                        ],
                    },
                }),
            },
        });

    test("prompt_only detection routes through the input arm without double reservation", async () => {
        await seed();
        expect(
            getSdkContextLimit("anthropic", "prov-model", 167000, {
                detectedLimitProvenance: "prompt_only",
            }),
        ).toBe(167000);
    });

    test("a learned prompt cap preserves the catalog source label", async () => {
        await seed();
        const geometry = getSdkWindowGeometry("anthropic", "prov-model", 150_000, {
            detectedLimitProvenance: "prompt_only",
        });
        expect(geometry?.usableSoft).toBe(150_000);
        expect(geometry?.usableHard).toBe(150_000);
        expect(formatWindowSource(geometry)).toBe("catalog");
        const combined = getSdkWindowGeometry("anthropic", "prov-model", 150_000, {
            detectedLimitProvenance: "combined",
        });
        expect(formatWindowSource(combined)).toBe("detected");
    });

    test("combined detection narrows raw context before reservation", async () => {
        await seed();
        // min(200000, 131072) = 131072, then arm-2 reserve min(64000, 25%) = 32768.
        expect(
            getSdkContextLimit("anthropic", "prov-model", 131072, {
                detectedLimitProvenance: "combined",
            }),
        ).toBe(131072 - 32768);
    });

    test("prompt_only with reservation none serves the prompt cap as the native denominator", async () => {
        await seed();
        // The input arm short-circuits before reservation: the native metric
        // sees the provider-enforced prompt wall, not the raw window.
        expect(
            getSdkContextLimit("anthropic", "prov-model", 167000, {
                detectedLimitProvenance: "prompt_only",
                reservation: "none",
            }),
        ).toBe(167000);
    });
});

describe("prompt_only detected limit above a declared input cap", () => {
    beforeEach(() => clearModelsDevCache());
    afterEach(() => clearModelsDevCache());

    const seed = () =>
        refreshModelLimitsFromApi({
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

    test("baseline: no detection resolves to the declared cap", async () => {
        await seed();
        expect(getSdkContextLimit("anthropic", "capped-model")).toBe(272_000);
    });

    test("reservation none keeps the declared cap", async () => {
        await seed();
        expect(
            getSdkContextLimit("anthropic", "capped-model", 1_000_000, {
                detectedLimitProvenance: "prompt_only",
                reservation: "none",
            }),
        ).toBe(272_000);
    });

    test("combined keeps the declared cap", async () => {
        await seed();
        expect(
            getSdkContextLimit("anthropic", "capped-model", 1_000_000, {
                detectedLimitProvenance: "combined",
            }),
        ).toBe(272_000);
    });

    test("default arm: prompt_only keeps the declared cap", async () => {
        await seed();
        expect(
            getSdkContextLimit("anthropic", "capped-model", 1_000_000, {
                detectedLimitProvenance: "prompt_only",
            }),
        ).toBe(272_000);
    });

    test("default arm: geometry usableSoft keeps the declared cap", async () => {
        await seed();
        const geometry = getSdkWindowGeometry("anthropic", "capped-model", 1_000_000, {
            detectedLimitProvenance: "prompt_only",
        });
        expect(geometry?.usableSoft).toBe(272_000);
        expect(geometry?.usableHard).toBeGreaterThanOrEqual(geometry?.usableSoft ?? 0);
    });
});
