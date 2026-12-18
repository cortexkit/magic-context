import { expect, test } from "bun:test";
import { Media } from "@opencode/ai/media";
import {
    getOverflowState,
    loadPersistedUsage,
} from "../../features/magic-context/storage-meta-persisted";
import { largePngBase64 } from "./__tests__/large-png.fixture";
import { oc2ContextFixture } from "./__tests__/oc2-context.fixture";
import { IMAGE_REMOVED_NOTICE } from "./image-budget";
import type { SessionContext } from "./types";

const model = "image-budget-recovery-model";
const limit = { context: 20_000, output: 1_024 };
const imageRefusal = "arm=image-budget-over-window";
const tieredDrop = "emergency tiered drop: ";
const fixedFloorSkip = /fixed floor .* already exceeds ceiling/;
const tinyPng =
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==";
let largePng: string | undefined;

async function fixture(seed: number, subagent = false) {
    const f = await oc2ContextFixture(seed, {
        area: "issue-1140",
        appVersion: "2.5.1",
        model,
        limit,
        instructions: false,
        temporal: false,
        listModels: () => [
            {
                id: model,
                modelID: model,
                providerID: "openai",
                package: "@opencode/ai/providers/openai",
                limit,
                capabilities: { input: ["text", "image"] },
            },
        ],
    });
    if (subagent)
        f.raw.prepare("UPDATE session_v2 SET parent_id = 'ses-parent' WHERE id = ?").run(f.session);
    return f;
}

type Fixture = Awaited<ReturnType<typeof fixture>>;

function seedTools(f: Fixture, imagesOnly: boolean) {
    largePng ??= largePngBase64(0, 1915);
    const file = (data: string) => ({
        type: "file",
        mime: "image/png",
        uri: `data:image/png;base64,${data}`,
    });
    for (let i = 0; i < 9; i++)
        f.respondWithTool({ name: "render_image", input: { i }, output: `Result ${i}.` });
    const files = Array.from({ length: 6 }, (_, i) => [
        ...Array.from({ length: i < 2 ? 84 : 83 }, () => file(tinyPng)),
        ...(i === 5 ? [file(largePng!)] : []),
    ]);
    return (draft: SessionContext, imageMessageID?: string) => {
        let i = 0;
        for (const { content } of draft.messages) {
            for (const part of content) {
                if (part.type !== "tool-result" || i >= files.length) continue;
                const text = `Old result ${i}. ${"Image render details. ".repeat(220)}`;
                part.result = {
                    type: "content",
                    value: [...(imagesOnly ? [] : [{ type: "text", text }]), ...files[i++]!],
                };
            }
        }
        const owner = draft.messages.find(
            (message) => message.id === imageMessageID && imageMessageID,
        );
        owner?.content.push({ type: "media", media: Media.base64(largePng!, "image/png") });
    };
}

for (const subagent of [false, true]) {
    for (const [index, reading] of [10_500, 13_000, 17_500].entries()) {
        test(`image budget recovery: ${subagent ? "subagent" : "primary"}, ${reading}, five turns`, async () => {
            const f = await fixture(601 + index + 3 * Number(subagent), subagent);
            try {
                const attach = seedTools(f, false);
                await f.pass(attach);
                f.respond(1, reading);
                f.user("Review this image alongside the earlier results.", 1000);
                const imageMessageID = f.rows.at(-1)!.id;
                const outcomes = [];
                const refusals = [];
                const drops = [];
                for (let i = 0; i < 5; i++) {
                    if (i > 0) f.user(`Continue the review (${i}).`, 1000);
                    const turn = await f.attempt((draft) => attach(draft, imageMessageID));
                    outcomes.push(turn.error ? "refused" : "sent");
                    if (turn.error) {
                        refusals.push(turn.logs.find((line) => line.includes(imageRefusal)));
                    }
                    if (turn.logs.some((line) => line.includes(tieredDrop))) drops.push(i + 1);
                    if (!turn.error) {
                        expect(JSON.stringify(turn.draft.messages)).not.toContain(
                            IMAGE_REMOVED_NOTICE,
                        );
                        expect(getOverflowState(f.db, f.session).needsEmergencyRecovery).toBe(
                            false,
                        );
                    }
                    // No new provider reading arrives: the next pass must still
                    // use the accepted usage, not the rejected post-budget size.
                    if (reading === 10_500 && i === 2) {
                        expect(loadPersistedUsage(f.db, f.session)?.usage.inputTokens).toBe(
                            reading,
                        );
                        expect(turn.logs).toContainEqual(
                            expect.stringContaining("scheduler_defer"),
                        );
                    }
                }
                expect(outcomes.slice(1)).toEqual(["sent", "sent", "sent", "sent"]);
                expect(refusals).not.toContain(undefined);
                expect(drops).toContain(outcomes[0] === "sent" ? 1 : 2);
            } finally {
                await f.cleanup();
            }
        });
    }
}

test("the force-band tool drop counts the notices in image-only results before estimating the fixed floor", async () => {
    const f = await fixture(607);
    try {
        const attach = seedTools(f, true);
        const imageOnlyHistory = (draft: SessionContext, imageMessageID?: string) => {
            // Keep the text from the fixture's warm-up turns out of the
            // active tail: the evicted images supply almost all droppable mass.
            const firstTool = draft.messages.findIndex(({ content }) =>
                content.some(({ type }) => type === "tool-call"),
            );
            expect(firstTool).toBeGreaterThan(0);
            draft.messages = [
                {
                    ...draft.messages[0]!,
                    content: [{ type: "text", text: "Render the reference images." }],
                },
                ...draft.messages.slice(firstTool),
            ];
            attach(draft, imageMessageID);
        };
        await f.pass(imageOnlyHistory);
        f.respond(1, 18_500);
        f.user("Review this image alongside the earlier results.", 1000);
        const imageMessageID = f.rows.at(-1)!.id;
        const turn = await f.attempt((draft) => imageOnlyHistory(draft, imageMessageID));
        expect(turn.logs).not.toContainEqual(expect.stringMatching(fixedFloorSkip));
        expect(turn.logs).toContainEqual(expect.stringContaining(tieredDrop));
        expect(turn.error).toBeUndefined();
    } finally {
        await f.cleanup();
    }
});

test("an unrefused image-budget session replays its served request byte for byte", async () => {
    const f = await fixture(608);
    try {
        const attach = (draft: SessionContext) =>
            draft.messages[0]!.content.push({
                type: "media",
                media: Media.base64(tinyPng, "image/png"),
            });
        await f.pass(attach);
        f.respond(1, 10_500);
        f.user("Review the image.", 1000);
        const before = await f.pass(attach);
        const repeated = await f.pass(attach);
        expect(repeated.bytes).toBe(before.bytes);
        expect(repeated.logs).not.toContainEqual(expect.stringContaining(tieredDrop));
        expect(getOverflowState(f.db, f.session).needsEmergencyRecovery).toBe(false);
    } finally {
        await f.cleanup();
    }
});

test("a subagent provider overflow leaves the next subagent request byte-identical", async () => {
    const render = async (overflow: boolean) => {
        const f = await fixture(609, true);
        try {
            await f.pass();
            f.respond(1, 10_500);
            f.user("Review the earlier results.", 1000);
            const before = await f.pass();
            if (overflow) {
                await f.httpReply(
                    before.draft,
                    400,
                    "This model's maximum context length is 20000 tokens. Please reduce the length of the messages.",
                );
                expect(getOverflowState(f.db, f.session).emergencyRecoveryOrigin).toBe(
                    "provider_overflow",
                );
            }
            const after = await f.pass();
            expect(getOverflowState(f.db, f.session).needsEmergencyRecovery).toBe(overflow);
            return after.bytes;
        } finally {
            await f.cleanup();
        }
    };
    expect(await render(true)).toBe(await render(false));
});
