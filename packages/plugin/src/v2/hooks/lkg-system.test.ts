import { expect, test } from "bun:test";
import { Message } from "@opencode/ai/schema/messages";
import type { LkgSlot } from "../../hooks/magic-context/lkg-slot";
import { V2LkgSystemReplay } from "./lkg-system";
import type { V2Message } from "./types";

const slot = (): LkgSlot => ({
    jsonPrefix: "[]",
    inputIdSeq: [],
    inputContentDigests: [],
    lastInputMessageId: "u",
    modelKey: "p/m",
    providerKey: "p",
    capturedAt: 1,
});

const checkpoint = (summary: string): V2Message => ({
    id: "cut",
    role: "user",
    content: [{ type: "text", text: `<summary>\n${summary}\n</summary>` }],
});

test("LKG system replay restores detached served bytes only for the same input and slot", () => {
    const replay = new V2LkgSystemReplay();
    const captured = slot();
    const system = [{ type: "text", text: "host" }];
    const input = { system, checkpoint: null };
    const served = [{ type: "text", text: "host + managed guidance" }];
    replay.capture("session", captured, input, served, null);
    served[0].text = "mutated later";
    const target = structuredClone(system);
    expect(replay.restore("session", captured, input, target)).toEqual({ head: null });
    expect(target).toEqual([{ type: "text", text: "host + managed guidance" }]);
    target[0].text = "consumer edit";
    expect(replay.restore("session", captured, input, target)).toBeDefined();
    expect(target[0].text).toBe("host + managed guidance");
    expect(
        replay.restore(
            "session",
            captured,
            { system: [{ type: "text", text: "different host system" }], checkpoint: null },
            target,
        ),
    ).toBeUndefined();
    expect(replay.restore("session", structuredClone(captured), input, target)).toBeDefined();
    expect(replay.restore("session", { ...slot(), capturedAt: 2 }, input, target)).toBeUndefined();
    // Only the saved text differs, even at the same length.
    expect(
        replay.restore("session", { ...slot(), jsonPrefix: "{}" }, input, target),
    ).toBeUndefined();
    expect(new V2LkgSystemReplay().restore("session", captured, input, target)).toBeUndefined();
    expect(replay.restore("session", undefined, input, target)).toBeUndefined();
});

test("LKG system replay pairs the checkpoint head with the checkpoint the host sent", () => {
    const replay = new V2LkgSystemReplay();
    const captured = slot();
    const system = [{ type: "text", text: "host" }];
    const head = { checkpoint: checkpoint("submitted"), submitted: "submitted" };
    replay.capture(
        "session",
        captured,
        { system, checkpoint: checkpoint("host summary") },
        system,
        head,
    );
    // The saved head is detached from the caller's object.
    head.checkpoint.content[0]!.text = "mutated later";
    const target: typeof system = [];
    const restored = replay.restore(
        "session",
        captured,
        { system, checkpoint: checkpoint("host summary") },
        target,
    );
    expect(restored?.head?.checkpoint).toEqual(checkpoint("submitted"));
    expect(restored?.head?.submitted).toBe("submitted");
    // A re-rendered checkpoint, a vanished one, or a new one is a different input.
    for (const other of [checkpoint("re-rendered"), null])
        expect(
            replay.restore("session", captured, { system, checkpoint: other }, target),
        ).toBeUndefined();
    replay.capture("session", captured, { system, checkpoint: null }, system, null);
    expect(
        replay.restore("session", captured, { system, checkpoint: checkpoint("new") }, target),
    ).toBeUndefined();
});

test("LKG system replay shares identical served systems across sessions", () => {
    const replay = new V2LkgSystemReplay({
        maxEntries: 1000,
        totalMaxBytes: 8 * 1024 * 1024,
    });
    const captured = slot();
    const system = [{ type: "text", text: "host" }];
    const served = [{ type: "text", text: "A".repeat(64 * 1024) }];
    for (let index = 0; index < 64; index++) {
        replay.capture(`s${index}`, captured, { system, checkpoint: null }, served, null);
    }
    const stats = replay.stats();
    expect(stats.entries).toBe(64);
    expect(stats.servedEntries).toBe(1);
    // One shared copy plus small entry overhead, not 64 copies.
    expect(stats.totalBytes).toBeLessThan(1024 * 1024);
    const target: typeof system = [];
    expect(replay.restore("s0", captured, { system, checkpoint: null }, target)).toEqual({
        head: null,
    });
    expect(target).toEqual(served);
});

test("LKG system replay keeps its byte estimate under the total cap and evicts LRU", () => {
    const captured = slot();
    const system = [{ type: "text", text: "host" }];
    const served = (label: string) => [{ type: "text", text: label.repeat(10_000) }];
    const probe = new V2LkgSystemReplay({ maxEntries: 16, totalMaxBytes: 1024 * 1024 });
    probe.capture("probe", captured, { system, checkpoint: null }, served("p"), null);
    const one = probe.stats().totalBytes;
    const totalMaxBytes = Math.floor(one * 2.5);
    const replay = new V2LkgSystemReplay({ maxEntries: 16, totalMaxBytes });
    for (const id of ["a", "b", "c"]) {
        replay.capture(id, captured, { system, checkpoint: null }, served(id), null);
        expect(replay.stats().totalBytes).toBeLessThanOrEqual(totalMaxBytes);
    }
    expect(replay.stats().sessions.map((entry) => entry.sessionId)).toEqual(["b", "c"]);
    const target: typeof system = [];
    expect(replay.restore("b", captured, { system, checkpoint: null }, target)).toBeDefined();
    replay.capture("d", captured, { system, checkpoint: null }, served("d"), null);
    expect(replay.stats().sessions.map((entry) => entry.sessionId)).toEqual(["b", "d"]);
    expect(replay.restore("c", captured, { system, checkpoint: null }, target)).toBeUndefined();
    expect(replay.restore("b", captured, { system, checkpoint: null }, target)).toBeDefined();
    expect(replay.restore("d", captured, { system, checkpoint: null }, target)).toBeDefined();
});

test("LKG system replay forget releases session and shared served bytes", () => {
    const replay = new V2LkgSystemReplay();
    const captured = slot();
    const system = [{ type: "text", text: "host" }];
    const served = [{ type: "text", text: "served" }];
    replay.capture("a", captured, { system, checkpoint: null }, served, null);
    replay.capture("b", captured, { system, checkpoint: null }, served, null);
    expect(replay.stats()).toMatchObject({ entries: 2, servedEntries: 1 });
    replay.forget("a");
    expect(replay.stats()).toMatchObject({ entries: 1, servedEntries: 1 });
    expect(replay.restore("a", captured, { system, checkpoint: null }, [])).toBeUndefined();
    replay.forget("b");
    expect(replay.stats()).toEqual({
        entries: 0,
        servedEntries: 0,
        totalBytes: 0,
        sessions: [],
    });
});

test("LKG system replay skips a capture that cannot fit the byte budget", () => {
    const replay = new V2LkgSystemReplay({ maxEntries: 10, totalMaxBytes: 1024 });
    const captured = slot();
    const big = [{ type: "text", text: "x".repeat(10_000) }];
    replay.capture("a", captured, { system: big, checkpoint: null }, big, null);
    expect(replay.stats().entries).toBe(0);
    expect(replay.restore("a", captured, { system: big, checkpoint: null }, [])).toBeUndefined();
});

test("LKG system replay rejects an oversized shared capture without evicting valid entries", () => {
    const captured = slot();
    const system = [{ type: "text", text: "host" }];
    const served = [{ type: "text", text: "shared served" }];
    const head = { checkpoint: checkpoint("head"), submitted: "head" };
    const probe = new V2LkgSystemReplay({ maxEntries: 16, totalMaxBytes: 1024 * 1024 });
    probe.capture("probe", captured, { system, checkpoint: null }, served, head);
    const totalMaxBytes = probe.stats().totalBytes - 1;
    const replay = new V2LkgSystemReplay({ maxEntries: 16, totalMaxBytes });
    replay.capture("a", captured, { system, checkpoint: null }, served, null);
    expect(replay.stats().entries).toBe(1);
    replay.capture("b", captured, { system, checkpoint: null }, served, head);
    expect(replay.stats().entries).toBe(1);
    expect(replay.restore("a", captured, { system, checkpoint: null }, [])).toBeDefined();
    expect(replay.restore("b", captured, { system, checkpoint: null }, [])).toBeUndefined();
});

test("LKG system replay does not refresh LRU on a failed restore", () => {
    const captured = slot();
    const system = [{ type: "text", text: "host" }];
    const served = (label: string) => [{ type: "text", text: label.repeat(10_000) }];
    const probe = new V2LkgSystemReplay({ maxEntries: 16, totalMaxBytes: 1024 * 1024 });
    probe.capture("probe", captured, { system, checkpoint: null }, served("p"), null);
    const totalMaxBytes = Math.floor(probe.stats().totalBytes * 2.5);
    const replay = new V2LkgSystemReplay({ maxEntries: 16, totalMaxBytes });
    replay.capture("a", captured, { system, checkpoint: null }, served("a"), null);
    replay.capture("b", captured, { system, checkpoint: null }, served("b"), null);
    expect(replay.stats().sessions.map((entry) => entry.sessionId)).toEqual(["a", "b"]);
    expect(
        replay.restore("a", { ...captured, capturedAt: 2 }, { system, checkpoint: null }, []),
    ).toBeUndefined();
    replay.capture("c", captured, { system, checkpoint: null }, served("c"), null);
    expect(replay.stats().sessions.map((entry) => entry.sessionId)).toEqual(["b", "c"]);
});

test("LKG system replay evicts by maxEntries and keeps shared served bytes until last ref", () => {
    const captured = slot();
    const system = [{ type: "text", text: "host" }];
    const served = [{ type: "text", text: "shared" }];
    const replay = new V2LkgSystemReplay({ maxEntries: 2, totalMaxBytes: 1024 * 1024 });
    replay.capture("a", captured, { system, checkpoint: null }, served, null);
    replay.capture("b", captured, { system, checkpoint: null }, served, null);
    expect(replay.stats()).toMatchObject({ entries: 2, servedEntries: 1 });
    replay.capture("c", captured, { system, checkpoint: null }, served, null);
    expect(replay.stats()).toMatchObject({ entries: 2, servedEntries: 1 });
    expect(replay.restore("a", captured, { system, checkpoint: null }, [])).toBeUndefined();
    expect(replay.restore("b", captured, { system, checkpoint: null }, [])).toBeDefined();
    replay.forget("b");
    replay.forget("c");
    expect(replay.stats()).toEqual({
        entries: 0,
        servedEntries: 0,
        totalBytes: 0,
        sessions: [],
    });
});

test("LKG system replay refuses an oversized capture without leaking served bytes", () => {
    const captured = slot();
    const system = [{ type: "text", text: "host" }];
    const small = [{ type: "text", text: "small" }];
    const big = [{ type: "text", text: "x".repeat(10_000) }];
    const replay = new V2LkgSystemReplay({ maxEntries: 10, totalMaxBytes: 1024 });
    replay.capture("a", captured, { system, checkpoint: null }, small, null);
    expect(replay.stats().entries).toBe(1);
    replay.capture("a", captured, { system, checkpoint: null }, big, null);
    expect(replay.stats()).toEqual({
        entries: 0,
        servedEntries: 0,
        totalBytes: 0,
        sessions: [],
    });
    expect(replay.restore("a", captured, { system, checkpoint: null }, [])).toBeUndefined();
});

test("LKG system replay distinguishes distinct host instances with equal JSON", () => {
    class HostAsset {
        constructor(readonly id: string) {}
        toJSON() {
            return { id: this.id };
        }
    }
    const captured = slot();
    const system = [{ type: "text", text: "host" }];
    const first = new HostAsset("same");
    const second = new HostAsset("same");
    const replay = new V2LkgSystemReplay();
    replay.capture(
        "a",
        captured,
        { system, checkpoint: null },
        [{ type: "text", text: "served" }, first] as never,
        null,
    );
    replay.capture(
        "b",
        captured,
        { system, checkpoint: null },
        [{ type: "text", text: "served" }, second] as never,
        null,
    );
    expect(replay.stats().servedEntries).toBe(2);
    const targetA: unknown[] = [];
    const targetB: unknown[] = [];
    expect(
        replay.restore("a", captured, { system, checkpoint: null }, targetA as never),
    ).toBeDefined();
    expect(
        replay.restore("b", captured, { system, checkpoint: null }, targetB as never),
    ).toBeDefined();
    expect(targetA[1]).toBe(first);
    expect(targetB[1]).toBe(second);
});

test("LKG system replay does not share served systems containing host instances", () => {
    class HostAsset {
        constructor(readonly id: string) {}
    }
    const captured = slot();
    const system = [{ type: "text", text: "host" }];
    const asset = new HostAsset("same");
    const served = [{ type: "text", text: "served" }, asset] as never;
    const replay = new V2LkgSystemReplay();
    replay.capture("a", captured, { system, checkpoint: null }, served, null);
    replay.capture("b", captured, { system, checkpoint: null }, served, null);
    expect(replay.stats().servedEntries).toBe(2);
    const targetA: unknown[] = [];
    const targetB: unknown[] = [];
    replay.restore("a", captured, { system, checkpoint: null }, targetA as never);
    replay.restore("b", captured, { system, checkpoint: null }, targetB as never);
    expect(targetA[1]).toBe(asset);
    expect(targetB[1]).toBe(asset);
});

test("LKG system replay preserves host instances in the checkpoint head", () => {
    class HostAsset {
        constructor(readonly id: string) {}
    }
    const captured = slot();
    const system = [{ type: "text", text: "host" }];
    const asset = new HostAsset("head");
    const head = {
        checkpoint: {
            id: "cut",
            role: "user",
            content: [{ type: "text", text: "summary" }, asset],
        } as never,
        submitted: "submitted",
    };
    const replay = new V2LkgSystemReplay();
    replay.capture("a", captured, { system, checkpoint: null }, system, head);
    const restored = replay.restore("a", captured, { system, checkpoint: null }, []);
    expect((restored?.head?.checkpoint.content as unknown[])[1]).toBe(asset);
});

test("LKG system replay accepts a checkpoint rebuilt by the host on every request", () => {
    const replay = new V2LkgSystemReplay();
    const captured = slot();
    const system = [{ type: "text", text: "host" }];
    const summary = "<summary>\ncompacted\n</summary>";
    const hostCheckpoint = (text = summary) =>
        Message.make({
            id: "cut",
            role: "user",
            content: [{ type: "text", text }],
        }) as unknown as V2Message;
    const first = hostCheckpoint();
    replay.capture("session", captured, { system, checkpoint: first }, system, {
        checkpoint: first,
        submitted: summary,
    });
    const target: typeof system = [];
    const fresh = hostCheckpoint();
    expect(fresh).not.toBe(first);
    const restored = replay.restore("session", captured, { system, checkpoint: fresh }, target);
    expect(restored).toBeDefined();
    expect(target).toEqual(system);
    expect(restored?.head?.submitted).toBe(summary);
    expect(JSON.stringify(restored?.head?.checkpoint)).toBe(JSON.stringify(hostCheckpoint()));
    const other = hostCheckpoint("other");
    expect(
        replay.restore("session", captured, { system, checkpoint: other }, target),
    ).toBeUndefined();
});

test("LKG system replay keeps distinct unpaired surrogates apart in input and served text", () => {
    const replay = new V2LkgSystemReplay();
    const captured = slot();
    const input = (text: string) => ({ system: [{ type: "text", text }], checkpoint: null });
    const served = (text: string) => [{ type: "text", text: `served:${text}` }];
    const a = "x\ud83d";
    const b = "x\ud83c";
    replay.capture("a", captured, input(a), served(a), null);
    replay.capture("b", captured, input(b), served(b), null);
    expect(replay.stats().servedEntries).toBe(2);
    const target: Array<Record<string, unknown>> = [];
    expect(replay.restore("a", captured, input(a), target)).toBeDefined();
    expect(target).toEqual(served(a));
    expect(replay.restore("b", captured, input(b), target)).toBeDefined();
    expect(target).toEqual(served(b));
    expect(replay.restore("a", captured, input(b), target)).toBeUndefined();
    expect(target).toEqual(served(b));
});

test("LKG system replay defaults to a 32 MiB total cap", () => {
    const captured = slot();
    const system = [{ type: "text", text: "host" }];
    const served = (length: number) => [{ type: "text", text: "A".repeat(length) }];
    const probe = new V2LkgSystemReplay();
    probe.capture("probe", captured, { system, checkpoint: null }, served(16), null);
    // Derive the fixed entry/part allowance so the test pins the default cap
    // rather than the estimator's constants.
    const overhead = probe.stats().totalBytes - 2 * 16;
    const cap = 32 * 1024 * 1024;
    const maxText = (cap - overhead) / 2;
    expect(Number.isInteger(maxText)).toBe(true);
    const atCap = new V2LkgSystemReplay();
    atCap.capture("a", captured, { system, checkpoint: null }, served(maxText), null);
    expect(atCap.stats().entries).toBe(1);
    expect(atCap.stats().totalBytes).toBe(cap);
    const overCap = new V2LkgSystemReplay();
    overCap.capture("a", captured, { system, checkpoint: null }, served(maxText + 1), null);
    expect(overCap.stats().entries).toBe(0);
    expect(overCap.restore("a", captured, { system, checkpoint: null }, [])).toBeUndefined();
});

test("LKG system replay refuses a single oversized served prompt without evicting other sessions", () => {
    const captured = slot();
    const system = [{ type: "text", text: "host" }];
    const small = [{ type: "text", text: "small" }];
    const huge = [{ type: "text", text: "x".repeat(1024) }];
    const replay = new V2LkgSystemReplay({ maxEntries: 10, totalMaxBytes: 2048 });
    replay.capture("keep", captured, { system, checkpoint: null }, small, null);
    replay.capture("too-big", captured, { system, checkpoint: null }, huge, null);
    expect(replay.stats().entries).toBe(1);
    expect(replay.stats().sessions.map((entry) => entry.sessionId)).toEqual(["keep"]);
    expect(replay.restore("keep", captured, { system, checkpoint: null }, [])).toBeDefined();
    expect(replay.restore("too-big", captured, { system, checkpoint: null }, [])).toBeUndefined();
});

test("LKG system replay returns an isolated copy of the checkpoint head", () => {
    const captured = slot();
    const system = [{ type: "text", text: "host" }];
    const head = { checkpoint: checkpoint("submitted"), submitted: "submitted" };
    const replay = new V2LkgSystemReplay();
    replay.capture("a", captured, { system, checkpoint: null }, system, head);
    const first = replay.restore("a", captured, { system, checkpoint: null }, []);
    expect(first?.head).toBeDefined();
    const returned = first!.head!;
    returned.submitted = "edited";
    returned.checkpoint.id = "edited";
    returned.checkpoint.content[0]!.text = "edited";
    const second = replay.restore("a", captured, { system, checkpoint: null }, []);
    expect(second?.head?.submitted).toBe("submitted");
    expect(second?.head?.checkpoint).toEqual(checkpoint("submitted"));
    expect(second?.head).not.toBe(returned);
    expect(second?.head?.checkpoint).not.toBe(returned.checkpoint);
});

test("LKG system replay frees the entry when the message slot is gone", () => {
    const captured = slot();
    const input = { system: [{ type: "text", text: "host" }], checkpoint: null };
    const replay = new V2LkgSystemReplay();
    replay.capture("a", captured, input, [{ type: "text", text: "served" }], null);
    expect(replay.restore("a", undefined, input, [])).toBeUndefined();
    expect(replay.stats()).toEqual({
        entries: 0,
        servedEntries: 0,
        totalBytes: 0,
        sessions: [],
    });
});

test("LKG system replay keeps 1,000 chats by default", () => {
    const captured = slot();
    const input = { system: [{ type: "text", text: "host" }], checkpoint: null };
    const served = [{ type: "text", text: "served" }];
    const replay = new V2LkgSystemReplay();
    for (let index = 0; index < 1000; index++)
        replay.capture(`s${index}`, captured, input, served, null);
    expect(replay.stats().entries).toBe(1000);
    replay.capture("one more", captured, input, served, null);
    expect(replay.stats().entries).toBe(1000);
    expect(replay.restore("s0", captured, input, [])).toBeUndefined();
    expect(replay.restore("s1", captured, input, [])).toBeDefined();
});
