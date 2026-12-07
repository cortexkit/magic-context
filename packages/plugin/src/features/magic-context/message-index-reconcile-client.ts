import { sessionLog } from "../../shared/logger";
import { type Database, indexCoordinationInput, releaseIndexOwner } from "../../shared/sqlite";
import { createChunkEmbeddingWriter, ReconciliationDeadlineError } from "./chunk-embedding-writer";
import type { ReconcilePageInput, ReconcilePageResult } from "./message-index-reconcile-worker";

export function createMessageIndexReconciler(db: Database, isDisposed: () => boolean) {
    const active = new Map<string, Set<Int32Array>>();
    const coordination = indexCoordinationInput();
    let writer: ReturnType<typeof createChunkEmbeddingWriter>;
    let disposed = false;
    let failed = false;
    let failures = 0;
    let closing: Promise<void> | undefined;
    let activeRuns = 0;
    const fallbackReasons = new Map<string, Set<string>>();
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
        ): Promise<ReconcilePageResult | { kind: "unavailable" | "deadline" }> {
            if (disposed || isDisposed()) return { kind: "cancelled" };
            if (failed) return { kind: "unavailable" };
            const flag = new Int32Array(new SharedArrayBuffer(4));
            const flags = active.get(input.sessionId) ?? new Set<Int32Array>();
            flags.add(flag);
            active.set(input.sessionId, flags);
            try {
                if (closing) await closing;
                if (disposed || isDisposed() || Atomics.load(flag, 0)) return { kind: "cancelled" };
                if (failed) return { kind: "unavailable" };
                writer ??= createChunkEmbeddingWriter(db, "fts-reconciliation");
                if (!writer) throw new Error("no writable context store path");
                const result = await writer.reconcile({
                    ...input,
                    ...coordination,
                    cancelled: flag.buffer,
                });
                if (disposed || isDisposed() || Atomics.load(flag, 0)) return { kind: "cancelled" };
                if (result.kind === "committed") {
                    failures = 0;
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
            } catch (error) {
                if (disposed || isDisposed() || Atomics.load(flag, 0)) return { kind: "cancelled" };
                if (
                    error instanceof Error &&
                    /sqlite_(busy|locked)|acquisition remained busy|database is locked/i.test(
                        error.message,
                    )
                )
                    return { kind: "busy" };
                if (++failures < 3) {
                    if (!(error instanceof ReconciliationDeadlineError)) return { kind: "stale" };
                    Atomics.store(flag, 0, 1);
                    if (writer) closing = close();
                    await closing;
                    return { kind: "deadline" };
                }
                failed = true;
                sessionLog(
                    input.sessionId,
                    "message FTS reconciliation worker unavailable; using the serving thread",
                );
                closing = close();
                await closing;
                return { kind: "unavailable" };
            } finally {
                flags.delete(flag);
                if (flags.size === 0) active.delete(input.sessionId);
            }
        },
        async retire() {
            activeRuns--;
            if (activeRuns > 0 || active.size > 0 || !writer) return;
            closing = close();
            await closing;
        },
        async stop() {
            disposed = true;
            fallbackReasons.clear();
            for (const sessionId of active.keys()) cancel(sessionId);
            await Promise.all([close(), closing]);
        },
    };
}
