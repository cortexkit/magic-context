import { expect, it, jest, spyOn } from "bun:test";
import { mkdirSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { pathToFileURL } from "node:url";
import * as ordinalWarmup from "../../hooks/magic-context/raw-ordinal-warmup";
import * as logger from "../../shared/logger";
import { Database } from "../../shared/sqlite";
import { fixture, hostStore, messageId, SESSION } from "./__tests__/host-stalls.fixture";
import {
    closeCompactionMarkerDb,
    getPreparedCompactionMarkerSummaryIds,
    injectCompactionMarker,
    prepareCompactionMarkerCandidates,
    replaceCompactionMarker,
} from "./compaction-marker";
import { prepareMarkerCandidateBasis } from "./compaction-marker-candidates";

/** Use a separate channel so the test handshake is not a candidate-protocol reply. */
function markerBarrier(name: string) {
    const channel = new BroadcastChannel(name);
    const ready = Promise.withResolvers<void>();
    channel.onmessage = ({ data }) => {
        if (data === "ready") ready.resolve();
    };
    return {
        ready: ready.promise,
        release: () => channel.postMessage("release"),
        close: () => channel.close(),
        workerCode: `
            const barrier = new BroadcastChannel(${JSON.stringify(name)});
            const release = new Promise((resolve) => {
                barrier.onmessage = ({ data }) => { if (data === 'release') resolve(); };
            });`,
    };
}

it("an unloadable candidate worker reports its file once and retains the marker", async () => {
    const f = fixture();
    const oldHome = process.env.XDG_DATA_HOME;
    process.env.XDG_DATA_HOME = f.dir;
    mkdirSync(join(f.dir, "opencode"));
    const db = hostStore(join(f.dir, "opencode/opencode.db"), 20);
    const logs = spyOn(logger, "log");
    try {
        expect(await prepareCompactionMarkerCandidates(SESSION)).toBe(true);
        expect(
            injectCompactionMarker({
                sessionId: SESSION,
                endMessageId: messageId(12),
                endOrdinal: 13,
                summaryText: "summary",
                directory: f.dir,
            }),
        ).not.toBeNull();
        const before = db.prepare("SELECT id,data FROM message ORDER BY id").all();
        const entry = join(f.dir, "unloadable-worker.mjs");
        writeFileSync(entry, `throw new Error("candidate worker fixture cannot load");`);
        for (let attempt = 0; attempt < 2; attempt++)
            expect(
                await prepareCompactionMarkerCandidates(SESSION, {
                    entry: new URL(`file://${entry}`),
                }),
            ).toBe(false);
        expect(getPreparedCompactionMarkerSummaryIds(SESSION)).toBeUndefined();
        expect(db.prepare("SELECT id,data FROM message ORDER BY id").all()).toEqual(before);
        const errors = logs.mock.calls.filter(([line]) =>
            String(line).includes("[ERROR] compaction-marker: candidate worker unavailable"),
        );
        expect(errors).toHaveLength(1);
        expect(errors[0]?.[0]).toContain(entry);
        expect(errors[0]?.[0]).toContain("marker unchanged, advancement deferred");
    } finally {
        logs.mockRestore();
        closeCompactionMarkerDb();
        db.close();
        process.env.XDG_DATA_HOME = oldHome;
        f.cleanup();
    }
});

it("marker receipt mismatch defers the advance without deleting any current marker rows", async () => {
    const f = fixture();
    const oldHome = process.env.XDG_DATA_HOME;
    process.env.XDG_DATA_HOME = f.dir;
    mkdirSync(join(f.dir, "opencode"));
    const path = join(f.dir, "opencode/opencode.db");
    const db = hostStore(path, 20);
    const forbidden = spyOn(ordinalWarmup, "prewarmRawSessionOrdinalsForDb").mockImplementation(
        () => {
            throw new Error("marker preparation must not warm ordinals");
        },
    );
    const logs = spyOn(logger, "log");
    const barrier = markerBarrier(`${path}:receipt`);
    try {
        expect(await prepareCompactionMarkerCandidates(SESSION)).toBe(true);
        const args = {
            sessionId: SESSION,
            endMessageId: messageId(12),
            endOrdinal: 13,
            summaryText: "summary",
            directory: f.dir,
            resolvedBoundary: { id: messageId(12), timeCreated: 4 },
        };
        const current = injectCompactionMarker(args);
        expect(current).not.toBeNull();
        const beforeParts = db.prepare("SELECT id FROM part ORDER BY id").all();
        const entry = join(f.dir, "delayed-candidates.mjs");
        const sqlite = new URL("../../shared/sqlite.ts", import.meta.url).href;
        const scan = new URL("./compaction-marker-candidates.ts", import.meta.url).href;
        writeFileSync(
            entry,
            `import {parentPort,workerData} from 'node:worker_threads';
            ${barrier.workerCode}
            parentPort.postMessage({kind:'accepted'});
            const {Database}=await import(${JSON.stringify(sqlite)});
            const {scanMarkerCandidateSnapshot}=await import(${JSON.stringify(scan)});
            const db=new Database(workerData.path,{readonly:true});
            const snapshot=scanMarkerCandidateSnapshot(db,workerData.sessionId);db.close();
            barrier.postMessage('ready');
            await release;
            barrier.close();
            parentPort.postMessage({kind:'candidates',snapshot});parentPort.close();`,
        );
        const pending = prepareCompactionMarkerCandidates(SESSION, {
            entry: pathToFileURL(entry),
            acceptMs: 60000,
            resultMs: 120000,
        });
        await Promise.race([
            barrier.ready,
            pending.then(() => {
                throw new Error("candidate discovery settled before the worker held its snapshot");
            }),
        ]);
        const peer = new Database(path);
        try {
            peer.prepare("INSERT INTO message VALUES (?,?,?,?,?)").run(
                "concurrent-summary",
                SESSION,
                null,
                100,
                JSON.stringify({ role: "assistant", summary: true, finish: "stop" }),
            );
        } finally {
            peer.close();
        }
        barrier.release();
        expect(await pending).toBe(false);
        const before = db.prepare("SELECT id FROM message ORDER BY id").all();
        expect(getPreparedCompactionMarkerSummaryIds(SESSION)).toBeUndefined();
        const next = replaceCompactionMarker(current, {
            ...args,
            endMessageId: messageId(15),
            endOrdinal: 16,
            resolvedBoundary: { id: messageId(15), timeCreated: 5 },
        });
        expect(next.kind).toBe("deferred");
        expect(db.prepare("SELECT id FROM message ORDER BY id").all()).toEqual(before);
        expect(db.prepare("SELECT id FROM part ORDER BY id").all()).toEqual(beforeParts);
        expect(
            logs.mock.calls.filter(([line]) =>
                String(line).includes("summary set or frontier changed during discovery"),
            ),
        ).toHaveLength(1);
        expect(forbidden).not.toHaveBeenCalled();
    } finally {
        barrier.release();
        barrier.close();
        logs.mockRestore();
        forbidden.mockRestore();
        closeCompactionMarkerDb();
        db.close();
        process.env.XDG_DATA_HOME = oldHome;
        f.cleanup();
    }
}, 30_000);

// Marker discovery jobs for one store share a worker thread and run one at a
// time, and one session's part scan can take many seconds. A discovery queued
// behind it must count its accept deadline from when its own job starts, not
// from when it was queued; otherwise it fails with a misleading worker error.
it("a discovery queued behind another session's long scan on the shared worker still succeeds", async () => {
    const f = fixture();
    const path = join(f.dir, "host.db");
    const db = hostStore(path, 20);
    const entry = join(f.dir, "queued-discovery.mjs");
    const barrier = markerBarrier(`${path}:queue`);
    writeFileSync(
        entry,
        `import {serveWorkerJobs} from ${JSON.stringify(new URL("../../shared/reusable-worker-entry.ts", import.meta.url).href)};
        serveWorkerJobs(async (input, port) => {
            port.postMessage({kind:'accepted'});
            if (input.sessionId === 'long-scan') {
                ${barrier.workerCode}
                barrier.postMessage('ready');
                await release;
                barrier.close();
            }
            const {Database} = await import(${JSON.stringify(new URL("../../shared/sqlite.ts", import.meta.url).href)});
            const {scanMarkerCandidateSnapshot} = await import(${JSON.stringify(new URL("./compaction-marker-candidates.ts", import.meta.url).href)});
            const db = new Database(input.path, {readonly: true});
            const snapshot = scanMarkerCandidateSnapshot(db, input.sessionId, input.references !== false);
            db.close();
            port.postMessage({kind: 'candidates', snapshot});
        });`,
    );
    const options = {
        entry: pathToFileURL(entry),
        shareWorker: true,
        acceptMs: 300,
        resultMs: 60_000,
    };
    const logs = spyOn(logger, "log");
    jest.useFakeTimers({ doNotFake: ["setImmediate", "queueMicrotask"] });
    const accepted = Promise.withResolvers<void>();
    const schedule = setTimeout;
    const timers = spyOn(globalThis, "setTimeout").mockImplementation(((fn, delay, ...args) => {
        if (delay === options.resultMs) accepted.resolve();
        return schedule(fn, delay, ...args);
    }) as typeof setTimeout);
    const pending: Promise<boolean>[] = [];
    try {
        const long = prepareMarkerCandidateBasis(db, "long-scan", options);
        pending.push(long);
        await Promise.race([
            Promise.all([barrier.ready, accepted.promise]),
            long.then(() => {
                throw new Error("long candidate scan settled before entering its worker barrier");
            }),
        ]);
        const queued = prepareMarkerCandidateBasis(db, "queued", options);
        pending.push(queued);
        // The first scan is held past an accept deadline, but not its result deadline.
        jest.advanceTimersByTime(1_000);
        expect(
            logs.mock.calls.filter(([line]) => String(line).includes("worker deadline exceeded")),
        ).toHaveLength(0);
        barrier.release();
        expect(await long).toBe(true);
        expect(await queued).toBe(true);
    } finally {
        barrier.release();
        await Promise.allSettled(pending);
        barrier.close();
        timers.mockRestore();
        jest.useRealTimers();
        logs.mockRestore();
        db.close();
        f.cleanup();
    }
}, 30_000);
