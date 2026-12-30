import { expect, test } from "bun:test";
import { Media } from "@opencode/ai/media";
import {
    estimateNativeMediaImageTokens,
    isInlineNativeMediaImage,
} from "../../hooks/magic-context/image-token-estimate";
import {
    ProviderRefusalCounts,
    snapshotRefusalHistory,
} from "../../hooks/magic-context/provider-refusal-count";
import { largePngBase64 } from "./__tests__/large-png.fixture";
import { readOpenCode2RefusalMessage } from "./http-refusal-count";
import {
    budgetImageSizingMessages,
    IMAGE_REMOVED_NOTICE,
    projectImageBudget,
} from "./image-budget";
import { adaptPayload } from "./payload";
import type { SessionContext, V2Message } from "./types";

const png = largePngBase64(0, 48);
const mediaType = "image/png";
const live = (data = png) => ({
    type: "media",
    media: Media.base64(data, mediaType),
    filename: "pixel.png",
});
const flat = (data = png) => ({
    type: "media",
    data,
    mediaType,
    filename: "pixel.png",
    restoredAttachment: true,
});
const user = (...content: V2Message["content"]): V2Message => ({
    id: "photo",
    role: "user",
    content,
});

test("a restored flat image costs the same pixel-based tokens as the host asset", () => {
    // A 48 × 48 image costs ceil(2304 / 750), not the fallback for an unreadable image.
    expect(estimateNativeMediaImageTokens(live())).toBe(4);
    expect(estimateNativeMediaImageTokens(flat())).toBe(4);
    expect(isInlineNativeMediaImage(flat())).toBe(true);
});

test("a restored flat image crosses the same base64 byte budget as the host asset", () => {
    const half = (25 * 1024 * 1024) / 2;
    // Fill the remaining encoded-byte budget with the earlier images, then add
    // one base64 group. This budget counts bytes without parsing the images.
    const oldest = live("A".repeat(half));
    const remaining = "A".repeat(half - png.length);
    const atLimit = live(remaining);
    const overLimit = live(`${remaining}AAAA`);
    for (const image of [live(), flat()]) {
        const exact = [user(oldest, atLimit, image)];
        expect(budgetImageSizingMessages(exact, "2.7.0")).toBe(exact);
        expect(budgetImageSizingMessages([user(oldest, overLimit, image)], "2.7.0")).toEqual([
            user({ type: "text", text: IMAGE_REMOVED_NOTICE }, overLimit, image),
        ]);
    }
});

test("a restored flat image gets the same validation decision as the host asset", () => {
    for (const [data, imageInput, reason] of [
        [png, false, "this model does not support image input"],
        ["not base64!", true, "the image data is empty or not valid base64"],
    ] as const) {
        const model = { imageInput, runtimeProvider: "openai" };
        const expected = [
            user({
                type: "text",
                text: `ERROR: Cannot read "pixel.png" (${reason}). Inform the user.`,
            }),
        ];
        for (const image of [live(data), flat(data)]) {
            expect(projectImageBudget([user(image)], model, "2.7.0").messages).toEqual(expected);
        }
    }
});

test("a restored flat image keeps the refusal count for the same host asset", () => {
    const history = (image: V2Message["content"][number]) =>
        snapshotRefusalHistory([user(image)], readOpenCode2RefusalMessage);
    const refused = history(live());
    const restored = history(flat());
    expect(restored).toEqual(refused);

    const tracker = new ProviderRefusalCounts();
    const model = "openai/vision";
    const pass = tracker.begin("session");
    pass.observeHistory(refused);
    tracker.refusal("session", model, pass, 23_000);

    const retry = tracker.begin("session");
    retry.observeHistory(restored);
    expect(retry.take(model)).toBe(23_000);
});

test("payload projection keeps a restored image flat for sizing and replay capture", () => {
    const image = flat();
    const draft: SessionContext = {
        sessionID: "session",
        model: { providerID: "openai", id: "vision" },
        agent: "build",
        system: [],
        messages: [user(image)],
        options: {},
        tools: {},
    };
    const payload = adaptPayload(draft);
    expect(payload.render(false)[0]?.content).toEqual([image]);
    payload.commit();
    expect(draft.messages[0]?.content).toEqual([image]);
});
