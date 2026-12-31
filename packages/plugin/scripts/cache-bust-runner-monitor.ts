import { existsSync, readdirSync, readFileSync } from "node:fs";
import { join } from "node:path";
import { z } from "zod";
import {
    expectedRunnerCacheRead,
    extendRunnerRebuildChain,
    formatRunnerStepTiming,
    type RunnerClassification,
    type RunnerMeterStep,
    type RunnerViewRewrite,
} from "./cache-bust-runner-classification";
import { classifyRunnerFeedStep, type RunnerFeedPromptChange } from "./cache-bust-runner-cause";
import {
    formatRunnerCacheChain,
    newestRunnerWarmTouch,
    runnerCacheChainSchema,
    runnerFeedRow,
    runnerStepFacts,
    runnerStepFactsSchema,
    runnerUsageSkipReason,
    runnerWarmTouchSchema,
    type RunnerCacheChain,
    type RunnerFeedRow,
    type RunnerMeterSource,
    type RunnerWarmTouch,
} from "./cache-bust-runner-feed";
import { parseRunnerLogLine, type RunnerDecision } from "./cache-bust-runner-log";
import {
    advanceRunnerWave,
    attributeRunnerWave,
    emptyRunnerWaveState,
    observeRunnerWave,
    runnerWaveClosesAt,
    runnerWaveMembersText,
    runnerWaveProvenAccounts,
    runnerWaveStateSchema,
    runnerWaveTotals,
    type RunnerWaveState,
    type RunnerZeroReadWave,
} from "./cache-bust-runner-wave";
import {
    emptyRunnerViewAttribution,
    observeRunnerViewStep,
    pruneRunnerViews,
    RUNNER_VIEW_RETENTION_MS,
    syncRunnerViews,
    type RunnerViewAttributionState,
} from "./cache-bust-runner-views";

const HOUR = 3_600_000;
const MAX_DELAYED_WAKE_AGE_MS = 6 * HOUR;
const RETENTION = RUNNER_VIEW_RETENTION_MS;
export interface RunnerHeadFacts {
    harness: string;
    decisions: RunnerDecision[];
    lastLogAt?: number;
}
export type RunnerHeads = Map<string, RunnerHeadFacts>;

export function loadRunnerHeads(
    root: string,
    now: number,
    logPath?: string,
    clock = Date.now,
    deadline = Infinity,
): RunnerHeads {
    const directory = join(root, "magic-context/logs");
    const firstDate = new Date(now - 7 * 24 * HOUR).toISOString().slice(0, 10);
    const lastDate = new Date(now).toISOString().slice(0, 10);
    const files = logPath
        ? existsSync(logPath)
            ? [logPath]
            : []
        : !existsSync(directory)
          ? []
          : readdirSync(directory)
                .filter((name) => {
                    const date = /^magic-context\.(\d{4}-\d\d-\d\d)\.log$/.exec(name)?.[1];
                    return date && date >= firstDate && date <= lastDate;
                })
                .sort()
                .map((name) => join(directory, name));
    const facts = new Map<string, RunnerHeadFacts>();
    const heads = new Set<string>();
    for (const file of files) {
        if (clock() >= deadline) throw new Error("runner log scan exhausted its budget");
        for (const line of readFileSync(file, "utf8").split("\n")) {
            if (clock() >= deadline) throw new Error("runner log scan exhausted its budget");
            const record = parseRunnerLogLine(line);
            if (!record || record.at < now - 7 * 24 * HOUR || record.at > now) continue;
            const { session, at, decision: event } = record;
            const fact: RunnerHeadFacts = facts.get(session) ?? {
                harness: "unknown",
                decisions: [],
            };
            fact.lastLogAt = Math.max(fact.lastLogAt ?? 0, at);
            if (event) fact.decisions.push(event);
            if (event?.kind === "setup") {
                const setup = /^setup \(([^,]+), preset ([^,]+),/.exec(event.detail);
                if (setup?.[2] === "head") {
                    heads.add(session);
                    fact.harness = setup[1]!;
                }
            }
            facts.set(session, fact);
        }
    }
    return new Map(
        [...facts]
            .filter(([session]) => heads.has(session))
            .map(([session, fact]) => [
                session,
                { ...fact, decisions: fact.decisions.sort((a, b) => a.at - b.at) },
            ]),
    );
}

interface PendingRow {
    row: RunnerFeedRow;
    firstRun: number;
    previousFeedReadAtMs?: number;
}
export interface RunnerObservation extends RunnerClassification, RunnerFeedPromptChange {
    step: string;
    at: number;
    read: number;
    written: number;
    model: string;
    feedVerdict: string;
    cache_chain?: RunnerCacheChain;
    sameModel?: true;
}
interface HeadState {
    last?: RunnerMeterStep;
    warmTouch?: RunnerWarmTouch;
    rebuildChain?: RunnerViewRewrite[];
    viewAttribution?: RunnerViewAttributionState;
    seen: Record<string, { at: number; read: number; write: number; cursor: string }>;
    pending: Record<string, PendingRow>;
    summary: RunnerObservation[];
    updatedAt: number;
    lastFeedAt?: number;
}
interface RateSample {
    at: number;
    healthy: boolean;
    cold?: { session: string; idleMs: number };
}
interface RateState {
    buckets: Record<string, RateSample[]>;
    episode?: number;
    updatedAt: number;
}
export interface RunnerMonitorState {
    run: number;
    cursor?: string;
    lastFeedReadAtMs?: number;
    gaps: number;
    lastGapAt?: number;
    failures: number;
    blindSince?: number;
    blindNotified?: boolean;
    heads: Record<string, HeadState>;
    rates: Record<string, RateState>;
    plans: { session: string; at: number; observation: RunnerObservation; harness: string }[];
    unexplained: { session: string; at: number; harness: string }[];
    planEpisode?: number;
    sent: Record<string, number>;
    rebuilds: Record<string, { session: string; harness: string; rewrites: RunnerViewRewrite[] }>;
    wave: RunnerWaveState;
}
export const emptyRunnerState = (): RunnerMonitorState => ({
    run: 0,
    gaps: 0,
    failures: 0,
    heads: {},
    rates: {},
    plans: [],
    unexplained: [],
    sent: {},
    rebuilds: {},
    wave: emptyRunnerWaveState(),
});
const nonnegative = z.number().finite().nonnegative();
const meterStepSchema = z.object({
    at: nonnegative,
    model: z.string(),
    read: nonnegative,
    write: nonnegative,
    prompt: nonnegative.optional(),
    output: nonnegative.optional(),
    cache_chain: runnerCacheChainSchema.optional(),
    facts: runnerStepFactsSchema.optional(),
});
const observationSchema = z.object({
    healthy: z.boolean(),
    class: z
        .enum([
            "scope_changed",
            "view",
            "double_rebuild",
            "plan_changed",
            "provider_forgot",
            "expired",
            "zero_read_wave",
            "unexplained",
        ])
        .optional(),
    rewrittenTokens: nonnegative,
    previousTotal: nonnegative,
    evidence: z.string(),
    afterRestart: z.boolean(),
    previousStepAt: nonnegative.optional(),
    idleGapMs: nonnegative.optional(),
    viewVersion: nonnegative.optional(),
    viewAcceptedAt: nonnegative.optional(),
    zeroReadWaveStartedAt: nonnegative.optional(),
    cause: z.string().optional(),
    promptAlsoChanged: z.literal(true).optional(),
    step: z.string(),
    at: nonnegative,
    read: nonnegative,
    written: nonnegative,
    model: z.string(),
    feedVerdict: z.string(),
    cache_chain: runnerCacheChainSchema.optional(),
    sameModel: z.literal(true).optional(),
});
const viewRewriteSchema = z.object({
    at: nonnegative,
    viewVersion: nonnegative,
    viewAcceptedAt: nonnegative,
    written: nonnegative,
    idleGapMs: nonnegative.optional(),
    cache_chain: runnerCacheChainSchema.optional(),
    sameModel: z.literal(true).optional(),
});
const monitorSchema = z.object({
    run: nonnegative,
    cursor: z.string().optional(),
    lastFeedReadAtMs: nonnegative.optional(),
    gaps: nonnegative,
    lastGapAt: nonnegative.optional(),
    failures: nonnegative,
    blindSince: nonnegative.optional(),
    blindNotified: z.boolean().optional(),
    heads: z.record(
        z.string(),
        z.object({
            last: meterStepSchema.optional(),
            warmTouch: runnerWarmTouchSchema.optional(),
            rebuildChain: z.array(viewRewriteSchema).optional(),
            viewAttribution: z.object({
                views: z.array(z.object({
                    at: nonnegative,
                    version: nonnegative,
                    line: z.string(),
                    credited: z.boolean(),
                    withdrawnAt: nonnegative.optional(),
                })),
                steps: z.array(nonnegative),
            }).optional(),
            seen: z
                .record(
                    z.string(),
                    z.object({
                        at: nonnegative,
                        read: nonnegative,
                        write: nonnegative,
                        cursor: z.string(),
                    }),
                )
                .default({}),
            pending: z.record(z.string(), z.object({
                row: runnerFeedRow,
                firstRun: nonnegative,
                previousFeedReadAtMs: nonnegative.optional(),
            })),
            summary: z.array(observationSchema),
            updatedAt: nonnegative,
            lastFeedAt: nonnegative.optional(),
        }),
    ),
    rates: z.record(
        z.string(),
        z.object({
            buckets: z.record(
                z.string(),
                z.array(z.object({
                    at: nonnegative,
                    healthy: z.boolean(),
                    cold: z.object({ session: z.string(), idleMs: nonnegative }).optional(),
                })),
            ),
            episode: nonnegative.optional(),
            updatedAt: nonnegative,
        }),
    ),
    plans: z.array(
        z.object({
            session: z.string(),
            at: nonnegative,
            observation: observationSchema,
            harness: z.string(),
        }),
    ),
    planEpisode: nonnegative.optional(),
    unexplained: z
        .array(z.object({ session: z.string(), at: nonnegative, harness: z.string() }))
        .default([]),
    sent: z.record(z.string(), nonnegative),
    rebuilds: z.record(z.string(), z.object({
        session: z.string(),
        harness: z.string(),
        rewrites: z.array(viewRewriteSchema),
    })).default({}),
    wave: runnerWaveStateSchema.default(emptyRunnerWaveState),
});
export function parseRunnerMonitorState(value: unknown): RunnerMonitorState {
    return monitorSchema.parse(value);
}
export interface RunnerAlert {
    id: string;
    session: string;
    at: number;
    class: string;
    rewrittenTokens: number;
    detail: string;
    analyzer: string;
    urgency: "normal" | "high";
}
export interface RunnerRunSummary {
    judged: number;
    lag_ms: number | null;
    not_metered: number;
    skipped: number;
    bounded: boolean;
    gaps: number;
    failure?: string;
    heads_without_meter: { harness: string; session: string }[];
    late_revisions: number;
    late_token_revisions: number;
    malformed_cache_chain?: number;
}

export function runnerFeedLagMs(state: RunnerMonitorState, now: number): number | null {
    return state.lastFeedReadAtMs === undefined ? null : Math.max(0, now - state.lastFeedReadAtMs);
}

export function headsWithoutMeter(
    state: RunnerMonitorState,
    heads: RunnerHeads,
    now: number,
): RunnerRunSummary["heads_without_meter"] {
    return [...heads]
        .filter(
            ([session, facts]) =>
                (facts.lastLogAt ?? -Infinity) >= now - 24 * HOUR &&
                !Object.entries(state.heads).some(
                    ([key, head]) =>
                        JSON.parse(key)[1] === session &&
                        (head.lastFeedAt ?? -Infinity) >= now - 24 * HOUR,
                ),
        )
        .map(([session, facts]) => ({ harness: facts.harness, session }));
}

const quote = (value: string): string => `'${value.replace(/'/g, `'"'"'`)}'`;
function alertFor(
    row: RunnerFeedRow,
    observation: Omit<RunnerObservation, "class"> & { class?: RunnerObservation["class"] | "history_changed" },
    harness: string,
    root: string,
    sameModel: boolean,
): RunnerAlert {
    const analyzer = `bun packages/plugin/scripts/analyze-cache-busts.ts --session ${quote(row.session)} --source astrocyte --runner-data-dir ${quote(root)} --since ${quote(new Date(row.occurred_at_ms - 60_000).toISOString())}`;
    return {
        id: `runner-step:${row.harness}:${row.step_ref}`,
        session: row.session,
        at: observation.at,
        class: observation.class!,
        rewrittenTokens: observation.rewrittenTokens,
        analyzer,
        urgency: "high",
        detail: `session=${row.session}; harness=${row.harness}; runner=${harness}; model=${row.model}; UTC=${new Date(observation.at).toISOString()}; read=${observation.read}; written=${observation.written}; previous_total=${observation.previousTotal}; class=${observation.class}; ${formatRunnerStepTiming(observation)}; ${observation.evidence}${formatRunnerCacheChain(row.cache_chain, sameModel)}`,
    };
}

function chainSilence(step: RunnerMeterStep, previous: RunnerMeterStep) {
    const chain = step.cache_chain;
    if (!chain) return undefined;
    const expectedRead = expectedRunnerCacheRead(previous);
    const shortfall = expectedRead - step.read;
    if (chain.continued) {
        if (previous.output !== undefined && shortfall > 0 && shortfall <= previous.output)
            return { chain_rule: 2, expected_read: expectedRead, shortfall, previous_output: previous.output };
    } else if (step.read > 0 && (chain.reason === "first" || chain.reason === "expired" || chain.reason === "rejected")) {
        return { chain_rule: 3, expected_read: expectedRead, shortfall };
    }
    return undefined;
}

export async function scanRunnerFeed(args: {
    state: RunnerMonitorState;
    source: RunnerMeterSource;
    heads: RunnerHeads;
    root: string;
    now: number;
    clock: () => number;
    deadline: number;
    wakeAge: number;
    emit: (alert: RunnerAlert) => Promise<void>;
    log?: (line: string) => void;
}): Promise<RunnerRunSummary> {
    const { state, source, heads, now, clock, deadline } = args;
    const summary: RunnerRunSummary = {
        judged: 0,
        lag_ms: null,
        not_metered: 0,
        skipped: 0,
        bounded: false,
        gaps: 0,
        heads_without_meter: [],
        late_revisions: 0,
        late_token_revisions: 0,
    };
    const previousFeedReadAtMs = state.lastFeedReadAtMs;
    state.run++;
    let drained = false;
    while (clock() < deadline) {
        let page;
        try {
            page = await source.read(state.cursor, Math.max(1, Math.min(2000, deadline - clock())));
        } catch (error) {
            // `invalid_request` with a cursor means the same: an older Astrocyte
            // refuses one that is ahead of its ledger, after a restored backup or
            // an undone update.
            if (
                ["cursor_expired", "invalid_request"].includes(
                    (error as { code?: string }).code ?? "",
                ) &&
                state.cursor !== undefined
            ) {
                delete state.cursor;
                state.gaps++;
                state.lastGapAt = now;
                summary.gaps++;
                // The missing interval cannot supply a trustworthy predecessor.
                for (const head of Object.values(state.heads)) {
                    delete head.last;
                    delete head.warmTouch;
                    delete head.rebuildChain;
                    head.pending = {};
                }
                continue;
            }
            throw error;
        }
        if (page.malformed_cache_chain)
            summary.malformed_cache_chain = (summary.malformed_cache_chain ?? 0) + page.malformed_cache_chain;
        for (const row of page.rows) {
            if (!heads.has(row.session)) continue;
            const key = JSON.stringify([row.harness, row.session]);
            const head = (state.heads[key] ??= {
                pending: {},
                seen: {},
                summary: [],
                updatedAt: now,
            });
            head.updatedAt = now;
            head.lastFeedAt = Math.max(head.lastFeedAt ?? 0, row.occurred_at_ms);
            const id = JSON.stringify([row.harness, row.step_ref]);
            const seen = head.seen[id];
            if (seen !== undefined) {
                // One complete run is the stabilization period. Revisions after
                // judgment are observable, but cannot retroactively send wakes.
                if (seen.cursor !== row.cursor) {
                    summary.late_revisions++;
                    if (seen.read !== row.cache_read || seen.write !== row.cache_write)
                        summary.late_token_revisions++;
                }
                continue;
            }
            if (head.last && row.occurred_at_ms <= head.last.at) continue;
            const prior = head.pending[id];
            // Astrocyte later replaces a step's runner row with the row it records
            // from the harness's file, and file rows never carry `cache_chain`
            // (the fact lives only in the 24-hour feed). Keep the chain fact the
            // runner row reported so the replacement doesn't erase it.
            const carried = row.cache_chain === undefined && prior?.row.cache_chain !== undefined
                ? { ...row, cache_chain: prior.row.cache_chain }
                : row;
            // Judgment waits for another run. Keep the checkpoint from before
            // the first read so draining or revising the row cannot re-age it.
            head.pending[id] = {
                row: carried,
                firstRun: prior?.firstRun ?? state.run,
                previousFeedReadAtMs: prior ? prior.previousFeedReadAtMs : previousFeedReadAtMs,
            };
        }
        if (page.next !== null && page.next === state.cursor)
            throw new Error("usage feed cursor did not advance");
        state.cursor = page.next ?? page.through;
        if (page.next === null) {
            state.lastFeedReadAtMs = clock();
            drained = true;
            break;
        }
    }
    summary.heads_without_meter = headsWithoutMeter(state, heads, now);
    if (!drained) {
        summary.bounded = true;
        summary.lag_ms = runnerFeedLagMs(state, clock());
        return summary;
    }
    let settlingWaveAt = Infinity;
    let newestJudgedAtMs = -Infinity;
    const ready = Object.entries(state.heads)
        .flatMap(([key, head]) => {
            const ordered = Object.entries(head.pending).sort(
                (a, b) => a[1].row.occurred_at_ms - b[1].row.occurred_at_ms,
            );
            const barrier = ordered.findIndex(([, pending]) => pending.firstRun >= state.run);
            if (barrier >= 0) for (const [, { row }] of ordered.slice(barrier)) {
                if (!row.warm_up && heads.has(row.session) && row.provider === "anthropic" && row.model && row.prompt &&
                    row.cache_read === 0 && (row.cache_write ?? 0) >= 20_000 && !runnerUsageSkipReason(row)) {
                    settlingWaveAt = Math.min(settlingWaveAt, row.occurred_at_ms);
                    break;
                }
            }
            return ordered
                .slice(0, barrier < 0 ? ordered.length : barrier)
                .map(([id, pending]) => ({ key, id, head, row: pending.row }));
        })
        .sort((a, b) => a.row.occurred_at_ms - b.row.occurred_at_ms);
    const rebuildAlerts = new Map<string, RunnerAlert>();
    const closeWave = async (wave: RunnerZeroReadWave, at: number, supersededBy?: number): Promise<void> => {
        const totals = runnerWaveTotals(wave);
        args.log?.(JSON.stringify({
            kind: "runner_zero_read_wave_closed", startedAt: wave.startedAt, at,
            ...(supersededBy === undefined ? {} : { supersededBy }), ...totals,
        }));
        if (state.sent[`runner-zero-read-wave:${wave.startedAt}`] === undefined ||
            totals.sessions <= wave.summarizedMembers) return;
        const member = wave.members.at(-1)!;
        const withChain = wave.members.filter((member) => member.cache_chain);
        await args.emit({
            id: `runner-zero-read-wave-closed:${wave.startedAt}`, session: member.session,
            at, class: "zero_read_wave", rewrittenTokens: totals.written, urgency: "normal", analyzer: "",
            detail: `The zero_read_wave that began at ${new Date(wave.startedAt).toISOString()} closed. Final totals: ${totals.sessions} sessions, ${totals.written} tokens written.${withChain.length ? ` ${runnerWaveMembersText(withChain)}` : ""}`,
        });
    };
    const advanceWave = async (at: number): Promise<void> => {
        const closed = advanceRunnerWave(state.wave, at);
        if (closed) await closeWave(closed, runnerWaveClosesAt(closed));
    };
    for (const { id, head, row } of ready) {
        if (clock() >= deadline) {
            summary.bounded = true;
            break;
        }
        const facts = heads.get(row.session);
        if (!facts || row.occurred_at_ms > now) continue;
        // Partial usage is not evidence about the cache, even on a keep-warm send.
        if (runnerUsageSkipReason(row)) {
            delete head.pending[id];
            summary.skipped++;
            continue;
        }
        // A row still stabilizing can extend the wave past its current deadline.
        // Don't judge later rows against a closed wave before that row is ready.
        if (state.wave.open) {
            const closesAt = runnerWaveClosesAt(state.wave.open);
            if (settlingWaveAt < closesAt && row.occurred_at_ms >= closesAt) break;
        }
        if (row.warm_up) {
            head.warmTouch = newestRunnerWarmTouch(row, head.last?.model, head.warmTouch);
            delete head.pending[id];
            continue;
        }
        if (!row.prompt || row.provider !== "anthropic" ||
            row.cache_read === undefined || row.cache_write === undefined || !row.model) {
            delete head.pending[id];
            if (row.prompt && row.provider !== "anthropic") summary.not_metered++;
            else summary.skipped++;
            continue;
        }
        const stepFacts = runnerStepFacts(row);
        const chain = row.cache_chain;
        const chainEvidence = chain ? { cache_chain: chain } : {};
        const step: RunnerMeterStep = {
            at: row.occurred_at_ms,
            model: row.model,
            read: row.cache_read,
            write: row.cache_write,
            prompt: row.prompt,
            ...(row.output === undefined ? {} : { output: row.output }),
            ...chainEvidence,
            ...(stepFacts ? { facts: stepFacts } : {}),
        };
        const previous = head.last;
        // Sending a closing summary saves the state file. Leave this step pending
        // so a restart can still judge it if the process stops during delivery.
        if (previous && step.at > previous.at) await advanceWave(step.at);
        const readAfterMs = head.pending[id]?.previousFeedReadAtMs;
        delete head.pending[id];
        if (previous && step.at <= previous.at) continue;
        const warmTouch = head.warmTouch;
        delete head.warmTouch;
        head.last = step;
        head.seen[id] = { at: step.at, read: step.read, write: step.write, cursor: row.cursor };
        const viewAttribution = head.viewAttribution ??= emptyRunnerViewAttribution();
        observeRunnerViewStep(viewAttribution, facts.decisions, step.at);
        const historyChanged = chain?.continued === false && chain.reason === "history_changed";
        if (!previous) {
            if (historyChanged) args.log?.(JSON.stringify({
                kind: "cache_bust_sentinel_observation", session_id: row.session, harness: row.harness,
                step: row.step_ref, at: new Date(step.at).toISOString(), cache_write: step.write,
                chain_rule: 4, reason: "no_previous_metered_step", ...chainEvidence,
            }));
            continue;
        }
        const ageMs = now - step.at;
        const fresh = ageMs <= args.wakeAge ||
            (readAfterMs !== undefined && step.at > readAfterMs && ageMs <= MAX_DELAYED_WAKE_AGE_MS);
        const emit = async (event: RunnerAlert): Promise<boolean> => {
            if (!fresh || state.sent[event.id]) return false;
            state.sent[event.id] = step.at;
            await args.emit(event);
            return true;
        };
        const decided = classifyRunnerFeedStep(previous, step, facts.decisions, { viewAttribution }, row.cause, warmTouch);
        const classified: RunnerClassification & RunnerFeedPromptChange = decided.classification;
        // Use the step's own classification before a zero-read wave can explain it.
        const unexplainedHistoryChange = historyChanged && classified.class === "unexplained";
        // Record when the timing guess differs or a warm read disproves expiry.
        if (decided.disagreement) args.log?.(JSON.stringify({
            kind: "runner_cause_disagreement", session: row.session, step: row.step_ref,
            harness: row.harness, at: step.at, ...decided.disagreement, ...chainEvidence,
        }));
        const waveResult = observeRunnerWave(state.wave, { session: row.session, harness: row.harness }, previous, step, classified);
        if (waveResult.member) {
            attributeRunnerWave(classified, state.wave.open!.startedAt, waveResult.member);
        }
        if (waveResult.opened) {
            args.log?.(JSON.stringify({ kind: "runner_zero_read_wave_opened", startedAt: waveResult.opened.startedAt, members: waveResult.opened.members, ...runnerWaveTotals(waveResult.opened) }));
            // Attribute earlier members' saved summary rows to the opened wave as well.
            for (const member of waveResult.opened.members) {
                const priorHead = state.heads[JSON.stringify([member.harness, member.session])];
                const prior = priorHead?.summary.find((item) => item.at === member.at);
                if (prior) attributeRunnerWave(prior, waveResult.opened.startedAt, member);
                args.log?.(JSON.stringify({ kind: "runner_zero_read_wave_member", startedAt: waveResult.opened.startedAt, ...member }));
            }
        } else if (waveResult.member) args.log?.(JSON.stringify({ kind: "runner_zero_read_wave_member", startedAt: state.wave.open!.startedAt, ...waveResult.member }));
        const sameModel = previous.model === step.model;
        const observation: RunnerObservation = {
            ...classified,
            step: row.step_ref,
            at: step.at,
            read: step.read,
            written: step.write,
            model: step.model,
            feedVerdict: row.verdict,
            ...chainEvidence,
            ...(chain?.continued === false && chain.reason === "request_changed" && sameModel ? { sameModel: true as const } : {}),
        };
        summary.judged++;
        newestJudgedAtMs = Math.max(newestJudgedAtMs, step.at);
        if (fresh) head.summary.push(observation);
        const alert = alertFor(row, observation, facts.harness, args.root, sameModel);
        if (state.wave.open && !waveResult.member && classified.class === "unexplained" && step.read === 0)
            alert.detail += `; a zero_read_wave is open since ${new Date(state.wave.open.startedAt).toISOString()}, but this rewrite is not covered`;
        if (classified.class === "view") {
            const chain = extendRunnerRebuildChain(head.rebuildChain ?? [], step, classified, previous);
            head.rebuildChain = chain;
            if (chain.length >= 2) {
                observation.class = "double_rebuild";
                const first = chain[0]!;
                const findingId = `runner-double-rebuild:${row.harness}:${row.session}:${first.at}:${first.viewVersion}`;
                const prior = state.rebuilds[findingId];
                state.rebuilds[findingId] = { session: row.session, harness: row.harness, rewrites: chain };
                if (state.sent[findingId] !== undefined) {
                    state.sent[findingId] = step.at;
                    if (chain.length > (prior?.rewrites.length ?? 0)) args.log?.(JSON.stringify({
                        kind: "runner_double_rebuild_extended", id: findingId,
                        session: row.session, rewrite: chain.at(-1),
                    }));
                } else if (fresh) {
                    rebuildAlerts.set(findingId, {
                        ...alert, id: findingId, class: "double_rebuild",
                        rewrittenTokens: chain.reduce((sum, rewrite) => sum + rewrite.written, 0),
                        detail: `session=${row.session}; harness=${row.harness}; runner=${facts.harness}; model=${row.model}; class=double_rebuild; session took ${chain.length} view rewrites in a row: ${chain.map((rewrite) => `${new Date(rewrite.at).toISOString()} view ${rewrite.viewVersion} wrote ${rewrite.written} tokens${formatRunnerCacheChain(rewrite.cache_chain, rewrite.sameModel)}`).join("; ")}; idle before first rewrite=${first.idleGapMs === undefined ? "unknown" : `${first.idleGapMs / 1000} seconds`}`,
                    });
                }
            }
        }
        if (classified.class === "unexplained" && fresh) {
            state.unexplained = state.unexplained.filter(
                (recent) => recent.at >= step.at - 600_000 && recent.session !== row.session,
            );
            const others = state.unexplained.filter(
                (recent) => recent.at < step.at && heads.has(recent.session),
            );
            alert.detail += `; also_unexplained_last_10m=${others.length}${others.length ? `: ${others.map((recent) => `${recent.harness}/${recent.session}`).join(", ")}` : ""}`;
            state.unexplained.push({ session: row.session, at: step.at, harness: row.harness });
        }
        if (waveResult.opened) {
            const wave = waveResult.opened;
            const seconds = Math.round((wave.members[1]!.at - wave.startedAt) / 1000);
            const accounts = runnerWaveProvenAccounts(wave.members);
            const proof = accounts
                ? `The account change is proven by the runner's account facts: every member's account changed (${accounts}).`
                : "An account change is not proven for every session. A local retry can use another login without changing the recorded account. A tool or system change for many sessions looks the same from here.";
            await emit({
                ...alert, id: `runner-zero-read-wave:${wave.startedAt}`, class: "zero_read_wave",
                rewrittenTokens: runnerWaveTotals(wave).written,
                detail: `A zero_read_wave began at ${new Date(wave.startedAt).toISOString()}. Two sessions lost their whole cache within ${seconds} seconds of each other. Members so far: ${runnerWaveMembersText(wave.members)}. This is what an account that stopped being given looks like: a limit, a hold or a lost sign-in. ${proof} Ask the runner's owner which account stopped being given at about ${new Date(wave.startedAt).toISOString()}.`,
            });
            if (waveResult.superseded) await closeWave(waveResult.superseded, step.at, wave.startedAt);
        }
        // Chain facts refine the step's own alert, not the classifications that
        // feed wave membership, view accounting or the rate and plan notices.
        if (unexplainedHistoryChange) {
            await emit(alertFor(row, {
                ...observation, class: "history_changed",
                evidence: `The history before the newest messages was rewritten (${observation.rewrittenTokens} tokens).`,
            }, facts.harness, args.root, sameModel));
        } else if (classified.class === "unexplained" && classified.rewrittenTokens >= 20_000 && fresh && !state.sent[alert.id]) {
            const silence = chainSilence(step, previous);
            if (silence) args.log?.(JSON.stringify({
                kind: "cache_bust_sentinel_observation", session_id: row.session, harness: row.harness,
                step: row.step_ref, at: new Date(step.at).toISOString(), cache_read: step.read, previous_total: classified.previousTotal,
                rewritten_tokens: classified.rewrittenTokens, ...chainEvidence, ...silence,
            }));
            else await emit(alert);
        }
        // A runner holds a changed tool list back until a new view rewrites the
        // cache anyway. Such a step cost nothing extra, so it doesn't count
        // towards many chats losing their cache to one change.
        const viewBefore = previous.facts?.view_version;
        const viewAfter = step.facts?.view_version;
        const withNewView = viewBefore !== undefined && viewAfter !== undefined && viewBefore !== viewAfter;
        if (classified.class === "plan_changed" && fresh && !withNewView) {
            state.plans = state.plans.filter((plan) => plan.at >= step.at - 600_000);
            if (!state.plans.length) delete state.planEpisode;
            state.plans.push({
                session: row.session,
                at: step.at,
                observation,
                harness: row.harness,
            });
            if (
                new Set(state.plans.map((plan) => plan.session)).size >= 3 &&
                state.planEpisode === undefined
            ) {
                state.planEpisode = step.at;
                await emit({
                    ...alert,
                    id: `runner-plan:${step.at}`,
                    urgency: "normal",
                    detail: `${alert.detail}; simultaneous plan changes: ${state.plans.map((plan) => `${plan.harness}/${plan.session}${plan.observation === observation ? "" : formatRunnerCacheChain(plan.observation.cache_chain, plan.observation.sameModel)}`).join(", ")}`,
                });
            }
        }
        const idle = step.at - previous.at;
        // A rewrite with another cause (even a prompt change alongside expiry)
        // would have happened with a live cache, so it tells us nothing about warming.
        if (idle > HOUR && idle < 20 * HOUR &&
            (classified.healthy || (classified.class === "expired" && !classified.promptAlsoChanged))) {
            const key = JSON.stringify([source.id, row.harness, row.provider]);
            const rate = (state.rates[key] ??= { buckets: {}, updatedAt: now });
            rate.updatedAt = now;
            (rate.buckets[String(Math.floor(step.at / HOUR))] ??= []).push({
                at: step.at,
                healthy: classified.healthy,
                ...(!classified.healthy ? { cold: { session: row.session, idleMs: idle } } : {}),
            });
            const samples = Object.values(rate.buckets).flat();
            const current = samples.filter(
                (sample) => sample.at > step.at - 3 * HOUR && sample.at <= step.at,
            );
            const baseline = samples.filter(
                (sample) => sample.at > step.at - 27 * HOUR && sample.at <= step.at - 3 * HOUR,
            );
            const share = (items: RateSample[]): number =>
                items.filter((sample) => sample.healthy).length / items.length;
            if (fresh && current.length >= 8 && share(current) > 0.8) delete rate.episode;
            if (
                rate.episode === undefined &&
                current.length >= 8 &&
                share(current) < 0.5 &&
                baseline.length >= 8 &&
                share(baseline) >= 0.8
            ) {
                const cold = current.flatMap((sample) => sample.cold ? [{ at: sample.at, ...sample.cold }] : [])
                    .sort((a, b) => b.at - a.at).slice(0, 8)
                    .map(({ session, idleMs }) => `${session} ${(idleMs / 60_000).toFixed(1)} min`);
                const emitted = await emit({
                    ...alert,
                    id: `runner-rate:${key}:${step.at}`,
                    class: "rate_break",
                    detail: `${alert.detail}; rate_break source=${source.id} harness=${row.harness} provider=${row.provider}; 3h warm=${current.filter((sample) => sample.healthy).length}/${current.length}; previous 24h warm=${baseline.filter((sample) => sample.healthy).length}/${baseline.length}; cold returns (3h): ${cold.join(", ") || "unavailable"}`,
                });
                if (emitted) rate.episode = step.at;
            }
        }
    }
    // Coalesce a chain seen in this scan before sending. Later extensions keep
    // the saved finding up to date, but must not send another wake.
    for (const alert of rebuildAlerts.values()) {
        if (state.sent[alert.id] !== undefined) continue;
        state.sent[alert.id] = alert.at;
        await args.emit(alert);
    }
    if (!summary.bounded) await advanceWave(Math.min(now, settlingWaveAt));
    // A view can be accepted several scans before the next metered row. Save
    // the acceptance in this monitor's state now: the module log it was read
    // from can rotate before that row arrives, and the row's rewrite would then
    // have no recorded cause.
    for (const [key, head] of Object.entries(state.heads)) {
        const facts = heads.get(JSON.parse(key)[1]);
        if (facts) syncRunnerViews(head.viewAttribution ??= emptyRunnerViewAttribution(), facts.decisions, now);
    }
    pruneRunnerState(state, now);
    summary.lag_ms = summary.judged > 0
        ? Math.max(0, clock() - newestJudgedAtMs)
        : runnerFeedLagMs(state, clock());
    return summary;
}

export function pruneRunnerState(state: RunnerMonitorState, now: number): void {
    for (const [key, head] of Object.entries(state.heads)) {
        if (head.updatedAt < now - 7 * 24 * HOUR) {
            delete state.heads[key];
            continue;
        }
        head.summary = head.summary.filter((row) => row.at >= now - RETENTION);
        if (head.viewAttribution) pruneRunnerViews(head.viewAttribution, now);
        if ((head.rebuildChain?.at(-1)?.at ?? Infinity) < now - RETENTION)
            delete head.rebuildChain;
        for (const [id, seen] of Object.entries(head.seen))
            if (seen.at < now - RETENTION) delete head.seen[id];
        for (const [id, pending] of Object.entries(head.pending))
            if (pending.row.occurred_at_ms < now - RETENTION) delete head.pending[id];
    }
    for (const [key, rate] of Object.entries(state.rates)) {
        if (rate.updatedAt < now - RETENTION) {
            delete state.rates[key];
            continue;
        }
        for (const hour of Object.keys(rate.buckets))
            if (Number(hour) * HOUR < now - RETENTION) delete rate.buckets[hour];
    }
    state.plans = state.plans.filter((plan) => plan.at >= now - 600_000);
    state.unexplained = state.unexplained.filter((recent) => recent.at >= now - 600_000);
    if (!state.plans.length) delete state.planEpisode;
    for (const [id, at] of Object.entries(state.sent))
        if (at < now - RETENTION) delete state.sent[id];
    for (const [id, finding] of Object.entries(state.rebuilds))
        if ((finding.rewrites.at(-1)?.at ?? 0) < now - RETENTION) delete state.rebuilds[id];
}
