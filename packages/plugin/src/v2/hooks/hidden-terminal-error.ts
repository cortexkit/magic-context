import { getSessionErrorInfo } from "../../hooks/magic-context/event-payloads";

/** Extract the terminal error supplied by host session events. */
import type { ContextEvent } from "./context-event-types";

export function hiddenTerminalError(event: ContextEvent): unknown {
    if (event.type === "session.execution.failed") return event.data?.error;
    if (event.type === "session.error") return getSessionErrorInfo(event.data)?.error;
    return undefined;
}
