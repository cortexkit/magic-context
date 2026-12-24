import { expect, test } from "bun:test";
import { SqliteAcquisitionBusyError } from "../../shared/sqlite";
import { oc2ContextFixture } from "./__tests__/oc2-context.fixture";

test("a lost lock while the usage is saved ends the turn with the storage notice", async () => {
    const f = await oc2ContextFixture(143, { area: "usage-lost-lock" });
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
        const turn = await f.attempt();
        expect(refused).toBeGreaterThan(0);
        const logs = turn.logs.join("\n");
        expect(logs).not.toContain("usage-unavailable");
        expect(logs).toContain("arm=storage-busy");
    } finally {
        await f.cleanup();
    }
});
