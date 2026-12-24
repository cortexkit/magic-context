import { expect, test } from "bun:test";
import { oc2ContextFixture, prose } from "./__tests__/oc2-context.fixture";

test("a summary ending on an omitted failed attempt does not degrade later requests", async () => {
    const f = await oc2ContextFixture(121_302, { area: "oc2-failed-attempt", temporal: false });
    try {
        await f.pass();
        f.user(`question ${prose}`, 60_000);
        f.respond();
        const failed = f.rows.at(-1)!.id;
        f.respond();
        f.user(`next ${prose}`, 1000);
        const error = { type: "provider.transport", message: "stopped", status: 200 };
        f.raw.prepare("UPDATE session_message SET data = ? WHERE id = ?").run(
            JSON.stringify({
                content: [
                    {
                        type: "tool",
                        id: "call-failed",
                        name: "shell",
                        executed: false,
                        state: { status: "error", input: {}, error },
                        time: { created: 1, completed: 2 },
                    },
                ],
                model: { providerID: "openai", id: "gpt-4.1" },
                finish: "error",
                error,
                time: { created: 1, completed: 2 },
            }),
            failed,
        );
        f.compartment(f.rows.findIndex((row) => row.id === failed));
        f.idle();
        f.setSystem("A changed system prompt lets the next pass render the history head again.");
        const pass = () =>
            f.pass((draft) => {
                draft.messages = draft.messages.filter((message) => message.id !== failed);
            });
        await pass();
        const baseline = f.db
            .query<{ id: string }, [string]>(
                "SELECT cached_m0_last_baseline_end_message_id AS id FROM session_meta WHERE session_id = ?",
            )
            .get(f.session);
        expect(baseline?.id).toBe(failed);

        const logs = [...(await pass()).logs, ...(await pass()).logs];
        const degraded = logs.filter((line) =>
            /degraded (mode|null boundary)|compartment injection degraded/.test(line),
        );
        expect(degraded).toEqual([]);
    } finally {
        await f.cleanup();
    }
});
