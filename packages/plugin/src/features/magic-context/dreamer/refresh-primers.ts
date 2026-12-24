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
import { classifyFailure } from "./classify-failure";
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
 */
function primersNeedingRefresh(primers: Primer[]): Primer[] {
    return primers
        .filter(
            (primer) =>
                !primer.answer.trim() ||
                primer.answerRefreshedAt == null ||
                (primer.lastObservedAt ?? 0) > primer.answerRefreshedAt,
        )
        .sort(
            (a, b) =>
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
    const lastFailedIds = lastFailedPrimerIds(storedState);
    const lastFailedSet = new Set(lastFailedIds);
    // Primers that failed last time run after primers that did not fail last time, in
    // their usual staleness order within each group. Without this, a primer whose
    // answer was never written sorts first every night and can fail first forever.
    const primers = primersNeedingRefresh(getActivePrimers(args.db, args.projectIdentity)).sort(
        (a, b) => Number(lastFailedSet.has(a.id)) - Number(lastFailedSet.has(b.id)),
    );
    if (primers.length === 0) return result;

    const abortController = new AbortController();
    let leaseLost = false;
    const onManualShutdown = () => abortController.abort(args.manualShutdown?.reason);
    args.manualShutdown?.addEventListener("abort", onManualShutdown, { once: true });
    if (args.manualShutdown?.aborted) onManualShutdown();
    const heartbeat = startLeaseHeartbeat(
        args.db,
        args.holderId,
        args.leaseKey,
        (reason) => {
            leaseLost = true;
            abortController.abort(new Error(reason));
        },
        args.leaseAcquisition,
    );

    const failedIds: number[] = [];
    let firstError: unknown;
    let tried = 0;

    try {
        for (let i = 0; i < primers.length; i += 1) {
            if (args.manualShutdown?.aborted) args.manualShutdown.throwIfAborted();
            if (leaseLost || abortController.signal.aborted || !ownsLease(args)) {
                throw new Error("Dream lease lost during refresh-primers");
            }
            const primer = primers[i];
            const remainingMs = Math.max(0, args.deadline - Date.now());
            if (remainingMs <= 0) break;
            // Fair per-primer slice recomputed from live remaining time: a primer
            // that fails early leaves its unused time to the primers still to run.
            const primersRemaining = primers.length - i;
            const sliceMs = Math.max(1, Math.floor(remainingMs / primersRemaining));

            tried += 1;
            try {
                const refreshed = await refreshOnePrimer(
                    args,
                    primer,
                    sliceMs,
                    abortController.signal,
                );
                if (refreshed) result.refreshed += 1;
                else result.skipped += 1;
            } catch (error) {
                if (args.manualShutdown?.aborted) args.manualShutdown.throwIfAborted();
                const leaseHeld = ownsLease(args);
                if (!leaseHeld) throw new Error("Dream lease lost during refresh-primers");
                if (leaseLost || abortController.signal.aborted || stopsWholeRun(error))
                    throw error;
                failedIds.push(primer.id);
                result.failed += 1;
                if (firstError === undefined) firstError = error;
            }
            args.onProgress?.(result.refreshed + result.skipped + result.failed);
        }

        const taskStateJson = persistFailedPrimerIds(args, failedIds, lastFailedIds.length > 0);
        log(
            `[dreamer] refresh-primers: refreshed=${result.refreshed} skipped=${result.skipped} failed=${result.failed}`,
        );
        // When nothing refreshed or was checked, fail the task with the first error
        // so run history and status surfaces keep showing what went wrong.
        if (tried > 0 && result.refreshed + result.skipped === 0 && result.failed > 0) {
            throw firstError;
        }
        return {
            ...result,
            ...(taskStateJson !== undefined ? { taskStateJson } : {}),
        };
    } finally {
        args.manualShutdown?.removeEventListener("abort", onManualShutdown);
        heartbeat.stop();
    }
}

function readTaskStateObject(raw: string | null | undefined): Record<string, unknown> {
    if (!raw) return {};
    try {
        const parsed: unknown = JSON.parse(raw);
        return parsed !== null && typeof parsed === "object" && !Array.isArray(parsed)
            ? (parsed as Record<string, unknown>)
            : {};
    } catch {
        return {};
    }
}

function lastFailedPrimerIds(raw: string | null | undefined): number[] {
    const ids = readTaskStateObject(raw).failedPrimerIds;
    if (!Array.isArray(ids)) return [];
    return ids.filter((id): id is number => typeof id === "number" && Number.isInteger(id));
}

function persistFailedPrimerIds(
    args: RefreshPrimersArgs,
    failedIds: number[],
    hadStoredFailures: boolean,
): string | undefined {
    // Write only when there is failure order to record or old failure order to clear.
    if (failedIds.length === 0 && !hadStoredFailures) return undefined;
    const state = readTaskStateObject(
        getTaskScheduleState(args.db, args.projectIdentity, "refresh-primers")?.taskStateJson,
    );
    const taskStateJson = JSON.stringify({ ...state, failedPrimerIds: failedIds });
    writeTaskStateJson(args.db, args.projectIdentity, "refresh-primers", taskStateJson);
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
 * Failures local to ONE primer that `classifyFailure` reports as non-transient only
 * because their text mentions neither timeout, network nor rate limit: spending this
 * child's token budget, returning no usable answer, or hitting the child's step cap.
 */
function isPerPrimerFailure(error: unknown): boolean {
    if (error instanceof DreamTokenBudgetExceeded) return true;
    if (
        error instanceof Error &&
        (error.name === "HiddenAgentStepLimit" || error.name === "SyntaxError")
    ) {
        return true;
    }
    const failureClass = shared.getPromptFailureDetail(error)?.failureClass;
    if (
        failureClass === "token_budget" ||
        failureClass === "parse_failed" ||
        failureClass === "empty_completion" ||
        failureClass === "step_limit"
    ) {
        return true;
    }
    return /returned no (?:assistant )?output|returned no JSON|answer too large/i.test(
        describeError(error).brief,
    );
}

/**
 * Whether a failure ends the whole task at once instead of moving to the next primer.
 * Uses `classifyFailure`'s transient/non-transient sorting: non-transient failures
 * (sign-in refused, no model reachable, quota used up, host model refusal) would hit
 * every remaining primer the same way. Lease loss and run aborts also stop the run,
 * even though `classifyFailure` groups their wording with transient aborts.
 */
function stopsWholeRun(error: unknown): boolean {
    if (error instanceof Error && error.name === "AbortError") return true;
    const brief = describeError(error).brief;
    if (
        /lease_(?:lost|expired)|Dream lease (?:lost|unavailable)|prompt aborted by external signal/i.test(
            brief,
        )
    ) {
        return true;
    }
    return !classifyFailure(error).transient && !isPerPrimerFailure(error);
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
