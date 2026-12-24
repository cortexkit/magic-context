import { expect, test } from "bun:test";
import { oc2ContextFixture, prose } from "./__tests__/oc2-context.fixture";

const error = { type: "provider.transport", message: "stopped", status: 200 };

// OpenCode leaves such an answer out of its requests since 2.3.0.
test.each([
    ["2.6.7", false],
    ["2.2.0", true],
])("a summary can end on an answer that failed before anything ran, on OpenCode %s", async (appVersion, sent) => {
    const f = await oc2ContextFixture(121_302, {
        area: "oc2-failed-attempt",
        temporal: false,
        appVersion,
    });
    try {
        await f.pass();
        f.user(`question ${prose}`, 60_000);
        const failed = f.respondStored({
            finish: "error",
            error,
            content: [
                {
                    type: "tool",
                    id: "call-failed",
                    name: "shell",
                    executed: false,
                    state: { status: "error", input: {}, content: [], error },
                    time: { created: 1, completed: 2 },
                },
            ],
        });
        f.respond();
        f.user(`next ${prose}`, 1000);
        f.compartment(f.rows.findIndex((row) => row.id === failed));
        f.idle();
        f.setSystem("A changed system prompt lets the next pass render the history head again.");
        const first = await f.pass();
        expect(first.inputIds.includes(failed)).toBe(sent);
        const baseline = f.db
            .query<{ id: string }, [string]>(
                "SELECT cached_m0_last_baseline_end_message_id AS id FROM session_meta WHERE session_id = ?",
            )
            .get(f.session);
        expect(baseline?.id).toBe(failed);

        for (const { draft, logs } of [await f.pass(), await f.pass()]) {
            const degraded = logs.filter((line) =>
                /degraded (mode|null boundary)|compartment injection degraded/.test(line),
            );
            expect(degraded).toEqual([]);
            // The summary covers the failed answer, so it isn't sent beside it.
            expect(draft.messages.map((message) => message.id)).not.toContain(failed);
        }
    } finally {
        await f.cleanup();
    }
});
