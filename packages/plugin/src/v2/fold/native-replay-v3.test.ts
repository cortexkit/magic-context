import { afterEach, expect, spyOn, test } from "bun:test";
import { appendCompartments } from "../../features/magic-context/compartment-storage";
import { runMigrations } from "../../features/magic-context/migrations";
import { getOrCreateSessionMeta } from "../../features/magic-context/storage";
import { initializeDatabase } from "../../features/magic-context/storage-db";
import { Database } from "../../shared/sqlite";
import { HEAD_IDS } from "../hooks/payload";
import type { SessionContext, V2Message } from "../hooks/types";
import type { StoreRow, V2StoreReader } from "../store-reader";
import { type NativeFoldBudget, nativeFoldCache } from "./memory-cache";
import { isAdmittedLocalCheckpoint, NativeFoldReplay } from "./native-replay";
import {
    encodeAdmissionV3,
    floorFor,
    IMPORTED_MC_SUMMARY,
    insertControls,
    validAdmissionV3,
} from "./native-replay-v3";
import { foldDigest } from "./owner";
import { CHECKPOINT_NOTE } from "./summary";

const databases: Database[] = [];
afterEach(() => {
    for (const db of databases.splice(0)) db.close();
});
const message = (id: string, text = id): V2Message => ({
    id,
    role: "user",
    content: [{ type: "text", text }],
    metadata: {},
});
const context = (messages: V2Message[]): SessionContext => ({
    sessionID: "s",
    model: { providerID: "p", id: "m" },
    agent: "build",
    system: [],
    tools: {},
    options: {},
    messages,
});
const assistantWithTool = (id: string): V2Message => ({
    id,
    role: "assistant",
    content: [{ type: "tool-call", id: `call-${id}`, name: "read", input: {} }],
    metadata: {},
});
const toolResult = (id: string): V2Message => ({
    role: "tool",
    content: [
        {
            type: "tool-result",
            id: `call-${id}`,
            name: "read",
            result: { type: "text", value: "ok" },
        },
    ],
});
function fixture(count = 2, imported = 0, budget?: NativeFoldBudget, rendersHistory = false) {
    const db = new Database(":memory:");
    initializeDatabase(db);
    runMigrations(db);
    databases.push(db);
    getOrCreateSessionMeta(db, "s");
    const rows: StoreRow[] = Array.from({ length: count }, (_, i) => ({
        id: `u${i + 1}`,
        seq: i + 1,
        session_id: "s",
        type: "user",
        data: { text: `message ${i + 1}` },
    }));
    if (imported)
        rows[imported - 1] = {
            id: "imported",
            seq: imported,
            session_id: "s",
            type: "compaction",
            data: { status: "completed", summary: IMPORTED_MC_SUMMARY },
        };
    let running: StoreRow<"compaction"> | undefined;
    let completed: StoreRow<"compaction"> | undefined = imported
        ? (rows[imported - 1] as StoreRow<"compaction">)
        : undefined;
    const loads: Array<{ after: number; through: number; n: number }> = [];
    const reader = {
        close() {},
        hostIdentity: () => "private-host",
        latestSequence: () => Math.max(...rows.map((row) => row.seq), running?.seq ?? 0),
        earliestSequence: () => rows[0]?.seq,
        latestCompaction: () => completed,
        latestRunningCompaction: () => running,
        sequenceForId: (_s: string, id: string) => rows.find((row) => row.id === id)?.seq,
        rowStampsThrough: (_s: string, through: number, after = -1) =>
            rows
                .filter((row) => row.seq > after && row.seq <= through)
                .map((row) => ({ ...row, time_created: 0 })),
        range: (_s: string, after: number, through: number) => {
            const selected = rows.filter((row) => row.seq > after && row.seq <= through);
            loads.push({ after, through, n: selected.length });
            return selected;
        },
        page: (
            _s: string,
            o: { after?: number; through?: number; type?: string; limit?: number } = {},
        ) => {
            const selected = rows
                .filter(
                    (row) =>
                        row.seq > (o.after ?? -1) &&
                        row.seq <= (o.through ?? Infinity) &&
                        (!o.type || row.type === o.type),
                )
                .slice(0, o.limit ?? 100);
            return { rows: selected, cursor: selected.at(-1)?.seq };
        },
    } as unknown as V2StoreReader;
    const kv = new Map<string, unknown>();
    const storage = {
        get: async (key: string) => kv.get(key),
        set: async (key: string, value: unknown) => {
            kv.set(key, value);
        },
        remove: async (key: string) => {
            kv.delete(key);
        },
        scan: async ({
            prefix,
            after,
            limit,
        }: {
            prefix: string;
            after?: string;
            limit: number;
        }) => {
            const keys = [...kv.keys()]
                .sort()
                .filter((key) => key.startsWith(prefix) && (!after || key > after));
            const entries = keys.slice(0, limit).map((key) => ({ key, value: kv.get(key) }));
            return { entries, ...(keys.length > limit ? { next: entries.at(-1)!.key } : {}) };
        },
    };
    const logs: string[] = [];
    const cache = nativeFoldCache(db, budget);
    const make = (version: 2 | 3 = 3) =>
        new NativeFoldReplay(nativeFoldCache(db), () => reader, storage, {
            protocol: version,
            log: (_sid, line) => logs.push(line),
            rendersHistory: () => rendersHistory,
        });
    const replay = new NativeFoldReplay(cache, () => reader, storage, {
        protocol: 3,
        log: (_sid, line) => logs.push(line),
        rendersHistory: () => rendersHistory,
    });
    let cuts = 0;
    const begin = () => {
        running = {
            id: ++cuts === 1 ? "native-cut" : `native-cut-${cuts}`,
            session_id: "s",
            type: "compaction",
            seq: Math.max(...rows.map((row) => row.seq)) + 1,
            data: { status: "running" },
        };
    };
    const finish = (summary = "head") => {
        completed = { ...running!, data: { status: "completed", summary } };
        running = undefined;
        rows.push(completed);
        return completed;
    };
    return { db, rows, reader, loads, kv, storage, logs, cache, replay, make, begin, finish };
}

test("no usable replay boundary without a served legacy carrier keeps the original refusal", async () => {
    const f = fixture();
    expect(await f.replay.canFold("s", f.reader, async () => false)).toBe(false);
    expect(f.logs).toEqual([
        "v3 host fold: refused: no usable host replay boundary; waiting for a permitted rebuild",
    ]);
});

test("an unreadable native receipt is not a missing receipt for legacy checkpoint recovery", async () => {
    const f = fixture();
    expect(await f.replay.canBootstrapLegacy("s")).toBe(true);
    for (const key of ["native-fold/v2/s", "native-fold/v3/s", "native-fold-state/v3/s"]) {
        f.kv.set(key, { payload: "broken", digest: "invalid" });
        expect(await f.replay.canBootstrapLegacy("s")).toBe(false);
        f.kv.delete(key);
    }
});

test("the manual admission used by idle recovery cannot attach to a substituted checkpoint", async () => {
    const f = fixture();
    f.begin();
    const reasons: string[] = [];
    expect(
        await f.replay.supply({
            draft: context([]),
            reader: f.reader,
            summary: "new history",
            expectedRunningID: "queued-for-the-legacy-cut",
            onRefusal: (reason) => reasons.push(reason),
        }),
    ).toBe(false);
    expect(reasons).toEqual(["fold refused: the queued checkpoint was replaced before admission"]);
    expect(f.logs).toEqual([]);
    expect(f.kv.size).toBe(0);
});

async function captureAfterSummary(native: "full" | "tail", toolBeforeFloor: boolean) {
    const f = fixture(6);
    f.rows[1] = { ...f.rows[1]!, type: "assistant" };
    f.rows[4] = { ...f.rows[4]!, type: "assistant" };
    const summary = "summary covering messages 1 through 4";
    f.db
        .prepare(
            "UPDATE session_meta SET cached_m0_bytes=?,cached_m0_last_baseline_end_message_id='u4' WHERE session_id='s'",
        )
        .run(Buffer.from(summary));
    const before = [
        message("u1"),
        assistantWithTool("u2"),
        ...(toolBeforeFloor ? [toolResult("u2")] : []),
        message("u3"),
        message("u4"),
    ];
    const tail = [assistantWithTool("u5"), toolResult("u5"), message("u6")];
    const input = native === "full" ? [...before, ...tail] : tail;
    await f.replay.capture(
        context([message(HEAD_IDS[0], summary), ...input]),
        input,
        f.reader.hostIdentity(),
        {
            id: "u4",
            summary,
        },
    );
    return f.logs.filter((line) => line.includes("capture unavailable"));
}
test("v3 capture keeps working when a tool result precedes the summary floor", async () => {
    expect(await captureAfterSummary("full", true)).toEqual([]);
    expect(await captureAfterSummary("full", false)).toEqual([]);
    expect(await captureAfterSummary("tail", true)).toEqual([]);
});

test("v3 capture drops a covered tool group across an id-less system below the floor", async () => {
    const f = fixture(3);
    f.rows[0] = { ...f.rows[0]!, type: "assistant" };
    f.rows[1] = { ...f.rows[1]!, type: "system", data: { text: "stored instructions" } };
    const summary = "summary through the stored instructions";
    const native: V2Message[] = [
        assistantWithTool("u1"),
        { role: "system", content: [{ type: "text", text: "stored instructions" }] },
        toolResult("u1"),
        message("u3"),
    ];

    await f.replay.capture(
        context([message(HEAD_IDS[0], summary), ...native]),
        native,
        f.reader.hostIdentity(),
        {
            id: "u2",
            summary,
        },
    );

    expect(f.logs.filter((line) => line.includes("capture unavailable"))).toEqual([]);
    expect(f.cache.rows("s", -1, Infinity).map((row) => row.id)).toEqual(["u3"]);
});

test("v3 capture keeps a retained tool result across an id-less baseline user message", async () => {
    const f = fixture(2);
    f.rows[0] = { ...f.rows[0]!, type: "assistant" };
    const summary = "served baseline";
    const assistant = assistantWithTool("u1");
    const result = toolResult("u1");
    const native: V2Message[] = [
        assistant,
        { role: "user", content: [{ type: "text", text: summary }] },
        result,
        message("u2"),
    ];

    await f.replay.capture(
        context([message(HEAD_IDS[0], summary), ...native]),
        native,
        f.reader.hostIdentity(),
    );

    expect(f.logs).toEqual([]);
    const rows = f.cache.rows("s", -1, Infinity);
    expect(rows.map((row) => row.id)).toEqual(["u1", "u2"]);
    expect(rows.flatMap((row) => JSON.parse(row.data) as V2Message[])).toEqual([
        assistant,
        result,
        message("u2"),
    ]);
});

for (const floor of ["summary", "start"] as const) {
    for (const missingSequence of [false, true]) {
        test(`v3 ${floor} capture keeps tool groups intact with missing sequence=${missingSequence}`, async () => {
            const f = fixture(3);
            f.rows[0] = { ...f.rows[0]!, type: "assistant" };
            f.rows[1] = { ...f.rows[1]!, type: "assistant" };
            const summary = "served baseline";
            const group = (id: string): V2Message[] => {
                const assistant = assistantWithTool(id);
                assistant.content.push(...assistantWithTool(`${id}-second`).content);
                return [assistant, toolResult(id), toolResult(`${id}-second`)];
            };
            const first = group("u1");
            const second = group("u2");
            const effort: V2Message = {
                role: "system",
                content: [{ type: "effort", effort: "low", previous: "high" }],
            };
            const skipped = [effort, ...HEAD_IDS.map((id) => message(id, summary))];
            const native = [
                toolResult("orphan"),
                ...skipped,
                toolResult("after-controls"),
                { role: "user", content: [{ type: "text", text: summary }] } as V2Message,
                toolResult("after-baseline"),
                first[0]!,
                ...skipped,
                ...first.slice(1),
                second[0]!,
                ...skipped,
                ...second.slice(1),
                message("u3"),
            ];
            const served = context([message(HEAD_IDS[0], summary), ...native]);
            const before = JSON.stringify(served);
            const sequenceForId = f.reader.sequenceForId.bind(f.reader);
            const sequence = spyOn(f.reader, "sequenceForId").mockImplementation((sid, id) =>
                missingSequence && id === "u2" ? undefined : sequenceForId(sid, id),
            );
            try {
                await f.replay.capture(
                    served,
                    native,
                    f.reader.hostIdentity(),
                    floor === "summary" ? { id: "u1", summary } : undefined,
                );
                expect(f.logs).toEqual([]);
                expect(JSON.stringify(served)).toBe(before);
                const rows = f.cache.rows("s", -1, Infinity);
                expect(rows.map((row) => row.id)).toEqual(
                    floor === "summary" ? ["u2", "u3"] : ["u1", "u2", "u3"],
                );
                expect(rows.flatMap((row) => JSON.parse(row.data) as V2Message[])).toEqual([
                    ...(floor === "summary" ? [] : first),
                    ...second,
                    message("u3"),
                ]);
            } finally {
                sequence.mockRestore();
            }
        });
    }
}

test("v3 capture reads the served baseline a constant number of times and preserves replay bytes", async () => {
    const f = fixture(50);
    const raw = f.rows.map((row) => message(row.id, row.data.text as string));
    const head: V2Message = { role: "user", content: [{ type: "text", text: "head" }] };
    const native = [head, ...raw];
    const draft = context([message(HEAD_IDS[0], "head"), ...raw]);
    const before = JSON.stringify(draft);
    const baseline = spyOn(
        f.replay as unknown as { servedBaseline: (draft: SessionContext) => string | undefined },
        "servedBaseline",
    );
    try {
        // Initialize the replay floor, then count a capture independently of setup.
        await f.replay.capture(draft, native, f.reader.hostIdentity());
        baseline.mockClear();
        await f.replay.capture(draft, native, f.reader.hostIdentity());
        expect(baseline).toHaveBeenCalledTimes(3);
        expect(JSON.stringify(draft)).toBe(before);
        f.begin();
        expect(
            await f.replay.supply({ draft: context([]), reader: f.reader, summary: "head" }),
        ).toBe(true);
        const cut = f.finish();
        const cold = f.make();
        expect(await cold.admits("s", cut, f.reader)).toBe(true);
        expect(
            JSON.stringify(
                await cold.restore("s", cut, "p/m", f.reader.hostIdentity(), { bounded: true }),
            ),
        ).toBe(JSON.stringify(raw));
    } finally {
        baseline.mockRestore();
    }
});

test("v3 warm capture reuses evicted identity stamps but reloads changed source coordinates", async () => {
    const f = fixture(3, 0, { maxSessions: 1, maxSessionBytes: 1 });
    const stamps = spyOn(f.reader, "rowStampsThrough");
    const sequences = spyOn(f.reader, "sequenceForId");
    const capture = () => {
        const raw = f.rows.map((row) => message(row.id, row.data.text as string));
        return f.replay.capture(
            context([message(HEAD_IDS[0], "head"), ...raw]),
            raw,
            f.reader.hostIdentity(),
        );
    };
    try {
        await capture();
        expect(stamps).toHaveBeenCalledTimes(1);
        expect(f.cache.usage()).toEqual({ sessions: 0, bytes: 0 });
        stamps.mockClear();
        sequences.mockClear();
        for (let pass = 0; pass < 3; pass++) await capture();
        expect(stamps).not.toHaveBeenCalled();
        expect(sequences).not.toHaveBeenCalled();
        expect(f.cache.tail("s")).toBeUndefined();

        f.rows.push({ id: "new", seq: 4, session_id: "s", type: "user", data: { text: "new" } });
        await capture();
        expect(stamps).toHaveBeenCalledTimes(1);
        stamps.mockClear();
        f.replay.invalidate("s");
        await capture();
        expect(stamps).toHaveBeenCalledTimes(1);
        stamps.mockClear();

        const identity = spyOn(f.reader, "hostIdentity").mockReturnValue("replacement-host");
        try {
            await capture();
            expect(stamps).toHaveBeenCalledTimes(1);
        } finally {
            identity.mockRestore();
        }
        stamps.mockClear();
        await f.replay.forget("s");
        await capture();
        expect(stamps).toHaveBeenCalledTimes(1);
    } finally {
        stamps.mockRestore();
        sequences.mockRestore();
    }
});

test("v3 cold migrated replay never reads below the imported host checkpoint", async () => {
    const f = fixture(32000, 31738);
    const raw = f.rows
        .filter((row) => row.seq > 31738)
        .map((row) => message(row.id, row.data.text as string));
    await f.replay.capture(
        context([message(HEAD_IDS[0], "head"), ...raw]),
        raw,
        f.reader.hostIdentity(),
    );
    expect(await f.replay.canFold("s", f.reader)).toBe(true);
    f.begin();
    expect(await f.replay.supply({ draft: context([]), reader: f.reader, summary: "head" })).toBe(
        true,
    );
    const cut = f.finish();
    for (let restart = 0; restart < 2; restart++) {
        const cold = f.make();
        f.loads.length = 0;
        expect(await cold.admits("s", cut, f.reader)).toBe(true);
        const restored = await cold.restore("s", cut, "p/m", f.reader.hostIdentity(), {
            bounded: true,
        });
        expect(restored?.length).toBe(262);
        expect(JSON.stringify(restored)).toBe(JSON.stringify(raw));
        expect(f.loads.every((load) => load.after >= 31737)).toBe(true);
        expect(Math.max(...f.loads.map((load) => load.n))).toBeLessThan(300);
    }
});

test("v3 id-less effort and authored instruction carriers preserve bytes through a restart", async () => {
    const f = fixture(3);
    f.rows[1] = {
        id: "rules",
        seq: 2,
        session_id: "s",
        type: "system",
        data: { text: "authored rules" },
    };
    const effort: V2Message = {
        role: "system",
        content: [{ type: "effort", effort: "low", previous: "high" }],
    };
    const rules: V2Message = {
        role: "system",
        content: [{ type: "text", text: "authored rules" }],
    };
    const raw = [message("u1", "message 1"), rules, effort, message("u3", "message 3")];
    const served = context([message(HEAD_IDS[0], "head"), ...raw]);
    const before = JSON.stringify(served);
    await f.replay.capture(served, raw, f.reader.hostIdentity());
    expect(JSON.stringify(served)).toBe(before);
    expect(await f.replay.baseline("s")).toBe("head");
    expect(f.logs).toEqual([]);
    f.begin();
    expect(await f.replay.supply({ draft: context([]), reader: f.reader, summary: "head" })).toBe(
        true,
    );
    const cut = f.finish();
    const cold = f.make();
    expect(await cold.admits("s", cut, f.reader)).toBe(true);
    const restored = await cold.restore("s", cut, "p/m", f.reader.hostIdentity(), {
        bounded: true,
    });
    expect(JSON.stringify(restored)).toBe(JSON.stringify(raw));
    const saved = JSON.stringify([...f.kv.values()]);
    expect(saved).not.toContain("authored rules");
    expect(saved).not.toContain("message 1");
});

test("v3 keeps one live effort carrier and adds only the missing occurrence", () => {
    const user = message("u1");
    const live: V2Message = {
        id: "live-effort",
        role: "system",
        content: [{ type: "effort", effort: "low", previous: "high" }],
    };
    const remembered = { after: user.id, effort: "low", previous: "high" };
    const coordinate = ({ role, id }: V2Message) => (role === "user" ? id : undefined);
    expect(insertControls([user, live], [remembered], coordinate)).toEqual([user, live]);
    expect(insertControls([user, live], [remembered, { ...remembered }], coordinate)).toEqual([
        user,
        { role: "system", content: live.content },
        live,
    ]);
});

test("v3 binds an effort after the id-less copy of repeated instructions to the second row", async () => {
    const f = fixture(4);
    for (const index of [1, 2])
        f.rows[index] = { ...f.rows[index]!, type: "system", data: { text: "same instructions" } };
    const rules = { role: "system", content: [{ type: "text", text: "same instructions" }] };
    const native = [message("u1"), { ...rules, id: "u2" }, rules, message("u4")];
    const served = context([message(HEAD_IDS[0], "head"), ...structuredClone(native)]);
    served.messages.splice(4, 0, {
        id: "live-effort",
        role: "system",
        content: [{ type: "effort", effort: "low", previous: "high" }],
    });
    await f.replay.capture(served, native, f.reader.hostIdentity());
    expect(f.replay.tail("s")?.replay?.controls).toEqual([
        { after: "u3", effort: "low", previous: "high" },
    ]);
});

test("a tool catalogue carrier does not take a stored instruction's native row", async () => {
    const f = fixture(3);
    f.rows[1] = { ...f.rows[1]!, type: "system", data: { text: "the stored instructions" } };
    const raw = [
        message("u1"),
        { role: "system", content: [{ type: "tools", add: [{ name: "search" }] }] },
        { role: "system", content: [{ type: "text", text: "the stored instructions" }] },
        message("u3"),
    ];
    const replay = f.make(2);
    await replay.capture(
        context([message(HEAD_IDS[0], "head"), ...raw]),
        raw,
        f.reader.hostIdentity(),
    );
    const rows = replay.storage.rows("s", -1, Infinity);
    expect(rows.map((row) => row.id)).toEqual(["u1", "u2", "u3"]);
    expect(JSON.parse(rows[1]!.data)).toEqual([raw[2]]);
});

test("v3 capture failures report one reason without interrupting the served draft", async () => {
    const f = fixture();
    const raw = [message("missing", "not a source row")];
    const served = context([message(HEAD_IDS[0], "head"), ...raw]);
    const before = JSON.stringify(served);
    await f.replay.capture(served, raw, f.reader.hostIdentity());
    expect(JSON.stringify(served)).toBe(before);
    expect(f.logs.filter((line) => line.includes("capture unavailable"))).toHaveLength(1);
    expect(f.logs.join("\n")).toContain("Native carrier has no source row coordinate");
});

test("v3 refuses a fold with no reconstructible host floor rather than rewinding", async () => {
    const f = fixture();
    f.rows.push({
        id: "unknown",
        seq: 3,
        session_id: "s",
        type: "compaction",
        data: { status: "completed", summary: "unknown" },
    });
    // Make this opaque current checkpoint the host's selected window.
    const reader = { ...f.reader, latestCompaction: () => f.rows.at(-1) } as V2StoreReader;
    expect(await f.replay.canFold("s", reader)).toBe(false);
    expect(f.loads.every((load) => load.after >= 0)).toBe(true);
    expect(f.logs.join("\n")).toContain("no usable host replay boundary");
});

for (const shape of ["large-tail", "opaque-control", "missing-head"] as const) {
    test(`v3 no-checkpoint 6199-row 206-summary candidate: ${shape}`, async () => {
        const f = fixture(6199);
        appendCompartments(
            f.db,
            "s",
            Array.from({ length: 206 }, (_, i) => ({
                sequence: i,
                startMessage: i * 30 + 1,
                endMessage: Math.min(6180, (i + 1) * 30),
                startMessageId: `u${i * 30 + 1}`,
                endMessageId: `u${Math.min(6180, (i + 1) * 30)}`,
                startBlockIndex: null,
                endBlockIndex: null,
                title: `summary ${i}`,
                content: `history ${i}`,
                p1: `history ${i}`,
                importance: 50,
                episodeType: null,
            })),
        );
        const summary = "served summarized history";
        f.db
            .prepare(
                "UPDATE session_meta SET cached_m0_bytes=?,cached_m0_last_baseline_end_message_id='u6180' WHERE session_id='s'",
            )
            .run(Buffer.from(summary));
        if (shape === "large-tail") f.rows[6198]!.data.text = "x".repeat(9 * 1024 * 1024);
        const tail = f.rows.slice(6180).map((row) => message(row.id, row.data.text as string));
        const control: V2Message = {
            role: "system",
            content: [{ type: "effort", previous: "high", effort: "low" }],
        };
        const served = context([
            message(shape === "missing-head" ? "different-head-id" : HEAD_IDS[0], summary),
            ...tail,
        ]);
        if (shape === "opaque-control") served.messages.splice(2, 0, control);
        await f.replay.capture(
            served,
            [...tail, ...(shape === "opaque-control" ? [control] : [])],
            f.reader.hostIdentity(),
            { id: "u6180", summary },
        );
        expect(await f.replay.canFold("s", f.reader)).toBe(true);
        f.begin();
        expect(await f.replay.supply({ draft: context([]), reader: f.reader, summary })).toBe(true);
        const cut = f.finish(summary);
        const cold = f.make();
        expect(await cold.admits("s", cut, f.reader)).toBe(true);
        f.loads.length = 0;
        const restored = await cold.restore("s", cut, "p/m", f.reader.hostIdentity(), {
            bounded: true,
        });
        expect(restored?.filter((row) => row.role !== "system").map((row) => row.id)).toEqual(
            tail.map((row) => row.id),
        );
        expect(f.loads.every((load) => load.after >= 6179)).toBe(true);
    });
}

test("the v2 admission reader never accepts a v3 record or nominates from it", async () => {
    const f = fixture();
    const raw = [message("u1", "message 1"), message("u2", "message 2")];
    await f.replay.capture(
        context([message(HEAD_IDS[0], "head"), ...raw]),
        raw,
        f.reader.hostIdentity(),
    );
    f.begin();
    expect(await f.replay.supply({ draft: context([]), reader: f.reader, summary: "head" })).toBe(
        true,
    );
    const cut = f.finish();
    const future = f.kv.get("native-fold/v3/s");
    f.kv.set("native-fold/v2/s", future);
    const old = f.make(2);
    expect(await old.admits("s", cut, f.reader)).toBe(false);
    expect(await old.canReplay("s", f.reader)).toBe(false);
    expect(await old.canFold("s", f.reader)).toBe(false);
});

async function oldReceipt(f: ReturnType<typeof fixture>, summary = "head") {
    const old = f.make(2);
    const raw = f.rows
        .filter((row) => row.type === "user")
        .map((row) => message(row.id, row.data.text as string));
    await old.capture(
        context([message(HEAD_IDS[0], summary), ...raw]),
        raw,
        f.reader.hostIdentity(),
    );
    f.begin();
    expect(await old.supply({ draft: context([]), reader: f.reader, summary })).toBe(true);
    const cut = f.finish(summary);
    const bytes = JSON.stringify(f.kv.get("native-fold/v2/s"));
    return { raw, cut, bytes };
}

test("a legacy start floor may follow a non-conversational row without skipping conversation", async () => {
    const f = fixture(4, 0, undefined, true);
    const first = f.rows[0]!;
    f.rows[0] = { ...first, type: "compaction", data: { status: "failed" } };
    const { raw, cut } = await oldReceipt(f);
    const draft = context([message(cut.id, "host checkpoint")]);
    expect(await f.replay.prepareLegacyUpgrade({ draft, cut, reader: f.reader })).toBe(true);
    expect(f.replay.legacyUpgradeInput("s", draft.model)).toEqual(raw);
    expect(await f.replay.commitLegacyUpgrade("s", true)).toBe(true);
    const receipt = f.kv.get("native-fold/v3/s") as { payload: string };
    expect(JSON.parse(receipt.payload).replay.floor).toMatchObject({
        kind: "start",
        id: "u2",
        after: first.seq,
    });
    expect(f.reader.earliestSequence("s")).toBe(first.seq);
    const cold = f.make();
    expect(await cold.admits("s", cut, f.reader)).toBe(true);
    expect(
        (await cold.restore("s", cut, "p/m", f.reader.hostIdentity()))?.map(({ id }) => id),
    ).toEqual(raw.map(({ id }) => id));
});

function cachedSummary(f: ReturnType<typeof fixture>, id: string) {
    f.db
        .prepare(
            "UPDATE session_meta SET cached_m0_bytes = ?, cached_m0_last_baseline_end_message_id = ? WHERE session_id = 's'",
        )
        .run(Buffer.from("served summary"), id);
}

test("an unplaceable cached boundary is not evidence against a valid native floor", async () => {
    const f = fixture(6, 0, undefined, true);
    cachedSummary(f, "u4");
    f.begin();
    const cut = f.finish();
    expect(
        (await f.replay.restore("s", cut, "p/m", f.reader.hostIdentity()))?.map(({ id }) => id),
    ).toEqual(["u5", "u6"]);

    // The store cannot resolve this boundary, but u4 and its validated floor
    // still exist. An unknown coordinate is not the same as an empty head.
    cachedSummary(f, "missing-cache-end");
    expect(await f.replay.restorationFloor("s", cut, f.reader)).toBe(4);
    expect(
        (
            await f.replay.restoreRead(
                "s",
                cut,
                { providerID: "p", id: "m" },
                f.reader.hostIdentity(),
            )
        ).map(({ id }) => id),
    ).toEqual(["u5", "u6"]);
});

test("warm native restore reads rows absent from its stamps after coverage shrinks", async () => {
    const f = fixture(6, 0, undefined, true);
    cachedSummary(f, "u4");
    f.begin();
    const cut = f.finish();
    expect(
        (await f.replay.restore("s", cut, "p/m", f.reader.hostIdentity()))?.map(({ id }) => id),
    ).toEqual(["u5", "u6"]);

    // The cut and cache stay warm, but now the head covers only u1 and u2.
    cachedSummary(f, "u2");
    expect(
        (await f.replay.restore("s", cut, "p/m", f.reader.hostIdentity()))?.map(({ id }) => id),
    ).toEqual(["u3", "u4", "u5", "u6"]);
});

test("capture does not save a start floor when the first source row changed after restoration", async () => {
    const f = fixture(6, 0, undefined, true);
    f.begin();
    f.finish();
    const restored = f.rows
        .filter(({ type }) => type === "user")
        .map(({ id, data }) => message(id, String(data.text)));
    const first = f.rows[0]!;
    // The restore had already read u1, but the host now exposes a different
    // first row. Capture must not certify a floor for a row it did not restore.
    f.rows.unshift({ ...first, seq: first.seq - 1, id: "new-first-row" });
    await f.replay.capture(
        context(restored),
        restored,
        f.reader.hostIdentity(),
        undefined,
        first.id,
    );
    expect(f.kv.has("native-fold-state/v3/s")).toBe(false);
    expect(f.logs.join("\n")).toContain("No usable host replay boundary");
});

test("applying the coverage limit to a legacy checkpoint with an empty source range is a no-op", async () => {
    const f = fixture(1, 0, undefined, true);
    f.rows[0] = { ...f.rows[0]!, type: "compaction", data: { status: "failed" } };
    const { cut } = await oldReceipt(f);
    const draft = context([message(cut.id, "host checkpoint")]);
    expect(await f.replay.prepareLegacyUpgrade({ draft, cut, reader: f.reader })).toBe(true);
    expect(f.replay.legacyUpgradeInput("s", draft.model)).toEqual([]);
    expect(await f.replay.commitLegacyUpgrade("s", true)).toBe(true);
    const saved = f.kv.get("native-fold/v3/s") as { payload: string };
    expect(JSON.parse(saved.payload).replay.floor.kind).toBe("checkpoint");
    expect(await f.replay.admits("s", cut, f.reader)).toBe(false);
    expect(
        await f.replay.restorationFloor("s", cut, f.reader, { allowMissingFloor: true }),
    ).toBeUndefined();
    expect(f.reader.range("s", 0, cut.seq - 1).every((row) => row.type === "compaction")).toBe(
        true,
    );
});

test("a V2 receipt upgrades once from exact summary coverage, not keepID alone", async () => {
    const f = fixture(8);
    const summary = "summary covering messages 1 through 6";
    const { cut, bytes } = await oldReceipt(f, summary);
    cut.data.metadata = { keepID: "u8" };
    f.db
        .prepare(
            "UPDATE session_meta SET cached_m0_bytes=?,cached_m0_last_baseline_end_message_id='u6' WHERE session_id='s'",
        )
        .run(Buffer.from(summary));
    let hard = 0;
    const draft = context([message(cut.id, "host checkpoint"), message("u8", "message 8")]);
    f.loads.length = 0;
    expect(
        await f.replay.prepareLegacyUpgrade({
            draft,
            cut,
            reader: f.reader,
            onHard: () => {
                hard++;
            },
        }),
    ).toBe(true);
    expect(hard).toBe(0);
    expect(f.kv.has("native-fold/v3/s")).toBe(false);
    expect(f.loads.filter((load) => load.after === -1)).toHaveLength(1);
    expect(await f.replay.commitLegacyUpgrade("s", true)).toBe(true);
    f.loads.length = 0;
    expect(JSON.stringify(f.kv.get("native-fold/v2/s"))).toBe(bytes);
    const cold = f.make();
    expect(
        await cold.prepareLegacyUpgrade({
            draft,
            cut,
            reader: f.reader,
            onHard: () => {
                hard++;
            },
        }),
    ).toBe(false);
    expect(await cold.admits("s", cut, f.reader)).toBe(true);
    expect(
        (await cold.restore("s", cut, "p/m", f.reader.hostIdentity(), { bounded: true }))?.map(
            (row) => row.id,
        ),
    ).toEqual(["u7", "u8"]);
    expect(f.loads.every((load) => load.after >= 5)).toBe(true);
    expect(hard).toBe(0);
    expect(f.logs.filter((line) => line.includes("upgrade-state HARD"))).toHaveLength(1);
    expect(f.logs.join("\n")).toContain("mode=bounded");
});

test("validated legacy source survives restart and the next fold without trusting recent text", async () => {
    const f = fixture(3);
    const { raw, cut, bytes } = await oldReceipt(f);
    cut.data.recent = raw.map((row) => row.content[0]!.text).join("\n");
    let hard = 0;
    const draft = context([message(cut.id, "host checkpoint")]);
    expect(
        await f.replay.prepareLegacyUpgrade({
            draft,
            cut,
            reader: f.reader,
            onHard: () => {
                hard++;
            },
        }),
    ).toBe(true);
    expect(f.replay.legacyUpgradeInput("s", draft.model)).toEqual(raw);
    expect(await f.replay.checkpointForReplay("s", f.reader)).toBeUndefined();
    expect(await f.replay.commitLegacyUpgrade("s", false)).toBe(false);
    expect(f.kv.has("native-fold/v3/s")).toBe(false);
    expect(hard).toBe(0);
    expect(await f.replay.commitLegacyUpgrade("s", true)).toBe(true);
    f.loads.length = 0;
    const cold = f.make();
    expect(await cold.prepareLegacyUpgrade({ draft, cut, reader: f.reader })).toBe(false);
    expect(await cold.admits("s", cut, f.reader)).toBe(true);
    expect(await cold.restore("s", cut, "p/m", f.reader.hostIdentity(), { bounded: true })).toEqual(
        raw,
    );
    f.rows.push({
        id: "next",
        session_id: "s",
        type: "user",
        seq: 5,
        data: { text: "new turn after fallback" },
    });
    const next = message("next", "new turn after fallback");
    await cold.capture(
        context([message(HEAD_IDS[0], "head"), ...raw, next]),
        [...raw, next],
        f.reader.hostIdentity(),
    );
    expect(await cold.canFold("s", f.reader)).toBe(true);
    f.begin();
    expect(await cold.supply({ draft: context([]), reader: f.reader, summary: "head" })).toBe(true);
    const nextCut = f.finish();
    const restarted = f.make();
    expect(await restarted.admits("s", nextCut, f.reader)).toBe(true);
    expect(
        (
            await restarted.restore("s", nextCut, "p/m", f.reader.hostIdentity(), { bounded: true })
        )?.map((row) => row.id),
    ).toEqual(["u1", "u2", "u3", "next"]);
    expect(f.loads.every((load) => load.after >= 0)).toBe(true);
    expect(JSON.stringify(f.kv.get("native-fold/v2/s"))).toBe(bytes);
    expect(hard).toBe(0);
    expect(f.logs.filter((line) => line.includes("upgrade-state HARD"))).toHaveLength(1);
    expect(f.logs.join("\n")).toContain("mode=source-repair");
});

test("a session without a V2 receipt never takes the upgrade fallback", async () => {
    const f = fixture();
    f.begin();
    const cut = f.finish("ordinary host checkpoint");
    let hard = 0;
    expect(
        await f.replay.prepareLegacyUpgrade({
            draft: context([]),
            cut,
            reader: f.reader,
            onHard: () => {
                hard++;
            },
        }),
    ).toBe(false);
    expect(hard).toBe(0);
    expect(f.logs.filter((line) => line.includes("upgrade-state HARD"))).toEqual([]);
    expect(f.kv.size).toBe(0);
});

test("a revoked V1 receipt stays untouched and unadmitted until cleanup", async () => {
    const f = fixture();
    f.begin();
    const cut = f.finish();
    const key = `native-fold/v1/${foldDigest(f.reader.hostIdentity())}/s`;
    const payload = JSON.stringify({
        source: f.reader.hostIdentity(),
        sessionID: "s",
        admissionID: cut.id,
        summary: "head",
    });
    const receipt = { payload, digest: foldDigest(payload) };
    f.kv.set(key, receipt);
    expect(await f.make(2).admits("s", cut, f.reader)).toBe(false);
    expect(await f.replay.admits("s", cut, f.reader)).toBe(false);
    expect(
        await f.replay.prepareLegacyUpgrade({
            draft: context([]),
            cut,
            reader: f.reader,
            onHard: () => {
                throw new Error("V1 must not upgrade");
            },
        }),
    ).toBe(false);
    expect(f.kv.get(key)).toEqual(receipt);
    await f.replay.forget("s");
    expect(f.kv.has(key)).toBe(false);
});

test("an unsupported effort control blocks a new fold but not a V2 upgrade turn", async () => {
    const f = fixture();
    const { cut } = await oldReceipt(f);
    cut.data.recent = "message 1\nmessage 2";
    const draft = context([
        { role: "system", content: [{ type: "effort", effort: "future-private-effort" }] },
        message(cut.id, "host checkpoint"),
    ]);
    const before = JSON.stringify(draft);
    expect(await f.replay.prepareLegacyUpgrade({ draft, cut, reader: f.reader, onHard() {} })).toBe(
        true,
    );
    expect(JSON.stringify(draft)).toBe(before);
    expect(await f.replay.checkpointForReplay("s", f.reader)).toBeUndefined();
    expect(f.replay.legacyUpgradeInput("s", draft.model)?.map((row) => row.id)).toEqual([
        "u1",
        "u2",
    ]);
    expect(await f.replay.commitLegacyUpgrade("s", true)).toBe(false);
    expect(await f.replay.canFold("s", f.reader)).toBe(false);
    expect(f.logs.filter((line) => line.includes("upgrade-state HARD"))).toHaveLength(0);
});

// The rows of a legacy upgrade were read before the pass, so the upgrade opens a reader
// only when one of them holds a blob-backed attachment (OpenCode 2.3+ with
// `experimental.media_blob`), and closes it whether the read succeeds or fails. A failed
// read fails the upgrade's input instead of becoming a note.
test("a legacy upgrade reads a blob-backed attachment through a reader it closes, even when the read throws", async () => {
    const f = fixture(4);
    const hash = "e3".repeat(32);
    f.rows[1] = {
        ...f.rows[1]!,
        data: {
            text: "message 2",
            files: [
                {
                    mime: "text/plain",
                    source: { type: "inline" },
                    name: "notes.txt",
                    uri: `media:${hash}`,
                },
            ],
        },
    };
    const reader = f.reader as unknown as {
        mediaBlob(hash: string): string | null | undefined;
        close(): void;
    };
    const read: string[] = [];
    let closes = 0;
    reader.mediaBlob = (requested) => {
        read.push(requested);
        return Buffer.from("hello").toString("base64");
    };
    reader.close = () => {
        closes++;
    };
    const { cut } = await oldReceipt(f);
    const draft = context([message(cut.id, "host checkpoint")]);
    expect(await f.replay.prepareLegacyUpgrade({ draft, cut, reader: f.reader })).toBe(true);
    read.length = 0;
    closes = 0;
    const input = f.replay.legacyUpgradeInput("s", draft.model);
    expect(JSON.stringify(input)).toContain("Attached file: notes.txt\\n\\nhello");
    expect(read).toEqual([hash]);
    expect(closes).toBe(1);

    reader.mediaBlob = () => {
        throw Object.assign(new Error("database is locked"), { code: "SQLITE_BUSY" });
    };
    closes = 0;
    expect(() => f.replay.legacyUpgradeInput("s", draft.model)).toThrow("database is locked");
    expect(closes).toBe(1);
    f.replay.cancelLegacyUpgrade("s");
});

// Each path of the fold replay that renders a row from the host's store passes the store
// reader on, so a blob-backed attachment arrives with its bytes, never as the note.
const BLOB_HASH = "e3".repeat(32);
const RESTORED_TEXT = "Attached file: notes.txt\\n\\nhello";
function withBlobAttachment(f: ReturnType<typeof fixture>, row: StoreRow): string[] {
    row.data = {
        text: "message with notes",
        files: [
            {
                mime: "text/plain",
                source: { type: "inline" },
                name: "notes.txt",
                uri: `media:${BLOB_HASH}`,
            },
        ],
    } as StoreRow["data"];
    const reads: string[] = [];
    (f.reader as unknown as { mediaBlob(hash: string): string }).mediaBlob = (hash) => {
        reads.push(hash);
        return Buffer.from("hello").toString("base64");
    };
    return reads;
}

test("the replay rebuilt from the store carries a blob-backed attachment's bytes", () => {
    const f = fixture(4);
    const reads = withBlobAttachment(f, f.rows[1]!);
    f.begin();
    const cut = f.finish();
    const messages = f.make(2).replayInput({
        sessionID: "s",
        cut,
        model: { providerID: "p", id: "m" },
        reader: f.reader,
        bounded: false,
    });
    expect(JSON.stringify(messages)).toContain(RESTORED_TEXT);
    expect(reads).toEqual([BLOB_HASH]);
});

test("restoring host rows after a failed cache restore carries a blob-backed attachment's bytes", async () => {
    const f = fixture(4);
    const reads = withBlobAttachment(f, f.rows[1]!);
    f.begin();
    const cut = f.finish();
    const messages = await f
        .make(2)
        .restoreRead("s", cut, { providerID: "p", id: "m" }, f.reader.hostIdentity());
    expect(JSON.stringify(messages)).toContain(RESTORED_TEXT);
    expect(reads).toEqual([BLOB_HASH]);
});

test("a protocol-2 fold records a row newer than its capture with the attachment's bytes", async () => {
    const f = fixture(2);
    const replay = f.make(2);
    const raw = f.rows.map((row) => message(row.id, row.data.text as string));
    await replay.capture(
        context([message(HEAD_IDS[0], "head"), ...raw]),
        raw,
        f.reader.hostIdentity(),
    );
    const added: StoreRow = { id: "u3", seq: 3, session_id: "s", type: "user", data: {} };
    f.rows.push(added);
    const reads = withBlobAttachment(f, added);
    f.begin();
    expect(await replay.supply({ draft: context([]), reader: f.reader, summary: "head" })).toBe(
        true,
    );
    expect(reads).toEqual([BLOB_HASH]);
    const recorded = replay.storage.rows("s", 2, 3);
    expect(recorded.map((row) => row.id)).toEqual(["u3"]);
    expect(JSON.stringify(recorded)).toContain(RESTORED_TEXT.replaceAll("\\", "\\\\"));
});

test("a legacy-only full repair retries after interruption and persists only its successful source floor", async () => {
    const f = fixture(8);
    const { cut } = await oldReceipt(f);
    cut.data.metadata = { keepID: "u8" };
    f.loads.length = 0;
    const draft = context([message(cut.id, "host checkpoint"), message("u8", "message 8")]);
    let hard = 0;
    expect(
        await f.replay.prepareLegacyUpgrade({
            draft,
            cut,
            reader: f.reader,
            onHard: () => {
                hard++;
            },
        }),
    ).toBe(true);
    expect(f.kv.has("native-fold/v3/s")).toBe(false);
    const projection = f.replay as unknown as {
        rendered(row: StoreRow, model: SessionContext["model"]): V2Message[];
    };
    const interrupted = spyOn(projection, "rendered").mockImplementationOnce(() => {
        throw new Error("repair interrupted");
    });
    try {
        expect(() => f.replay.legacyUpgradeInput("s", draft.model)).toThrow("repair interrupted");
    } finally {
        interrupted.mockRestore();
        f.replay.cancelLegacyUpgrade("s");
    }
    expect(f.kv.has("native-fold/v3/s")).toBe(false);
    expect(f.logs.filter((line) => line.includes("upgrade-state HARD"))).toEqual([]);
    const retry = f.make();
    expect(
        await retry.prepareLegacyUpgrade({
            draft,
            cut,
            reader: f.reader,
            onHard: () => {
                hard++;
            },
        }),
    ).toBe(true);
    expect(retry.legacyUpgradeInput("s", draft.model)?.map((row) => row.id)).toEqual(
        f.rows.filter((row) => row.type === "user").map((row) => row.id),
    );
    expect(f.loads.filter((load) => load.after === -1)).toHaveLength(2);
    const summary = "summary covering messages 1 through 6";
    f.db
        .prepare(
            "UPDATE session_meta SET cached_m0_bytes=?,cached_m0_last_baseline_end_message_id='u6' WHERE session_id='s'",
        )
        .run(Buffer.from(summary));
    const tail = [message("u7", "message 7"), message("u8", "message 8")];
    await retry.capture(
        context([message(HEAD_IDS[0], summary), ...tail]),
        tail,
        f.reader.hostIdentity(),
        {
            id: "u6",
            summary,
        },
    );
    expect(await retry.commitLegacyUpgrade("s", true)).toBe(true);
    expect(f.logs.filter((line) => line.includes("upgrade-state HARD"))).toHaveLength(1);
    expect(f.logs.join("\n")).toMatch(/mode=source-repair rows_read=8 duration_ms=\d+ floor=u6:6/);
    f.loads.length = 0;
    const restarted = f.make();
    expect(
        await restarted.prepareLegacyUpgrade({
            draft,
            cut,
            reader: f.reader,
            onHard: () => {
                hard++;
            },
        }),
    ).toBe(false);
    expect(await restarted.admits("s", cut, f.reader)).toBe(true);
    expect(
        (await restarted.restore("s", cut, "p/m", f.reader.hostIdentity(), { bounded: true }))?.map(
            (row) => row.id,
        ),
    ).toEqual(["u7", "u8"]);
    expect(f.loads.every((load) => load.after >= 5)).toBe(true);
    expect(hard).toBe(0);
});

test("an edited start row retains its proven coordinate and refreshes provenance only after the shared rebuild", async () => {
    const f = fixture(3);
    const raw = f.rows.map((row) => message(row.id, row.data.text as string));
    await f.replay.capture(
        context([message(HEAD_IDS[0], "head"), ...raw]),
        raw,
        f.reader.hostIdentity(),
    );
    f.begin();
    expect(await f.replay.supply({ draft: context([]), reader: f.reader, summary: "head" })).toBe(
        true,
    );
    const cut = f.finish();
    const before = JSON.stringify(f.kv.get("native-fold/v3/s"));
    f.rows[0]!.data.text = "edited first source row";
    const cold = f.make();
    expect(await cold.admits("s", cut, f.reader)).toBe(false);
    expect(cold.sourceChanged("s")).toBe(true);
    expect(cold.needsHeadRebuild("s")).toBe(true);
    expect(await cold.restorationFloor("s", cut, f.reader)).toBe(0);
    expect(JSON.stringify(f.kv.get("native-fold/v3/s"))).toBe(before);
    const current = await cold.restoreRead("s", cut, context([]).model, f.reader.hostIdentity());
    expect(current[0]!.content[0]!.text).toBe("edited first source row");
    await cold.capture(
        context([message(HEAD_IDS[0], "head"), ...current]),
        current,
        f.reader.hostIdentity(),
    );
    expect(JSON.stringify(f.kv.get("native-fold/v3/s"))).toBe(before);
    expect(await cold.commitEditedAdmission("s")).toBe(true);
    expect(cold.sourceChanged("s")).toBe(false);
    const restarted = f.make();
    expect(await restarted.admits("s", cut, f.reader)).toBe(true);
    expect(
        (await restarted.restore("s", cut, "p/m", f.reader.hostIdentity(), { bounded: true }))?.[0]
            ?.content[0]?.text,
    ).toBe("edited first source row");
});

test("a missing or replaced start coordinate cannot be healed as a content edit", async () => {
    const f = fixture();
    const raw = f.rows.map((row) => message(row.id, row.data.text as string));
    await f.replay.capture(
        context([message(HEAD_IDS[0], "head"), ...raw]),
        raw,
        f.reader.hostIdentity(),
    );
    f.begin();
    expect(await f.replay.supply({ draft: context([]), reader: f.reader, summary: "head" })).toBe(
        true,
    );
    const cut = f.finish();
    const before = JSON.stringify(f.kv.get("native-fold/v3/s"));
    f.rows[0] = { ...f.rows[0]!, id: "replacement-at-the-same-sequence" };
    const cold = f.make();
    expect(await cold.admits("s", cut, f.reader)).toBe(false);
    expect(cold.sourceChanged("s")).toBe(false);
    expect(await cold.commitEditedAdmission("s")).toBe(false);
    expect(await cold.canFold("s", f.reader)).toBe(false);
    expect(JSON.stringify(f.kv.get("native-fold/v3/s"))).toBe(before);
});

test("V3 readers and writers reject conversation fields at every metadata level", async () => {
    const f = fixture();
    const raw = f.rows.map((row) => message(row.id, row.data.text as string));
    await f.replay.capture(
        context([message(HEAD_IDS[0], "head"), ...raw]),
        raw,
        f.reader.hostIdentity(),
    );
    f.begin();
    expect(await f.replay.supply({ draft: context([]), reader: f.reader, summary: "head" })).toBe(
        true,
    );
    const cut = f.finish();
    const saved = f.kv.get("native-fold/v3/s") as { payload: string };
    const original = JSON.parse(saved.payload);
    const mutations = [
        (value: typeof original) => {
            value.conversation = "PRIVATE_CONVERSATION";
        },
        (value: typeof original) => {
            value.proof.conversation = "PRIVATE_CONVERSATION";
        },
        (value: typeof original) => {
            value.replay.conversation = "PRIVATE_CONVERSATION";
        },
        (value: typeof original) => {
            value.replay.floor.conversation = "PRIVATE_CONVERSATION";
        },
        (value: typeof original) => {
            value.replay.controls = [[]];
        },
        (value: typeof original) => {
            value.replay.controls = [{ effort: "high", conversation: "PRIVATE_CONVERSATION" }];
        },
        (value: typeof original) => {
            value.replay.upgrade = {
                admissionID: cut.id,
                mode: "bounded",
                conversation: "PRIVATE_CONVERSATION",
            };
        },
        (value: typeof original) => {
            value.replay.blocked = { conversation: "PRIVATE_CONVERSATION" };
        },
    ];
    for (const mutate of mutations) {
        const value = structuredClone(original);
        mutate(value);
        expect(validAdmissionV3(value)).toBe(false);
        expect(() => encodeAdmissionV3(value)).toThrow(
            "Unsupported native fold admission metadata",
        );
        const payload = JSON.stringify(value);
        f.kv.set("native-fold/v3/s", { payload, digest: foldDigest(payload) });
        expect(await f.make().admits("s", cut, f.reader)).toBe(false);
    }
});

test("v3 admission binds the stored checkpoint note, and a restart takes the head from Magic Context's m[0]", async () => {
    const f = fixture(3);
    const head = "<session-history>frozen history head</session-history>";
    f.db
        .prepare("UPDATE session_meta SET cached_m0_bytes=? WHERE session_id='s'")
        .run(Buffer.from(head));
    const raw = f.rows.map((row) => message(row.id, row.data.text as string));
    await f.replay.capture(
        context([message(HEAD_IDS[0], head), ...raw]),
        raw,
        f.reader.hostIdentity(),
    );
    f.begin();
    expect(
        await f.replay.supply({
            draft: context([]),
            reader: f.reader,
            summary: head,
            checkpointText: CHECKPOINT_NOTE,
        }),
    ).toBe(true);
    const cut = f.finish(CHECKPOINT_NOTE);
    // The proofs are compared with the host's stored row, which holds the note.
    expect(isAdmittedLocalCheckpoint(f.cache, "s", cut)).toBe(true);
    const cold = f.make();
    expect(await cold.replayAdmission("s", cut, f.reader)).toBe("native");
    expect(await cold.admits("s", cut, f.reader)).toBe(true);
    const restored = await cold.restore("s", cut, "p/m", f.reader.hostIdentity(), {
        bounded: true,
    });
    expect(JSON.stringify(restored)).toBe(JSON.stringify(raw));
    // A restored checkpoint is never read back as the served history head.
    expect(await cold.baseline("s")).toBe(head);
    expect(JSON.stringify([...f.kv.values()])).not.toContain("frozen history head");
});

for (const withTail of [true, false]) {
    test(`covering a checkpoint with a foreign saved admission and a pending upgrade commits only the upgrade (${withTail ? "tail" : "no tail"})`, async () => {
        const f = fixture();
        const { cut } = await oldReceipt(f);
        const draft = context([message(cut.id, "host checkpoint")]);
        expect(await f.replay.prepareLegacyUpgrade({ draft, cut, reader: f.reader })).toBe(true);
        // Another writer saved a V3 admission for this checkpoint from a
        // different host database file after the upgrade was staged.
        const foreign = encodeAdmissionV3({
            version: 3,
            proof: {
                sessionID: "s",
                admissionID: cut.id,
                sourceDigest: foldDigest("another-host-file"),
                summaryDigest: foldDigest(cut.data.summary ?? ""),
                historyDigest: foldDigest("[]"),
            },
            replay: {
                floor: {
                    kind: "host-checkpoint",
                    id: cut.id,
                    seq: cut.seq,
                    after: cut.seq - 1,
                    digest: foldDigest(JSON.stringify(cut)),
                },
                controls: [],
                retiredInstructionIDs: ["foreign"],
            },
        });
        f.kv.set("native-fold/v3/s", { payload: foreign, digest: foldDigest(foreign) });
        if (!withTail) await f.replay.storage.forget("s");
        await f.replay.checkpointCovered("s", cut.id, f.reader.hostIdentity());
        expect(JSON.stringify(f.kv.get("native-fold/v3/s"))).toContain(foldDigest(foreign));
        expect(await f.replay.commitLegacyUpgrade("s", true)).toBe(true);
        const committed = JSON.parse((f.kv.get("native-fold/v3/s") as { payload: string }).payload);
        expect(committed.proof.sourceDigest).toBe(foldDigest(f.reader.hostIdentity()));
        // A staged upgrade never has a host-checkpoint floor, so covering the
        // checkpoint has nothing to mark on it; the foreign fields stay out.
        expect(committed.replay.floor.kind).not.toBe("host-checkpoint");
        expect(committed.replay.retiredInstructionIDs ?? []).not.toContain("foreign");
        expect(committed.replay.withoutRecentContext).toBeUndefined();
        expect(committed.replay.upgrade).toMatchObject({ admissionID: cut.id });
    });
}

// The in-memory capture state names the host database file it was read from.
// Each test below changes the reader's identity (a backup moved over the path)
// and checks that one memory reader drops the earlier file's state. They mock
// the identity on one file, so they test the comparison logic only; the tests
// in capture-source.test.ts use two real files and prove that the other file's
// rows stay out of a request.
const otherFile = (f: ReturnType<typeof fixture>) =>
    spyOn(f.reader, "hostIdentity").mockReturnValue("replacement-host");
const effort = {
    role: "system",
    content: [{ type: "effort", effort: "low", previous: "high" }],
} as V2Message;

test("a protocol-2 capture on another file starts its cached rows afresh", async () => {
    const f = fixture(3);
    const replay = f.make(2);
    const raw = f.rows.map((row) => message(row.id, row.data.text as string));
    await replay.capture(
        context([message(HEAD_IDS[0], "head"), ...raw]),
        raw,
        f.reader.hostIdentity(),
    );
    expect(replay.storage.rows("s", -1, 10).map((row) => row.id)).toEqual(["u1", "u2", "u3"]);
    const identity = otherFile(f);
    try {
        const tail = [raw[2]!];
        await replay.capture(
            context([message(HEAD_IDS[0], "head"), ...tail]),
            tail,
            "replacement-host",
        );
        expect(replay.storage.rows("s", -1, 10).map((row) => row.id)).toEqual(["u3"]);
    } finally {
        identity.mockRestore();
    }
});

test("a protocol-2 supply on another file keeps none of the earlier file's cached rows", async () => {
    const f = fixture(3);
    const replay = f.make(2);
    const raw = f.rows.map((row) => message(row.id, row.data.text as string));
    await replay.capture(
        context([message(HEAD_IDS[0], "head"), ...raw]),
        raw,
        f.reader.hostIdentity(),
    );
    const identity = otherFile(f);
    try {
        f.begin();
        expect(await replay.supply({ draft: context([]), reader: f.reader, summary: "head" })).toBe(
            true,
        );
        expect(replay.storage.rows("s", -1, 10)).toEqual([]);
    } finally {
        identity.mockRestore();
    }
});

test("covering a checkpoint after a file exchange does not extend the earlier file's tail", async () => {
    const f = fixture(2);
    const raw = f.rows.map((row) => message(row.id, row.data.text as string));
    await f.replay.capture(
        context([message(HEAD_IDS[0], "head"), ...raw]),
        raw,
        f.reader.hostIdentity(),
    );
    expect(f.replay.storage.tail("s")).toBeDefined();
    f.begin();
    const cut = f.finish("head");
    const identity = otherFile(f);
    try {
        const payload = encodeAdmissionV3({
            version: 3,
            proof: {
                sessionID: "s",
                admissionID: cut.id,
                sourceDigest: foldDigest("replacement-host"),
                summaryDigest: foldDigest("head"),
                historyDigest: foldDigest("[]"),
            },
            replay: { floor: floorFor(cut, "host-checkpoint"), controls: [] },
        });
        f.kv.set("native-fold/v3/s", { payload, digest: foldDigest(payload) });
        await f.replay.checkpointCovered("s", cut.id, "replacement-host");
        const saved = f.kv.get("native-fold/v3/s") as { payload: string };
        expect(JSON.parse(saved.payload).replay.withoutRecentContext).toBe(true);
        expect(f.replay.storage.tail("s")).toBeUndefined();
    } finally {
        identity.mockRestore();
    }
});

for (const forgotten of [false, true]) {
    test(`a legacy upgrade commit ignores a replay retained from another file${forgotten ? " or from a file no longer recorded" : ""}`, async () => {
        const f = fixture();
        const { cut } = await oldReceipt(f);
        const draft = context([message(cut.id, "host checkpoint")]);
        expect(await f.replay.prepareLegacyUpgrade({ draft, cut, reader: f.reader })).toBe(true);
        const identity = otherFile(f);
        try {
            // Another writer saved this checkpoint's admission from the new file
            // after the upgrade was staged; admitting it retains its replay.
            const payload = encodeAdmissionV3({
                version: 3,
                proof: {
                    sessionID: "s",
                    admissionID: cut.id,
                    sourceDigest: foldDigest("replacement-host"),
                    summaryDigest: foldDigest(cut.data.summary ?? ""),
                    historyDigest: foldDigest("[]"),
                },
                replay: {
                    floor: floorFor(f.rows[0]!, "start"),
                    controls: [],
                    retiredInstructionIDs: ["other-file"],
                },
            });
            f.kv.set("native-fold/v3/s", { payload, digest: foldDigest(payload) });
            await f.replay.admits("s", cut, f.reader);
            expect(f.replay.storage.tail("s")?.data).toContain("other-file");
            // An eviction between a write and its record leaves the file unknown.
            if (forgotten)
                (
                    f.replay as unknown as { memorySources: Map<string, string> }
                ).memorySources.delete("s");
        } finally {
            identity.mockRestore();
        }
        expect(await f.replay.commitLegacyUpgrade("s", true)).toBe(true);
        const committed = JSON.parse((f.kv.get("native-fold/v3/s") as { payload: string }).payload);
        expect(committed.proof.sourceDigest).toBe(foldDigest(f.reader.hostIdentity()));
        expect(committed.replay.retiredInstructionIDs ?? []).not.toContain("other-file");
        expect(committed.replay.upgrade).toMatchObject({ admissionID: cut.id });
    });
}

test("an edited admission commit ignores a replay retained from another file", async () => {
    const f = fixture(3);
    const raw = f.rows.map((row) => message(row.id, row.data.text as string));
    await f.replay.capture(
        context([message(HEAD_IDS[0], "head"), ...raw]),
        raw,
        f.reader.hostIdentity(),
    );
    f.begin();
    expect(await f.replay.supply({ draft: context([]), reader: f.reader, summary: "head" })).toBe(
        true,
    );
    const cut = f.finish();
    const before = JSON.stringify(f.kv.get("native-fold/v3/s"));
    f.rows[0]!.data.text = "edited first source row";
    const cold = f.make();
    expect(await cold.admits("s", cut, f.reader)).toBe(false);
    const identity = otherFile(f);
    try {
        // A capture of the new file retains a replay with an effort change.
        const current = [...raw.slice(1), effort];
        await cold.capture(
            context([message(HEAD_IDS[0], "head"), ...current]),
            current,
            "replacement-host",
            undefined,
            "u1",
        );
        expect(cold.storage.tail("s")?.data).toContain("effort");
    } finally {
        identity.mockRestore();
    }
    expect(JSON.stringify(f.kv.get("native-fold/v3/s"))).toBe(before);
    expect(await cold.commitEditedAdmission("s")).toBe(true);
    const committed = JSON.parse((f.kv.get("native-fold/v3/s") as { payload: string }).payload);
    expect(committed.replay.controls).toEqual([]);
});

test("admitting another file's checkpoint keeps none of the earlier file's cached rows", async () => {
    const f = fixture(2);
    const raw = f.rows.map((row) => message(row.id, row.data.text as string));
    await f.replay.capture(
        context([message(HEAD_IDS[0], "head"), ...raw]),
        raw,
        f.reader.hostIdentity(),
    );
    expect(f.replay.storage.rows("s", -1, 10).map((row) => row.id)).toEqual(["u1", "u2"]);
    f.begin();
    const cut = f.finish("head");
    const identity = otherFile(f);
    try {
        const payload = encodeAdmissionV3({
            version: 3,
            proof: {
                sessionID: "s",
                admissionID: cut.id,
                sourceDigest: foldDigest("replacement-host"),
                summaryDigest: foldDigest("head"),
                historyDigest: foldDigest("[]"),
            },
            replay: { floor: floorFor(f.rows[0]!, "start"), controls: [] },
        });
        f.kv.set("native-fold/v3/s", { payload, digest: foldDigest(payload) });
        await f.replay.admits("s", cut, f.reader);
        expect(f.replay.storage.rows("s", -1, 10)).toEqual([]);
    } finally {
        identity.mockRestore();
    }
});

test("forgetting a session also forgets which file its memory came from", async () => {
    const f = fixture(2);
    const raw = f.rows.map((row) => message(row.id, row.data.text as string));
    await f.replay.capture(
        context([message(HEAD_IDS[0], "head"), ...raw]),
        raw,
        f.reader.hostIdentity(),
    );
    await f.replay.forget("s");
    const identity = otherFile(f);
    try {
        // Nothing is left to drop, so the new file's capture is not a replacement.
        await f.replay.capture(
            context([message(HEAD_IDS[0], "head"), ...raw]),
            raw,
            "replacement-host",
        );
        expect(f.logs.filter((line) => line.includes("capture skipped"))).toEqual([]);
        expect(f.replay.storage.tail("s")).toBeDefined();
    } finally {
        identity.mockRestore();
    }
});

test("a legacy upgrade does not join a blob payload from another file to its rows", async () => {
    const f = fixture(4);
    const hash = "e3".repeat(32);
    f.rows[1] = {
        ...f.rows[1]!,
        data: {
            text: "message 2",
            files: [
                {
                    mime: "text/plain",
                    source: { type: "inline" },
                    name: "notes.txt",
                    uri: `media:${hash}`,
                },
            ],
        },
    };
    const reader = f.reader as unknown as {
        mediaBlob(hash: string): string | null | undefined;
        close(): void;
    };
    const read: string[] = [];
    let closes = 0;
    reader.mediaBlob = (requested) => {
        read.push(requested);
        return Buffer.from("hello").toString("base64");
    };
    reader.close = () => {
        closes++;
    };
    const { cut } = await oldReceipt(f);
    const draft = context([message(cut.id, "host checkpoint")]);
    expect(await f.replay.prepareLegacyUpgrade({ draft, cut, reader: f.reader })).toBe(true);
    read.length = 0;
    closes = 0;
    const identity = otherFile(f);
    try {
        expect(() => f.replay.legacyUpgradeInput("s", draft.model)).toThrow(
            "Host database file changed during upgrade",
        );
    } finally {
        identity.mockRestore();
    }
    expect(read).toEqual([]);
    expect(closes).toBe(1);
});

test("a protocol-2 cached restore records its file so the next supply keeps the rows", async () => {
    const f = fixture(3);
    const raw = f.rows.map((row) => message(row.id, row.data.text as string));
    const first = f.make(2);
    await first.capture(
        context([message(HEAD_IDS[0], "head"), ...raw]),
        raw,
        f.reader.hostIdentity(),
    );
    f.begin();
    expect(await first.supply({ draft: context([]), reader: f.reader, summary: "head" })).toBe(
        true,
    );
    const cut = f.finish("head");
    // A cold owner rebuilds its cache from the host through restore alone.
    const cold = f.make(2);
    expect(await cold.restore("s", cut, "p/m", f.reader.hostIdentity())).toBeDefined();
    expect(cold.storage.rows("s", -1, 10).map((row) => row.id)).toEqual(["u1", "u2", "u3"]);
    f.begin();
    expect(await cold.supply({ draft: context([]), reader: f.reader, summary: "head" })).toBe(true);
    expect(cold.storage.rows("s", -1, 10).map((row) => row.id)).toEqual(["u1", "u2", "u3"]);
    expect(f.logs.filter((line) => line.includes("capture skipped"))).toEqual([]);
});

test("a protocol-2 supply records its file so the next one keeps its tail", async () => {
    const f = fixture(3);
    // A cold owner whose only cache write is the supply's own tail.
    const replay = f.make(2);
    f.begin();
    expect(await replay.supply({ draft: context([]), reader: f.reader, summary: "head" })).toBe(
        true,
    );
    expect(await replay.baseline("s")).toBe("head");
    f.finish("head");
    f.begin();
    expect(await replay.supply({ draft: context([]), reader: f.reader, summary: "head" })).toBe(
        true,
    );
    expect(await replay.baseline("s")).toBe("head");
    expect(f.logs.filter((line) => line.includes("capture skipped"))).toEqual([]);
});

test("a protocol-2 restore for another file rebuilds from the store instead of the cache", async () => {
    const f = fixture(3);
    const replay = f.make(2);
    const raw = f.rows.map((row) => message(row.id, row.data.text as string));
    await replay.capture(
        context([message(HEAD_IDS[0], "head"), ...raw]),
        raw,
        f.reader.hostIdentity(),
    );
    f.begin();
    expect(await replay.supply({ draft: context([]), reader: f.reader, summary: "head" })).toBe(
        true,
    );
    const cut = f.finish("head");
    expect(await replay.restore("s", cut, "p/m", f.reader.hostIdentity())).toBeDefined();
    const warmReads = f.loads.length;
    expect(await replay.restore("s", cut, "p/m", f.reader.hostIdentity())).toBeDefined();
    expect(f.loads.length).toBe(warmReads);
    const identity = otherFile(f);
    try {
        expect(await replay.restore("s", cut, "p/m", "replacement-host")).toBeDefined();
        expect(f.loads.length).toBeGreaterThan(warmReads);
    } finally {
        identity.mockRestore();
    }
    expect(f.logs.filter((line) => line.includes("capture skipped"))).toHaveLength(1);
});
