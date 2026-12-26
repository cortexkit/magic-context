import { getHarness, type HarnessId } from "./harness";
import { hiddenProviderFailure, hiddenTerminalFailure } from "./hidden-provider-failure";
import { log, sessionLog } from "./logger";

/**
 * OpenCode Zen's free models accept ordinary OpenCode chats but refuse Magic
 * Context's background runs (historian summaries, /ctx-recomp, dreamer tasks)
 * with a free-usage quota error. The chain walkers already move on to the next
 * configured model, which can quietly spend a paid quota. This module tells
 * the person once per model per host process, through the host's existing
 * notice channel, and never through the conversation the model reads.
 */

/**
 * OpenCode 2's typed kind for a Zen free-tier quota refusal. The historian
 * never retries it on the same model.
 */
export const OPENCODE2_FREE_LIMIT_KIND = "provider.free-limit";
/** The error type in Zen's own response body; OpenCode 1 passes that body through. */
const ZEN_FREE_USAGE_LIMIT_TYPE = "FreeUsageLimitError";

export type BackgroundWork = "historian" | "dreamer";

export interface FreeTierNotice {
    title: string;
    message: string;
}

/**
 * Show one notice on the host. Returns true only when a person can see it, so
 * a process with no attached UI keeps the model eligible for a later notice.
 */
export type FreeTierNoticeSink = (notice: FreeTierNotice) => boolean;

interface FreeTierNoticeState {
    sinks: Map<string, FreeTierNoticeSink>;
    shown: Set<string>;
    logged: Set<string>;
}

// Pi reloads modules and OpenCode can create several plugin instances in one
// process. Neither may reset which models were already reported.
const STATE = Symbol.for("magic-context.free-tier-notice");
function state(): FreeTierNoticeState {
    const globals = globalThis as Record<symbol, unknown>;
    return (globals[STATE] ??= {
        sinks: new Map(),
        shown: new Set(),
        logged: new Set(),
    }) as FreeTierNoticeState;
}

/**
 * Whether a hidden run's error is a Zen free-tier quota refusal. Uses the same
 * typed kind that stops same-model historian retries on OpenCode 2, plus the
 * Zen body type that OpenCode 1 keeps in its provider error. An ordinary 429
 * rate limit carries neither.
 */
export function isFreeTierRefusal(error: unknown): boolean {
    if (error == null) return false;
    const { kinds } = hiddenTerminalFailure(error) ?? hiddenProviderFailure(error);
    return kinds.includes(OPENCODE2_FREE_LIMIT_KIND) || kinds.includes(ZEN_FREE_USAGE_LIMIT_TYPE);
}

/** Map a chain walker's call context ("historian", "dreamer:verify", ...) to its work. */
export function backgroundWorkForContext(callContext: string): BackgroundWork | undefined {
    if (/^historian/.test(callContext)) return "historian";
    if (/^dreamer/.test(callContext)) return "dreamer";
    return undefined;
}

export function settingBlock(harness: HarnessId): "opencode" | "pi" | "omp" {
    return harness === "pi" || harness === "omp" ? harness : "opencode";
}

/** The notice text. It states the fallback rule, which holds whether or not a next model exists. */
export function freeTierNoticeText(model: string, harness: HarnessId): FreeTierNotice {
    const block = settingBlock(harness);
    return {
        title: "Magic Context: free model refused background work",
        message:
            `${model} refuses Magic Context's background work on its free tier. ` +
            "When it refuses, Magic Context moves on to the next model in your chain, or stops the run if none is left. " +
            `To avoid this, set a different model for summaries (\`historian.${block}.model\`) and nightly tasks (\`dreamer.${block}.model\`) in magic-context.jsonc.`,
    };
}

/** Register the host's notice channel. A later registration under the same key replaces it. */
export function registerFreeTierNoticeSink(key: string, sink: FreeTierNoticeSink): () => void {
    const sinks = state().sinks;
    sinks.set(key, sink);
    return () => {
        if (sinks.get(key) === sink) sinks.delete(key);
    };
}

/**
 * Report a refusal already classified as free-tier (Pi classifies its own
 * subprocess output). Logs once per model and shows the notice once per model
 * on the first attached host UI. Returns true when this call showed it.
 */
export function reportFreeTierRefusal(
    model: string | undefined,
    work: BackgroundWork | undefined,
    harness: HarnessId = getHarness(),
): boolean {
    if (!model?.includes("/")) return false;
    // The issue-report log template generator (packages/cli/scripts/
    // generate-issue-log-templates.ts) treats a function whose parameter reaches a
    // log message as a logging wrapper and every caller's first argument as log
    // wording. Logging a local copy keeps the hidden-run prompt helpers that call
    // this from being read as loggers.
    const refusedModel: string = model;
    const current = state();
    if (!current.logged.has(refusedModel)) {
        current.logged.add(refusedModel);
        // Spelled out so the issue report keeps the word instead of omitting a value.
        const workName =
            work === "historian" ? "historian" : work === "dreamer" ? "dreamer" : "background";
        // No session owns a process-wide notice; "global" keeps the line in the
        // log grammar that doctor --issue reads.
        sessionLog(
            "global",
            `free-tier refusal: ${refusedModel} refused Magic Context's ${workName} work on its free tier; the run moved on to the next model in its chain, or stopped if none was left`,
        );
    }
    return showHostNoticeOnce(model, freeTierNoticeText(model, harness));
}

/**
 * Show a notice on the first attached host UI, once per `key` and process.
 * Returns true when this call showed it. While no UI is attached the key stays
 * open, so a later call can still show it.
 */
export function showHostNoticeOnce(key: string, notice: FreeTierNotice): boolean {
    const current = state();
    if (current.shown.has(key)) return false;
    for (const sink of current.sinks.values()) {
        let shown = false;
        try {
            shown = sink(notice);
        } catch (error) {
            log("[magic-context] model notice could not be shown", error);
        }
        if (shown) {
            current.shown.add(key);
            return true;
        }
    }
    return false;
}

/** Classify a hidden run's error and report it when it is a free-tier refusal. */
export function noteFreeTierRefusal(
    model: string | undefined,
    error: unknown,
    work: BackgroundWork | undefined,
): boolean {
    if (!isFreeTierRefusal(error)) return false;
    return reportFreeTierRefusal(model, work);
}

/** Test-only: forget sinks and reported models. */
export function _resetFreeTierNoticesForTesting(): void {
    const current = state();
    current.sinks.clear();
    current.shown.clear();
    current.logged.clear();
}
