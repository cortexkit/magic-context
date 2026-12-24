import { describe, expect, test } from "bun:test";
import { Media } from "@opencode/ai/media";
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
    { imageBudget = false, subagent = false } = {},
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
    if (subagent)
        fixture.raw
            .prepare("UPDATE session_v2 SET parent_id = 'ses-parent' WHERE id = ?")
            .run(fixture.session);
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

/**
 * The host's failed-step event arms recovery; the fixture has no events. Only a
 * primary session uses that recovery.
 */
function armRecovery(
    { fixture }: Awaited<ReturnType<typeof sessionAtWindow>>,
    { model }: SessionContext,
) {
    recordOverflowDetected(
        fixture.db,
        fixture.session,
        undefined,
        `${model.providerID}/${model.id}`,
        "provider_overflow",
    );
}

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

    test("a long message after a refusal does not hide a fixed part that is too large", async () => {
        // Above the ceiling by less than the message holds: taking the message off
        // the refused size, which never held it, would look repairable.
        const s = await sessionAtWindow(1208, 65_000, 100, { subagent: true });
        try {
            const before = await s.fixture.pass();
            await s.fixture.httpReply(before.draft, 400, refusal);
            s.fixture.user(" the".repeat(26_000), 1000);
            const { logs } = await s.fixture.attempt();
            expect(planner(logs)).toContain("dropping all 2 tags would not make it fit");
            expect(s.dropped()).toBe(0);
        } finally {
            await s.fixture.cleanup();
        }
    }, 60_000);

    test.each([
        // The fixed part leaves room, but the message fills the window alone.
        ["primary, long message", false, 1210, 1_000, 60_000, 90_000, 0],
        ["subagent, long message", true, 1211, 1_000, 60_000, 90_000, 2],
        // The fixed part is above the ceiling, but the reading holds less of it.
        ["primary, large fixed part", false, 1212, 60_000, 68_000, 30_000, 0],
    ] as const)(
        "when no drop can make it fit after a refusal, only a subagent tries one (%s)",
        async (_, subagent, seed, systemTokens, reading, next, dropped) => {
            // In a chat a summary can still make room. After a subagent's pass
            // nothing does, and the refused size is a local count that may be wrong.
            const s = await sessionAtWindow(seed, systemTokens, reading, { subagent });
            try {
                const before = await s.fixture.pass();
                expect(s.dropped()).toBe(0);
                await s.fixture.httpReply(before.draft, 400, refusal);
                if (!subagent) armRecovery(s, before.draft);
                s.fixture.user(" the".repeat(next), 1000);
                const { logs } = await s.fixture.attempt();
                expect(s.dropped()).toBe(dropped);
                if (!subagent)
                    expect(planner(logs)).toContain("dropping all 2 tags would not make it fit");
            } finally {
                await s.fixture.cleanup();
            }
        },
        60_000,
    );

    describe("when the host's image budget replaces images", () => {
        const image = largePngBase64(0, 1915);
        /** The first `results` tool outputs carry a large image; the host keeps the newest image. */
        const attach = (draft: SessionContext, results = 2) => {
            let left = results;
            for (const { content } of draft.messages)
                for (const part of content) {
                    if (part.type !== "tool-result" || left-- <= 0) continue;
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
        /** The provider refuses this draft. The host sends images in the provider's own format. */
        const refuse = async (
            s: Awaited<ReturnType<typeof sessionAtWindow>>,
            draft: SessionContext,
        ) => {
            const sent = structuredClone(draft);
            for (const { content } of sent.messages)
                for (const part of content) {
                    const files = (part.result as { value?: unknown } | undefined)?.value;
                    if (!Array.isArray(files)) continue;
                    for (const [index, file] of files.entries())
                        if (file.type === "file")
                            files[index] = { type: "input_image", image_url: file.uri };
                }
            await s.fixture.httpReply(sent, 400, refusal);
        };

        test.each([
            ["primary session: drops all old tool output", false, 1207, "Continue.", 2],
            ["subagent: drops all old tool output", true, 1209, "Continue.", 2],
            // The count of this request already holds the next message. Counted a second
            // time, its 20,000 tokens would not fit.
            ["primary session: counts a long message once", false, 1216, " the".repeat(20_000), 2],
            ["subagent: counts a long message once", true, 1217, " the".repeat(20_000), 2],
            [
                "subagent: drops nothing when it would still not fit",
                true,
                1214,
                " the".repeat(30_000),
                0,
            ],
        ] as const)(
            "%s right after a refusal",
            async (_, subagent, seed, next, dropped) => {
                const s = await sessionAtWindow(seed, 63_000, 100, { imageBudget: true, subagent });
                try {
                    const before = await s.fixture.pass(attach);
                    expect(s.dropped()).toBe(0);
                    await refuse(s, before.draft);
                    if (!subagent) armRecovery(s, before.draft);
                    s.fixture.user(next, 1000);
                    const { logs } = await s.fixture.attempt(attach);
                    expect(planner(logs)).toContain(
                        dropped > 0
                            ? "drop at the window: all 2 tags"
                            : "dropping all 2 tags would not make it fit",
                    );
                    expect(s.dropped()).toBe(dropped);
                } finally {
                    await s.fixture.cleanup();
                }
            },
            60_000,
        );

        test("does not count an image the host has replaced since the refusal", async () => {
            // The refused request held one large image, which the host still kept. The
            // next message brings another, so the host replaces the first one. Counted
            // as if it were still there, the request would not fit after the drop.
            const s = await sessionAtWindow(1215, 85_000, 100, {
                imageBudget: true,
                subagent: true,
            });
            try {
                const first = (draft: SessionContext) => attach(draft, 1);
                const before = await s.fixture.pass(first);
                await refuse(s, before.draft);
                s.fixture.user("Compare it with this one.", 1000);
                const { logs } = await s.fixture.attempt((draft) => {
                    first(draft);
                    draft.messages
                        .at(-1)
                        ?.content.push({ type: "media", media: Media.base64(image, "image/png") });
                });
                expect(planner(logs)).toContain("drop at the window: all 2 tags");
                expect(s.dropped()).toBe(2);
            } finally {
                await s.fixture.cleanup();
            }
        }, 60_000);
    });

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
