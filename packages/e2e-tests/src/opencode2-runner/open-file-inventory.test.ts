import { expect, test } from "bun:test";
import { readFileSync } from "node:fs";
import { join } from "node:path";
import { resampleTransientInventory } from "./spawn";

test("open-file inspection resamples a partial inventory without accepting it", () => {
    const samples = [{ status: 1, paths: ["expired-child"] }, { status: 0, paths: ["live-host"] }];
    let calls = 0;
    expect(resampleTransientInventory(() => samples[calls++]!)).toEqual(samples[1]!);
    expect(calls).toBe(2);
});

test("open-file inspection bounds repeated partial inventories", () => {
    let calls = 0;
    expect(resampleTransientInventory(() => { calls++; return { status: 1 }; }).status).toBe(1);
    expect(calls).toBe(3);
});

test("open-file inspection does not retry process or command failures", () => {
    for (const status of [0, 2, null]) {
        let calls = 0;
        expect(resampleTransientInventory(() => { calls++; return { status }; }).status).toBe(status);
        expect(calls).toBe(1);
    }
});

test("both process-group inventories resample: a member can exit between ps and lsof", () => {
    // The OpenCode 1 conversion lane once called lsof directly and failed a run
    // when a short-lived child exited between the two commands.
    for (const file of ["spawn.ts", "conversion-lane.ts"]) {
        const source = readFileSync(join(import.meta.dir, file), "utf8");
        const groupInventories = source.split('pids.join(",")').length - 1;
        expect(groupInventories).toBe(1);
        expect(source).toContain("resampleTransientInventory(");
        const direct = /const result = spawnSync\("lsof", \["-p", pids\.join/.test(source);
        expect(direct).toBe(false);
    }
});
