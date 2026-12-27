import { expect, test } from "bun:test";
import { KNOWN_TEXT_MIN_UNITS, knownTextJsonCopy, knownTextJsonPieces } from "./known-texts";
import { matchesTextProof, retainText, TextProof, textProofHash } from "./text-proof";

const SEED = 1222;
const ALPHABET = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
/** Characters that JSON escapes, that are not Latin-1, or that look like an internal mark. */
const ODD = [
    '"',
    "\\",
    "\n",
    "\0",
    "\u007f",
    "\u2028",
    "\ud800",
    "\udc00\ud800",
    "😀",
    "é",
    "known-text:889b1e44-77c1-4787-8d85-deadbeef0000:0:",
];

function random(seed: number) {
    let state = seed;
    const below = (limit: number) => {
        state ^= state << 13;
        state ^= state >>> 17;
        state ^= state << 5;
        return (state >>> 0) % limit;
    };
    return { below, one: <T>(items: ArrayLike<T>) => items[below(items.length)] as T };
}

test("random messages have the usual JSON, and random texts have the proofs of their own text", () => {
    const { below, one } = random(SEED);
    const noise = Array.from({ length: 1 << 17 }, () => one(ALPHABET)).join("");
    const edit = (text: string, insert: string) => {
        // Half of the changes hit one of the eight characters that KnownTexts samples to
        // look a text up. The others hit any character, which only a full comparison sees.
        const at = below(2)
            ? Math.floor((text.length * (1 + below(8))) / 9)
            : below(text.length - insert.length);
        return text.slice(0, at) + insert + text.slice(at + insert.length);
    };
    const fresh = () =>
        noise.slice(below(1 << 16)).slice(0, KNOWN_TEXT_MIN_UNITS - 4 + below(12) * below(200));
    const texts = Array.from({ length: 12 }, fresh);
    const file = () => {
        const data = one(texts);
        return one([
            () => ({ type: "file", mime: "image/png", uri: data, name: one(ODD) }),
            () => ({ "7": undefined, url: data, [one(ODD)]: one(ODD), data }),
            () => Object.freeze({ source: { data }, metadata: { uri: data.slice(0, 50) } }),
            () => JSON.parse(`{"__proto__":{"uri":"own"},"uri":${JSON.stringify(data)}}`),
        ])();
    };
    const nested = () => {
        let node: unknown = file();
        for (let level = below(14); level > 0; level--)
            node = below(2) ? { content: node } : [node, undefined];
        return node;
    };
    let marked = 0;
    let proofs = 0;
    for (let round = 0; round < 300; round++) {
        // Later rounds send most texts again, and one that differs in one place.
        const index = below(texts.length);
        texts[index] = below(4)
            ? edit(texts[index] as string, below(2) ? one(ALPHABET) : one(ODD))
            : fresh();
        const messages = [{ parts: Array.from({ length: 1 + below(3) }, file) }, nested()];
        const usual = JSON.stringify(messages);
        const where = `seed ${SEED}, round ${round}`;
        const pieces = knownTextJsonPieces(messages);
        const copy = knownTextJsonCopy(messages);
        if (pieces) {
            marked++;
            expect(pieces.join("") === usual, where).toBe(true);
        }
        if (copy) expect(JSON.stringify(copy) === usual, where).toBe(true);

        const text = one(texts);
        const proof = retainText(text, textProofHash);
        if (!(proof instanceof TextProof) || !textProofHash) continue;
        proofs++;
        expect([proof.first, proof.second], where).toEqual([
            textProofHash.xxHash3(text),
            textProofHash.wyhash(text),
        ]);
        expect(matchesTextProof(proof, edit(text, "!"), textProofHash), where).toBe(false);
    }
    // Most rounds must reach the code under test.
    expect(marked).toBeGreaterThan(150);
    expect(proofs).toBeGreaterThan(100);
});
