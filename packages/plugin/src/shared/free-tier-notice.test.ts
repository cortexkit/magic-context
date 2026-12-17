import { afterEach, beforeEach, describe, expect, mock, test } from "bun:test";
import {
    _resetFreeTierNoticesForTesting,
    type FreeTierNotice,
    freeTierNoticeText,
    isFreeTierRefusal,
    noteFreeTierRefusal,
    registerFreeTierNoticeSink,
    reportFreeTierRefusal,
} from "./free-tier-notice";
import { hiddenModelCooldowns } from "./hidden-model-cooldown";
import {
    promptSyncWithModelSuggestionRetry,
    promptSyncWithValidatedOutputRetry,
} from "./model-suggestion-retry";

const FREE_LIMIT_MESSAGE =
    "Free usage limit reached. Connect a provider or subscribe to OpenCode Go to keep going, or switch models.";
const FREE_LIMIT_BODY = JSON.stringify({
    type: "error",
    error: { type: "FreeUsageLimitError", message: FREE_LIMIT_MESSAGE },
});

/** OpenCode 2's typed terminal error for a Zen free-tier quota refusal. */
const openCode2FreeLimit = {
    type: "provider.free-limit",
    status: 429,
    message: FREE_LIMIT_MESSAGE,
    response: { body: FREE_LIMIT_BODY },
};

/** OpenCode 1 keeps Zen's response body on its provider error. */
function openCode1FreeLimit(): Error {
    return Object.assign(new Error(FREE_LIMIT_MESSAGE), {
        name: "APIError",
        data: {
            message: FREE_LIMIT_MESSAGE,
            statusCode: 429,
            isRetryable: false,
            responseBody: FREE_LIMIT_BODY,
        },
    });
}

/** An ordinary provider rate limit, which is not a free-tier refusal. */
function openCode1RateLimit(): Error {
    return Object.assign(new Error("Rate limit exceeded, retry later"), {
        name: "APIError",
        data: {
            message: "Rate limit exceeded, retry later",
            statusCode: 429,
            isRetryable: true,
            responseBody: JSON.stringify({
                type: "error",
                error: { type: "rate_limit_error", message: "Rate limit exceeded" },
            }),
        },
    });
}

function collectNotices(): FreeTierNotice[] {
    const notices: FreeTierNotice[] = [];
    registerFreeTierNoticeSink("test", (notice) => {
        notices.push(notice);
        return true;
    });
    return notices;
}

beforeEach(() => _resetFreeTierNoticesForTesting());
afterEach(() => _resetFreeTierNoticesForTesting());

describe("isFreeTierRefusal", () => {
    test("recognizes the OpenCode 2 typed error and the OpenCode 1 Zen body", () => {
        expect(isFreeTierRefusal(openCode2FreeLimit)).toBe(true);
        expect(isFreeTierRefusal(openCode1FreeLimit())).toBe(true);
        // A host-recorded assistant row carries the same provider error.
        expect(
            isFreeTierRefusal(
                Object.assign(new Error("Host recorded assistant error"), {
                    hostError: { name: "APIError", data: openCode1FreeLimit().data },
                }),
            ),
        ).toBe(true);
    });

    test("does not match ordinary rate limits or other refusals", () => {
        expect(isFreeTierRefusal(openCode1RateLimit())).toBe(false);
        expect(
            isFreeTierRefusal({ type: "provider.error", status: 429, message: "Rate limited" }),
        ).toBe(false);
        expect(
            isFreeTierRefusal({
                type: "provider.invalid-request",
                status: 400,
                message: "This model's maximum context length is 16384 tokens.",
            }),
        ).toBe(false);
        expect(isFreeTierRefusal(new Error("fetch failed"))).toBe(false);
        expect(isFreeTierRefusal(undefined)).toBe(false);
    });
});

describe("free-tier notice", () => {
    test("names the model, the fallback rule and the OpenCode setting keys", () => {
        expect(freeTierNoticeText("opencode/deepseek-v4.1-flash-free", "opencode")).toEqual({
            title: "Magic Context: free model refused background work",
            message:
                "opencode/deepseek-v4.1-flash-free refuses Magic Context's background work on its free tier. When it refuses, Magic Context moves on to the next model in your chain, or stops the run if none is left. To avoid this, set a different model for summaries (`historian.opencode.model`) and nightly tasks (`dreamer.opencode.model`) in magic-context.jsonc.",
        });
        expect(freeTierNoticeText("opencode/free", "opencode2").message).toContain(
            "(`historian.opencode.model`) and nightly tasks (`dreamer.opencode.model`)",
        );
    });

    test("shows once per model per process", () => {
        const notices = collectNotices();
        expect(reportFreeTierRefusal("opencode/free-a", "historian", "opencode")).toBe(true);
        expect(reportFreeTierRefusal("opencode/free-a", "dreamer", "opencode")).toBe(false);
        expect(reportFreeTierRefusal("opencode/free-b", "dreamer", "opencode")).toBe(true);
        expect(notices.map((notice) => notice.message.split(" ")[0])).toEqual([
            "opencode/free-a",
            "opencode/free-b",
        ]);
    });

    test("a host without an attached UI leaves the model eligible for a later notice", () => {
        let attached = false;
        const shown: string[] = [];
        registerFreeTierNoticeSink("test", (notice) => {
            if (!attached) return false;
            shown.push(notice.message);
            return true;
        });
        expect(reportFreeTierRefusal("opencode/free", "historian", "opencode")).toBe(false);
        attached = true;
        expect(reportFreeTierRefusal("opencode/free", "historian", "opencode")).toBe(true);
        expect(reportFreeTierRefusal("opencode/free", "historian", "opencode")).toBe(false);
        expect(shown).toHaveLength(1);
    });

    test("is not shown for ordinary rate limits or a model without a provider", () => {
        const notices = collectNotices();
        expect(noteFreeTierRefusal("opencode/free", openCode1RateLimit(), "historian")).toBe(false);
        expect(noteFreeTierRefusal("primary", openCode2FreeLimit, "historian")).toBe(false);
        expect(notices).toEqual([]);
    });
});

describe("free-tier refusals in the hidden-model chain", () => {
    const free = { providerID: "opencode", modelID: "deepseek-v4.1-flash-free" };

    function client(failure: () => Error, models: string[]) {
        return {
            session: {
                prompt: mock(async (args: { body: { model?: typeof free } }) => {
                    const model = `${args.body.model?.providerID}/${args.body.model?.modelID}`;
                    models.push(model);
                    if (model === "opencode/deepseek-v4.1-flash-free") throw failure();
                    return {};
                }),
                abort: mock(async () => ({})),
                messages: mock(async () => []),
            },
        } as never;
    }

    async function dream(failure: () => Error, fallbackModels: string[]) {
        const models: string[] = [];
        const run = await promptSyncWithValidatedOutputRetry(
            client(failure, models),
            { path: { id: "ses-free" }, body: { model: free } },
            {
                callContext: "dreamer:verify",
                fallbackModels,
                fetchOutput: async () => "valid",
                validateOutput: (output) => output,
            },
        );
        return { models, run };
    }

    test("a dreamer run notices the refusal once and still uses the configured fallback", async () => {
        const notices = collectNotices();
        const first = await dream(openCode1FreeLimit, ["paid/fallback"]);
        const second = await dream(openCode1FreeLimit, ["paid/fallback"]);
        expect(first.models).toEqual(["opencode/deepseek-v4.1-flash-free", "paid/fallback"]);
        expect(second.models).toEqual(first.models);
        expect(second.run.attempt.label).toBe("paid/fallback");
        expect(notices).toHaveLength(1);
        expect(notices[0]?.message).toStartWith(
            "opencode/deepseek-v4.1-flash-free refuses Magic Context's background work",
        );
    });

    test("an ordinary 429 takes the same fallback without a notice", async () => {
        const notices = collectNotices();
        try {
            const { models } = await dream(openCode1RateLimit, ["paid/fallback"]);
            expect(models).toEqual(["opencode/deepseek-v4.1-flash-free", "paid/fallback"]);
            expect(notices).toEqual([]);
        } finally {
            hiddenModelCooldowns.succeeded("opencode/deepseek-v4.1-flash-free");
        }
    });

    test("a refusal recorded on the child's assistant row is noticed", async () => {
        const notices = collectNotices();
        const models: string[] = [];
        let latest = "";
        const run = await promptSyncWithValidatedOutputRetry(
            {
                session: {
                    prompt: mock(async (args: { body: { model?: typeof free } }) => {
                        latest = `${args.body.model?.providerID}/${args.body.model?.modelID}`;
                        models.push(latest);
                        return {};
                    }),
                    abort: mock(async () => ({})),
                    messages: mock(async () => []),
                },
            } as never,
            { path: { id: "ses-free" }, body: { model: free } },
            {
                callContext: "dreamer:classify-memories",
                fallbackModels: ["paid/fallback"],
                fetchOutput: async () =>
                    latest === "paid/fallback"
                        ? [
                              {
                                  info: { role: "assistant", time: { created: 1 } },
                                  parts: [{ type: "text", text: "done" }],
                              },
                          ]
                        : [
                              {
                                  info: {
                                      role: "assistant",
                                      time: { created: 1 },
                                      error: { name: "APIError", data: openCode1FreeLimit().data },
                                  },
                                  parts: [],
                              },
                          ],
                validateOutput: (output) => output,
            },
        );
        expect(models).toEqual(["opencode/deepseek-v4.1-flash-free", "paid/fallback"]);
        expect(run.attempt.label).toBe("paid/fallback");
        expect(notices).toHaveLength(1);
    });

    test("a historian prompt with no fallback stops and still notices the refusal", async () => {
        const notices = collectNotices();
        const models: string[] = [];
        await expect(
            promptSyncWithModelSuggestionRetry(
                client(openCode1FreeLimit, models),
                { path: { id: "ses-free" }, body: { model: free } },
                { callContext: "historian", allowModelSuggestions: false },
            ),
        ).rejects.toThrow(FREE_LIMIT_MESSAGE);
        expect(models).toEqual(["opencode/deepseek-v4.1-flash-free"]);
        expect(notices).toHaveLength(1);
    });
});
