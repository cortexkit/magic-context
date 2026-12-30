import {
    type FrozenReasoningPart,
    MERGED_REASONING_PARTS_PREFIX,
    readFrozenMergedReasoningParts,
} from "../../features/magic-context/merged-reasoning-decisions";
import { isMarkerOnlyText } from "../../shared/marker-only-text";
import { createProcessedImageEligibility } from "../../shared/processed-image-eligibility";
import { isRecord } from "../../shared/record-type-guard";
import {
    assistantSendsNothing,
    REASONING_IGNORED_PART_TYPES,
    sendsToolResultMessage,
} from "./assistant-on-wire";
import { flatInlineMedia } from "./image-token-estimate";
import {
    isSentinel,
    makeSentinel,
    makeWholeMessageSentinel,
    modelAcceptsEmptyContent,
    neutralizeWholeMessage,
} from "./sentinel";
import { markServedShapeRepair } from "./served-shape-repair";
import { stripWellFormedLeadingTagPrefix } from "./tag-content-primitives";
import type { MessageLike, ThinkingLikePart } from "./tag-messages";

export { isMarkerOnlyText } from "../../shared/marker-only-text";

const TAG_PREFIX_PATTERN = /^§\d+§\s*/;

// Patterns that identify system-injected messages (notifications, reminders, etc.)
// These should never reach the LLM — they're internal plumbing.
const SYSTEM_INJECTION_PATTERNS = [
    /^<!-- OMO_INTERNAL_INITIATOR -->$/,
    /^<system-reminder>[\s\S]*<\/system-reminder>$/,
    /^\[SYSTEM DIRECTIVE:/,
    /^\[Category\+Skill Reminder\]/,
    /^\[EDIT ERROR - IMMEDIATE ACTION REQUIRED\]/,
    /^\[task CALL FAILED/,
    /^\[EMERGENCY CONTEXT WINDOW WARNING\]/,
];

function isSystemInjectedText(text: string): boolean {
    // Remove §N§ tag prefix that our tagger adds
    const stripped = text.trim().replace(TAG_PREFIX_PATTERN, "").trim();
    if (stripped.length === 0) return false;
    return SYSTEM_INJECTION_PATTERNS.some((pattern) => pattern.test(stripped));
}

/**
 * Neutralize system-injected messages (notifications, reminders, internal markers).
 * These are internal plumbing messages that should never reach the LLM.
 * Only neutralizes messages BEFORE `protectedTailStart` — recent messages in the
 * protected tail may contain actionable info (e.g., background task completion
 * notifications with task IDs the agent needs for background_output).
 *
 * Returns both the count of neutralized messages and the set of their IDs so
 * callers can persist-and-replay the decision across defer passes (cache-safe
 * — OpenCode rebuilds messages from its DB every turn, so the sentinel needs
 * to be re-applied each transform).
 *
 * Cache safety: replaces each matched message's parts with a single empty-text
 * sentinel instead of splicing the message out of the array. Preserves array
 * length so proxy providers that hash message-array structure see a stable
 * prefix. For Anthropic/Bedrock, the provider's upstream filter drops
 * empty-content messages on the wire anyway — same effective behavior, no
 * mid-pipeline array mutation. An OpenCode 2 `system` row on canonical
 * Anthropic is left with no parts instead and omitted when the payload goes
 * back to the host (see `wholeMessageNeutralizationRemoves`).
 */
export function stripSystemInjectedMessages(
    messages: MessageLike[],
    protectedTailStart: number,
    providerID?: string,
    onFirstApplication?: (message: MessageLike, partIndex: number) => void,
): { stripped: number; sentineledIds: string[] } {
    let stripped = 0;
    const sentineledIds: string[] = [];
    for (let i = 0; i < messages.length; i++) {
        // Don't neutralize messages in the protected tail — they may contain
        // actionable info like background task IDs
        if (i >= protectedTailStart) continue;

        const msg = messages[i];
        if (msg.parts.length === 0) continue;

        // Never neutralize user-role messages — they anchor turn boundaries
        // that AI SDK depends on to avoid merging consecutive assistants.
        if (msg.info.role === "user") continue;

        // Skip messages already reduced to a lone sentinel — idempotent on replay
        if (msg.parts.length === 1 && isSentinel(msg.parts[0])) continue;

        let hasContentPart = false;
        let allContentIsSystemInjection = true;

        for (const part of msg.parts) {
            if (!isRecord(part)) continue;
            const partType = part.type as string;

            // Skip metadata parts
            if (METADATA_PART_TYPES.has(partType)) continue;

            // Check for ignored flag (set by sendIgnoredMessage)
            if (part.ignored === true) continue;

            // Tool parts are real content
            if (partType === "tool") {
                allContentIsSystemInjection = false;
                break;
            }

            if (partType === "text" && typeof part.text === "string") {
                hasContentPart = true;
                if (!isSystemInjectedText(part.text)) {
                    allContentIsSystemInjection = false;
                    break;
                }
                continue;
            }

            // Any other content type — keep the message
            allContentIsSystemInjection = false;
            break;
        }

        if (hasContentPart && allContentIsSystemInjection) {
            onFirstApplication?.(msg, 0);
            neutralizeWholeMessage(msg, providerID);
            stripped++;
            if (typeof msg.info.id === "string") sentineledIds.push(msg.info.id);
        }
    }
    return { stripped, sentineledIds };
}

// OpenCode messages can have metadata parts alongside content parts.
// Only text/reasoning/tool/file parts carry content to the model — metadata
// parts are invisible to the LLM. We skip these when deciding if a message
// is nothing but dropped placeholders.
//
// NOTE: `file` is NOT in this set because file parts carry real content
// (pasted images, attached documents, etc.) that reaches the model via a
// provider-specific content block. Treating a file part as metadata would
// risk stripping an image-bearing message if its text part became a dropped
// placeholder, silently destroying the user's visual context.
const METADATA_PART_TYPES = new Set([
    "step-start",
    "step-finish",
    "snapshot",
    "patch",
    "agent",
    "retry",
    "subtask",
    "compaction",
]);

/**
 * Neutralize messages that consist entirely of [dropped §N§] placeholders.
 * These are leftover shells after ctx_reduce drops their content — keeping
 * their original text wastes tokens without providing any value since there
 * is no recall mechanism.
 *
 * User-role messages are NEVER neutralized, even if their only text is a
 * dropped placeholder. Removing (or emptying) a user message between two
 * assistants collapses the turn boundary, which causes the AI SDK's Anthropic
 * adapter to merge consecutive assistants into a single "latest assistant"
 * block containing signed thinking. The merged block's signature no longer
 * matches the original, triggering:
 *   "thinking or redacted_thinking blocks in the latest assistant message
 *    cannot be modified"
 *
 * For user messages whose content the agent wanted to drop, apply-operations
 * emits a `[truncated §N§]` preview instead of a full `[dropped §N§]`, which
 * keeps the shell visible and preserves the turn boundary.
 *
 * Cache safety: replaces matched messages' parts with a single empty-text
 * sentinel instead of splicing the messages out of the array. Preserves array
 * length so proxy providers that hash message-array structure see a stable
 * prefix. For Anthropic/Bedrock, OpenCode's upstream filter drops empty
 * content messages on the wire — same effective behavior, no mid-pipeline
 * array mutation. An OpenCode 2 `system` row on canonical Anthropic is left
 * with no parts instead (see `wholeMessageNeutralizationRemoves`).
 *
 * Returns both count and sentineled IDs so callers can persist-and-replay.
 */
export function stripDroppedPlaceholderMessages(
    messages: MessageLike[],
    providerID?: string,
    onFirstApplication?: (message: MessageLike, partIndex: number) => void,
): {
    stripped: number;
    sentineledIds: string[];
} {
    let stripped = 0;
    const sentineledIds: string[] = [];
    for (let i = 0; i < messages.length; i++) {
        const msg = messages[i];
        if (msg.parts.length === 0) continue;

        // Never neutralize user-role messages — they anchor turn boundaries
        // that AI SDK depends on to avoid merging consecutive assistants.
        if (msg.info.role === "user") continue;

        // Skip messages already reduced to a lone sentinel — idempotent on replay
        if (msg.parts.length === 1 && isSentinel(msg.parts[0])) continue;

        let hasContentPart = false;
        let hasNonDroppedContent = false;

        for (const part of msg.parts) {
            if (!isRecord(part)) {
                hasNonDroppedContent = true;
                break;
            }
            const partType = part.type as string;

            // Skip metadata parts — they don't reach the model
            if (METADATA_PART_TYPES.has(partType)) continue;

            // Tool parts carry content — don't strip messages with tool calls/results
            if (partType === "tool") {
                hasNonDroppedContent = true;
                break;
            }

            // Blank parts and complete markers both qualify; the sentinel below uses
            // empty text only for Anthropic and [dropped] for other providers.
            if (
                (partType === "text" || partType === "reasoning") &&
                typeof part.text === "string"
            ) {
                hasContentPart = true;
                if (part.text.trim().length === 0) continue;
                if (!isMarkerOnlyText(part.text)) {
                    hasNonDroppedContent = true;
                    break;
                }
                continue;
            }

            // Unknown content-carrying part type — don't strip
            hasNonDroppedContent = true;
            break;
        }

        if (hasContentPart && !hasNonDroppedContent) {
            onFirstApplication?.(msg, 0);
            neutralizeWholeMessage(msg, providerID);
            stripped++;
            if (typeof msg.info.id === "string") sentineledIds.push(msg.info.id);
        }
    }
    return { stripped, sentineledIds };
}

/**
 * Replay persisted reasoning clearing on every pass (including defer).
 * Clears reasoning for all messages with tag <= persistedWatermark.
 * This ensures clearing is sticky across passes even when OpenCode
 * rebuilds messages fresh from its own DB.
 */
export function replayClearedReasoning(
    messages: MessageLike[],
    reasoningByMessage: Map<MessageLike, ThinkingLikePart[]>,
    messageTagNumbers: Map<MessageLike, number>,
    persistedWatermark: number,
): number {
    if (persistedWatermark <= 0) return 0;

    let cleared = 0;
    for (const message of messages) {
        const msgTag = messageTagNumbers.get(message) ?? 0;
        if (msgTag === 0 || msgTag > persistedWatermark) continue;

        const parts = reasoningByMessage.get(message);
        if (!parts) continue;

        for (const tp of parts) {
            // A drop may already have rewritten this part to an empty text
            // sentinel; it is no longer reasoning and must stay empty.
            if (tp.type === "text") continue;
            if (tp.thinking !== undefined && tp.thinking !== "[cleared]") {
                tp.thinking = "[cleared]";
                cleared++;
            }
            if (tp.text !== undefined && tp.text !== "[cleared]") {
                tp.text = "[cleared]";
                cleared++;
            }
        }
    }
    return cleared;
}

/**
 * Replay persisted inline thinking stripping on every pass (including defer).
 * Strips inline <thinking> tags for all messages with tag <= persistedWatermark.
 */
export function replayStrippedInlineThinking(
    messages: MessageLike[],
    messageTagNumbers: Map<MessageLike, number>,
    persistedWatermark: number,
    captureRepair = false,
): number {
    if (persistedWatermark <= 0) return 0;
    if (captureRepair)
        captureInlineThinkingRepairs(messages, messageTagNumbers, persistedWatermark);

    let stripped = 0;
    for (const message of messages) {
        if (message.info.role !== "assistant") continue;
        const msgTag = messageTagNumbers.get(message) ?? 0;
        if (msgTag === 0 || msgTag > persistedWatermark) continue;

        for (const part of message.parts) {
            if (!isRecord(part) || part.type !== "text" || typeof part.text !== "string") continue;
            // Both supported opening tags (`<think>` and `<thinking>`) share
            // this prefix, so one native scan can reject clean text before regex.
            if (!part.text.includes("<think")) continue;
            const cleaned = (part.text as string).replace(INLINE_THINKING_PATTERN, "");
            if (cleaned !== part.text) {
                part.text = cleaned;
                stripped++;
            }
        }
    }
    return stripped;
}

export function clearOldReasoning(
    messages: MessageLike[],
    reasoningByMessage: Map<MessageLike, ThinkingLikePart[]>,
    messageTagNumbers: Map<MessageLike, number>,
    cutoff: number,
): number {
    const ageCutoff = cutoff;
    let cleared = 0;

    for (const message of messages) {
        const msgTag = messageTagNumbers.get(message) ?? 0;
        if (msgTag === 0 || msgTag > ageCutoff) continue;

        const parts = reasoningByMessage.get(message);
        if (!parts) continue;

        for (const tp of parts) {
            // A drop may already have rewritten this part to an empty text
            // sentinel; it is no longer reasoning and must stay empty.
            if (tp.type === "text") continue;
            if (tp.thinking !== undefined && tp.thinking !== "[cleared]") {
                tp.thinking = "[cleared]";
                cleared++;
            }
            if (tp.text !== undefined && tp.text !== "[cleared]") {
                tp.text = "[cleared]";
                cleared++;
            }
        }
    }

    return cleared;
}

const CLEARED_REASONING_TYPES = new Set(["thinking", "reasoning"]);

/**
 * Neutralize cleared reasoning parts (those with thinking or text set to
 * "[cleared]" by clearOldReasoning). Replaces them in place with empty-text
 * sentinels so message.parts length stays constant between passes.
 *
 * See strip-structural-noise.ts for the cache-safety rationale. Caller contract:
 * run only when `modelAcceptsEmptyContent(providerID)` is true. OpenCode's
 * canonical Anthropic adapter filters empty text sentinels before the wire;
 * other adapters can forward them as real content blocks.
 */
export function stripClearedReasoning(messages: MessageLike[]): number {
    let stripped = 0;
    for (const message of messages) {
        if (message.info.role !== "assistant") continue;
        for (let i = 0; i < message.parts.length; i++) {
            const part = message.parts[i];
            if (!isRecord(part)) continue;
            const partType = part.type as string;
            if (!CLEARED_REASONING_TYPES.has(partType)) continue;
            // Defense-in-depth: if neither `thinking` nor `text` is present on
            // the part, we cannot tell whether it's a cleared shell — keep it.
            // This protects edge-case thinking shapes (e.g., future providers
            // emitting parts with only a `data` or `signature` field) from
            // being wrongly dropped. Anthropic requires thinking-like blocks in
            // the latest assistant message to be replayed unchanged, and an
            // undefined-fields part cannot be known to be cleared, so it is
            // not safe to strip it.
            if (!("thinking" in part) && !("text" in part)) continue;
            const thinking = "thinking" in part ? (part.thinking as string | undefined) : undefined;
            const text = "text" in part ? (part.text as string | undefined) : undefined;
            const isCleared =
                (thinking === undefined || thinking === "[cleared]") &&
                (text === undefined || text === "[cleared]");
            if (!isCleared) continue;
            message.parts[i] = makeSentinel(part);
            stripped++;
        }
    }
    return stripped;
}

const INLINE_THINKING_PATTERN = /<(?:thinking|think)>[\s\S]*?<\/(?:thinking|think)>\s*/g;

/** Capture replay candidates before the shared postprocess decides its bust permission. */
export function captureInlineThinkingRepairs(
    messages: MessageLike[],
    messageTagNumbers: Map<MessageLike, number>,
    watermark: number,
): void {
    for (const message of messages) {
        const tag = messageTagNumbers.get(message) ?? 0;
        if (message.info.role !== "assistant" || tag <= 0 || tag > watermark) continue;
        for (const [index, part] of message.parts.entries()) {
            if (!isRecord(part) || part.type !== "text" || typeof part.text !== "string") continue;
            const cleaned = part.text.replace(INLINE_THINKING_PATTERN, "");
            if (cleaned !== part.text && !cleaned.trim())
                markServedShapeRepair(message.info, [{ index, text: "[cleared]" }], true);
        }
    }
}

export function stripInlineThinking(
    messages: MessageLike[],
    messageTagNumbers: Map<MessageLike, number>,
    cutoff: number,
    captureRepair = false,
): number {
    const ageCutoff = cutoff;
    if (captureRepair) captureInlineThinkingRepairs(messages, messageTagNumbers, cutoff);
    let stripped = 0;

    for (const message of messages) {
        if (message.info.role !== "assistant") continue;
        const msgTag = messageTagNumbers.get(message) ?? 0;
        if (msgTag === 0 || msgTag > ageCutoff) continue;

        for (const part of message.parts) {
            if (!isRecord(part) || part.type !== "text" || typeof part.text !== "string") continue;
            const cleaned = (part.text as string).replace(INLINE_THINKING_PATTERN, "");
            if (cleaned !== part.text) {
                part.text = cleaned;
                stripped++;
            }
        }
    }
    return stripped;
}

// Every part type that becomes an Anthropic thinking/redacted_thinking block
// on the wire. OpenCode's internal "reasoning" gets converted by @ai-sdk
// into a thinking block, while "thinking" and "redacted_thinking" are the
// wire-format types (seen on opus-4.7 with interleaved thinking). All three
// must be considered when deciding which to keep/strip so the merged
// Anthropic block ends with thinking at position 0 and at most one present.
const REASONING_PART_TYPES = new Set(["reasoning", "thinking", "redacted_thinking"]);

function hasReasoningReplayContent(message: MessageLike): boolean {
    return message.parts.some((part) => {
        if (!isRecord(part) || part.ignored === true) return false;
        const type = typeof part.type === "string" ? part.type : "";
        if (REASONING_IGNORED_PART_TYPES.has(type)) return false;
        return type !== "text" || typeof part.text !== "string" || part.text.trim().length > 0;
    });
}

/**
 * Ids of every assistant that still sends a thinking-like part, oldest first.
 * Binding recovery strips all of them: after a prefix edit Anthropic rejects
 * every signed block past the edit, and removing all blocks is always valid.
 * That includes the newest assistant even when it holds an open tool round.
 */
export function findReasoningBearingAssistantIds(messages: MessageLike[]): string[] {
    const ids = new Set<string>();
    for (const message of messages) {
        if (message.info.role !== "assistant") continue;
        const id = message.info.id;
        if (typeof id !== "string" || id.length === 0) continue;
        if (
            message.parts.some(
                (part) => isRecord(part) && REASONING_PART_TYPES.has(String(part.type)),
            )
        ) {
            ids.add(id);
        }
    }
    return [...ids];
}

export function findLatestAssistantReasoningMutationExemptMessage(
    messages: MessageLike[],
): MessageLike | undefined {
    for (let index = messages.length - 1; index >= 0; index -= 1) {
        const message = messages[index];
        if (message.info.role === "assistant" && hasReasoningReplayContent(message)) return message;
    }
    return undefined;
}

interface MergedReasoningStripPlan {
    message: MessageLike;
    stripIndices: number[];
}

/**
 * Which assistant messages count as one run, that is, as one message to
 * Anthropic, which accepts thinking only at its start.
 *
 * - `served`: judged on what the host sends. A tool result goes out as a
 *   message of its own, so a message that still sends a call ends its run, and
 *   a row that sends nothing is passed over. Every new choice uses this.
 * - `listed`: judged on the roles in the message list alone, in which a whole
 *   tool loop looks like one run. Older versions chose this way and saved only
 *   the message id, not the parts, so replaying such an id has to repeat the
 *   same judgement. Anything else would change bytes that are already cached.
 */
type AssistantRunRule = "served" | "listed";

function planMergedAssistantReasoningStrip(
    runRule: AssistantRunRule,
    messages: MessageLike[],
    mutationExemptMessage?: MessageLike,
    frozenMessageIds?: ReadonlySet<string>,
    protectedMessages?: ReadonlySet<MessageLike>,
): MergedReasoningStripPlan[] {
    const plan: MergedReasoningStripPlan[] = [];
    let prevRole: string | undefined;
    // Whether the run already sends something other than thinking.
    let otherPartInRun = false;

    for (const message of messages) {
        const role = message.info.role;

        if (role !== "assistant") {
            prevRole = role;
            continue;
        }
        if (runRule === "served" && assistantSendsNothing(message)) continue;
        // The role the next message in the list finds in front of it.
        const roleBehind = runRule === "served" && sendsToolResultMessage(message) ? "tool" : role;

        const firstInRun = prevRole !== "assistant";
        if (firstInRun) otherPartInRun = false;
        prevRole = roleBehind;

        // Determine which thinking parts to KEEP: those in front of the run's
        // first other part. A model can open its answer with several thinking
        // blocks, and Anthropic accepts them all there. The `listed` rule keeps
        // only the first of them, and only in the run's first message (see
        // `AssistantRunRule` for why it must not change).
        //
        // Sentinels (from stripStructuralNoise and other in-place strips) are
        // `{type:"text", text:""}` and occupy positions previously held by
        // structural-noise parts. They are invisible on the wire (OpenCode's
        // provider transform drops empty text), so they must not count as the
        // run's first other part — otherwise thinking that leads the served
        // message is stripped for a part that is never sent.
        const keep = new Set<number>();
        if (runRule === "served" ? !otherPartInRun : firstInRun) {
            for (let i = 0; i < message.parts.length; i++) {
                const part = message.parts[i];
                if (!isRecord(part)) continue;
                const partType = part.type as string;
                if (
                    REASONING_IGNORED_PART_TYPES.has(partType) &&
                    // OpenCode 2 sends a compaction part as a block of its own.
                    (runRule === "listed" || partType !== "compaction")
                )
                    continue;
                if (part.ignored === true) continue;
                if (isSentinel(part)) continue;
                // Anthropic has already accepted newest assistants with a leading
                // whitespace block before thinking. Treat that wire-invisible text
                // like a sentinel so losing newest status does not change the rule.
                if (
                    partType === "text" &&
                    typeof part.text === "string" &&
                    part.text.trim() === ""
                ) {
                    continue;
                }
                if (!REASONING_PART_TYPES.has(partType)) {
                    otherPartInRun = true;
                    break;
                }
                keep.add(i);
                if (runRule === "listed") break;
            }
        }

        if (
            protectedMessages?.has(message) ||
            message === mutationExemptMessage ||
            frozenMessageIds?.has(message.info.id ?? "")
        )
            continue;

        const stripIndices: number[] = [];
        for (let i = 0; i < message.parts.length; i++) {
            const part = message.parts[i];
            if (!isRecord(part)) continue;
            if (!REASONING_PART_TYPES.has(part.type as string)) continue;
            if (part.cache_control !== undefined) continue;
            if (!keep.has(i)) stripIndices.push(i);
        }
        if (stripIndices.length > 0) plan.push({ message, stripIndices });
    }

    return plan;
}

export type TrailingBlankDecision = "keep" | `keep:${number}` | "strip";
export type TrailingBlankSourceDecisions = ReadonlyMap<string, TrailingBlankDecision>;

const MAX_FROZEN_TRAILING_BLANKS = 10_000;
const CANONICAL_BLANK_PART = { type: "text", text: "" } as const;

function isSentinelInvisibleTextPart(part: unknown): boolean {
    return (
        isRecord(part) &&
        part.type === "text" &&
        typeof part.text === "string" &&
        stripWellFormedLeadingTagPrefix(part.text).trim() === ""
    );
}

function isCanonicalBlankPart(part: unknown): boolean {
    return (
        isRecord(part) && Object.keys(part).length === 2 && part.type === "text" && part.text === ""
    );
}

function trailingBlankKeepCount(decision: TrailingBlankDecision): number | undefined {
    if (decision === "keep") return 1;
    if (!decision.startsWith("keep:")) return undefined;
    const countText = decision.slice("keep:".length);
    if (!/^[1-9]\d*$/.test(countText)) return undefined;
    const count = Number(countText);
    return Number.isSafeInteger(count) && count > 0 && count <= MAX_FROZEN_TRAILING_BLANKS
        ? count
        : undefined;
}

function trailingBlankDecisionForMessage(
    message: MessageLike,
): readonly [string, TrailingBlankDecision] | undefined {
    const id = message.info.id;
    if (message.info.role !== "assistant" || typeof id !== "string" || id.length === 0) {
        return undefined;
    }
    let trailingCount = 0;
    while (
        trailingCount < message.parts.length &&
        isSentinelInvisibleTextPart(message.parts[message.parts.length - trailingCount - 1])
    ) {
        trailingCount += 1;
    }
    if (trailingCount > MAX_FROZEN_TRAILING_BLANKS && trailingCount < message.parts.length) {
        return undefined;
    }
    const decision: TrailingBlankDecision =
        message.parts.length === 0 || trailingCount === message.parts.length
            ? "keep"
            : trailingCount === 0
              ? "strip"
              : trailingCount === 1
                ? "keep"
                : `keep:${trailingCount}`;
    return [id, decision];
}

/** Capture trailing-blank shapes before Magic Context can insert synthetic parts. */
export function snapshotTrailingBlankSourceDecisions(
    messages: readonly MessageLike[],
): Map<string, TrailingBlankDecision> {
    const decisions = new Map<string, TrailingBlankDecision>();
    for (const message of messages) {
        const observed = trailingBlankDecisionForMessage(message);
        if (observed) decisions.set(...observed);
    }
    return decisions;
}

/**
 * Capture the representation served for each assistant before a provider can append
 * a late blank. A newest keep may refresh to another keep count or demote to strip,
 * but an established strip is absorbing. A harness blank that arrives after the first
 * serve is therefore stripped forever, keeping the suffix monotonic from streaming
 * through completion and historical replay. Once a later assistant appears, the last
 * served choice is immutable.
 *
 * Production callers supply sourceDecisions captured from the unmodified harness
 * input. That prevents sentinels, canonical blanks, and synthetic messages added by
 * Magic Context from becoming self-replaying observations.
 */
export function findTrailingBlankDecisionCandidates(
    messages: MessageLike[],
    frozenDecisions: ReadonlyMap<string, TrailingBlankDecision>,
    options?: {
        refreshMessageId?: string;
        sourceDecisions?: TrailingBlankSourceDecisions;
    },
): Array<readonly [string, TrailingBlankDecision]> {
    const observedDecisions =
        options?.sourceDecisions ?? snapshotTrailingBlankSourceDecisions(messages);
    const visibleIds = new Set(
        messages.flatMap((message) =>
            typeof message.info.id === "string" ? [message.info.id] : [],
        ),
    );
    const decisions: Array<readonly [string, TrailingBlankDecision]> = [];
    for (const [id, decision] of observedDecisions) {
        if (!visibleIds.has(id)) continue;
        const frozen = frozenDecisions.get(id);
        if (
            frozen !== undefined &&
            (id !== options?.refreshMessageId || frozen === decision || frozen === "strip")
        ) {
            continue;
        }
        decisions.push([id, decision]);
    }
    return decisions;
}

/**
 * Replay persisted choices after all other message mutations. Keep decisions
 * preserve the canonical blank suffix first served for that message; strip decisions
 * remove a blank suffix unless that would expose terminal reasoning. Applying strip
 * while the assistant is newest keeps its suffix unchanged from streaming, which has
 * no step-finish sentinel, through completion and later historical replays.
 */
export function applyFrozenTrailingBlankDecisions(
    messages: MessageLike[],
    frozenDecisions: ReadonlyMap<string, TrailingBlankDecision>,
): number {
    let mutations = 0;
    for (let messageIndex = 0; messageIndex < messages.length; messageIndex += 1) {
        let message = messages[messageIndex];
        const id = message.info.id;
        if (message.info.role !== "assistant" || typeof id !== "string") continue;
        const decision = frozenDecisions.get(id);
        if (!decision) continue;

        let lastMeaningfulIndex = message.parts.length - 1;
        while (
            lastMeaningfulIndex >= 0 &&
            isSentinelInvisibleTextPart(message.parts[lastMeaningfulIndex])
        ) {
            lastMeaningfulIndex -= 1;
        }

        const replaceParts = (start: number, deleteCount: number, insertBlankCount: number) => {
            // OpenCode owns the hook's message objects. Copy the message and parts
            // array before a length-changing splice so normalization cannot delete
            // parts from another observer of the live request object graph.
            message = { ...message, parts: [...message.parts] };
            messages[messageIndex] = message;
            message.parts.splice(
                start,
                deleteCount,
                ...Array.from({ length: insertBlankCount }, () => ({ ...CANONICAL_BLANK_PART })),
            );
        };

        if (lastMeaningfulIndex < 0) {
            if (message.parts.length === 0) continue;
            if (message.parts.length !== 1 || !isCanonicalBlankPart(message.parts[0])) {
                mutations += Math.max(1, message.parts.length);
                replaceParts(0, message.parts.length, 1);
            }
            continue;
        }

        const trailingCount = message.parts.length - lastMeaningfulIndex - 1;
        const keepCount = trailingBlankKeepCount(decision);
        if (keepCount !== undefined) {
            // A keep decision may stabilize a blank suffix that the harness supplied,
            // but it must never recreate missing bytes. If a formerly present blank is
            // absent now, accepting this pass's cache bust prevents an insert-observe-
            // keep loop from manufacturing that blank forever.
            if (trailingCount === 0) continue;
            const blankIndex = lastMeaningfulIndex + 1;
            const suffixIsCanonical =
                trailingCount === keepCount &&
                message.parts.slice(blankIndex).every(isCanonicalBlankPart);
            if (!suffixIsCanonical) {
                mutations += Math.max(1, trailingCount, keepCount);
                replaceParts(blankIndex, trailingCount, keepCount);
            }
            continue;
        }

        if (trailingCount === 0) continue;
        const lastMeaningfulPart = message.parts[lastMeaningfulIndex];
        if (
            isRecord(lastMeaningfulPart) &&
            REASONING_PART_TYPES.has(lastMeaningfulPart.type as string)
        ) {
            const blankIndex = lastMeaningfulIndex + 1;
            if (trailingCount !== 1 || !isCanonicalBlankPart(message.parts[blankIndex])) {
                mutations += Math.max(1, trailingCount);
                replaceParts(blankIndex, trailingCount, 1);
            }
            continue;
        }
        mutations += trailingCount;
        replaceParts(lastMeaningfulIndex + 1, trailingCount, 0);
    }
    return mutations;
}

/**
 * Find the stable assistant message ids whose reasoning the current merge rule
 * would neutralize. The caller freezes these ids only on a cache-busting pass;
 * replay uses the persisted set instead of rerunning membership detection.
 */
export function findMergedReasoningStripCandidateIds(
    messages: MessageLike[],
    providerID?: string,
    options?: { mutationExemptMessage?: MessageLike; protectedMessages?: ReadonlySet<MessageLike> },
): string[] {
    if (providerID !== "anthropic") return [];

    const ids = new Set<string>();
    for (const entry of planMergedAssistantReasoningStrip(
        "served",
        messages,
        options?.mutationExemptMessage,
    )) {
        const id = entry.message.info.id;
        if (typeof id === "string" && id.length > 0) ids.add(id);
    }
    return [...ids];
}

/**
 * Work around @ai-sdk/anthropic's groupIntoBlocks behavior plus opus-4.7's
 * strict thinking-block position validation.
 *
 * Two structural sources of invalid payloads exist, both triggering:
 *   "thinking or redacted_thinking blocks in the latest assistant message
 *    cannot be modified. These blocks must remain as they were in the
 *    original response."
 *
 * (1) ACROSS assistants: @ai-sdk/anthropic's groupIntoBlocks merges
 *     assistant messages with no user or tool message between them on the wire
 *     into one Anthropic assistant block. Each source assistant's signed
 *     reasoning gets emitted as its own thinking block — the merged block
 *     ends up with thinking INTERLEAVED between text/tool_use. The steps of a
 *     tool loop are not merged: the host sends each step's tool results as a
 *     message between two steps.
 *
 * (2) WITHIN ONE assistant: opus-4.7 with interleaved thinking produces
 *     multiple reasoning parts in a single OpenCode assistant message
 *     (observed: up to 12 reasoning parts per message). AI SDK passes each
 *     through verbatim, again producing interleaved thinking.
 *
 * Both cases can coexist. The only layout opus-4.7 reliably accepts is:
 *   [thinking blocks (optional)] followed by text/tool_use only.
 *
 * Rule enforced here:
 *   - For each run of assistant messages (see `AssistantRunRule`), keep the
 *     reasoning parts in front of the run's first other part that is sent,
 *     and strip every reasoning part behind it.
 *   - Leave a supplied mutation-exempt assistant byte-identical. OpenCode
 *     uses this for the newest assistant because Anthropic requires its signed
 *     thinking and redacted-thinking blocks to be replayed unchanged.
 *   - When frozenMessageIds is supplied, mutate only those persisted ids. An
 *     empty set therefore performs replay without first-applying new candidates.
 *
 * Trade-off: where a run does hold several messages, for example after a
 * dropped tool call left nothing between two steps, the model loses the
 * reasoning of every message behind the first text or call.
 *
 * Upstream bug (track with smart note #38, remove this workaround when
 * fixed): @ai-sdk/anthropic's groupIntoBlocks +
 * convert-to-anthropic-messages-prompt.ts (case 'assistant'). Same class
 * fixed for Bedrock in vercel/ai#13583/#13972.
 */
export function stripReasoningFromAssistantIds(
    messages: MessageLike[],
    providerID: string | undefined,
    messageIds: ReadonlySet<string>,
    protectedMessages?: ReadonlySet<MessageLike>,
): number {
    if (messageIds.size === 0) return 0;
    const emptySentinels = modelAcceptsEmptyContent(providerID);
    let stripped = 0;
    for (const message of messages) {
        if (protectedMessages?.has(message)) continue;
        const id = message.info.id;
        if (typeof id !== "string" || !messageIds.has(id)) continue;
        for (let index = 0; index < message.parts.length; index += 1) {
            const part = message.parts[index];
            if (!isRecord(part) || !REASONING_PART_TYPES.has(String(part.type))) continue;
            if (emptySentinels) {
                message.parts[index] = makeSentinel(part);
            } else {
                // Cloud and custom adapters may forward empty blocks instead of filtering them.
                message.parts.splice(index, 1);
                index -= 1;
            }
            stripped += 1;
        }
        if (message.parts.length === 0) message.parts.push(makeWholeMessageSentinel(providerID));
    }
    return stripped;
}

/**
 * Record which reasoning parts to remove before first application. Also retain
 * the plain message id for older readers that do not understand part selections.
 *
 * A message that has only the plain id saved was chosen by an older version.
 * It gets the parts its replay removes anyway, so the saved choice from then on
 * no longer depends on the messages around it and its bytes stay the same.
 */
export function findMergedReasoningStripDecisions(
    messages: MessageLike[],
    providerID: string | undefined,
    frozenIds: ReadonlySet<string>,
    options?: { mutationExemptMessage?: MessageLike; protectedMessages?: ReadonlySet<MessageLike> },
): string[] {
    if (providerID !== "anthropic") return [];
    const frozenParts = readFrozenMergedReasoningParts(frozenIds);
    const decisions: string[] = [];
    const chosenByOlderVersion = (message: MessageLike): boolean => {
        const id = message.info.id;
        return typeof id === "string" && frozenIds.has(id) && !frozenParts.has(id);
    };
    const plan = (runRule: AssistantRunRule) =>
        planMergedAssistantReasoningStrip(
            runRule,
            messages,
            options?.mutationExemptMessage,
            new Set(frozenParts.keys()),
            options?.protectedMessages,
        );
    for (const entry of [
        ...plan("served").filter(({ message }) => !chosenByOlderVersion(message)),
        ...(messages.some(chosenByOlderVersion)
            ? plan("listed").filter(({ message }) => chosenByOlderVersion(message))
            : []),
    ]) {
        const id = entry.message.info.id;
        if (typeof id !== "string" || id.length === 0 || frozenParts.has(id)) continue;
        const parts = entry.stripIndices.map((index) => {
            const part = entry.message.parts[index];
            return isRecord(part) && typeof part.id === "string" ? part.id : index;
        });
        decisions.push(id, MERGED_REASONING_PARTS_PREFIX + JSON.stringify([id, parts]));
    }
    return decisions;
}

export function stripReasoningFromMergedAssistants(
    messages: MessageLike[],
    providerID?: string,
    options?: {
        mutationExemptMessage?: MessageLike;
        frozenMessageIds?: ReadonlySet<string>;
        /**
         * `readFrozenMergedReasoningParts(frozenMessageIds)` and its key set,
         * when the caller already decoded them. A caller that strips one message
         * at a time passes these so each call does not decode every frozen
         * decision again. They must describe the same `frozenMessageIds`.
         */
        frozenParts?: ReadonlyMap<string, readonly FrozenReasoningPart[]>;
        frozenPartMessageIds?: ReadonlySet<string>;
        protectedMessages?: ReadonlySet<MessageLike>;
        restoreMessages?: ReadonlySet<MessageLike>;
    },
): number {
    // Anthropic-only workaround for @ai-sdk/anthropic's groupIntoBlocks
    // index-0-thinking rule. openai-compatible providers like Kimi/
    // Moonshot enforce the opposite invariant (every tool-call assistant
    // must have non-empty `reasoning_content`), so the strip would
    // trigger 400 "reasoning_content is missing" there. See call site
    // in transform.ts for the full rationale.
    if (providerID !== "anthropic") return 0;

    let stripped = 0;
    const frozenParts =
        options?.frozenParts ??
        readFrozenMergedReasoningParts(options?.frozenMessageIds ?? new Set());
    // Replay the exact persisted selection without reconsidering adjacency.
    // Dropping empty preceding assistants can make a stripped thinking part
    // look eligible to keep on the next request. Only legacy bare ids still
    // use that layout-dependent rule, preserving their pre-deployment bytes.
    for (const message of messages) {
        if (message.info.role !== "assistant" || options?.restoreMessages?.has(message)) continue;
        const parts = frozenParts.get(message.info.id ?? "");
        if (!parts) continue;
        for (let index = 0; index < message.parts.length; index += 1) {
            const part = message.parts[index];
            if (!isRecord(part) || !REASONING_PART_TYPES.has(String(part.type))) continue;
            if (!parts.includes(index) && !(typeof part.id === "string" && parts.includes(part.id)))
                continue;
            message.parts[index] = makeSentinel(part);
            stripped++;
        }
    }
    // With saved ids this loop only replays the ones an older version saved
    // without their parts, by the rule that version chose them with, rather than
    // stripping a sibling it had kept on a pass that must not change cached
    // bytes. Without saved ids it is a new choice over the whole list.
    // Active-turn protection applies to first selection, not frozen replay.
    // An anchored recovery may explicitly retain the rejected turn's originals.
    for (const entry of planMergedAssistantReasoningStrip(
        options?.frozenMessageIds ? "listed" : "served",
        messages,
        options?.mutationExemptMessage,
        options?.frozenPartMessageIds ?? new Set(frozenParts.keys()),
        options?.frozenMessageIds ? options.restoreMessages : options?.protectedMessages,
    )) {
        if (options?.frozenMessageIds) {
            const id = entry.message.info.id;
            if (typeof id !== "string" || !options.frozenMessageIds.has(id)) continue;
        }
        // Replace in place with empty-text sentinels so message.parts length
        // stays stable. OpenCode filters these sentinels from Anthropic's wire.
        for (const index of entry.stripIndices) {
            entry.message.parts[index] = makeSentinel(entry.message.parts[index]);
            stripped++;
        }
    }

    return stripped;
}

export interface StripProcessedImagesResult {
    stripped: number;
    newlyStrippedIds: string[];
}

// Remember which empty text parts replaced images, without adding metadata to
// serialized messages. Message ids and part indices survive message copies made
// later in the transform. Replaying saved image markers rebuilds this per-pass map.
const emptyImageParts = new WeakMap<readonly MessageLike[], Map<string, Set<number>>>();

export function getEmptyImageParts(
    messages: readonly MessageLike[],
): ReadonlyMap<string, ReadonlySet<number>> {
    return emptyImageParts.get(messages) ?? new Map();
}

function imageOmissionBreaksStructure(
    messages: MessageLike[],
    index: number,
    omitted: ReadonlySet<number>,
): boolean {
    let before = index - 1;
    let after = index + 1;
    while (omitted.has(before)) before--;
    while (omitted.has(after)) after++;
    const previous = messages[before];
    const next = messages[after];
    return previous !== undefined && next !== undefined && previous.info.role === next.info.role;
}

/**
 * Remove answered inline images older than content already dropped from the
 * transcript. Tags number transcript content in order; the watermark is the
 * largest tag number marked dropped. First replacements require permission to
 * rewrite the cached conversation prefix, since removing image bytes invalidates
 * that cache. Persist ids and marker text before applying any replacement.
 * Later passes replay those decisions without consulting the moving age boundary or
 * current provider, so growing history cannot silently change cached bytes.
 *
 * User images prefer empty text on Anthropic and `[image stripped]` elsewhere.
 * New empty forms retain a non-empty separator if omitting the row would join
 * same-role neighbors or disturb a tool arc. Historical forms replay unchanged.
 * Tool attachments always put non-empty markers in the result's text output,
 * because the attachment array admits files only and a result must not be empty.
 */
export function stripProcessedImages(
    messages: MessageLike[],
    frozenIds: Set<string>,
    options: {
        detect: boolean;
        watermark: number;
        messageTagNumbers: Map<MessageLike, number>;
        protectedCutoff?: number | null;
        contextPercentage?: number;
        /** Marker for newly discovered ids only; legacy frozen ids keep empty sentinels. */
        replacementText?: "" | "[image stripped]";
        /** Stored text takes precedence if another process already persisted the same id. */
        frozenMarkers?: ReadonlyMap<string, "" | "[image stripped]">;
        /** Per-tool result exemptions still block stripping when emergency cleanup waives recency protection. */
        protectedMessageIds?: ReadonlySet<string>;
        /** Commit new replay IDs before changing bytes; false leaves new images intact. */
        persistNewIds?: (
            ids: readonly string[],
            markers: ReadonlyMap<string, "" | "[image stripped]">,
        ) => boolean;
        /** Reports only first strips, never restoring an already frozen image. */
        onFirstApplication?: (message: MessageLike, partIndex: number) => void;
    },
): StripProcessedImagesResult {
    const omissions = new Map<string, Set<number>>();
    emptyImageParts.set(messages, omissions);
    const { detect, messageTagNumbers } = options;
    const eligibility = createProcessedImageEligibility(messages, messageTagNumbers, options);
    let stripped = 0;
    const newlyStrippedIds: string[] = [];
    const planned: {
        message: MessageLike;
        partIndex: number;
        firstApplication: boolean;
        tool: boolean;
    }[] = [];
    const newMarkers = new Map<string, "" | "[image stripped]">();
    let hasAssistantResponse = false;

    for (let i = messages.length - 1; i >= 0; i--) {
        const msg = messages[i];
        const answered = hasAssistantResponse;
        if (msg.info.role === "assistant") {
            hasAssistantResponse = true;
        }
        if (msg.info.role !== "user" && msg.info.role !== "assistant") {
            continue;
        }

        const id = typeof msg.info.id === "string" ? msg.info.id : undefined;
        const inFrozen = id !== undefined && frozenIds.has(id);
        const isNewDetection =
            !inFrozen &&
            detect &&
            answered &&
            id !== undefined &&
            eligibility.mayStrip(msg) &&
            !options.protectedMessageIds?.has(id);

        if (!inFrozen && !isNewDetection) {
            continue;
        }

        let touchedThisMsg = false;
        for (let j = 0; j < msg.parts.length; j++) {
            const part = msg.parts[j];
            const tool =
                msg.info.role === "assistant" &&
                isRecord(part) &&
                part.type === "tool" &&
                isRecord(part.state) &&
                part.state.status === "completed";
            const images =
                tool &&
                isRecord(part) &&
                isRecord(part.state) &&
                Array.isArray(part.state.attachments)
                    ? part.state.attachments
                    : msg.info.role === "user"
                      ? [part]
                      : [];
            if (images.some(isProcessedImagePart)) {
                planned.push({
                    message: msg,
                    partIndex: j,
                    firstApplication: isNewDetection,
                    tool,
                });
                touchedThisMsg = true;
            }
        }
        if (touchedThisMsg && isNewDetection && id !== undefined) {
            newlyStrippedIds.push(id);
            newMarkers.set(
                id,
                msg.info.role === "assistant"
                    ? "[image stripped]"
                    : (options.replacementText ?? ""),
            );
        }
    }

    const imageIndices = new Map<MessageLike, Set<number>>();
    for (const { message, partIndex, tool } of planned) {
        if (tool) continue;
        const indices = imageIndices.get(message) ?? new Set<number>();
        indices.add(partIndex);
        imageIndices.set(message, indices);
    }
    const emptiedRows = new Set<number>();
    const newEmptyRows: { index: number; id: string }[] = [];
    for (let index = 0; index < messages.length; index++) {
        const message = messages[index];
        if (
            message.parts.every(
                (part) => isRecord(part) && part.type === "text" && part.text === "",
            )
        )
            emptiedRows.add(index);
        const id = message.info.id;
        const indices = imageIndices.get(message);
        if (!id || !indices) continue;
        const marker = options.frozenMarkers?.get(id) ?? newMarkers.get(id) ?? "";
        // Only an image/text-only user row can disappear. Any tool call or
        // result keeps the row alive, so image omission cannot delete a pair.
        if (
            marker !== "" ||
            !message.parts.every(
                (part, partIndex) =>
                    indices.has(partIndex) ||
                    (isRecord(part) && part.type === "text" && part.text === ""),
            )
        )
            continue;
        if (newMarkers.has(id)) newEmptyRows.push({ index, id });
        else emptiedRows.add(index);
    }
    for (const { index, id } of newEmptyRows) {
        if (imageOmissionBreaksStructure(messages, index, emptiedRows))
            newMarkers.set(id, "[image stripped]");
        else emptiedRows.add(index);
    }

    const persisted =
        newlyStrippedIds.length === 0 ||
        options.persistNewIds?.(newlyStrippedIds, newMarkers) !== false;
    if (!persisted) newlyStrippedIds.length = 0;
    for (const { message, partIndex, firstApplication, tool } of planned) {
        if (firstApplication && !persisted) continue;
        if (firstApplication) options.onFirstApplication?.(message, partIndex);
        const marker = tool
            ? "[image stripped]"
            : (options.frozenMarkers?.get(message.info.id ?? "") ??
              (firstApplication ? newMarkers.get(message.info.id ?? "") : "") ??
              "");
        const original = message.parts[partIndex];
        if (
            tool &&
            isRecord(original) &&
            isRecord(original.state) &&
            Array.isArray(original.state.attachments)
        ) {
            const attachments = original.state.attachments;
            const count = attachments.filter(isProcessedImagePart).length;
            const output = typeof original.state.output === "string" ? original.state.output : "";
            // Attachments only admit files. Put non-empty replacement text in the
            // tool's output, retaining non-image files and the call/result pairing.
            message.parts[partIndex] = {
                ...original,
                state: {
                    ...original.state,
                    output: [output, ...Array<string>(count).fill(marker)]
                        .filter(Boolean)
                        .join("\n"),
                    attachments: attachments.filter((part) => !isProcessedImagePart(part)),
                },
            };
            stripped += count;
        } else {
            message.parts[partIndex] = { ...makeSentinel(original), text: marker };
            if (marker === "" && message.info.id) {
                const indices = omissions.get(message.info.id) ?? new Set<number>();
                indices.add(partIndex);
                omissions.set(message.info.id, indices);
            }
            stripped++;
        }
    }

    return { stripped, newlyStrippedIds };
}

function isProcessedImagePart(part: unknown): boolean {
    if (!isRecord(part)) return false;
    const flat = flatInlineMedia(part);
    if (flat) return isLargeInlineImage(flat.mediaType, flat.data.length);
    // The OpenCode 2 host validates media using its own Media.Asset class.
    // Inspect inline bytes without cloning: unchanged assets must retain their
    // class identity, while stripped parts become ordinary text content.
    if (part.type === "media" && isRecord(part.media)) {
        const { source, mediaType } = part.media;
        const inlineLength = isRecord(source)
            ? source.type === "base64" && typeof source.data === "string"
                ? source.data.length
                : source.type === "bytes" && source.data instanceof Uint8Array
                  ? Math.ceil(source.data.byteLength / 3) * 4
                  : 0
            : 0;
        return isLargeInlineImage(mediaType, inlineLength);
    }
    return (
        part.type === "file" &&
        typeof part.mime === "string" &&
        part.mime.startsWith("image/") &&
        typeof part.url === "string" &&
        part.url.startsWith("data:") &&
        part.url.length > 200
    );
}

function isLargeInlineImage(mediaType: unknown, length: number): boolean {
    return (
        typeof mediaType === "string" &&
        mediaType.startsWith("image/") &&
        length > 0 &&
        length + `data:${mediaType};base64,`.length > 200
    );
}
