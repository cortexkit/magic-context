import { z } from "zod";
import type { ManagedCallOptions } from "@cortexkit/subc-client";
import { providerResponseFailed } from "../src/shared/provider-response-completion";

const count = z.number().int().nonnegative().optional();
// Runners that report cache facts put them on each step, and Astrocyte compares
// them with the session's previous row to name a rewrite's `cause`. Every one
// is optional: rows from runners that send no facts, and every row Astrocyte
// recorded before runners sent them, carry none.
const stepFactMembers = {
    account_ref: z.string().optional(),
    started_at_ms: count,
    finished_at_ms: count,
    cache_ttl_ms: count,
    view_version: count,
    tools_digest: z.string().optional(),
    system_digest: z.string().optional(),
    signed_floor: z.string().optional(),
};
/** The facts a step keeps so the next step's rewrite can be compared with it. */
export const runnerStepFactsSchema = z.object(stepFactMembers);
export type RunnerStepFacts = z.infer<typeof runnerStepFactsSchema>;
const STEP_FACT_KEYS = Object.keys(stepFactMembers) as (keyof RunnerStepFacts)[];

export const runnerCacheChainSchema = z.union([
    z.strictObject({ continued: z.literal(true) }),
    z.strictObject({ continued: z.literal(false), reason: z.string().optional() }),
]);
export type RunnerCacheChain = z.infer<typeof runnerCacheChainSchema>;
const estimatedCountersSchema = z.array(z.string());

export function formatRunnerCacheChain(chain?: RunnerCacheChain, sameModel = false): string {
    if (!chain) return "";
    const fixedFields = !chain.continued && chain.reason === "request_changed" && sameModel
        ? "; the request's fixed fields changed" : "";
    return `; cache_chain=${JSON.stringify(chain)}${fixedFields}`;
}

const wireRow = z
    .object({
        cursor: z.string(),
        harness: z.string(),
        source: z.string(),
        step_ref: z.string(),
        session: z.string(),
        occurred_at_ms: z.number().int().nonnegative(),
        verdict: z.string(),
        finish: z.string().optional().catch(undefined),
        provider: z.string().optional(),
        model: z.string().optional(),
        input: count,
        cache_read: count,
        cache_write: count,
        output: count,
        prompt: count,
        ...stepFactMembers,
        warm_up: z.boolean().optional(),
        // Astrocyte's explanation of a rewrite. The set of values is open, so
        // an unfamiliar one is kept as received rather than refusing the page.
        cause: z.string().optional(),
        cache_chain: z.unknown().optional(),
        estimated: z.unknown().optional(),
    })
    .strip();

// A malformed optional fact must not make the rest of the step unreadable.
function parseRow({ cache_chain, estimated, ...rest }: z.infer<typeof wireRow>): {
    row: Omit<z.infer<typeof wireRow>, "cache_chain" | "estimated"> & {
        cache_chain?: RunnerCacheChain;
        estimated?: string[];
    };
    malformed: boolean;
} {
    const estimates = estimated === undefined ? undefined : estimatedCountersSchema.safeParse(estimated);
    const row = estimates?.success ? { ...rest, estimated: estimates.data } : rest;
    if (cache_chain === undefined) return { row, malformed: false };
    const parsed = runnerCacheChainSchema.safeParse(cache_chain);
    return parsed.success
        ? { row: { ...row, cache_chain: parsed.data }, malformed: false }
        : { row, malformed: true };
}

export const runnerFeedRow = wireRow.transform((row) => parseRow(row).row);
export type RunnerFeedRow = z.infer<typeof runnerFeedRow>;

export function runnerUsageSkipReason(row: RunnerFeedRow): string | undefined {
    if (row.estimated?.length) return `not judged (estimated counters: ${JSON.stringify(row.estimated)})`;
    if (providerResponseFailed(row)) return `not judged (stopped: ${row.finish})`;
    return undefined;
}

export const runnerWarmTouchSchema = z.object({
    finished_at_ms: z.number().int().nonnegative(),
    cache_read: z.number().int().positive(),
    cache_ttl_ms: stepFactMembers.cache_ttl_ms,
    tools_digest: stepFactMembers.tools_digest,
    system_digest: stepFactMembers.system_digest,
});
export type RunnerWarmTouch = z.infer<typeof runnerWarmTouchSchema>;

/**
 * The newest keep-warm send of a session that read its cache. Such a send
 * restarts the cache's lifetime, so expiry is judged from it. It is never a
 * step: how many tokens the next real request should find cached is known
 * only from the previous real request (its read plus its write), and a warm
 * send's own counts say nothing about that.
 */
export function newestRunnerWarmTouch(
    row: RunnerFeedRow,
    previousModel: string | undefined,
    touch: RunnerWarmTouch | undefined,
): RunnerWarmTouch | undefined {
    if (row.provider !== "anthropic" || !previousModel || row.model !== previousModel ||
        !row.cache_read || row.finished_at_ms === undefined ||
        (touch && touch.finished_at_ms >= row.finished_at_ms)) return touch;
    return {
        finished_at_ms: row.finished_at_ms,
        cache_read: row.cache_read,
        cache_ttl_ms: row.cache_ttl_ms,
        tools_digest: row.tools_digest,
        system_digest: row.system_digest,
    };
}

/** A row's cache facts, or undefined when it carries none. */
export function runnerStepFacts(row: RunnerFeedRow): RunnerStepFacts | undefined {
    const facts: Record<string, unknown> = {};
    for (const key of STEP_FACT_KEYS) if (row[key] !== undefined) facts[key] = row[key];
    return Object.keys(facts).length ? (facts as RunnerStepFacts) : undefined;
}
const pageSchema = z.object({
    rows: z.array(wireRow),
    next: z.string().nullish(),
    through: z.string(),
});
export type RunnerFeedPage = {
    rows: RunnerFeedRow[]; next: string | null; through: string; malformed_cache_chain?: number;
};

export function decodeRunnerFeedPage(wire: unknown): RunnerFeedPage {
    const { result } = z.object({ result: pageSchema }).parse(wire);
    let malformed = 0;
    const rows = result.rows.map((wireRow) => {
        const parsed = parseRow(wireRow);
        if (parsed.malformed) malformed++;
        return parsed.row;
    });
    return { ...result, rows, next: result.next ?? null, ...(malformed ? { malformed_cache_chain: malformed } : {}) };
}

/** The cursor is opaque; sources own pagination and must honor the remaining call budget. */
export interface RunnerMeterSource {
    id: string;
    read(after: string | undefined, timeoutMs: number): Promise<RunnerFeedPage>;
}

export interface RunnerFeedClient {
    call(
        module: string,
        method: string,
        params: unknown,
        options: ManagedCallOptions,
    ): Promise<unknown>;
}

export class AstrocyteRunnerMeterSource implements RunnerMeterSource {
    readonly id = "astrocyte";
    constructor(private readonly client: () => Promise<RunnerFeedClient>) {}
    async read(after: string | undefined, timeoutMs: number): Promise<RunnerFeedPage> {
        const client = await this.client();
        const wire = await client.call(
            "astrocyte",
            "usage.steps.read",
            { ...(after ? { after } : {}), limit: 1000 },
            {
                identity: {
                    project_root: process.cwd(),
                    harness: "magic-context",
                    session: "health-sentinel-mc",
                },
                consumerIdentity: null,
                timeoutMs,
            },
        );
        return decodeRunnerFeedPage(wire);
    }
}
