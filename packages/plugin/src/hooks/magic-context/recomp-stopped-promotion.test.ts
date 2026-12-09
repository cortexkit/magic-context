import { describe, expect, it, spyOn } from "bun:test";
import { deleteChunkEmbedBackoffForSession } from "../../features/magic-context/compartment-chunk-embedding";
import {
    acquireCompartmentLease,
    isCompartmentLeaseHeld,
} from "../../features/magic-context/compartment-lease";
import {
    appendCompartments,
    clearRecompStaging,
    getCompartments,
    getRecompStaging,
    markRecompStagingKept,
    saveRecompStagingPass,
} from "../../features/magic-context/compartment-storage";
import {
    readSummaryCoverage,
    settleHistoryGapAfterReplacement,
} from "../../features/magic-context/history-gap-recovery";
import { isNoContentCompartment } from "../../features/magic-context/no-content-compartment";
import { appendM0Mutation } from "../../features/magic-context/storage";
import { initializeDatabase } from "../../features/magic-context/storage-db";
import { clearCachedM0M1, getOrCreateSessionMeta } from "../../features/magic-context/storage-meta";
import { getHarness } from "../../shared/harness";
import { Database } from "../../shared/sqlite";
import { logSlowWriteTransaction } from "../../shared/write-transaction-timing";
import { promoteRecompStaging } from "./compartment-runner-recomp";
import { compartmentToInput } from "./compartment-runner-recomp-carry";
import { invalidateAutoEmbedSession } from "./embed-session-state";
import { readRawSessionMessageOrdinalById, setRawMessageProvider } from "./read-session-chunk";

type StoppedOptions = NonNullable<Parameters<typeof promoteRecompStaging>[3]>;

// Reference implementation for stopped publication: resolve the host ranges
// under the shared-store write lock, then discard, pause, or replace live rows.
function promoteWithHostReadsInLock(
    db: Database,
    sessionId: string,
    holderId: string,
    stopped: StoppedOptions,
) {
    const now = Date.now();
    db.exec("BEGIN IMMEDIATE");
    const transactionStartedAt = performance.now();
    let finished = false;
    try {
        if (!isCompartmentLeaseHeld(db, sessionId, holderId)) {
            db.exec("ROLLBACK");
            finished = true;
            return "lease-lost";
        }

        const staging = getRecompStaging(db, sessionId);
        const staged = staging?.compartments.at(-1);
        if (!staging || !staged) {
            db.exec("ROLLBACK");
            finished = true;
            return "staging-removed";
        }

        const resolve = (id: string | null) =>
            id ? readRawSessionMessageOrdinalById(sessionId, id) : null;
        const live = db
            .prepare<
                [string],
                {
                    sequence: number;
                    start_message: number;
                    start_message_id: string | null;
                    end_message: number;
                    end_message_id: string | null;
                }
            >(
                `SELECT sequence, start_message, start_message_id, end_message, end_message_id FROM compartments
         WHERE session_id = ? ORDER BY sequence`,
            )
            .all(sessionId)
            .map((row) => {
                const resolvedEnd = resolve(row.end_message_id);
                return { ...row, end: resolvedEnd ?? row.end_message, resolvedEnd };
            });
        const stagedEnd = resolve(staged.endMessageId) ?? staged.endMessage;
        function alignedTail() {
            if (!staging) throw new Error("missing staging");
            let next = 1;
            let seam: number | undefined;
            for (const row of live) {
                const start = resolve(row.start_message_id);
                if ((start ?? row.start_message) !== next || row.end < next) return null;
                if (seam !== undefined && (start === null || row.resolvedEnd === null)) return null;
                if (row.end === stagedEnd) seam = row.sequence;
                next = row.end + 1;
            }
            if (seam === undefined) return null;
            const seamSequence = seam;
            const tail = getCompartments(db, sessionId).filter(
                (row) => row.sequence > seamSequence,
            );
            if (
                !tail.length ||
                tail.length !== live.filter((row) => row.sequence > seamSequence).length
            )
                return null;
            return {
                compartments: tail.map((row, index) =>
                    compartmentToInput(row, staging.compartments.length + index),
                ),
                rows: new Map(tail.map((row, index) => [staging.compartments.length + index, row])),
                end: next - 1,
            };
        }

        let carried: ReturnType<typeof alignedTail> = null;
        if (live.some((row) => row.end > stagedEnd)) {
            if (stopped.allowCarry) carried = alignedTail();
            if (!carried) {
                if (stopped.discardIfShort) {
                    clearRecompStaging(db, sessionId);
                    db.exec("COMMIT");
                    finished = true;
                    return "discarded";
                }
                db.exec("ROLLBACK");
                finished = true;
                return "would-shrink";
            }
        }
        const compartments = carried
            ? [...staging.compartments, ...carried.compartments]
            : staging.compartments;
        const previousCoverage = readSummaryCoverage(db, sessionId);
        deleteChunkEmbedBackoffForSession(db, sessionId);
        db.prepare("DELETE FROM compartments WHERE session_id = ?").run(sessionId);
        db.prepare("DELETE FROM session_facts WHERE session_id = ?").run(sessionId);
        const insert = db.prepare(
            `INSERT INTO compartments (session_id, sequence, start_message, end_message,
            start_message_id, end_message_id, title, content, p1, p2, p3, p4, importance,
            episode_type, legacy, created_at, harness, start_block_index, end_block_index, rebase_status)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)`,
        );
        for (const row of compartments) {
            const hasTiers = typeof row.p1 === "string" && row.p1.length > 0;
            const retained = carried?.rows.get(row.sequence);
            insert.run(
                sessionId,
                row.sequence,
                row.startMessage,
                row.endMessage,
                row.startMessageId,
                row.endMessageId,
                row.title,
                row.content,
                row.p1 ?? null,
                row.p2 ?? null,
                row.p3 ?? null,
                row.p4 ?? null,
                typeof row.importance === "number" ? row.importance : 50,
                row.episodeType ?? null,
                retained?.legacy ?? (hasTiers ? 0 : 1),
                now,
                getHarness(),
                row.startBlockIndex ?? null,
                row.endBlockIndex ?? null,
                retained?.rebaseStatus ?? "ok",
            );
        }
        settleHistoryGapAfterReplacement(
            db,
            sessionId,
            previousCoverage,
            staging.compartments.some((row) => !isNoContentCompartment(row)),
        );
        appendM0Mutation(db, {
            sessionId,
            mutationType: "recomp_boundary_change",
            targetId: null,
            queuedAt: now,
        });
        db.prepare("DELETE FROM recomp_compartments WHERE session_id = ?").run(sessionId);
        db.prepare("DELETE FROM recomp_facts WHERE session_id = ?").run(sessionId);
        clearCachedM0M1(db, sessionId);

        db.exec("COMMIT");
        finished = true;
        invalidateAutoEmbedSession(sessionId);
        logSlowWriteTransaction("historian-publish:recomp", transactionStartedAt);
        return {
            compartments,
            facts: staging.facts,
            carriedCount: carried?.compartments.length ?? 0,
            carriedThrough: carried?.end ?? null,
        };
    } finally {
        if (!finished) {
            try {
                db.exec("ROLLBACK");
            } catch {
                // SQLite can already have closed the transaction after the error.
            }
        }
    }
}

const sessionId = "ses-stopped-recomp";
const holder = "stopped-holder";
const carry = { allowCarry: true, discardIfShort: false };

function summary(start: number, end: number, sequence: number, title: string) {
    return {
        sequence,
        startMessage: start,
        endMessage: end,
        startMessageId: `m${start}`,
        endMessageId: `m${end}`,
        title,
        content: `${title} ${start}–${end}`,
        p1: `${title} tier`,
        importance: sequence + 42,
    };
}

function seededDb(stagedEnd: number, liveEnd = 6) {
    const db = new Database(":memory:");
    initializeDatabase(db);
    getOrCreateSessionMeta(db, sessionId);
    if (liveEnd > 0) {
        appendCompartments(db, sessionId, [
            summary(1, 2, 0, "Original head"),
            summary(3, 4, 1, "Original middle"),
            summary(5, liveEnd, 2, "Original tail"),
        ]);
        db.prepare("UPDATE compartments SET legacy = 1 WHERE session_id = ? AND sequence = 2").run(
            sessionId,
        );
    }
    if (stagedEnd > 0) {
        saveRecompStagingPass(
            db,
            sessionId,
            1,
            [summary(1, stagedEnd, 0, "Rebuilt")],
            [{ category: "ARCHITECTURE", content: "Ignored staged fact" }],
        );
    }
    if (!acquireCompartmentLease(db, sessionId, holder)) throw new Error("lease fixture failed");
    return db;
}

function hostOrdinals(removed?: number): Map<string, number> {
    const ids = Array.from({ length: 10 }, (_, index) => index + 1).filter((id) => id !== removed);
    return new Map(ids.map((id, index) => [`m${id}`, index + 1]));
}

function withHost<T>(db: Database, ordinals: ReadonlyMap<string, number>, action: () => T) {
    const reads: { id: string; locked: boolean }[] = [];
    const unregister = setRawMessageProvider(sessionId, {
        readMessages: () => [],
        readMessageOrdinalById: (id) => {
            reads.push({ id, locked: db.inTransaction });
            return ordinals.get(id) ?? null;
        },
    });
    try {
        return { result: action(), reads };
    } finally {
        unregister();
    }
}

function storeRows(db: Database) {
    const tables = [
        "compartments",
        "recomp_compartments",
        "recomp_facts",
        "session_facts",
        "session_meta",
        "m0_mutation_log",
        "compartment_state_lease",
    ];
    return tables.map((table) => db.prepare(`SELECT * FROM ${table} ORDER BY rowid`).all());
}

describe("stopped rebuild promotion", () => {
    it("reads all seven host positions before the first write transaction", () => {
        const db = seededDb(2);
        try {
            const exec = spyOn(db, "exec");
            const { result, reads } = withHost(db, hostOrdinals(), () =>
                promoteRecompStaging(db, sessionId, holder, carry),
            );
            expect(reads).toEqual(
                ["m2", "m4", "m6", "m2", "m1", "m3", "m5"].map((id) => ({
                    id,
                    locked: false,
                })),
            );
            // Clearing out-of-row cache payloads can use savepoints inside the single writer.
            expect(
                exec.mock.calls.filter(([sql]) => !/^(SAVEPOINT|RELEASE) mc_tx_sp$/.test(sql)),
            ).toEqual([["BEGIN IMMEDIATE"], ["COMMIT"]]);
            expect(result).toMatchObject({ carriedCount: 2, carriedThrough: 6 });
            expect(getCompartments(db, sessionId).map((row) => row.title)).toEqual([
                "Rebuilt",
                "Original middle",
                "Original tail",
            ]);
        } finally {
            db.close();
        }
    });

    it("replans when a live endpoint changes just before the lock", () => {
        const db = seededDb(2);
        try {
            const exec = db.exec.bind(db);
            let begins = 0;
            const tx = spyOn(db, "exec").mockImplementation((sql) => {
                if (sql === "BEGIN IMMEDIATE" && ++begins === 1) {
                    db.prepare(
                        "UPDATE compartments SET start_message_id = 'm4' WHERE session_id = ? AND sequence = 1",
                    ).run(sessionId);
                }
                return exec(sql);
            });
            const { result, reads } = withHost(db, hostOrdinals(), () =>
                promoteRecompStaging(db, sessionId, holder, carry),
            );
            expect(result).toBe("would-shrink");
            expect(tx.mock.calls).toEqual([
                ["BEGIN IMMEDIATE"],
                ["ROLLBACK"],
                ["BEGIN IMMEDIATE"],
                ["ROLLBACK"],
            ]);
            expect(reads).toHaveLength(13);
            expect(reads.every((read) => !read.locked)).toBe(true);
            expect(getCompartments(db, sessionId)[1]?.startMessageId).toBe("m4");
            expect(getRecompStaging(db, sessionId)?.lastEndMessage).toBe(2);
        } finally {
            db.close();
        }
    });

    it.each([
        {
            name: "live",
            update: "UPDATE compartments SET end_message_id = 'm5' WHERE session_id = ? AND sequence = 1",
        },
        {
            name: "staged",
            update: "UPDATE recomp_compartments SET end_message_id = 'm3' WHERE session_id = ?",
        },
    ])("replans when only a $name end message ID changes", ({ update }) => {
        const db = seededDb(2);
        const control = seededDb(2);
        try {
            control.prepare(update).run(sessionId);
            const expected = withHost(control, hostOrdinals(), () =>
                promoteWithHostReadsInLock(control, sessionId, holder, carry),
            );
            const exec = db.exec.bind(db);
            let begins = 0;
            spyOn(db, "exec").mockImplementation((sql) => {
                if (sql === "BEGIN IMMEDIATE" && ++begins === 1) db.prepare(update).run(sessionId);
                return exec(sql);
            });
            const actual = withHost(db, hostOrdinals(), () =>
                promoteRecompStaging(db, sessionId, holder, carry),
            );
            expect(expected.result).toBe("would-shrink");
            expect(actual.result).toBe(expected.result);
            expect(begins).toBe(2);
            expect(actual.reads.every(({ locked }) => !locked)).toBe(true);
        } finally {
            db.close();
            control.close();
        }
    });

    it("does not carry a tail with a row rejected by the full live row reader", () => {
        const db = seededDb(2);
        try {
            // The plan's endpoint query accepts this row, but the live summary
            // reader refuses a blob where the rendered tier must be text.
            db.prepare(
                "UPDATE compartments SET p1 = X'00' WHERE session_id = ? AND sequence = 1",
            ).run(sessionId);
            const { result } = withHost(db, hostOrdinals(), () =>
                promoteRecompStaging(db, sessionId, holder, carry),
            );
            expect(result).toBe("would-shrink");
        } finally {
            db.close();
        }
    });

    it.each([
        "publish",
        "carry",
        "discard",
        "clear",
    ])("removes cut metadata on %s without publishing it as a fact", (action) => {
        const db = seededDb(2);
        const marker = "__mc_recomp_verified_prefix";
        try {
            markRecompStagingKept(db, sessionId, 1);
            db.prepare(
                "INSERT INTO recomp_facts (session_id, category, content, pass_number, created_at) VALUES (?, '__mc_recomp_future_metadata', 'opaque', 1, 0)",
            ).run(sessionId);
            expect(getRecompStaging(db, sessionId)).toMatchObject({
                passCount: 1,
                keptByCut: true,
                facts: [{ category: "ARCHITECTURE", content: "Ignored staged fact" }],
            });
            if (action === "clear") clearRecompStaging(db, sessionId);
            else {
                const options =
                    action === "carry"
                        ? carry
                        : action === "discard"
                          ? { allowCarry: false, discardIfShort: true }
                          : undefined;
                const { result } = withHost(db, hostOrdinals(), () =>
                    promoteRecompStaging(db, sessionId, holder, options),
                );
                if (action === "discard") expect(result).toBe("discarded");
                else
                    expect(result).toMatchObject({
                        carriedCount: action === "carry" ? 2 : 0,
                        facts: [{ category: "ARCHITECTURE", content: "Ignored staged fact" }],
                    });
            }
            expect(
                db
                    .prepare(
                        "SELECT category FROM recomp_facts WHERE category = ? UNION ALL SELECT category FROM session_facts WHERE category = ? UNION ALL SELECT category FROM memories WHERE category = ?",
                    )
                    .all(marker, marker, marker),
            ).toEqual([]);
            expect(
                db.prepare("SELECT category FROM recomp_facts WHERE session_id = ?").all(sessionId),
            ).toEqual([]);
        } finally {
            db.close();
        }
    });

    it("replans when the last staged row is replaced, even with the same count", () => {
        const db = seededDb(2);
        try {
            const exec = db.exec.bind(db);
            let begins = 0;
            spyOn(db, "exec").mockImplementation((sql) => {
                if (sql === "BEGIN IMMEDIATE" && ++begins === 1) {
                    const row = getRecompStaging(db, sessionId)?.compartments[0];
                    if (!row) throw new Error("missing staged row");
                    db.prepare("DELETE FROM recomp_compartments WHERE session_id = ?").run(
                        sessionId,
                    );
                    db.prepare(
                        `INSERT INTO recomp_compartments (session_id, sequence, start_message, end_message,
                         start_message_id, end_message_id, title, content, pass_number, created_at)
                         VALUES (?, 0, 1, 2, 'm1', 'm2', 'Replacement', ?, 1, 0)`,
                    ).run(sessionId, row.content);
                }
                return exec(sql);
            });
            const { result, reads } = withHost(db, hostOrdinals(), () =>
                promoteRecompStaging(db, sessionId, holder, carry),
            );
            expect(begins).toBe(2);
            expect(reads).toHaveLength(14);
            expect(reads.every((read) => !read.locked)).toBe(true);
            expect(result).toMatchObject({ carriedCount: 2 });
            expect(getCompartments(db, sessionId)[0]?.title).toBe("Replacement");
        } finally {
            db.close();
        }
    });

    it("falls back inside the fourth lock after exactly three stale plans", () => {
        const time = spyOn(Date, "now").mockReturnValue(1_788_000_000_000);
        const db = seededDb(2);
        const control = seededDb(2);
        try {
            const exec = db.exec.bind(db);
            const idChanges = ["m4", "m3", "missing"];
            let begins = 0;
            spyOn(db, "exec").mockImplementation((sql) => {
                if (sql === "BEGIN IMMEDIATE") {
                    const id = idChanges[begins++];
                    if (id)
                        db.prepare(
                            "UPDATE compartments SET start_message_id = ? WHERE session_id = ? AND sequence = 1",
                        ).run(id, sessionId);
                }
                return exec(sql);
            });
            control
                .prepare(
                    "UPDATE compartments SET start_message_id = 'missing' WHERE session_id = ? AND sequence = 1",
                )
                .run(sessionId);
            const baseline = withHost(control, hostOrdinals(), () =>
                promoteWithHostReadsInLock(control, sessionId, holder, carry),
            );
            const { result, reads } = withHost(db, hostOrdinals(), () =>
                promoteRecompStaging(db, sessionId, holder, carry),
            );
            expect(begins).toBe(4);
            expect(reads.filter((read) => !read.locked)).toHaveLength(20);
            expect(reads.filter((read) => read.locked)).toEqual(baseline.reads);
            expect(result).toBe(baseline.result);
            expect(result).toBe("would-shrink");
            expect(getCompartments(db, sessionId)).toEqual(getCompartments(control, sessionId));
            expect(getRecompStaging(db, sessionId)).toEqual(getRecompStaging(control, sessionId));
        } finally {
            db.close();
            control.close();
            time.mockRestore();
        }
    });

    it("matches the locked reference result and stored rows across generated host and store states", () => {
        const time = spyOn(Date, "now").mockReturnValue(1_788_000_000_000);
        try {
            const results = new Set<string>();
            for (const stagedEnd of [0, 2, 3, 6, 8]) {
                for (const [liveEnd, removed] of [
                    [6, undefined],
                    [7, 2],
                    [6, 3],
                    [0, 6],
                ] as const) {
                    for (const allowCarry of [false, true]) {
                        for (const discardIfShort of [false, true]) {
                            const db = seededDb(stagedEnd, liveEnd);
                            const control = seededDb(stagedEnd, liveEnd);
                            const options = { allowCarry, discardIfShort };
                            const ordinals = hostOrdinals(removed);
                            try {
                                const actual = withHost(db, ordinals, () =>
                                    promoteRecompStaging(db, sessionId, holder, options),
                                );
                                const expected = withHost(control, ordinals, () =>
                                    promoteWithHostReadsInLock(control, sessionId, holder, options),
                                );
                                const scenario = { stagedEnd, liveEnd, removed, ...options };
                                expect({
                                    scenario,
                                    result: actual.result,
                                    rows: storeRows(db),
                                }).toEqual({
                                    scenario,
                                    result: expected.result,
                                    rows: storeRows(control),
                                });
                                const result = actual.result;
                                results.add(
                                    typeof result === "string"
                                        ? result
                                        : result.carriedCount
                                          ? "carried"
                                          : "published",
                                );
                            } finally {
                                db.close();
                                control.close();
                            }
                        }
                    }
                }
            }
            expect(results).toEqual(
                new Set(["carried", "published", "would-shrink", "discarded", "staging-removed"]),
            );
        } finally {
            time.mockRestore();
        }
    });
});
