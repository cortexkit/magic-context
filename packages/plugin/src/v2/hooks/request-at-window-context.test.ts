import { describe, expect, test } from "bun:test";
import { getTagsBySession } from "../../features/magic-context/storage";
import { oc2ContextFixture } from "./__tests__/oc2-context.fixture";

const refusal = JSON.stringify({ error: { name: "ContextOverflowError", message: "refused" } });
/** The window minus the room kept for the reply (`limit.input`). */
const WINDOW = 90_000;

/**
 * An OpenCode 2 session whose system prompt alone is above the 58,500-token
 * ceiling, with two old tool outputs of about 7,500 tokens each. The newest
 * reply reports `reading` input tokens.
 */
async function sessionAtWindow(seed: number, systemTokens: number, reading: number) {
    const fixture = await oc2ContextFixture(seed, {
        area: "request-at-window",
        instructions: false,
        temporal: false,
        cacheTtl: "never",
        limit: { context: 100_000, input: WINDOW },
    });
    fixture.setSystem(" the".repeat(systemTokens));
    await fixture.pass();
    fixture.user("Inspect the reports.", 1000);
    for (let n = 0; n < 2; n++)
        fixture.respondWithTool(
            {
                name: "bash",
                input: { command: `step ${n}` },
                output: `output-${n} ${" the".repeat(7_500)}`,
            },
            n === 1 ? reading : 100,
        );
    fixture.user("Go on.", 1000);
    return {
        fixture,
        dropped: () =>
            getTagsBySession(fixture.db, fixture.session).filter(
                (tag) => tag.type === "tool" && tag.status === "dropped",
            ).length,
    };
}

const planner = (logs: string[]) =>
    logs.filter((line) => line.includes("emergency tiered drop")).join("\n");

describe("OpenCode 2: a request at the window whose fixed part is above the ceiling", () => {
    test.each([
        ["drops all old tool output at 95% by the provider's own reading", 60_000, 86_500, 2],
        ["drops nothing between 85% and 95%", 60_000, 85_000, 0],
        ["drops nothing when the request would still not fit", 90_000, 106_000, 0],
    ] as const)(
        "%s",
        async (_, systemTokens, reading, dropped) => {
            const s = await sessionAtWindow(1202, systemTokens, reading);
            try {
                const { logs } = await s.fixture.attempt();
                expect(planner(logs).includes("drop at the window: all 2 tags")).toBe(dropped > 0);
                if (reading > WINDOW)
                    expect(planner(logs)).toContain("dropping all 2 tags would not make it fit");
                expect(s.dropped()).toBe(dropped);
            } finally {
                await s.fixture.cleanup();
            }
        },
        60_000,
    );

    test("drops all old tool output right after a size refusal, whatever the reading says", async () => {
        const s = await sessionAtWindow(1203, 60_000, 100);
        try {
            const before = await s.fixture.pass();
            expect(s.dropped()).toBe(0);
            await s.fixture.httpReply(before.draft, 400, refusal);
            s.fixture.user("Continue.", 1000);
            const { logs } = await s.fixture.attempt();
            expect(planner(logs)).toContain("provider size refusal");
            expect(planner(logs)).toContain("drop at the window: all 2 tags");
            expect(s.dropped()).toBe(2);
        } finally {
            await s.fixture.cleanup();
        }
    }, 60_000);

    test("a refusal on one model does not count after a switch to another", async () => {
        const s = await sessionAtWindow(1204, 60_000, 100);
        try {
            const before = await s.fixture.pass();
            await s.fixture.httpReply(before.draft, 400, refusal);
            s.fixture.setModel("another-model");
            const { logs } = await s.fixture.attempt();
            expect(planner(logs)).not.toContain("drop at the window");
            expect(s.dropped()).toBe(0);
        } finally {
            await s.fixture.cleanup();
        }
    }, 60_000);
});
