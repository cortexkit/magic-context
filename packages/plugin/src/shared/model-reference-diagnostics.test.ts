import { describe, expect, test } from "bun:test";
import {
    findMalformedModelReferences,
    formatMalformedModelReferencesNotice,
    isDispatchablePrimaryModel,
    resolveDreamerTaskModel,
    resolveHistorianModel,
    splitProviderModel,
} from "./model-resolution";
import { parseProviderModel, resolveFallbackChain } from "./resolve-fallbacks";

const keys = (config: unknown, harness: "opencode" | "pi" | "omp") =>
    findMalformedModelReferences(config, harness).map((ref) => ref.configKey);

describe("provider/model references", () => {
    test("both sides must be non-blank; the model id may contain slashes", () => {
        expect(splitProviderModel("openai/gpt-5")).toEqual({
            providerID: "openai",
            modelID: "gpt-5",
        });
        expect(parseProviderModel("lemonade/GLM-4.7-Flash-GGUF/main")).toEqual({
            providerID: "lemonade",
            modelID: "GLM-4.7-Flash-GGUF/main",
        });
        for (const ref of ["gpt-5", "/gpt-5", "openai/", " /gpt-5", "openai/ ", "  /  ", ""]) {
            expect(splitProviderModel(ref)).toBeUndefined();
            expect(parseProviderModel(ref)).toBeNull();
        }
        expect(resolveFallbackChain(["a/b", " /c", "d/ ", "e"])).toEqual(["a/b"]);
    });

    test("only OMP accepts a bare @role selector as a primary", () => {
        expect(isDispatchablePrimaryModel("@historian", "omp")).toBe(true);
        expect(isDispatchablePrimaryModel("@historian", "pi")).toBe(false);
        expect(isDispatchablePrimaryModel("@historian", "opencode")).toBe(false);
    });
});

describe("findMalformedModelReferences", () => {
    test("names each malformed primary and fallback by its config key", () => {
        const config = {
            historian: {
                opencode: {
                    model: { model: "gpt-5", variant: "high" },
                    fallback_models: ["openai/gpt-5", "openai/", " ", { model: "/x" }],
                },
            },
            dreamer: {
                opencode: {
                    model: "openai/gpt-5",
                    fallback_models: "bare",
                    tasks: {
                        curate: { model: "provider/" },
                        verify: { model: "anthropic/claude/with/slashes" },
                        "map-memories": { fallback_models: ["nope"] },
                    },
                },
            },
        };
        expect(findMalformedModelReferences(config, "opencode")).toEqual([
            { configKey: "historian.opencode.model", agent: "historian", slot: "primary" },
            {
                configKey: "historian.opencode.fallback_models[1]",
                agent: "historian",
                slot: "fallback",
            },
            {
                configKey: "historian.opencode.fallback_models[3]",
                agent: "historian",
                slot: "fallback",
            },
            { configKey: "dreamer.opencode.fallback_models", agent: "dreamer", slot: "fallback" },
            {
                configKey: "dreamer.opencode.tasks.curate.model",
                agent: "dreamer",
                slot: "primary",
                task: "curate",
            },
            {
                configKey: "dreamer.opencode.tasks.map-memories.fallback_models[0]",
                agent: "dreamer",
                slot: "fallback",
                task: "map-memories",
            },
        ]);
    });

    test("absent, blank and disabled settings are intentional defaults", () => {
        expect(keys({}, "opencode")).toEqual([]);
        expect(keys({ historian: { opencode: { model: "  " } } }, "opencode")).toEqual([]);
        expect(
            keys({ historian: { disable: true, opencode: { model: "gpt" } } }, "opencode"),
        ).toEqual([]);
        expect(
            keys({ dreamer: { disable: true, opencode: { model: "gpt" } } }, "opencode"),
        ).toEqual([]);
        // Each harness reads only its own block.
        expect(keys({ historian: { pi: { model: "gpt" } } }, "opencode")).toEqual([]);
        expect(keys({ historian: { opencode: { model: "gpt" } } }, "pi")).toEqual([]);
    });

    test("OMP reads the Pi block only when it has none of its own", () => {
        const piOnly = { historian: { pi: { model: "gpt" } }, dreamer: { pi: { model: "@role" } } };
        expect(keys(piOnly, "omp")).toEqual(["historian.pi.model"]);
        expect(keys(piOnly, "pi")).toEqual(["historian.pi.model", "dreamer.pi.model"]);
        const both = { historian: { pi: { model: "gpt" }, omp: { model: "@historian" } } };
        expect(keys(both, "omp")).toEqual([]);
    });

    test("the notice names keys and the required format, never the configured value", () => {
        const notice = formatMalformedModelReferencesNotice(
            findMalformedModelReferences(
                {
                    historian: {
                        opencode: { model: "secret-model", fallback_models: ["fallback-secret"] },
                    },
                    dreamer: {
                        opencode: {
                            model: "default-secret",
                            tasks: { curate: { model: "other-secret" } },
                        },
                    },
                },
                "opencode",
            ),
        );
        expect(notice).toBe(
            [
                "Magic Context: Check the model settings in magic-context.jsonc.",
                "  historian.opencode.model: use provider/model. Summaries may use a different model or be unavailable.",
                "  historian.opencode.fallback_models[0]: use provider/model. This fallback is ignored.",
                "  dreamer.opencode.model: use provider/model. Dreamer skips tasks that use this default until it is fixed.",
                "  dreamer.opencode.tasks.curate.model: use provider/model. Dreamer skips the curate task until this is fixed.",
            ].join("\n"),
        );
        expect(notice).not.toContain("secret");
    });
});

describe("dreamer task model decision", () => {
    const resolve = (dreamer: unknown, harness: "opencode" | "pi" | "omp" = "opencode") =>
        resolveDreamerTaskModel({ config: { dreamer }, harness, task: "curate" });

    test("a malformed effective primary is marked even when fallbacks are valid", () => {
        expect(
            resolve({ opencode: { model: "gpt-5", fallback_models: ["openai/gpt-5"] } })
                .malformedPrimaryKey,
        ).toBe("dreamer.opencode.model");
        expect(
            resolve({
                opencode: { model: "openai/gpt-5", tasks: { curate: { model: "openai/" } } },
            }).malformedPrimaryKey,
        ).toBe("dreamer.opencode.tasks.curate.model");
    });

    test("a valid task override wins over a malformed harness default", () => {
        const resolved = resolve({
            opencode: { model: "gpt-5", tasks: { curate: { model: "openai/gpt-5" } } },
        });
        expect(resolved.malformedPrimaryKey).toBeUndefined();
        expect(resolved.primary?.model).toBe("openai/gpt-5");
    });

    test("absent models, OMP roles and slash-bearing ids are not marked", () => {
        expect(resolve({ opencode: {} }).malformedPrimaryKey).toBeUndefined();
        expect(resolve(undefined).malformedPrimaryKey).toBeUndefined();
        expect(resolve({ omp: { model: "@dreamer" } }, "omp").malformedPrimaryKey).toBeUndefined();
        expect(
            resolve({ opencode: { model: "lemonade/GLM-4.7-Flash-GGUF/main" } })
                .malformedPrimaryKey,
        ).toBeUndefined();
    });

    test("the historian keeps its malformed primary and valid fallbacks unchanged", () => {
        expect(
            resolveHistorianModel(
                { historian: { opencode: { model: "gpt-5", fallback_models: ["openai/gpt-5"] } } },
                "opencode",
            ),
        ).toEqual({
            primary: { model: "gpt-5", sourceConfigKey: "historian.opencode.model" },
            fallbacks: [
                { model: "openai/gpt-5", sourceConfigKey: "historian.opencode.fallback_models" },
            ],
        });
    });
});
