import { afterEach, expect, spyOn, test } from "bun:test";
import { linkSync, renameSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { runMigrations } from "../../features/magic-context/migrations";
import { initializeDatabase } from "../../features/magic-context/storage-db";
import { Database } from "../../shared/sqlite";
import { cleanupTestTempDir, createTestTempDirFromPath } from "../../shared/test-temp-dir";
import { HEAD_IDS } from "../hooks/payload";
import type { SessionContext, V2Message } from "../hooks/types";
import { V2StoreReader, V2StoreReaderPool } from "../store-reader";
import { nativeFoldCache } from "./memory-cache";
import { NativeFoldReplay } from "./native-replay";
import { encodeAdmissionV3, floorFor } from "./native-replay-v3";
import { foldDigest } from "./owner";

const capturedKey = "native-fold-state/v3/s";
const admissionKey = "native-fold/v3/s";
const summary = "already served baseline";
const effort: V2Message = {
    role: "system",
    content: [{ type: "effort", effort: "low", previous: "high" }],
};
const user = (id: string, text: string): V2Message => ({
    id,
    role: "user",
    content: [{ type: "text", text }],
    metadata: {},
});
const request = (messages: V2Message[]): SessionContext => ({
    sessionID: "s",
    model: { providerID: "p", id: "m" },
    agent: "build",
    system: [],
    tools: {},
    options: {},
    messages,
});
const rootCleanup: (() => void)[] = [];
afterEach(() => {
    for (const cleanup of rootCleanup.splice(0).reverse()) cleanup();
});

function put(db: Database, id: string, seq: number, type: string, data: unknown): void {
    db.prepare("INSERT OR REPLACE INTO session_message VALUES (?, 's', ?, ?, 100, 100, ?)").run(
        id,
        type,
        seq,
        JSON.stringify(data),
    );
}

function fixture() {
    const root = createTestTempDirFromPath(join(tmpdir(), "mc-capture-source-"));
    rootCleanup.push(() => cleanupTestTempDir(root));
    const makeHost = (path: string, text: string) => {
        const db = new Database(path);
        rootCleanup.push(() => db.close());
        db.exec(`CREATE TABLE session_message (
            id TEXT PRIMARY KEY, session_id TEXT, type TEXT, seq INTEGER,
            time_created INTEGER, time_updated INTEGER, data TEXT
        )`);
        put(db, "u1", 1, "user", { text: "first user" });
        put(db, "u2", 2, "user", { text });
        return db;
    };
    const path = join(root, "store.db");
    const a = makeHost(path, "A text");
    const replace = () => {
        const replacementPath = join(root, "replacement.db");
        const b = makeHost(replacementPath, "B text");
        put(b, "u3", 3, "user", { text: "B tail" });
        rootCleanup.pop();
        b.close();
        renameSync(replacementPath, path);
        const writer = new Database(path);
        rootCleanup.push(() => writer.close());
        return writer;
    };
    const db = new Database(":memory:");
    rootCleanup.push(() => db.close());
    initializeDatabase(db);
    runMigrations(db);
    const pool = new V2StoreReaderPool();
    rootCleanup.push(() => pool.close());
    const open = () => pool.open(path);
    const kv = new Map<string, unknown>();
    const store = {
        get: async (key: string) => kv.get(key),
        set: async (key: string, value: unknown) => {
            kv.set(key, structuredClone(value));
        },
        remove: async (key: string) => {
            kv.delete(key);
        },
    };
    const logs: string[] = [];
    const owner = (beforeOpen?: () => void) =>
        new NativeFoldReplay(
            nativeFoldCache(db),
            () => {
                beforeOpen?.();
                return open();
            },
            store,
            { protocol: 3, log: (_s, line) => logs.push(line) },
        );
    const raw = [user("u1", "first user"), user("u2", "A text")];
    const served = request([user(HEAD_IDS[0], summary), ...raw, effort]);
    const supply = async (owner: NativeFoldReplay, writer: Database) => {
        put(writer, "cut", 4, "compaction", { status: "running" });
        const reader = open();
        try {
            return await owner.supply({ draft: served, reader, summary });
        } finally {
            reader.close();
        }
    };
    const complete = (writer: Database) =>
        put(writer, "cut", 4, "compaction", { status: "completed", summary });
    // The context pass hands capture the identity of the reader it built the
    // draft from. By default that is the file at the path when capture starts.
    const currentIdentity = () => {
        const reader = open();
        try {
            return reader.hostIdentity();
        } finally {
            reader.close();
        }
    };
    const capture = (owner: NativeFoldReplay, draftIdentity = currentIdentity()) =>
        owner.capture(served, raw, draftIdentity);
    return {
        root,
        path,
        a,
        replace,
        open,
        owner,
        kv,
        logs,
        served,
        capture,
        currentIdentity,
        supply,
        complete,
    };
}

test("replacement at the capture's second lease leaves no mixed capture for a fresh owner", async () => {
    const f = fixture();
    let b!: Database;
    let opens = 0;
    const replay = f.owner(() => {
        if (++opens === 2) b = f.replace();
    });
    const before = JSON.stringify(f.served);
    await f.capture(replay);
    expect(opens).toBe(2);
    expect(JSON.stringify(f.served)).toBe(before);
    const reader = f.open();
    try {
        expect(reader.messageById("s", "u2")?.data.text).toBe("B text");
        const cold = f.owner();
        const canFold = await cold.canFold("s", reader);
        const supplied = await f.supply(cold, b);
        f.complete(b);
        const cut = reader.latestCompaction("s")!;
        const admits = await cold.admits("s", cut, reader);
        const restored = admits
            ? await cold.restore("s", cut, "p/m", f.currentIdentity())
            : undefined;
        // Run the complete cold path before checking results: an unsafe capture
        // can restore B's text while replaying A's high-to-low reasoning effort change.
        expect({ canFold, supplied, admits, restored }).toEqual({
            canFold: false,
            supplied: false,
            admits: false,
            restored: undefined,
        });
        expect(f.kv.has(capturedKey)).toBe(false);
        expect(replay.storage.tail("s")).toBeUndefined();
        expect(replay.storage.rows("s", -1, 10)).toEqual([]);
        expect(f.logs.filter((line) => line.includes("capture skipped"))).toHaveLength(1);
    } finally {
        reader.close();
    }
});

test("same-file capture preserves saved, cache and admitted replay bytes", async () => {
    const f = fixture();
    const replay = f.owner();
    const before = JSON.stringify(f.served);
    await f.capture(replay);
    expect(JSON.stringify(f.served)).toBe(before);
    const tail = replay.storage.tail("s");
    const rows = replay.storage.rows("s", -1, 10);
    expect(await f.supply(replay, f.a)).toBe(true);
    f.complete(f.a);
    const reader = f.open();
    try {
        const cut = reader.latestCompaction("s")!;
        const cold = f.owner();
        expect(await cold.admits("s", cut, reader)).toBe(true);
        const restored = await cold.restore("s", cut, "p/m", f.currentIdentity());
        expect(f.logs).toEqual([]);
        const sourceDigest = foldDigest(reader.hostIdentity());
        const stableBytes = (key: string) => {
            const envelope = f.kv.get(key) as { payload: string; digest: string };
            expect(envelope.digest).toBe(foldDigest(envelope.payload));
            expect(envelope.payload).toContain(`"sourceDigest":"${sourceDigest}"`);
            return envelope.payload.replace(sourceDigest, "<source>");
        };
        // Compare exact serialized bytes, including JSON field order. Only the
        // per-file digest varies; verify it before substituting a placeholder.
        expect(foldDigest(stableBytes(capturedKey))).toBe(
            "9a699580f1a23e9a14747a57de6fc8e3b12236b5f9c277a6ed2c7ab74bdbe7d2",
        );
        expect(foldDigest(stableBytes(admissionKey))).toBe(
            "373ee82f426327204c0228d23073f2dd794226672b4c65086fcf0a4279d934dc",
        );
        // The fixed value is from a version that kept a digest in each row of the cache.
        const digested = rows.map(({ revision, ...row }) => ({
            ...row,
            digest: foldDigest(row.data),
            revision,
        }));
        expect(foldDigest(JSON.stringify({ tail, rows: digested }))).toBe(
            "6a29750c419b40f1ab4f3a54ee7d15c104665634db8984318db037be2885f211",
        );
        expect(foldDigest(before)).toBe(
            "2938e0fd98adeae71c67c07d0d9b571d98cc40b0939dd2da6cfefcb60284a950",
        );
        expect(foldDigest(JSON.stringify(restored))).toBe(
            "ff89ed4b58cd60a7f08ded91d43d5e9b7ccc2f006613dee5c1d0b83e90c769a2",
        );
    } finally {
        reader.close();
    }
});

test("a same-file append between capture leases still advances the saved through", async () => {
    const f = fixture();
    let opens = 0;
    const replay = f.owner(() => {
        if (++opens === 2) put(f.a, "u3", 3, "user", { text: "appended" });
    });
    await f.capture(replay);
    expect(opens).toBe(2);
    const capture = f.kv.get(capturedKey) as { payload: string; digest: string };
    expect(capture.digest).toBe(foldDigest(capture.payload));
    expect(JSON.parse(capture.payload).through).toBe(3);
    expect(JSON.parse(replay.storage.tail("s")!.data).sourceSeq).toBe(2);
    expect(replay.storage.rows("s", -1, 10).map((row) => row.id)).toEqual(["u1", "u2"]);
    expect(f.logs).toEqual([]);
});

test("capture on a replacement leaves the old file's admission unchanged and refused", async () => {
    const f = fixture();
    const original = f.owner();
    await f.capture(original);
    expect(await f.supply(original, f.a)).toBe(true);
    f.complete(f.a);
    const saved = JSON.stringify(f.kv.get(admissionKey));
    const b = f.replace();
    f.complete(b);
    const replacement = f.owner();
    const raw = [user("u3", "B tail")];
    const served = request([user(HEAD_IDS[0], summary), ...raw]);
    for (let pass = 0; pass < 2; pass++)
        await replacement.capture(served, raw, f.currentIdentity(), { id: "u2", summary });
    const reader = f.open();
    try {
        expect(reader.messageById("s", "u2")?.data.text).toBe("B text");
        const capture = f.kv.get(capturedKey) as { payload: string; digest: string };
        expect(JSON.parse(capture.payload)).toMatchObject({
            sourceDigest: foldDigest(reader.hostIdentity()),
            through: 4,
            replay: { floor: { id: "u2", after: 2 }, controls: [] },
        });
        expect(JSON.stringify(f.kv.get(admissionKey))).toBe(saved);
        expect(f.logs.filter((line) => line.includes("admission refresh skipped"))).toHaveLength(1);
        const cold = f.owner();
        const cut = reader.latestCompaction("s")!;
        expect(await cold.admits("s", cut, reader)).toBe(false);
        // The floor comes from B's new capture, not A's earlier durable admission.
        expect(await cold.restore("s", cut, "p/m", f.currentIdentity())).toEqual(raw);
    } finally {
        reader.close();
    }
});

async function coldResult(f: ReturnType<typeof fixture>, writer: Database) {
    const reader = f.open();
    try {
        const cold = f.owner();
        const canFold = await cold.canFold("s", reader);
        const supplied = await f.supply(cold, writer);
        f.complete(writer);
        const cut = reader.latestCompaction("s")!;
        const admits = await cold.admits("s", cut, reader);
        return {
            canFold,
            supplied,
            admits,
            restored: admits && (await cold.restore("s", cut, "p/m", f.currentIdentity())),
        };
    } finally {
        reader.close();
    }
}

for (const observedThenEvicted of [false, true]) {
    test(`replacement before the first capture lease refuses the old draft (${observedThenEvicted ? "observation evicted" : "no observation"})`, async () => {
        const f = fixture();
        let b!: Database;
        let opens = 0;
        const replay = f.owner(() => {
            if (++opens === 1) b = f.replace();
        });
        const pass = f.open();
        const before = JSON.stringify(f.served);
        expect(pass.messageById("s", "u2")?.data.text).toBe("A text");
        // The draft was read from file A. The identity is passed as captured
        // while the pass reader was open, since an evicted owner has no record
        // of what the pass observed.
        const draftIdentity = pass.hostIdentity();
        if (observedThenEvicted) await replay.observeSource("s", pass);
        pass.close();
        if (observedThenEvicted) await replay.storage.forget("s");
        await f.capture(replay, draftIdentity);
        const savedAfterCapture = f.kv.has(capturedKey);
        const tailAfterCapture = replay.storage.tail("s");
        expect(JSON.stringify(f.served)).toBe(before);
        if (observedThenEvicted) {
            const next = f.open();
            try {
                await replay.observeSource("s", next);
            } finally {
                next.close();
            }
        }
        const result = await coldResult(f, b);
        expect(result).toEqual({ canFold: false, supplied: false, admits: false, restored: false });
        expect(opens).toBe(1);
        expect(savedAfterCapture).toBe(false);
        expect(f.kv.has(capturedKey)).toBe(false);
        expect(tailAfterCapture).toBeUndefined();
        expect(replay.storage.rows("s", -1, 10)).toEqual([]);
        expect(f.logs.filter((line) => line.includes("capture skipped"))).toHaveLength(1);
    });
}

test("a second capture open failure keeps the tail, rows, and in-flight fold claim", async () => {
    const f = fixture();
    const failure = new Error("second open failed without a confirmed replacement");
    let opens = 0;
    const replay = f.owner(() => {
        if (++opens === 4) throw failure;
    });
    await f.capture(replay);
    const durableBefore = f.kv.get(capturedKey);
    expect(await replay.storage.claim("s", "pending", "{}", "worker", 0)).toBe(true);
    const admission = replay.storage.admission("s", "pending");
    const rows = replay.storage.rows("s", -1, 10).map(({ id, data }) => ({ id, data }));
    await expect(f.capture(replay)).rejects.toBe(failure);
    expect(replay.storage.tail("s")?.data).toMatch(`"baseline":"${summary}"`);
    expect(replay.storage.rows("s", -1, 10).map(({ id, data }) => ({ id, data }))).toEqual(rows);
    expect(replay.storage.admission("s", "pending")).toEqual(admission);
    expect(await replay.storage.finish("s", "pending", "worker", "completed", 1)).toBe(true);
    expect(f.kv.get(capturedKey)).toBe(durableBefore);
    expect(f.logs).toEqual([]);
});

test("discard preserves the warm observation so the next pass forgets old durable capture", async () => {
    const f = fixture();
    let opens = 0;
    const replay = f.owner(() => {
        if (++opens === 4) f.replace();
    });
    const pass = f.open();
    await replay.observeSource("s", pass);
    pass.close();
    await f.capture(replay);
    const durableA = f.kv.get(capturedKey);
    expect(durableA).toBeDefined();
    await f.capture(replay);
    expect(replay.storage.tail("s")).toBeUndefined();
    expect(f.kv.get(capturedKey)).toBe(durableA);
    const next = f.open();
    try {
        await replay.observeSource("s", next);
    } finally {
        next.close();
    }
    expect(f.kv.has(capturedKey)).toBe(false);
});

test("discard re-reads row stamps even if the original file returns before the next capture", async () => {
    const f = fixture();
    const parked = join(f.root, "parked.db");
    linkSync(f.path, parked);
    let opens = 0;
    const replay = f.owner(() => {
        if (++opens === 2) f.replace();
    });
    await f.capture(replay);
    expect(f.kv.has(capturedKey)).toBe(false);
    renameSync(parked, f.path);
    const stamps = spyOn(V2StoreReader.prototype, "rowStampsThrough");
    try {
        await f.capture(replay);
        expect(stamps).toHaveBeenCalledTimes(1);
        expect(f.kv.has(capturedKey)).toBe(true);
    } finally {
        stamps.mockRestore();
    }
});

test("capture replacement logs once per session until forget", async () => {
    const f = fixture();
    let opens = 0;
    const replay = f.owner(() => {
        if (++opens % 2 === 0) f.replace();
    });
    const logCount = () => f.logs.filter((line) => line.includes("capture skipped")).length;
    await f.capture(replay);
    await f.capture(replay);
    expect(logCount()).toBe(1);
    await replay.forget("s");
    await f.capture(replay);
    expect(logCount()).toBe(2);
});

for (const foreign of [true, false]) {
    test(`covering a checkpoint ${foreign ? "does not capture a foreign admission's replay fields" : "still keeps the local admission's replay fields"}`, async () => {
        const f = fixture();
        f.complete(f.a);
        const readerA = f.open();
        const sourceA = readerA.hostIdentity();
        const floorA = floorFor(readerA.latestCompaction("s")!, "host-checkpoint");
        readerA.close();
        const b = f.replace();
        f.complete(b);
        const reader = f.open();
        try {
            const floor = floorFor(reader.latestCompaction("s")!, "host-checkpoint");
            expect(floorA).toEqual(floor);
            const sourceDigest = foldDigest(reader.hostIdentity());
            const payload = encodeAdmissionV3({
                version: 3,
                proof: {
                    sessionID: "s",
                    admissionID: "cut",
                    sourceDigest: foreign ? foldDigest(sourceA) : sourceDigest,
                    summaryDigest: foldDigest(summary),
                    historyDigest: foldDigest("[]"),
                },
                replay: {
                    floor,
                    controls: [],
                    retiredInstructionThrough: 3,
                    retiredInstructionIDs: ["retired"],
                },
            });
            f.kv.set(admissionKey, { payload, digest: foldDigest(payload) });
            const captured = JSON.stringify({
                version: 3,
                sessionID: "s",
                sourceDigest,
                through: 4,
                replay: { floor, controls: [] },
            });
            f.kv.set(capturedKey, { payload: captured, digest: foldDigest(captured) });
            const cold = f.owner();
            await cold.observeSource("s", reader);
            // B's own saved capture already covers this checkpoint. Marking it
            // covered must not seed the tail with extra replay instructions
            // taken from an admission saved for a different file.
            // This owner never observed A, so nothing forgot A's admission.
            expect((await cold.checkpointForReplay("s", reader))?.row.id).toBe("cut");
            await cold.storage.saveTail("s", JSON.stringify({ model: "p/m", sourceSeq: 4 }), []);
            await cold.checkpointCovered("s", "cut", reader.hostIdentity());
            put(b, "tail", 5, "user", { text: "continued after checkpoint" });
            const native = [user("tail", "continued after checkpoint")];
            const served = request(native);
            const requestBefore = JSON.stringify(served);
            await cold.capture(served, native, reader.hostIdentity());
            expect(JSON.stringify(served)).toBe(requestBefore);
            const saved = (key: string) => f.kv.get(key) as { payload: string; digest: string };
            const recaptured = JSON.parse(saved(capturedKey).payload);
            expect(recaptured).toMatchObject({
                sourceDigest,
                through: 5,
                replay: { floor, controls: [] },
            });
            if (foreign) {
                expect(recaptured.replay.retiredInstructionIDs).toBeUndefined();
                expect(recaptured.replay.retiredInstructionThrough).toBeUndefined();
                expect(recaptured.replay.withoutRecentContext).toBeUndefined();
                expect(saved(admissionKey)).toEqual({ payload, digest: foldDigest(payload) });
            } else {
                expect(recaptured.replay.retiredInstructionIDs).toEqual(["retired"]);
                expect(recaptured.replay.withoutRecentContext).toBe(true);
            }
        } finally {
            reader.close();
        }
    });
}

// A fold or replay on file B must not reuse what an earlier capture of file A
// left in memory: B's text would be served with A's reasoning-effort change.
async function foldOnB(f: ReturnType<typeof fixture>, replay: NativeFoldReplay, b: Database) {
    const before = f.open();
    let canFold: boolean;
    try {
        canFold = await replay.canFold("s", before);
    } finally {
        before.close();
    }
    const supplied = await f.supply(replay, b);
    f.complete(b);
    const reader = f.open();
    try {
        const cut = reader.latestCompaction("s")!;
        const warmAdmits = await replay.admits("s", cut, reader);
        const cold = f.owner();
        const coldAdmits = await cold.admits("s", cut, reader);
        const restored = coldAdmits
            ? await cold.restore("s", cut, "p/m", f.currentIdentity())
            : undefined;
        return { canFold, supplied, warmAdmits, coldAdmits, restored };
    } finally {
        reader.close();
    }
}

test("a skipped first-lease capture drops the earlier capture's memory before a fold on the new file", async () => {
    const f = fixture();
    let replaceOnNextOpen = false;
    let b!: Database;
    const replay = f.owner(() => {
        if (replaceOnNextOpen) {
            replaceOnNextOpen = false;
            b = f.replace();
        }
    });
    await f.capture(replay);
    expect(replay.storage.tail("s")?.data).toContain("effort");
    const pass = f.open();
    await replay.observeSource("s", pass);
    const draftIdentity = pass.hostIdentity();
    pass.close();
    replaceOnNextOpen = true;
    await f.capture(replay, draftIdentity);
    const tailAfterSkip = replay.storage.tail("s");
    const result = await foldOnB(f, replay, b);
    expect({ tailAfterSkip, ...result }).toEqual({
        tailAfterSkip: undefined,
        canFold: false,
        supplied: false,
        warmAdmits: false,
        coldAdmits: false,
        restored: undefined,
    });
    expect(f.logs.filter((line) => line.includes("capture skipped"))).toHaveLength(1);
});

test("a file exchanged while the session is idle cannot fold or replay the earlier file's memory", async () => {
    const f = fixture();
    const replay = f.owner();
    await f.capture(replay);
    expect(replay.storage.tail("s")?.data).toContain("effort");
    // No context pass and no capture between the exchange and the idle fold.
    const b = f.replace();
    const result = await foldOnB(f, replay, b);
    expect(result).toEqual({
        canFold: false,
        supplied: false,
        warmAdmits: false,
        coldAdmits: false,
        restored: undefined,
    });
    expect(replay.storage.tail("s")).toBeUndefined();
    expect(f.logs.filter((line) => line.includes("capture skipped"))).toHaveLength(1);
});

test("a file exchanged while idle cannot be served from the earlier file's cached rows", async () => {
    const f = fixture();
    const replay = f.owner();
    await f.capture(replay);
    expect(await f.supply(replay, f.a)).toBe(true);
    f.complete(f.a);
    const readerA = f.open();
    const cutA = readerA.latestCompaction("s")!;
    readerA.close();
    expect(await replay.restore("s", cutA, "p/m", f.currentIdentity())).toContainEqual(
        user("u2", "A text"),
    );
    const b = f.replace();
    f.complete(b);
    // B was restored from a backup holding the same checkpoint row, so the cut
    // matches; only the retained rows and replay still describe A.
    let restored: unknown;
    try {
        restored = await replay.restore("s", cutA, "p/m", f.currentIdentity());
    } catch (error) {
        restored = String(error);
    }
    expect(JSON.stringify(restored)).not.toContain("A text");
    expect(JSON.stringify(restored)).not.toContain('"effort"');
});

test("forget clears the once-per-session foreign refresh log", async () => {
    const f = fixture();
    const original = f.owner();
    await f.capture(original);
    expect(await f.supply(original, f.a)).toBe(true);
    f.complete(f.a);
    const saved = f.kv.get(admissionKey);
    const b = f.replace();
    f.complete(b);
    const replacement = f.owner();
    const raw = [user("u3", "B tail")];
    const served = request([user(HEAD_IDS[0], summary), ...raw]);
    const refreshLogs = () =>
        f.logs.filter((line) => line.includes("admission refresh skipped")).length;
    await replacement.capture(served, raw, f.currentIdentity(), { id: "u2", summary });
    expect(refreshLogs()).toBe(1);
    await replacement.forget("s");
    // Another copy of the old file's admission appears after the deletion.
    f.kv.set(admissionKey, saved);
    await replacement.capture(served, raw, f.currentIdentity(), { id: "u2", summary });
    expect(refreshLogs()).toBe(2);
});

test("after a failed second capture open the kept state still supplies and replays the same file", async () => {
    const f = fixture();
    const failure = new Error("second open failed without a confirmed replacement");
    let opens = 0;
    const replay = f.owner(() => {
        if (++opens === 4) throw failure;
    });
    await f.capture(replay);
    await expect(f.capture(replay)).rejects.toBe(failure);
    // The context hook's handler for an optional capture failure.
    replay.invalidate("s", true);
    const reader = f.open();
    try {
        expect(await replay.canReplay("s", reader)).toBe(false);
        expect(await replay.canFold("s", reader)).toBe(true);
    } finally {
        reader.close();
    }
    expect(await f.supply(replay, f.a)).toBe(true);
    f.complete(f.a);
    const after = f.open();
    try {
        const cut = after.latestCompaction("s")!;
        expect(await replay.admits("s", cut, after)).toBe(true);
        const cold = f.owner();
        expect(await cold.admits("s", cut, after)).toBe(true);
        // The same bytes the never-failed capture replays (see the byte test).
        expect(
            foldDigest(JSON.stringify(await cold.restore("s", cut, "p/m", f.currentIdentity()))),
        ).toBe("ff89ed4b58cd60a7f08ded91d43d5e9b7ccc2f006613dee5c1d0b83e90c769a2");
    } finally {
        after.close();
    }
    expect(f.logs).toEqual([]);
});

test("a cached restore refuses rows from a file exchanged after its replay check", async () => {
    const f = fixture();
    const original = f.owner();
    await f.capture(original);
    expect(await f.supply(original, f.a)).toBe(true);
    f.complete(f.a);
    const readerA = f.open();
    const cut = readerA.latestCompaction("s")!;
    readerA.close();
    let opens = 0;
    // A cold owner checks the replay on its first reader and reads rows
    // through a second one; the backup arrives in between.
    const cold = f.owner(() => {
        if (++opens === 2) f.replace();
    });
    await expect(cold.restore("s", cut, "p/m", f.currentIdentity())).rejects.toThrow(
        "Host database file changed during restore",
    );
    expect(opens).toBe(2);
});

// An owner over its own cache with a chosen byte budget, sharing the fixture's
// host file, durable store and log.
function ownerWithBudget(
    f: ReturnType<typeof fixture>,
    budget: { maxSessions: number; maxSessionBytes: number },
) {
    const store = {
        get: async (key: string) => f.kv.get(key),
        set: async (key: string, value: unknown) => {
            f.kv.set(key, structuredClone(value));
        },
        remove: async (key: string) => {
            f.kv.delete(key);
        },
    };
    return new NativeFoldReplay(nativeFoldCache(f.owner().storage.db, budget), f.open, store, {
        protocol: 3,
        log: (_s, line) => f.logs.push(line),
    });
}

test("a replay retained by the save that evicted its session still knows its file", async () => {
    // Measure the cache size just before and just after the capture's final
    // retained-replay save, then use a per-session budget between the two so
    // that save evicts the session and the replay-only tail is saved again.
    const calibration = fixture();
    const probe = ownerWithBudget(calibration, { maxSessions: 16, maxSessionBytes: 1e9 });
    const sizes: number[] = [];
    const save = probe.storage.saveTail.bind(probe.storage);
    probe.storage.saveTail = async (...args: Parameters<typeof save>) => {
        sizes.push(probe.storage.usage().bytes);
        await save(...args);
        sizes.push(probe.storage.usage().bytes);
    };
    await calibration.capture(probe);
    const [beforeRetain, afterRetain] = sizes.slice(-2) as [number, number];
    expect(afterRetain).toBeGreaterThan(beforeRetain + 1);
    const budget = Math.floor((beforeRetain + afterRetain) / 2);

    const f = fixture();
    const replay = ownerWithBudget(f, { maxSessions: 16, maxSessionBytes: budget });
    await f.capture(replay);
    expect(replay.storage.tail("s")?.data).toContain("effort");
    const b = f.replace();
    expect(await foldOnB(f, replay, b)).toEqual({
        canFold: false,
        supplied: false,
        warmAdmits: false,
        coldAdmits: false,
        restored: undefined,
    });
});

test("a replay retained by the save that evicted its session stays usable on the same file", async () => {
    const calibration = fixture();
    const probe = ownerWithBudget(calibration, { maxSessions: 16, maxSessionBytes: 1e9 });
    const sizes: number[] = [];
    const save = probe.storage.saveTail.bind(probe.storage);
    probe.storage.saveTail = async (...args: Parameters<typeof save>) => {
        sizes.push(probe.storage.usage().bytes);
        await save(...args);
        sizes.push(probe.storage.usage().bytes);
    };
    await calibration.capture(probe);
    const [beforeRetain, afterRetain] = sizes.slice(-2) as [number, number];
    const f = fixture();
    const replay = ownerWithBudget(f, {
        maxSessions: 16,
        maxSessionBytes: Math.floor((beforeRetain + afterRetain) / 2),
    });
    await f.capture(replay);
    const reader = f.open();
    try {
        // The re-saved replay is this file's, so a fold here keeps it.
        expect(await replay.canFold("s", reader)).toBe(true);
    } finally {
        reader.close();
    }
    expect(replay.storage.tail("s")?.data).toContain("effort");
    expect(f.logs).toEqual([]);
});

test("cached state whose file is no longer recorded is dropped before a fold", async () => {
    const f = fixture();
    const replay = f.owner();
    await f.capture(replay);
    // Stand-in for any write that lands after an eviction forgot the file.
    (replay as unknown as { memorySources: Map<string, string> }).memorySources.delete("s");
    const b = f.replace();
    expect(await foldOnB(f, replay, b)).toEqual({
        canFold: false,
        supplied: false,
        warmAdmits: false,
        coldAdmits: false,
        restored: undefined,
    });
});

for (const cutInB of [true, false]) {
    test(`a restore reads nothing from a file exchanged after the pass read its checkpoint (B ${cutInB ? "holds" : "lacks"} it)`, async () => {
        const f = fixture();
        const replay = f.owner();
        await f.capture(replay);
        expect(await f.supply(replay, f.a)).toBe(true);
        f.complete(f.a);
        const pass = f.open();
        const passSource = await replay.observeSource("s", pass);
        const cut = pass.latestCompaction("s")!;
        expect(await replay.admits("s", cut, pass)).toBe(true);
        pass.close();
        const b = f.replace();
        if (cutInB) f.complete(b);
        await expect(replay.restore("s", cut, "p/m", passSource)).rejects.toThrow(
            "Host database file changed during restore",
        );
        // The context hook's fallback; its refusal ends this pass.
        replay.invalidate("s", true);
        await expect(replay.restoreRead("s", cut, request([]).model, passSource)).rejects.toThrow(
            "Host checkpoint replay boundary is unavailable",
        );
        // The next pass reads B throughout and captures it.
        const next = f.open();
        let nextSource = "";
        try {
            nextSource = await replay.observeSource("s", next);
            const nextCut = next.latestCompaction("s");
            expect(nextCut ? await replay.admits("s", nextCut, next) : false).toBe(false);
        } finally {
            next.close();
        }
        const nativeB = [user("u1", "first user"), user("u2", "B text"), user("u3", "B tail")];
        // The pass restored B from its first stored row, so that row is the floor.
        await replay.capture(
            request([user(HEAD_IDS[0], summary), ...nativeB]),
            nativeB,
            nextSource,
            undefined,
            "u1",
        );
        const saved = f.kv.get(capturedKey) as { payload: string };
        expect(JSON.parse(saved.payload).sourceDigest).toBe(foldDigest(nextSource));
    });
}

test("restore and restoreRead accept the pass's file across another connection, a WAL checkpoint and writes", async () => {
    const f = fixture();
    f.a.exec("PRAGMA journal_mode=WAL");
    const replay = f.owner();
    await f.capture(replay);
    expect(await f.supply(replay, f.a)).toBe(true);
    f.complete(f.a);
    // The pass's reader is a separate connection to the same file.
    const pass = new V2StoreReader(f.path);
    const passSource = pass.hostIdentity();
    const cut = pass.latestCompaction("s")!;
    pass.close();
    put(f.a, "u5", 5, "user", { text: "written after the pass read" });
    f.a.exec("PRAGMA wal_checkpoint(TRUNCATE)");
    put(f.a, "u6", 6, "user", { text: "written after the checkpoint" });
    const restored = await replay.restore("s", cut, "p/m", passSource);
    expect(restored).toContainEqual(user("u2", "A text"));
    const read = await replay.restoreRead("s", cut, request([]).model, passSource);
    expect(read).toContainEqual(user("u2", "A text"));
    expect(f.logs).toEqual([]);
});
