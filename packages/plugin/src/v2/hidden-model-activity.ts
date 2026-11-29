import { isRecord } from "../shared/record-type-guard";
import {
    type ContextEvent,
    OUTPUT_DELTA_TYPES,
    OUTPUT_END_TYPES,
    TOOL_INPUT_STARTED,
} from "./hooks/context-event-types";

/** Routes streamed output only to the hidden attempt currently watching that child. */
export class HiddenModelActivity {
    private readonly watchers = new Map<string, () => void>();

    watch(sessionID: string, onOutput: () => void): () => void {
        this.watchers.set(sessionID, onOutput);
        return () => {
            if (this.watchers.get(sessionID) === onOutput) this.watchers.delete(sessionID);
        };
    }

    observe(event: ContextEvent): void {
        if (!isRecord(event) || !isRecord(event.data)) return;
        const { sessionID, delta, text } = event.data;
        if (typeof sessionID !== "string") return;
        const streamed =
            OUTPUT_DELTA_TYPES.some((name) => name === event.type) &&
            typeof delta === "string" &&
            delta.length > 0;
        const ended =
            OUTPUT_END_TYPES.some((name) => name === event.type) &&
            typeof text === "string" &&
            text.length > 0;
        if (streamed || ended || event.type === TOOL_INPUT_STARTED) {
            this.watchers.get(sessionID)?.();
        }
    }
}
