import {
    classifyRunnerStep,
    type RunnerCacheFacts,
    type RunnerMeterStep,
    type RunnerStepClassification,
} from "./cache-bust-runner-classification";
import type { RunnerStepFacts, RunnerWarmTouch } from "./cache-bust-runner-feed";
import type { RunnerDecision } from "./cache-bust-runner-log";
import {
    creditRunnerViewsOnExpiry,
    creditRunnerViewVersion,
    emptyRunnerViewAttribution,
    observeRunnerViewStep,
} from "./cache-bust-runner-views";

type RunnerRewriteClass = NonNullable<RunnerStepClassification["class"]>;

/**
 * Astrocyte names a rewrite's cause from the facts runners put on each step
 * (`rewrite_cause` in the cortexkit-usage-steps crate). Each cause maps onto the
 * class the log-timing guess would give the same event, so the wake rules stay
 * those of that class. A signed-floor move is a plan change, as in the log path.
 */
export const ASTROCYTE_CAUSE_CLASSES: ReadonlyMap<string, RunnerRewriteClass> = new Map([
    ["account_or_model_changed", "scope_changed"],
    ["cache_expired", "expired"],
    ["tools_or_system_changed", "plan_changed"],
    ["view_changed", "view"],
    ["signed_floor_moved", "plan_changed"],
    ["unexplained", "unexplained"],
]);

/**
 * Astrocyte skips each comparison whose facts are missing, so a row from before
 * the runner sent facts reads `unexplained` with nothing compared. Its cause
 * counts only when both steps carry at least one comparable fact.
 */
export function carriesCauseFacts(facts: RunnerStepFacts | undefined): boolean {
    return facts !== undefined && (facts.view_version !== undefined || facts.tools_digest !== undefined ||
        facts.system_digest !== undefined || facts.account_ref !== undefined);
}

function factChanged(before: RunnerStepFacts | undefined, after: RunnerStepFacts | undefined, key: keyof RunnerStepFacts): boolean {
    return before?.[key] !== undefined && after?.[key] !== undefined && before[key] !== after[key];
}

function scopeChanged(previous: RunnerMeterStep, current: RunnerMeterStep): boolean {
    return previous.model !== current.model || factChanged(previous.facts, current.facts, "account_ref");
}

function warmTiming(previous: RunnerMeterStep, current: RunnerMeterStep, touch?: RunnerWarmTouch) {
    const started = current.facts?.started_at_ms;
    const ttl = touch?.cache_ttl_ms ?? previous.facts?.cache_ttl_ms;
    if (!touch || started === undefined || ttl === undefined || previous.model !== current.model ||
        touch.finished_at_ms <= (previous.facts?.finished_at_ms ?? previous.at) || touch.finished_at_ms > started)
        return undefined;
    return { touch, idleMs: started - touch.finished_at_ms, ttlMs: ttl };
}

function previousStepTiming(previous: RunnerMeterStep, current: RunnerMeterStep) {
    const { finished_at_ms, cache_ttl_ms } = previous.facts ?? {};
    const started = current.facts?.started_at_ms;
    if (started === undefined || finished_at_ms === undefined || cache_ttl_ms === undefined) return undefined;
    return { idleMs: started - finished_at_ms, ttlMs: cache_ttl_ms };
}

/** Astrocyte checks scope before expiry; a keep-warm read can refresh the expiry clock. */
function causeShownByFacts(
    previous: RunnerMeterStep,
    current: RunnerMeterStep,
    timing: { idleMs: number; ttlMs: number } | undefined,
): string | undefined {
    if (!previous.facts || !current.facts) return undefined;
    if (scopeChanged(previous, current)) return "account_or_model_changed";
    if (timing && timing.idleMs > timing.ttlMs) return "cache_expired";
    return undefined;
}

function causeAfterWarmRead(previous: RunnerMeterStep, current: RunnerMeterStep): string | undefined {
    if (scopeChanged(previous, current)) return "account_or_model_changed";
    const changed = (key: keyof RunnerStepFacts) => factChanged(previous.facts, current.facts, key);
    if (changed("tools_digest") || changed("system_digest")) return "tools_or_system_changed";
    if (changed("signed_floor")) return "signed_floor_moved";
    if (changed("view_version")) return "view_changed";
    return undefined;
}

/** The facts both steps must carry before Astrocyte's "unexplained" is trusted. */
const UNEXPLAINED_NEEDS = ["view_version", "tools_digest", "system_digest"] as const;

export interface RunnerFeedPromptChange {
    /** Expiry explains the rewrite, but the changed prompt would have rewritten a live cache too. */
    promptAlsoChanged?: true;
}

export interface RunnerFeedStepDecision {
    classification: RunnerStepClassification & RunnerFeedPromptChange;
    /** Set when the feed's cause differs from the log guess or contradicted cache facts reject it. */
    disagreement?: { cause: string; astrocyteClass: RunnerRewriteClass; logClass: RunnerRewriteClass };
}

/**
 * Classify a feed step, preferring Astrocyte's cause over the log-timing guess
 * when the cause is known and both steps carry its facts. Otherwise this is
 * exactly `classifyRunnerStep`, so runners that send no facts are judged as before.
 */
export function classifyRunnerFeedStep(
    previous: RunnerMeterStep,
    current: RunnerMeterStep,
    decisions: readonly RunnerDecision[],
    facts: RunnerCacheFacts = {},
    feedCause?: string,
    warmTouch?: RunnerWarmTouch,
): RunnerFeedStepDecision {
    const decided = decideFeedStep(previous, current, decisions, facts, feedCause, warmTouch);
    const { classification } = decided;
    const before = previous.facts;
    const after = current.facts;
    if (classification.class === "expired" && before?.tools_digest !== undefined &&
        before.system_digest !== undefined && after?.tools_digest !== undefined && after.system_digest !== undefined) {
        const tools = before.tools_digest !== after.tools_digest;
        const system = before.system_digest !== after.system_digest;
        if (tools || system) {
            const digests = tools && system ? "tools and system digests" : tools ? "tools digest" : "system digest";
            classification.promptAlsoChanged = true;
            classification.evidence += `; ${digests} also changed, so this request would have rewritten the cache even if a keep-warm send had kept it alive`;
        }
    }
    return decided;
}

function decideFeedStep(
    previous: RunnerMeterStep,
    current: RunnerMeterStep,
    decisions: readonly RunnerDecision[],
    facts: RunnerCacheFacts,
    feedCause: string | undefined,
    warmTouch: RunnerWarmTouch | undefined,
): RunnerFeedStepDecision {
    const stepTiming = previousStepTiming(previous, current);
    const warm = warmTiming(previous, current, warmTouch);
    const liveWarm = warm && warm.idleMs <= warm.ttlMs ? warm : undefined;
    // The feed times already show a live cache. Do not infer expiry from
    // the longer gap between the two real steps in the log-timing guess.
    const logFacts = liveWarm ? { ...facts, cacheTtlMs: Infinity } : facts;
    const rejected = feedCause === "cache_expired" ? liveWarm : undefined;
    let cause = rejected ? causeAfterWarmRead(previous, current) : feedCause;
    // Astrocyte has called a rewrite unexplained while the facts on the two
    // steps showed an account change and a gap of a day and a half against a
    // one-hour cache lifetime. The facts are the evidence; when they name a
    // cause, it replaces the label.
    if (cause === "unexplained") {
        cause = causeShownByFacts(previous, current, warm ?? stepTiming) ?? cause;
    }
    const rejection = rejected && `cause=cache_expired (astrocyte) not accepted: a keep-warm send read ${rejected.touch.cache_read} tokens ${Math.round(rejected.idleMs / 60_000)} min before this request, inside its ${Math.round(rejected.ttlMs / 60_000)} min lifetime`;
    // An unfamiliar cause from a newer Astrocyte has no class here yet.
    const mapped = cause === undefined ? undefined : ASTROCYTE_CAUSE_CLASSES.get(cause);
    if (cause === undefined || !mapped || (!rejected && (!carriesCauseFacts(previous.facts) || !carriesCauseFacts(current.facts)))) {
        const classification = classifyRunnerStep(previous, current, decisions, logFacts);
        if (rejection && classification.class) {
            classification.evidence = `${rejection}; ${classification.evidence}`;
            return { classification, disagreement: { cause: "cache_expired", astrocyteClass: "expired", logClass: classification.class } };
        }
        return { classification };
    }
    const views = facts.viewAttribution ?? emptyRunnerViewAttribution();
    // The log-timing guess runs on a copy and is kept only for comparison: any
    // view it credited would no longer be available to explain a later rewrite.
    const guess = classifyRunnerStep(previous, current, decisions, {
        ...logFacts,
        viewAttribution: structuredClone(views),
    });
    // Count both requests on the real state too, as the guess did on its copy,
    // so a later rewrite still sees how many requests followed each acceptance.
    observeRunnerViewStep(views, decisions, previous.at);
    observeRunnerViewStep(views, decisions, current.at);
    if (guess.healthy || !guess.class) return { classification: guess };
    const before = previous.facts ?? {};
    const after = current.facts ?? {};
    // Astrocyte calls a rewrite unexplained when none of the facts it compares
    // changed, so the verdict only holds when both steps carry each of them. A
    // step can carry an account and nothing else: a runner may send the view
    // and digests only on requests that asked the module. Then a view or plan
    // change is invisible to Astrocyte, and the module log decides.
    // Without comparable timing facts, Astrocyte cannot see an idle-expired
    // cache, so a step after a day's silence would read as unexplained.
    if (
        cause === "unexplained" &&
        (UNEXPLAINED_NEEDS.some((key) => before[key] === undefined || after[key] === undefined) ||
            (!warm && !stepTiming))
    )
        return { classification: guess };
    const changed = (key: keyof RunnerStepFacts) => factChanged(before, after, key);
    // The facts that differ between the two steps, then supporting detail.
    const deciding: string[] = [];
    const detail: string[] = [];
    const classification: RunnerStepClassification = {
        healthy: false,
        class: mapped,
        ...(!rejected ? { cause } : {}),
        previousTotal: guess.previousTotal,
        rewrittenTokens: guess.rewrittenTokens,
        afterRestart: guess.afterRestart,
        previousStepAt: guess.previousStepAt,
        idleGapMs: guess.idleGapMs,
        evidence: "",
    };
    switch (cause) {
        case "account_or_model_changed":
            // Account refs are already one-way hashes; a prefix is enough to
            // tell several sessions that moved between the same accounts.
            if (changed("account_ref"))
                deciding.push(`account ${before.account_ref!.slice(0, 8)}→${after.account_ref!.slice(0, 8)}`);
            if (previous.model !== current.model) deciding.push(`model ${previous.model}→${current.model}`);
            break;
        case "cache_expired": {
            if (feedCause === "unexplained" && warm && (!stepTiming || stepTiming.idleMs <= stepTiming.ttlMs))
                deciding.push(`${warm.idleMs}ms from the keep-warm send's finish to this one's start exceeds its cache lifetime ${warm.ttlMs}ms`);
            else if (stepTiming)
                deciding.push(`${stepTiming.idleMs}ms from the previous request's finish to this one's start exceeds its cache lifetime ${stepTiming.ttlMs}ms`);
            // A rebuilt prompt carries every pending view, as in the log path.
            const applied = creditRunnerViewsOnExpiry(views, current.at);
            if (applied) detail.push(applied);
            break;
        }
        case "tools_or_system_changed":
            for (const [key, name] of [["tools_digest", "tools"], ["system_digest", "system"]] as const) {
                if (!changed(key)) continue;
                deciding.push(`${name} digest changed`);
                if (factChanged(rejected?.touch, after, key)) deciding.push(`the keep-warm send's ${name} digest also differs`);
            }
            break;
        case "view_changed": {
            if (changed("view_version")) deciding.push(`view ${before.view_version}→${after.view_version}`);
            if (after.view_version === undefined) break;
            const view = creditRunnerViewVersion(views, decisions, after.view_version, current.at);
            classification.viewVersion = after.view_version;
            if (view) {
                classification.viewAcceptedAt = view.at;
                detail.push(`view ${view.version} accepted at ${new Date(view.at).toISOString()}; ${view.line}`);
            } else detail.push(`no acceptance of view ${after.view_version} in the module log`);
            break;
        }
        case "signed_floor_moved":
            if (changed("signed_floor")) deciding.push(`signed floor ${before.signed_floor}→${after.signed_floor}`);
            break;
        case "unexplained":
            deciding.push(`no recorded change in account, model, tools, system, view or signed floor; no proven expiry${guess.afterRestart ? "; after a runner restart" : ""}`);
            break;
    }
    // Astrocyte compares with its own previous row, which can be a step this
    // watcher does not judge (no counts, or another provider).
    if (!deciding.length) deciding.push("no deciding fact changed since the previous metered step");
    classification.evidence = `${rejection ?? `cause=${cause} (astrocyte)`}; ${[...deciding, ...detail].join("; ")}`;
    return {
        classification,
        ...(rejected
            ? { disagreement: { cause: "cache_expired", astrocyteClass: "expired" as const, logClass: guess.class } }
            : guess.class !== mapped
            ? { disagreement: { cause, astrocyteClass: mapped, logClass: guess.class } }
            : {}),
    };
}
