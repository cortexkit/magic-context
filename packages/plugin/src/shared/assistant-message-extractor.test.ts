import { describe, expect, test } from "bun:test";
import {
    describeAssistantSettlement,
    hasLengthCappedOutput,
    isLatestAssistantLengthCapped,
    newestAssistantFailure,
    newestAssistantText,
} from "./assistant-message-extractor";

test("reasoning-only and tool-only turns stay out of manifest text and retain finish diagnostics", () => {
    for (const [type, finish] of [
        ["reasoning", "stop"],
        ["tool", "tool-calls"],
    ]) {
        const messages = [
            {
                info: { role: "assistant", finish },
                parts: [{ type, text: "private or tool data" }],
            },
        ];
        expect(newestAssistantText(messages)).toBeNull();
        expect(describeAssistantSettlement(messages)).toContain(`finish=${finish}`);
    }
    expect(
        describeAssistantSettlement({
            tokenLog: { finish_reason: "length" },
            reasoning: "private",
        }),
    ).toBe("finish=length, reasoning=true");
});

describe("hasLengthCappedOutput", () => {
    test("detects OpenCode assistant info.finish", () => {
        expect(hasLengthCappedOutput([{ info: { role: "assistant", finish: "length" } }])).toBe(
            true,
        );
    });

    test("detects OpenCode step-finish reason", () => {
        expect(
            hasLengthCappedOutput([{ parts: [{ type: "step-finish", reason: "length" }] }]),
        ).toBe(true);
        expect(hasLengthCappedOutput({ type: "text", reason: "length" })).toBe(false);
    });

    test("detects Pi stopReason length", () => {
        expect(hasLengthCappedOutput({ role: "assistant", stopReason: "length" })).toBe(true);
    });
});

test("only the latest assistant's settlement counts on a reused child", () => {
    const capped = {
        info: { role: "assistant", time: { created: 1 }, finish: "length" },
        parts: [],
    };
    const stopped = {
        info: { role: "assistant", time: { created: 2 }, finish: "stop" },
        parts: [{ type: "tool", state: { input: { finish: "length" } } }],
    };
    expect(isLatestAssistantLengthCapped([capped, stopped])).toBe(false);
    expect(isLatestAssistantLengthCapped([capped])).toBe(true);
    expect(
        isLatestAssistantLengthCapped([
            {
                ...stopped,
                parts: [{ type: "step-finish", reason: "max_tokens" }],
            },
        ]),
    ).toBe(true);
});

function assistant(text: string | null, info: Record<string, unknown> = {}) {
    return {
        info: { role: "assistant", ...info },
        parts: text === null ? [] : [{ type: "text", text }],
    };
}

describe("which assistant message is the newest", () => {
    test("the latest creation time wins wherever it stands", () => {
        const old = assistant("old", { time: { created: 1 } });
        const middle = assistant("middle", { time: { created: 2 } });
        const latest = assistant("latest", { time: { created: 3 } });
        expect(newestAssistantText([latest, middle, old])).toBe("latest");
        expect(newestAssistantText([old, latest, middle])).toBe("latest");
    });

    test("the later one in the list wins on equal or missing times", () => {
        const at = (text: string) => assistant(text, { time: { created: 5 } });
        expect(newestAssistantText([at("first"), at("second")])).toBe("second");
        expect(newestAssistantText([assistant("first"), assistant("second")])).toBe("second");
    });

    test("a real time wins over a missing or unusable one", () => {
        for (const time of [undefined, null, {}, { created: "9" }, { created: Number.NaN }]) {
            expect(
                newestAssistantText([
                    assistant("timed", { time: { created: 1 } }),
                    assistant("untimed", { time }),
                ]),
            ).toBe("timed");
        }
    });

    test("other roles and malformed entries are skipped", () => {
        const entries = [
            assistant("answer", { time: { created: 1 } }),
            null,
            7,
            "text",
            [assistant("inside a list", { time: { created: 9 } })],
            {},
            { info: null, parts: [{ type: "text", text: "no info" }] },
            assistant("user", { role: "user", time: { created: 9 } }),
            assistant("upper case", { role: "Assistant", time: { created: 9 } }),
            assistant("no role", { role: undefined, time: { created: 9 } }),
            { role: "assistant", content: [{ type: "text", text: "Pi message" }] },
        ];
        expect(newestAssistantText(entries)).toBe("answer");
        expect(newestAssistantText(entries.slice(1))).toBeNull();
        expect(newestAssistantFailure(entries.slice(1))).toBeNull();
    });

    test("anything that is not a list has no newest message", () => {
        for (const input of [undefined, null, {}, "text", assistant("alone"), []]) {
            expect(newestAssistantText(input)).toBeNull();
            expect(newestAssistantFailure(input)).toBeNull();
        }
    });

    test("the given list keeps its order and content", () => {
        const messages = [
            assistant("b", { time: { created: 2 }, error: "x" }),
            assistant("a", { time: { created: 1 } }),
        ];
        const copy = structuredClone(messages);
        newestAssistantText(messages);
        newestAssistantFailure(messages);
        expect(messages).toEqual(copy);
    });
});

describe("the newest assistant message's text", () => {
    test("joins its text parts with one line break and leaves everything else out", () => {
        const messages = [
            {
                info: { role: "assistant" },
                parts: [
                    { type: "reasoning", text: "private" },
                    { type: "text", text: "  first " },
                    { type: "text", text: "" },
                    { type: "tool", text: "tool data" },
                    { type: "text", text: 7 },
                    { type: "text" },
                    null,
                    { type: "text", text: "second", synthetic: true },
                    { type: "text", text: "third", ignored: true },
                ],
            },
        ];
        expect(newestAssistantText(messages)).toBe("  first \nsecond\nthird");
    });

    test("spaces alone are still text", () => {
        expect(newestAssistantText([assistant("  ")])).toBe("  ");
    });

    test("an older text is never used when the newest message has none", () => {
        const older = assistant("older", { time: { created: 1 } });
        const time = { created: 2 };
        expect(newestAssistantText([older, assistant(null, { time })])).toBeNull();
        expect(newestAssistantText([older, assistant("", { time })])).toBeNull();
        expect(
            newestAssistantText([older, { info: { role: "assistant", time }, parts: "text" }]),
        ).toBeNull();
    });
});

describe("the newest assistant message's failure", () => {
    test("hands on the stored error, also next to text and also when it is falsy", () => {
        const error = { name: "APIError" };
        expect(newestAssistantFailure([assistant("text", { error })])?.error).toBe(error);
        expect(newestAssistantFailure([assistant(null, { error: "" })])).toEqual({
            error: "",
            finish: null,
        });
        expect(newestAssistantFailure([assistant(null, { error: false })])).toEqual({
            error: false,
            finish: null,
        });
    });

    test("is null without an error and for an error on an older message", () => {
        expect(newestAssistantFailure([assistant("text")])).toBeNull();
        expect(newestAssistantFailure([assistant("text", { error: null })])).toBeNull();
        expect(
            newestAssistantFailure([
                assistant(null, { error: "old", time: { created: 1 } }),
                assistant("text", { time: { created: 2 } }),
            ]),
        ).toBeNull();
    });

    test("finds the finish reason under each of its three names", () => {
        const finishOf = (info: Record<string, unknown>) =>
            newestAssistantFailure([assistant(null, { error: "x", ...info })])?.finish;
        expect(finishOf({ finish: "stop" })).toBe("stop");
        expect(finishOf({ finish_reason: "length" })).toBe("length");
        expect(finishOf({ finishReason: "error" })).toBe("error");
        expect(finishOf({ finish: 1, finish_reason: "", finishReason: "stop" })).toBe("");
        expect(finishOf({ finish: "a", finish_reason: "b", finishReason: "c" })).toBe("a");
        expect(finishOf({})).toBeNull();
    });
});
