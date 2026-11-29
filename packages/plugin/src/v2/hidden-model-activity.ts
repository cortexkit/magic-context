import { isRecord } from "../shared/record-type-guard";

const DELTA_TYPES: readonly string[] = [
    "session.text.delta",
    "session.reasoning.delta",
    "session.tool.input.delta",
];
const END_TYPES: readonly string[] = ["session.text.ended", "session.reasoning.ended"];
const TOOL_INPUT_STARTED = "session.tool.input.started";

export const HIDDEN_ACTIVITY_SUBSCRIPTION_TYPES = [
    ...DELTA_TYPES,
    ...END_TYPES,
    TOOL_INPUT_STARTED,
];

/** Routes streamed output only to the hidden attempt currently watching that child. */
export class HiddenModelActivity {
    private readonly watchers = new Map<string, () => void>();

    watch(sessionID: string, onOutput: () => void): () => void {
        this.watchers.set(sessionID, onOutput);
        return () => {
            if (this.watchers.get(sessionID) === onOutput) this.watchers.delete(sessionID);
        };
    }

    observe(event: unknown): void {
        if (!isRecord(event) || !isRecord(event.data)) return;
        const { sessionID, delta, text } = event.data;
        if (typeof sessionID !== "string") return;
        const type = String(event.type);
        const streamed =
            DELTA_TYPES.includes(type) && typeof delta === "string" && delta.length > 0;
        const ended = END_TYPES.includes(type) && typeof text === "string" && text.length > 0;
        if (streamed || ended || event.type === TOOL_INPUT_STARTED) {
            this.watchers.get(sessionID)?.();
        }
    }
}
