import { expect, spyOn, test } from "bun:test";
import * as nodeCrypto from "node:crypto";
import {
    compactTokenCountKey,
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

test("a count from another tokenizer is not used again", () => {
    let tokenizer = "approximate";
    const memo = createTokenCountMemo(10, 10_000, "session", true, () => tokenizer);
    const count = spyOn(tokenCount, "countTokensExactly").mockReturnValue(7);
    try {
        expect([memo("a text"), memo("a text")]).toEqual([7, 7]);
        expect(count).toHaveBeenCalledTimes(1);
        tokenizer = "exact";
        count.mockReturnValue(5);
        expect([memo("a text"), memo("a text")]).toEqual([5, 5]);
        expect(count).toHaveBeenCalledTimes(2);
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

test("every way of hashing keeps different texts apart and finds equal ones", () => {
    const once = (algorithm: string, text: string, encoding: "base64url") =>
        nodeCrypto.createHash(algorithm).update(text).digest(encoding);
    const body = "a sentence that is longer than a literal key ".repeat(3);
    const texts = [
        "",
        "short",
        "\0short",
        body,
        `${body}é`,
        `${body}工具 🙂`,
        `${body}\ud800`,
        `${body}\ud801`,
        `${body}\ufffd`,
        `\0${body}`,
    ];
    for (const hashers of [
        { bun: Bun.hash, once },
        { bun: undefined, once },
        { bun: undefined, once: undefined },
    ]) {
        const keys = texts.map((text) => compactTokenCountKey(text, hashers));
        expect(new Set(keys).size).toBe(texts.length);
        for (const key of keys) expect(key.length).toBeLessThanOrEqual(65);
        // The same characters in another string object.
        const copies = texts.map((text) => [...text].join(""));
        expect(copies.map((text) => compactTokenCountKey(text, hashers))).toEqual(keys);
        // A short text can't pass for the key of a long one.
        const long = compactTokenCountKey(body, hashers);
        expect(compactTokenCountKey(long, hashers)).not.toBe(long);
    }
});

test("the memo lets its oldest counts go at either limit", () => {
    const count = spyOn(tokenCount, "countTokensExactly").mockReturnValue(3);
    try {
        const calls = (memo: (text: string) => number, texts: string[]) => {
            count.mockClear();
            for (const text of texts) memo(text);
            return count.mock.calls.length;
        };
        const few = createTokenCountMemo(2, 1024 * 1024, "session", true);
        expect(calls(few, ["a", "b", "b", "a"])).toBe(2);
        expect(calls(few, ["c", "b", "c", "a"])).toBe(2);
        // An entry of a one-letter text costs 98 bytes, so two fit.
        const small = createTokenCountMemo(100, 200, "session", true);
        expect(calls(small, ["a", "b", "b", "a"])).toBe(2);
        expect(calls(small, ["c", "b", "c", "a"])).toBe(2);
    } finally {
        count.mockRestore();
    }
});
