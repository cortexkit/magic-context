import { isRecord } from "../../shared/record-type-guard";

/**
 * What the host sends for one assistant row, read from the row itself. The
 * transform's message list hides this: a row the host leaves out still stands
 * in the list, and a tool result the host sends as a message of its own is
 * folded into the call's part (OpenCode 1 stores it that way, and OpenCode 2's
 * payload adapter projects the host's call and result into the same shape).
 */

export function messageRole(message: unknown): unknown {
    if (!isRecord(message)) return undefined;
    return isRecord(message.info) ? message.info.role : message.role;
}

export function messageContent(message: unknown): unknown {
    if (!isRecord(message)) return undefined;
    return Array.isArray(message.parts) ? message.parts : message.content;
}

/**
 * Whether the host puts this assistant row on the wire. A row the host drops
 * is not part of any turn the provider sees. OpenCode 1 drops a row carrying
 * an error unless the error is an abort and the row holds more than step
 * markers and reasoning. Pi drops rows that stopped on an error or an abort.
 * OpenCode 2 hands a failed row over with no content. A row with no content
 * sends nothing on any host.
 */
export function isSentAssistantMessage(message: unknown): boolean {
    if (!isRecord(message) || messageRole(message) !== "assistant") return false;
    const parts = messageContent(message);
    if (!Array.isArray(parts) || parts.length === 0) return false;
    if (message.stopReason === "error" || message.stopReason === "aborted") return false;
    const error = isRecord(message.info) ? message.info.error : undefined;
    if (error === undefined || error === null) return true;
    return (
        isRecord(error) &&
        error.name === "MessageAbortedError" &&
        parts.some(
            (part) => isRecord(part) && part.type !== "step-start" && part.type !== "reasoning",
        )
    );
}

/**
 * Part types a host stores beside the content and never sends to a provider, so
 * they don't count when deciding whether reasoning stands in front.
 */
export const REASONING_IGNORED_PART_TYPES: ReadonlySet<string> = new Set([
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
 * True when nothing of this assistant row reaches Anthropic: the host leaves
 * the row out, or every part is a stored-only part or an empty text, which the
 * hosts filter out before the request. Such a row does not stand between its
 * neighbours. Unknown parts count as sent, and so does a `compaction` part:
 * OpenCode 1 only stores it, but OpenCode 2 sends one as a compaction block.
 */
export function assistantSendsNothing(message: {
    info: object;
    parts: readonly unknown[];
}): boolean {
    return (
        !isSentAssistantMessage(message) ||
        message.parts.every(
            (part) =>
                isRecord(part) &&
                ((REASONING_IGNORED_PART_TYPES.has(String(part.type)) &&
                    part.type !== "compaction") ||
                    (part.type === "text" && part.text === "")),
        )
    );
}

const PROVIDER_RUN_CALLS = "providerRunCalls";

/**
 * Remember which of a message's projected tool parts the host sends without a
 * result message behind the assistant message: calls the provider ran itself.
 * OpenCode 2's projected tool part has no field that says so. Kept on the
 * message info because the pipeline replaces part objects by copies, and
 * non-enumerable so that neither the request nor a saved copy's digest sees it.
 */
export function markProviderRunCalls(info: object, callIDs: readonly string[]): void {
    Object.defineProperty(info, PROVIDER_RUN_CALLS, {
        value: callIDs,
        enumerable: false,
        configurable: true,
    });
}

/**
 * Whether the host sends a tool result message behind this assistant message.
 * Only for a row the host sends at all (see `assistantSendsNothing`).
 *
 * Every tool part still in the message sends its call, whatever its state: a
 * dropped call that kept its arguments as well as one that has no result yet.
 * For a call without a result both hosts make one up, because Anthropic
 * requires a result for each call. OpenCode 1 turns a pending or running part
 * into an error result (`toModelMessagesEffect` in session/message-v2.ts).
 * OpenCode 2 adds a "Tool result missing" message (`normalizeToolHistory` in
 * packages/ai/src/tool-history.ts), on every request and after all plugin hooks.
 *
 * The exception is a tool the provider ran itself, such as its web search: that
 * call and its result both stay inside the assistant message. OpenCode 1 marks
 * the part with `metadata.providerExecuted`; for OpenCode 2 see
 * `markProviderRunCalls`.
 */
export function sendsToolResultMessage(message: {
    info: object;
    parts: readonly unknown[];
}): boolean {
    const providerRunCalls = (message.info as Record<string, unknown>)[PROVIDER_RUN_CALLS] as
        | readonly string[]
        | undefined;
    return message.parts.some(
        (part) =>
            isRecord(part) &&
            part.type === "tool" &&
            !(isRecord(part.metadata) && part.metadata.providerExecuted) &&
            !(typeof part.callID === "string" && providerRunCalls?.includes(part.callID)),
    );
}
