import { describe, expect, test } from "bun:test";
import { parsePluginConfig } from "../config";

import {
    isDispatchablePrimaryModel,
    normalizeModelEntry,
    resolveDreamerTaskModel,
    resolveFallbackEntries,
    resolveGlobalDefaultModel,
    resolveHistorianAgentOverrides,
    resolveHistorianModel,
    resolveOpenCodeAgentOverrides,
} from "./model-resolution";

describe("model-resolution", () => {
    test("loader defaults and historian metadata do not configure a primary model", () => {
        for (const harness of ["opencode", "pi", "omp"] as const) {
            for (const input of [
                {},
                { historian: {} },
                { historian: { temperature: 0, [harness]: {} } },
            ]) {
                expect(
                    resolveHistorianModel(parsePluginConfig(input), harness).primary,
                ).toBeUndefined();
            }
            for (const model of [" provider/explicit ", { model: "provider/explicit" }]) {
                expect(
                    resolveHistorianModel(
                        parsePluginConfig({ historian: { [harness]: { model } } }),
                        harness,
                    ).primary?.model,
                ).toBe("provider/explicit");
            }
        }
    });
    test("keeps historian temperature opt-in while preserving explicit overrides", () => {
        const fixtures = [
            { temperature: undefined, expected: undefined },
            { temperature: 0.1, expected: 0.1 },
            { temperature: 0, expected: 0 },
        ] as const;
        for (const fixture of fixtures) {
            const resolved = resolveHistorianAgentOverrides({
                ...(fixture.temperature !== undefined ? { temperature: fixture.temperature } : {}),
                maxTokens: 16_000,
                opencode: { model: "google/flash", variant: "low" },
                pi: { model: "pi/must-not-leak", thinking_level: "high" },
            });
            expect(resolved).toEqual({
                maxTokens: 16_000,
                ...(fixture.expected !== undefined ? { temperature: fixture.expected } : {}),
                model: "google/flash",
                variant: "low",
            });
        }
    });

    test("normalizes string and object entries to the same model identity", () => {
        expect(normalizeModelEntry("anthropic/sonnet", "opencode")).toEqual({
            model: "anthropic/sonnet",
        });
        expect(
            normalizeModelEntry({ model: "anthropic/sonnet", variant: "high" }, "opencode"),
        ).toEqual({ model: "anthropic/sonnet", qualifier: "high" });
    });

    test("keeps ordered qualifier-distinct fallbacks and removes exact duplicates", () => {
        expect(
            resolveFallbackEntries(
                [
                    { model: "anthropic/sonnet", variant: "low" },
                    { model: "anthropic/sonnet", variant: "high" },
                    { model: "anthropic/sonnet", variant: "low" },
                    "google/flash",
                    "google/flash",
                ],
                "opencode",
            ),
        ).toEqual([
            { model: "anthropic/sonnet", qualifier: "low" },
            { model: "anthropic/sonnet", qualifier: "high" },
            { model: "google/flash" },
        ]);
    });

    test("keeps the flash calibration available only as an explicit override", () => {
        expect(
            resolveHistorianAgentOverrides({
                opencode: { model: { model: "google/flash", variant: "fast" } },
                pi: { model: "pi/ignored" },
                two_pass: true,
            }),
        ).toEqual({
            maxTokens: 32_000,
            two_pass: true,
            model: "google/flash",
            variant: "fast",
        });
        expect(
            resolveHistorianAgentOverrides({ temperature: 0.1, maxTokens: 12_000 }),
        ).toMatchObject({ temperature: 0.1, maxTokens: 12_000 });
    });

    test("does not inherit a block qualifier into unqualified fallbacks", () => {
        const config = {
            historian: {
                opencode: {
                    model: "open/primary",
                    fallback_models: ["open/fallback"],
                    variant: "primary-only",
                },
                pi: {
                    model: "pi/primary",
                    fallback_models: ["pi/fallback"],
                    thinking_level: "high",
                },
            },
        };

        // Inheritance is deliberately absent because a fallback model may not support the
        // qualifier selected for the primary model.
        expect(resolveHistorianModel(config, "opencode")).toEqual({
            primary: {
                model: "open/primary",
                qualifier: "primary-only",
                sourceConfigKey: "historian.opencode.model",
            },
            fallbacks: [
                { model: "open/fallback", sourceConfigKey: "historian.opencode.fallback_models" },
            ],
        });
        expect(resolveHistorianModel(config, "pi")).toEqual({
            primary: {
                model: "pi/primary",
                qualifier: "high",
                sourceConfigKey: "historian.pi.model",
            },
            fallbacks: [{ model: "pi/fallback", sourceConfigKey: "historian.pi.fallback_models" }],
        });
    });

    test("reads historian attempts only from the requested harness", () => {
        const config = {
            historian: {
                model: "flat/ignored",
                opencode: {
                    model: { model: "open/code", variant: "oc-primary" },
                    fallback_models: [{ model: "open/fallback", variant: "oc-fallback" }],
                },
                pi: {
                    model: { model: "pi/model", thinking_level: "high" },
                    fallback_models: [{ model: "pi/fallback", thinking_level: "max" }],
                },
            },
        };

        expect(resolveHistorianModel(config, "opencode")).toEqual({
            primary: {
                model: "open/code",
                qualifier: "oc-primary",
                sourceConfigKey: "historian.opencode.model",
            },
            fallbacks: [
                {
                    model: "open/fallback",
                    qualifier: "oc-fallback",
                    sourceConfigKey: "historian.opencode.fallback_models",
                },
            ],
        });
        expect(resolveHistorianModel(config, "pi")).toEqual({
            primary: {
                model: "pi/model",
                qualifier: "high",
                sourceConfigKey: "historian.pi.model",
            },
            fallbacks: [
                {
                    model: "pi/fallback",
                    qualifier: "max",
                    sourceConfigKey: "historian.pi.fallback_models",
                },
            ],
        });
    });

    test("uses OMP blocks first, falls back to Pi blocks, then preserves existing defaults", () => {
        const configured = {
            historian: {
                pi: {
                    model: { model: "pi/historian", thinking_level: "high" },
                    fallback_models: ["pi/historian-fallback"],
                },
                omp: {
                    model: { model: "omp/historian", thinking_level: "auto" },
                    fallback_models: [{ model: "omp/historian-fallback", thinking_level: "max" }],
                },
            },
            dreamer: {
                tasks: { verify: { schedule: "0 3 * * *" } },
                pi: {
                    model: "pi/dreamer",
                    tasks: { verify: { model: "pi/verify" } },
                },
                omp: {
                    model: "omp/dreamer",
                    tasks: {
                        verify: {
                            model: { model: "omp/verify", thinking_level: "inherit" },
                        },
                    },
                },
            },
        };

        expect(resolveHistorianModel(configured, "omp")).toEqual({
            primary: {
                model: "omp/historian",
                qualifier: "auto",
                sourceConfigKey: "historian.omp.model",
            },
            fallbacks: [
                {
                    model: "omp/historian-fallback",
                    qualifier: "max",
                    sourceConfigKey: "historian.omp.fallback_models",
                },
            ],
        });
        expect(
            resolveDreamerTaskModel({ config: configured, harness: "omp", task: "verify" }),
        ).toMatchObject({ primary: { model: "omp/verify", qualifier: "inherit" } });

        const piFallback = {
            historian: configured.historian,
            dreamer: { ...configured.dreamer, omp: undefined },
        };
        delete (piFallback.historian as { omp?: unknown }).omp;
        expect(resolveHistorianModel(piFallback, "omp")?.primary).toEqual({
            model: "pi/historian",
            qualifier: "high",
            sourceConfigKey: "historian.pi.model",
        });
        expect(
            resolveDreamerTaskModel({ config: piFallback, harness: "omp", task: "verify" }),
        ).toMatchObject({ primary: { model: "pi/verify" } });

        expect(resolveHistorianModel({}, "omp")).toEqual({ fallbacks: [] });
        const existingDefaults = resolveDreamerTaskModel({
            config: { dreamer: { tasks: { verify: { schedule: "0 3 * * *" } } } },
            harness: "omp",
            task: "verify",
        });
        expect(existingDefaults.primary).toBeUndefined();
        expect(existingDefaults.fallbacks).toEqual([]);
        expect(existingDefaults.schedule).toBe("0 3 * * *");
    });

    test("resolves ordinary task model and scheduling without crossing harnesses", () => {
        const config = {
            dreamer: {
                tasks: {
                    curate: { schedule: "0 4 * * *", promotion_threshold: 3 },
                },
                opencode: {
                    model: { model: "open/default", variant: "default-variant" },
                    tasks: {
                        curate: {
                            model: { model: "open/task", variant: "task-variant" },
                            fallback_models: [
                                "open/bare",
                                { model: "open/qualified", variant: "fb" },
                            ],
                            timeout_minutes: 12,
                        },
                    },
                },
                pi: {
                    model: { model: "pi/default", thinking_level: "high" },
                    tasks: {
                        curate: {
                            model: { model: "pi/task", thinking_level: "max" },
                            fallback_models: [{ model: "pi/fallback", thinking_level: "minimal" }],
                        },
                    },
                },
            },
        };

        expect(resolveDreamerTaskModel({ config, harness: "opencode", task: "curate" })).toEqual({
            primary: {
                model: "open/task",
                qualifier: "task-variant",
                sourceConfigKey: "dreamer.opencode.tasks.curate.model",
            },
            fallbacks: [
                {
                    model: "open/bare",
                    sourceConfigKey: "dreamer.opencode.tasks.curate.fallback_models",
                },
                {
                    model: "open/qualified",
                    qualifier: "fb",
                    sourceConfigKey: "dreamer.opencode.tasks.curate.fallback_models",
                },
            ],
            schedule: "0 4 * * *",
            timeoutMinutes: 12,
            promotionThreshold: 3,
        });
    });

    test("resolves compress-cues to each harness's dreamer default and ignores mural.model", () => {
        // The retired shared mural.model sits in the same config to prove it
        // no longer feeds resolution on any harness.
        const config = {
            mural: { enabled: true, model: "google/antigravity-gemini-3.8-flash" },
            dreamer: {
                tasks: { "compress-cues": { schedule: "0 4 * * *" } },
                opencode: {
                    model: { model: "open/default", variant: "default-variant" },
                },
                pi: {
                    model: {
                        model: "google-antigravity/antigravity-gemini-3.8-flash",
                        thinking_level: "high",
                    },
                    tasks: { "compress-cues": {} },
                },
            },
        };

        expect(
            resolveDreamerTaskModel({ config, harness: "opencode", task: "compress-cues" }),
        ).toMatchObject({
            primary: { model: "open/default", qualifier: "default-variant" },
            fallbacks: [],
            schedule: "0 4 * * *",
        });
        expect(
            resolveDreamerTaskModel({ config, harness: "pi", task: "compress-cues" }),
        ).toMatchObject({
            primary: {
                model: "google-antigravity/antigravity-gemini-3.8-flash",
                qualifier: "high",
            },
            fallbacks: [],
            schedule: "0 4 * * *",
        });
    });

    test("a per-harness compress-cues task override wins over the harness default", () => {
        const config = {
            mural: { enabled: true, model: "shared/must-not-win" },
            dreamer: {
                opencode: {
                    model: "open/default",
                    fallback_models: ["open/default-fallback"],
                    tasks: {
                        "compress-cues": {
                            model: { model: "open/cues", variant: "low" },
                            fallback_models: ["open/cues-fallback"],
                        },
                    },
                },
                pi: {
                    model: "pi/default",
                    thinking_level: "high",
                    tasks: { "compress-cues": { model: "pi/cues" } },
                },
            },
        };

        expect(
            resolveDreamerTaskModel({ config, harness: "opencode", task: "compress-cues" }),
        ).toMatchObject({
            primary: { model: "open/cues", qualifier: "low" },
            fallbacks: [{ model: "open/cues-fallback" }],
        });
        // A task override without its own qualifier uses the harness default's qualifier.
        expect(
            resolveDreamerTaskModel({ config, harness: "pi", task: "compress-cues" }),
        ).toMatchObject({
            primary: { model: "pi/cues", qualifier: "high" },
            fallbacks: [],
        });
    });

    test("resolves antigravity bare and provider-prefixed models with effort and fallbacks", () => {
        const config = {
            historian: {
                antigravity: {
                    model: "gemini-4-carbon-low",
                    effort: "high",
                    fallback_models: [
                        "companion/ocgo-deepseek-v4.1-flash-low",
                        { model: "gemini-4-carbon-low", effort: "max" },
                        "companion/ocgo-deepseek-v4.1-flash-low",
                    ],
                },
            },
        };

        expect(resolveHistorianModel(config, "antigravity")).toEqual({
            primary: {
                model: "gemini-4-carbon-low",
                qualifier: "high",
                sourceConfigKey: "historian.antigravity.model",
            },
            fallbacks: [
                {
                    model: "companion/ocgo-deepseek-v4.1-flash-low",
                    sourceConfigKey: "historian.antigravity.fallback_models",
                },
                {
                    model: "gemini-4-carbon-low",
                    qualifier: "max",
                    sourceConfigKey: "historian.antigravity.fallback_models",
                },
            ],
        });

        expect(
            resolveHistorianModel(
                parsePluginConfig({
                    historian: { antigravity: { model: "gemini-4-carbon-low", effort: "high" } },
                }),
                "antigravity",
            ).primary,
        ).toEqual({
            model: "gemini-4-carbon-low",
            qualifier: "high",
            sourceConfigKey: "historian.antigravity.model",
        });

        expect(
            resolveHistorianModel(
                {
                    historian: {
                        antigravity: {
                            model: {
                                model: "companion/ocgo-deepseek-v4.1-flash-low",
                                effort: "low",
                            },
                            effort: "high",
                        },
                    },
                },
                "antigravity",
            ).primary,
        ).toEqual({
            model: "companion/ocgo-deepseek-v4.1-flash-low",
            qualifier: "low",
            sourceConfigKey: "historian.antigravity.model",
        });

        expect(
            resolveHistorianModel(
                { historian: { antigravity: { model: "gemini-4-carbon-low" } } },
                "antigravity",
            ).primary,
        ).toEqual({
            model: "gemini-4-carbon-low",
            sourceConfigKey: "historian.antigravity.model",
        });
    });

    test("resolves antigravity dreamer task overrides and fallback_models", () => {
        const config = {
            dreamer: {
                tasks: {
                    verify: { schedule: "0 3 * * *" },
                    curate: { schedule: "0 4 * * *", promotion_threshold: 2 },
                },
                antigravity: {
                    model: "gemini-4-carbon-low",
                    effort: "low",
                    fallback_models: ["companion/ocgo-deepseek-v4.1-flash-low"],
                    tasks: {
                        verify: {
                            model: "companion/ocgo-deepseek-v4.1-flash-low",
                            fallback_models: [{ model: "gemini-4-carbon-low", effort: "max" }],
                            timeout_minutes: 5,
                        },
                        "maintain-docs": {
                            model: { model: "gemini-4-carbon-low", effort: "high" },
                        },
                        curate: {},
                    },
                },
            },
        };

        expect(resolveDreamerTaskModel({ config, harness: "antigravity", task: "verify" })).toEqual(
            {
                primary: {
                    model: "companion/ocgo-deepseek-v4.1-flash-low",
                    qualifier: "low",
                    sourceConfigKey: "dreamer.antigravity.tasks.verify.model",
                },
                fallbacks: [
                    {
                        model: "gemini-4-carbon-low",
                        qualifier: "max",
                        sourceConfigKey: "dreamer.antigravity.tasks.verify.fallback_models",
                    },
                ],
                schedule: "0 3 * * *",
                timeoutMinutes: 5,
                promotionThreshold: undefined,
            },
        );

        expect(
            resolveDreamerTaskModel({ config, harness: "antigravity", task: "maintain-docs" }),
        ).toMatchObject({
            primary: {
                model: "gemini-4-carbon-low",
                qualifier: "high",
                sourceConfigKey: "dreamer.antigravity.tasks.maintain-docs.model",
            },
            fallbacks: [
                {
                    model: "companion/ocgo-deepseek-v4.1-flash-low",
                    sourceConfigKey: "dreamer.antigravity.fallback_models",
                },
            ],
        });

        expect(
            resolveDreamerTaskModel({ config, harness: "antigravity", task: "curate" }),
        ).toMatchObject({
            primary: {
                model: "gemini-4-carbon-low",
                qualifier: "low",
                sourceConfigKey: "dreamer.antigravity.model",
            },
            fallbacks: [
                {
                    model: "companion/ocgo-deepseek-v4.1-flash-low",
                    sourceConfigKey: "dreamer.antigravity.fallback_models",
                },
            ],
            schedule: "0 4 * * *",
            promotionThreshold: 2,
        });

        const missingModel = resolveDreamerTaskModel({
            config: { dreamer: { tasks: { verify: { schedule: "0 3 * * *" } } } },
            harness: "antigravity",
            task: "verify",
        });
        expect(missingModel.primary).toBeUndefined();
        expect(missingModel.fallbacks).toEqual([]);
        expect(missingModel.schedule).toBe("0 3 * * *");
    });

    test("resolveOpenCodeAgentOverrides strips antigravity while preserving non-model settings", () => {
        const overrides = resolveOpenCodeAgentOverrides({
            temperature: 0.2,
            maxTokens: 16_000,
            model: "top/ignored",
            opencode: { model: "provider/primary", variant: "low" },
            antigravity: {
                model: "gemini-4-carbon-low",
                effort: "high",
                fallback_models: ["companion/ocgo-deepseek-v4.1-flash-low"],
                tasks: { verify: { model: "companion/ocgo-deepseek-v4.1-flash-low" } },
            },
        });
        expect(overrides).toEqual({
            temperature: 0.2,
            maxTokens: 16_000,
            model: "provider/primary",
            variant: "low",
        });
        expect(overrides).not.toHaveProperty("antigravity");
    });

    test("default_model applies across every harness when harness blocks omit model", () => {
        const defaultPrimary = {
            model: "google/gemini-4-carbon-low",
            sourceConfigKey: "default_model.model",
        };
        const defaultFallbacks = [
            {
                model: "google/gemini-4-carbon-high",
                sourceConfigKey: "default_model.fallback_models",
            },
        ];
        const harnesses = ["opencode", "pi", "omp", "antigravity"] as const;
        const config = {
            default_model: {
                model: "google/gemini-4-carbon-low",
                provider: "google",
                api_key_env: "GEMINI_API_KEY",
                fallback_models: ["google/gemini-4-carbon-high"],
            },
            historian: { opencode: {}, pi: {}, omp: {}, antigravity: {} },
            dreamer: {
                tasks: { verify: { schedule: "0 3 * * *" } },
                opencode: {},
                pi: {},
                omp: {},
                antigravity: {},
            },
        };

        for (const harness of harnesses) {
            expect(resolveHistorianModel(config, harness)).toEqual({
                primary: defaultPrimary,
                fallbacks: defaultFallbacks,
            });
            expect(resolveDreamerTaskModel({ config, harness, task: "verify" })).toMatchObject({
                primary: defaultPrimary,
                fallbacks: defaultFallbacks,
                schedule: "0 3 * * *",
            });
        }

        // No harness blocks at all still inherit the global default.
        const bare = { default_model: { model: "google/gemini-4-carbon-low" } };
        for (const harness of harnesses) {
            expect(resolveHistorianModel(bare, harness)).toEqual({
                primary: defaultPrimary,
                fallbacks: [],
            });
            expect(
                resolveDreamerTaskModel({ config: bare, harness, task: "verify" }).primary,
            ).toEqual(defaultPrimary);
        }
    });

    test("explicit harness and dreamer-task models beat default_model", () => {
        const config = {
            default_model: {
                model: "google/shared",
                fallback_models: ["google/shared-fallback"],
            },
            historian: {
                opencode: {
                    model: "open/explicit",
                    fallback_models: ["open/fallback"],
                },
                pi: { model: "pi/explicit" },
            },
            dreamer: {
                tasks: {
                    verify: { schedule: "0 3 * * *" },
                    curate: { schedule: "0 4 * * *" },
                },
                opencode: {
                    model: "open/dreamer",
                    tasks: {
                        verify: {
                            model: "open/task",
                            fallback_models: ["open/task-fallback"],
                        },
                    },
                },
                pi: { model: "pi/dreamer" },
            },
        };

        expect(resolveHistorianModel(config, "opencode")).toEqual({
            primary: { model: "open/explicit", sourceConfigKey: "historian.opencode.model" },
            fallbacks: [
                {
                    model: "open/fallback",
                    sourceConfigKey: "historian.opencode.fallback_models",
                },
            ],
        });
        expect(resolveHistorianModel(config, "pi")).toEqual({
            primary: { model: "pi/explicit", sourceConfigKey: "historian.pi.model" },
            fallbacks: [],
        });
        expect(resolveHistorianModel(config, "omp")).toEqual({
            primary: { model: "pi/explicit", sourceConfigKey: "historian.pi.model" },
            fallbacks: [],
        });
        expect(resolveHistorianModel(config, "antigravity")).toEqual({
            primary: { model: "google/shared", sourceConfigKey: "default_model.model" },
            fallbacks: [
                {
                    model: "google/shared-fallback",
                    sourceConfigKey: "default_model.fallback_models",
                },
            ],
        });

        expect(
            resolveDreamerTaskModel({ config, harness: "opencode", task: "verify" }),
        ).toMatchObject({
            primary: {
                model: "open/task",
                sourceConfigKey: "dreamer.opencode.tasks.verify.model",
            },
            fallbacks: [
                {
                    model: "open/task-fallback",
                    sourceConfigKey: "dreamer.opencode.tasks.verify.fallback_models",
                },
            ],
            schedule: "0 3 * * *",
        });
        expect(
            resolveDreamerTaskModel({ config, harness: "opencode", task: "curate" }),
        ).toMatchObject({
            primary: { model: "open/dreamer", sourceConfigKey: "dreamer.opencode.model" },
            fallbacks: [],
            schedule: "0 4 * * *",
        });
        expect(resolveDreamerTaskModel({ config, harness: "omp", task: "verify" })).toMatchObject({
            primary: { model: "pi/dreamer", sourceConfigKey: "dreamer.pi.model" },
            fallbacks: [],
        });
        expect(
            resolveDreamerTaskModel({ config, harness: "antigravity", task: "verify" }),
        ).toMatchObject({
            primary: { model: "google/shared", sourceConfigKey: "default_model.model" },
            fallbacks: [
                {
                    model: "google/shared-fallback",
                    sourceConfigKey: "default_model.fallback_models",
                },
            ],
            schedule: "0 3 * * *",
        });
    });

    test("default_model apply_to limits inheritance to the listed agents", () => {
        const config = {
            default_model: {
                model: "google/shared",
                fallback_models: ["google/shared-fallback"],
                apply_to: ["dreamer"],
            },
        };
        for (const harness of ["opencode", "pi", "omp", "antigravity"] as const) {
            expect(resolveHistorianModel(config, harness)).toEqual({ fallbacks: [] });
            expect(resolveGlobalDefaultModel(config, "historian", harness)).toEqual({
                fallbacks: [],
            });
            expect(resolveDreamerTaskModel({ config, harness, task: "verify" })).toMatchObject({
                primary: { model: "google/shared", sourceConfigKey: "default_model.model" },
                fallbacks: [
                    {
                        model: "google/shared-fallback",
                        sourceConfigKey: "default_model.fallback_models",
                    },
                ],
            });
        }
    });

    test("bare default_model model IDs dispatch only on Antigravity", () => {
        const config = {
            default_model: {
                model: "gemini-4-carbon-low",
                fallback_models: ["gemini-4-carbon-high"],
            },
        };
        expect(isDispatchablePrimaryModel("gemini-4-carbon-low", "antigravity")).toBe(true);
        expect(resolveHistorianModel(config, "antigravity")).toEqual({
            primary: {
                model: "gemini-4-carbon-low",
                sourceConfigKey: "default_model.model",
            },
            fallbacks: [
                {
                    model: "gemini-4-carbon-high",
                    sourceConfigKey: "default_model.fallback_models",
                },
            ],
        });
        expect(
            resolveDreamerTaskModel({ config, harness: "antigravity", task: "verify" }),
        ).toMatchObject({
            primary: {
                model: "gemini-4-carbon-low",
                sourceConfigKey: "default_model.model",
            },
            fallbacks: [
                {
                    model: "gemini-4-carbon-high",
                    sourceConfigKey: "default_model.fallback_models",
                },
            ],
        });

        for (const harness of ["opencode", "pi", "omp"] as const) {
            expect(isDispatchablePrimaryModel("gemini-4-carbon-low", harness)).toBe(false);
            expect(resolveHistorianModel(config, harness)).toEqual({ fallbacks: [] });
            const dreamer = resolveDreamerTaskModel({
                config,
                harness,
                task: "verify",
            });
            expect(dreamer.primary).toBeUndefined();
            expect(dreamer.fallbacks).toEqual([]);
            expect(resolveGlobalDefaultModel(config, "historian", harness)).toEqual({
                fallbacks: [],
            });
        }
    });
});
