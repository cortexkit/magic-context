import { expect, spyOn, test } from "bun:test";
import { getTagsBySession } from "../../features/magic-context/storage";
import { recordOverflowDetected } from "../../features/magic-context/storage-meta-persisted";
import * as incremental from "../../hooks/magic-context/compartment-runner-incremental";
import { oc2ContextFixture } from "./__tests__/oc2-context.fixture";

const refusal = JSON.stringify({ error: { name: "ContextOverflowError", message: "refused" } });

/**
 * After a provider size refusal, OpenCode 2 drops old tool output first and
 * waits for its historian only when the result does not fit. The historian's
 * model call is held open, so a pass that waits stays pending.
 */
test.each([
    ["is sent at once when the drop makes it fit", 1_000, "sent", 6],
    ["waits when even dropping every tool output is not enough", 92_000, "waiting", 0],
] as const)(
    "OpenCode 2: the first message after a size refusal %s",
    async (_, systemTokens, outcome, dropped) => {
        const fixture = await oc2ContextFixture(1205, {
            area: "drop-before-historian-wait",
            instructions: false,
            temporal: false,
            cacheTtl: "never",
            historian: true,
            limit: { context: 100_000, input: 90_000 },
        });
        let release: () => void = () => {};
        const held = new Promise<void>((resolve) => {
            release = resolve;
        });
        // The run starts in the background, a moment after the pass goes on.
        let started: () => void = () => {};
        const historianStarted = new Promise<void>((resolve) => {
            started = resolve;
        });
        const historian = spyOn(incremental, "runCompartmentAgent").mockImplementation(() => {
            started();
            return held;
        });
        try {
            await fixture.pass();
            fixture.setSystem(" the".repeat(systemTokens));
            fixture.user("Inspect the reports.", 1000);
            for (let n = 0; n < 6; n++)
                fixture.respondWithTool(
                    {
                        name: "bash",
                        input: { command: `step ${n}` },
                        output: `output-${n} ${" the".repeat(15_000)}`,
                    },
                    100,
                );
            fixture.user("Go on.", 1000);
            const before = await fixture.pass();
            await fixture.httpReply(before.draft, 400, refusal);
            // The host's failed-step event arms recovery; the fixture has no events.
            const { providerID, id } = before.draft.model;
            recordOverflowDetected(
                fixture.db,
                fixture.session,
                undefined,
                `${providerID}/${id}`,
                "provider_overflow",
            );
            fixture.user("Continue.", 1000);
            const seen = fixture.sessionLogs().length;
            let finished = false;
            const waiting = async () => {
                while (!finished) {
                    await new Promise((resolve) => setTimeout(resolve, 5));
                    if (
                        fixture
                            .sessionLogs()
                            .slice(seen)
                            .some((line) => line.includes("transform: blocking at "))
                    )
                        return "waiting";
                }
                return "finished";
            };
            const pass = fixture.attempt().finally(() => {
                finished = true;
            });
            const first = await Promise.race([
                pass.then(({ error }) => (error === undefined ? "sent" : `refused: ${error}`)),
                waiting(),
            ]);
            expect(first).toBe(outcome);
            const logs = fixture.sessionLogs().slice(seen).join("\n");
            expect(logs.includes("sending without waiting for the compartment agent")).toBe(
                outcome === "sent",
            );
            const droppedNow = getTagsBySession(fixture.db, fixture.session).filter(
                (tag) => tag.type === "tool" && tag.status === "dropped",
            ).length;
            if (dropped === 0) expect(droppedNow).toBe(0);
            else expect(droppedNow).toBeGreaterThan(0);
            await historianStarted;
            expect(historian).toHaveBeenCalledTimes(1);
            release();
            await pass;
            expect(historian).toHaveBeenCalledTimes(1);
        } finally {
            release();
            historian.mockRestore();
            await fixture.cleanup();
        }
    },
    60_000,
);
