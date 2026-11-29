import { isRecord } from "../../shared/record-type-guard";

export const OUTPUT_DELTA_TYPES = [
    "session.text.delta",
    "session.reasoning.delta",
    "session.tool.input.delta",
] as const;
export const OUTPUT_END_TYPES = ["session.text.ended", "session.reasoning.ended"] as const;
export const TOOL_INPUT_STARTED = "session.tool.input.started";
export const OVERFLOW_SUBSCRIPTION_TYPES = [
    "session.step.failed",
    "session.execution.failed",
] as const;

const REVERT_TYPES = [
    "session.revert.cleared",
    "session.revert.committed",
    "session.revert.staged",
] as const;

export const CONTEXT_EVENT_TYPES = [
    "model.updated",
    "provider.updated",
    "session.deleted",
    "session.execution.interrupted",
    "session.execution.started",
    "session.execution.succeeded",
    "session.message.content.updated",
    "session.step.ended",
    "session.step.started",
    ...REVERT_TYPES,
    ...OVERFLOW_SUBSCRIPTION_TYPES,
    ...OUTPUT_DELTA_TYPES,
    ...OUTPUT_END_TYPES,
    TOOL_INPUT_STARTED,
] as const;

// The v2 host does not publish these names. Keep support for older event producers.
const UNSUBSCRIBED_TYPES = ["session.error", "session.revert.started"] as const;
type ContextEventType = (typeof CONTEXT_EVENT_TYPES)[number] | (typeof UNSUBSCRIBED_TYPES)[number];

export interface ContextEvent {
    type: ContextEventType;
    data?: {
        sessionID?: string;
        assistantMessageID?: string;
        error?: unknown;
        revert?: { messageID?: unknown };
        to?: string;
        delta?: unknown;
        text?: unknown;
    };
}

const dispatchableTypes: ReadonlySet<unknown> = new Set([
    ...CONTEXT_EVENT_TYPES,
    ...UNSUBSCRIBED_TYPES,
]);

export function isContextEvent(value: unknown): value is ContextEvent {
    return isRecord(value) && dispatchableTypes.has(value.type);
}

export function isContextRevert(type: ContextEventType): boolean {
    return type === "session.revert.started" || REVERT_TYPES.some((name) => name === type);
}
