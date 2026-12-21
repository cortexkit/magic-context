import { expect, test } from "bun:test";
import { _resetHarnessForTesting, getHarness, setHarness } from "../../../shared/harness";
import { oc2ContextFixture } from "./oc2-context.fixture";

test("oc2 context fixture restores the default harness after cleanup", async () => {
    _resetHarnessForTesting();
    setHarness("opencode");
    const f = await oc2ContextFixture(9901, { instructions: false, temporal: false });
    try {
        expect(getHarness()).toBe("opencode2");
    } finally {
        await f.cleanup();
    }
    expect(getHarness()).toBe("opencode");
    // Cleanup leaves the harness unlocked so a later test may select another host.
    expect(() => setHarness("opencode2")).not.toThrow();
    _resetHarnessForTesting();
});
