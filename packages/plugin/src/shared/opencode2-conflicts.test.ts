import { afterEach, describe, expect, test } from "bun:test";
import { readFileSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { detectConflicts } from "./conflict-detector";
import { detectOpenCode2Conflicts, formatOpenCode2ConflictNotice } from "./opencode2-conflicts";
import { createTestTempDir } from "./test-temp-dir";

const DCP_REASON =
    "opencode-dcp plugin is installed — it conflicts with Magic Context's context management";

const cleanups: (() => void)[] = [];
function project(opencodeConfig: Record<string, unknown>): string {
    const { dir, cleanup } = createTestTempDir("mc-conflict-", "oc2-");
    cleanups.push(cleanup);
    writeFileSync(join(dir, "opencode.json"), JSON.stringify(opencodeConfig));
    return dir;
}

afterEach(() => {
    for (const cleanup of cleanups.splice(0)) cleanup();
});

describe("detectOpenCode2Conflicts", () => {
    test("reports the reasons the detector finds under the OpenCode 2 rules", () => {
        const directory = project({ plugin: ["@tarquinen/opencode-dcp"] });
        const result = detectOpenCode2Conflicts(directory, {});
        expect(result.hasConflict).toBe(true);
        expect(result.reasons).toEqual([DCP_REASON]);
    });

    const dcpEntries = {
        string: "@tarquinen/opencode-dcp@latest",
        object: { package: "@tarquinen/opencode-dcp@latest" },
    };
    for (const [shape, entry] of Object.entries(dcpEntries)) {
        test(`finds a DCP ${shape} under plugins only on OpenCode 2`, () => {
            const directory = project({ plugin: ["unrelated-plugin"], plugins: [entry] });
            expect(detectOpenCode2Conflicts(directory, {})).toMatchObject({
                hasConflict: true,
                reasons: [DCP_REASON],
                conflicts: { dcpPlugin: true },
            });
            expect(detectConflicts(directory, { hostGeneration: "v1" })).toMatchObject({
                hasConflict: false,
                reasons: [],
            });
        });
    }

    test("matches an OMO tuple under plugins but not a DCP fork or file path", () => {
        const nonConflicting = [
            "@some-fork/opencode-dcp-fork",
            { package: "file:///fixtures/@tarquinen/opencode-dcp" },
        ];
        expect(detectOpenCode2Conflicts(project({ plugins: nonConflicting }), {})).toMatchObject({
            hasConflict: false,
            reasons: [],
        });
        const directory = project({
            plugins: [["oh-my-openagent@latest", { enabled: true }], ...nonConflicting],
        });
        expect(detectOpenCode2Conflicts(directory, {}).conflicts).toMatchObject({
            dcpPlugin: false,
            omoPreemptiveCompaction: true,
            omoContextWindowMonitor: true,
            omoAnthropicRecovery: true,
        });
    });

    test("applies the OpenCode 2 rules, under which host compaction is not a conflict", () => {
        const directory = project({ compaction: { auto: true, prune: true } });
        // Under the OpenCode 1 rules this same file disables Magic Context; the
        // OpenCode 2 host owns compaction, so the helper must not.
        expect(detectConflicts(directory, { compactionEnabled: true }).hasConflict).toBe(true);
        expect(detectOpenCode2Conflicts(directory, {}).hasConflict).toBe(false);
    });

    test("no conflicting configuration is no conflict", () => {
        expect(detectOpenCode2Conflicts(project({}), {})).toMatchObject({
            hasConflict: false,
            reasons: [],
        });
    });
});

describe("formatOpenCode2ConflictNotice", () => {
    test("names every reason and the doctor command, in the dialog and the sidebar", () => {
        // Spelled out: an expectation built by the function under test agrees
        // with it however wrong both are.
        expect(
            formatOpenCode2ConflictNotice({ reasons: ["first reason", "second reason"] }),
        ).toEqual({
            title: "⚠️ Magic Context Disabled",
            message: [
                "Magic Context turned itself off for this project because another context manager is configured:",
                "",
                "• first reason",
                "• second reason",
                "",
                "OpenCode keeps working without Magic Context. To check and fix the configuration, run:",
                "npx @cortexkit/magic-context@latest doctor",
                "then restart OpenCode.",
            ].join("\n"),
            sidebar: [
                "Magic Context · off",
                "• first reason",
                "• second reason",
                "Fix: npx @cortexkit/magic-context@latest doctor",
            ].join("\n"),
        });
    });
});

describe("one conflict decision for the OpenCode 2 server and terminal", () => {
    // The server's setup and the terminal UI must reach the same answer, so both
    // go through the helper and neither assembles detector options itself.
    const callers = ["../v2/hooks/context.ts", "../v2/tui/index.ts"];
    for (const caller of callers) {
        test(`${caller} decides through detectOpenCode2Conflicts`, () => {
            const source = readFileSync(join(import.meta.dir, caller), "utf8");
            expect(source).toMatch(/\bdetectOpenCode2Conflicts\(/);
            expect(source).not.toMatch(/\bdetectConflicts\b/);
        });
    }
});
