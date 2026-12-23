import { expect, spyOn, test } from "bun:test";
import { Media } from "@opencode/ai/media";
import { Message } from "@opencode/ai/schema/messages";
import versions from "../../../../e2e-tests/opencode2-versions.json";
import { recordOverflowDetected } from "../../features/magic-context/storage-meta-persisted";
import * as wire from "../../hooks/magic-context/final-wire-token-estimate";
import * as compartments from "../../hooks/magic-context/transform-compartment-phase";
import * as postprocess from "../../hooks/magic-context/transform-postprocess-phase";
import * as models from "../../shared/models-dev-cache";
import { aborted } from "../event-subscription.fixture";
import { rememberHostMedia, resetHostMediaForTests } from "../fold/host-media";
import { largePngBase64 } from "./__tests__/large-png.fixture";
import { installBusyAdmission, oc2ContextFixture } from "./__tests__/oc2-context.fixture";
import {
    budgetImageSizingMessages,
    hasPostHookImageBudget,
    IMAGE_REMOVED_NOTICE,
    projectImageBudget,
} from "./image-budget";
import { HEAD_IDS } from "./payload";
import * as notices from "./storage-notice";
import type { SessionContext, V2Message } from "./types";

test("every pinned OpenCode version using the post-hook image budget has been checked upstream", () => {
    // 2.5 keeps 2.4.6's rules; 2.6.3 through 2.6.6 keep 2.6.0's media limits.
    const checkedVersions = [
        "2.4.6",
        "2.5.0",
        "2.5.1",
        "2.6.0",
        "2.6.3",
        "2.6.4",
        "2.6.5",
        "2.6.6",
    ];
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

const attachHeavyHistory = (draft: SessionContext, tiny = tinyImages(500)) => {
    const [older, newer] = fiveImages();
    draft.messages.find((m) => m.role === "user")!.content.push(...tiny, older!);
    draft.messages.at(-1)!.content.push(newer!);
};

for (const [seed, guard, log] of [
    [255, "unresolved boundary", "history boundary unresolved:"],
    [256, "degraded pass", "degraded pass over the context limit:"],
    [257, "historian wait", "transform: historian join refusal:"],
    [258, "emergency admission", "transform: bumping percentage to 95%"],
    [263, "signed thinking fit", "over the model window after stripping signed thinking"],
] as const) {
    test(`the ${guard} sizes the post-budget request before admission`, async () => {
        const f = await imageFixture(seed, "2.5.1");
        const runPostprocess = postprocess.runPostTransformPhase;
        const runCompartments = compartments.runCompartmentPhase;
        const admission = spyOn(postprocess, "evaluateEmergencyFailClosed");
        let applyFault = false;
        const post = spyOn(postprocess, "runPostTransformPhase").mockImplementation(
            async (args) => {
                const result = await runPostprocess(args);
                if (!applyFault) return result;
                // Hold the real rendered draft fixed while selecting the final guard.
                if (guard === "unresolved boundary")
                    return { ...result, prefixTrimStatus: "refused" };
                if (guard === "degraded pass") args.passOutcome.record("image-strip-exception");
                if (guard === "historian wait") return { ...result, bustedThisPass: true };
                if (guard === "signed thinking fit")
                    return { ...result, bustedThisPass: true, thinkingReleasedForFit: true };
                return result;
            },
        );
        const history = spyOn(compartments, "runCompartmentPhase").mockImplementation(
            async (args) => {
                const result = await runCompartments(args);
                return applyFault && guard === "historian wait"
                    ? { ...result, historianJoinTimedOut: true }
                    : result;
            },
        );
        try {
            await f.pass();
            f.respond(1, 10_000);
            f.user("Review the attachments.", 1000);
            if (guard === "emergency admission")
                recordOverflowDetected(f.db, f.session, 20_000, "openai/image-budget-model");
            applyFault = true;
            const turn = await f.attempt((draft) => attachHeavyHistory(draft));
            expect(turn.logs).toContainEqual(expect.stringContaining(log));
            if (guard === "emergency admission") {
                const request = admission.mock.calls.at(-1)?.[0].recoveryServedRequest;
                expect(request?.tokens).toBeGreaterThan(
                    request?.lineTokens ?? Number.POSITIVE_INFINITY,
                );
                expect(turn.error).toBeDefined();
            }
        } finally {
            admission.mockRestore();
            post.mockRestore();
            history.mockRestore();
            await f.cleanup();
        }
    });
}

const tinyPng =
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==";

function tinyImages(count: number) {
    return Array.from({ length: count }, () => ({
        type: "media",
        media: Media.base64(tinyPng, "image/png"),
    }));
}

function imageFixture(
    seed: number,
    version: string | undefined,
    eventStream?: (options: { signal: AbortSignal }) => AsyncIterable<unknown>,
) {
    const model = "image-budget-model";
    const limit = { context: 20_000, output: 1_024 };
    return oc2ContextFixture(seed, {
        area: "issue-1117",
        eventStream,
        appVersion: version,
        model,
        limit,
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
}

test("OpenCode 2.4.4 serves the same bytes as the legacy sizing path", async () => {
    const render = async (version: string | undefined) => {
        const f = await imageFixture(264, version);
        try {
            const attach = (draft: SessionContext) =>
                draft.messages.find((m) => m.role === "user")!.content.push(...tinyImages(3));
            const first = await f.pass(attach);
            f.respond(1, 10_000);
            f.user("Review this image.", 1000);
            const warm = await f.pass(attach);
            const replay = await f.generate("And which of these is newest?", attach);
            return [first.bytes, warm.bytes, JSON.stringify(replay.messages)];
        } finally {
            await f.cleanup();
        }
    };
    expect(await render("2.4.4")).toEqual(await render(undefined));
});

test.each([
    "2.4.4",
    "2.5.1",
])("OpenCode %s uses the version's checkpoint admission without a draft limit", async (version) => {
    const f = await imageFixture(version === "2.4.4" ? 283 : 284, version);
    const checkpoint = `<conversation-checkpoint><summary>${"checkpoint summary ".repeat(24_000)}</summary></conversation-checkpoint>`;
    try {
        const run = f.generate("Review the previous work.", (draft) => {
            delete draft.model.limit;
            draft.messages.unshift({ role: "user", content: [{ type: "text", text: checkpoint }] });
        });
        if (version === "2.4.4") {
            const draft = await run;
            expect(draft.messages[0]?.content).toEqual([{ type: "text", text: checkpoint }]);
            expect(f.sessionLogs()).not.toContainEqual(
                expect.stringContaining("checkpoint-over-window"),
            );
        } else {
            await expect(run).rejects.toThrow("Magic Context refused an oversized host checkpoint");
            expect(f.sessionLogs()).toContainEqual(
                expect.stringContaining("checkpoint-over-window"),
            );
        }
    } finally {
        await f.cleanup();
    }
});

function textAndImageTokens(messages: V2Message[]) {
    return messages.reduce(
        (sum, { role, content }) =>
            sum + wire.estimateMessageTokens({ info: { role }, parts: content }).conversation,
        0,
    );
}

test("a deleted side question still refuses oversized input without rearming recovery", async () => {
    const remove = Promise.withResolvers<string>();
    const handled = Promise.withResolvers<void>();
    const f = await imageFixture(2810, "2.5.1", async function* ({ signal }) {
        const sessionID = await remove.promise;
        yield { type: "session.deleted", data: { sessionID } };
        handled.resolve();
        await aborted(signal);
    });
    const drop = spyOn(notices, "dropStorageNotices").mockImplementation(async () => {
        remove.resolve(f.session);
        await handled.promise;
        return 0;
    });
    try {
        await expect(
            f.generate("Which image is newest?", (draft) => {
                draft.messages
                    .find((m) => m.role === "user")!
                    .content.push(...tinyImages(500), ...fiveImages().slice(0, 2));
            }),
        ).rejects.toThrow("over the model's context window");
        expect(drop).toHaveBeenCalled();
        expect(
            f.db.prepare("SELECT 1 FROM session_meta WHERE session_id=?").all(f.session),
        ).toEqual([]);
    } finally {
        drop.mockRestore();
        remove.resolve(f.session);
        await f.cleanup();
    }
});

test("an evicting cold side question cannot send a conversation already over the window", async () => {
    const f = await imageFixture(280, "2.5.1");
    try {
        // No preceding context hook means there is no generate replay to match.
        let candidate: SessionContext | undefined;
        const result = await f
            .generate("And which of these is newest?", (draft) => {
                draft.messages
                    .find((m) => m.role === "user")!
                    .content.push(...tinyImages(500), ...fiveImages().slice(0, 2));
                candidate = draft;
            })
            .catch((error: unknown) => error);
        expect(candidate).toBeDefined();
        expect(textAndImageTokens(candidate!.messages)).toBeLessThan(20_000);
        expect(textAndImageTokens(budgetImageSizingMessages(candidate!.messages))).toBeGreaterThan(
            20_000,
        );
        expect(result).toBeInstanceOf(Error);
        expect(f.sessionLogs()).toContainEqual(
            expect.stringContaining("arm=image-budget-over-window"),
        );
    } finally {
        await f.cleanup();
    }
});

for (const [seed, version] of [
    [250, "2.4.4"],
    [251, "2.5.1"],
] as const) {
    test(`MC-H06 final fit on OpenCode ${version} counts the tags that the request sends`, async () => {
        const f = await imageFixture(seed, version);
        const count = spyOn(wire, "estimateFinalWireInputTokens");
        try {
            f.respond();
            f.user("Count these images.", 1000);
            const turn = await f.attempt((draft) => {
                draft.tools.ctx_reduce = {
                    description: "Reduce context",
                    input: { type: "object" },
                };
                draft.messages = draft.messages.slice(-3);
                draft.messages.at(-1)!.content.push(...fiveImages());
            });
            expect(turn.logs).toContainEqual(
                expect.stringContaining("transform: over-window first pass"),
            );
            const fit = count.mock.calls
                .filter(([input]) =>
                    input.messages.some((m) =>
                        (m.parts as V2Message["content"]).some((p) =>
                            version === "2.5.1"
                                ? p.text === IMAGE_REMOVED_NOTICE
                                : p.type === "media",
                        ),
                    ),
                )
                .at(-1)?.[0];
            const assistant = fit?.messages.find((m) => m.info.role === "assistant");
            const assistantText = (assistant?.parts as V2Message["content"] | undefined)?.at(
                -1,
            )?.text;
            expect(assistantText).toMatch(/^§\d+§/);
            if (version === "2.5.1") {
                expect(turn.error).toBeUndefined();
                expect(assistantText).toBe(
                    turn.draft.messages.find((m) => m.role === "assistant")?.content.at(-1)?.text,
                );
            } else {
                expect(turn.error).toBeDefined();
                expect(turn.logs).toContainEqual(expect.stringContaining("(MC-H06)"));
            }
        } finally {
            count.mockRestore();
            await f.cleanup();
        }
    });

    test(`warm append on OpenCode ${version} fits the request after the host image budget`, async () => {
        const f = await imageFixture(seed + 2, version);
        try {
            const [older, newer] = fiveImages();
            const tiny = tinyImages(500);
            const attachHistory = (draft: SessionContext) => {
                draft.messages.find((m) => m.role === "user")!.content.push(...tiny, older!);
            };
            await f.pass(attachHistory);
            f.respond(1, 10_000);
            f.user("Count the new image. ".repeat(300), 1000);
            const turn = await f.attempt((draft) => {
                attachHistory(draft);
                draft.messages.at(-1)!.content.push(newer!);
            });
            if (turn.error) {
                expect(version).toBe("2.5.1");
                expect(turn.logs).toContainEqual(expect.stringContaining("(MC-H06)"));
            } else {
                const sent =
                    version === "2.5.1"
                        ? budgetImageSizingMessages(turn.draft.messages)
                        : turn.draft.messages;
                expect(textAndImageTokens(sent)).toBeLessThanOrEqual(20_000);
            }
        } finally {
            await f.cleanup();
        }
    });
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

const vision = { runtimeProvider: "openai", imageInput: true };

test("inline image validation excludes rejected bytes before applying the fixed budget", () => {
    const invalid = (data: string) => ({
        type: "media",
        media: Media.base64(data, "Image/PNG; name=asset"),
    });
    const bigPdf = invalid(`JVBERi0xLjcg${"A".repeat(26 * 1024 * 1024)}`);
    const badEncoding = invalid("not-base64!");
    const mislabeledAudio = {
        type: "media",
        media: Media.bytes(Buffer.from("RIFF0000WAVE"), "image/jpeg"),
    };
    const [image] = fiveImages();
    const draft = [{ role: "user", content: [image!, bigPdf, badEncoding, mislabeledAudio] }];
    const projected = projectImageBudget(draft, vision);
    expect(projected.evictedImages).toBe(false);
    expect(projected.messages[0]?.content).toEqual([
        image!,
        {
            type: "text",
            text: expect.stringContaining("unsupported image format: application/pdf"),
        },
        { type: "text", text: expect.stringContaining("not valid base64") },
        { type: "text", text: expect.stringContaining("unsupported image format: audio/wav") },
    ]);
    expect(draft[0]?.content.every((p) => p.type === "media")).toBe(true);
});

test("a tool image's repaired MIME determines xAI support and the counted data URI", () => {
    const gif = "R0lGODlh";
    const content = [
        {
            type: "file",
            mime: "image/gif",
            uri: `data:image/gif;base64,${fiveImages()[0]!.media.source.data}`,
        },
        { type: "file", mime: "image/png", uri: `data:image/png;base64,${gif}` },
    ];
    const draft = [
        {
            role: "tool",
            content: [{ type: "tool-result", result: { type: "content", value: content } }],
        },
    ];
    const projected = projectImageBudget(draft, { runtimeProvider: "xai", imageInput: true });
    expect(projected.evictedImages).toBe(false);
    expect(projected.messages[0]?.content[0]?.result).toEqual({
        type: "content",
        value: [
            { type: "file", mime: "image/png", uri: `data:image/png;base64,${largePng}` },
            { type: "text", text: expect.stringContaining("does not support image/gif input") },
        ],
    });
    expect(content[0]?.mime).toBe("image/gif");
});

test("a text-only model cannot trigger image eviction, and an unknown model is not guessed", () => {
    const draft = [{ role: "user", content: fiveImages() }];
    expect(projectImageBudget(draft, undefined)).toEqual({ messages: draft, evictedImages: false });
    const projected = projectImageBudget(draft, { ...vision, imageInput: false });
    expect(projected.evictedImages).toBe(false);
    expect(projected.messages[0]?.content).toEqual(
        draft[0]?.content.map((image) => ({
            type: "text",
            text: `ERROR: Cannot read "${image.filename}" (this model does not support image input). Inform the user.`,
        })),
    );
});

test.each([
    "capabilities",
    "provider",
    "window",
] as const)("generate logs missing %s once and does not guess", async (missing) => {
    const model = `issue-1117-missing-${missing}`;
    const seed = { capabilities: 281, window: 282, provider: 285 }[missing];
    const f = await oc2ContextFixture(seed, {
        area: "issue-1117",
        appVersion: "2.5.1",
        model,
        limit: { context: 20_000 },
        listModels:
            missing === "capabilities"
                ? undefined
                : () => [
                      {
                          id: model,
                          providerID: "openai",
                          // The limit on the hook draft alone must never trigger this refusal.
                          limit: { context: missing === "window" ? 0 : 20_000 },
                          capabilities: { input: ["text", "image"] },
                          ...(missing === "window"
                              ? { modelID: model, package: "@opencode/ai/providers/openai" }
                              : {}),
                      },
                  ],
    });
    try {
        const attach = (draft: SessionContext) =>
            draft.messages[0]!.content.push(...tinyImages(500), ...fiveImages().slice(0, 2));
        // There is no prior main request for generate to replay. These images
        // would exceed the window after eviction, if we could prove eviction.
        for (let n = 0; n < 2; n++) {
            const draft = await f.generate("And which of these is newest?", attach);
            expect(draft.messages[0]?.content.filter((part) => part.type === "media")).toHaveLength(
                502,
            );
            expect(textAndImageTokens(draft.messages)).toBeLessThan(20_000);
            expect(textAndImageTokens(budgetImageSizingMessages(draft.messages))).toBeGreaterThan(
                20_000,
            );
        }
        const diagnostic = {
            capabilities: "catalog input capabilities unavailable",
            provider: "runtime provider unavailable",
            window: "input window unavailable",
        }[missing];
        expect(f.sessionLogs().filter((line) => line.includes(diagnostic))).toHaveLength(1);
        expect(f.sessionLogs()).not.toContainEqual(
            expect.stringContaining("arm=image-budget-over-window"),
        );
    } finally {
        await f.cleanup();
    }
});

test("a model update invalidates the provider used for image eviction", async () => {
    const update = Promise.withResolvers<void>();
    const processed = Promise.withResolvers<void>();
    const model = "image-budget-canonical-reload";
    const limit = { context: 20_000, output: 1_024 };
    let canonical = "xai";
    const f = await oc2ContextFixture(286, {
        area: "issue-1117",
        appVersion: "2.5.1",
        model,
        limit,
        listModels: () => [
            {
                id: model,
                modelID: model,
                package: "@opencode/ai/providers/openai",
                providerID: "openai",
                canonical,
                limit,
                capabilities: { input: ["text", "image"] },
            },
        ],
        eventStream: async function* () {
            await update.promise;
            yield { type: "model.updated" };
            processed.resolve();
        },
    });
    try {
        const largeGif = {
            type: "media",
            media: Media.base64(`R0lGODlh${"A".repeat(26 * 1024 * 1024)}`, "image/gif"),
        };
        const generate = () =>
            f.generate("Review these images.", (draft) => {
                draft.messages[0]!.content.push(...tinyImages(550), largeGif);
            });
        await generate();
        canonical = "openai";
        update.resolve();
        await processed.promise;
        await expect(generate()).rejects.toThrow("over the model's context window");
    } finally {
        update.resolve();
        await f.cleanup();
    }
});

test.each([
    [287, "available"],
    [288, "missing"],
] as const)("main image admission survives mid-pass catalog invalidation (%i, %s route)", async (seed, route) => {
    const update = Promise.withResolvers<void>();
    const processed = Promise.withResolvers<void>();
    const model = `image-budget-invalidation-${route}`;
    let updated = false;
    let arm = false;
    const f = await oc2ContextFixture(seed, {
        area: "image-budget-invalidation",
        appVersion: "2.5.0",
        provider: "xai",
        model,
        limit: { context: 20_000, output: 1_024 },
        listModels: () =>
            updated && route === "missing"
                ? []
                : [
                      {
                          id: model,
                          providerID: "xai",
                          canonical: "openai",
                          modelID: model,
                          package: "@opencode/ai/providers/openai-compatible",
                          capabilities: { input: ["text", "image"] },
                          limit: { context: 20_000, output: 1_024 },
                      },
                  ],
        eventStream: async function* () {
            await update.promise;
            yield { type: "model.updated" };
            processed.resolve();
        },
    });
    const postprocessOriginal = postprocess.runPostTransformPhase;
    const post = spyOn(postprocess, "runPostTransformPhase").mockImplementation(async (args) => {
        const result = await postprocessOriginal(args);
        if (arm) {
            updated = true;
            update.resolve();
            await processed.promise;
        }
        return result;
    });
    try {
        await f.pass();
        f.respond(1, 10_000);
        f.user("Review these images.", 1000);
        arm = true;
        const attempt = await f.attempt((draft) => {
            // Tiny PNGs are cheaper on the wire than their removal notices.
            draft.messages[0]!.content.push(...tinyImages(550), {
                type: "media",
                media: Media.base64(`R0lGODlh${"A".repeat(26 * 1024 * 1024)}`, "image/gif"),
            });
        });
        expect(updated).toBe(true);
        expect(attempt.logs).toContainEqual(
            expect.stringContaining("arm=image-budget-over-window"),
        );
        expect(attempt.error).toBeDefined();
    } finally {
        update.resolve();
        post.mockRestore();
        await f.cleanup();
    }
});

/**
 * A host event stream that delivers `model.updated` when the test asks. `emit`
 * resolves once every subscriber has handled the event, so a test can place the
 * event at an exact point of a running pass.
 */
function modelUpdates() {
    const subscribers = new Set<(handled: () => void) => void>();
    const untilAborted = (signal: AbortSignal) =>
        new Promise<void>((resolve) => {
            if (signal.aborted) resolve();
            else signal.addEventListener("abort", () => resolve(), { once: true });
        });
    const stream = async function* ({
        signal,
        types,
    }: {
        signal: AbortSignal;
        types?: readonly string[];
    }): AsyncGenerator<unknown> {
        if (types && !types.includes("model.updated")) {
            await untilAborted(signal);
            return;
        }
        const queue: (() => void)[] = [];
        let wake: (() => void) | undefined;
        const deliver = (handled: () => void) => {
            queue.push(handled);
            wake?.();
        };
        subscribers.add(deliver);
        const stop = () => wake?.();
        signal.addEventListener("abort", stop);
        try {
            while (!signal.aborted) {
                const handled = queue.shift();
                if (!handled) {
                    await new Promise<void>((resolve) => {
                        wake = resolve;
                    });
                    wake = undefined;
                    continue;
                }
                yield { type: "model.updated" };
                // The subscriber asks for the next event only after handling this one.
                handled();
            }
        } finally {
            subscribers.delete(deliver);
            signal.removeEventListener("abort", stop);
        }
    };
    const emit = async () => {
        if (subscribers.size === 0) throw new Error("no model.updated subscriber");
        await Promise.all(
            [...subscribers].map((deliver) => new Promise<void>((resolve) => deliver(resolve))),
        );
    };
    return { stream, emit };
}

/**
 * One turn whose five large PNGs put the request over the window until the
 * host's image budget replaces four of them, as on OpenCode 2.6.0.
 */
function fiveImageRaceFixture(seed: number, listed: () => boolean) {
    const model = "image-budget-race-model";
    const limit = { context: 20_000, output: 1_024 };
    const updates = modelUpdates();
    const fixture = oc2ContextFixture(seed, {
        area: "image-budget-race",
        appVersion: "2.6.0",
        model,
        limit,
        listModels: () =>
            listed()
                ? [
                      {
                          id: model,
                          modelID: model,
                          providerID: "openai",
                          package: "@opencode/ai/providers/openai",
                          limit,
                          capabilities: { input: ["text", "image"] },
                      },
                  ]
                : [],
        eventStream: updates.stream,
    });
    const fiveImageTurn = (draft: SessionContext) => {
        draft.messages = draft.messages.slice(-3);
        draft.messages.at(-1)!.content.push(...fiveImages());
    };
    return { fixture, emit: updates.emit, fiveImageTurn };
}

const FIRST_PASS_REDUCED = "over-window first pass reduced";
const CATALOG_UNAVAILABLE = "catalog input capabilities unavailable";

test("a model update after the pass read the catalog still sizes the final fit with the host image budget", async () => {
    const race = fiveImageRaceFixture(289, () => true);
    const f = await race.fixture;
    const postprocessOriginal = postprocess.runPostTransformPhase;
    let emitted = false;
    // The post-transform phase runs after the pass read the catalog and before
    // the final fit: the event lands between the two.
    const post = spyOn(postprocess, "runPostTransformPhase").mockImplementation(async (args) => {
        const result = await postprocessOriginal(args);
        if (!emitted) {
            emitted = true;
            await race.emit();
        }
        return result;
    });
    try {
        f.respond();
        f.user("Count these images.", 1000);
        const turn = await f.attempt(race.fiveImageTurn);
        expect(emitted).toBe(true);
        expect(turn.logs).not.toContainEqual(expect.stringContaining(CATALOG_UNAVAILABLE));
        expect(turn.logs).not.toContainEqual(expect.stringContaining("(MC-H06)"));
        expect(turn.logs).toContainEqual(expect.stringContaining(FIRST_PASS_REDUCED));
        expect(turn.error).toBeUndefined();
        expect(textAndImageTokens(budgetImageSizingMessages(turn.draft.messages))).toBeLessThan(
            20_000,
        );
    } finally {
        post.mockRestore();
        await f.cleanup();
    }
});

test("the admission check after a model update sizes the untrimmed draft, not the pass's kept catalog row", async () => {
    let listed = true;
    const race = fiveImageRaceFixture(290, () => listed);
    const f = await race.fixture;
    const postprocessOriginal = postprocess.runPostTransformPhase;
    let emitted = false;
    const post = spyOn(postprocess, "runPostTransformPhase").mockImplementation(async (args) => {
        const result = await postprocessOriginal(args);
        if (!emitted) {
            emitted = true;
            // The update removes the model's image metadata from the catalog.
            listed = false;
            await race.emit();
        }
        return result;
    });
    try {
        f.respond();
        f.user("Count these images.", 1000);
        const turn = await f.attempt(race.fiveImageTurn);
        expect(emitted).toBe(true);
        // The final fit inside the pass used the row the pass started with.
        expect(turn.logs).toContainEqual(expect.stringContaining(FIRST_PASS_REDUCED));
        expect(turn.logs).not.toContainEqual(expect.stringContaining("(MC-H06)"));
        // The admission check re-read the catalog, found no row and refused the
        // untrimmed five-image request.
        expect(turn.logs).toContainEqual(expect.stringContaining("arm=image-budget-over-window"));
        expect(turn.error).toBeDefined();
    } finally {
        post.mockRestore();
        await f.cleanup();
    }
});

test("two overlapping passes of one session never share their kept catalog rows", async () => {
    let listed = true;
    const race = fiveImageRaceFixture(291, () => listed);
    const f = await race.fixture;
    const postprocessOriginal = postprocess.runPostTransformPhase;
    const firstPaused = Promise.withResolvers<void>();
    const resumeFirst = Promise.withResolvers<void>();
    let calls = 0;
    const post = spyOn(postprocess, "runPostTransformPhase").mockImplementation(async (args) => {
        const result = await postprocessOriginal(args);
        if (calls++ === 0) {
            firstPaused.resolve();
            await resumeFirst.promise;
        }
        return result;
    });
    try {
        f.respond();
        f.user("Count these images.", 1000);
        // The first pass reads a catalog with the model's image metadata, then
        // waits before its final fit.
        const first = f.attempt(race.fiveImageTurn);
        await firstPaused.promise;
        listed = false;
        await race.emit();
        // The second pass reads a catalog without the row. It must not size its
        // request with the first pass's row.
        const second = await f.attempt(race.fiveImageTurn);
        expect(second.logs).toContainEqual(expect.stringContaining(CATALOG_UNAVAILABLE));
        expect(second.logs).toContainEqual(expect.stringContaining("(MC-H06)"));
        expect(second.error).toBeDefined();
        // Restore the catalog without another event: the first pass's live row is
        // still gone, so its final fit depends on the row it kept. The second pass
        // must not have removed that row when it finished.
        listed = true;
        resumeFirst.resolve();
        const turn = await first;
        expect(turn.logs).toContainEqual(expect.stringContaining(FIRST_PASS_REDUCED));
        // This log window also holds the second pass's refusal, and only that one.
        expect(
            turn.logs.filter((line) => line.includes("over-window first pass not sent")),
        ).toHaveLength(1);
        expect(turn.error).toBeUndefined();
    } finally {
        resumeFirst.resolve();
        post.mockRestore();
        await f.cleanup();
    }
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

test("the 2.6 byte-only cut skips remote images but still advances past their slots", () => {
    const url = "https://example.test/remote.png";
    const remote = { type: "media", media: Media.url(url, { mediaType: "image/png" }) };
    const remoteFile = { type: "file", mime: "image/png", uri: url };
    const [old, newest] = fiveImages();
    const notice = { type: "text", text: IMAGE_REMOVED_NOTICE };
    const draft: V2Message[] = [
        { role: "user", content: [remote] },
        {
            role: "tool",
            content: [{ type: "tool-result", result: { type: "content", value: [remoteFile] } }],
        },
        { role: "user", content: [old!, newest!] },
    ];
    const legacy = projectImageBudget(draft, vision, "2.5.1");
    expect(legacy.messages[0]?.content).toEqual([notice]);
    expect(legacy.messages[1]?.content[0]?.result).toEqual({ type: "text", value: notice.text });
    expect(legacy.messages[2]?.content).toEqual([notice, notice]);

    const current = projectImageBudget(draft, vision, "2.6.0");
    expect(current.evictedImages).toBe(true);
    expect(current.messages.slice(0, 2)).toEqual(draft.slice(0, 2));
    expect(current.messages[2]?.content).toEqual([notice, notice]);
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
    const f = await imageFixture(seed, version);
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
    const f = await imageFixture(248, "2.4.6");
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

test("the checkpoint guard sizes the exact assistant text and budgeted attachments", async () => {
    const f = await imageFixture(259, "2.5.1");
    const count = spyOn(wire, "estimateFinalWireInputTokens");
    try {
        const assistant = "§41§ Count the tags as well as this prose.";
        const returned = await f.generate("How many images were sent?", (draft) => {
            draft.messages = [
                {
                    role: "user",
                    content: [
                        {
                            type: "text",
                            text: "<conversation-checkpoint>Stored history</conversation-checkpoint>",
                        },
                    ],
                },
                { role: "assistant", content: [{ type: "text", text: assistant }] },
                { role: "user", content: fiveImages() },
            ];
        });
        const counted = count.mock.calls.at(-1)?.[0].messages;
        expect(counted?.find((m) => m.info.role === "assistant")?.parts).toEqual([
            { type: "text", text: assistant },
        ]);
        expect(counted?.flatMap((m) => m.parts)).toContainEqual({
            type: "text",
            text: IMAGE_REMOVED_NOTICE,
        });
        expect(returned.messages[2]?.content).toEqual(fiveImages());
    } finally {
        count.mockRestore();
        await f.cleanup();
    }
});

test("a side question without a checkpoint is refused when its replayed history grows after budgeting", async () => {
    const f = await imageFixture(260, "2.5.1");
    try {
        await f.pass();
        const [older, newer] = fiveImages();
        const attach = (draft: SessionContext) => {
            draft.messages.find((m) => m.role === "user")!.content.push(...tinyImages(500), older!);
        };
        f.respond(1, 10_000);
        f.user("Review these images.", 1000);
        await f.pass(attach);
        const generated = f.generate("And this one?", (draft) => {
            attach(draft);
            draft.messages.push({ role: "user", content: [newer!] });
        });
        await expect(generated).rejects.toThrow("over the model's context window");
        expect(f.sessionLogs()).toContainEqual(
            expect.stringContaining("arm=generate-replay-over-window"),
        );
    } finally {
        await f.cleanup();
    }
});

test("last-good replay can serve when only the budgeted request fits", async () => {
    const f = await imageFixture(261, "2.5.1");
    const admission = installBusyAdmission();
    const limit = spyOn(models, "getSdkContextLimit").mockReturnValue(20_000);
    try {
        const original = await f.pass();
        f.respond(1, 10_000);
        f.user("Review these images.", 1000);
        admission.state.exhaustNext = true;
        const turn = await f.attempt((draft) =>
            draft.messages.at(-1)!.content.push(...fiveImages()),
        );
        expect(turn.error).toBeUndefined();
        expect(turn.logs).toContainEqual(expect.stringContaining("lkg_replay_served"));
        expect(turn.draft.messages.slice(0, original.draft.messages.length)).toEqual(
            original.draft.messages,
        );
        expect(turn.draft.messages.at(-1)?.content.filter((p) => p.type === "media")).toEqual(
            fiveImages(),
        );
    } finally {
        limit.mockRestore();
        admission.restore();
        await f.cleanup();
    }
});

test("warm admission sees a mural that makes the host evict images", async () => {
    const f = await imageFixture(262, "2.5.1");
    const run = postprocess.runPostTransformPhase;
    const muralURL = `data:image/png;base64,${fiveImages()[0]!.media.source.data}`;
    let addMural = false;
    const post = spyOn(postprocess, "runPostTransformPhase").mockImplementation(async (args) => {
        const result = await run(args);
        if (addMural) {
            const head = args.messages.find((m) => m.info.syntheticHead);
            expect(head).toBeDefined();
            head!.parts.push({ type: "file", mime: "image/png", url: muralURL });
        }
        return result;
    });
    try {
        rememberHostMedia([Message.make({ role: "user", content: [fiveImages()[0]!] })]);
        await f.pass();
        f.respond(1, 10_000);
        f.user("Review this image.", 1000);
        addMural = true;
        const turn = await f.attempt((draft) => {
            draft.messages.find((m) => m.role === "user")!.content.push(...tinyImages(500));
            draft.messages.at(-1)!.content.push(fiveImages()[0]!);
        });
        expect(turn.draft.messages.find((m) => m.id === HEAD_IDS[0])?.content).toContainEqual(
            expect.objectContaining({ type: "media" }),
        );
        expect(turn.error).toBeDefined();
        expect(turn.logs).toContainEqual(expect.stringContaining("arm=image-budget-over-window"));
    } finally {
        resetHostMediaForTests();
        post.mockRestore();
        await f.cleanup();
    }
});
