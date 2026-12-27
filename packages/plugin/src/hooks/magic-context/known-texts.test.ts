import { expect, spyOn, test } from "bun:test";
import { Media } from "@opencode/ai/media";
import {
    KNOWN_TEXT_MIN_UNITS,
    KnownTexts,
    knownTextJsonCopy,
    knownTextJsonPieces,
} from "./known-texts";
import { matchesTextProof, retainText, type TextProof, textProofHash } from "./text-proof";

const UNITS = 120_000;
function base64(seed: string): string {
    let text = "";
    for (let block = 0; text.length < UNITS; block++)
        text += new Bun.CryptoHasher("sha512").update(`${seed}:${block}`).digest("hex");
    return text.slice(0, UNITS);
}
/** The same text in a new string object. */
const rebuilt = (text: string) => Buffer.from(text, "latin1").toString("latin1");
/** The same length, and one different character. */
const changedInside = (text: string) =>
    `${text.slice(0, 1234)}${text[1234] === "x" ? "y" : "x"}${text.slice(1235)}`;

test("an equal text in a new object has the facts, and a different text of the same length does not", () => {
    const texts = new KnownTexts(10_000_000);
    const picture = base64("one");
    const facts = texts.facts(picture);
    if (!facts) throw new Error("The store refused a text inside its limit");
    facts.plainJson = true;
    expect(texts.facts(rebuilt(picture))).toBe(facts);
    for (const other of [changedInside(picture), base64("two")]) {
        expect(other.length).toBe(picture.length);
        expect(texts.facts(other)).toEqual({});
    }
    expect(texts.facts("x".repeat(KNOWN_TEXT_MIN_UNITS - 1))).toBeUndefined();
});

test("the store stays inside its limit and keeps the same texts for request after request", () => {
    const each = 2 * UNITS + 512;
    const texts = new KnownTexts(3 * each);
    const pictures = Array.from({ length: 5 }, (_, index) => base64(`limit ${index}`));
    for (let request = 0; request < 4; request++)
        expect(pictures.map((picture) => texts.facts(picture) !== undefined)).toEqual([
            true,
            true,
            true,
            false,
            false,
        ]);
    expect(texts.bytes).toBe(3 * each);
    // Texts that no request uses now make room.
    for (let request = 0; request < 200; request++) texts.facts(pictures[0] as string);
    expect(texts.facts(pictures[4] as string)).toBeDefined();
    expect(texts.bytes).toBe(3 * each);
});

test("a new chat gets room when the chats that filled the store have ended", () => {
    const each = 2 * UNITS + 512;
    const texts = new KnownTexts(3 * each);
    for (let index = 0; index < 3; index++) texts.facts(base64(`ended ${index}`));
    const fresh = [base64("fresh 1"), base64("fresh 2")];
    for (let request = 0; request < 100; request++) for (const text of fresh) texts.facts(text);
    expect(fresh.map((text) => texts.facts(text) !== undefined)).toEqual([true, true]);
    expect(texts.bytes).toBe(3 * each);
});

test("a group of texts with the same sample has a limit", () => {
    const texts = new KnownTexts(100_000_000);
    const start = base64("group").slice(0, -4);
    const group = Array.from({ length: 12 }, (_, index) => `${start}${1000 + index}`);
    for (let request = 0; request < 2; request++)
        expect(group.map((text) => texts.facts(text) !== undefined)).toEqual(
            group.map((_, index) => index < 8),
        );
});

test("a proof of an unchanged picture is not computed again, and a changed picture does not match", () => {
    const picture = base64("proof");
    const proof = retainText(picture, textProofHash) as TextProof;
    const spies = [spyOn(Bun.hash, "xxHash3"), spyOn(Bun.hash, "wyhash")];
    try {
        for (let request = 0; request < 3; request++)
            expect(matchesTextProof(proof, rebuilt(picture), textProofHash)).toBe(true);
        expect(spies.map((spy) => spy.mock.calls.length)).toEqual([0, 0]);
        expect(matchesTextProof(proof, changedInside(picture), textProofHash)).toBe(false);
    } finally {
        for (const spy of spies) spy.mockRestore();
    }
});

test("pieces and copy give the results of JSON.stringify and JSON.parse for each shape", () => {
    const picture = `data:image/png;base64,${base64("json")}`;
    const quoted = `data:text/plain,"${"é\n".repeat(KNOWN_TEXT_MIN_UNITS)}`;
    const file = () => ({ type: "file", mime: "image/png", uri: picture });
    const hidden = (field: string, value: unknown) =>
        Object.defineProperty({ type: "text", text: "keep" }, field, { value });
    /** Its answer changes with each read, so a second read is visible. */
    const accessor = (target: object, field: string | number) => {
        let reads = 0;
        return Object.defineProperty(target, field, {
            enumerable: true,
            get: () => `${picture}${++reads}`,
        });
    };
    const holes: unknown[] = [];
    holes[2] = file();
    const ownSlice = Object.assign([file()], { slice: () => ["other"], keys: () => [] });
    const shapes: Record<string, { parts: () => unknown[]; fast: boolean }> = {
        "a tool result": {
            parts: () => [{ type: "tool", state: { input: { data: picture }, content: [file()] } }],
            fast: true,
        },
        "other values": {
            parts: () => [
                {
                    ...file(),
                    url: rebuilt(picture),
                    data: quoted,
                    none: undefined,
                    not: Number.NaN,
                },
                { text: "→ \ud800 known-text:0:0:", metadata: { uri: picture } },
                null,
                undefined,
                () => 1,
            ],
            fast: true,
        },
        "a picture that the user attached": {
            parts: () => [
                file(),
                { type: "media", media: Media.base64(base64("user"), "image/png") },
                file(),
            ],
            fast: true,
        },
        "a number object that carries a text": {
            // JSON writes the number and not its fields.
            parts: () => [file(), Object.assign(Object(5), { data: picture })],
            fast: true,
        },
        "a hidden text": { parts: () => [file(), hidden("data", picture)], fast: true },
        "a hidden container": { parts: () => [file(), hidden("value", [file()])], fast: true },
        "a toJSON that gets its key": {
            parts: () => [{ state: { uri: picture, toJSON: (key: string) => key } }, file()],
            fast: true,
        },
        "an array with its own slice": {
            parts: () => [{ content: ownSlice }, file()],
            fast: true,
        },
        "an accessor after a picture in the same object": {
            parts: () => [file(), accessor(file(), "title")],
            fast: false,
        },
        "an accessor after a picture in the same array": {
            parts: () => [{ content: accessor([file()], 1) }],
            fast: false,
        },
        "a proxy": { parts: () => [file(), new Proxy(file(), {})], fast: false },
        "an array with holes": { parts: () => [file(), { content: holes }], fast: false },
        "no picture": { parts: () => [{ type: "text", text: picture }], fast: false },
    };
    for (const [name, { parts, fast }] of Object.entries(shapes)) {
        const expected = JSON.stringify([{ parts: parts() }]);
        const forPieces = [{ parts: parts() }];
        const pieces = knownTextJsonPieces(forPieces);
        expect(pieces !== undefined, name).toBe(fast);
        expect((pieces?.join("") ?? JSON.stringify(forPieces)) === expected, name).toBe(true);
        const forCopy = [{ parts: parts() }];
        const copy = knownTextJsonCopy(forCopy);
        expect(copy !== undefined, name).toBe(fast);
        expect(JSON.stringify(copy ?? forCopy) === expected, name).toBe(true);
        if (copy) expect(copy).toEqual(JSON.parse(expected));
    }
});
