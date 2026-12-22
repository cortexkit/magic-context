import { describe, expect, test } from "bun:test";
import { getTagsBySession } from "../../features/magic-context/storage";
import { recordOverflowDetected } from "../../features/magic-context/storage-meta-persisted";
import { largePngBase64 } from "./__tests__/large-png.fixture";
import { oc2ContextFixture } from "./__tests__/oc2-context.fixture";
import type { SessionContext } from "./types";

const refusal = JSON.stringify({ error: { name: "ContextOverflowError", message: "refused" } });
/** The window minus the room kept for the reply (`limit.input`). */
const WINDOW = 90_000;

/**
 * An OpenCode 2 session whose system prompt alone is above the 58,500-token
 * ceiling, with two old tool outputs of about 7,500 tokens each. The newest
 * reply reports `reading` input tokens.
 */
async function sessionAtWindow(
    seed: number,
    systemTokens: number,
    reading: number,
    imageBudget = false,
) {
    const limit = { context: 100_000, input: WINDOW };
    const fixture = await oc2ContextFixture(seed, {
        area: "request-at-window",
        instructions: false,
        temporal: false,
        cacheTtl: "never",
        limit,
        ...(imageBudget
            ? {
                  appVersion: "2.5.1",
                  listModels: () => [
                      {
                          id: "gpt-4.1",
                          modelID: "gpt-4.1",
                          providerID: "openai",
                          package: "@opencode/ai/providers/openai",
                          limit,
                          capabilities: { input: ["text", "image"] },
                      },
                  ],
              }
            : {}),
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

    test("drops all old tool output after a refusal when the host's image budget changes the count", async () => {
        // The host replaces the older of two large images, so the pass counts the
        // request itself and the planner never sees the refused size.
        const s = await sessionAtWindow(1207, 60_000, 100, true);
        const image = largePngBase64(0, 1915);
        const attach = (draft: SessionContext) => {
            for (const { content } of draft.messages)
                for (const part of content) {
                    if (part.type !== "tool-result") continue;
                    part.result = {
                        type: "content",
                        value: [
                            { type: "text", text: `output ${" the".repeat(7_500)}` },
                            {
                                type: "file",
                                mime: "image/png",
                                uri: `data:image/png;base64,${image}`,
                            },
                        ],
                    };
                }
        };
        try {
            const before = await s.fixture.pass(attach);
            expect(s.dropped()).toBe(0);
            // The host sends images in the provider's own format.
            const sent = structuredClone(before.draft);
            for (const { content } of sent.messages)
                for (const part of content) {
                    const files = (part.result as { value?: unknown } | undefined)?.value;
                    if (!Array.isArray(files)) continue;
                    for (const [index, file] of files.entries())
                        if (file.type === "file")
                            files[index] = { type: "input_image", image_url: file.uri };
                }
            await s.fixture.httpReply(sent, 400, refusal);
            // The host's failed-step event arms recovery; the fixture has no events.
            const { providerID, id } = before.draft.model;
            recordOverflowDetected(
                s.fixture.db,
                s.fixture.session,
                undefined,
                `${providerID}/${id}`,
                "provider_overflow",
            );
            s.fixture.user("Continue.", 1000);
            const { logs } = await s.fixture.attempt(attach);
            expect(planner(logs)).not.toContain("provider size refusal");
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
