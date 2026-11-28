import { BoundedSessionMap } from "../../shared/bounded-session-map";
import { sessionLog } from "../../shared/logger";

export const PROVIDER_OVERFLOW_NOTICE =
    "The provider rejected this request as too large. Send your message again; Magic Context makes room first.";

type ResendHintHold = "history-exhausted" | "after-recovery";
const servedRecovery = new BoundedSessionMap<ResendHintHold>(1000);

/** Record only a request allowed to leave the pass. The next ordinary request clears the mark. */
export function noteServedRecoveryForOverflowHint(sessionId: string, hold?: ResendHintHold): void {
    if (hold) servedRecovery.set(sessionId, hold);
    else servedRecovery.delete(sessionId);
}

/** Call once per provider rejection, after the host has deduplicated the failed step. */
export function holdOverflowResendHint(sessionId: string): boolean {
    const hold = servedRecovery.get(sessionId);
    if (hold === "history-exhausted") {
        sessionLog(
            sessionId,
            "provider rejected a request sent after recovery; no older history is left to summarize",
        );
    } else if (hold === "after-recovery") {
        sessionLog(
            sessionId,
            "provider rejected a request sent after recovery; not promising another retry will make room",
        );
    }
    return hold !== undefined;
}
