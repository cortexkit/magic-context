import {
    STABLE_EVENT_SUBSCRIPTION_MS,
    waitForEventSubscriptionRetry,
} from "../hidden-model-activity";
import type { V2Context } from "./types";

export function startEventSubscriptionWorker(
    event: V2Context["event"],
    types: readonly string[],
    diagnostics: {
        subscriptionEnded: (error: unknown) => void;
        handlerFailed: (error: unknown) => void;
    },
    /** Return false for a skipped event, which does not demonstrate handler recovery. */
    handle: (event: unknown, signal: AbortSignal) => Promise<boolean>,
) {
    const controller = new AbortController();
    const { signal } = controller;
    const handlerFailures = new Set<unknown>();
    const done = (async () => {
        let retry = 0;
        let loggedOutage = false;
        while (!signal.aborted) {
            const subscribedAt = Date.now();
            let streamError: unknown;
            try {
                for await (const value of event.subscribe({ signal, types })) {
                    if (signal.aborted) break;
                    try {
                        if (await handle(value, signal)) handlerFailures.clear();
                    } catch (error) {
                        if (signal.aborted) break;
                        // Failed operations can allocate a new Error on every event.
                        const cause =
                            error instanceof Error ? `${error.name}: ${error.message}` : error;
                        if (!handlerFailures.has(cause)) {
                            handlerFailures.add(cause);
                            diagnostics.handlerFailed(error);
                        }
                    }
                }
            } catch (error) {
                streamError = error;
            }
            if (signal.aborted) break;
            if (Date.now() - subscribedAt >= STABLE_EVENT_SUBSCRIPTION_MS) loggedOutage = false;
            if (!loggedOutage) {
                loggedOutage = true;
                diagnostics.subscriptionEnded(streamError);
            }
            retry = await waitForEventSubscriptionRetry(signal, subscribedAt, retry);
        }
    })();
    return {
        done,
        async dispose() {
            controller.abort();
            await done;
        },
    };
}
