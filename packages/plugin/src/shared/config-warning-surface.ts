import type { ConfigParseFailure } from "./config-diagnostics";
import { formatConfigParseStatusLine } from "./config-diagnostics";
import { findMalformedModelReferences, formatMalformedModelReference } from "./model-resolution";

/**
 * OpenCode's startup config warnings plus one line per OpenCode historian or
 * dreamer model setting that lacks a provider, so the startup banner names the
 * key to fix. Returns the input unchanged when every model setting is usable.
 */
export function withMalformedModelWarnings(
    warnings: string[] | undefined,
    config: unknown,
): string[] | undefined {
    const malformed = findMalformedModelReferences(config, "opencode");
    if (malformed.length === 0) return warnings;
    return [...(warnings ?? []), ...malformed.map(formatMalformedModelReference)];
}

export function buildOpenCodeConfigWarningBanner(
    warnings: readonly string[],
    parseFailures: readonly ConfigParseFailure[],
    allParseFailures: readonly ConfigParseFailure[] = parseFailures,
): string {
    const parseWarningStrings = new Set(allParseFailures.map((failure) => failure.warning));
    const ordinaryWarnings = warnings.filter(
        (warning) =>
            ![...parseWarningStrings].some((parseWarning) => warning.includes(parseWarning)),
    );
    const entries = [
        ...parseFailures.map(
            (failure) =>
                `- **TOP SEVERITY:** ${formatConfigParseStatusLine(failure)} — ${failure.message}`,
        ),
        ...ordinaryWarnings.map((warning) => `- ${warning}`),
    ];
    return [
        "## ⚠️ Magic Context Config Warning",
        "",
        ...entries,
        "",
        "Fix the reported `magic-context.jsonc` file; Magic Context remains enabled.",
    ].join("\n");
}

/** More lines than this would push the notice off a small terminal. */
const MAX_NOTICE_WARNINGS = 5;

// A plugin reload creates new module instances in the same process. The record
// must survive it, so a reload does not repeat a notice the person has read.
const SHOWN = Symbol.for("magic-context.config-warnings-shown");
function shownWarnings(): Set<string> {
    const globals = globalThis as Record<symbol, unknown>;
    return (globals[SHOWN] ??= new Set<string>()) as Set<string>;
}

/**
 * The start notice for settings that were ignored, removed or invalid, or
 * undefined when nothing new is left to say. Each warning is given out once per
 * process, so call this only when the host can show the notice.
 */
export function claimConfigWarningsNotice(
    warnings: readonly string[] | undefined,
): string | undefined {
    const shown = shownWarnings();
    // "[config]" and "[merged config]" name no file, so they tell a person nothing.
    const texts = (warnings ?? []).map((text) => text.replace(/^\[(?:merged )?config\] /, ""));
    const fresh = [...new Set(texts)].filter((warning) => !shown.has(warning));
    if (fresh.length === 0) return undefined;
    for (const warning of fresh) shown.add(warning);
    const listed = fresh.slice(0, MAX_NOTICE_WARNINGS);
    const more = fresh.length - listed.length;
    return [
        "Magic Context: Check your settings in magic-context.jsonc.",
        ...listed.map((warning) => `  ${warning}`),
        ...(more > 0 ? [`  ${more} more. The Magic Context log lists all of them.`] : []),
    ].join("\n");
}

/** Forget which warnings were shown (tests only). */
export function resetConfigWarningsNoticeForTest(): void {
    shownWarnings().clear();
}
