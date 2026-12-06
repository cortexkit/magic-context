import { expect, spyOn, test } from "bun:test";
import { updateSessionMeta } from "../../features/magic-context/storage-meta";
import * as runner from "../../hooks/magic-context/compartment-runner";
import { oc2ContextFixture } from "./__tests__/oc2-context.fixture";

test("passes the configured language to an automatic historian start on OpenCode 2", async () => {
    const f = await oc2ContextFixture(10660, {
        area: "historian-language",
        historian: true,
        instructions: false,
        configOverrides: { language: "zh" },
    });
    const start = spyOn(runner, "startCompartmentAgent").mockImplementation(() => {});
    try {
        updateSessionMeta(f.db, f.session, { compartmentInProgress: true });
        await f.pass();

        expect(start).toHaveBeenCalledTimes(1);
        expect(start.mock.calls[0]?.[0]?.language).toBe("zh");
    } finally {
        start.mockRestore();
        await f.cleanup();
    }
});
