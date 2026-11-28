import { afterEach, beforeEach, expect, it, spyOn } from "bun:test";
import { getOrCreateSessionMeta } from "../../features/magic-context/storage";
import { initializeDatabase } from "../../features/magic-context/storage-db";
import {
    loadProtectedTailMeta,
    reserveProtectedTailDrainTokens,
} from "../../features/magic-context/storage-meta-persisted";
import * as logger from "../../shared/logger";
import { Database } from "../../shared/sqlite";
import {
    isHistorianDrainBudgetSpent,
    reportProviderRecoveryDrainSkip,
    resolveHistorianDrainBudgetGeometry,
} from "./historian-drain-gate";

const now = 10_000_000;
const pressure = { contextLimit: 60_000, executeThresholdPercentage: 65 };
const spentTokens = 100_000;
const ordinaryPercentage = 61.5;
let db: Database;

beforeEach(() => {
    db = new Database(":memory:");
    initializeDatabase(db);
});
afterEach(() => db.close());

function seed(sessionId: string) {
    getOrCreateSessionMeta(db, sessionId);
    db.prepare(
        "UPDATE session_meta SET protected_tail_drain_window_started_at = ?, protected_tail_drain_tokens = ? WHERE session_id = ?",
    ).run(now, spentTokens, sessionId);
}

function spent(sessionId: string, usagePercentage: number, recovery = false, at = now) {
    const override = recovery ? { recoveryUsagePercentage: 95 } : {};
    return isHistorianDrainBudgetSpent({
        db,
        sessionId,
        usagePercentage,
        now: at,
        ...pressure,
        ...override,
    });
}

function reserve(sessionId: string, usagePercentage: number, providerRecovery: boolean, at = now) {
    const admission = { providerRecovery };
    return reserveProtectedTailDrainTokens({
        db,
        sessionId,
        runId: `${sessionId}-${at}`,
        trueRawTokens: 9_000,
        usagePercentage,
        ...resolveHistorianDrainBudgetGeometry({ ...pressure, usagePercentage }),
        executeThresholdPercentage: pressure.executeThresholdPercentage,
        now: at,
        ...admission,
    });
}

it("the recovery quota check leaves a spent ordinary pass at 61.5% refused", () => {
    const id = "recovery-check";
    seed(id);
    expect(spent(id, ordinaryPercentage)).toBe(true);
    expect(spent(id, 95, true)).toBe(false);
    expect(spent(id, ordinaryPercentage, false, now + 1)).toBe(true);
    expect(loadProtectedTailMeta(db, id).emergencyDrainActive).toBe(0);
});

it("a recovery reservation charges the window without lending the bypass to an ordinary reservation", () => {
    const id = "recovery-reservation";
    seed(id);
    expect(reserve(id, 95, true)).toMatchObject({
        ok: true,
        overQuotaBypass: true,
        reservedTokens: 9_000,
    });
    expect(reserve(id, ordinaryPercentage, false, now + 1).ok).toBe(false);
    expect(loadProtectedTailMeta(db, id)).toMatchObject({
        emergencyDrainActive: 0,
        protectedTailDrainTokens: spentTokens + 9_000,
    });
});

it("recovery check and reservation never rewrite a latch earned by measured pressure", () => {
    const id = "measured-latch";
    seed(id);
    expect(spent(id, 85)).toBe(false);
    expect(loadProtectedTailMeta(db, id).emergencyDrainActive).toBe(now);
    db.exec("CREATE TEMP TABLE latch_writes (n INTEGER); INSERT INTO latch_writes VALUES (0)");
    db.exec(`CREATE TEMP TRIGGER count_latch_writes AFTER UPDATE OF emergency_drain_active ON session_meta
        BEGIN UPDATE latch_writes SET n = n + 1; END`);
    expect(spent(id, 95, true, now + 100)).toBe(false);
    expect(reserve(id, 95, true, now + 200).ok).toBe(true);
    expect(loadProtectedTailMeta(db, id).emergencyDrainActive).toBe(now);
    expect(db.prepare("SELECT n FROM latch_writes").get()).toEqual({ n: 0 });
    expect(spent(id, ordinaryPercentage, false, now + 300)).toBe(false);
});

it("a recovery pass reports its skipped quota only once across admission paths", () => {
    const spy = spyOn(logger, "sessionLog").mockImplementation(() => {});
    try {
        const skip = { reason: "failure-backoff" as const, nextEligibleAt: now + 60_000 };
        const report = reportProviderRecoveryDrainSkip("recovery-skip");
        report(skip);
        report(skip);
        expect(spy).toHaveBeenCalledTimes(1);
        reportProviderRecoveryDrainSkip("recovery-skip")(skip);
        expect(spy).toHaveBeenCalledTimes(2);
    } finally {
        spy.mockRestore();
    }
});
