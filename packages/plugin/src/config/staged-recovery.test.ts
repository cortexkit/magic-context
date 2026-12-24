import { expect, spyOn, test } from "bun:test";
import { parsePluginConfig } from "./index";
import { MagicContextConfigSchema } from "./schema/magic-context";

const embedding = {
    provider: "synapse",
    fallback_provider: "openai-compatible",
    endpoint: "https://sample-endpoint.invalid/v1",
    model: " ",
    dimensions: 0,
};

test("invalid fallback embedding settings do not reset unrelated user settings", () => {
    const keys: string[] = [];
    const paths: string[] = [];
    const config = parsePluginConfig(
        {
            embedding,
            memory: { enabled: false },
            compaction: { enabled: false },
            historian: { opencode: { model: "user/historian" } },
            history_budget_percentage: 0.25,
        },
        keys,
        paths,
    );
    expect(config.memory.enabled).toBe(false);
    expect(config.compaction.enabled).toBe(false);
    expect(config.historian?.opencode?.model).toBe("user/historian");
    expect(config.history_budget_percentage).toBe(0.25);
    expect(config.embedding).toEqual(MagicContextConfigSchema.parse({}).embedding);
    expect(keys).toEqual(["embedding"]);
    expect(paths).toContain("embedding.dimensions");
    expect(paths).toContain("embedding");
    expect(new Set(paths).size).toBe(paths.length);
    expect(config.configWarnings?.join("\n")).toContain("model is required");
    expect(config.configWarnings).not.toContain("Config recovery failed, using all defaults.");
});

test("defaults both blocks when both reveal missing fields on a later parse", () => {
    const keys: string[] = [];
    const paths: string[] = [];
    const config = parsePluginConfig(
        {
            embedding: { ...embedding, dimensions: "bad dimension" },
            rerank: { provider: "remote", top_n: "bad limit", endpoint: "https://rank.invalid" },
            memory: { enabled: false },
        },
        keys,
        paths,
    );
    expect(config.memory.enabled).toBe(false);
    expect(config.embedding.provider).toBe("local");
    expect(config.rerank).toBeUndefined();
    expect(keys.toSorted()).toEqual(["embedding", "rerank"]);
    expect(paths).toContain("embedding.dimensions");
    expect(paths).toContain("embedding");
    expect(paths).toContain("rerank.top_n");
    expect(paths).toContain("rerank");
    expect(new Set(paths).size).toBe(paths.length);
});

test("keeps an earlier leaf repair when another block then needs its default", () => {
    const paths: string[] = [];
    const config = parsePluginConfig(
        {
            memory: { enabled: false, injection_budget_tokens: "bad budget" },
            embedding: { ...embedding, dimensions: "bad dimension" },
        },
        [],
        paths,
    );
    expect(config.memory).toMatchObject({ enabled: false, injection_budget_tokens: 4000 });
    expect(config.embedding.provider).toBe("local");
    expect(paths).toContain("memory.injection_budget_tokens");
    expect(paths).not.toContain("memory");
});

test("a root historian error found on a retry removes only the historian", () => {
    // Add a rule to exercise a deferred root issue without changing the historian schema.
    const schema = MagicContextConfigSchema.superRefine((config, ctx) => {
        if (config.historian?.two_pass) {
            ctx.addIssue({ code: "custom", path: ["historian"], message: "fixture root issue" });
        }
    });
    const parse = spyOn(MagicContextConfigSchema, "safeParse").mockImplementation((input) =>
        schema.safeParse(input),
    );
    try {
        const keys: string[] = [];
        const paths: string[] = [];
        const config = parsePluginConfig(
            { historian: { two_pass: true, runner: 1 }, memory: { enabled: false } },
            keys,
            paths,
        );
        expect(config.memory.enabled).toBe(false);
        expect(config.historian).toBeUndefined();
        expect(keys).toEqual(["historian"]);
        expect(paths).toEqual(["historian.runner", "historian"]);
        expect(config.configWarnings).toEqual([
            '"historian": invalid nested field(s) "historian.runner", using defaults for those.',
            '"historian": invalid agent configuration, ignoring. Check your magic-context.jsonc.',
        ]);
    } finally {
        parse.mockRestore();
    }
});

test("one invalid leaf keeps the result and warning of a single recovery round", () => {
    const keys: string[] = [];
    const paths: string[] = [];
    const config = parsePluginConfig(
        { memory: { enabled: false, injection_budget_tokens: "bad budget" } },
        keys,
        paths,
    );
    expect(config).toEqual({
        ...parsePluginConfig({ memory: { enabled: false } }),
        configWarnings: [
            '"memory": invalid nested field(s) "memory.injection_budget_tokens", using defaults for those.',
        ],
    });
    expect(keys).toEqual(["memory"]);
    expect(paths).toEqual(["memory.injection_budget_tokens"]);
});
