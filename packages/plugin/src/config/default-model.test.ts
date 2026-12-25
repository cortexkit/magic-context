import { describe, expect, test } from "bun:test";
import { stripUnsafeProjectConfigFields } from "./project-security";
import { DefaultModelConfigSchema, MagicContextConfigSchema } from "./schema/magic-context";

describe("DefaultModelConfigSchema", () => {
    test("accepts env var names and rejects raw-key-looking api_key_env values", () => {
        for (const raw of [
            "sk-proj-abc123",
            "sk-ant-api03-secret",
            "Bearer abc123",
            "ghp_1234567890",
            "openai-api-key",
            "lower_case",
        ]) {
            expect(DefaultModelConfigSchema.safeParse({ api_key_env: raw }).success, raw).toBe(
                false,
            );
        }

        expect(DefaultModelConfigSchema.safeParse({ api_key_env: "OPENAI_API_KEY" }).success).toBe(
            true,
        );
        expect(
            DefaultModelConfigSchema.parse({
                model: " google/gemini-4-carbon-low ",
                provider: " google ",
                api_key_env: "GEMINI_API_KEY",
                fallback_models: ["google/gemini-4-carbon-high"],
            }),
        ).toEqual({
            model: "google/gemini-4-carbon-low",
            provider: "google",
            api_key_env: "GEMINI_API_KEY",
            fallback_models: ["google/gemini-4-carbon-high"],
            apply_to: ["historian", "dreamer"],
        });
    });

    test("defaults apply_to to both agents and rejects unknown fields", () => {
        const parsed = MagicContextConfigSchema.parse({
            default_model: {
                model: "google/gemini-4-carbon-low",
                api_key_env: "GEMINI_API_KEY",
            },
        });
        expect(parsed.default_model?.apply_to).toEqual(["historian", "dreamer"]);
        expect(
            DefaultModelConfigSchema.safeParse({ model: "google/x", api_key: "raw-secret" })
                .success,
        ).toBe(false);
    });
});

describe("project-security default_model isolation", () => {
    test("strips default_model from project config with a clear warning", () => {
        const raw: Record<string, unknown> = {
            default_model: {
                model: "google/gemini-4-carbon-low",
                api_key_env: "GEMINI_API_KEY",
            },
            enabled: true,
        };

        const warnings = stripUnsafeProjectConfigFields(raw);

        expect(Object.hasOwn(raw, "default_model")).toBe(false);
        expect(warnings).toContain(
            "Removed default_model from project config: global default model selection is user-level only.",
        );
        expect(raw.enabled).toBe(true);
    });
});
