import { describe, expect, test } from "bun:test";
import { readdirSync, readFileSync, statSync } from "node:fs";
import { join, relative } from "node:path";
import { type ConflictResult, formatConflictShort } from "./conflict-detector";
import { MAGIC_CONTEXT_DOCTOR_COMMAND } from "./doctor-command";

const REPO_ROOT = join(import.meta.dir, "..", "..", "..", "..");
const SCANNED_ROOTS = ["packages/plugin/src", "packages/pi-plugin/src", "packages/cli/src"];

// Built from pieces so this file does not match its own pattern.
const PLUGIN_PACKAGES = ["opencode", "pi"].map((host) => `${host}-magic-context`).join("|");
const RUNNER_ON_PLUGIN_PACKAGE = new RegExp(
    `\\b(?:npx|bunx)\\s+@cortexkit/(?:${PLUGIN_PACKAGES})(?:@[\\w.-]+)?\\s+[a-z]`,
);

function sourceFiles(dir: string): string[] {
    const found: string[] = [];
    for (const entry of readdirSync(dir)) {
        if (entry === "node_modules" || entry === "dist") continue;
        const full = join(dir, entry);
        if (statSync(full).isDirectory()) found.push(...sourceFiles(full));
        else if (/\.(?:[cm]?[jt]sx?)$/.test(entry)) found.push(full);
    }
    return found;
}

describe("doctor command", () => {
    test("names the CLI package, which is the one that has an executable", () => {
        const cli = JSON.parse(
            readFileSync(join(REPO_ROOT, "packages/cli/package.json"), "utf8"),
        ) as { name: string; bin?: Record<string, string> };
        const plugin = JSON.parse(
            readFileSync(join(REPO_ROOT, "packages/plugin/package.json"), "utf8"),
        ) as { bin?: unknown };
        expect(MAGIC_CONTEXT_DOCTOR_COMMAND).toBe(`npx ${cli.name}@latest doctor`);
        expect(Object.keys(cli.bin ?? {}).length).toBeGreaterThan(0);
        expect(plugin.bin).toBeUndefined();
    });

    test("no source tells a person to run a subcommand from a plugin package", () => {
        const hits: string[] = [];
        let scanned = 0;
        for (const root of SCANNED_ROOTS) {
            for (const file of sourceFiles(join(REPO_ROOT, root))) {
                scanned += 1;
                const lines = readFileSync(file, "utf8").split("\n");
                lines.forEach((line, index) => {
                    if (RUNNER_ON_PLUGIN_PACKAGE.test(line)) {
                        hits.push(`${relative(REPO_ROOT, file)}:${index + 1}: ${line.trim()}`);
                    }
                });
            }
        }
        expect(scanned).toBeGreaterThan(100);
        expect(hits).toEqual([]);
    });

    test("the scan pattern catches the wrong form it guards against", () => {
        const wrong = ["npx", "@cortexkit/opencode-magic-context@latest", "doctor"].join(" ");
        expect(RUNNER_ON_PLUGIN_PACKAGE.test(wrong)).toBe(true);
        expect(RUNNER_ON_PLUGIN_PACKAGE.test(MAGIC_CONTEXT_DOCTOR_COMMAND)).toBe(false);
    });

    test("the OpenCode 1 conflict text ends with the doctor command", () => {
        const result: ConflictResult = {
            hasConflict: true,
            reasons: ["first reason", "second reason"],
            conflicts: {
                compactionAuto: false,
                compactionPrune: false,
                dcpPlugin: true,
                omoPreemptiveCompaction: false,
                omoContextWindowMonitor: false,
                omoAnthropicRecovery: false,
            },
            nativeCompaction: { auto: false, prune: false },
        };
        expect(formatConflictShort(result)).toBe(
            [
                "⚠️ Magic Context is disabled due to conflicting configuration:",
                "",
                "• first reason",
                "• second reason",
                "",
                "Fix: run `npx @cortexkit/magic-context@latest doctor`",
            ].join("\n"),
        );
    });
});
