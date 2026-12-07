import { expect, test } from "bun:test";
import * as completion from "./provider-response-completion";

for (const location of ["native", "state"]) {
    test(`detects usage and boundary markers in ${location}.signature`, () => {
        for (const [signature, expected] of [
            [
                'cortexkit-server-fallback-usage-v1:{"iterations":[{"type":"fallback_message","input_tokens":1}]}',
                { kind: "usage", inputTokens: 1, cacheReadTokens: 0 },
            ],
            [
                "cortexkit-server-fallback-v1:primary|fallback",
                { kind: "boundary", invalidUsage: false },
            ],
        ] as const) {
            const content = [{ type: "reasoning", [location]: { signature } }];
            expect(completion.hasServerFallbackUsage(content)).toBe(true);
            expect(completion.readServerFallbackUsage(content)).toEqual(expected);
        }
    });
}

test("rejects a present but invalid cache-read count", () => {
    const content = [
        {
            type: "reasoning",
            native: {
                signature: `cortexkit-server-fallback-usage-v1:${JSON.stringify({
                    iterations: [
                        {
                            type: "fallback_message",
                            input_tokens: 100,
                            cache_read_input_tokens: "bad",
                        },
                    ],
                })}`,
            },
        },
    ];
    expect(completion.readServerFallbackUsage(content)).toEqual({
        kind: "boundary",
        invalidUsage: true,
    });
});

test("keeps the fallback cache-read count", () => {
    const content = [
        {
            type: "reasoning",
            native: {
                signature: `cortexkit-server-fallback-usage-v1:${JSON.stringify({
                    iterations: [
                        {
                            type: "fallback_message",
                            input_tokens: 100,
                            cache_read_input_tokens: 40,
                            cache_creation_input_tokens: 10,
                        },
                    ],
                })}`,
            },
        },
    ];
    expect(completion.readServerFallbackUsage(content)).toEqual({
        kind: "usage",
        inputTokens: 150,
        cacheReadTokens: 40,
    });
});

test("detects server-fallback usage only in the marked reasoning part", () => {
    const content = [
        { type: "reasoning", text: "thinking", native: { signature: "real-signature" } },
        {
            type: "reasoning",
            text: " ",
            native: {
                signature: "cortexkit-server-fallback-v1:claude-opus-5-5|claude-opus-4-8",
            },
        },
        { type: "text", text: "answer" },
        { type: "tool", name: "read" },
    ];
    expect(completion.hasServerFallbackUsage(content)).toBe(true);
    expect(completion.hasServerFallbackUsage([content[0], content[2]])).toBe(false);
    for (const invalid of [
        undefined,
        null,
        {},
        [null, {}, { type: "reasoning", native: { signature: 3 } }],
        [{ type: "text", native: content[1]!.native }],
        [{ type: "reasoning", native: { signature: "cortexkit-server-fallback-v10:models" } }],
        [{ type: "reasoning", native: { signature: "other-cortexkit-server-fallback-v1:models" } }],
    ]) {
        expect(completion.hasServerFallbackUsage(invalid)).toBe(false);
    }
});
