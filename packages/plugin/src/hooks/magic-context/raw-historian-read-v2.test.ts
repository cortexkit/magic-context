import { expect, it, spyOn } from "bun:test";
import { join } from "node:path";
import {
    contextStore,
    fixture,
    messageId,
    SESSION,
} from "../../features/magic-context/__tests__/host-stalls.fixture";
import { Database } from "../../shared/sqlite";
import { createV2RawMessageProvider, createV2RawMessageReader } from "../../v2/hooks/store";
import { V2StoreReader, V2StoreReaderPool } from "../../v2/store-reader";
import { runCompartmentAgent } from "./compartment-runner-incremental";
import {
    type ProtectedTailBoundarySnapshot,
    validateBoundarySnapshot,
} from "./protected-tail-boundary";
import { validateBoundarySnapshotOffThread } from "./raw-exact-ordinal-read";
import {
    readRawSessionMessageRange,
    readSessionChunk,
    setBoundedRawMessageProvider,
} from "./read-session-chunk";
import { computeRawRangeFingerprint } from "./read-session-true-raw-tokens";

async function withLargeV2History(
    check: (setup: {
        db: Database;
        directory: string;
        snapshot: ProtectedTailBoundarySnapshot;
        rowsRead: () => number;
        clearRows: () => void;
    }) => Promise<void>,
) {
    const f = fixture();
    const path = join(f.dir, "host.db");
    const raw = new Database(path);
    const db = contextStore(join(f.dir, "context.db"));
    const pool = new V2StoreReaderPool();
    const provider = createV2RawMessageProvider(
        createV2RawMessageReader(() => pool.open(path), path),
        SESSION,
    );
    const unregister = setBoundedRawMessageProvider(SESSION, provider);
    const page = spyOn(V2StoreReader.prototype, "messagePage");
    try {
        raw.exec(`CREATE TABLE session_message (id TEXT PRIMARY KEY, session_id TEXT, type TEXT, seq INTEGER, time_created INTEGER, data TEXT);
            CREATE UNIQUE INDEX session_message_session_seq_idx ON session_message(session_id, seq);`);
        const insert = raw.prepare("INSERT INTO session_message VALUES (?, ?, ?, ?, ?, ?)");
        const output = "0123456789abcdef".repeat(12_288);
        raw.transaction(() => {
            for (let i = 1; i <= 240; i++) {
                const data = JSON.stringify({
                    content: [
                        {
                            type: "tool",
                            id: `call-${i}`,
                            name: "read",
                            state: {
                                status: "completed",
                                input: { filePath: "fixture.txt" },
                                content: [{ type: "text", text: output }],
                            },
                        },
                    ],
                });
                insert.run(messageId(i), SESSION, "assistant", i * 2, i, data);
            }
            insert.run("instruction", SESSION, "system", 3, 1, '{"text":"Host instruction"}');
        })();
        const snapshot: ProtectedTailBoundarySnapshot = {
            sessionId: SESSION,
            mode: "incremental-runner",
            offset: 1,
            offsetMessageId: messageId(1),
            protectedTailStart: 238,
            protectedTailStartMessageId: messageId(237),
            eligibleEndOrdinal: 238,
            eligibleEndMessageId: messageId(236),
            rawMessageCountAtTrigger: 241,
            rawLastMessageIdAtTrigger: messageId(240),
            N: 0,
            usagePercentage: 50,
            usageInputTokens: 1000,
            usageSource: "live",
            contextLimit: 128_000,
            executeThresholdPercentage: 65,
            triggerBudget: 1000,
            priorBoundaryOrdinal: 238,
            migrationFloorActive: false,
            providerShapeVersion: "opencode-v1",
            cacheNamespace: `test:${SESSION}`,
            createdAt: 0,
            rawRangeFingerprint: computeRawRangeFingerprint(
                readRawSessionMessageRange(SESSION, 1, 237),
                1,
                238,
            ),
            trueRawEligibleTokens: 1000,
            summaryRemovedEligibleTokens: 1000,
            oversizeAtomicUnit: false,
            boundaryReason: "test-legacy",
        };
        page.mockClear();
        await check({
            db,
            directory: f.dir,
            snapshot,
            rowsRead: () =>
                page.mock.results.reduce(
                    (total, result) => total + (result.type === "return" ? result.value.length : 0),
                    0,
                ),
            clearRows: () => page.mockClear(),
        });
    } finally {
        page.mockRestore();
        unregister();
        pool.close();
        db.close();
        raw.close();
        f.cleanup();
    }
}

it("validates a V2 historian boundary without reading host pages on the serving thread", async () => {
    await withLargeV2History(async ({ db, snapshot, rowsRead, clearRows }) => {
        expect(validateBoundarySnapshot({ db, snapshot })).toEqual({ ok: true });
        expect(rowsRead()).toBe(237);
        clearRows();

        expect(await validateBoundarySnapshotOffThread({ db, snapshot })).toEqual({
            kind: "validated",
            result: { ok: true },
        });
        expect(rowsRead()).toBe(0);
    });
});

it("selects the same V2 historian range without reading host pages on the serving thread", async () => {
    await withLargeV2History(async ({ db, directory, snapshot, rowsRead, clearRows }) => {
        const expected = readSessionChunk(SESSION, 20_000, 1, 238, { captureInputDigests: true });
        expect(expected.text).not.toBe("");
        expect(rowsRead()).toBe(237);
        clearRows();

        const selected: Array<{ start: number; end: number }> = [];
        await runCompartmentAgent({
            client: undefined,
            db,
            directory,
            sessionId: SESSION,
            boundarySnapshot: { ...snapshot, rawRangeFingerprint: "" },
            historianChunkTokens: 20_000,
            memoryEnabled: false,
            forceDrainQuota: true,
            onChunkSelected: (range) => {
                selected.push(range);
                throw new Error("stop after chunk selection");
            },
        });
        expect(selected).toEqual([{ start: expected.startIndex, end: expected.endIndex }]);
        expect(rowsRead()).toBe(0);
    });
});
