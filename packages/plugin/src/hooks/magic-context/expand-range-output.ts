import type { SessionChunk } from "./read-session-chunk";

export function formatExpandRange(
    chunk: SessionChunk,
    start: number,
    requestedEnd: number,
    effectiveEnd: number,
    tokenBudget: number,
): string {
    if (!chunk.text || chunk.messageCount === 0) {
        return `No messages found in range ${start}-${requestedEnd}. The range may be outside this session's history.`;
    }
    const lines = [
        `Messages ${chunk.startIndex}-${chunk.endIndex} (${chunk.messageCount} messages, ~${chunk.tokenEstimate} tokens):`,
        "",
        chunk.text,
    ];
    if (chunk.endIndex < effectiveEnd) {
        lines.push(
            "",
            `Truncated at message ${chunk.endIndex} (budget: ~${tokenBudget} tokens). Call again with start=${chunk.endIndex + 1} end=${effectiveEnd} for more.`,
        );
    }
    return lines.join("\n");
}
