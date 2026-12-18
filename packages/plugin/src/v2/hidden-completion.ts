import {
    createDreamTokenBudget,
    DreamTokenBudgetExceeded,
} from "../features/magic-context/dreamer/token-budget";
import { hasHistorianToolActivity } from "../features/magic-context/memory/historian-wire";
import {
    annotateSubagentInvocationError,
    recordChildInvocation,
} from "../features/magic-context/subagent-token-capture";
import type {
    HiddenCompletion,
    HiddenCompletionExecutor,
    HiddenRunHandle,
    HiddenRunIdentity,
} from "../hooks/magic-context/compartment-runner-types";
import { HiddenCompletionRefusal } from "../hooks/magic-context/compartment-runner-types";
import { estimateTokens } from "../hooks/magic-context/read-session-formatting";
import {
    hiddenProviderDetail,
    hiddenProviderFailure,
    hiddenTerminalFailure,
    withHiddenTerminalFailure,
} from "../shared/hidden-provider-failure";
import { recordHiddenVariantWarning } from "../shared/hidden-variant-warnings";
import { needsBlockedRead } from "../shared/hidden-zen-read";
import { log } from "../shared/logger";
import type { PromptArgs } from "../shared/model-suggestion-retry";
import {
    isPromptTimeoutError,
    ModelProducedNoOutputError,
    noteModelActivityMonitored,
    noteModelOutputReceived,
    notePromptSetupTimeout,
    promptTransportBudget,
} from "../shared/model-suggestion-retry";
import { parseProviderModel, toModelEntry } from "../shared/resolve-fallbacks";
import { runTokenLog } from "../shared/run-token-log";
import type { Database } from "../shared/sqlite";
import { subagentTemperature } from "../shared/subagent-temperature";
import { createNativeHiddenChildren, isSessionNotFound } from "./hidden-child-native";
import {
    assistantOutcome,
    type HiddenChildHost,
    type HiddenChildLifecycle,
    type HiddenChildModel,
    type HiddenChildRole,
    type HiddenChildRows,
    type HiddenChildSetupBudget,
    type PersistedHiddenChild,
    withReader,
} from "./hidden-child-record";
import {
    HIDDEN_CURATE_AGENT,
    HIDDEN_RUN_DISPOSED_REASON,
    HiddenAgentStepLimit,
    type HiddenChildAttempt,
    type HiddenChildHook,
    hiddenToolLoop,
    noteChildOfDisposedInstance,
    noteTimedOutHiddenChild,
} from "./hooks/hidden-child";
import type { StoreRow } from "./store-reader";

export type { HiddenChildHost, HiddenChildRows } from "./hidden-child-record";

type Model = HiddenChildModel;

export interface V2HiddenCompletionOptions {
    db: Database;
    projectIdentity: string;
    directory: string;
    hook: HiddenChildHook;
    openReader: () => HiddenChildRows & { close?: () => void };
    ensureAgent?(): Promise<void>;
    forgetAgent?(pending: Promise<void>): void;
    generation?: string;
    hostVersion?: string;
    /** Maximum time shutdown waits for the host to remove a child. */
    removalTimeoutMs?: number;
    /**
     * The user's `keep_subagents` setting. When true, retired children that the OpenCode 1 lane
     * would keep are left in the host instead of deleted (see `keptUnderRetention`).
     */
    keepSubagents?: boolean;
    log?: (message: string) => void;
    /** Return the host catalog when available; catalog failures leave the request unchanged. */
    modelCatalog?: () => Promise<unknown>;
    /**
     * The user's `historian.temperature`, applied to historian, editor and recomp passes.
     * OpenCode 1 carries it on the historian agent config; OpenCode 2 has no agent-level
     * sampling, so it is authored onto each historian request here. Dreamer tasks never
     * receive it.
     */
    historianTemperature?: () => number | undefined;
    /**
     * Keep the store reader pool open for one hidden run; returns its release. The run
     * reads the store from its first attempt until it is closed, so a pool closed in the
     * meantime must wait for it rather than refuse its next read.
     */
    holdStore?: () => () => void;
    /** Maximum time `dispose` waits for cancelled runs to settle. */
    disposeDrainMs?: number;
}

/** The OpenCode 2 executor, plus the cancellation its plugin instance runs on dispose. */
export interface V2HiddenCompletionExecutor extends HiddenCompletionExecutor {
    /**
     * Cancel every hidden run in flight and refuse new ones, with
     * `HIDDEN_RUN_DISPOSED_REASON`. Each in-flight child is interrupted at the host, so
     * the host stops stepping it before this instance's hooks are removed and the
     * instance that replaces it never receives its turns. Waits at most
     * `disposeDrainMs` for the cancelled attempts to settle.
     */
    dispose(): Promise<void>;
}

interface InFlightAttempt {
    cancel(refusal: HiddenCompletionRefusal): Promise<void>;
    reject(refusal: HiddenCompletionRefusal): void;
    settled: Promise<void>;
}

export const DEFAULT_DISPOSE_DRAIN_MS = 2_000;

class HiddenWorkTimeout extends Error {
    constructor(timeoutMs: number) {
        super(`prompt timed out after ${timeoutMs}ms`);
    }
}

class HiddenSetupTimeout extends HiddenCompletionRefusal {
    constructor(stage: string) {
        super("hidden_setup_timeout", `Hidden completion setup timed out while ${stage}`, true);
    }
}

class HiddenWorkAborted extends Error {
    constructor() {
        super("Hidden completion prompt aborted");
    }
}

function setupBudget(
    deadline: number,
    timeout: (stage: string) => Error,
    signal?: AbortSignal,
): HiddenChildSetupBudget {
    let stage = "preparing the attempt";
    let lost: Error | undefined;
    const check = () => {
        // Whichever sees expiry first, the timer or this check, keeps the same failure for
        // every waiter. A clock read can retire a result but cannot admit one after expiry.
        if (lost) throw lost;
        if (Date.now() >= deadline) throw (lost = timeout(stage));
        if (signal?.aborted) throw (lost = new HiddenWorkAborted());
    };
    return {
        check,
        setStage: (value) => {
            stage = value;
        },
        get stage() {
            return stage;
        },
        cleanupMs: DEFAULT_DISPOSE_DRAIN_MS,
        async work(start, onLate) {
            check();
            let timer: ReturnType<typeof setTimeout> | undefined;
            let abort: (() => void) | undefined;
            try {
                return await Promise.race([
                    start().then((result) => {
                        try {
                            check();
                        } catch (error) {
                            onLate?.(result);
                            throw error;
                        }
                        return result;
                    }),
                    new Promise<never>((_, reject) => {
                        timer = setTimeout(
                            () => reject((lost ??= timeout(stage))),
                            Math.max(0, deadline - Date.now()),
                        );
                        abort = () => reject((lost ??= new HiddenWorkAborted()));
                        if (signal?.aborted) abort();
                        else signal?.addEventListener("abort", abort, { once: true });
                    }),
                ]);
            } finally {
                clearTimeout(timer);
                if (abort) signal?.removeEventListener("abort", abort);
            }
        },
    };
}

/** Reports whether `work` settled before `ms` elapsed. */
export async function settleWithin(work: Promise<unknown>, ms: number): Promise<boolean> {
    let timer: ReturnType<typeof setTimeout> | undefined;
    try {
        return await Promise.race([
            work.then(
                () => true,
                () => true,
            ),
            new Promise<boolean>((resolve) => {
                timer = setTimeout(() => resolve(false), Math.max(0, ms));
            }),
        ]);
    } finally {
        if (timer) clearTimeout(timer);
    }
}

interface RunState {
    identity: HiddenRunIdentity;
    budget?: ReturnType<typeof createDreamTokenBudget>;
    role: HiddenChildRole;
    child: PersistedHiddenChild;
    releaseRole: () => void;
    /** Releases this run's hold on the store reader pool. */
    releaseStore: () => void;
    firstDeadline?: number;
    retirement?: Promise<void>;
    deadlineExpired?: boolean;
    completion?: HiddenCompletion;
    /**
     * The settled exchanges of this run, oldest first. A request that asks to
     * continue the conversation (historian turn two) is sent after them.
     */
    turns: Array<{ prompt: string; reply: string }>;
    partialCompletion?: HiddenCompletion;
    attempt?: { child: HiddenChildAttempt; baseline: number };
    failed: boolean;
    /** A failure other than a settled provider error row (dispatch error, refusal, timeout, abort). */
    unsettledFailure: boolean;
    retired: boolean;
}

const POLL_INTERVAL_MS = 200;

function modelKey(model: Model): string {
    return `${model.providerID}/${model.modelID}`;
}

function sameModel(left: Model, right: Model): boolean {
    return modelKey(left) === modelKey(right) && left.variant === right.variant;
}

function configuredHead(identity: HiddenRunIdentity): Model | undefined {
    const candidates = [identity.model, ...(identity.configuredModels ?? [])];
    for (const candidate of candidates) {
        const entry = toModelEntry(candidate);
        const parsed = entry ? parseProviderModel(entry.model) : null;
        if (parsed) return { ...parsed, ...(entry?.qualifier ? { variant: entry.qualifier } : {}) };
    }
    return undefined;
}

/**
 * Which concurrency slot a run waits for. Runs of one role are serialized, except
 * memory narrow checks: they are short single-turn calls a historian turn two makes
 * while its own historian child is still open, so they wait only for each other.
 */
function slotFor(identity: HiddenRunIdentity, role: HiddenChildRole): string {
    return identity.metadata?.memoryCheck === true ? "memory-check" : role;
}

function roleFor(identity: HiddenRunIdentity): HiddenChildRole {
    if (identity.kind === "rescore") return "rescore";
    if (identity.kind !== "dreamer-task") return "historian";
    return identity.agent === HIDDEN_CURATE_AGENT ? "dreamer-curate" : "dreamer";
}

function promptText(request: PromptArgs): string {
    const parts = request.body.parts;
    return Array.isArray(parts)
        ? parts
              .flatMap((part) =>
                  part &&
                  typeof part === "object" &&
                  typeof (part as { text?: unknown }).text === "string"
                      ? [(part as { text: string }).text]
                      : [],
              )
              .join("\n")
        : "";
}

/** Local estimate used only when a completed GA row omitted provider usage. */
function meter(system: string, prompt: string, text: string) {
    return {
        input: estimateTokens(system) + estimateTokens(prompt),
        output: estimateTokens(text),
        cacheRead: 0,
        cacheWrite: 0,
    };
}

/**
 * The text a successful wire tool result carries: `{ type: "text", value }` for a single
 * text part, `{ type: "content", value: [{ text }] }` for several. Error results
 * (`{ error, content }`) yield nothing, so a failed call never reads as an applied one.
 */
function toolResultText(result: unknown): string | undefined {
    if (typeof result !== "object" || result === null) return undefined;
    const value = (result as { value?: unknown }).value;
    if (typeof value === "string") return value;
    if (!Array.isArray(value)) return undefined;
    const text = value
        .map((part) =>
            typeof part === "object" &&
            part !== null &&
            typeof (part as { text?: unknown }).text === "string"
                ? (part as { text: string }).text
                : "",
        )
        .filter((part) => part.length > 0)
        .join("\n");
    return text.length > 0 ? text : undefined;
}

function sumRowUsage(rows: readonly StoreRow<"assistant">[]): HiddenCompletion["usage"] {
    const count = (value: unknown): number =>
        typeof value === "number" && Number.isFinite(value) ? value : 0;
    return rows.reduce<HiddenCompletion["usage"]>(
        (total, row) => ({
            input: total.input + count(row.data.tokens?.input),
            output: total.output + count(row.data.tokens?.output),
            cacheRead: total.cacheRead + count(row.data.tokens?.cache?.read),
            cacheWrite: total.cacheWrite + count(row.data.tokens?.cache?.write),
            ...(total.reasoning !== undefined || row.data.tokens?.reasoning !== undefined
                ? { reasoning: (total.reasoning ?? 0) + count(row.data.tokens?.reasoning) }
                : {}),
        }),
        { input: 0, output: 0, cacheRead: 0, cacheWrite: 0 },
    );
}

function isLengthCapped(row: StoreRow): boolean {
    return row.data.finish === "length" || row.data.finish === "max_tokens";
}

// Match the instruction verbatim as observed on OpenCode 2.1.0–2.4.2. If the
// host changes it, scanning the continuation chain stops and usage counts every repeat.
// That reports more usage, never less.
const OUTPUT_LIMIT_CONTINUATION_TEXT =
    "Your last response hit the output token limit (stop reason: length). Do not apologize, recap, or repeat yourself. Break the remaining work into smaller pieces.";

function outputLimitChainStart(rows: readonly StoreRow[], finalSeq: number): number {
    let firstSeq = finalSeq;
    // OpenCode stores a synthetic user instruction, not a flag on the assistant.
    // Walk only those instructions between consecutive capped replies, so earlier
    // tool steps and any real user input end the chain.
    for (let i = rows.findIndex((row) => row.seq === finalSeq); i >= 2; i -= 2) {
        const instruction = rows[i - 1];
        const prior = rows[i - 2];
        if (
            instruction?.type !== "synthetic" ||
            instruction.data.text !== OUTPUT_LIMIT_CONTINUATION_TEXT ||
            prior?.type !== "assistant" ||
            !isLengthCapped(prior) ||
            prior.data.content?.some(
                (part) =>
                    part.type === "tool" ||
                    part.type === "tool-call" ||
                    part.type === "tool-result",
            )
        ) {
            break;
        }
        firstSeq = prior.seq;
    }
    return firstSeq;
}

/**
 * Rebuild the child's assistant text and tool calls in the host message shape the dreamer validators read
 * (`state.status`, `state.input`, `state.output`), matching what the OpenCode 1 transport
 * returns. Curate counts an operation as applied only from its result text, so the text
 * has to survive this conversion.
 */
export function toolLoopMessages(
    attempt: HiddenChildAttempt,
    rows?: readonly StoreRow<"assistant">[],
): unknown[] {
    const messages = attempt.observedMessages ?? [];
    const results = new Map<string, { status: string; output?: string }>();
    for (const message of messages) {
        if (message.role !== "tool") continue;
        for (const part of message.content) {
            if (part.type !== "tool-result" || typeof part.id !== "string") continue;
            const result = part.result as { type?: unknown; error?: unknown } | undefined;
            // The wire marks a failed call with `resultType: "error"` on the part and an
            // `{ error, content }` result, not with `type: "error"` inside the result.
            const failed =
                result?.type === "error" ||
                (part as { resultType?: unknown }).resultType === "error" ||
                (typeof result === "object" && result !== null && "error" in result);
            const output = failed ? undefined : toolResultText(result);
            results.set(part.id, {
                status: failed ? "error" : "completed",
                ...(output === undefined ? {} : { output }),
            });
        }
    }
    // Persisted rows include the final reply, which never passes through the next
    // context hook. Keep earlier text too: a manifest can span investigation steps.
    const transcript = rows
        ? rows.map((row) => ({ role: "assistant", content: row.data.content ?? [] }))
        : messages;
    return transcript.flatMap((message) => {
        if (message.role !== "assistant") return [];
        const parts = message.content.flatMap<Record<string, unknown>>((part) => {
            if (part.type === "text" && typeof part.text === "string")
                return [{ type: "text", text: part.text }];
            if (
                part.type === "tool" &&
                typeof part.name === "string" &&
                typeof part.state === "object" &&
                part.state !== null
            ) {
                const state = part.state as {
                    status?: unknown;
                    input?: unknown;
                    content?: unknown;
                };
                const output =
                    state.status === "completed"
                        ? toolResultText({ value: state.content })
                        : undefined;
                return [
                    {
                        type: "tool",
                        tool: part.name,
                        state: {
                            status: state.status,
                            input: state.input,
                            ...(output === undefined ? {} : { output }),
                        },
                    },
                ];
            }
            if (
                part.type !== "tool-call" ||
                typeof part.id !== "string" ||
                typeof part.name !== "string"
            )
                return [];
            const result = results.get(part.id);
            return [
                {
                    type: "tool",
                    tool: part.name,
                    state: {
                        status: result?.status ?? "pending",
                        input: part.input,
                        ...(result?.output === undefined ? {} : { output: result.output }),
                    },
                },
            ];
        });
        return parts.length ? [{ info: { role: "assistant" }, parts }] : [];
    });
}

function assistantReasoning(row: StoreRow<"assistant">): string | null {
    const reasoning = (row.data.content ?? [])
        .flatMap((part) =>
            part.type === "reasoning" && typeof part.text === "string" ? [part.text] : [],
        )
        .join("\n");
    return reasoning.length > 0 ? reasoning : null;
}

function assistantText(row: StoreRow<"assistant">): string | null {
    const text = (row.data.content ?? [])
        .flatMap((part) =>
            part.type === "text" && typeof part.text === "string" ? [part.text] : [],
        )
        .join("");
    return text.length > 0 ? text : null;
}

/**
 * A terminal provider or model-resolution failure persisted by the host, as opposed to an unsettled
 * dispatch error, timeout, or abort. The type keeps lifecycle handling independent of provider
 * wording; terminal provider failures are quarantined by retiring the child before its attempt
 * marker is released.
 */
export class HiddenProviderError extends Error {
    readonly settled: boolean;
    readonly hostError?: unknown;

    constructor(detail: string, options: { settled?: boolean; hostError?: unknown } = {}) {
        super(`Hidden completion provider error: ${detail}`);
        this.name = "HiddenProviderError";
        this.settled = options.settled ?? true;
        this.hostError = options.hostError;
    }
}

function requestModel(request: PromptArgs, current: Model): Model {
    const requested = request.body.model;
    if (
        requested &&
        typeof requested.providerID === "string" &&
        typeof requested.modelID === "string"
    ) {
        return {
            providerID: requested.providerID,
            modelID: requested.modelID,
            ...(typeof request.body.variant === "string" ? { variant: request.body.variant } : {}),
        };
    }
    return current;
}

async function sleepUntilPoll(signal: AbortSignal | undefined, deadline: number): Promise<void> {
    if (signal?.aborted) throw new Error("Hidden completion prompt aborted");
    const delay = Math.min(POLL_INTERVAL_MS, Math.max(0, deadline - Date.now()));
    if (delay <= 0) return;
    await new Promise<void>((resolve, reject) => {
        const timer = setTimeout(resolve, delay);
        const abort = () => {
            clearTimeout(timer);
            reject(new Error("Hidden completion prompt aborted"));
        };
        signal?.addEventListener("abort", abort, { once: true });
        if (signal?.aborted) abort();
        else
            inRootAsyncContext(() =>
                setTimeout(() => {
                    signal?.removeEventListener("abort", abort);
                }, delay),
            );
    });
}

function isProviderFailure(error: unknown): boolean {
    if (!error || typeof error !== "object") return false;
    const type = (error as { type?: unknown }).type;
    return (
        typeof type === "string" &&
        (type.startsWith("provider.") || type.toLowerCase().includes("provider"))
    );
}

function terminalFailure(
    outcome: "failed" | "interrupted",
    terminal: "idle" | "assistant",
    sessionError: unknown,
    rowError: unknown,
): Error {
    // Both errors can explain the refusal, but only the session/assistant error
    // determines how to retire the child and whether its model enters cooldown.
    const facts = hiddenProviderFailure(sessionError, rowError);
    const detail = `outcome=${outcome}; terminal=${terminal}; ${hiddenProviderDetail(facts) || "no provider detail"}`;
    const error = isProviderFailure(sessionError)
        ? new HiddenProviderError(detail, { hostError: sessionError })
        : new Error(`Hidden completion failed: ${detail}`, { cause: sessionError });
    return withHiddenTerminalFailure(error, facts);
}

async function awaitAssistantRow(
    openReader: () => HiddenChildRows & { close?: () => void },
    readSessionError: () => Promise<unknown>,
    localFailure: () => Error | undefined,
    childID: string,
    afterSeq: number,
    deadline: number,
    signal?: AbortSignal,
    checkDeadline?: () => void,
): Promise<{ row: StoreRow<"assistant">; outputLimit?: true }> {
    for (;;) {
        // Checked before reading: a cancelled run must not open another reader.
        checkDeadline?.();
        const refusedBefore = localFailure();
        if (refusedBefore) throw refusedBefore;
        const { assistant, idle } = withReader(openReader, (reader) => ({
            assistant: reader.latestAssistant(childID),
            idle: reader.latestIdle(childID),
        }));
        const newAssistant = assistant && assistant.seq > afterSeq ? assistant : undefined;
        const newIdle = idle && idle.seq > afterSeq ? idle : undefined;
        const refused = localFailure();
        if (refused) throw refused;
        if (newIdle && (!newAssistant || newIdle.seq > newAssistant.seq)) {
            const outcome = newIdle.data.outcome;
            const error = newIdle.data.error;
            // OpenCode fails the session after its own continuations hit the output limit,
            // but the last assistant row still holds a completed, truncated reply.
            if (
                outcome === "failed" &&
                newAssistant &&
                isLengthCapped(newAssistant) &&
                error &&
                typeof error === "object" &&
                "type" in error &&
                error.type === "output-limit"
            ) {
                return { row: newAssistant, outputLimit: true };
            }
            if (outcome === "failed" || outcome === "interrupted") {
                const sessionError = (await readSessionError()) ?? newAssistant?.data.error;
                throw terminalFailure(outcome, "idle", sessionError, newIdle.data.error);
            }
            if (outcome === "succeeded" && newAssistant) return { row: newAssistant };
        }
        if (newAssistant) {
            const outcome = assistantOutcome(newAssistant);
            if (outcome === "failed" || outcome === "interrupted") {
                const sessionError = (await readSessionError()) ?? newAssistant.data.error;
                throw terminalFailure(outcome, "assistant", sessionError, newAssistant.data.error);
            }
            if (newAssistant.data.error !== undefined) {
                const facts = hiddenProviderFailure(newAssistant.data.error);
                throw withHiddenTerminalFailure(
                    new HiddenProviderError(hiddenProviderDetail(facts), {
                        settled: typeof newAssistant.data.finish === "string",
                        hostError: newAssistant.data.error,
                    }),
                    facts,
                );
            }
            if (typeof newAssistant.data.finish === "string" || outcome === "succeeded") {
                return { row: newAssistant };
            }
        }
        await sleepUntilPoll(signal, deadline);
    }
}

/** What the OpenCode 2 hidden executor can do; fixed for this host. */
export const V2_HIDDEN_EXECUTOR_CAPABILITIES: HiddenCompletionExecutor["capabilities"] = {
    tools: true,
    harness: "opencode2",
};

/**
 * An executor that forwards to whichever executor `current` returns and refuses
 * while there is none. Holders registered once at setup (RPC handlers and
 * commands) get this after a refused storage open, so the executor wired on the
 * first successful open later reaches them without a restart.
 */
export function createLateHiddenExecutor(
    current: () => HiddenCompletionExecutor | undefined,
): HiddenCompletionExecutor {
    const wired = (): HiddenCompletionExecutor => {
        const executor = current();
        if (executor) return executor;
        throw new Error(
            "Magic Context hidden work is unavailable until the context database opens.",
        );
    };
    return {
        get capabilities() {
            return current()?.capabilities ?? V2_HIDDEN_EXECUTOR_CAPABILITIES;
        },
        open: (run) => wired().open(run),
        attempt: (handle, request) => wired().attempt(handle, request),
        collect: (handle, limit) => wired().collect(handle, limit),
        recover: (id) => wired().recover?.(id) ?? Promise.resolve(null),
        recoveryState: (id) => wired().recoveryState?.(id) ?? Promise.resolve("unknown"),
        interrupt: (id) => wired().interrupt?.(id) ?? Promise.resolve(),
        detach: (handle) => current()?.detach?.(handle),
        collectPartial: (handle, limit) => {
            const executor = wired();
            return executor.collectPartial?.(handle, limit) ?? executor.collect(handle, limit);
        },
        close: (handle, settlement) => wired().close(handle, settlement),
    };
}

export async function createV2HiddenCompletionExecutor(
    host: HiddenChildHost,
    options: V2HiddenCompletionOptions,
): Promise<V2HiddenCompletionExecutor> {
    const runs = new WeakMap<HiddenRunHandle, RunState>();
    const generation = options.generation ?? "opencode2";
    const roleTails = new Map<string, Promise<void>>();
    const note = options.log ?? log;
    /** Set once by `dispose`; every later open or attempt is refused with it. */
    let disposed: HiddenCompletionRefusal | undefined;
    const openRuns = new Set<RunState>();
    const inFlight = new Set<InFlightAttempt>();

    const removeSession = host.removeSession;
    if (!removeSession) throw new Error("Magic Context requires OpenCode 2.0.22 session.remove");
    const lifecycle: HiddenChildLifecycle = createNativeHiddenChildren(
        host,
        (input) => removeSession.call(host, input),
        {
            db: options.db,
            hook: options.hook,
            generation,
            hostVersion: options.hostVersion,
            keepSubagents: options.keepSubagents === true,
            log: note,
            removalTimeoutMs: options.removalTimeoutMs,
        },
    );

    const acquireRole = async (slot: string): Promise<() => void> => {
        const previous = roleTails.get(slot) ?? Promise.resolve();
        let release!: () => void;
        const gate = new Promise<void>((resolve) => {
            release = resolve;
        });
        const tail = previous.then(() => gate);
        roleTails.set(slot, tail);
        await previous;
        let released = false;
        // Idempotent: a run kept open for turn two releases its slot early (`detach`)
        // and again when it closes.
        return () => {
            if (released) return;
            released = true;
            release();
            if (roleTails.get(slot) === tail) roleTails.delete(slot);
        };
    };

    const warnedVariants = new Set<string>();
    const validateVariant = async (
        model: Model,
        work: HiddenChildSetupBudget["work"],
        strict = false,
    ): Promise<Model> => {
        if (!model.variant || !options.modelCatalog) return model;
        try {
            const listed = await work(options.modelCatalog);
            const rows = Array.isArray(listed)
                ? listed
                : listed &&
                    typeof listed === "object" &&
                    Array.isArray((listed as { data?: unknown }).data)
                  ? (listed as { data: unknown[] }).data
                  : [];
            const entry = rows.find(
                (row) =>
                    row &&
                    typeof row === "object" &&
                    (row as { providerID?: unknown }).providerID === model.providerID &&
                    (row as { id?: unknown }).id === model.modelID,
            ) as { variants?: unknown } | undefined;
            if (!entry) return model;
            if (
                Array.isArray(entry.variants)
                    ? entry.variants.some((variant) => variant?.id === model.variant)
                    : entry.variants &&
                      typeof entry.variants === "object" &&
                      Object.hasOwn(entry.variants, model.variant)
            )
                return model;
            const key = `${model.providerID}/${model.modelID}:${model.variant}`;
            if (strict) throw new Error(`Frozen score variant is unsupported: ${key}`);
            if (!warnedVariants.has(key)) {
                warnedVariants.add(key);
                note(
                    `[magic-context] ${recordHiddenVariantWarning(model.providerID, model.modelID, model.variant)}`,
                );
            }
            return { providerID: model.providerID, modelID: model.modelID };
        } catch (error) {
            if (strict) throw error;
            if (error instanceof HiddenSetupTimeout || error instanceof HiddenWorkAborted)
                throw error;
            return model;
        }
    };

    const resolveHead = async (
        identity: HiddenRunIdentity,
        work: HiddenChildSetupBudget["work"],
    ): Promise<Model> => {
        const configured = configuredHead(identity);
        if (configured) return validateVariant(configured, work, identity.kind === "rescore");
        const parentSessionId = identity.parentSessionId;
        if (!parentSessionId) {
            throw new HiddenCompletionRefusal(
                "hidden_model_unsupported",
                "Hidden completion requires a configured model or an existing parent session model",
                true,
            );
        }
        const parent = await work(() => host.get({ sessionID: parentSessionId }));
        if (!parent.model) {
            throw new HiddenCompletionRefusal(
                "hidden_model_unsupported",
                "Hidden completion could not resolve the parent session model",
                true,
            );
        }
        return {
            providerID: parent.model.providerID,
            modelID: parent.model.id,
            ...(parent.model.variant ? { variant: parent.model.variant } : {}),
        };
    };

    const switchChildModel = async (
        run: RunState,
        requested: Model,
        setup: HiddenChildSetupBudget,
    ): Promise<void> => {
        if (sameModel(run.child.model, requested)) return;
        await setup.work(() =>
            host.switchModel({
                sessionID: run.child.id,
                model: {
                    providerID: requested.providerID,
                    id: requested.modelID,
                    ...(requested.variant ? { variant: requested.variant } : {}),
                },
            }),
        );
        setup.check();
        run.child = lifecycle.updateModel(run.child, requested);
    };

    const partialCompletion = (run: RunState): HiddenCompletion => {
        const attempt = run.attempt;
        const rows = attempt
            ? withReader(options.openReader, (reader) => {
                  const latest = reader.latestAssistant(run.child.id);
                  return (
                      reader.assistantSince?.(run.child.id, attempt.baseline) ??
                      (latest ? [latest] : [])
                  ).filter((row) => row.seq > attempt.baseline);
              })
            : [];
        const usage = sumRowUsage(rows);
        return {
            text: rows.map(assistantText).filter(Boolean).join("\n") || null,
            messages: attempt ? toolLoopMessages(attempt.child, rows) : [],
            usage,
            tokenLog: runTokenLog(usage),
            lengthCapped: false,
        };
    };

    const retire = (run: RunState, reason: string): void => {
        if (run.retired) return;
        // Native retirement can delete the child's rows immediately. Preserve the
        // interrupted transcript before cleanup so complete per-memory mapping
        // decisions can still be committed from an unfinished manifest.
        if (hiddenToolLoop(run.identity) && !run.completion) {
            try {
                run.partialCompletion = partialCompletion(run);
            } catch (error) {
                note(`[magic-context] could not read interrupted child output: ${String(error)}`);
            }
        }
        lifecycle.retire(run.child, reason);
        run.retired = true;
    };

    const interruptAndRetire = (run: RunState, reason: string): Promise<void> => {
        if (run.retired) return run.retirement ?? Promise.resolve();
        return (run.retirement ??= (async () => {
            const id = run.child.id;
            const warn = (error: unknown) => {
                const kind = error instanceof Error ? error.constructor.name : typeof error;
                const message = `[magic-context] hidden child ${id} could not be interrupted (${kind})`;
                if (options.log) options.log(message);
                else log(message);
            };
            try {
                await settleWithin(
                    host.interrupt({ sessionID: id }).catch(warn),
                    DEFAULT_DISPOSE_DRAIN_MS,
                );
                // A score child is retired only once the host reports it idle, so a
                // replacement run never spends beside it. This wait is not bounded.
                if (run.identity.kind === "rescore") await host.wait({ sessionID: id });
            } catch (error) {
                warn(error);
            } finally {
                retire(run, reason);
            }
        })());
    };

    return {
        capabilities: V2_HIDDEN_EXECUTOR_CAPABILITIES,
        async open(identity) {
            if (disposed) throw disposed;
            const roleWait = setupBudget(
                Date.now() + identity.timeoutMs,
                (stage) => new HiddenSetupTimeout(stage),
            );
            roleWait.setStage("waiting for its role");
            const role = roleFor(identity);
            const releaseStore = options.holdStore?.() ?? (() => {});
            let releaseRole: (() => void) | undefined;
            let openedChild: PersistedHiddenChild | undefined;
            let opened: RunState | undefined;
            try {
                releaseRole = await roleWait.work(
                    () => acquireRole(slotFor(identity, role)),
                    (release) => release(),
                );
                if (disposed) throw disposed;
                const deadline = Date.now() + identity.timeoutMs;
                const setup = setupBudget(deadline, (stage) => new HiddenSetupTimeout(stage));
                const work = setup.work;
                const ensureAgent = options.ensureAgent;
                if (ensureAgent) {
                    setup.setStage("reloading the hidden agent");
                    let pending: Promise<void> | undefined;
                    try {
                        await work(() => (pending = ensureAgent.call(options)));
                    } catch (error) {
                        if (pending) options.forgetAgent?.(pending);
                        throw error;
                    }
                }
                setup.setStage("resolving the hidden model");
                const head = await resolveHead(identity, work);
                setup.setStage("creating the child session");
                const active = await work(
                    () => lifecycle.open(identity, role, head, setup),
                    (child) => lifecycle.retireLate(child, setup.cleanupMs),
                );
                openedChild = active;
                const configuredModel = toModelEntry(identity.model);
                const handle: HiddenRunHandle = {
                    id: active.id,
                    childSessionId: active.id,
                    attemptedModel: modelKey(head),
                    ...(configuredModel?.sourceConfigKey
                        ? { modelConfigKey: configuredModel.sourceConfigKey }
                        : {}),
                };
                const tokenBudget = identity.metadata?.tokenBudget;
                const run: RunState = {
                    identity,
                    ...(hiddenToolLoop(identity) && typeof tokenBudget === "number"
                        ? { budget: createDreamTokenBudget(tokenBudget) }
                        : {}),
                    role,
                    child: active,
                    releaseRole,
                    turns: [],
                    releaseStore,
                    firstDeadline: deadline,
                    failed: false,
                    unsettledFailure: false,
                    retired: false,
                };
                runs.set(handle, run);
                opened = run;
                openRuns.add(run);
                if (disposed) noteChildOfDisposedInstance(active.id);
                setup.setStage("switching the child model");
                await switchChildModel(run, head, setup);
                setup.check();
                return handle;
            } catch (error) {
                try {
                    if (openedChild) {
                        if (error instanceof HiddenSetupTimeout)
                            noteTimedOutHiddenChild(openedChild.id);
                        lifecycle.retire(openedChild, "hidden-run-open-failed");
                    }
                } finally {
                    if (opened) openRuns.delete(opened);
                    releaseRole?.();
                    releaseStore();
                }
                throw error;
            }
        },
        async attempt(handle, request) {
            const startedAt = Date.now();
            const run = runs.get(handle);
            if (!run) throw new Error("Unknown hidden completion run");
            const timeoutMs = run.identity.timeoutMs;
            const deadline = run.firstDeadline ?? startedAt + timeoutMs;
            run.firstDeadline = undefined;
            let dispatched = false;
            const setup = setupBudget(
                deadline,
                (stage) =>
                    dispatched ? new HiddenWorkTimeout(timeoutMs) : new HiddenSetupTimeout(stage),
                request.signal,
            );
            const work = setup.work;
            const sharedBudget = promptTransportBudget(request.signal);
            const refuseSliver = () => {
                const now = Date.now();
                if (
                    deadline - now < timeoutMs * 0.05 ||
                    (sharedBudget && sharedBudget.deadline - now < sharedBudget.timeoutMs * 0.05)
                )
                    throw new HiddenSetupTimeout("preparing to send the prompt");
            };
            const retireFailedSetup = (error: Error) => {
                if (error instanceof HiddenSetupTimeout) {
                    run.deadlineExpired = true;
                    noteTimedOutHiddenChild(run.child.id);
                }
                run.failed = true;
                run.unsettledFailure = true;
                if (!run.retirement) retire(run, "hidden-attempt-setup-cancelled");
            };
            const stopWithinWork = async (reason: string) => {
                const retirement = interruptAndRetire(run, reason);
                if (Date.now() < deadline) await settleWithin(retirement, deadline - Date.now());
                if (Date.now() >= deadline) run.deadlineExpired = true;
            };
            const refuseDisposed = (): void => {
                if (!disposed) return;
                run.failed = true;
                run.unsettledFailure = true;
                retire(run, "plugin-instance-disposed");
                throw disposed;
            };
            refuseDisposed();
            if (request.signal?.aborted) {
                await stopWithinWork("aborted-before-prompt");
                throw new Error("Hidden completion prompt aborted");
            }

            let requested: Model;
            let requestedRef: string;
            notePromptSetupTimeout(request.signal, () => new HiddenSetupTimeout(setup.stage));
            try {
                const previousRetirement = run.retirement;
                setup.setStage("waiting for the previous child to retire");
                if (previousRetirement) await work(() => previousRetirement);
                setup.setStage("resolving the hidden model");
                requested = await validateVariant(
                    requestModel(request, run.child.model),
                    work,
                    run.identity.kind === "rescore",
                );
                requestedRef = modelKey(requested);
                const configuredModel = [
                    run.identity.model,
                    ...(run.identity.configuredModels ?? []),
                ]
                    .map(toModelEntry)
                    .find((entry) => entry?.model === requestedRef);
                handle.attemptedModel = requestedRef;
                handle.modelConfigKey = configuredModel?.sourceConfigKey ?? handle.modelConfigKey;
                // A rescore sends the temperature fixed in its rescore profile (set when the
                // job was confirmed), so the configured historian temperature is not added to it.
                if (
                    run.identity.kind !== "dreamer-task" &&
                    run.identity.kind !== "rescore" &&
                    request.body.temperature === undefined
                ) {
                    const configured = options.historianTemperature?.();
                    if (typeof configured === "number" && Number.isFinite(configured))
                        request = {
                            ...request,
                            body: { ...request.body, temperature: configured },
                        };
                }
                if (typeof request.body.temperature === "number") {
                    let metadata: unknown;
                    try {
                        const listed = options.modelCatalog
                            ? await work(options.modelCatalog)
                            : undefined;
                        const rows = Array.isArray(listed)
                            ? listed
                            : (listed as { data?: unknown[] } | undefined)?.data;
                        metadata = rows?.find(
                            (row) =>
                                row?.providerID === requested.providerID &&
                                (row?.id === requested.modelID ||
                                    row?.modelID === requested.modelID),
                        );
                    } catch (error) {
                        if (
                            error instanceof HiddenSetupTimeout ||
                            error instanceof HiddenWorkAborted
                        )
                            throw error;
                        // A failed catalog lookup is not evidence of sampling support.
                    }
                    const temperature = subagentTemperature(
                        modelKey(requested),
                        metadata,
                        request.body.temperature,
                        (message) => note(message),
                    );
                    const body = { ...request.body };
                    if (temperature === undefined) delete body.temperature;
                    else body.temperature = temperature;
                    request = { ...request, body };
                }
                // Session permissions determine which genuine definitions the host can
                // offer. Cross-provider retries must not retain the previous surface.
                if (
                    needsBlockedRead(run.identity.agent, run.child.model.providerID) !==
                    needsBlockedRead(run.identity.agent, requested.providerID)
                ) {
                    retire(run, "hidden-run-tool-surface-changed");
                }
                if (run.retired) {
                    // Fallback retries share the original handle. A terminal provider failure has
                    // already retired its child, so give the retry a fresh child session instead of
                    // prompting a session that is queued for deletion.
                    setup.setStage("creating the replacement child session");
                    run.child = await work(
                        () => lifecycle.create(run.identity, run.role, requested, setup),
                        (child) => lifecycle.retireLate(child, setup.cleanupMs),
                    );
                    run.retirement = undefined;
                    run.deadlineExpired = false;
                    run.failed = false;
                    run.unsettledFailure = false;
                    run.retired = false;
                    handle.id = run.child.id;
                    handle.childSessionId = run.child.id;
                }
                setup.setStage("switching the child model");
                await switchChildModel(run, requested, setup);
                setup.check();
                setup.setStage("preparing to send the prompt");
                refuseSliver();
            } catch (error) {
                if (error instanceof HiddenSetupTimeout || error instanceof HiddenWorkAborted)
                    retireFailedSetup(error);
                throw error;
            } finally {
                // From here to host.prompt the remaining preparation is synchronous.
                notePromptSetupTimeout(request.signal);
            }
            // Every await above can span a dispose; nothing is prompted after one.
            refuseDisposed();
            const baseline = withReader(options.openReader, (reader) =>
                reader.latestSequence(run.child.id),
            );
            const marker = `mc:hidden:${crypto.randomUUID()}:${crypto.randomUUID()}`;
            run.completion = undefined;
            const attempt: HiddenChildAttempt = {
                childSessionId: run.child.id,
                identity: run.identity,
                request,
                shaped: false,
                budget: run.budget,
                ...(request.continueConversation === true && run.turns.length > 0
                    ? { priorTurns: [...run.turns] }
                    : {}),
            };
            run.partialCompletion = undefined;
            run.attempt = { child: attempt, baseline };
            options.hook.registerAttempt(marker, attempt);
            lifecycle.extendDeadline(run.child, deadline);
            const budget = run.budget;
            if (budget?.snapshot().finalizeFired) {
                throw new DreamTokenBudgetExceeded(run.child.id, budget.snapshot().spent);
            }
            let usageSeq = baseline;
            let finishedSteps = 0;
            let budgetPoll: ReturnType<typeof setInterval> | undefined;
            let budgetReject!: (error: Error) => void;
            const budgetStopped = new Promise<never>((_resolve, reject) => {
                budgetReject = reject;
            });
            const chargeBudgetRows = (rows: StoreRow<"assistant">[]) => {
                if (!budget) return;
                for (const row of rows) {
                    if (row.seq <= usageSeq) continue;
                    // The host fills usage into the existing row at step end. Keep
                    // rereading an unfinished row instead of consuming its sequence.
                    if (!row.data.finish) break;
                    usageSeq = row.seq;
                    const tokens = row.data.tokens;
                    const hasUsage = [
                        tokens?.input,
                        tokens?.output,
                        tokens?.cache?.read,
                        tokens?.cache?.write,
                        tokens?.reasoning,
                    ].some((value) => typeof value === "number" && Number.isFinite(value));
                    const estimatedInput = attempt.requestTokenEstimates?.[finishedSteps++] ?? 0;
                    const decision = budget.charge(
                        hasUsage ? Math.max(0, tokens?.input ?? 0) : estimatedInput,
                        hasUsage ? Math.max(0, tokens?.cache?.read ?? 0) : 0,
                        hasUsage ? Math.max(0, tokens?.cache?.write ?? 0) : 0,
                        row.data.finish === "stop" &&
                            !(row.data.content ?? []).some((part) => part.type === "tool-call"),
                        false,
                    );
                    const onBudgetUpdate = run.identity.metadata?.onBudgetUpdate;
                    if (typeof onBudgetUpdate === "function")
                        onBudgetUpdate({ ...budget.snapshot(), sessionId: run.child.id });
                    if (decision !== "continue") {
                        attempt.budgetExceeded = new DreamTokenBudgetExceeded(
                            run.child.id,
                            budget.snapshot().spent,
                        );
                        return attempt.budgetExceeded;
                    }
                }
            };
            if (budget) {
                budgetPoll = inRootAsyncContext(() =>
                    setInterval(() => {
                        try {
                            const fresh = withReader(
                                options.openReader,
                                (reader) =>
                                    reader.assistantSince?.(run.child.id, usageSeq) ??
                                    (() => {
                                        const latest = reader.latestAssistant(run.child.id);
                                        return latest ? [latest] : [];
                                    })(),
                            );
                            const exceeded = chargeBudgetRows(fresh);
                            if (exceeded) {
                                if (budgetPoll) clearInterval(budgetPoll);
                                // This host exposes context shaping but no pre-tool execution
                                // hook for hidden children. Stop at the soft threshold instead
                                // of allowing another investigation call to execute.
                                void interruptAndRetire(run, "token-budget").finally(() =>
                                    budgetReject(exceeded),
                                );
                                return;
                            }
                        } catch (error) {
                            if (budgetPoll) clearInterval(budgetPoll);
                            budgetReject(error instanceof Error ? error : new Error(String(error)));
                        }
                    }, POLL_INTERVAL_MS),
                );
            }
            let abortReject!: (error: Error) => void;
            const aborted = new Promise<never>((_resolve, reject) => {
                abortReject = reject;
            });
            const onAbort = () => {
                const reason = request.signal?.reason;
                if (dispatched) noteTimedOutHiddenChild(run.child.id);
                if (
                    reason instanceof ModelProducedNoOutputError &&
                    run.identity.kind === "dreamer-task"
                ) {
                    // The outer task records its result after fallback, not the first model's
                    // no-output timeout. Keep that failed attempt separately so it is not lost.
                    recordChildInvocation({
                        db: options.db,
                        parentSessionId: run.identity.parentSessionId ?? options.projectIdentity,
                        parentInvocationId: run.identity.parentInvocationId,
                        harness: "opencode2",
                        subagent: "dreamer",
                        task: run.identity.title.replace(/^magic-context-dream-/, ""),
                        startedAt,
                        status: "timed_out",
                        error: reason,
                        providerId: requested.providerID,
                        modelId: requested.modelID,
                    });
                }
                void interruptAndRetire(run, "prompt-aborted").finally(() =>
                    abortReject(new Error("Hidden completion prompt aborted")),
                );
            };
            request.signal?.addEventListener("abort", onAbort, { once: true });
            let settle!: () => void;
            const entry: InFlightAttempt = {
                cancel: async (refusal) => {
                    attempt.refusal ??= refusal;
                    noteChildOfDisposedInstance(run.child.id);
                    try {
                        // Stop the host stepping this child while this instance's hooks
                        // still serve it; any later step would reach the next instance.
                        await interruptAndRetire(run, "plugin-instance-disposed");
                    } finally {
                        abortReject(refusal);
                    }
                },
                reject: (refusal) => {
                    attempt.refusal ??= refusal;
                    abortReject(refusal);
                },
                settled: new Promise<void>((resolve) => {
                    settle = resolve;
                }),
            };
            inFlight.add(entry);
            const stopWatching = host.watchModelActivity?.(run.child.id, () =>
                noteModelOutputReceived(request.signal),
            );
            if (stopWatching) noteModelActivityMonitored(request.signal);
            try {
                await Promise.race([
                    work(() => {
                        refuseSliver();
                        dispatched = true;
                        return host.prompt({ sessionID: run.child.id, text: marker });
                    }),
                    aborted,
                    ...(budget ? [budgetStopped] : []),
                ]);
                await Promise.race([
                    work(() => host.wait({ sessionID: run.child.id })),
                    aborted,
                    ...(budget ? [budgetStopped] : []),
                ]);
                const { row, outputLimit } = await Promise.race([
                    work(() =>
                        awaitAssistantRow(
                            options.openReader,
                            async () => {
                                try {
                                    const id = run.child.id;
                                    const terminalError = host.terminalError;
                                    const eventError = terminalError
                                        ? await work(() =>
                                              terminalError.call(host, { sessionID: id }),
                                          )
                                        : undefined;
                                    if (eventError !== undefined) return eventError;
                                    return (await work(() => host.get({ sessionID: id }))).error;
                                } catch {
                                    return undefined;
                                }
                            },
                            () => attempt.refusal ?? attempt.stepLimit,
                            run.child.id,
                            baseline,
                            deadline,
                            request.signal,
                            setup.check,
                        ),
                    ),
                    aborted,
                    ...(budget ? [budgetStopped] : []),
                ]);
                if (!attempt.shaped) {
                    const task = run.identity.title.replace(/^magic-context-dream-/, "");
                    throw new HiddenCompletionRefusal(
                        "hidden_prompt_unrecognized",
                        `Host did not dispatch the hidden child context hook (task=${task}, agent=${run.identity.agent}, child=${run.child.id}, directory=${run.identity.directory}, stage=context/HiddenChildHook.apply). Check that the child's location loads the owning Magic Context instance; changing models cannot repair missing context shaping.`,
                        true,
                    );
                }
                const text = assistantText(row);
                const system =
                    typeof request.body.system === "string"
                        ? request.body.system
                        : run.identity.system;
                const tokens = row.data.tokens;
                const tokenNumber = (value: unknown): number | undefined =>
                    typeof value === "number" && Number.isFinite(value) ? value : undefined;
                // A refused tool still consumes a model step. Count every assistant
                // row in this attempt, excluding earlier runs on a reused carrier.
                const attemptRows = withReader(
                    options.openReader,
                    (reader) =>
                        (outputLimit
                            ? reader.range?.(run.child.id, baseline, row.seq)
                            : undefined) ??
                        reader.assistantSince?.(run.child.id, baseline) ?? [row],
                );
                const steps = attemptRows.filter(
                    (step): step is StoreRow<"assistant"> =>
                        step.type === "assistant" && step.seq > baseline && step.seq <= row.seq,
                );
                // Short runs can settle before the first poll; also collect the final
                // step of longer runs without charging previously polled steps twice.
                const exceeded = chargeBudgetRows(steps);
                if (exceeded) {
                    await stopWithinWork("token-budget");
                    throw exceeded;
                }
                const cappedChainStart = outputLimit
                    ? outputLimitChainStart(attemptRows, row.seq)
                    : row.seq;
                // Report every earlier real step and the returned reply. In a continuation chain
                // this is the host's last repeat, whose input is larger because it includes the
                // earlier replies and instructions. The local budget still charges every request.
                const usageRows =
                    cappedChainStart < row.seq
                        ? steps.filter(
                              (step) => step.seq < cappedChainStart || step.seq === row.seq,
                          )
                        : steps;
                const reportedUsage = usageRows.some(
                    (step) =>
                        tokenNumber(step.data.tokens?.input) !== undefined ||
                        tokenNumber(step.data.tokens?.output) !== undefined,
                );
                const usage = sumRowUsage(usageRows);
                // A host promise may resolve at the same instant as cancellation.
                // Never publish a completion after the child has been retired.
                if (Date.now() >= deadline) throw new HiddenWorkTimeout(timeoutMs);
                if (request.signal?.aborted || run.retired) {
                    await stopWithinWork("prompt-aborted-or-timeout");
                    throw new Error(
                        request.signal?.aborted
                            ? "Hidden completion prompt aborted"
                            : "Hidden completion prompt timed out",
                    );
                }
                const toolActivity =
                    run.identity.kind === "historian" &&
                    hasHistorianToolActivity([attempt.observedMessages, row.data]);
                run.completion = {
                    ...(toolActivity ? { toolActivity: true } : {}),
                    ...(attempt.observedToolSurface !== undefined
                        ? { observedToolSurface: [...attempt.observedToolSurface] }
                        : {}),
                    text,
                    tokenLog: runTokenLog(
                        reportedUsage ? usage : tokens,
                        run.identity.maxOutputTokens,
                        row.data.finish,
                    ),
                    ...(hiddenToolLoop(run.identity)
                        ? { messages: toolLoopMessages(attempt, steps) }
                        : {}),
                    reasoning: text ? null : assistantReasoning(row),
                    // If either side is numeric, retain the provider's partial usage
                    // and floor omitted components to zero. With no numeric usage,
                    // use the local meter so budget accounting remains finite.
                    usage: reportedUsage ? usage : meter(system, promptText(request), text ?? ""),
                    lengthCapped: outputLimit || isLengthCapped(row),
                    providerId: row.data.model?.providerID ?? requested.providerID,
                    modelId: row.data.model?.id ?? requested.modelID,
                    attemptedModel: requestedRef,
                    modelConfigKey: handle.modelConfigKey,
                };
                if (text && !toolActivity)
                    run.turns.push({ prompt: promptText(request), reply: text });
                // Recorded for `keep_subagents` retention: this child now holds a settled run.
                if (!run.child.ever_settled) run.child = lifecycle.markEverSettled(run.child);
            } catch (caught) {
                const error =
                    attempt.budgetExceeded ?? attempt.stepLimit ?? attempt.refusal ?? caught;
                const hostError =
                    error instanceof HiddenProviderError
                        ? error.hostError
                        : error instanceof Error &&
                            error.message.startsWith("Hidden completion failed:")
                          ? error.cause
                          : undefined;
                annotateSubagentInvocationError(error, {
                    attemptedModel: handle.attemptedModel,
                    modelConfigKey: handle.modelConfigKey,
                    ...(hostError === undefined ? {} : { hostError }),
                });
                run.failed = true;
                if (!(error instanceof HiddenProviderError)) {
                    run.unsettledFailure = true;
                }
                const dispatchedTimeout = dispatched && isPromptTimeoutError(error);
                const terminal = hiddenTerminalFailure(error);
                const timedOutText = terminal
                    ? terminal.messages.some((message) => message.includes("timed out"))
                    : error instanceof Error && error.message.includes("timed out");
                if (error instanceof HiddenSetupTimeout) {
                    retireFailedSetup(error);
                } else if (
                    dispatched &&
                    (caught instanceof HiddenWorkTimeout || Date.now() >= deadline)
                ) {
                    run.deadlineExpired = true;
                    noteTimedOutHiddenChild(run.child.id);
                    void interruptAndRetire(run, "prompt-timeout");
                } else if (request.signal?.aborted && !run.retired) {
                    await stopWithinWork("prompt-aborted");
                } else if (!run.retired && (dispatchedTimeout || timedOutText)) {
                    if (dispatchedTimeout) noteTimedOutHiddenChild(run.child.id);
                    await stopWithinWork("prompt-timeout");
                } else if (
                    (error instanceof HiddenAgentStepLimit ||
                        (error instanceof HiddenProviderError && error.settled)) &&
                    !run.retired
                ) {
                    // Stop the child before the marker is released in finally: once the marker is
                    // gone, any further host step on this child (a scheduled retry, for example)
                    // has no registered request and HiddenChildHook.apply refuses it into the
                    // host's drain loop. Retiring it means the next run starts on a clean child.
                    await stopWithinWork(
                        error instanceof HiddenAgentStepLimit
                            ? "hidden-run-step-limit"
                            : "hidden-run-provider-error",
                    );
                }
                throw error;
            } finally {
                stopWatching?.();
                if (budgetPoll) clearInterval(budgetPoll);
                request.signal?.removeEventListener("abort", onAbort);
                options.hook.releaseAttempt(marker);
                inFlight.delete(entry);
                settle();
            }
        },
        detach(handle) {
            runs.get(handle)?.releaseRole();
        },
        async collect(handle) {
            const completion = runs.get(handle)?.completion;
            if (!completion) throw new Error("Hidden completion has no settled output");
            return completion;
        },
        async recover(id) {
            return withReader(options.openReader, (reader) => {
                const row = reader.latestAssistant(id);
                const idle = reader.latestIdle(id);
                if (!row || !idle || idle.seq < row.seq || (!row.data.finish && !row.data.outcome))
                    return null;
                const tokens = row.data.tokens;
                return {
                    text: assistantText(row),
                    usage: {
                        input: tokens?.input ?? 0,
                        output: tokens?.output ?? 0,
                        cacheRead: tokens?.cache?.read ?? 0,
                        cacheWrite: tokens?.cache?.write ?? 0,
                    },
                    lengthCapped: ["length", "max_tokens"].includes(row.data.finish ?? ""),
                    failed:
                        row.data.error !== undefined ||
                        idle.data.outcome === "failed" ||
                        idle.data.outcome === "interrupted" ||
                        row.data.outcome === "failed" ||
                        row.data.outcome === "interrupted" ||
                        row.data.finish === "error" ||
                        row.data.finish === "aborted",
                    providerId: row.data.model?.providerID,
                    modelId: row.data.model?.id,
                };
            });
        },
        async recoveryState(id) {
            const state = withReader(options.openReader, (reader) => {
                const idle = reader.latestIdle(id);
                return idle && idle.seq >= reader.latestSequence(id)
                    ? ("terminal" as const)
                    : undefined;
            });
            if (state) return state;
            try {
                await host.get({ sessionID: id });
                return "active";
            } catch (error) {
                return isSessionNotFound(error) ? "unavailable" : "unknown";
            }
        },
        async interrupt(id) {
            await host.interrupt({ sessionID: id });
            await host.wait({ sessionID: id });
        },
        async collectPartial(handle) {
            const run = runs.get(handle);
            if (!run) throw new Error("Hidden completion handle is closed");
            return run.completion ?? run.partialCompletion ?? partialCompletion(run);
        },
        async close(handle, settlement) {
            if (!handle) return;
            const run = runs.get(handle);
            if (!run) {
                if (
                    settlement.context === "rescore" &&
                    !settlement.retainForRecovery &&
                    !options.keepSubagents
                ) {
                    try {
                        await removeSession.call(host, { sessionID: handle.id });
                    } catch (error) {
                        if (!isSessionNotFound(error))
                            note("Could not remove recovered score child");
                    }
                }
                return;
            }
            if (run.retirement && (!run.retired || run.deadlineExpired)) {
                runs.delete(handle);
                // Return without waiting; the old child keeps its role and store
                // hold until the interrupt settles or cleanup retires it locally.
                void run.retirement.finally(() => {
                    openRuns.delete(run);
                    run.releaseRole();
                    run.releaseStore();
                });
                return;
            }
            try {
                if (settlement.retainForRecovery) return;
                if (run.retirement) await run.retirement;
                // Settled provider failures are retired in attempt() before the marker is released.
                // Keep this guard for callers that close an unsuccessful run without an attempt
                // error, but never make a retired child reusable through close().
                const reusable = !run.retired && run.failed && !run.unsettledFailure;
                if (hiddenToolLoop(run.identity)) {
                    retire(
                        run,
                        settlement.promptSettled ? "tool-loop-settled" : "tool-loop-failed",
                    );
                } else if (
                    !run.completion &&
                    (run.failed || !settlement.promptSettled) &&
                    !reusable
                ) {
                    retire(run, "hidden-run-failed");
                }
            } finally {
                runs.delete(handle);
                openRuns.delete(run);
                run.releaseRole();
                // Session removal below needs no store reads.
                run.releaseStore();
            }
            if (!settlement.retainForRecovery) {
                const finished = lifecycle.finish(run.child, run.retired);
                if (!run.deadlineExpired) await finished;
            }
        },
        async dispose() {
            disposed ??= new HiddenCompletionRefusal(
                "hidden_instance_disposed",
                HIDDEN_RUN_DISPOSED_REASON,
                true,
            );
            const refusal = disposed;
            for (const run of openRuns) noteChildOfDisposedInstance(run.child.id);
            const entries = [...inFlight];
            if (entries.length === 0) return;
            note(
                `[magic-context] plugin instance disposed with ${entries.length} hidden run(s) in flight; cancelling them`,
            );
            const bound = options.disposeDrainMs ?? DEFAULT_DISPOSE_DRAIN_MS;
            const deadline = Date.now() + bound;
            await settleWithin(
                Promise.allSettled(entries.map((entry) => entry.cancel(refusal))),
                bound,
            );
            // A host interrupt that has not answered in time must not keep the run waiting.
            for (const entry of entries) entry.reject(refusal);
            await settleWithin(
                Promise.allSettled(entries.map((entry) => entry.settled)),
                deadline - Date.now(),
            );
        },
    };
}

import { inRootAsyncContext } from "../shared/sqlite";
