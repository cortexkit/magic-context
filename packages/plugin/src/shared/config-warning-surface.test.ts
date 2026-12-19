import { describe, expect, test } from "bun:test";
import { readFileSync } from "node:fs";
import { join } from "node:path";
import { MagicContextConfigSchema } from "../config/schema/magic-context";
import {
    buildOpenCodeConfigWarningBanner,
    withMalformedModelWarnings,
} from "./config-warning-surface";

describe("OpenCode startup banner for model settings without a provider", () => {
    test("each malformed OpenCode setting becomes one banner entry without its value", () => {
        const config = MagicContextConfigSchema.parse({
            historian: { opencode: { model: "secret-model" } },
            dreamer: { opencode: { tasks: { curate: { model: "openai/" } } } },
        });
        const warnings = withMalformedModelWarnings(["existing warning"], config);
        const banner = buildOpenCodeConfigWarningBanner(warnings ?? [], []);
        expect(banner).toBe(
            [
                "## \u26a0\ufe0f Magic Context Config Warning",
                "",
                "- existing warning",
                "- historian.opencode.model: use provider/model. Summaries may use a different model or be unavailable.",
                "- dreamer.opencode.tasks.curate.model: use provider/model. Dreamer skips the curate task until this is fixed.",
                "",
                "Fix the reported `magic-context.jsonc` file; Magic Context remains enabled.",
            ].join("\n"),
        );
        expect(banner).not.toContain("secret-model");
    });

    test("usable, absent and other-harness models leave the warnings untouched", () => {
        const existing = ["existing warning"];
        const config = MagicContextConfigSchema.parse({
            historian: { opencode: { model: "openai/gpt-5" }, pi: { model: "pi-only" } },
        });
        expect(withMalformedModelWarnings(existing, config)).toBe(existing);
        expect(withMalformedModelWarnings(undefined, MagicContextConfigSchema.parse({}))).toBe(
            undefined,
        );
    });

    test("the OpenCode 1 entry adds them to the warnings its startup banner shows", () => {
        // Booting the OpenCode 1 server needs a full host; this checks the entry
        // feeds the helper's result into the warnings the banner is built from.
        const source = readFileSync(join(import.meta.dir, "../index.ts"), "utf8");
        const added = source.indexOf(
            "const startupWarnings = withMalformedModelWarnings(pluginConfig.configWarnings, pluginConfig);\n    if (startupWarnings) pluginConfig.configWarnings = startupWarnings;",
        );
        const banner = source.indexOf(
            "buildOpenCodeConfigWarningBanner(\n            pluginConfig.configWarnings,",
        );
        expect(added).toBeGreaterThan(-1);
        expect(banner).toBeGreaterThan(added);
    });
});
