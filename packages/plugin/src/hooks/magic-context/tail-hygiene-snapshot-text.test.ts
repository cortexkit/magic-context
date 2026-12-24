import { afterEach, expect, spyOn, test } from "bun:test";
import {
    clearTailHygieneSnapshot,
    effectiveTailHygiene,
    getTailHygieneSnapshotBytesForTest,
    measureTailHygiene,
    refreshTailHygieneBaseline,
    type TailHygieneBaseline,
} from "./tail-hygiene-walk";

const sessionId = "tail-snapshot-text";
const long = "source line\n".repeat(340);

function fixture(text = long, input: unknown = { query: long }) {
    return {
        sessionId,
        messages: [
            { info: { id: "user", role: "user" }, parts: [{ type: "text", text }] },
            {
                info: { id: "assistant", role: "assistant" },
                parts: [{ type: "tool", callID: "call", state: { input, output: long } }],
            },
        ],
        tags: [],
        protectedTagNumbers: new Set<number>(),
        cacheBusting: false,
    };
}

function expectFresh(input: ReturnType<typeof fixture>, actual: TailHygieneBaseline): void {
    const fresh = measureTailHygiene(input);
    expect(actual.contentSignature).toBe(fresh.contentSignature);
    expect(effectiveTailHygiene(actual)).toEqual({ t: fresh.t, u: fresh.u });
}

afterEach(() => clearTailHygieneSnapshot(sessionId));

test("an equal-length edit in the middle of long text invalidates the snapshot", () => {
    const input = fixture();
    const text = input.messages[0].parts[0];
    const previous = refreshTailHygieneBaseline(input);
    const middle = long.length / 2;
    text.text = `${long.slice(0, middle)}X${long.slice(middle + 1)}`;
    const actual = refreshTailHygieneBaseline({ ...input, previous });
    expect(actual.contentSignature).not.toBe(previous.contentSignature);
    expectFresh(input, actual);
});

test("a same-length replacement inside a long tool input invalidates the snapshot", () => {
    const args = { query: long };
    const input = fixture(long, args);
    const previous = refreshTailHygieneBaseline(input);
    args.query = "different output".padEnd(long.length, "!");
    const actual = refreshTailHygieneBaseline({ ...input, previous });
    expect(actual.contentSignature).not.toBe(previous.contentSignature);
    expectFresh(input, actual);
});

test("an ordinary JSON object shaped like a proof is compared as an object", () => {
    const value = {
        length: long.length,
        first: String(Bun.hash.xxHash3(long)),
        second: String(Bun.hash.wyhash(long)),
    };
    const input = fixture(long, { query: value });
    const previous = refreshTailHygieneBaseline(input);
    const copies = spyOn(globalThis, "structuredClone");
    try {
        refreshTailHygieneBaseline({ ...fixture(long, { query: { ...value } }), previous });
        expect(copies).not.toHaveBeenCalled();
    } finally {
        copies.mockRestore();
    }
    const changed = fixture(long, { query: long });
    const actual = refreshTailHygieneBaseline({ ...changed, previous });
    expect(actual.contentSignature).not.toBe(previous.contentSignature);
    expectFresh(changed, actual);
});

test("long object keys are kept literally and counted by length", () => {
    refreshTailHygieneBaseline(fixture(long, { x: 1 }));
    const shortKeyBytes = getTailHygieneSnapshotBytesForTest(sessionId);
    const key = "x".repeat(4000);
    const previous = refreshTailHygieneBaseline(fixture(long, { [key]: 1 }));
    expect(getTailHygieneSnapshotBytesForTest(sessionId) - shortKeyBytes).toBe(
        2 * (key.length - 1),
    );
    const input = fixture(long, { [`y${key.slice(1)}`]: 1 });
    const actual = refreshTailHygieneBaseline({ ...input, previous });
    expect(actual.contentSignature).not.toBe(previous.contentSignature);
    expectFresh(input, actual);
});

test("lone surrogates stay as text and cannot match a proof for the replacement character", () => {
    const prefix = long.slice(1);
    const wellFormed = refreshTailHygieneBaseline(fixture(`${prefix}\ufffd`));
    const compactBytes = getTailHygieneSnapshotBytesForTest(sessionId);
    const broken = fixture(`${prefix}\ud800`);
    const retained = refreshTailHygieneBaseline({ ...broken, previous: wellFormed });
    expect(retained.contentSignature).not.toBe(wellFormed.contentSignature);
    expect(getTailHygieneSnapshotBytesForTest(sessionId) - compactBytes).toBe(
        2 * long.length - 144,
    );
    expectFresh(broken, retained);

    const another = fixture(`${prefix}\ud801`);
    const actual = refreshTailHygieneBaseline({ ...another, previous: retained });
    expect(actual.contentSignature).not.toBe(retained.contentSignature);
    expectFresh(another, actual);
});

test("without Bun's hashes a snapshot holds literal text and gives the same measurement", () => {
    const input = fixture();
    const compact = refreshTailHygieneBaseline(input);
    const compactBytes = getTailHygieneSnapshotBytesForTest(sessionId);
    const previous = refreshTailHygieneBaseline(fixture(), null);
    expect(getTailHygieneSnapshotBytesForTest(sessionId) - compactBytes).toBe(
        3 * (2 * long.length - 144),
    );
    const copies = spyOn(globalThis, "structuredClone");
    try {
        const replayed = refreshTailHygieneBaseline({ ...fixture(), previous }, null);
        expect(copies).not.toHaveBeenCalled();
        expect(replayed.contentSignature).toBe(compact.contentSignature);
        expectFresh(input, replayed);
    } finally {
        copies.mockRestore();
    }
});

test("snapshot replay gives the same measurement as a fresh walk across seeded edits", () => {
    let seed = 5591;
    const choose = (max: number): number => {
        seed = (Math.imul(seed, 1664525) + 1013904223) >>> 0;
        return (seed >>> 16) % max;
    };
    const args = { query: long };
    const input = fixture(long, args);
    const text = input.messages[0].parts[0];
    const tool = input.messages[1].parts[0];
    if (!tool.state) throw new Error("expected a tool fixture");
    let previous = refreshTailHygieneBaseline(input);
    for (let turn = 0; turn < 48; turn += 1) {
        const edit = (value: string): string => {
            const at = choose(value.length);
            return `${value.slice(0, at)}${String.fromCharCode(65 + choose(26))}${value.slice(at + 1)}`;
        };
        switch (choose(5)) {
            case 0:
                text.text = edit(text.text ?? long);
                break;
            case 1:
                args.query = edit(args.query);
                break;
            case 2:
                tool.state.output = edit(long);
                break;
            case 3:
                tool.state.output = "[dropped]";
                break;
        }
        previous = refreshTailHygieneBaseline({ ...input, previous });
        expectFresh(input, previous);
    }
});
