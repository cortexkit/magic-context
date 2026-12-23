import { describe, expect, test } from "bun:test";
import { hiddenProviderFailure, withHiddenTerminalFailure } from "./hidden-provider-failure";
import {
    findModelSuggestion,
    getPromptFailureDetail,
    type PromptArgs,
    type PromptRetryOptions,
    promptSyncWithModelSuggestionRetry,
    promptSyncWithValidatedOutputRetry,
} from "./model-suggestion-retry";

const SENTENCE = "Model not found: anthropic/claude-x. Did you mean: claude-y, claude-z?";
const FROM_SENTENCE = { providerID: "anthropic", modelID: "claude-x", suggestion: "claude-y" };

function notFound(data: Record<string, unknown>, message = "unknown model") {
    return Object.assign(new Error(message), { name: "ProviderModelNotFoundError", data });
}

describe("a suggestion in an error's fields", () => {
    test("is the first one listed", () => {
        const error = notFound({ providerID: "p", modelID: "m.1", suggestions: ["a", "b"] });
        expect(findModelSuggestion(error)).toEqual({
            providerID: "p",
            modelID: "m.1",
            suggestion: "a",
        });
    });

    test("tolerates a missing, null or numeric provider and model", () => {
        expect(findModelSuggestion(notFound({ suggestions: ["a"] }))).toEqual({
            providerID: "",
            modelID: "",
            suggestion: "a",
        });
        expect(
            findModelSuggestion(notFound({ providerID: null, modelID: 7, suggestions: ["a"] })),
        ).toEqual({ providerID: "", modelID: "7", suggestion: "a" });
    });

    test.each([
        ["empty list", []],
        ["missing list", undefined],
        ["number first", [1, "a"]],
        ["empty text first", ["", "a"]],
        ["blank text first", ["  ", "a"]],
    ])("does not count with an unusable first entry (%s), but the message does", (_name, list) => {
        const data = { providerID: "p", modelID: "m", suggestions: list };
        expect(findModelSuggestion(notFound(data))).toBeNull();
        expect(findModelSuggestion(notFound(data, SENTENCE))).toEqual(FROM_SENTENCE);
    });

    test("does not count under another error name", () => {
        const data = { providerID: "p", modelID: "m", suggestions: ["a"] };
        expect(findModelSuggestion({ name: "OtherError", message: "no", data })).toBeNull();
    });
});

describe("a suggestion in the host's sentence", () => {
    test.each([
        ["several suggestions", SENTENCE, ["anthropic", "claude-x", "claude-y"]],
        [
            "other case and extra spaces",
            "MODEL  NOT FOUND :   openai / gpt .  did you  mean:   gpt-5   ?",
            ["openai", "gpt", "gpt-5"],
        ],
        [
            "words before, between and after",
            "Error: Model not found: a/b, sorry. Hint: Did you mean: c? Try again, please.",
            ["a", "b", "c"],
        ],
        [
            "a model with a slash",
            "Model not found: openrouter/meta/llama:free. Did you mean: meta/llama-4:free?",
            ["openrouter", "meta/llama:free", "meta/llama-4:free"],
        ],
        [
            "names with dots",
            "Model not found: openai/gpt-4.1. Did you mean: gpt-4.1-mini, gpt-4o?",
            ["openai", "gpt-4.1", "gpt-4.1-mini"],
        ],
        [
            "a suggestion that repeats the provider",
            "Model not found: mock/primary. Did you mean: mock/available?",
            ["mock", "primary", "mock/available"],
        ],
    ])("is read with %s", (_name, text, [providerID, modelID, suggestion]) => {
        const expected = { providerID, modelID, suggestion } as typeof FROM_SENTENCE;
        expect(findModelSuggestion(text)).toEqual(expected);
        expect(findModelSuggestion(new Error(text))).toEqual(expected);
        expect(findModelSuggestion({ message: text })).toEqual(expected);
    });

    test.each([
        "Model not found: anthropic/claude-x.",
        "Did you mean: claude-y?",
        "Model not found: claude-x. Did you mean: claude-y?",
        "Model not found: anthropic/claude-x. Did you mean: ?",
        "",
    ])("is not read from %p", (text) => {
        expect(findModelSuggestion(text)).toBeNull();
        expect(findModelSuggestion(new Error(text))).toBeNull();
    });

    test("is not there for values that are no error", () => {
        for (const value of [null, undefined, 0, false, 5, true]) {
            expect(findModelSuggestion(value)).toBeNull();
        }
    });
});

describe("where a suggestion is looked for", () => {
    const inner = { message: SENTENCE };

    test("in wrapped errors, at any depth", () => {
        for (const key of ["data", "error", "cause"]) {
            expect(findModelSuggestion({ message: "outer", [key]: inner })).toEqual(FROM_SENTENCE);
        }
        expect(
            findModelSuggestion(new Error("outer", { cause: { error: { data: inner } } })),
        ).toEqual(FROM_SENTENCE);
    });

    test("in data before error before cause, and in all of them before the own text", () => {
        const named = (suggestion: string) => ({
            message: `Model not found: p/m. Did you mean: ${suggestion}?`,
        });
        const found = (error: unknown) => findModelSuggestion(error)?.suggestion;
        const own = named("own");
        const cause = named("cause");
        const error = named("error");
        expect(found({ ...own, cause, error, data: named("data") })).toBe("data");
        expect(found({ ...own, cause, error })).toBe("error");
        expect(found({ ...own, cause })).toBe("cause");
        expect(found(own)).toBe("own");
    });

    test("not in a plain text next to a message", () => {
        expect(findModelSuggestion({ message: "outer", error: SENTENCE })).toBeNull();
    });

    test("in the JSON text of an object without a message", () => {
        expect(findModelSuggestion({ status: 404, reason: SENTENCE })).toEqual(FROM_SENTENCE);
        expect(findModelSuggestion({ message: 5, error: SENTENCE })).toEqual(FROM_SENTENCE);
    });

    test("ends for an error that contains itself", () => {
        const circular: Record<string, unknown> = {};
        circular.cause = circular;
        expect(findModelSuggestion(circular)).toBeNull();

        const first = new Error("first");
        const second = new Error(SENTENCE, { cause: first });
        first.cause = second;
        expect(findModelSuggestion(first)).toEqual(FROM_SENTENCE);
    });

    test("in the stored provider messages instead of the error's own text", () => {
        const stored = (own: string, ...messages: string[]) =>
            withHiddenTerminalFailure(
                new Error(own),
                hiddenProviderFailure(...messages.map((message) => ({ message }))),
            );
        expect(findModelSuggestion(stored(SENTENCE, "refused"))).toBeNull();
        expect(findModelSuggestion(stored("failed", "refused", SENTENCE))).toEqual(FROM_SENTENCE);
    });
});

describe("the attempt with the suggested model", () => {
    const requested = { providerID: "anthropic", modelID: "claude-x" };

    /** Runs the chain; each send answers with the next outcome, an error to throw or nothing. */
    async function run(
        outcomes: unknown[],
        body: PromptArgs["body"] = { model: requested },
        options: PromptRetryOptions = {},
        onSend: (args: PromptArgs) => void = () => {},
    ) {
        const sent: PromptArgs["body"][] = [];
        let caught: unknown;
        try {
            await promptSyncWithModelSuggestionRetry(
                undefined,
                { path: { id: "ses-test" }, body },
                {
                    ...options,
                    transport: async (args) => {
                        sent.push({ ...args.body });
                        onSend(args);
                        const outcome = outcomes[sent.length - 1];
                        if (outcome) throw outcome;
                    },
                },
            );
        } catch (error) {
            caught = error;
        }
        return { sent, caught, models: sent.map(({ model }) => model?.modelID) };
    }

    test("repeats the original request once, with only the model exchanged", async () => {
        const body = { model: requested, variant: "high", system: "original", parts: [1] };
        const { sent, caught } = await run(
            [new Error(SENTENCE)],
            body,
            { fallbackModels: ["google/unused"] },
            (args) => {
                // Clients may rewrite the request they were given.
                args.body.system = "rewritten";
                delete args.body.variant;
            },
        );
        expect(caught).toBeUndefined();
        expect(sent).toEqual([
            body,
            { ...body, model: { providerID: "anthropic", modelID: "claude-y" } },
        ]);
    });

    test("does not run when the request named no model", async () => {
        const error = new Error(SENTENCE);
        const { sent, caught } = await run([error], { system: "s" });
        expect(sent).toHaveLength(1);
        expect(caught).toBe(error);
    });

    test("does not run when suggestions are switched off or there is none", async () => {
        const error = new Error(SENTENCE);
        const off = await run([error], undefined, { allowModelSuggestions: false });
        expect(off.sent).toHaveLength(1);
        expect(off.caught).toBe(error);

        const plain = new Error("Model not found: anthropic/claude-x.");
        const none = await run([plain]);
        expect(none.sent).toHaveLength(1);
        expect(none.caught).toBe(plain);
    });

    test("does not run after the caller cancelled", async () => {
        const controller = new AbortController();
        const { sent } = await run(
            [new Error(SENTENCE)],
            undefined,
            { signal: controller.signal },
            () => controller.abort(),
        );
        expect(sent).toHaveLength(1);
    });

    test("does not run when the prompt was too large", async () => {
        const error = new Error(`prompt is too long: 250000 tokens > 200000 maximum. ${SENTENCE}`);
        const { sent, caught } = await run([error]);
        expect(sent).toHaveLength(1);
        expect(caught).toBe(error);
    });

    test("passes its own error on, and the chain continues with the next model", async () => {
        const second = new Error("provider is down");
        const alone = await run([new Error(SENTENCE), second]);
        expect(alone.caught).toBe(second);

        const chain = await run([new Error(SENTENCE), second], undefined, {
            fallbackModels: ["google/gemini"],
        });
        expect(chain.caught).toBeUndefined();
        expect(chain.models).toEqual(["claude-x", "claude-y", "gemini"]);
    });

    test("is not followed by a third one, and an unknown model again keeps the first error", async () => {
        const first = new Error("Model not found: antropic/claude-x. Did you mean: anthropic?");
        for (const second of [
            new Error("Model not found: antropic/anthropic. Did you mean: anthropic?"),
            new Error("Model not found: antropic/anthropic."),
            notFound({ providerID: "antropic", modelID: "anthropic", suggestions: [] }),
            new Error("request failed", {
                cause: new Error("Model not found: antropic/anthropic."),
            }),
        ]) {
            const { sent, caught } = await run([first, second]);
            expect(sent).toHaveLength(2);
            expect(caught).toBe(first);
        }
    });

    test("leaves the first error in the failure record of a validated run", async () => {
        const first = new Error("Model not found: antropic/claude-x. Did you mean: anthropic?");
        const errors = [first, new Error("Model not found: antropic/anthropic.")];
        const failure = await promptSyncWithValidatedOutputRetry(
            undefined,
            { path: { id: "ses-test" }, body: { model: requested } },
            {
                transport: async () => {
                    throw errors.shift();
                },
                fetchOutput: async () => "",
                validateOutput: (output) => output,
            },
        ).catch((error: unknown) => error);
        expect(failure).toBe(first);
        expect(getPromptFailureDetail(failure)?.providerError).toContain("antropic/claude-x");
    });
});
