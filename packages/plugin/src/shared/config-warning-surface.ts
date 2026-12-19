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
