import { expect, spyOn, test } from "bun:test";
import { AsyncLocalStorage } from "node:async_hooks";
import * as crypto from "node:crypto";
import * as logger from "../../shared/logger";
import { generateReplayAnchor, V2GenerateReplay } from "./generate";
import type { SessionContext } from "./types";

const draft = (): SessionContext => ({
    sessionID: "s",
    model: { providerID: "p", id: "m" },
    agent: "a",
    system: [{ text: "host" }],
    messages: [{ id: "u", role: "user", content: [{ type: "text", text: "question" }] }],
    tools: {},
    options: {},
});

test("the main turn records its replay anchor without hashing it", async () => {
    const hash = spyOn(crypto, "createHash");
    try {
        const replay = new V2GenerateReplay();
        const served = draft();
        replay.capture(served, generateReplayAnchor(served.messages));
        expect(hash).not.toHaveBeenCalled();

        const side = draft();
        side.messages.push({ role: "user", content: [{ type: "text", text: "btw" }] });
        expect(await replay.apply(side)).toBe(true);
        expect(hash).toHaveBeenCalledWith("sha256");
    } finally {
        hash.mockRestore();
    }
});

test("generate reuses exact served bytes and pristine live tail without changing replay state", async () => {
    const replay = new V2GenerateReplay();
    const served = draft();
    const anchor = generateReplayAnchor(served.messages);
    served.system = [{ text: "managed system" }];
    served.tools = { ctx_reduce: { description: "managed description", input: {} } };
    served.messages.unshift({
        id: "m0",
        role: "user",
        content: [{ type: "text", text: "<session-history>summary</session-history>" }],
    });
    served.messages[1]!.content.push({ type: "text", text: "[dropped]" });
    replay.capture(served, anchor);
    const input = draft();
    input.messages.push(
        { id: "a", role: "assistant", content: [{ type: "text", text: "live" }] },
        { role: "user", content: [{ type: "text", text: "btw" }] },
    );
    const next = structuredClone(input);
    expect(await replay.apply(input)).toBe(true);
    expect(input.messages).toEqual([...served.messages, ...next.messages.slice(1)]);
    expect(input.system).toEqual(served.system);
    expect(input.tools).toEqual(served.tools);
    const bytes = JSON.stringify(input);
    input.messages[0]!.content[0]!.text = "caller mutation";
    expect(await replay.apply(next)).toBe(true);
    expect(JSON.stringify(next)).toBe(bytes);
    expect(served.messages[0]!.content[0]!.text).toBe("<session-history>summary</session-history>");
});

test("generate leaves host request unchanged without a compatible anchored prefix", async () => {
    const replay = new V2GenerateReplay();
    const input = draft();
    const bytes = JSON.stringify(input);
    expect(await replay.apply(input)).toBe(false);
    replay.capture(input, generateReplayAnchor([{ ...input.messages[0]!, id: "missing" }]));
    expect(await replay.apply(input)).toBe(false);
    expect(JSON.stringify(input)).toBe(bytes);
    replay.capture(input, generateReplayAnchor(input.messages));
    input.model.id = "other";
    expect(await replay.apply(input)).toBe(false);
    input.model.id = "m";
    replay.forget("s");
    expect(await replay.apply(input)).toBe(false);
});

test("generate captures the final request with id-less tool tails without duplicating them", async () => {
    const replay = new V2GenerateReplay();
    const first = draft();
    replay.capture(first, generateReplayAnchor(first.messages));
    const raw = draft();
    raw.messages.push(
        { id: "a", role: "assistant", content: [{ type: "tool-call", id: "call-1" }] },
        { role: "tool", content: [{ type: "tool-result", id: "call-1", result: "raw one" }] },
        { role: "tool", content: [{ type: "tool-result", id: "call-2", result: "raw two" }] },
    );
    const anchor = generateReplayAnchor(raw.messages);
    expect(anchor?.id).toBe("a");
    expect(anchor?.tailCount).toBe(2);
    const served = structuredClone(raw);
    served.system = [{ text: "final system" }];
    served.tools = { tool: { description: "final description", input: {} } };
    served.messages[0]!.content[0]!.text = "<session-history>final summary</session-history>";
    served.messages[2]!.content[0]!.result = "§1§ managed one";
    served.messages[3]!.content[0]!.result = "[dropped]";
    served.messages.push({
        role: "tool",
        content: [{ type: "tool-result", id: "mc", result: "managed synthetic" }],
    });
    replay.capture(served, anchor);
    const input = structuredClone(raw);
    const live = [
        { id: "final", role: "assistant", content: [{ type: "text", text: "answer" }] },
        { role: "user", content: [{ type: "text", text: "btw" }] },
    ];
    input.messages.push(...live);
    const next = structuredClone(input);
    expect(await replay.apply(input)).toBe(true);
    expect(JSON.stringify(input.messages)).toBe(JSON.stringify([...served.messages, ...live]));
    expect(input.system).toEqual(served.system);
    expect(input.tools).toEqual(served.tools);
    input.messages[2]!.content[0]!.result = "caller mutation";
    raw.messages[2]!.content[0]!.result = "raw mutation after capture";
    expect(await replay.apply(next)).toBe(true);
    expect(next.messages).toEqual([...served.messages, ...live]);
});

test("generate rejects a changed or missing id-less anchor tail without consuming live messages", async () => {
    const replay = new V2GenerateReplay();
    const served = draft();
    const anchor = generateReplayAnchor([
        ...served.messages,
        { role: "tool", content: [{ type: "tool-result", id: "call", result: "raw" }] },
    ]);
    replay.capture(served, anchor);
    for (const tail of [
        [],
        [{ role: "tool", content: [{ type: "tool-result", id: "call", result: "changed" }] }],
        [{ role: "user", content: [{ type: "text", text: "btw" }] }],
    ]) {
        const input = draft();
        input.messages.push(...tail);
        const before = JSON.stringify(input);
        expect(await replay.apply(input)).toBe(false);
        expect(JSON.stringify(input)).toBe(before);
    }
});

test("generate leaves an earlier host edit intact even when the anchor and tail match", async () => {
    const replay = new V2GenerateReplay();
    const raw = draft();
    raw.messages.push(
        { id: "a", role: "assistant", content: [{ type: "tool-call", id: "call" }] },
        { role: "tool", content: [{ type: "tool-result", id: "call", result: "raw" }] },
    );
    const served = structuredClone(raw);
    served.messages[0]!.content[0]!.text = "managed question";
    replay.capture(served, generateReplayAnchor(raw.messages));

    const input = structuredClone(raw);
    input.messages[0]!.content[0]!.text = "redacted";
    input.messages.push({ role: "user", content: [{ type: "text", text: "btw" }] });
    const bytes = JSON.stringify(input);
    const applied = await replay.apply(input);
    expect(JSON.stringify(input)).toBe(bytes);
    expect(applied).toBe(false);
});

test("generate leaves an edited anchor intact even when its ID and surrounding history match", async () => {
    const replay = new V2GenerateReplay();
    const raw = draft();
    raw.messages.push(
        { id: "a", role: "assistant", content: [{ type: "text", text: "original answer" }] },
        { role: "tool", content: [{ type: "tool-result", id: "call", result: "raw" }] },
    );
    const served = structuredClone(raw);
    served.messages[0]!.content[0]!.text = "managed question";
    replay.capture(served, generateReplayAnchor(raw.messages));

    const input = structuredClone(raw);
    input.messages[1]!.content[0]!.text = "edited answer";
    input.messages.push({ role: "user", content: [{ type: "text", text: "btw" }] });
    const bytes = JSON.stringify(input);
    const applied = await replay.apply(input);
    expect(JSON.stringify(input)).toBe(bytes);
    expect(applied).toBe(false);
});

test("generate rejects changes to binary content in the id-less captured tail", async () => {
    const replay = new V2GenerateReplay();
    const raw = draft();
    raw.messages.push({
        role: "user",
        content: [{ type: "media", media: new Uint8Array([1]).buffer }],
    });
    replay.capture(raw, generateReplayAnchor(raw.messages));

    const input = structuredClone(raw);
    input.messages[1]!.content[0]!.media = new Uint8Array([2]).buffer;
    input.messages.push({ role: "user", content: [{ type: "text", text: "btw" }] });
    expect(await replay.apply(input)).toBe(false);
    expect(new Uint8Array(input.messages[1]!.content[0]!.media as ArrayBuffer)[0]).toBe(2);
});

test("generate logs each capture and apply skip once", async () => {
    const logging = spyOn(logger, "sessionLog").mockImplementation(() => {});
    logging.mockClear();
    try {
        const replay = new V2GenerateReplay();
        const input = draft();
        expect(await replay.apply(input)).toBe(false);
        replay.capture(input, generateReplayAnchor([{ ...input.messages[0]!, id: "missing" }]));
        expect(await replay.apply(input)).toBe(false);
        replay.capture(input, generateReplayAnchor(input.messages));
        input.model.id = "other";
        expect(await replay.apply(input)).toBe(false);
        input.model.id = "m";
        input.agent = "other";
        expect(await replay.apply(input)).toBe(false);
        input.agent = "a";
        replay.capture(
            input,
            generateReplayAnchor([...input.messages, { role: "tool", content: [] }]),
        );
        expect(await replay.apply(input)).toBe(false);
        const idless = [{ role: "tool", content: [] }];
        expect(generateReplayAnchor(idless)).toBeUndefined();
        replay.capture(input, generateReplayAnchor(idless));
        expect(await replay.apply(input)).toBe(false);
        expect(logging.mock.calls.map((call) => call.slice(0, 2))).toEqual([
            ["s", "generate replay apply skipped: no-prefix"],
            ["s", "generate replay apply skipped: anchor-not-found"],
            ["s", "generate replay apply skipped: model-mismatch"],
            ["s", "generate replay apply skipped: agent-mismatch"],
            ["s", "generate replay apply skipped: anchor-tail-mismatch"],
            ["s", "generate replay capture skipped: no-anchor"],
            ["s", "generate replay apply skipped: no-prefix"],
        ]);
    } finally {
        logging.mockRestore();
    }
});

const sized = (sessionID: string, chars: number, label = "served"): SessionContext => ({
    ...draft(),
    sessionID,
    system: [{ text: `${label} system` }],
    messages: [
        {
            id: `${sessionID}-u`,
            role: "user",
            content: [{ type: "text", text: "x".repeat(chars) }],
        },
        { id: `${sessionID}-a`, role: "assistant", content: [{ type: "text", text: label }] },
    ],
});

/** The host's request for a side question: its raw history plus the new question. */
const sideQuestion = (sessionID: string, chars = 100): SessionContext => {
    const input = sized(sessionID, chars, "raw");
    input.messages.push({ role: "user", content: [{ type: "text", text: "btw" }] });
    return input;
};

const capture = (replay: V2GenerateReplay, served: SessionContext, rawChars?: number) => {
    const text = served.messages[0]?.content[0]?.text;
    if (typeof text !== "string") throw new Error("Expected a text fixture");
    const anchor = generateReplayAnchor(
        sized(served.sessionID, rawChars ?? text.length, "raw").messages,
    );
    if (!anchor) throw new Error("Expected a replay anchor");
    replay.capture(served, anchor);
    return anchor;
};

test("generate replay keeps at most maxSessions sessions and evicts the least recently used", async () => {
    const replay = new V2GenerateReplay({
        maxSessions: 3,
        sessionMaxBytes: 1024 * 1024,
        totalMaxBytes: 1024 * 1024,
    });
    for (let index = 0; index < 10; index++) capture(replay, sized(`s${index}`, 100));
    expect(replay.stats().sessions.map((entry) => entry.sessionId)).toEqual(["s7", "s8", "s9"]);
    // Replaying s7 makes it the most recently used, so the next capture evicts s8.
    expect(await replay.apply(sideQuestion("s7"))).toBe(true);
    capture(replay, sized("s10", 100));
    expect(replay.stats().sessions.map((entry) => entry.sessionId)).toEqual(["s9", "s7", "s10"]);
    for (const evicted of ["s0", "s6", "s8"]) {
        const input = sideQuestion(evicted);
        const before = JSON.stringify(input);
        expect(await replay.apply(input)).toBe(false);
        expect(JSON.stringify(input)).toBe(before);
    }
});

test("the unprocessed record limit evicts the oldest, not the requests already kept for an oversize record", async () => {
    const replay = new V2GenerateReplay({
        maxSessions: 16,
        sessionMaxBytes: 1024 * 1024,
        totalMaxBytes: 1024 * 1024,
        maxRecordBytes: 30_000,
    });
    capture(replay, sized("old", 9_000));
    capture(replay, sized("new", 9_000));
    expect(replay.stats().sessions.map(({ sessionId }) => sessionId)).toEqual(["new"]);
    // Only the raw history is over the record limit. Its digest must not evict new.
    const served = sized("over", 100);
    const raw = sized("over", 30_000, "raw");
    replay.capture(served, generateReplayAnchor(raw.messages));
    expect(replay.stats().sessions.map(({ sessionId }) => sessionId)).toEqual(["new", "over"]);
    expect(await replay.apply(sideQuestion("new", 9_000))).toBe(true);
    const side = sideQuestion("over", 30_000);
    expect(await replay.apply(side)).toBe(true);
    expect(side.messages.slice(0, -1)).toEqual(served.messages);
    replay.dispose();
});

// A fresh limits object gives each test its own shared record budget.
const smallRecordLimits = () => ({
    maxSessions: 4,
    sessionMaxBytes: 1_000_000,
    totalMaxBytes: 2_000_000,
    maxRecordBytes: 30_000,
});

test("oversized history hashes off the main path and still detects same-length edits", async () => {
    const replay = new V2GenerateReplay(smallRecordLimits());
    const uri = `data:image/png;base64,${"a".repeat(500_000)}`;
    const raw = (last: string) => {
        const input = draft();
        input.messages[0]!.content.push({ type: "file", uri: uri + last });
        return input;
    };
    const anchor = generateReplayAnchor(raw("A").messages)!;
    const pass = new AsyncLocalStorage<string>();
    const createHash = crypto.createHash;
    const hash = spyOn(crypto, "createHash").mockImplementationOnce((...args) => {
        expect(pass.getStore()).toBeUndefined();
        return createHash(...args);
    });
    try {
        pass.run("main", () => replay.capture(sized("s", 10), anchor));
        expect(hash).not.toHaveBeenCalled();
        await new Promise<void>((resolve) => setTimeout(resolve, 0));
        expect(hash).toHaveBeenCalledTimes(1);
        await anchor.prefixDigest;
        expect(anchor.recordBytes).toBe(0);
        const edited = raw("B");
        const unchanged = JSON.stringify(edited);
        expect(await replay.apply(edited)).toBe(false);
        expect(JSON.stringify(edited)).toBe(unchanged);
        expect(await replay.apply(raw("A"))).toBe(true);
    } finally {
        hash.mockRestore();
        replay.dispose();
    }
});

test("a second oversized history does not evict a session whose digest finished", async () => {
    const limits = smallRecordLimits();
    const replay = new V2GenerateReplay(limits);
    const sessions = ["first", "second"];
    try {
        for (const id of sessions) {
            const anchor = capture(replay, sized(id, 100), 30_000);
            expect(anchor.recordBytes).toBeGreaterThan(limits.maxRecordBytes);
            await anchor.prefixDigest;
        }
        for (const id of sessions) {
            const side = sideQuestion(id, 30_000);
            expect(await replay.apply(side)).toBe(true);
            expect(side.messages.slice(0, -1)).toEqual(sized(id, 100).messages);
        }
    } finally {
        replay.dispose();
    }
});

test("a late digest rejection cannot evict a newer capture of the same session", async () => {
    const replay = new V2GenerateReplay(smallRecordLimits());
    const started = Promise.withResolvers<void>();
    const failure = new Error("digest failed");
    const hash = spyOn(crypto, "createHash").mockImplementationOnce(() => {
        started.resolve();
        throw failure;
    });
    try {
        const old = capture(replay, sized("s", 100, "old"), 30_000);
        // Replace the failed capture before its queued rejection handler runs.
        await started.promise;
        const newer = sized("s", 100, "new");
        capture(replay, newer);
        await expect(old.prefixDigest).rejects.toBe(failure);
        const side = sideQuestion("s");
        expect(await replay.apply(side)).toBe(true);
        expect(side.messages.slice(0, -1)).toEqual(newer.messages);
    } finally {
        hash.mockRestore();
        replay.dispose();
    }
});

test("oversized records share a single cancellable job, not a queue of raw histories", async () => {
    const limits = smallRecordLimits();
    const first = new V2GenerateReplay(limits);
    const second = new V2GenerateReplay(limits);
    const anchor = () => generateReplayAnchor(sized("s", 500_000, "raw").messages)!;
    const old = anchor();
    first.capture(sized("s", 100), old);
    const question = sideQuestion("s", 500_000);
    const before = JSON.stringify(question);
    const hashing = first.apply(question);
    const next = anchor();
    second.capture(sized("s", 100), next);
    expect(old.recordBytes).toBe(0);
    expect(await hashing).toBe(false);
    expect(JSON.stringify(question)).toBe(before);
    expect(first.stats().sessions).toEqual([]);
    expect(second.stats().sessions).toHaveLength(1);
    second.dispose();
    expect(next.recordBytes).toBe(0);
    first.dispose();
});

test("evicting an anchor during a sliced digest leaves the side request untouched", async () => {
    const replay = new V2GenerateReplay({
        maxSessions: 16,
        sessionMaxBytes: 4 * 1024 * 1024,
        totalMaxBytes: 4 * 1024 * 1024,
        maxRecordBytes: 1_200_000,
    });
    capture(replay, sized("old", 500_000));
    const side = sideQuestion("old", 500_000);
    const unchanged = JSON.stringify(side);
    const hashing = replay.apply(side);
    capture(replay, sized("new", 500_000));
    expect(replay.stats().sessions.map(({ sessionId }) => sessionId)).toEqual(["new"]);
    expect(await hashing).toBe(false);
    expect(JSON.stringify(side)).toBe(unchanged);
    replay.dispose();
});

test("generate replay keeps the summed byte estimate under its total cap", () => {
    const probe = new V2GenerateReplay();
    capture(probe, sized("probe", 20_000));
    const one = probe.stats().totalBytes;
    // The estimator charges each of the 20,000 ASCII characters at two bytes.
    expect(one).toBeGreaterThan(40_000);
    expect(one).toBeLessThan(42_000);
    const totalMaxBytes = Math.floor(one * 2.5);
    const replay = new V2GenerateReplay({
        maxSessions: 16,
        sessionMaxBytes: totalMaxBytes,
        totalMaxBytes,
    });
    for (let index = 0; index < 12; index++) {
        capture(replay, sized(`s${index}`, 20_000));
        const stats = replay.stats();
        expect(stats.totalBytes).toBeLessThanOrEqual(totalMaxBytes);
        expect(stats.totalBytes).toBe(stats.sessions.reduce((sum, entry) => sum + entry.bytes, 0));
    }
    expect(replay.stats().sessions.map((entry) => entry.sessionId)).toEqual(["s10", "s11"]);
    // Recapturing a kept session replaces its charge rather than adding to it.
    const kept = replay.stats().totalBytes;
    capture(replay, sized("s11", 20_000));
    expect(replay.stats().totalBytes).toBe(kept);
    replay.forget("s10");
    replay.forget("s11");
    expect(replay.stats()).toEqual({ totalBytes: 0, sessions: [] });
});

test("generate replay after eviction leaves the host request as built, then replays the next capture exactly", async () => {
    const replay = new V2GenerateReplay({
        maxSessions: 1,
        sessionMaxBytes: 1024 * 1024,
        totalMaxBytes: 1024 * 1024,
    });
    capture(replay, sized("a", 100, "first served"));
    capture(replay, sized("b", 100));
    // Evicted: the host's own request goes out unchanged, as after a restart.
    const cold = sideQuestion("a");
    const raw = JSON.stringify(cold);
    expect(await replay.apply(cold)).toBe(false);
    expect(JSON.stringify(cold)).toBe(raw);
    // The session's next main request captures again; a replay then serves that
    // request's bytes, never the evicted one's.
    const served = sized("a", 100, "second served");
    capture(replay, served);
    const warm = sideQuestion("a");
    expect(await replay.apply(warm)).toBe(true);
    expect(JSON.stringify(warm.messages)).toBe(
        JSON.stringify([...served.messages, ...sideQuestion("a").messages.slice(2)]),
    );
    expect(JSON.stringify(warm.system)).toBe(JSON.stringify(served.system));
    expect(JSON.stringify(warm)).not.toContain("first served");
});

test("generate replay drops a session's older request when its new request is over the per-session cap", async () => {
    const replay = new V2GenerateReplay({
        maxSessions: 16,
        sessionMaxBytes: 10_000,
        totalMaxBytes: 1024 * 1024,
    });
    capture(replay, sized("s", 100, "older served"));
    expect(replay.stats().sessions).toHaveLength(1);
    capture(replay, sized("s", 10_000, "too large"));
    expect(replay.stats()).toEqual({ totalBytes: 0, sessions: [] });
    const input = sideQuestion("s");
    const before = JSON.stringify(input);
    expect(await replay.apply(input)).toBe(false);
    expect(JSON.stringify(input)).toBe(before);
});

test("generate replay hands back host class instances by reference, as the host requires", async () => {
    class Asset {
        constructor(readonly bytes: Uint8Array) {}

        toJSON() {
            return "asset metadata only";
        }
    }
    const asset = new Asset(new Uint8Array(4096));
    const replay = new V2GenerateReplay();
    const served = sized("s", 10);
    served.messages[0]!.content.push({ type: "media", media: asset });
    replay.capture(served, generateReplayAnchor(served.messages));
    expect(replay.stats().totalBytes).toBeGreaterThan(4096);
    const input = structuredClone(served);
    input.messages.push({ role: "user", content: [{ type: "text", text: "btw" }] });
    expect(input.messages[0]!.content[1]!.media).not.toBeInstanceOf(Asset);
    expect(await replay.apply(input)).toBe(true);
    expect(input.messages[0]!.content[1]!.media).toBe(asset);
    expect(input.messages[0]).not.toBe(served.messages[0]);
});

test("generate history digest distinguishes value shapes and hashes only the bytes of a view", async () => {
    const digest = (value: unknown) => {
        const raw = sized("s", 10);
        raw.messages[0]!.content.push({ type: "media", media: value });
        return generateReplayAnchor(raw.messages)?.prefixDigest;
    };
    const sliced = new Uint8Array([1, 6, 8, 3]).subarray(1, 3);
    expect(await digest(sliced)).toBe(await digest(new Uint8Array([6, 8])));
    for (const [left, right] of [
        [sliced, new Uint8Array([6, 9])],
        [sliced, new Uint8Array([6, 8]).buffer],
        [sliced, new Uint16Array(new Uint8Array([6, 8]).buffer)],
        [new Uint8Array([6, 8]).buffer, new Uint8Array([6, 9]).buffer],
        [
            ["ab", "c"],
            ["a", "bc"],
        ],
        [["a"], { 0: "a" }],
        ["1", 1],
        [null, false],
        ["\ud800", "\ud801"],
        [["asb"], ["a", "b"]],
        [
            [new Uint8Array([1]).buffer, new Uint8Array([2]).buffer],
            [new Uint8Array([1, 0x62, 0, 2]).buffer],
        ],
        [0, -0],
        // An empty slot is not the same as undefined.
        [Object.assign(new Array(2), { 1: 1 }), [undefined, 1]],
        // Longer than one piece of the hash: the difference is in the last one.
        [`${"a".repeat(40_000)}x`, `${"a".repeat(40_000)}y`],
        [longBinary(1), longBinary(2)],
    ]) {
        expect(await digest(left)).not.toBe(await digest(right));
    }
});

function longBinary(last: number): Uint8Array {
    const bytes = new Uint8Array(40_000);
    bytes[bytes.length - 1] = last;
    return bytes;
}

test("bytes that change after the main turn do not change what was recorded", async () => {
    const replay = new V2GenerateReplay();
    const raw = draft();
    const bytes = new Uint8Array([1, 2]);
    raw.messages[0]!.content.push({ type: "media", media: bytes });
    const side = structuredClone(raw);
    side.messages.push({ role: "user", content: [{ type: "text", text: "btw" }] });
    replay.capture(structuredClone(raw), generateReplayAnchor(raw.messages));
    bytes[0] = 9;
    expect(await replay.apply(side)).toBe(true);
});

test("hashing a long history lets other work of the process run in between", async () => {
    const replay = new V2GenerateReplay();
    capture(replay, sized("long", 1_000_000));
    let ran = false;
    setTimeout(() => {
        ran = true;
    }, 0);
    expect(await replay.apply(sideQuestion("long", 1_000_000))).toBe(true);
    expect(ran).toBe(true);
});

test("an edit while the side question's own history is hashed leaves the request as the host built it", async () => {
    const replay = new V2GenerateReplay();
    capture(replay, sized("s", 1_000_000));
    // The first question hashes the saved history, so the second waits only for its own.
    expect(await replay.apply(sideQuestion("s", 1_000_000))).toBe(true);
    const side = sideQuestion("s", 1_000_000);
    const unchanged = JSON.stringify(side);
    const hashing = replay.apply(side);
    setTimeout(() => replay.forget("s"), 0);
    expect(await hashing).toBe(false);
    expect(JSON.stringify(side)).toBe(unchanged);
});

test("a hashed record no longer counts against the record limit", async () => {
    const replay = new V2GenerateReplay({
        maxSessions: 16,
        sessionMaxBytes: 1024 * 1024,
        totalMaxBytes: 1024 * 1024,
        maxRecordBytes: 30_000,
    });
    const kept = () => replay.stats().sessions.map(({ sessionId }) => sessionId);
    capture(replay, sized("asked", 9_000));
    expect(await replay.apply(sideQuestion("asked", 9_000))).toBe(true);
    capture(replay, sized("second", 9_000));
    expect(kept()).toEqual(["asked", "second"]);
    capture(replay, sized("third", 9_000));
    expect(kept()).toEqual(["asked", "third"]);
    replay.dispose();
});

test("a disposed replay keeps nothing and takes nothing more", async () => {
    const replay = new V2GenerateReplay();
    capture(replay, sized("before", 100));
    replay.dispose();
    expect(replay.stats()).toEqual({ totalBytes: 0, sessions: [] });
    capture(replay, sized("after", 100));
    expect(replay.stats()).toEqual({ totalBytes: 0, sessions: [] });
    expect(await replay.apply(sideQuestion("after"))).toBe(false);
});

test("two instances with the same limits share one record limit", () => {
    const limits = {
        maxSessions: 16,
        sessionMaxBytes: 1024 * 1024,
        totalMaxBytes: 1024 * 1024,
        maxRecordBytes: 30_000,
    };
    const first = new V2GenerateReplay(limits);
    const second = new V2GenerateReplay(limits);
    capture(first, sized("one", 9_000));
    capture(second, sized("two", 9_000));
    expect(first.stats().sessions).toEqual([]);
    expect(second.stats().sessions).toHaveLength(1);
    first.dispose();
    second.dispose();
});
