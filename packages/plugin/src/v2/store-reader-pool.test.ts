import { Database } from "bun:sqlite";
import { expect, jest, spyOn, test } from "bun:test";
import * as fs from "node:fs";
import { renameSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { createTestTempDirFromPath } from "../shared/test-temp-dir";
import { getV2StoreReaderDebugCounters, V2StoreReader, V2StoreReaderPool } from "./store-reader";

function fixture(path: string, id = "m1") {
    const writer = new Database(path);
    writer.exec(`
        CREATE TABLE session_message(id TEXT PRIMARY KEY, session_id TEXT, type TEXT, seq INTEGER, time_created INTEGER, data TEXT);
        INSERT INTO session_message VALUES ('${id}', 's', 'user', 1, 0, '{"text":"original"}');`);
    return writer;
}

test("pooled readers reuse one handle but see WAL edits and reject a closed lease", () => {
    const root = createTestTempDirFromPath(join(tmpdir(), "mc-reader-pool-"));
    const path = join(root, "store.db");
    const writer = fixture(path);
    writer.exec("PRAGMA journal_mode=WAL");
    writer.exec("UPDATE session_message SET time_created = 1");
    const pool = new V2StoreReaderPool();
    const before = getV2StoreReaderDebugCounters();
    try {
        const first = pool.open(path);
        expect(first.messageById("s", "m1")?.data).toEqual({ text: "original" });
        first.close();
        expect(() => first.sequenceForId("s", "m1")).toThrow("closed");
        writer
            .prepare("UPDATE session_message SET data = ? WHERE id = 'm1'")
            .run('{"text":"edited"}');
        const next = pool.open(path);
        expect(next.messageById("s", "m1")?.data).toEqual({ text: "edited" });
        next.close();
        const after = getV2StoreReaderDebugCounters();
        expect(after.readersOpened - before.readersOpened).toBe(1);
        expect(after.readersClosed - before.readersClosed).toBe(0);
        pool.close();
        expect(getV2StoreReaderDebugCounters().readersClosed - before.readersClosed).toBe(1);
        expect(() => pool.open(path)).toThrow("closed");
    } finally {
        pool.close();
        writer.close();
        rmSync(root, { recursive: true, force: true });
    }
});

test("a close while the pool is held keeps serving readers and closes after the last release", () => {
    const root = createTestTempDirFromPath(join(tmpdir(), "mc-reader-hold-"));
    const path = join(root, "store.db");
    fixture(path).close();
    const pool = new V2StoreReaderPool();
    try {
        const first = pool.hold();
        const second = pool.hold();
        pool.close();
        expect(pool.isClosed()).toBe(false);
        // A held run's next poll still gets a reader while the pool is closing.
        const reader = pool.open(path);
        expect(reader.sequenceForId("s", "m1")).toBe(1);
        reader.close();
        // Nothing new may take a hold once closing has started.
        expect(() => pool.hold()).toThrow("closed");
        first();
        first();
        expect(pool.isClosed()).toBe(false);
        second();
        expect(pool.isClosed()).toBe(true);
        expect(() => pool.open(path)).toThrow("Store reader pool is closed");
    } finally {
        pool.close();
        rmSync(root, { recursive: true, force: true });
    }
});

test("closeWhenIdle closes an idle pool at once and bounds its wait on a held one", async () => {
    jest.useFakeTimers({ doNotFake: ["setImmediate"] });
    const settle = () => new Promise<void>((resolve) => setImmediate(resolve));
    const held = new V2StoreReaderPool();
    const release = held.hold();
    const released = new V2StoreReaderPool();
    const releaseEarly = released.hold();
    try {
        const idle = new V2StoreReaderPool();
        let idleResult: boolean | undefined;
        void idle.closeWhenIdle(10_000).then((closed) => {
            idleResult = closed;
        });
        await settle();
        expect(idleResult).toBe(true);

        let heldResult: boolean | undefined;
        void held.closeWhenIdle(30).then((closed) => {
            heldResult = closed;
        });
        jest.advanceTimersByTime(29);
        await settle();
        expect(heldResult).toBeUndefined();
        jest.advanceTimersByTime(1);
        await settle();
        expect(heldResult).toBe(false);
        expect(held.isClosed()).toBe(false);
        release();
        expect(held.isClosed()).toBe(true);

        let releasedResult: boolean | undefined;
        void released.closeWhenIdle(10_000).then((closed) => {
            releasedResult = closed;
        });
        await settle();
        expect(releasedResult).toBeUndefined();
        releaseEarly();
        await settle();
        expect(releasedResult).toBe(true);
        expect(released.isClosed()).toBe(true);
    } finally {
        release();
        releaseEarly();
        jest.useRealTimers();
    }
});

test.each([
    "cached",
    "evicted",
])("closeWhenIdle reports incomplete closure while a %s reader is leased", async (placement) => {
    const root = createTestTempDirFromPath(join(tmpdir(), "mc-reader-lease-drain-"));
    const path = join(root, "store.db");
    fixture(path).close();
    const pool = new V2StoreReaderPool(1);
    const lease = pool.open(path);
    jest.useFakeTimers();
    try {
        if (placement === "evicted") {
            const secondPath = join(root, "second.db");
            fixture(secondPath).close();
            pool.open(secondPath).close();
        }
        const expired = pool.closeWhenIdle(0);
        jest.runOnlyPendingTimers();
        expect(await expired).toBe(false);
        expect(pool.isClosed()).toBe(false);
        expect(() => pool.open(path)).toThrow("Store reader pool is closed");
        expect(lease.sequenceForId("s", "m1")).toBe(1);

        const drained = pool.closeWhenIdle(10_000);
        lease.close();
        expect(await drained).toBe(true);
        expect(pool.isClosed()).toBe(true);
    } finally {
        lease.close();
        pool.close();
        jest.useRealTimers();
        rmSync(root, { recursive: true, force: true });
    }
});

test("pool bounds retained handles and rechecks generation after file replacement", () => {
    const root = createTestTempDirFromPath(join(tmpdir(), "mc-reader-inode-"));
    const path = join(root, "store.db");
    const secondPath = join(root, "second.db");
    fixture(path).close();
    fixture(secondPath, "m2").close();
    const pool = new V2StoreReaderPool(1);
    try {
        const lease = pool.open(path);
        const second = pool.open(secondPath);
        second.close();
        // Eviction cannot close a handle still owned by another caller.
        expect(lease.sequenceForId("s", "m1")).toBe(1);
        lease.close();
        const reopened = pool.open(path);
        reopened.close();
        renameSync(path, join(root, "old.db"));
        fixture(path, "replacement").close();
        const replacement = pool.open(path);
        expect(replacement.sequenceForId("s", "m1")).toBeUndefined();
        expect(replacement.sequenceForId("s", "replacement")).toBe(1);
        replacement.close();
        renameSync(path, join(root, "old2.db"));
        const v1 = new Database(path);
        v1.exec(
            "CREATE TABLE message(id TEXT PRIMARY KEY, session_id TEXT, data TEXT); CREATE TABLE part(id TEXT PRIMARY KEY)",
        );
        v1.close();
        expect(() => pool.open(path)).toThrow();
        rmSync(path);
        expect(() => pool.open(path)).toThrow();
    } finally {
        pool.close();
        rmSync(root, { recursive: true, force: true });
    }
});

test("message timing projection is bounded, session-scoped and observes completion edits", () => {
    const root = createTestTempDirFromPath(join(tmpdir(), "mc-reader-times-"));
    const path = join(root, "store.db");
    const writer = fixture(path);
    const pool = new V2StoreReaderPool();
    const insert = writer.prepare(
        "INSERT INTO session_message VALUES (?, ?, 'assistant', ?, ?, ?)",
    );
    const ids = Array.from({ length: 501 }, (_, index) => `timed-${index}`);
    for (const [index, id] of ids.entries())
        insert.run(
            id,
            "s",
            index + 2,
            index === 0 ? null : 1000 + index,
            JSON.stringify({ time: { created: 2000 + index, completed: 3000 + index } }),
        );
    insert.run("other-session", "other", 1, 4000, '{"time":{"completed":5000}}');
    const reader = pool.open(path);
    try {
        expect(reader.messageTimes("s", [])).toEqual(new Map());
        const times = reader.messageTimes("s", [...ids, "other-session", "missing"]);
        expect(times.size).toBe(501);
        expect(times.get("timed-0")).toEqual({ created: 2000, completed: 3000 });
        expect(times.get("timed-500")).toEqual({ created: 1500, completed: 3500 });
        expect(times.has("other-session")).toBe(false);
        expect(times.has("missing")).toBe(false);
        writer
            .prepare("UPDATE session_message SET data = ? WHERE id = ?")
            .run('{"time":{"completed":9999}}', "timed-500");
        expect(reader.messageTimes("s", ["timed-500"]).get("timed-500")).toEqual({
            created: 1500,
            completed: 9999,
        });
    } finally {
        reader.close();
        pool.close();
        writer.close();
        rmSync(root, { recursive: true, force: true });
    }
});

for (const pooled of [true, false]) {
    test(`a ${pooled ? "pooled" : "standalone"} open confirms the replacement it actually reads`, () => {
        const root = createTestTempDirFromPath(join(tmpdir(), "mc-reader-open-race-"));
        const path = join(root, "store.db");
        const nextPath = join(root, "next.db");
        fixture(path, "old").close();
        fixture(nextPath, "new").close();
        const pool = new V2StoreReaderPool();
        const original = new V2StoreReader(path);
        const oldIdentity = original.hostIdentity();
        original.close();
        const stat = fs.statSync;
        let swapped = false;
        const spy = spyOn(fs, "statSync").mockImplementation((...args) => {
            const result = stat(...args);
            if (args[0] === path && !swapped) {
                swapped = true;
                renameSync(nextPath, path);
            }
            return result;
        });
        try {
            const lease = pooled ? pool.open(path) : new V2StoreReader(path);
            try {
                expect(swapped).toBe(true);
                expect(lease.messageById("s", "new")?.data.text).toBe("original");
                const replacement = new V2StoreReader(path);
                try {
                    expect(replacement.hostIdentity()).not.toBe(oldIdentity);
                    expect(lease.hostIdentity()).toBe(replacement.hostIdentity());
                } finally {
                    replacement.close();
                }
            } finally {
                lease.close();
            }
        } finally {
            spy.mockRestore();
            pool.close();
            rmSync(root, { recursive: true, force: true });
        }
    });
}

test("two replacements during open fail acquisition without publishing a connection", () => {
    const root = createTestTempDirFromPath(join(tmpdir(), "mc-reader-open-retry-"));
    const path = join(root, "store.db");
    const nextPath = join(root, "next.db");
    const lastPath = join(root, "last.db");
    fixture(path, "first").close();
    fixture(nextPath, "second").close();
    fixture(lastPath, "third").close();
    const pool = new V2StoreReaderPool();
    const before = getV2StoreReaderDebugCounters();
    const stat = fs.statSync;
    let stats = 0;
    const spy = spyOn(fs, "statSync").mockImplementation((...args) => {
        const result = stat(...args);
        if (args[0] === path) {
            stats++;
            if (stats === 1) renameSync(nextPath, path);
            if (stats === 3) renameSync(lastPath, path);
        }
        return result;
    });
    try {
        expect(() => pool.open(path).close()).toThrow();
        expect(stats).toBe(4);
        expect(getV2StoreReaderDebugCounters().openReaders).toBe(before.openReaders);
        const lease = pool.open(path);
        try {
            expect(lease.sequenceForId("s", "third")).toBe(1);
        } finally {
            lease.close();
        }
    } finally {
        spy.mockRestore();
        pool.close();
        rmSync(root, { recursive: true, force: true });
    }
});

for (const field of ["dev", "ino", "birthtimeMs"] as const) {
    test(`pooled and standalone readers agree after only ${field} changes`, () => {
        const root = createTestTempDirFromPath(join(tmpdir(), "mc-reader-identity-"));
        const path = join(root, "store.db");
        fixture(path).close();
        const pool = new V2StoreReaderPool();
        const stat = fs.statSync;
        const spy = spyOn(fs, "statSync");
        try {
            const first = pool.open(path);
            const original = first.hostIdentity();
            first.close();
            const before = getV2StoreReaderDebugCounters().readersOpened;
            spy.mockImplementation((...args) => {
                const result = stat(...args);
                if (args[0] === path && result && typeof result[field] === "number") {
                    result[field] += 1;
                }
                return result;
            });

            const pooled = pool.open(path);
            const pooledIdentity = pooled.hostIdentity();
            pooled.close();
            const poolOpens = getV2StoreReaderDebugCounters().readersOpened - before;

            const standalone = new V2StoreReader(path);
            const standaloneIdentity = standalone.hostIdentity();
            standalone.close();

            expect(pooledIdentity).toBe(standaloneIdentity);
            expect(pooledIdentity === original).toBe(field === "dev");
            expect(poolOpens).toBe(field === "dev" ? 0 : 1);
        } finally {
            spy.mockRestore();
            pool.close();
            rmSync(root, { recursive: true, force: true });
        }
    });
}

test("path stats: a pooled miss confirms twice, a hit checks once, and standalone confirms twice", () => {
    const root = createTestTempDirFromPath(join(tmpdir(), "mc-reader-stat-counts-"));
    const path = join(root, "store.db");
    fixture(path).close();
    const pool = new V2StoreReaderPool();
    const stat = fs.statSync;
    let count = 0;
    const spy = spyOn(fs, "statSync").mockImplementation((...args) => {
        if (args[0] === path) count++;
        return stat(...args);
    });
    try {
        const first = pool.open(path);
        first.hostIdentity();
        first.close();
        expect(count).toBe(2);
        count = 0;
        const warm = pool.open(path);
        warm.hostIdentity();
        warm.close();
        expect(count).toBe(1);
        count = 0;
        const standalone = new V2StoreReader(path);
        standalone.hostIdentity();
        standalone.close();
        expect(count).toBe(2);
    } finally {
        spy.mockRestore();
        pool.close();
        rmSync(root, { recursive: true, force: true });
    }
});
