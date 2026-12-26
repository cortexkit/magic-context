import { askAnswerLines } from "../../hooks/magic-context/ask-answer-notice";
import {
    cleanUserText,
    readSessionChunk,
    withRawMessageProvider,
} from "../../hooks/magic-context/read-session-chunk";
import {
    estimateTokens,
    extractTexts,
    normalizeText,
} from "../../hooks/magic-context/read-session-formatting";
import type { V2StoreReader } from "../store-reader";
import { rawMessagePage } from "./store";

function recoverText(parts: unknown[], tokenBudget: number): string {
    const raw = extractTexts(parts);
    const text = [...raw.map(cleanUserText), ...raw.flatMap(askAnswerLines)]
        .map(normalizeText)
        .filter(Boolean)
        .join(" / ");
    if (estimateTokens(text) <= tokenBudget) return text;

    const ending = "… [truncated]";
    let low = 0;
    let high = text.length;
    while (high - low > 1) {
        const mid = Math.floor((high + low) / 2);
        if (estimateTokens(text.slice(0, mid) + ending) <= tokenBudget) low = mid;
        else high = mid;
    }
    return text.slice(0, low) + ending;
}

export function readV2ExpandRange(
    reader: V2StoreReader,
    sessionID: string,
    start: number,
    end: number,
    tokenBudget: number,
) {
    // Include a predecessor for tool pairing, but not any marker before the range.
    const from = Math.max(1, start - 1);
    return reader.withReadSnapshot(() => {
        const { rows, imported } = reader.expandMessageRange(sessionID, from, end);
        const messages = rawMessagePage(rows, from - 1);
        const chunk = withRawMessageProvider(
            sessionID,
            {
                readMessages: () => messages,
                getMessageCount: () => messages.at(-1)?.ordinal ?? 0,
            },
            () => readSessionChunk(sessionID, tokenBudget, start, end + 1, { expand: false }),
        );
        const recovered: string[] = [];
        if (!chunk.text || imported.length === 0) return { chunk, recovered };

        // A marker belongs to its preceding numbered message for pagination. The
        // message after the last ordinal actually shown belongs to the next call.
        const firstSeq = rows[start - from]?.seq ?? Infinity;
        const nextSeq = rows[chunk.endIndex - from + 1]?.seq ?? Infinity;
        const visible = imported.filter(({ seq }) => seq > firstSeq && seq < nextSeq);
        if (visible.length === 0) return { chunk, recovered };
        const legacyParts = reader.expandImportedUserParts(
            sessionID,
            visible.map(({ id }) => id),
        );
        let nextNumbered = 1;
        for (const { id, seq } of visible) {
            const parts = legacyParts.get(id);
            const text = parts && recoverText(parts, tokenBudget);
            if (!text) continue;
            while ((rows[nextNumbered]?.seq ?? Infinity) < seq) nextNumbered++;
            const ordinal = from + nextNumbered - 1;
            recovered.push(
                `Not numbered, written by the user after message ${ordinal} (OpenCode's conversion replaced it with an old compaction record):\nU: ${text}`,
            );
        }
        return { chunk, recovered };
    });
}
