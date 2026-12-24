import { expect, test } from "bun:test";
import { SqliteAcquisitionBusyError } from "../../shared/sqlite";
import { oc2ContextFixture } from "./__tests__/oc2-context.fixture";
import { HEAD_IDS } from "./payload";

/** One turn in which only the write that saves the last usage never gets the lock. */
async function turnWithLostLock(enabled: boolean) {
    const f = await oc2ContextFixture(143, {
        area: "usage-lost-lock",
        configOverrides: { compaction: { enabled } },
    });
    try {
        const exec = f.db.exec.bind(f.db);
        let refused = 0;
        f.db.exec = ((sql: string) => {
            if (
                sql.startsWith("BEGIN IMMEDIATE") &&
                new Error().stack?.includes("persistV2UsageReading")
            ) {
                refused++;
                throw new SqliteAcquisitionBusyError(
                    Object.assign(new Error("database is locked"), { code: "SQLITE_BUSY" }),
                );
            }
            return exec(sql);
        }) as typeof f.db.exec;
        const { draft, error, logs } = await f.attempt();
        expect(refused).toBeGreaterThan(0);
        expect(logs.join("\n")).not.toContain("usage-unavailable");
        return { error, logs: logs.join("\n"), firstMessage: draft.messages[0]?.id };
    } finally {
        await f.cleanup();
    }
}

test("a lost lock while the usage is saved ends the turn with the storage notice", async () => {
    expect((await turnWithLostLock(true)).logs).toContain("arm=storage-busy");
});

test("without compaction, a turn keeps its memories when the lock is lost", async () => {
    const { error, firstMessage, logs } = await turnWithLostLock(false);
    expect(error).toBeUndefined();
    expect(logs).not.toContain("arm=");
    expect(firstMessage).toBe(HEAD_IDS[0]);
});
