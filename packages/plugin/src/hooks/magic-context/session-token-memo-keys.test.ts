import { expect, spyOn, test } from "bun:test";
import {
    createTokenCountMemo,
    estimateMemoizedSessionTokens,
    estimateTokens,
} from "./read-session-formatting";
import * as tokenCount from "./token-count-exact";

test("sessions can reuse their counts when their combined texts exceed the byte budget", () => {
    const texts = Array.from({ length: 40 }, (_, index) => `${index}:${"a".repeat(2_000_000)}`);
    const count = spyOn(tokenCount, "countTokensExactly").mockReturnValue(7);
    try {
        for (const text of texts) expect(estimateMemoizedSessionTokens(text)).toBe(7);
        expect(count).toHaveBeenCalledTimes(texts.length);
        for (const text of texts) expect(estimateMemoizedSessionTokens(text)).toBe(7);
        expect(count).toHaveBeenCalledTimes(texts.length);
    } finally {
        count.mockRestore();
    }
});

test("the session memo keeps malformed UTF-16 distinct from replacement characters", () => {
    const prefix = "code unit ".repeat(20);
    const texts = [`${prefix}\ud800`, `${prefix}\ud801`, `${prefix}\ufffd`];
    const count = spyOn(tokenCount, "countTokensExactly").mockImplementation((_, text) => {
        return texts.indexOf(text) + 1;
    });
    try {
        for (let round = 0; round < 2; round++)
            expect(texts.map(estimateMemoizedSessionTokens)).toEqual([1, 2, 3]);
        expect(count).toHaveBeenCalledTimes(3);
    } finally {
        count.mockRestore();
    }
});

test("the session memo agrees with exact text keys over randomized wire text", () => {
    let state = 0x71b08c;
    const next = () => (state = (Math.imul(state, 1664525) + 1013904223) >>> 0);
    const alphabet = ["ab", "é", "工具", "🙂", "\u0000", "\ud800", "\ud801", "\n", " "];
    const texts = Array.from({ length: 120 }, (_, index) => {
        const text = Array.from(
            { length: 20 + (next() % 180) },
            () => alphabet[next() % alphabet.length],
        ).join("");
        return JSON.stringify({ index, parts: [{ type: "text", text }] });
    });
    const old = createTokenCountMemo(100_000, 128 * 1024 * 1024);
    const expected = texts.map((text) => old(text));
    expect(expected).toEqual(texts.map((text) => estimateTokens(text)));
    for (let round = 0; round < 2; round++)
        expect(texts.map(estimateMemoizedSessionTokens)).toEqual(expected);
});
