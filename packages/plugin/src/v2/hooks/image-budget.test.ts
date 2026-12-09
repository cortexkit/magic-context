import { expect, test } from "bun:test";
import { Media } from "@opencode/ai/media";
import versions from "../../../../e2e-tests/opencode2-versions.json";
import { largePngBase64 } from "./__tests__/large-png.fixture";
import { oc2ContextFixture } from "./__tests__/oc2-context.fixture";
import {
    budgetImageSizingMessages,
    hasPostHookImageBudget,
    IMAGE_REMOVED_NOTICE,
} from "./image-budget";
import type { SessionContext, V2Message } from "./types";

test("every pinned OpenCode version using the post-hook image budget has been checked upstream", () => {
    // 2.5.0 and 2.5.1: packages/core/src/session/model-request.ts keeps 2.4.6's
    // post-hook byte counts, oldest-first eviction and 25/15 MiB thresholds.
    const checkedVersions = ["2.4.6", "2.5.0", "2.5.1"];
    expect(versions.compatibility.filter(hasPostHookImageBudget)).toEqual(checkedVersions);
    expect(hasPostHookImageBudget("2.4.5")).toBe(false);
    expect(hasPostHookImageBudget("2.4.6-rc.1")).toBe(false);
    expect(hasPostHookImageBudget("2.4.10")).toBe(true);
    expect(hasPostHookImageBudget(undefined)).toBe(false);
});

let largePng: string | undefined;

function fiveImages() {
    largePng ??= largePngBase64();
    return Array.from({ length: 5 }, (_, i) => ({
        type: "media",
        media: Media.base64(largePng!, "image/png"),
        filename: `image-${i}.png`,
    }));
}

test("the rolling byte budget replaces four of five 16 MiB images, keeping the newest", () => {
    const content = fiveImages();
    const messages = [{ role: "user", content }];
    const budgeted = budgetImageSizingMessages(messages);
    const notice = { type: "text", text: IMAGE_REMOVED_NOTICE };
    expect(budgeted[0]?.content).toEqual([notice, notice, notice, notice, content[4]]);
    expect(budgeted[0]?.content.at(-1)).toBe(content[4]);
    expect(messages[0]?.content.every((part) => part.type === "media")).toBe(true);
});

test("tool data URIs include the prefix in the budget; remote URLs and audio add no image bytes", () => {
    const mib = 1024 * 1024;
    const old = { type: "media", media: Media.base64("A".repeat(15 * mib), "image/png") };
    const remote = { type: "file", mime: "image/png", uri: "https://example.test/remote.png" };
    const prefix = "data:image/png;base64,";
    const inline = {
        type: "file",
        mime: "image/png",
        uri: prefix + "A".repeat(10 * mib - prefix.length),
    };
    const audio = { type: "media", media: Media.base64("A".repeat(16 * mib), "audio/mpeg") };
    const newest = { type: "media", media: Media.bytes(new Uint8Array(1), "image/png") };
    const messages: V2Message[] = [
        { role: "user", content: [old] },
        {
            role: "tool",
            content: [
                { type: "tool-result", result: { type: "content", value: [remote, inline] } },
            ],
        },
        { role: "user", content: [audio] },
    ];
    expect(budgetImageSizingMessages(messages)).toBe(messages);
    const budgeted = budgetImageSizingMessages([...messages, { role: "user", content: [newest] }]);
    expect(budgeted[0]?.content).toEqual([{ type: "text", text: IMAGE_REMOVED_NOTICE }]);
    expect(budgeted[1]).toBe(messages[1]);
    expect(budgeted[2]).toBe(messages[2]);
    expect(budgeted[3]?.content[0]).toBe(newest);

    // At 25 MiB + one URI character the tool file itself crosses the trigger.
    inline.uri += "A";
    expect(budgetImageSizingMessages(messages)[0]?.content[0]?.text).toBe(IMAGE_REMOVED_NOTICE);
});

test("a tool image removed by the budget contributes the notice as tool result text", () => {
    const [image] = fiveImages();
    const content = [
        { type: "text", text: "Result:" },
        { type: "file", mime: "image/png", uri: `data:image/png;base64,${largePng}` },
    ];
    const messages = budgetImageSizingMessages([
        {
            role: "tool",
            content: [{ type: "tool-result", result: { type: "content", value: content } }],
        },
        { role: "user", content: [image!] },
    ]);
    expect(messages[0]?.content[0]?.result).toEqual({
        type: "text",
        value: `Result:\n${IMAGE_REMOVED_NOTICE}`,
    });
    expect(messages[1]?.content).toEqual([{ type: "text", text: IMAGE_REMOVED_NOTICE }]);
});

test.each([
    { version: "2.4.6", seed: 246, extraText: "", refused: false },
    { version: "2.4.5", seed: 245, extraText: "", refused: true },
    {
        version: "2.4.6",
        seed: 247,
        extraText: "This text still exceeds the context window. ".repeat(4_000),
        refused: true,
    },
])("MC-H06 uses the OpenCode $version image budget (refused: $refused)", async ({
    version,
    seed,
    extraText,
    refused,
}) => {
    const f = await oc2ContextFixture(seed, {
        area: "image-budget",
        appVersion: version,
        model: "image-budget-model",
        limit: { context: 20_000, output: 1_024 },
    });
    try {
        const images = fiveImages();
        f.user(`Count these PNG images. ${extraText}`, 1000);
        const turn = await f.attempt((draft) => {
            // Include only the unanswered turn. The fixture's earlier rows
            // would also count towards the first-pass pressure.
            draft.messages = draft.messages.slice(-1);
            draft.messages[0]!.content.push(...images);
        });
        expect(turn.logs).toContainEqual(
            expect.stringContaining("transform: over-window first pass"),
        );
        if (refused) {
            expect(turn.error).toBeDefined();
            expect(turn.logs).toContainEqual(expect.stringContaining("(MC-H06)"));
        } else {
            expect(turn.error).toBeUndefined();
            const parts = turn.draft.messages.flatMap((message) => message.content);
            const media = parts.filter((part) => part.type === "media");
            expect(media.map((part) => part.media)).toEqual(images.map((part) => part.media));
            expect(parts.some((part) => part.text === IMAGE_REMOVED_NOTICE)).toBe(false);
        }
    } finally {
        await f.cleanup();
    }
});

test("the generate checkpoint guard budgets images without replacing the draft attachments", async () => {
    const f = await oc2ContextFixture(248, {
        area: "image-budget",
        appVersion: "2.4.6",
        model: "image-budget-model",
        limit: { context: 20_000, output: 1_024 },
    });
    try {
        const images = fiveImages();
        const checkpoint: V2Message = {
            role: "user",
            content: [
                {
                    type: "text",
                    text: "<conversation-checkpoint>Previous context</conversation-checkpoint>",
                },
            ],
        };
        const draft = await f.generate(
            "Count these images in the new request.",
            (input: SessionContext) => {
                input.messages = [checkpoint, { role: "user", content: images }];
            },
        );
        expect(
            draft.messages
                .flatMap((message) => message.content)
                .filter((part) => part.type === "media"),
        ).toEqual(images);
    } finally {
        await f.cleanup();
    }
});
