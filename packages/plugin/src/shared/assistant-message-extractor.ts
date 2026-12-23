import { isRecord } from "./record-type-guard";

export interface AssistantFailure {
    /** The error exactly as the host stored it. */
    error: unknown;
    /** Why the answer ended, for example "stop" or "length". */
    finish: string | null;
}

interface AssistantMessage extends AssistantFailure {
    parts: unknown;
}

/** Hosts and their versions name this field in different ways. */
const FINISH_FIELDS = ["finish", "finish_reason", "finishReason"] as const;

/**
 * The one rule for which message is the assistant's newest: the latest creation
 * time wins, and of equal times the later entry in the list, because hosts list
 * messages from old to new. A message without a usable time counts as oldest.
 *
 * Every question about a child session's answer must go through this rule. A
 * child is used again for a second model or step, so an older message may answer
 * a request that is no longer the current one.
 */
function newestAssistantMessage(messages: unknown): AssistantMessage | null {
    if (!Array.isArray(messages)) return null;

    let newest: { info: Record<string, unknown>; parts: unknown } | null = null;
    let newestTime = Number.NEGATIVE_INFINITY;
    for (const message of messages) {
        if (!isRecord(message) || !isRecord(message.info)) continue;
        if (message.info.role !== "assistant") continue;
        const time = creationTime(message.info);
        if (time < newestTime) continue;
        newest = { info: message.info, parts: message.parts };
        newestTime = time;
    }
    if (!newest) return null;

    const { info, parts } = newest;
    const finish = FINISH_FIELDS.map((key) => info[key]).find(
        (reason) => typeof reason === "string",
    );
    return { error: info.error, finish: finish ?? null, parts };
}

function creationTime(info: Record<string, unknown>): number {
    const created = isRecord(info.time) ? info.time.created : undefined;
    return typeof created === "number" && Number.isFinite(created) ? created : 0;
}

/**
 * The text of the newest assistant message, or null when that message has none.
 * Text of an older message is never used in its place, and reasoning or tool
 * data never counts as text.
 */
export function newestAssistantText(messages: unknown): string | null {
    const parts = newestAssistantMessage(messages)?.parts;
    if (!Array.isArray(parts)) return null;

    const texts: string[] = [];
    for (const part of parts) {
        if (!isRecord(part) || part.type !== "text") continue;
        if (typeof part.text === "string" && part.text !== "") texts.push(part.text);
    }
    return texts.length > 0 ? texts.join("\n") : null;
}

/**
 * The error the host stored on the newest assistant message, or null when there
 * is none. A message can hold both an error and some text; the caller decides
 * which one counts.
 */
export function newestAssistantFailure(messages: unknown): AssistantFailure | null {
    const newest = newestAssistantMessage(messages);
    if (!newest || newest.error === undefined || newest.error === null) return null;
    return { error: newest.error, finish: newest.finish };
}

export function hasLengthCappedOutput(value: unknown): boolean {
    if (Array.isArray(value)) return value.some((item) => hasLengthCappedOutput(item));
    if (!isRecord(value)) return false;

    if (value.length_capped === true || value.lengthCapped === true) return true;
    const finishReason =
        value.finish_reason ??
        value.finishReason ??
        value.finish ??
        (value.type === "step-finish" ? value.reason : undefined) ??
        value.stopReason;
    if (typeof finishReason === "string") {
        const normalized = finishReason.toLowerCase();
        if (
            normalized === "length" ||
            normalized === "max_tokens" ||
            normalized === "max_output_tokens"
        ) {
            return true;
        }
    }

    return Object.values(value).some((item) => hasLengthCappedOutput(item));
}

/** A reused child may still have a capped answer from an earlier turn or model. */
export function isLatestAssistantLengthCapped(messages: unknown): boolean {
    const latest = newestAssistantMessage(messages);
    return (
        hasLengthCappedOutput(latest?.finish ? { finish: latest.finish } : null) ||
        (Array.isArray(latest?.parts) &&
            latest.parts.some(
                (part) =>
                    isRecord(part) && part.type === "step-finish" && hasLengthCappedOutput(part),
            ))
    );
}

/** Settlement metadata for diagnostics, never private reasoning as task output. */
export function describeAssistantSettlement(output: unknown): string {
    if (isRecord(output) && isRecord(output.tokenLog)) {
        return `finish=${String(output.tokenLog.finish_reason ?? "unknown")}, reasoning=${typeof output.reasoning === "string" && output.reasoning.length > 0}`;
    }
    const latest = newestAssistantMessage(output);
    const parts = Array.isArray(latest?.parts) ? latest.parts.filter(isRecord) : [];
    return `finish=${latest?.finish ?? "unknown"}, reasoning=${parts.some((part) => part.type === "reasoning")}, tools=${parts.filter((part) => part.type === "tool").length}`;
}

/** Describe persisted host/provider errors without losing structured status or message fields. */
export function describeAssistantError(error: unknown): string {
    if (error instanceof Error) return error.message;
    if (!isRecord(error)) return String(error);
    const data = isRecord(error.data) ? error.data : error;
    const message = typeof data.message === "string" ? data.message : undefined;
    const status = data.statusCode ?? data.status;
    const name =
        typeof error.name === "string"
            ? error.name
            : typeof error.type === "string"
              ? error.type
              : undefined;
    const description = [name, message].filter(Boolean).join(": ") || JSON.stringify(error);
    return status === undefined ? description : `${description} (status=${String(status)})`;
}
