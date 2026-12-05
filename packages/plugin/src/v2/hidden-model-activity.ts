import { setTimeout as delay } from "node:timers/promises";
import { log } from "../shared/logger";
import { isRecord } from "../shared/record-type-guard";
import type { V2Context } from "./hooks/types";

export const OUTPUT_EVENT_TYPES: readonly string[] = [
    "session.text.delta",
    "session.reasoning.delta",
    "session.tool.input.delta",
    "session.text.ended",
    "session.reasoning.ended",
    "session.tool.input.started",
];

export const STABLE_EVENT_SUBSCRIPTION_MS = 30_000;

/** Only a stable subscription resets backoff; streams that end immediately must not spin. */
export async function waitForEventSubscriptionRetry(
    signal: AbortSignal,
    subscribedAt: number,
    retry: number,
): Promise<number> {
    if (Date.now() - subscribedAt >= STABLE_EVENT_SUBSCRIPTION_MS) retry = 0;
    const ceiling = Math.min(30_000, 250 * 2 ** retry);
    try {
        await delay(ceiling * (0.5 + Math.random() * 0.5), undefined, { signal });
    } catch (error) {
        if (!signal.aborted) throw error;
    }
    return Math.min(retry + 1, 7);
}

/** Routes streamed output only to the hidden attempt currently watching that child. */
export class HiddenModelActivity {
    private readonly watchers = new Map<string, () => void>();
    private controller?: AbortController;
    private loggedFailure = false;
    private disposed = false;

    constructor(private readonly event: V2Context["event"]) {}

    watch(sessionID: string, onOutput: () => void): () => void {
        if (this.disposed) return () => {};
        this.watchers.set(sessionID, onOutput);
        if (!this.controller) {
            this.controller = new AbortController();
            const { signal } = this.controller;
            // Pull in this call stack, before the caller can send the prompt.
            // OpenCode's first next() registers the Bus subscriber synchronously.
            void this.consume(signal).catch((error: unknown) => {
                if (!signal.aborted) this.warn(error);
            });
        }
        return () => {
            if (this.watchers.get(sessionID) === onOutput) this.watchers.delete(sessionID);
            if (this.watchers.size === 0) {
                this.controller?.abort();
                this.controller = undefined;
            }
        };
    }

    dispose(): void {
        this.disposed = true;
        this.watchers.clear();
        this.controller?.abort();
        this.controller = undefined;
    }

    private warn(error?: unknown): void {
        if (this.loggedFailure) return;
        this.loggedFailure = true;
        log(
            "[magic-context] v2 hidden output subscription ended unexpectedly; retrying while watched",
            error,
        );
    }

    private async consume(signal: AbortSignal): Promise<void> {
        let retry = 0;
        while (!signal.aborted) {
            const subscribedAt = Date.now();
            try {
                for await (const event of this.event.subscribe({
                    signal,
                    types: OUTPUT_EVENT_TYPES,
                })) {
                    if (signal.aborted) break;
                    this.observe(event);
                }
                if (!signal.aborted) this.warn();
            } catch (error) {
                if (!signal.aborted) this.warn(error);
            }
            if (!signal.aborted)
                retry = await waitForEventSubscriptionRetry(signal, subscribedAt, retry);
        }
    }

    observe(event: unknown): void {
        if (
            !isRecord(event) ||
            typeof event.type !== "string" ||
            !OUTPUT_EVENT_TYPES.includes(event.type)
        )
            return;
        if (!isRecord(event.data)) return;
        const { sessionID, delta, text } = event.data;
        if (typeof sessionID !== "string") return;
        const streamed =
            event.type.endsWith(".delta") && typeof delta === "string" && delta.length > 0;
        const ended = event.type.endsWith(".ended") && typeof text === "string" && text.length > 0;
        if (streamed || ended || event.type === "session.tool.input.started") {
            this.watchers.get(sessionID)?.();
        }
    }
}
