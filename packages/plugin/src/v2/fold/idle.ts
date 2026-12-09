import { computeHardCacheExpired, parseCacheTtl } from "../../features/magic-context/scheduler";
import { BoundedSessionMap } from "../../shared/bounded-session-map";

interface IdleWindow {
    cacheTtl: string;
    lastResponseTime: number;
    timer?: ReturnType<typeof setTimeout>;
}

export function publishedHistoryCanRide({
    directoryResolved,
    percentage,
    executeThreshold,
    publishedEnd,
    servedEnd,
}: {
    directoryResolved: boolean;
    percentage: number;
    executeThreshold: number;
    publishedEnd: string | null;
    servedEnd: string | null;
}): boolean {
    return (
        directoryResolved &&
        percentage >= executeThreshold &&
        publishedEnd !== null &&
        publishedEnd !== servedEnd
    );
}

/** Schedule a host fold only during a proved idle response window. */
export class HostFoldIdle {
    private readonly windows = new Map<string, IdleWindow>();
    private readonly attempted = new Map<string, { cacheTtl: string; lastResponseTime: number }>();
    private readonly publicationWindows = new BoundedSessionMap<{ responseTime: number }>(1000);
    private readonly publicationAttempts = new BoundedSessionMap<number>(1000);
    constructor(
        private readonly fold: (
            sessionID: string,
            eligible: () => boolean,
            recoverLegacy: boolean,
        ) => Promise<void>,
        private readonly now = Date.now,
        private readonly timers = { setTimeout, clearTimeout },
    ) {}

    active(sessionID: string): void {
        const window = this.windows.get(sessionID);
        if (window?.timer) this.timers.clearTimeout(window.timer);
        this.windows.delete(sessionID);
        this.publicationWindows.delete(sessionID);
    }

    idle(
        sessionID: string,
        cacheTtl: string,
        lastResponseTime: number,
        recoverLegacy = false,
    ): void {
        const previousPublication = this.publicationWindows.peek(sessionID);
        this.active(sessionID);
        let ttl: number;
        try {
            ttl = parseCacheTtl(cacheTtl);
        } catch {
            // Use five minutes when a persisted cache lifetime is invalid.
            ttl = 5 * 60 * 1000;
        }
        if (lastResponseTime <= 0) return;
        if (!Number.isFinite(ttl)) {
            this.publicationWindows.set(
                sessionID,
                previousPublication?.responseTime === lastResponseTime
                    ? previousPublication
                    : { responseTime: lastResponseTime },
            );
            return;
        }
        const attempted = this.attempted.get(sessionID);
        if (attempted?.cacheTtl === cacheTtl && attempted.lastResponseTime === lastResponseTime)
            return;
        const window: IdleWindow = { cacheTtl, lastResponseTime };
        this.windows.set(sessionID, window);
        const eligible = () =>
            this.windows.get(sessionID) === window &&
            computeHardCacheExpired(window.cacheTtl, window.lastResponseTime, this.now());
        const wake = () => {
            if (this.windows.get(sessionID) !== window) return;
            if (eligible()) {
                window.timer = undefined;
                // Keep the response window marked as attempted even if its timer
                // is canceled or the host does not admit the queued checkpoint.
                this.attempted.set(sessionID, { cacheTtl, lastResponseTime });
                const release = () => {
                    if (this.windows.get(sessionID) === window) this.windows.delete(sessionID);
                };
                void this.fold(sessionID, eligible, recoverLegacy).then(release, release);
                return;
            }
            // Node clamps longer delays to 1ms. Chunk long waits, while
            // keeping the fold deadline strictly past the cache lifetime.
            const remaining = Math.max(1, lastResponseTime + ttl - this.now() + 1);
            window.timer = this.timers.setTimeout(wake, Math.min(remaining, 2_147_483_647));
            window.timer.unref?.();
        };
        wake();
    }

    published(sessionID: string, ready: () => boolean): void {
        const window = this.publicationWindows.get(sessionID);
        if (!window || this.publicationAttempts.get(sessionID) === window.responseTime) return;
        const eligible = () => this.publicationWindows.peek(sessionID) === window && ready();
        if (!eligible()) return;
        // Even a refused or failed queue admission must not retry during the
        // same idle period, including duplicate terminal events from the host.
        this.publicationAttempts.set(sessionID, window.responseTime);
        void this.fold(sessionID, eligible, false).catch(() => undefined);
    }

    dispose(): void {
        for (const sessionID of this.windows.keys()) this.active(sessionID);
        this.attempted.clear();
        this.publicationWindows.clear();
        this.publicationAttempts.clear();
    }
}
