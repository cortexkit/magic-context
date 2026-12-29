import { DREAMER_REVIEWER_AGENT } from "../../../agents/dreamer";
import { withContentLanguageDirective } from "../../../agents/language-directive";
import { createChildSessionWithFence } from "../../../hooks/magic-context/child-session-spawn";
import type { HiddenCompletionExecutor } from "../../../hooks/magic-context/compartment-runner-types";
import type { PluginContext } from "../../../plugin/types";
import * as shared from "../../../shared";
import { newestAssistantText } from "../../../shared/assistant-message-extractor";
import { teardownChildSession } from "../../../shared/child-session-teardown";
import { describeError } from "../../../shared/error-message";
import { log } from "../../../shared/logger";
import type { ModelInput } from "../../../shared/model-resolution";
import { modelBodyField } from "../../../shared/resolve-fallbacks";
import type { Database } from "../../../shared/sqlite";
import { runHiddenSingleShotPrompt } from "../dreamer/hidden-single-shot";
import {
    DREAMING_LEASE_KEY,
    type LeaseAcquisition,
    runLeaseGuardedWrite,
    startLeaseHeartbeat,
} from "../dreamer/lease";
import { REVIEW_USER_MEMORIES_SYSTEM_PROMPT } from "../dreamer/task-prompts";
import { bumpProjectUserProfileVersion } from "../storage";
import { recordChildInvocation, type TokenTotals } from "../subagent-token-capture";
import {
    deleteUserMemoryCandidates,
    dismissUserMemory,
    getActiveUserMemories,
    getUserMemoryCandidates,
    insertUserMemory,
    pruneExpiredUserMemoryCandidates,
    USER_MEMORY_CANDIDATE_TTL_MS,
    updateUserMemoryContent,
} from "./storage-user-memory";

/** Verdict shape the reviewer answers with; the host applies it. */
interface ReviewVerdict {
    promote?: Array<{ content: string; candidate_ids: number[] }>;
    update_existing?: Array<{
        memory_id: number;
        content: string;
        candidate_ids?: number[];
    }>;
    dismiss_existing?: Array<{ memory_id: number; reason?: string }>;
    consume_candidate_ids?: number[];
}

/**
 * Read the reviewer's JSON verdict out of one assistant answer.
 *
 * Fail-closed against a cut-short answer: the object is taken from the first `{`
 * to the last `}`, so a response the provider truncated mid-object has no
 * closing brace to match and `JSON.parse` rejects it. Nothing partial is ever
 * applied — a truncated verdict raises and the caller's model chain retries.
 */
function parseReviewVerdict(responseText: string | null): ReviewVerdict {
    if (!responseText) {
        throw new Error("User memory review returned no output.");
    }

    // Parse the JSON response — try to extract from possible markdown fencing
    const jsonMatch =
        responseText.match(/```(?:json)?\s*([\s\S]*?)```/) ?? responseText.match(/(\{[\s\S]*\})/);
    if (!jsonMatch) {
        throw new Error("User memory review returned no JSON.");
    }

    try {
        return JSON.parse(jsonMatch[1]) as ReviewVerdict;
    } catch {
        throw new Error("User memory review returned invalid JSON.");
    }
}

interface ReviewUserMemoriesArgs {
    db: Database;
    /** Required by the child-session transport; a carrier host passes none. */
    client?: PluginContext["client"];
    /** Completion carrier for a host with no child-session tool transport. */
    hiddenCompletionExecutor?: HiddenCompletionExecutor;
    parentSessionId: string | undefined;
    sessionDirectory: string | undefined;
    holderId: string;
    /** Keyed lease this task holds (Dreamer v2: global user-memories domain).
     *  Defaults to the legacy single lease key for back-compat. */
    leaseKey?: string;
    deadline: number;
    leaseAcquisition?: LeaseAcquisition;
    promotionThreshold: number;
    /** Per-task model override (Dreamer v2). */
    model?: ModelInput;
    /** Resolved dreamer fallback chain. */
    fallbackModels?: readonly ModelInput[];
    language?: string;
}

interface ReviewResult {
    promoted: number;
    merged: number;
    dismissed: number;
    candidatesConsumed: number;
}

export async function reviewUserMemories(args: ReviewUserMemoriesArgs): Promise<ReviewResult> {
    const result: ReviewResult = { promoted: 0, merged: 0, dismissed: 0, candidatesConsumed: 0 };

    // Decay first: prune one-off candidates older than the TTL that never
    // accumulated enough corroboration to promote, so the pool can't fill with
    // stale noise under the threshold. Runs every scheduled review (daily).
    const prunedExpired = pruneExpiredUserMemoryCandidates(args.db, USER_MEMORY_CANDIDATE_TTL_MS);
    if (prunedExpired > 0) {
        log(`[dreamer] user-memories: decayed ${prunedExpired} expired candidate(s)`);
    }

    const candidates = getUserMemoryCandidates(args.db);
    if (candidates.length < args.promotionThreshold) {
        log(
            `[dreamer] user-memories: ${candidates.length} candidate(s), need ${args.promotionThreshold} — skipping`,
        );
        return result;
    }

    const stableMemories = getActiveUserMemories(args.db);
    const offered = {
        candidateIds: new Set(candidates.map(({ id }) => id)),
        memories: new Map(stableMemories.map(({ id, content }) => [id, content])),
    };
    log(
        `[dreamer] user-memories: reviewing ${candidates.length} candidate(s) against ${stableMemories.length} stable memorie(s)`,
    );

    const candidateList = candidates
        .map((c) => `- Candidate #${c.id} [session ${c.sessionId.slice(0, 12)}]: "${c.content}"`)
        .join("\n");

    const stableList =
        stableMemories.length > 0
            ? stableMemories.map((m) => `- Memory #${m.id}: "${m.content}"`).join("\n")
            : "(none)";

    const prompt = `## Task: Review User Memory Candidates

You are reviewing behavioral observations about a human user to decide which patterns are real and persistent.

### Current Stable User Memories
${stableList}

### Candidate Observations (from recent historian runs)
${candidateList}

### Instructions

1. Look for **recurring patterns** across multiple candidates — observations that appear independently from different sessions or historian runs indicate a real user trait.
2. A candidate must appear in at least ${args.promotionThreshold} semantically similar variants before promotion.
3. Only promote **truly universal** user traits — communication style, expertise level, review focus, decision-making patterns, working habits.
4. Do NOT promote: project-specific preferences, framework choices, one-off moods, task-local frustrations.
5. If a candidate is semantically equivalent to an existing stable memory, mark it as already covered.
6. If multiple candidates describe the same trait, merge them into one clean statement.
7. Phrase every promoted or updated memory as a concise, present-tense verb-first statement without a subject (for example, "Prefers concise explanations" or "Expects changes to be tested").
8. If an existing stable memory should be updated based on new evidence, include the update and keep the same verb-first, subjectless phrasing.

### Output Format

Return valid JSON (no markdown fencing):

{
  "promote": [
    { "content": "Clean universal observation text", "candidate_ids": [1, 3, 7] }
  ],
  "update_existing": [
    { "memory_id": 5, "content": "Updated text incorporating new evidence", "candidate_ids": [2] }
  ],
  "dismiss_existing": [
    { "memory_id": 3, "reason": "No longer supported by recent observations" }
  ],
  "consume_candidate_ids": [1, 2, 3, 4, 5, 7, 8]
}

- \`promote\`: new stable memories to create from candidates
- \`update_existing\`: existing stable memories to rewrite with new evidence
- \`dismiss_existing\`: existing stable memories that are no longer valid
- \`consume_candidate_ids\`: ALL candidate IDs that were reviewed (promoted, merged, or rejected) — they will be deleted from the candidate pool

If no promotions are warranted, return empty arrays. Always consume reviewed candidates so they don't accumulate indefinitely.`;

    let agentSessionId: string | null = null;
    let promptSettled = false;
    const startedAt = Date.now();
    let invocationRecorded = false;
    const recordInvocation = (params: {
        status: "completed" | "failed";
        messages?: unknown[];
        tokens?: TokenTotals;
        providerId?: string;
        modelId?: string;
        error?: unknown;
    }) => {
        if (!args.parentSessionId || invocationRecorded) return;
        invocationRecorded = true;
        recordChildInvocation({
            db: args.db,
            parentSessionId: args.parentSessionId,
            harness: args.hiddenCompletionExecutor?.capabilities.harness ?? "opencode",
            ...(params.tokens ? { tokens: params.tokens } : {}),
            ...(params.providerId ? { providerId: params.providerId } : {}),
            ...(params.modelId ? { modelId: params.modelId } : {}),
            // subagent: "dreamer" + task: "user memories" so the dashboard's
            // dream-run token enrichment (filters subagent='dreamer', GROUP BY
            // task) maps this invocation's tokens to the "user memories" row.
            // The task name MUST match the phase name pushed by the dreamer
            // runner. Mirrors the smart-notes precedent.
            subagent: "dreamer",
            // Canonical v2 task name — MUST match the dream_runs row name
            // (config.task) so the dashboard's task GROUP BY join lines up.
            task: "review-user-memories",
            startedAt,
            status: params.status,
            messages: params.messages,
            attemptedModel: args.model,
            configuredModels: args.fallbackModels,
            error: params.error,
        });
    };
    const leaseKey = args.leaseKey ?? DREAMING_LEASE_KEY;
    const abortController = new AbortController();
    const heartbeat = startLeaseHeartbeat(
        args.db,
        args.holderId,
        leaseKey,
        (reason) => {
            log(`[dreamer] user-memories: lease lost (${reason}) — aborting`);
            abortController.abort();
        },
        args.leaseAcquisition,
    );

    try {
        const remainingBudgetMs = Math.max(0, args.deadline - Date.now());
        if (args.hiddenCompletionExecutor) {
            // Completion-carrier host: the reviewer is a single no-tool prompt, so
            // it runs through the hidden carrier instead of a child session with a
            // tool loop. The carrier rejects a cut-short answer before it is parsed.
            const run = await runHiddenSingleShotPrompt({
                executor: args.hiddenCompletionExecutor,
                parentSessionId: args.parentSessionId,
                sessionDirectory: args.sessionDirectory ?? "",
                agent: DREAMER_REVIEWER_AGENT,
                system: REVIEW_USER_MEMORIES_SYSTEM_PROMPT,
                prompt,
                title: "magic-context-dream-user-memories",
                callContext: "dreamer:user-memories",
                model: args.model,
                fallbackModels: args.fallbackModels,
                language: args.language,
                timeoutMs: remainingBudgetMs,
                signal: abortController.signal,
                metadata: { task: "review-user-memories" },
                parse: parseReviewVerdict,
            });
            promptSettled = true;
            recordInvocation({
                status: "completed",
                messages: run.completion.messages,
                ...(run.completion.messages
                    ? {}
                    : {
                          tokens: run.completion.usage,
                          ...(run.completion.providerId
                              ? { providerId: run.completion.providerId }
                              : {}),
                          ...(run.completion.modelId ? { modelId: run.completion.modelId } : {}),
                      }),
            });
            return applyReviewVerdict(args, leaseKey, run.validated, offered, result);
        }
        const client = args.client;
        if (!client) {
            throw new Error("User memory review needs a client or a completion carrier.");
        }
        const createResponse = await createChildSessionWithFence({
            client,
            db: args.db,
            parentSessionId: args.parentSessionId,
            title: "magic-context-dream-user-memories",
            directory: args.sessionDirectory,
        });
        const created = shared.unwrapSdkAnswer(createResponse, null as { id?: string } | null);
        agentSessionId = typeof created?.id === "string" ? created.id : null;
        if (!agentSessionId) {
            const error = new Error("Could not create user memory review session.");
            recordInvocation({ status: "failed", error });
            throw error;
        }

        log(`[dreamer] user-memories: child session created ${agentSessionId}`);
        const childSessionId = agentSessionId;

        const remainingMs = remainingBudgetMs;
        const reviewRun = await shared.promptSyncWithValidatedOutputRetry(
            client,
            {
                path: { id: childSessionId },
                query: { directory: args.sessionDirectory },
                body: {
                    agent: DREAMER_REVIEWER_AGENT,
                    system: withContentLanguageDirective(
                        REVIEW_USER_MEMORIES_SYSTEM_PROMPT,
                        args.language,
                    ),
                    ...modelBodyField(args.model),
                    // synthetic: true hides the user-memory review prompt from the TUI
                    // subagent pane while still delivering it to the model. See issue #50.
                    parts: [{ type: "text", text: prompt, synthetic: true }],
                },
            },
            {
                // Send without holding a request open for the whole run, so the
                // deadline below is the only timer (see prompt-async-transport.ts).
                transport: shared.createPromptAsyncTransport(client, childSessionId),
                // The executor owns the per-task deadline (config.timeoutMinutes);
                // honor the remaining budget, do NOT silently re-cap at 5 minutes.
                timeoutMs: remainingMs,
                signal: abortController.signal,
                fallbackModels: args.fallbackModels,
                callContext: "dreamer:user-memories",
                fetchOutput: async () => {
                    const messagesResponse = await client.session.messages({
                        path: { id: childSessionId },
                        query: { directory: args.sessionDirectory, limit: 50 },
                    });
                    return shared.unwrapSdkAnswer(messagesResponse, [] as unknown[]);
                },
                validateOutput: (messages) => parseReviewVerdict(newestAssistantText(messages)),
            },
        );
        promptSettled = true;

        recordInvocation({ status: "completed", messages: reviewRun.output });
        return applyReviewVerdict(args, leaseKey, reviewRun.validated, offered, result);
    } catch (error) {
        const errorDescription = describeError(error);
        log(
            `[dreamer] user-memories: review failed: ${errorDescription.brief}`,
            errorDescription.stackHead ? { stackHead: errorDescription.stackHead } : undefined,
        );
        recordInvocation({ status: "failed", error });
        // Rethrow so the executor records this run as failed and the scheduler
        // does NOT advance next_due_at past unprocessed work. A prior silent
        // `return result` reported a successful empty run, skipping the task until
        // its next cron slot (Oracle P1). classifyFailure decides transient vs
        // permanent (lease/timeout/network → hot-retry; parse/validation → wait).
        throw error;
    } finally {
        heartbeat.stop();
        // The carrier branch never opens a child session of its own — it closes
        // its own run — so there is nothing to tear down when no client exists.
        if (args.client) {
            await teardownChildSession({
                client: args.client,
                sessionId: agentSessionId,
                sessionDirectory: args.sessionDirectory,
                promptSettled,
                privacySensitive: true,
                context: "[dreamer] user-memories",
                log,
            });
        }
    }
}

/**
 * Apply one reviewer verdict to the user-memory tables. Shared by both
 * transports so a carrier host and a child-session host write exactly the same
 * rows from the same answer.
 */
function applyReviewVerdict(
    args: ReviewUserMemoriesArgs,
    leaseKey: string,
    parsed: ReviewVerdict,
    offered: { candidateIds: ReadonlySet<number>; memories: ReadonlyMap<number, string> },
    result: ReviewResult,
): ReviewResult {
    // History summaries can add observations while the reviewer is answering. Only
    // IDs in the prompt may be consumed or serve as promotion provenance.
    const offeredCandidates = (ids?: number[]) =>
        (ids ?? []).filter((id) => offered.candidateIds.has(id));
    const promotions = (parsed.promote ?? [])
        .map((p) => ({
            content: p.content?.trim() ?? "",
            candidateIds: offeredCandidates(p.candidate_ids),
        }))
        .filter((p) => p.content.length > 0);
    const updates = (parsed.update_existing ?? [])
        .map((u) => ({
            memoryId: u.memory_id,
            content: u.content?.trim() ?? "",
            candidateIds: offeredCandidates(u.candidate_ids),
        }))
        .filter((u) => u.content.length > 0);
    const dismissals = parsed.dismiss_existing ?? [];

    // Re-check the lease only after BEGIN IMMEDIATE has serialized writers.
    // A lost lease throws so the executor hot-retries instead of recording
    // completion and advancing next_due_at past unprocessed work.
    const written = runLeaseGuardedWrite(args.db, args.holderId, leaseKey, () => {
        for (const promotion of promotions) {
            insertUserMemory(args.db, promotion.content, promotion.candidateIds);
        }

        // The person can edit or remove a line while the reviewer is answering. Its
        // answer is about the text it was shown, so a line that reads differently now
        // stays as the person left it.
        const current = new Map(
            getActiveUserMemories(args.db).map(({ id, content }) => [id, content]),
        );
        const unchanged = (id: number) =>
            current.has(id) && current.get(id) === offered.memories.get(id);
        const merged = updates.filter(
            ({ memoryId, content }) =>
                unchanged(memoryId) && updateUserMemoryContent(args.db, memoryId, content) > 0,
        );
        const dismissed = dismissals.filter(
            ({ memory_id }) => unchanged(memory_id) && dismissUserMemory(args.db, memory_id) > 0,
        );

        // A candidate behind a promotion or merge has been used even when the
        // reviewer forgets to list it for consumption; leaving it in the pool lets
        // the next review promote the same trait again. One whose merge was left out
        // stays for the next review.
        const used = [...promotions, ...merged].flatMap(({ candidateIds }) => candidateIds);
        const leftOut = new Set(
            updates.filter((u) => !merged.includes(u)).flatMap(({ candidateIds }) => candidateIds),
        );
        result.candidatesConsumed = deleteUserMemoryCandidates(args.db, [
            ...new Set([
                ...offeredCandidates(parsed.consume_candidate_ids).filter((id) => !leftOut.has(id)),
                ...used,
            ]),
        ]);

        if (promotions.length > 0 || merged.length > 0 || dismissed.length > 0) {
            bumpProjectUserProfileVersion(args.db);
        }
        return { merged, dismissed };
    });

    result.promoted = promotions.length;
    result.merged = written.merged.length;
    result.dismissed = written.dismissed.length;
    for (const promotion of promotions) {
        log(`[dreamer] user-memories: promoted "${promotion.content.slice(0, 60)}..."`);
    }
    for (const update of written.merged) {
        log(`[dreamer] user-memories: updated memory #${update.memoryId}`);
    }
    for (const dismissal of written.dismissed) {
        log(
            `[dreamer] user-memories: dismissed memory #${dismissal.memory_id} — ${dismissal.reason ?? "no reason"}`,
        );
    }
    if (result.candidatesConsumed > 0) {
        log(`[dreamer] user-memories: consumed ${result.candidatesConsumed} candidate(s)`);
    }

    return result;
}
