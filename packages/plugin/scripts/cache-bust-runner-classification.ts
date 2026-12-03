import { cachedPrefixFloor } from "./cache-bust-attribution";
import type { RunnerCacheChain, RunnerStepFacts } from "./cache-bust-runner-feed";
import type { RunnerDecision } from "./cache-bust-runner-log";
import {
    creditRunnerViewRewrite,
    creditRunnerViewsOnExpiry,
    emptyRunnerViewAttribution,
    observeRunnerViewStep,
    type RunnerViewAttributionState,
} from "./cache-bust-runner-views";

export type RunnerBustClass =
    | "scope_changed"
    | "view"
    | "double_rebuild"
    | "plan_changed"
    | "provider_forgot"
    | "expired"
    | "zero_read_wave"
    | "unexplained";

export interface RunnerMeterStep {
    at: number;
    model: string;
    read: number;
    write: number;
    prompt?: number;
    output?: number;
    cache_chain?: RunnerCacheChain;
    /** Cache facts the runner reported for this step, when it reported any. */
    facts?: RunnerStepFacts;
}

export interface RunnerClassification {
    healthy: boolean;
    class?: RunnerBustClass;
    rewrittenTokens: number;
    previousTotal: number;
    evidence: string;
    afterRestart: boolean;
    previousStepAt?: number;
    idleGapMs?: number;
    viewVersion?: number;
    viewAcceptedAt?: number;
    zeroReadWaveStartedAt?: number;
    /** Astrocyte's cause, set only when that cause decided `class`. */
    cause?: string;
}

export type RunnerStepClassification = Omit<RunnerClassification, "class"> & {
    class?: Exclude<RunnerBustClass, "double_rebuild" | "zero_read_wave">;
};

// A runner applies a new view at its next request, so a second view for the
// same context-window pressure shows up within the next request or two.
export const DOUBLE_REBUILD_WINDOW_MS = 120_000;

export interface RunnerViewRewrite {
    at: number;
    viewVersion: number;
    viewAcceptedAt: number;
    written: number;
    idleGapMs?: number;
    cache_chain?: RunnerCacheChain;
    sameModel?: true;
}

/** How long after a step's recorded start the Magic Context module's log
 * (ck-mc) may still show the Setup or signed-floor move of the runner
 * preparing that step's request. */
const STEP_PREPARATION_MS = 2_000;

/** Group only rewrites already attributed to distinct accepted views. */
export function extendRunnerRebuildChain(
    chain: readonly RunnerViewRewrite[],
    step: RunnerMeterStep,
    classification: RunnerClassification,
    previous?: RunnerMeterStep,
): RunnerViewRewrite[] {
    if (classification.class !== "view" || classification.viewVersion === undefined ||
        classification.viewAcceptedAt === undefined) return [...chain];
    const rewrite: RunnerViewRewrite = {
        at: step.at,
        viewVersion: classification.viewVersion,
        viewAcceptedAt: classification.viewAcceptedAt,
        written: step.write,
        idleGapMs: classification.idleGapMs,
        ...(step.cache_chain ? {
            cache_chain: step.cache_chain,
            ...(step.model === previous?.model ? { sameModel: true as const } : {}),
        } : {}),
    };
    const last = chain.at(-1);
    if (!last || step.at - last.at > DOUBLE_REBUILD_WINDOW_MS || step.at < last.at)
        return [rewrite];
    if (chain.some((prior) => prior.viewVersion === rewrite.viewVersion ||
        prior.viewAcceptedAt === rewrite.viewAcceptedAt)) return [...chain];
    return [...chain, rewrite];
}

export interface RunnerCacheFacts {
    cacheTtlMs?: number;
    lastTouchAt?: number;
    previousCompletedAt?: number;
    scopeChange?: string;
    viewAttribution?: RunnerViewAttributionState;
}

export function runnerIdleExpiry(
    previousAt: number,
    currentAt: number,
    facts: Pick<RunnerCacheFacts, "cacheTtlMs" | "lastTouchAt" | "previousCompletedAt"> = {},
): { idleMs: number; ttlMs: number } | undefined {
    const lastTouch = Math.max(previousAt, facts.lastTouchAt ?? -Infinity, facts.previousCompletedAt ?? -Infinity);
    const idleMs = currentAt - lastTouch;
    const ttlMs = facts.cacheTtlMs ?? 3_600_000;
    return idleMs > ttlMs ? { idleMs, ttlMs } : undefined;
}

export function expectedRunnerCacheRead(previous: RunnerMeterStep): number {
    return cachedPrefixFloor({ read: previous.read, write: previous.write, input: 0 });
}

/** Providers refresh the cached prompt when a request starts, so a start-to-start gap needs no expiry margin. */
export function classifyRunnerStep(
    previous: RunnerMeterStep,
    current: RunnerMeterStep,
    decisions: readonly RunnerDecision[],
    facts: RunnerCacheFacts = {},
): RunnerStepClassification {
    const views = facts.viewAttribution ?? emptyRunnerViewAttribution();
    observeRunnerViewStep(views, decisions, previous.at);
    observeRunnerViewStep(views, decisions, current.at);
    const previousTotal = previous.read + previous.write;
    const window = decisions.filter(
        (event) => event.at > (facts.previousCompletedAt ?? previous.at) && event.at <= current.at,
    );
    // A runner that restarts a session sends Setup and reports a signed-floor
    // move while it prepares the step's request, so the Magic Context module's
    // log (ck-mc) shows them a moment after the step's recorded start. Both
    // still belong to this step's request.
    const preparing = decisions.filter(
        (event) =>
            (event.kind === "setup" || event.kind === "signed_floor") &&
            event.at > current.at &&
            event.at <= current.at + STEP_PREPARATION_MS,
    );
    const afterRestart = [...window, ...preparing].some((event) => event.kind === "setup");
    const base = {
        previousTotal,
        rewrittenTokens: Math.max(0, previousTotal - current.read),
        afterRestart,
        previousStepAt: previous.at,
        idleGapMs: current.at - previous.at,
    };
    if (current.read >= expectedRunnerCacheRead(previous)) {
        return {
            ...base,
            healthy: true,
            rewrittenTokens: 0,
            evidence: "cache read covers the previous read + write minus 64",
        };
    }
    const result = (kind: NonNullable<RunnerStepClassification["class"]>, evidence: string): RunnerStepClassification => ({
        ...base,
        healthy: false,
        class: kind,
        evidence,
    });
    if (facts.scopeChange || current.model !== previous.model)
        return result(
            "scope_changed",
            facts.scopeChange ?? `model ${previous.model} → ${current.model}`,
        );
    const causes = (event: RunnerDecision): string[] =>
        event.kind === "ride"
            ? (event.detail.match(/^ride \[([^\]]*)\]/)?.[1] ?? "")
                  .split(",")
                  .map((cause) => cause.trim())
            : [];
    const plan = [...window, ...preparing].find(
        (event) =>
            event.kind === "signed_floor" ||
            causes(event).some((cause) => ["SurfaceChange", "ModelChange"].includes(cause)),
    );
    if (plan) return result("plan_changed", plan.line ?? plan.detail);
    const expiry = runnerIdleExpiry(previous.at, current.at, facts);
    if (expiry) {
        const applied = creditRunnerViewsOnExpiry(views, current.at);
        return result(
            "expired",
            `idle ${expiry.idleMs}ms exceeds lifetime ${expiry.ttlMs}ms${applied ? `; ${applied}` : ""}`,
        );
    }
    const view = creditRunnerViewRewrite(views, decisions, current.at);
    if (view) return {
        ...result("view", view.evidence),
        viewVersion: view.view.version,
        viewAcceptedAt: view.view.at,
    };
    const forgot = window.find((event) =>
        causes(event).some((cause) =>
            ["CacheExpired", "ChainReset", "TierChange", "AccountChange"].includes(cause),
        ),
    );
    if (forgot) return result("provider_forgot", forgot.line ?? forgot.detail);
    // A handshake does not change a provider's cache key. Without a recorded
    // cause, a restart must not hide a rewrite, including a complete cache miss.
    return result(
        "unexplained",
        `no model change, eligible accepted view, plan change, provider-forgot ride or proven expiry${afterRestart ? "; after a runner restart" : ""}; no other recorded cause`,
    );
}

export function formatRunnerStepTiming(
    timing?: Pick<RunnerClassification, "previousStepAt" | "idleGapMs">,
): string {
    return `idle=${timing?.idleGapMs === undefined ? "—" : (timing.idleGapMs / 60_000).toFixed(1)}; previous_step=${timing?.previousStepAt === undefined ? "—" : new Date(timing.previousStepAt).toISOString()}`;
}
