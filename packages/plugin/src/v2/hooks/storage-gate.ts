import {
    createFailClosedBlockingError,
    type FailClosedReason,
} from "../../features/magic-context/fail-closed-block";
import {
    type ContextDatabase,
    getDatabasePersistenceError,
    isDatabasePersisted,
} from "../../features/magic-context/storage";
import {
    BOOT_SQLITE_BUSY_TIMEOUT_MS,
    openDatabaseAsync,
} from "../../features/magic-context/storage-db";
import { describeStorageUnavailability } from "../../features/magic-context/storage-unavailable-reason";
import { getErrorMessage } from "../../shared/error-message";
import { startBootDeadline } from "../../shared/off-thread-migration-clock";
import { inRootAsyncContext, isTransientSqliteError } from "../../shared/sqlite";

/**
 * The shortest time between two storage open attempts while the context database
 * is unavailable. A refused open is not free: the migration guard lists processes
 * and reads every RPC discovery file, so a session that sends turns quickly must
 * not repeat it on every pass. The interval starts when an attempt finishes;
 * a later turn can join recovery without blocking the host event loop.
 */
export const V2_STORAGE_REOPEN_INTERVAL_MS = 5_000;

export interface V2StorageGate {
    /** The durable database once an open has succeeded; never attempts an open. */
    current(): ContextDatabase | undefined;
    /** Why the last attempt left no durable database, or null when none has failed. */
    reason(): FailClosedReason | null;
    /** A probe is pending or the last refusal is expected to clear on its own. */
    retrySoon(): boolean;
    /** Start or join a bounded open attempt, respecting the retry interval. */
    probe(): Promise<ContextDatabase | undefined>;
    /**
     * The durable database. While storage is unavailable this re-attempts the open
     * at most once per interval and otherwise throws a `FailClosedBlockingError`
     * whose message names the recorded reason.
     */
    require(): ContextDatabase;
}

export interface V2StorageGateOptions {
    open?: () => ContextDatabase | null | Promise<ContextDatabase | null>;
    now?: () => number;
    reopenIntervalMs?: number;
    /** Called when an attempt fails for a reason different from the previous one. */
    onUnavailable?: (reason: FailClosedReason) => void;
    /** Called when an attempt succeeds after an earlier one failed. */
    onRecovered?: (db: ContextDatabase) => void;
}

/**
 * Own the OpenCode 2 lane's context database handle across the life of the host
 * process. A refused open (a migration blocked by an older host, a database
 * newer than this build, an open error) is remembered with its reason and
 * retried on later turns, so the lane recovers without a host restart once the
 * cause is gone.
 */
export function createV2StorageGate(options: V2StorageGateOptions = {}): V2StorageGate {
    const open =
        options.open ??
        (async () => {
            const opened = await openDatabaseAsync({ busyTimeoutMs: 0 });
            // Boot probes must yield instead of blocking HTTP. Once ready, restore the
            // normal per-attempt wait used by foreground retries and background writers.
            opened?.exec(`PRAGMA busy_timeout=${BOOT_SQLITE_BUSY_TIMEOUT_MS}`);
            return opened;
        });
    const now = options.now ?? (() => Date.now());
    const interval = options.reopenIntervalMs ?? V2_STORAGE_REOPEN_INTERVAL_MS;
    let db: ContextDatabase | undefined;
    let failure: FailClosedReason | null = null;
    let transientSqliteFailure = false;
    let failureKey: string | null = null;
    let lastAttemptAt: number | undefined;
    let pending: Promise<ContextDatabase | undefined> | undefined;

    const attempt = async (): Promise<ContextDatabase | undefined> => {
        let next: FailClosedReason;
        transientSqliteFailure = false;
        try {
            const opened = await open();
            if (opened && isDatabasePersisted(opened)) {
                db = opened;
                const recovered = failure !== null;
                failure = null;
                failureKey = null;
                if (recovered) options.onRecovered?.(opened);
                return db;
            }
            next = describeStorageUnavailability(
                getDatabasePersistenceError(opened) ?? "context storage is not durable",
            );
        } catch (error) {
            transientSqliteFailure =
                isTransientSqliteError(error) ||
                (error instanceof Error && isTransientSqliteError(error.cause));
            next = describeStorageUnavailability(getErrorMessage(error));
        }
        const key = JSON.stringify(next);
        failure = next;
        if (key !== failureKey) {
            failureKey = key;
            options.onUnavailable?.(next);
        }
        return undefined;
    };

    const probe = (): Promise<ContextDatabase | undefined> => {
        if (db) return Promise.resolve(db);
        if (pending) return pending;
        if (lastAttemptAt !== undefined && now() - lastAttemptAt < interval)
            return Promise.resolve(undefined);
        // Defer even injected synchronous openers until after the caller returns.
        // The production opener uses asynchronous process probes, not this deferral,
        // to keep the event loop responsive while discovery is running.
        pending = Promise.resolve()
            .then(attempt)
            .finally(() => {
                lastAttemptAt = now();
                pending = undefined;
            });
        return pending;
    };

    return {
        current: () => db,
        reason: () => failure,
        retrySoon: () =>
            failure === null || failure.kind === "migration_guard" || transientSqliteFailure,
        probe,
        require: () => {
            if (db) return db;
            void probe();
            throw createFailClosedBlockingError(
                failure ?? { kind: "storage_failure", cause: "context storage is not durable" },
            );
        },
    };
}

/**
 * Give slow healthy opens time to retain the tools registered during setup.
 * OpenCode serves HTTP while this asynchronous wait is pending. An open
 * still unresolved after fifteen seconds takes the degraded, tool-less route.
 * Time spent applying schema migrations on the worker thread does not count
 * towards those fifteen seconds, so a long first-start upgrade keeps its tools.
 */
export async function probeV2StorageAtBoot(
    storage: V2StorageGate,
    timeoutMs = 15_000,
): Promise<ContextDatabase | undefined> {
    const deadline = startBootDeadline(timeoutMs);
    try {
        return await Promise.race([storage.probe(), deadline.expired.then(() => undefined)]);
    } finally {
        deadline.cancel();
    }
}

const STORAGE_RECOVERY_BACKOFF_MS = [30_000, 60_000, 120_000] as const;
const STORAGE_RECOVERY_PERIOD_MS = 5 * 60_000;

/** Retry opening the store after plugin setup returns, even if nobody sends a message. */
export function startV2StorageRecovery(
    storage: V2StorageGate,
    signal: AbortSignal,
    onReady: (db: ContextDatabase) => void,
): () => void {
    let timer: ReturnType<typeof setTimeout> | undefined;
    let stopped = false;
    const backoff = [...STORAGE_RECOVERY_BACKOFF_MS];
    const stop = () => {
        stopped = true;
        if (timer !== undefined) clearTimeout(timer);
        timer = undefined;
        signal.removeEventListener("abort", stop);
    };
    const schedule = () => {
        if (stopped || signal.aborted) return;
        const delay =
            (storage.retrySoon() ? backoff.shift() : undefined) ?? STORAGE_RECOVERY_PERIOD_MS;
        timer = inRootAsyncContext(() =>
            setTimeout(() => {
                timer = undefined;
                // A user turn and the timer share the same in-flight storage open.
                void storage.probe().then((db) => {
                    if (stopped || signal.aborted) return;
                    if (!db) schedule();
                    else {
                        stop();
                        onReady(db);
                    }
                });
            }, delay),
        );
        timer.unref?.();
    };
    if (!signal.aborted) {
        signal.addEventListener("abort", stop, { once: true });
        schedule();
    }
    return stop;
}
