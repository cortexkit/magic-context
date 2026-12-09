import { randomUUID } from "node:crypto";
import { sessionLog } from "../../shared/logger";
import { type Database, indexCoordinationInput, releaseIndexOwner } from "../../shared/sqlite";
import { createChunkEmbeddingWriter, ReconciliationDeadlineError } from "./chunk-embedding-writer";
import type { ReconcilePageInput, ReconcilePageResult } from "./message-index-reconcile-worker";

const MAX_CONSECUTIVE_FAILURES = 2;
const COOLDOWN_RUNS = 2;

export function createMessageIndexReconciler(
    db: Database,
    isDisposed: () => boolean,
    giveUp?: AbortSignal,
) {
    const active = new Map<string, Set<Int32Array>>();
    const coordination = indexCoordinationInput();
    let writer: ReturnType<typeof createChunkEmbeddingWriter>;
    let disposed = false;
    let startUnavailable = false;
    const poolScope = randomUUID();
    let closing: Promise<void> | undefined;
    let pageTail = Promise.resolve();
    let activeRuns = 0;
    const fallbackReasons = new Map<string, Set<string>>();
    const failures = new Map<string, { consecutive: number; remaining: number }>();
    const stats = {
        pages: 0,
        bytes: 0,
        maxBytes: 0,
        maxHoldMs: 0,
        maxDirtyBytes: 0,
        maxDirtyHoldMs: 0,
        fallbacks: 0,
    };

    const close = () => {
        if (!writer) return Promise.resolve();
        const stopped = writer.close().finally(() => releaseIndexOwner(coordination));
        writer = null;
        return stopped;
    };
    const cancel = (sessionId: string) => {
        for (const flag of active.get(sessionId) ?? []) Atomics.store(flag, 0, 1);
    };
    return {
        get disposed() {
            return disposed || isDisposed();
        },
        cancelAll() {
            disposed = true;
            for (const sessionId of active.keys()) cancel(sessionId);
        },
        cancel,
        forget(sessionId: string) {
            cancel(sessionId);
            fallbackReasons.delete(sessionId);
            failures.delete(sessionId);
        },
        stats: () => ({ ...stats }),
        begin() {
            activeRuns++;
        },
        logFallback(sessionId: string, reason: string) {
            stats.fallbacks++;
            const logged = fallbackReasons.get(sessionId) ?? new Set<string>();
            if (logged.has(reason)) return;
            logged.add(reason);
            fallbackReasons.set(sessionId, logged);
            sessionLog(sessionId, `message FTS reconciliation using the serving thread: ${reason}`);
        },
        async page(
            input: Omit<ReconcilePageInput, "cancelled" | "indexCoordination" | "indexOwner">,
        ): Promise<
            ReconcilePageResult | { kind: "unavailable" | "deadline" | "error" | "cooldown" }
        > {
            if (disposed || isDisposed()) return { kind: "cancelled" };
            if (startUnavailable) return { kind: "unavailable" };
            const flag = new Int32Array(new SharedArrayBuffer(4));
            const flags = active.get(input.sessionId) ?? new Set<Int32Array>();
            flags.add(flag);
            active.set(input.sessionId, flags);
            // Settle a failed writer before the next page can post to that lease.
            const previous = pageTail;
            let finishTurn!: () => void;
            pageTail = new Promise<void>((resolve) => {
                finishTurn = resolve;
            });
            try {
                await previous;
                if (closing) await closing;
                if (disposed || isDisposed() || Atomics.load(flag, 0)) return { kind: "cancelled" };
                if (startUnavailable) return { kind: "unavailable" };
                const failure = failures.get(input.sessionId);
                if (failure && failure.remaining > 0) {
                    if (--failure.remaining === 0) failures.delete(input.sessionId);
                    return { kind: "cooldown" };
                }
                if (!writer) {
                    try {
                        writer = createChunkEmbeddingWriter(
                            db,
                            "fts-reconciliation",
                            poolScope,
                            giveUp,
                        );
                        if (!writer) throw new Error("no writable context store path");
                    } catch {
                        startUnavailable = true;
                        sessionLog(
                            input.sessionId,
                            "message FTS reconciliation worker unavailable; using the serving thread",
                        );
                        return { kind: "unavailable" };
                    }
                }
                const assignedWriter = writer;
                let result: ReconcilePageResult;
                try {
                    result = await assignedWriter.reconcile({
                        ...input,
                        ...coordination,
                        cancelled: flag.buffer,
                    });
                } catch (error) {
                    if (disposed || isDisposed() || Atomics.load(flag, 0))
                        return { kind: "cancelled" };
                    const deadline = error instanceof ReconciliationDeadlineError;
                    if (deadline) Atomics.store(flag, 0, 1);
                    if (writer === assignedWriter && (deadline || assignedWriter.failed))
                        closing = close();
                    await closing;
                    if (disposed || isDisposed() || (!deadline && Atomics.load(flag, 0)))
                        return { kind: "cancelled" };
                    if (
                        !deadline &&
                        error instanceof Error &&
                        /sqlite_(busy|locked)|acquisition remained busy|database is locked/i.test(
                            error.message,
                        )
                    )
                        return { kind: "busy" };
                    const consecutive = (failure?.consecutive ?? 0) + 1;
                    failures.set(input.sessionId, {
                        consecutive,
                        remaining: consecutive >= MAX_CONSECUTIVE_FAILURES ? COOLDOWN_RUNS : 0,
                    });
                    return { kind: deadline ? "deadline" : "error" };
                }
                if (disposed || isDisposed() || Atomics.load(flag, 0)) return { kind: "cancelled" };
                if (result.kind !== "busy" && result.kind !== "cancelled")
                    failures.delete(input.sessionId);
                if (result.kind === "committed") {
                    stats.pages++;
                    stats.bytes += result.bytes;
                    stats.maxBytes = Math.max(stats.maxBytes, result.bytes);
                    stats.maxHoldMs = Math.max(stats.maxHoldMs, result.holdMs);
                    if (result.dirty) {
                        stats.maxDirtyBytes = Math.max(stats.maxDirtyBytes, result.bytes);
                        stats.maxDirtyHoldMs = Math.max(stats.maxDirtyHoldMs, result.holdMs);
                    }
                }
                return result;
            } finally {
                finishTurn();
                flags.delete(flag);
                if (flags.size === 0) active.delete(input.sessionId);
            }
        },
        async retire() {
            activeRuns--;
            if (disposed || isDisposed() || activeRuns > 0 || active.size > 0 || !writer) return;
            closing = close();
            await closing;
        },
        async stop() {
            disposed = true;
            fallbackReasons.clear();
            failures.clear();
            for (const sessionId of active.keys()) cancel(sessionId);
            await Promise.all([close(), closing]);
        },
    };
}
