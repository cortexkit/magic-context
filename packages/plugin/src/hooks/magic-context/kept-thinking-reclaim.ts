import {
    EMERGENCY_MIN_ACHIEVABLE_RECLAIM_TOKENS,
    UNREQUESTED_REBUILD_MIN_WINDOW_SHARE,
} from "./emergency-drop";
import { estimateTokens } from "./read-session-formatting";
import { stepReasoningTokens } from "./signed-thinking-hold";

/**
 * When a pass removes all kept thinking to make room, although nothing else in
 * the request changes.
 *
 * On a prefix-bound model (see `isPrefixBoundThinkingModel`) kept thinking
 * otherwise leaves only together with an edit in front of it. A long tool loop
 * can consist almost entirely of its own thinking, with no tool output worth
 * dropping: then no such edit ever comes, and the request grows until the
 * provider refuses it. So in the force band kept thinking counts as reclaimable
 * once dropping tool output alone cannot reach the emergency target.
 */
export interface KeptThinkingReclaimInput {
    /** The provider refused the previous request for its size. */
    sizeRefused: boolean;
    /** The emergency tool drop ran and could not reach its target (`targetOutOfReach`). */
    toolDropsMissTarget: boolean;
    /** The usage reading the pass works from, in percent. */
    usagePercentage: number;
    /**
     * A primary session's summary is running, waiting to be served, or allowed
     * on the next pass. Its rebuild removes the thinking anyway, so below 95%
     * the pass waits for it. Always false for a subagent, which has none.
     */
    summaryCanCome: boolean;
    usableWindow: number;
    /** Provider tokens of the thinking the request still carries. */
    keptThinkingTokens: () => number;
}

export function keptThinkingReclaim(
    input: KeptThinkingReclaimInput,
): { tokens: number; cause: string } | null {
    if (!input.sizeRefused) {
        if (!input.toolDropsMissTarget) return null;
        if (input.summaryCanCome && input.usagePercentage < 95) return null;
    }
    const tokens = Math.round(input.keptThinkingTokens());
    // The minimum any rewrite nobody asked for has to free. Without it a session
    // that stays in the band for other reasons would lose the thinking of its
    // newest step on every request. After a refusal every token counts.
    const minimum = input.sizeRefused
        ? 1
        : Math.max(
              EMERGENCY_MIN_ACHIEVABLE_RECLAIM_TOKENS,
              input.usableWindow * UNREQUESTED_REBUILD_MIN_WINDOW_SHARE,
          );
    if (tokens < minimum) return null;
    const why = input.sizeRefused
        ? "the provider refused the size of the previous request"
        : "tool drops could not reach their target";
    return {
        tokens,
        cause: `${why} (usage=${input.usagePercentage.toFixed(1)}%, kept thinking≈${tokens})`,
    };
}

/** Provider tokens of the thinking in `messages`: the host's recorded count, else an estimate. */
export function keptThinkingTokens(messages: readonly unknown[], proseRatio: number): number {
    let tokens = 0;
    for (const message of messages)
        tokens += stepReasoningTokens(message, (text) => estimateTokens(text) * proseRatio);
    return tokens;
}
