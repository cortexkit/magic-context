/**
 * Harness selection logic for the unified Magic Context CLI.
 *
 * Resolves which adapter(s) a command should target based on:
 *   1. `--harness opencode|pi|omp|antigravity` flag (hard override, no prompts)
 *   2. Auto-detect installed harnesses, prompting only when ambiguous
 *
 * Mirrors AFT's selection model — battle-tested cross-harness UX.
 */
import { getAdapter, getInstalledAdapters } from "../adapters";
import { type HarnessAdapter, type HarnessKind, isHarnessKind } from "../adapters/types";
import { commandTokens, findOption } from "./cli-options";
import { log, selectMany, selectOne } from "./prompts";

type HarnessFlagResult =
    | { kind: "absent" }
    | { kind: "valid"; harness: HarnessKind }
    | { kind: "invalid"; value: string | null };

function parseHarnessFlag(path: "setup" | "doctor", argv: string[]): HarnessFlagResult {
    const option = findOption(commandTokens(path, argv), "--harness");
    if (!option) return { kind: "absent" };
    const value = option.value;
    if (!value) return { kind: "invalid", value: null };
    if (isHarnessKind(value)) return { kind: "valid", harness: value };
    return { kind: "invalid", value };
}

export interface ResolveOptions {
    /** Allow the user to select multiple harnesses at once. Setup defaults to single. */
    allowMulti: boolean;
    /** Verb used in prompts ("setup" / "diagnose"). */
    verb: "setup" | "diagnose";
}

/**
 * Resolve which adapter(s) to act on for the given command invocation.
 *
 * Decision tree:
 *   - `--harness opencode|pi|omp|antigravity` → return that single adapter (hard override)
 *   - 0 installed → prompt user to pick one (gives install hints)
 *   - 1 installed → use it silently
 *   - 2+ installed:
 *       - allowMulti=true → multiselect
 *       - allowMulti=false → single-select
 */
export async function resolveAdaptersForCommand(
    argv: string[],
    options: ResolveOptions,
): Promise<HarnessAdapter[]> {
    const flag = parseHarnessFlag(options.verb === "setup" ? "setup" : "doctor", argv);
    if (flag.kind === "valid") return [getAdapter(flag.harness)];
    if (flag.kind === "invalid") {
        throw new Error(
            flag.value === null
                ? "Missing value for --harness (expected opencode, pi, omp, or antigravity)"
                : `Invalid --harness value: ${flag.value} (expected opencode, pi, omp, or antigravity)`,
        );
    }

    const installed = getInstalledAdapters();

    if (installed.length === 0) {
        log.warn("No supported harness was detected on PATH (opencode, pi, omp, antigravity).");
        const pick = await selectOne(`Which harness do you want to ${options.verb}?`, [
            {
                label: "OpenCode",
                value: "opencode",
                hint: "@cortexkit/opencode-magic-context",
            },
            {
                label: "Pi",
                value: "pi",
                hint: "@cortexkit/pi-magic-context",
            },
            {
                label: "Oh My Pi (OMP)",
                value: "omp",
                hint: "@cortexkit/pi-magic-context",
            },
            {
                label: "Antigravity",
                value: "antigravity",
                hint: "@cortexkit/antigravity-magic-context",
            },
        ]);
        return [getAdapter(pick as HarnessKind)];
    }

    if (installed.length === 1) {
        const only = installed[0];
        log.info(`Detected ${only.displayName} — using it for ${options.verb}.`);
        return [only];
    }

    // Multiple installed.
    if (options.allowMulti) {
        const picks = await selectMany(
            `Multiple harnesses detected — which to ${options.verb}?`,
            installed.map((a) => ({ label: a.displayName, value: a.kind })),
            installed.map((a) => a.kind),
        );
        if (picks.length === 0) {
            log.warn("No harness selected; nothing to do.");
            return [];
        }
        return picks.map((kind) => getAdapter(kind as HarnessKind));
    }

    const pick = await selectOne(
        `Multiple harnesses detected — which one to ${options.verb}?`,
        installed.map((a) => ({ label: a.displayName, value: a.kind })),
    );
    return [getAdapter(pick as HarnessKind)];
}
