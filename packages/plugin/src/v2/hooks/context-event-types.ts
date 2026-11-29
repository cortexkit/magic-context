// The type check gives an error if you compare a ContextEvent type with an unlisted name.
// This check does not apply to helpers that use { type: string } or to prefix checks.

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

type ContextEvent = { type: (typeof CONTEXT_EVENT_TYPES)[number] };
const requestedTypes: ReadonlySet<string | undefined> = new Set(CONTEXT_EVENT_TYPES);

export function isRequestedContextEventType(
    type: string | undefined,
): type is ContextEvent["type"] {
    return requestedTypes.has(type);
}
