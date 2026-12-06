import { expect, test } from "bun:test";
import { recoveryReasoningPrefixes } from "./recovery-reasoning-prefix";

for (const key of ["content", "parts"] as const) {
    test(`recovery reasoning ${key}: exact preceding messages and same-message parts`, () => {
        const messages = [
            { role: "user", [key]: [{ type: "text", text: "original" }] },
            {
                role: "assistant",
                [key]: [
                    { type: "text", text: "before" },
                    { type: "thinking", thinkingSignature: "first" },
                    { type: "text", text: "between" },
                    { type: "redacted_thinking", data: "opaque" },
                    { type: "text", text: "after" },
                ],
            },
        ];
        const original = recoveryReasoningPrefixes(messages, key);
        expect(original).toHaveLength(2);
        const edited = structuredClone(messages);
        edited[0]![key]![0]!.text = "changed";
        expect(recoveryReasoningPrefixes(edited, key)).not.toEqual(original);
        const parts = structuredClone(messages);
        parts[1]![key]![2]!.text = "changed";
        expect(recoveryReasoningPrefixes(parts, key)[0]).toBe(original[0]);
        expect(recoveryReasoningPrefixes(parts, key)[1]).not.toBe(original[1]);
        const suffix = structuredClone(messages);
        suffix[1]![key]![4]!.text = "changed";
        expect(recoveryReasoningPrefixes(suffix, key)).toEqual(original);
        suffix[1]![key]!.splice(3, 1);
        expect(recoveryReasoningPrefixes(suffix, key)).not.toEqual(original);
    });
}

/** The earlier form: every prefix serialized whole. Kept here as the reference for equality. */
function wholePrefixes(messages: readonly unknown[], key: "parts" | "content"): string[] {
    const prefixes: string[] = [];
    messages.forEach((entry, index) => {
        const message = entry as Record<string, unknown> | null;
        const parts = message?.[key];
        if (!Array.isArray(parts)) return;
        parts.forEach((part, p) => {
            const type = (part as { type?: string } | null)?.type;
            if (
                !["thinking", "reasoning", "redactedThinking", "redacted_thinking"].includes(
                    type ?? "",
                )
            )
                return;
            prefixes.push(
                JSON.stringify([
                    ...messages.slice(0, index),
                    { ...message, [key]: parts.slice(0, p + 1) },
                ]),
            );
        });
    });
    return prefixes;
}

test("recovery reasoning: digests agree with whole-prefix serialization on which prefixes changed", () => {
    // A small fixed generator, so a failure names its seed.
    let state = 7;
    const next = (bound: number) => {
        state = (state * 1103515245 + 12345) % 2147483648;
        return state % bound;
    };
    const kinds = ["text", "thinking", "toolCall", "reasoning", "redacted_thinking"];
    const build = () =>
        Array.from({ length: 2 + next(5) }, (_, m) =>
            next(9) === 0
                ? null
                : {
                      role: m % 2 ? "assistant" : "user",
                      content: Array.from({ length: next(4) }, () => ({
                          type: kinds[next(kinds.length)],
                          text: `t${next(3)}`,
                      })),
                  },
        );
    for (let seed = 1; seed <= 400; seed++) {
        state = seed;
        const original = build();
        const edited = structuredClone(original);
        const target = edited[next(edited.length)];
        const edit = next(4);
        if (edit === 0) edited.splice(next(edited.length), 1);
        else if (edit === 1) edited.splice(next(edited.length), 0, { role: "user", content: [] });
        else if (target?.content.length) {
            const part = target.content[next(target.content.length)]!;
            if (edit === 2) part.text = "edited";
            else target.content.splice(target.content.indexOf(part), 1);
        }
        const [wholeA, wholeB] = [
            wholePrefixes(original, "content"),
            wholePrefixes(edited, "content"),
        ];
        const [a, b] = [
            recoveryReasoningPrefixes(original, "content"),
            recoveryReasoningPrefixes(edited, "content"),
        ];
        expect([seed, a.length, b.length]).toEqual([seed, wholeA.length, wholeB.length]);
        for (let i = 0; i < Math.max(a.length, b.length); i++)
            expect([seed, i, a[i] === b[i]]).toEqual([seed, i, wholeA[i] === wholeB[i]]);
    }
});

test("recovery reasoning: a message is serialized once, however many reasoning parts follow it", () => {
    let serialized = 0;
    const first = {
        role: "user",
        content: [
            {
                type: "text",
                toJSON() {
                    serialized++;
                    return { type: "text", text: "counted" };
                },
            },
        ],
    };
    const later = Array.from({ length: 50 }, () => ({
        role: "assistant",
        content: [{ type: "thinking", thinkingSignature: "s" }],
    }));
    expect(recoveryReasoningPrefixes([first, ...later], "content")).toHaveLength(50);
    expect(serialized).toBe(1);
});
