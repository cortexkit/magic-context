/// <reference types="bun-types" />

import { afterEach, expect, spyOn, test } from "bun:test";
import {
    appendCompartments,
    getCompartments,
    getRecompPartialRange,
    getRecompStaging,
    getSessionFacts,
    replaceSessionFacts,
    saveRecompStagingPass,
    setRecompPartialRange,
} from "../../features/magic-context/compartment-storage";
import { getOrCreateSessionMeta } from "../../features/magic-context/storage";
import { initializeDatabase } from "../../features/magic-context/storage-db";
import { Database } from "../../shared/sqlite";
import { closeQuietly } from "../../shared/sqlite-helpers";
import type { V2StoreReader } from "../store-reader";
import { checkHistoryBoundary } from "./context";
import { V2RevertMessageCleanup } from "./revert-message-state";

const SESSION = "ses-v2-boundary";
let db: Database | undefined;

afterEach(() => {
    if (db) closeQuietly(db);
    db = undefined;
});

function seed(): Database {
    const database = new Database(":memory:");
    initializeDatabase(database);
    getOrCreateSessionMeta(database, SESSION);
    appendCompartments(database, SESSION, [
        {
            sequence: 0,
            startMessage: 1,
            endMessage: 2,
            startMessageId: "m-1",
            endMessageId: "m-2",
            title: "first",
            content: "first",
        },
        {
            sequence: 1,
            startMessage: 3,
            endMessage: 4,
            startMessageId: "m-3",
            endMessageId: "m-4",
            title: "second",
            content: "second",
        },
    ]);
    db = database;
    return database;
}

/** A host store reader over `rows` (message id to sequence). */
function reader(rows: Record<string, number>) {
    const seqs = Object.values(rows);
    return {
        earliestSequence: () => (seqs.length > 0 ? Math.min(...seqs) : undefined),
        sequenceForId: (_session: string, id: string | null | undefined) =>
            id ? rows[id] : undefined,
    };
}

function traceTransactions(database: Database, trace: string[]) {
    const exec = database.exec.bind(database);
    return spyOn(database, "exec").mockImplementation((sql) => {
        if (sql === "BEGIN IMMEDIATE" || sql === "COMMIT" || sql === "ROLLBACK") trace.push(sql);
        return exec(sql);
    });
}

test("OpenCode 2 store repair non-regression: host reads precede the write lock", () => {
    const database = seed();
    const trace: string[] = [];
    const exec = traceTransactions(database, trace);
    try {
        const result = checkHistoryBoundary(
            database,
            {
                earliestSequence: () => {
                    trace.push("host:earliestSequence");
                    return 1;
                },
                sequenceForId: (_sessionId, messageId) => {
                    trace.push(`host:sequenceForId:${messageId}`);
                    return messageId === "m-2" ? 2 : undefined;
                },
            },
            SESSION,
        );
        expect(result?.kind).toBe("repaired");
        expect(trace).toEqual([
            "host:earliestSequence",
            "host:sequenceForId:m-4",
            "host:sequenceForId:m-2",
            "BEGIN IMMEDIATE",
            "COMMIT",
        ]);
    } finally {
        exec.mockRestore();
    }
});

test("OpenCode 2 committed-revert repair non-regression: host reads precede the write lock", () => {
    const database = seed();
    const trace: string[] = [];
    const source = {
        hostIdentity: () => {
            trace.push("host:hostIdentity");
            return "host-store";
        },
        revertSuffix: () => ({ predecessor: { id: "m-3", seq: 3 }, messageIDs: ["m-4"] }),
        removedRevertMessages: () => new Set(["m-4"]),
        sequenceForId: () => {
            trace.push("host:sequenceForId");
            return undefined;
        },
        close: () => {},
    } satisfies Pick<
        V2StoreReader,
        "hostIdentity" | "revertSuffix" | "removedRevertMessages" | "sequenceForId" | "close"
    >;
    const reader = source as unknown as V2StoreReader;
    const cleanup = new V2RevertMessageCleanup(() => reader);
    cleanup.captureStageProof(SESSION, "m-4");
    expect(cleanup.pruneOnCommit(database, SESSION, "m-4", true)).toBe(true);
    trace.length = 0;
    const exec = traceTransactions(database, trace);
    try {
        expect(cleanup.retireProvenHistory(database, SESSION, reader)?.kind).toBe("repaired");
        expect(trace).toEqual(["host:hostIdentity", "BEGIN IMMEDIATE", "COMMIT"]);
    } finally {
        exec.mockRestore();
    }
});

test("a store holding the session's rows but not the boundary proves the boundary gone", () => {
    const database = seed();
    const result = checkHistoryBoundary(
        database,
        reader({ "m-1": 1, "m-2": 2, "m-3": 3 }),
        SESSION,
    );
    expect(result?.kind).toBe("repaired");
    expect(getCompartments(database, SESSION).map((row) => row.endMessageId)).toEqual(["m-2"]);
});

test("a store with no rows for the session proves nothing", () => {
    // The wrong store, or one the host has not written yet, must not remove
    // compartments just because it cannot find their messages.
    const database = seed();
    const result = checkHistoryBoundary(database, reader({}), SESSION);
    expect(result).toEqual({ kind: "unknown" });
    expect(getCompartments(database, SESSION)).toHaveLength(2);
});

test("a failing store read never blocks the turn", () => {
    const database = seed();
    const result = checkHistoryBoundary(
        database,
        {
            earliestSequence: () => {
                throw new Error("database is locked");
            },
            sequenceForId: () => undefined,
        },
        SESSION,
    );
    expect(result).toBeUndefined();
    expect(getCompartments(database, SESSION)).toHaveLength(2);
});

function seedStaging(database: Database) {
    const facts = [{ category: "constraint", content: "legacy session fact" }];
    replaceSessionFacts(database, SESSION, facts);
    saveRecompStagingPass(database, SESSION, 1, getCompartments(database, SESSION), [
        { category: "constraint", content: "unpublished fact" },
    ]);
    setRecompPartialRange(database, SESSION, { start: 1, end: 4 });
    expect(getRecompStaging(database, SESSION)?.compartments).toHaveLength(2);
    expect(getRecompStaging(database, SESSION)?.facts).toHaveLength(1);
    expect(getSessionFacts(database, SESSION)).toHaveLength(1);
}

function stagedFactCount(database: Database): number {
    return (
        database
            .prepare("SELECT COUNT(*) AS count FROM recomp_facts WHERE session_id = ?")
            .get(SESSION) as { count: number }
    ).count;
}

test("retiring a missing OpenCode 2 summary also discards its stale recomp staging", () => {
    const database = seed();
    seedStaging(database);
    const result = checkHistoryBoundary(
        database,
        reader({ "m-1": 1, "m-2": 2, "m-3": 3 }),
        SESSION,
    );
    expect(result?.kind).toBe("repaired");
    expect(getCompartments(database, SESSION).map((row) => row.endMessageId)).toEqual(["m-2"]);
    expect(getRecompStaging(database, SESSION)).toBeNull();
    expect(stagedFactCount(database)).toBe(0);
    expect(getRecompPartialRange(database, SESSION)).toBeNull();
    expect(getSessionFacts(database, SESSION).map((fact) => fact.content)).toEqual([
        "legacy session fact",
    ]);
});

test("an OpenCode 2 raw-tail revert that retires no summary leaves recomp staging alone", () => {
    const database = seed();
    seedStaging(database);
    const store = { "m-1": 1, "m-2": 2, "m-3": 3, "m-4": 4, "m-5": 5 };
    expect(checkHistoryBoundary(database, reader(store), SESSION)?.kind).toBe("intact");
    const { "m-5": _removed, ...retained } = store;
    expect(checkHistoryBoundary(database, reader(retained), SESSION)?.kind).toBe("intact");
    expect(getRecompStaging(database, SESSION)?.compartments).toHaveLength(2);
    expect(stagedFactCount(database)).toBe(1);
    expect(getRecompPartialRange(database, SESSION)).toEqual({ start: 1, end: 4 });
    expect(getSessionFacts(database, SESSION)).toHaveLength(1);
});
