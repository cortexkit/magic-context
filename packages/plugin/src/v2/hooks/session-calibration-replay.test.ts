import { expect, test } from "bun:test";
import { sessionDecisionCalibration } from "../../features/magic-context/session-decision-calibration";
import { oc2ContextFixture } from "./__tests__/oc2-context.fixture";

test("OpenCode 2 replays a request with an old model-name calibration on defer", async () => {
    const f = await oc2ContextFixture(5, {
        area: "session-calibration-replay",
        provider: "gateway",
        model: "claude-opus-5",
    });
    try {
        await f.pass();
        const legacy = {
            revision: "old-table",
            providerId: "gateway",
            modelId: "claude-opus-5",
            source: "model-id",
            proseRatio: 1.571778,
            toolsRatio: 1.551639,
            systemRatio: 1.511497,
        };
        f.db
            .prepare(`UPDATE session_meta SET deferred_execute_state = json_set(
            COALESCE(deferred_execute_state, '{}'), '$.magicContextTokenizerCalibration.active', json(?)
        ) WHERE session_id = ?`)
            .run(JSON.stringify(legacy), f.session);
        const warm = await f.pass();
        const replay = await f.pass();
        expect(replay.logs.join("\n")).toContain("rewrite permission: allowed=false");
        expect(replay.bytes).toBe(warm.bytes);
        expect(sessionDecisionCalibration(f.db, f.session).toolsRatio).toBe(1);
    } finally {
        await f.cleanup();
    }
});
