/// <reference types="bun-types" />

import { describe, expect, it } from "bun:test";
import { createRequire } from "node:module";
import { estimateTokens } from "./read-session-formatting";
import { encodeTokensExactly, getMergedPieceCountForTest } from "./token-count-exact";

const requireFromHere = createRequire(import.meta.url);

function claudeTokenizer(): { encode: (text: string, special: string) => number[] } {
    const module = requireFromHere("ai-tokenizer") as {
        default?: new (encoding: unknown) => never;
        Tokenizer?: new (encoding: unknown) => never;
    };
    const Tokenizer = (module.default ?? module.Tokenizer) as new (
        encoding: unknown,
    ) => ReturnType<typeof claudeTokenizer>;
    return new Tokenizer(requireFromHere("ai-tokenizer/encoding/claude"));
}

function rng(seed: number): () => number {
    let state = seed >>> 0 || 1;
    return () => {
        state ^= state << 13;
        state >>>= 0;
        state ^= state >>> 17;
        state ^= state << 5;
        state >>>= 0;
        return state / 0x100000000;
    };
}

// Character classes the tokenizer's pattern keeps together in one piece, plus
// multi-byte and invisible characters whose byte slices are not valid UTF-8 on
// their own, and a BOM, which the library's decoder drops.
const ALPHABETS = [
    "abcdefghijklmnopqrstuvwxyz",
    "      \t",
    "-=_*#~.",
    "0123456789",
    "日本語中文字符",
    "😀🚀✨🧪",
    "ÄÖÜäöüßéè",
    "\ufeff\u200b",
    "aaaa",
    "ab",
    "\n",
];

describe("exact token counts", () => {
    it("gives the library's tokens for randomized texts with long unbroken runs", () => {
        const tokenizer = claudeTokenizer();
        const random = rng(653);
        let longPieces = 0;
        for (let sample = 0; sample < 300; sample += 1) {
            let text = "";
            for (let run = 1 + Math.floor(random() * 4); run > 0; run -= 1) {
                const alphabet = [
                    ...(ALPHABETS[Math.floor(random() * ALPHABETS.length)] as string),
                ];
                const length = Math.floor(random() * (random() < 0.3 ? 3_000 : 300));
                if (length > 256) longPieces += 1;
                for (let index = 0; index < length; index += 1) {
                    text += alphabet[Math.floor(random() * alphabet.length)];
                }
                if (random() < 0.5) text += " word <EOT> ";
            }
            expect(encodeTokensExactly(tokenizer, text)).toEqual(tokenizer.encode(text, "all"));
        }
        // Long pieces (merged with the heap) were among those compared.
        expect(longPieces).toBeGreaterThan(20);
    });

    it("gives the library's tokens across merge-cache generations", () => {
        // About 200,000 distinct pieces: more than two cache generations.
        const tokenizer = claudeTokenizer();
        const random = rng(29);
        const bytes = Buffer.alloc(450_000);
        for (let index = 0; index < bytes.length; index += 1) {
            bytes[index] = Math.floor(random() * 256);
        }
        const text = bytes.toString("base64");
        expect(encodeTokensExactly(tokenizer, text)).toEqual(tokenizer.encode(text, "all"));
        expect(encodeTokensExactly(tokenizer, text)).toEqual(tokenizer.encode(text, "all"));
    });

    it("counts 3 MB of base64 without per-piece cache evictions", () => {
        const base64Image = (length: number, seed: number): string => {
            const random = rng(seed);
            const bytes = Buffer.alloc(length);
            for (let index = 0; index < bytes.length; index += 1) {
                bytes[index] = Math.floor(random() * 256);
            }
            return `data:image/png;base64,${bytes.toString("base64")}`;
        };
        // Tokenizer construction is not part of merge-cache work.
        estimateTokens("warm the tokenizer");
        const measure = (text: string) => {
            const before = getMergedPieceCountForTest();
            const remove = Map.prototype.delete;
            let evictions = 0;
            let tokens: number;
            Map.prototype.delete = function (key) {
                evictions += 1;
                return remove.call(this, key);
            };
            try {
                tokens = estimateTokens(text);
            } finally {
                Map.prototype.delete = remove;
            }
            return {
                tokens,
                merges: getMergedPieceCountForTest() - before,
                evictions,
            };
        };
        const small = measure(base64Image(600_000, 11));
        // Both inputs cross the cache generation boundary. Deleting the oldest
        // entry for each miss makes Map's iterator walk past earlier deletions.
        expect(small.merges).toBeGreaterThan(50_000);
        expect(small.evictions).toBe(0);
        const large = measure(base64Image(2_400_000, 11));
        expect(large.merges).toBeGreaterThan(small.merges);
        expect(large.merges).toBeLessThanOrEqual(4 * small.merges);
        expect(large.tokens).toBeGreaterThan(1_000_000);
        expect(large.evictions).toBe(0);
    }, 60_000);

    it("counts a 300,000-character unbroken run without shifting the remaining merge candidates", () => {
        let text = "";
        const random = rng(7);
        while (text.length < 300_000) text += String.fromCharCode(97 + Math.floor(random() * 26));

        estimateTokens("warm the tokenizer");
        function shiftedSlots(piece: string) {
            const before = getMergedPieceCountForTest();
            const splice = Array.prototype.splice;
            let shifted = 0;
            let tokens: number;
            Array.prototype.splice = function (
                this: unknown[],
                ...args: [start: number, deleteCount?: number, ...items: unknown[]]
            ) {
                const [start, removed, ...inserted] = args;
                if (removed !== undefined && removed !== inserted.length) {
                    shifted += Math.max(0, this.length - start - removed);
                }
                return Reflect.apply(splice, this, args);
            };
            try {
                tokens = estimateTokens(piece);
            } finally {
                Array.prototype.splice = splice;
            }
            expect(getMergedPieceCountForTest() - before).toBe(1);
            expect(tokens).toBeGreaterThan(piece.length / 3);
            return shifted;
        }

        // The rescan-and-splice merge moves the entire remaining suffix on each
        // merge. Heap updates must not have that cost even at these smaller sizes.
        const small = shiftedSlots(text.slice(0, 512));
        const large = shiftedSlots(text.slice(0, 2048));
        expect(large).toBeLessThanOrEqual(4 * small + 2048);
        expect(estimateTokens(text)).toBeGreaterThan(100_000);
    }, 20_000);
});
