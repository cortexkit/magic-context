import { DREAMER_PRIMER_INVESTIGATOR_AGENT } from "../../../agents/dreamer";
import { withContentLanguageDirective } from "../../../agents/language-directive";
import { createChildSessionWithFence } from "../../../hooks/magic-context/child-session-spawn";
import type {
    HiddenCompletion,
    HiddenCompletionExecutor,
} from "../../../hooks/magic-context/compartment-runner-types";
import {
    type RawMessageProvider,
    setRawMessageProvider,
    withRawSessionMessageCache,
} from "../../../hooks/magic-context/read-session-chunk";
import { hasCompletedToolCall } from "../../../hooks/magic-context/read-session-formatting";
import type { PluginContext } from "../../../plugin/types";
import * as shared from "../../../shared";
import { newestAssistantText } from "../../../shared/assistant-message-extractor";
import { teardownChildSession } from "../../../shared/child-session-teardown";
import { describeError } from "../../../shared/error-message";
import { log } from "../../../shared/logger";
import type { ModelInput } from "../../../shared/model-resolution";
import { modelBodyField } from "../../../shared/resolve-fallbacks";
import type { Database } from "../../../shared/sqlite";
import { getActivePrimers, type Primer, updatePrimerAnswer } from "../storage-primers";
import type { SubagentInvocationStatus } from "../storage-subagent-invocations";
import {
    failedInvocationStatus,
    recordChildInvocation,
    sumTokensFromChildMessages,
    type TokenTotals,
} from "../subagent-token-capture";
import { readFailedChildMessages } from "./failed-invocation-evidence";
import { runHiddenSingleShotPrompt } from "./hidden-single-shot";
import {
    type LeaseAcquisition,
    leaseOwnershipMatches,
    peekLeaseHolderAndExpiry,
    runLeaseGuardedWrite,
    startLeaseHeartbeat,
} from "./lease";
import { buildPrimerSeed, buildPrimerSeedAsync, selectPrimerOriginCandidate } from "./primer-seed";
import { getTaskScheduleState, writeTaskStateJson } from "./storage-task-schedule";
import { PRIMER_INVESTIGATOR_SYSTEM_PROMPT } from "./task-prompts";
import { DreamTokenBudgetExceeded } from "./token-budget";

const REFRESH_PRIMERS_PER_RUN = 5;

export interface RefreshPrimersArgs {
    db: Database;
    client?: PluginContext["client"];
    hiddenCompletionExecutor?: HiddenCompletionExecutor;
    projectIdentity: string;
    parentSessionId: string | undefined;
    sessionDirectory: string;
    holderId: string;
    leaseKey: string;
    deadline: number;
    leaseAcquisition?: LeaseAcquisition;
    /** Person-stop / host-shutdown signal: ends the whole run rather than one primer. */
    manualShutdown?: AbortSignal;
    model?: ModelInput;
    fallbackModels?: readonly ModelInput[];
    tokenBudget?: number;
    onBudgetUpdate?: (state: { spent: number; finalizeFired: boolean; sessionId?: string }) => void;
    language?: string;
    onProgress?: (processed: number) => void;
    /**
     * Pi only: builds a RawMessageProvider for an arbitrary historical session id
     * (JSONL), so the orientation seed read works on Pi-only installs where there
     * is no opencode.db. OpenCode leaves this undefined — the seed read falls to
     * the read-only opencode.db path. Returning null → closed-book fallback.
     * May be async (Pi JSONL discovery is async); background seed assembly prefers
     * its async range reader without retaining the historical transcript.
     */
    rawProviderFactory?: (
        sessionId: string,
    ) => Promise<RawMessageProvider | null> | RawMessageProvider | null;
}

export interface RefreshPrimersResult {
    refreshed: number;
    /** Checked by a child whose answer was not committed (empty or ungrounded). */
    skipped: number;
    /** Primers whose own refresh failed without stopping the rest of the run. */
    failed: number;
    /** Next task-local JSON state, for `schedulePatch.taskStateJson`. */
    taskStateJson?: string;
}

/**
 * Stale = empty/never-refreshed answer, OR re-observed since the last refresh.
 * PRIMARY SORT is `answerRefreshedAt ASC NULLS FIRST` (never-refreshed first,
 * then oldest-refreshed) — NOT `lastObservedAt`. A hot recurring primer is
 * re-observed (lastObservedAt bumped) on every recurrence; sorting by that would
 * keep it permanently top-of-list and starve quiet primers. Promotion recency
 * must not drive refresh priority.
 *
 * Primers in `unsaved` come after all others, in the order of that set, which is the
 * order of their latest try. That try left no saved answer, so they stay the oldest:
 * without this, a few primers that never succeed would take every place of every run.
 */
function primersNeedingRefresh(primers: Primer[], unsaved: ReadonlySet<number>): Primer[] {
    const waiting = [...unsaved];
    return primers
        .filter(
            (primer) =>
                !primer.answer.trim() ||
                primer.answerRefreshedAt == null ||
                (primer.lastObservedAt ?? 0) > primer.answerRefreshedAt,
        )
        .sort(
            (a, b) =>
                waiting.indexOf(a.id) - waiting.indexOf(b.id) ||
                (a.answerRefreshedAt ?? 0) - (b.answerRefreshedAt ?? 0) ||
                (a.lastObservedAt ?? a.createdAt) - (b.lastObservedAt ?? b.createdAt) ||
                a.id - b.id,
        )
        .slice(0, REFRESH_PRIMERS_PER_RUN);
}

function buildInvestigationPrompt(
    primer: Primer,
    seedKind: "raw" | "closed-book",
    orientation: string,
    prePost: string,
): string {
    const orientationHeader =
        seedKind === "raw"
            ? `### Orientation — where this question arose (a MAP, NOT current truth)
The lines below are from the session episode where this question came up.
\`U:\` = what the user asked. \`TC:\` = which files/symbols the agent read.
This shows you WHERE to look. It does NOT tell you the current answer — the code
may have changed since. Investigate the CURRENT source yourself.

${orientation || "(no orientation available)"}`
            : `### Orientation (compartment summary — raw episode unavailable)
${orientation || "(none)"}`;

    return `## Task: Refresh a Magic Context Primer by investigating the current code

You maintain a concise, durable answer to a standing question about how THIS
project currently works. Your job is to GROUND the answer in today's source.

### Question
${primer.question}

### Current Answer
${primer.answer.trim() || "(empty)"}

${orientationHeader}

### Surrounding context
${prePost || "(none)"}

### Instructions
- Use your tools (read / grep / glob / aft_outline / aft_zoom / aft_search) to
  investigate the CURRENT source. Open the files the orientation points at, and
  follow the code from there.
- Ground every claim in code you actually read THIS run. Where the orientation's
  old conclusions conflict with current source, current source wins.
- Prefer stable architecture / invariants over transient task status.
- Keep the answer concise (~3-8 bullets or short paragraphs).
- If you cannot ground an answer in current code, return the current answer
  unchanged if it is non-empty; otherwise return an empty string.

Return valid JSON only, no markdown fencing:
{ "answer": "..." }`;
}

/** Without a successful result, a refresh has no new evidence to replace the stored answer. */
function hasInvestigationEvidence(messages: unknown[]): boolean {
    if (!Array.isArray(messages)) return false;
    return messages.some((message) => {
        if (message === null || typeof message !== "object") return false;
        const parts = (message as { parts?: unknown }).parts;
        return Array.isArray(parts) && hasCompletedToolCall(parts);
    });
}

function parseAnswer(messages: unknown[], fallback: string): string {
    const text = newestAssistantText(messages);
    if (!text) throw new Error("refresh-primers returned no output");
    const jsonMatch = text.match(/```(?:json)?\s*([\s\S]*?)```/) ?? text.match(/(\{[\s\S]*\})/);
    if (!jsonMatch) throw new Error("refresh-primers returned no JSON");
    const parsed = JSON.parse(jsonMatch[1]) as { answer?: unknown };
    const answer = typeof parsed.answer === "string" ? parsed.answer.trim() : "";
    if (!answer && fallback.trim()) return fallback.trim();
    if (answer.length > 20_000) throw new Error("refresh-primers answer too large");
    return answer;
}

export async function refreshPrimers(args: RefreshPrimersArgs): Promise<RefreshPrimersResult> {
    const result: RefreshPrimersResult = { refreshed: 0, skipped: 0, failed: 0 };
    const storedState = getTaskScheduleState(
        args.db,
        args.projectIdentity,
        "refresh-primers",
    )?.taskStateJson;
    const activePrimers = getActivePrimers(args.db, args.projectIdentity);
    // Primers whose latest try saved nothing, whether it failed or gave no usable answer,
    // the one that has waited longest first.
    const unsaved = new Set(storedUnsavedPrimerIds(storedState));
    const hadUnsaved = unsaved.size > 0;
    const primers = primersNeedingRefresh(activePrimers, unsaved);
    if (primers.length === 0) return result;

    const abortController = new AbortController();
    const signal = args.manualShutdown
        ? AbortSignal.any([args.manualShutdown, abortController.signal])
        : abortController.signal;
    const heartbeat = startLeaseHeartbeat(
        args.db,
        args.holderId,
        args.leaseKey,
        (reason) => abortController.abort(new Error(reason)),
        args.leaseAcquisition,
    );
    const throwIfRunOver = () => {
        args.manualShutdown?.throwIfAborted();
        if (abortController.signal.aborted || !ownsLease(args)) {
            throw new Error("Dream lease lost during refresh-primers");
        }
    };

    const activeIds = new Set(activePrimers.map((primer) => primer.id));
    const saveUnsaved = () =>
        persistUnsavedPrimerIds(
            args,
            [...unsaved].filter((id) => activeIds.has(id)),
            hadUnsaved,
        );

    let firstError: unknown;
    let sharedFailuresInARow = 0;

    try {
        for (let i = 0; i < primers.length; i += 1) {
            throwIfRunOver();
            const primer = primers[i];
            const remainingMs = Math.max(0, args.deadline - Date.now());
            if (remainingMs <= 0) break;
            // Fair per-primer slice recomputed from live remaining time: a primer
            // that fails early leaves its unused time to the primers still to run.
            const primersRemaining = primers.length - i;
            const sliceMs = Math.max(1, Math.floor(remainingMs / primersRemaining));

            unsaved.delete(primer.id);
            try {
                const refreshed = await refreshOnePrimer(args, primer, sliceMs, signal);
                sharedFailuresInARow = 0;
                if (refreshed) {
                    result.refreshed += 1;
                } else {
                    result.skipped += 1;
                    unsaved.add(primer.id);
                }
            } catch (error) {
                throwIfRunOver();
                if (error instanceof Error && error.name === "AbortError") throw error;
                unsaved.add(primer.id);
                result.failed += 1;
                if (firstError === undefined) firstError = error;
                sharedFailuresInARow = isOwnFailure(error) ? 0 : sharedFailuresInARow + 1;
                if (sharedFailuresInARow === MAX_SHARED_FAILURES_IN_A_ROW) {
                    // Saved before the run ends, so the next one starts with other primers.
                    saveUnsaved();
                    throw error;
                }
            }
            args.onProgress?.(result.refreshed + result.skipped + result.failed);
        }

        const taskStateJson = saveUnsaved();
        log(
            `[dreamer] refresh-primers: refreshed=${result.refreshed} skipped=${result.skipped} failed=${result.failed}`,
        );
        // When nothing refreshed or was checked, fail the task with the first error
        // so run history and status surfaces keep showing what went wrong.
        if (result.failed > 0 && result.refreshed + result.skipped === 0) {
            throw firstError;
        }
        return {
            ...result,
            ...(taskStateJson !== undefined ? { taskStateJson } : {}),
        };
    } finally {
        heartbeat.stop();
    }
}

function storedUnsavedPrimerIds(raw: string | null | undefined): number[] {
    if (!raw) return [];
    try {
        const ids: unknown = JSON.parse(raw)?.unsavedPrimerIds;
        return Array.isArray(ids) ? ids.filter((id) => Number.isInteger(id)) : [];
    } catch {
        return [];
    }
}

function persistUnsavedPrimerIds(
    args: RefreshPrimersArgs,
    unsavedPrimerIds: number[],
    hadStoredIds: boolean,
): string | undefined {
    // Write only when there are ids to record or stored ones to clear.
    if (unsavedPrimerIds.length === 0 && !hadStoredIds) return undefined;
    const taskStateJson = JSON.stringify({ unsavedPrimerIds });
    runLeaseGuardedWrite(args.db, args.holderId, args.leaseKey, () =>
        writeTaskStateJson(args.db, args.projectIdentity, "refresh-primers", taskStateJson),
    );
    return taskStateJson;
}

function ownsLease(args: RefreshPrimersArgs): boolean {
    if (args.leaseAcquisition) {
        return leaseOwnershipMatches(
            args.db,
            args.holderId,
            args.leaseAcquisition.generation,
            args.leaseKey,
        );
    }
    return peekLeaseHolderAndExpiry(args.db, args.holderId, args.leaseKey);
}

/**
 * Failures that come from one primer's own investigation: the model answered, or was still
 * at work when its time ran out.
 */
const OWN_FAILURES: ReadonlySet<string> = new Set([
    "token_budget",
    "step_limit",
    "empty_completion",
    "parse_failed",
    "provider_timeout",
]);

/**
 * Any other failure may be one primer's (its prompt is too long for the model) or would hit
 * every primer (sign-in refused, no such model, quota used up). The provider's text doesn't
 * tell them apart reliably, but the next primer does: the run ends when it fails as well.
 */
const MAX_SHARED_FAILURES_IN_A_ROW = 2;

function isOwnFailure(error: unknown): boolean {
    const failureClass = shared.getPromptFailureDetail(error)?.failureClass;
    return failureClass !== undefined && OWN_FAILURES.has(failureClass);
}

/**
 * Investigate + refresh ONE primer in its OWN child session. Per-primer
 * try/finally retires a settled child inline and preserves an unsettled child for
 * age-gated cleanup. Returns true if the answer was committed.
 */
async function refreshOnePrimer(
    args: RefreshPrimersArgs,
    primer: Primer,
    sliceMs: number,
    signal: AbortSignal,
): Promise<boolean> {
    // Build the orientation seed. On Pi, resolve a raw provider for the origin
    // session before rendering, and await its yielding traversal; on
    // OpenCode, the read falls to the read-only opencode.db path.
    const originSessionId = originSessionIdForPrimer(args, primer);
    let provider: RawMessageProvider | null = null;
    if (args.rawProviderFactory && originSessionId) {
        try {
            provider = await args.rawProviderFactory(originSessionId);
        } catch {
            provider = null; // → closed-book fallback inside buildPrimerSeed
        }
    }
    const seed = await (async () => {
        const unregister =
            provider && originSessionId ? setRawMessageProvider(originSessionId, provider) : null;
        try {
            return provider?.iterateMessageRangeAsync
                ? await buildPrimerSeedAsync(args.db, primer)
                : withRawSessionMessageCache(() => buildPrimerSeed(args.db, primer));
        } finally {
            unregister?.();
        }
    })();

    let agentSessionId: string | null = null;
    let hiddenSessionId: string | null = null;
    let promptSettled = false;
    const startedAt = Date.now();
    let failedCompletion: HiddenCompletion | undefined;
    let completionRecorded = false;
    let budgetFinalized = false;
    const reportPromptTokens = (spent: number) => {
        const sessionId = hiddenSessionId ?? agentSessionId;
        args.onBudgetUpdate?.({
            spent,
            finalizeFired: budgetFinalized,
            ...(sessionId ? { sessionId } : {}),
        });
    };
    const onChildBudgetUpdate = (state: { spent: number; finalizeFired: boolean }) => {
        budgetFinalized ||= state.finalizeFired;
        reportPromptTokens(state.spent);
    };
    const reportUsage = (messages: unknown[], fallbackPromptTokens = 0) => {
        const usage = sumTokensFromChildMessages(messages);
        reportPromptTokens(
            Math.max(fallbackPromptTokens, usage.input + usage.cacheRead + usage.cacheWrite),
        );
    };
    try {
        const prompt = buildInvestigationPrompt(primer, seed.kind, seed.orientation, seed.prePost);
        if (args.hiddenCompletionExecutor) {
            const run = await runHiddenSingleShotPrompt({
                executor: args.hiddenCompletionExecutor,
                parentSessionId: args.parentSessionId,
                sessionDirectory: args.sessionDirectory,
                agent: DREAMER_PRIMER_INVESTIGATOR_AGENT,
                system: PRIMER_INVESTIGATOR_SYSTEM_PROMPT,
                prompt,
                title: "magic-context-dream-refresh-primers",
                callContext: "dreamer:refresh-primers",
                metadata: {
                    tokenBudget: args.tokenBudget,
                    onBudgetUpdate: onChildBudgetUpdate,
                },
                model: args.model,
                fallbackModels: args.fallbackModels,
                language: args.language,
                timeoutMs: sliceMs,
                signal,
                onFailureOutput: (completion) => {
                    failedCompletion = completion;
                },
                onOpened: (sessionId) => {
                    hiddenSessionId = sessionId;
                },
                parse: (text) =>
                    parseAnswer(
                        [{ info: { role: "assistant" }, parts: [{ type: "text", text }] }],
                        primer.answer,
                    ),
            });
            recordInvocation(args, startedAt, {
                status: "completed",
                messages: run.completion.messages ?? [],
            });
            completionRecorded = true;
            reportUsage(
                run.completion.messages ?? [],
                run.completion.usage.input +
                    (run.completion.usage.cacheRead ?? 0) +
                    (run.completion.usage.cacheWrite ?? 0),
            );
            const answer = run.validated.trim();
            if (!answer || !hasInvestigationEvidence(run.completion.messages ?? [])) return false;
            runLeaseGuardedWrite(args.db, args.holderId, args.leaseKey, () => {
                updatePrimerAnswer(args.db, primer.id, answer);
            });
            return true;
        }
        const client = args.client;
        if (!client)
            throw new Error("refresh-primers requires a client or hidden completion executor");
        const createResponse = await createChildSessionWithFence({
            client,
            db: args.db,
            parentSessionId: args.parentSessionId,
            title: "magic-context-dream-refresh-primers",
            directory: args.sessionDirectory,
        });
        const created = shared.unwrapSdkAnswer(createResponse, null as { id?: string } | null);
        agentSessionId = typeof created?.id === "string" ? created.id : null;
        if (!agentSessionId) throw new Error("Could not create primer refresh session.");

        const run = await shared.promptSyncWithValidatedOutputRetry(
            client,
            {
                path: { id: agentSessionId },
                query: { directory: args.sessionDirectory },
                body: {
                    agent: DREAMER_PRIMER_INVESTIGATOR_AGENT,
                    system: withContentLanguageDirective(
                        PRIMER_INVESTIGATOR_SYSTEM_PROMPT,
                        args.language,
                    ),
                    ...modelBodyField(args.model),
                    parts: [{ type: "text", text: prompt, synthetic: true }],
                },
            },
            {
                timeoutMs: sliceMs,
                signal,
                fallbackModels: args.fallbackModels,
                callContext: "dreamer:refresh-primers",
                transport: shared.createPromptAsyncTransport(client, agentSessionId, {
                    tokenBudget: args.tokenBudget,
                    onBudgetUpdate: onChildBudgetUpdate,
                }),
                fetchOutput: async () => {
                    const messagesResponse = await client.session.messages({
                        path: { id: agentSessionId as string },
                        query: { directory: args.sessionDirectory, limit: 100 },
                    });
                    return shared.unwrapSdkAnswer(messagesResponse, [] as unknown[]);
                },
                validateOutput: (messages) => parseAnswer(messages, primer.answer),
            },
        );
        promptSettled = true;

        recordInvocation(args, startedAt, {
            status: "completed",
            messages: run.output,
        });
        completionRecorded = true;
        reportUsage(run.output);

        const answer = run.validated.trim();
        if (!answer) return false;

        if (!hasInvestigationEvidence(run.output)) {
            log(
                `[dreamer] refresh-primers: primer #${primer.id} answer not committed (no successful investigation tool results)`,
            );
            return false;
        }

        runLeaseGuardedWrite(args.db, args.holderId, args.leaseKey, () => {
            updatePrimerAnswer(args.db, primer.id, answer);
        });
        return true;
    } catch (error) {
        const desc = describeError(error);
        log(
            `[dreamer] refresh-primers failed (primer #${primer.id}): ${desc.brief}`,
            desc.stackHead ? { stackHead: desc.stackHead } : undefined,
        );
        // The child finished and only saving its answer failed: its spend is recorded already.
        if (completionRecorded) throw error;
        // Read back what the failed child already did before its teardown so its
        // invocation row and the run's token budget carry its real spend.
        const messages =
            failedCompletion?.messages ??
            (await readFailedChildMessages(
                args.client,
                agentSessionId ?? hiddenSessionId,
                args.sessionDirectory,
            )) ??
            [];
        const tokens = failedInvocationTokens(error, messages, failedCompletion?.usage);
        reportPromptTokens(tokens.input + tokens.cacheRead + tokens.cacheWrite);
        recordInvocation(args, startedAt, {
            status: failedInvocationStatus(error),
            error,
            messages,
            tokens,
        });
        throw error;
    } finally {
        if (agentSessionId && args.client)
            await teardownChildSession({
                client: args.client,
                sessionId: agentSessionId,
                sessionDirectory: args.sessionDirectory,
                promptSettled,
                privacySensitive: true,
                context: "[dreamer] refresh-primers",
                log,
            });
    }
}

function originSessionIdForPrimer(args: RefreshPrimersArgs, primer: Primer): string | null {
    // Cheap lookup without rendering; the same same-project candidate the seed uses.
    return selectPrimerOriginCandidate(args.db, primer)?.sessionId ?? null;
}

function failedInvocationTokens(
    error: unknown,
    messages: unknown[],
    completionUsage?: TokenTotals,
): TokenTotals {
    const fromMessages = sumTokensFromChildMessages(messages);
    const messagePrompt = fromMessages.input + fromMessages.cacheRead + fromMessages.cacheWrite;
    // OpenCode 2's hidden-completion message projection carries no per-message token
    // fields, so fall back to completionUsage when message sums are empty.
    const base: TokenTotals =
        messagePrompt > 0 || !completionUsage
            ? fromMessages
            : {
                  input: completionUsage.input ?? 0,
                  output: completionUsage.output ?? 0,
                  cacheRead: completionUsage.cacheRead ?? 0,
                  cacheWrite: completionUsage.cacheWrite ?? 0,
              };
    const spent =
        error instanceof DreamTokenBudgetExceeded && Number.isFinite(error.spent)
            ? Math.max(0, error.spent)
            : 0;
    const promptTokens = base.input + base.cacheRead + base.cacheWrite;
    // Prefer real message numbers when they cover the spend; otherwise top up input
    // so an over-budget child never records less prompt than the budget guard counted.
    return promptTokens < spent ? { ...base, input: base.input + (spent - promptTokens) } : base;
}

function recordInvocation(
    args: RefreshPrimersArgs,
    startedAt: number,
    params: {
        status: SubagentInvocationStatus;
        messages?: unknown[];
        tokens?: TokenTotals;
        error?: unknown;
    },
): void {
    if (!args.parentSessionId) return;
    recordChildInvocation({
        db: args.db,
        parentSessionId: args.parentSessionId,
        harness: args.hiddenCompletionExecutor?.capabilities.harness ?? "opencode",
        subagent: "dreamer",
        task: "refresh-primers",
        startedAt,
        status: params.status,
        messages: params.messages,
        tokens: params.tokens,
        attemptedModel: args.model,
        configuredModels: args.fallbackModels,
        error: params.error,
    });
}
