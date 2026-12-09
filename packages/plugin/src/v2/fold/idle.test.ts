import { expect, test } from "bun:test";
import { HostFoldIdle, publishedHistoryCanRide } from "./idle";

function fixture() {
    let now = 10_000;
    const pending = new Map<number, { at: number; callback: () => void }>();
    let serial = 0;
    const calls: Array<{ sessionID: string; eligible: () => boolean; recoverLegacy: boolean }> = [];
    const idle = new HostFoldIdle(
        async (sessionID, eligible, recoverLegacy) => {
            calls.push({ sessionID, eligible, recoverLegacy });
        },
        () => now,
        {
            setTimeout: ((callback: () => void, ms: number) => {
                const id = ++serial;
                pending.set(id, { at: now + ms, callback });
                return id;
            }) as unknown as typeof setTimeout,
            clearTimeout: ((id: number) => {
                pending.delete(id);
            }) as unknown as typeof clearTimeout,
        },
    );
    return {
        idle,
        calls,
        pending,
        advance(ms: number) {
            now += ms;
            for (const [id, timer] of [...pending]) {
                if (timer.at <= now) {
                    pending.delete(id);
                    timer.callback();
                }
            }
        },
    };
}

test("automatic host folding waits strictly past the frozen idle cache lifetime", () => {
    const f = fixture();
    f.idle.idle("s", "5m", 10_000, true);
    expect(f.calls).toHaveLength(0);
    f.advance(300_000);
    expect(f.calls).toHaveLength(0);
    f.advance(1);
    expect(f.calls).toHaveLength(1);
    expect(f.calls[0]!.eligible()).toBe(true);
    expect(f.calls[0]!.recoverLegacy).toBe(true);
    f.advance(300_000);
    expect(f.calls).toHaveLength(1);
});

test("a new turn cancels an idle deadline and invalidates a pending admission", () => {
    const f = fixture();
    f.idle.idle("s", "100", 10_000);
    f.idle.active("s");
    f.advance(200);
    expect(f.calls).toHaveLength(0);
    f.idle.idle("s", "100", 10_200);
    f.advance(101);
    expect(f.calls).toHaveLength(1);
    f.idle.active("s");
    expect(f.calls[0]!.eligible()).toBe(false);
    expect(f.pending.size).toBe(0);
});

test("never and fresh sessions have no host fold timer and disposal cancels every session", () => {
    const f = fixture();
    f.idle.idle("never", "never", 10_000);
    f.idle.idle("fresh", "5m", 0);
    expect(f.pending.size).toBe(0);
    f.idle.idle("a", "5m", 10_000);
    f.idle.idle("b", "30m", 10_000);
    expect(f.pending.size).toBe(2);
    f.idle.dispose();
    expect(f.pending.size).toBe(0);
    f.advance(1_800_001);
    expect(f.calls).toHaveLength(0);
});

test("a repeated idle notification replaces its deadline rather than queuing twice", () => {
    const f = fixture();
    f.idle.idle("s", "100", 10_000);
    f.idle.idle("s", "100", 10_000);
    expect(f.pending.size).toBe(1);
    f.advance(101);
    expect(f.calls).toHaveLength(1);
});

test("settlement and cancellation cannot re-arm an attempted response window", async () => {
    const f = fixture();
    f.idle.idle("s", "100", 10_000);
    f.advance(101);
    await Promise.resolve();
    f.idle.active("s");
    f.idle.idle("s", "100", 10_000);
    expect(f.calls).toHaveLength(1);
    f.idle.idle("s", "100", 10_101);
    f.advance(101);
    expect(f.calls).toHaveLength(2);
});

test("a publication after 250 ms of idle nominates once, and a new turn cancels queued admission", async () => {
    const f = fixture();
    f.idle.idle("s", "never", 10_000);
    f.idle.published("s", () => false);
    expect(f.calls).toHaveLength(0);
    f.advance(250);
    f.idle.published("s", () => true);
    expect(f.calls).toHaveLength(1);
    expect(f.calls[0]!.eligible()).toBe(true);
    expect(f.calls[0]!.recoverLegacy).toBe(false);
    f.idle.published("s", () => true);
    await Promise.resolve();
    f.idle.idle("s", "never", 10_000);
    f.idle.published("s", () => true);
    expect(f.calls).toHaveLength(1);
    expect(f.calls[0]!.eligible()).toBe(true);
    f.idle.active("s");
    expect(f.calls[0]!.eligible()).toBe(false);
    f.idle.idle("s", "never", 10_350);
    f.idle.published("s", () => true);
    expect(f.calls).toHaveLength(2);
});

test("a publication cannot fold a finite cache before expiry or recover unknown idle after restart", () => {
    const f = fixture();
    f.idle.published("s", () => true);
    expect(f.calls).toHaveLength(0);
    f.idle.idle("s", "5m", 10_000);
    f.idle.published("s", () => true);
    expect(f.calls).toHaveLength(0);
    f.advance(300_001);
    expect(f.calls).toHaveLength(1);
});

const waiting = {
    directoryResolved: true,
    percentage: 65,
    executeThreshold: 65,
    publishedEnd: "unserved",
    servedEnd: "served",
};

test("a waiting publication can ride at the exact execute threshold but not below", () => {
    expect(publishedHistoryCanRide(waiting)).toBe(true);
    expect(publishedHistoryCanRide({ ...waiting, percentage: 64.999 })).toBe(false);
});

test("a waiting publication cannot checkpoint while the session folder is unresolved", () => {
    expect(publishedHistoryCanRide({ ...waiting, directoryResolved: false })).toBe(false);
});

test("a publication cannot checkpoint if its history was already served", () => {
    expect(publishedHistoryCanRide({ ...waiting, publishedEnd: "served" })).toBe(false);
});

test("a session with no published history cannot checkpoint on the publication path", () => {
    expect(publishedHistoryCanRide({ ...waiting, publishedEnd: null })).toBe(false);
});
