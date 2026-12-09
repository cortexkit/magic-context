/// <reference types="bun-types" />

import { describe, expect, it, mock, spyOn } from "bun:test";
import { readFileSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import {
    acquireCompartmentLease,
    releaseCompartmentLease,
} from "../../features/magic-context/compartment-lease";
import {
    appendCompartments,
    getCompartments,
    getLastCompartmentEndMessage,
} from "../../features/magic-context/compartment-storage";
import { resolveProjectIdentity } from "../../features/magic-context/memory/project-identity";
import { getMemoriesByProject } from "../../features/magic-context/memory/storage-memory";
import { runMigrations } from "../../features/magic-context/migrations";
import { initializeDatabase } from "../../features/magic-context/storage-db";
import {
    getHistorianFailureState,
    reserveProtectedTailDrainTokens,
} from "../../features/magic-context/storage-meta-persisted";
import { getPendingOps } from "../../features/magic-context/storage-ops";
import { getPrimerCandidatesForProject } from "../../features/magic-context/storage-primers";
import { insertTag } from "../../features/magic-context/storage-tags";
import { getUserMemoryCandidates } from "../../features/magic-context/user-memory/storage-user-memory";
import type { PluginContext } from "../../plugin/types";
import * as loggerModule from "../../shared/logger";
import { Database } from "../../shared/sqlite";
import { closeQuietly } from "../../shared/sqlite-helpers";
import { createTestTempDirFromPath } from "../../shared/test-temp-dir";
import { createV2RawMessageProvider, createV2RawMessageReader } from "../../v2/hooks/store";
import {
    getV2StoreReaderDebugCounters,
    RAW_MESSAGE_TYPES,
    resetV2StoreReaderDebugCounters,
    V2_MESSAGE_PAGE_SQL,
    V2StoreReader,
} from "../../v2/store-reader";
import { runCompartmentAgent } from "./compartment-runner";
import { markHostUnservedRow } from "./host-served-rows";
import {
    clearProducerModelObservations,
    prepareProducerFixture,
} from "./producer-window-test-support";
import {
    type ProtectedTailBoundarySnapshot,
    resolveWrapupProtectedTailBoundary,
} from "./protected-tail-boundary";
import {
    readSessionChunk,
    setBoundedRawMessageProvider,
    setRawMessageProvider,
} from "./read-session-chunk";
import type { RawMessage } from "./read-session-raw";

function createDb(): Database {
    const db = new Database(":memory:");
    initializeDatabase(db);
    runMigrations(db);
    return db;
}

function rawMessages(count: number): RawMessage[] {
    return Array.from({ length: count }, (_, index) => ({
        ordinal: index + 1,
        id: `m-${index + 1}`,
        role: "user",
        parts: [{ type: "text", text: `message ${index + 1} with enough content` }],
    }));
}

function withProviderMessages<T>(
    sessionId: string,
    messages: RawMessage[],
    fn: () => Promise<T>,
): Promise<T> {
    const unregister = setRawMessageProvider(sessionId, {
        readMessages: () => messages,
        getMessageCount: () => messages.length,
    });
    return fn().finally(unregister);
}

function withProvider<T>(sessionId: string, count: number, fn: () => Promise<T>): Promise<T> {
    return withProviderMessages(sessionId, rawMessages(count), fn);
}

function alternatingMessages(count: number): RawMessage[] {
    const text = "alpha beta gamma delta epsilon zeta eta theta iota kappa lambda mu";
    return Array.from({ length: count }, (_, index) => ({
        ordinal: index + 1,
        id: `m-${index + 1}`,
        role: index % 2 === 0 ? "user" : "assistant",
        parts: [{ type: "text", text: `message ${index + 1} ${text} ${text} ${text}` }],
    }));
}

function completedArcMessages(): RawMessage[] {
    return [
        {
            ordinal: 1,
            id: "m-1",
            role: "user",
            parts: [{ type: "text", text: "Inspect the failing flow." }],
        },
        {
            ordinal: 2,
            id: "m-2",
            role: "assistant",
            parts: [
                {
                    type: "tool",
                    tool: "read",
                    callID: "wrapup-call",
                    state: { input: { path: "src/flow.ts" } },
                },
            ],
        },
        {
            ordinal: 3,
            id: "m-3",
            role: "user",
            parts: [
                {
                    type: "tool",
                    tool: "read",
                    callID: "wrapup-call",
                    state: { output: "flow contents" },
                },
            ],
        },
        {
            ordinal: 4,
            id: "m-4",
            role: "assistant",
            parts: [{ type: "text", text: "Applied the fix." }],
        },
        {
            ordinal: 5,
            id: "m-5",
            role: "user",
            parts: [{ type: "text", text: "Keep this live tail." }],
        },
    ];
}

function historianXml(): string {
    return `<output>
<compartments>
<compartment start="1" end="1" title="Wrapped" episode_type="debug" importance="50">
<p1>Detailed wrapup.</p1><p2>Short wrapup.</p2><p3>Tiny wrapup.</p3><p4>wrapup</p4>
</compartment>
</compartments>
<facts><PROJECT_RULES>
* Keep regression tests around wrapup promotion.
</PROJECT_RULES></facts>
<events>
<causal_incident at_compartment="1">
<summary>Wrapup promotion regression</summary>
<disposition>fixed</disposition>
</causal_incident>
</events>
<user_observations>
* User prefers regression tests for wrapup behavior.
</user_observations>
<primer_candidates>
<primer at_compartment="1">How does wrapup promotion work?</primer>
</primer_candidates>
<meta><messages_processed>1-1</messages_processed><unprocessed_from>2</unprocessed_from></meta>
</output>`;
}

function twoCompartmentHistorianXml(): string {
    return `<output>
<compartments>
<compartment start="1" end="2" title="First wrapped" episode_type="debug" importance="50">
<p1>First durable wrapup.</p1><p2>First.</p2><p3>First.</p3><p4>wrapup</p4>
</compartment>
<compartment start="3" end="4" title="Provisional wrapped" episode_type="debug" importance="50">
<p1>Provisional wrapup.</p1><p2>Provisional.</p2><p3>Prov.</p3><p4>wrapup</p4>
</compartment>
</compartments>
<facts><PROJECT_RULES>
* Mid-loop wrapup facts must promote.
</PROJECT_RULES></facts>
<meta><messages_processed>1-4</messages_processed><unprocessed_from>5</unprocessed_from></meta>
</output>`;
}

function attributedHistorianXml(
    compartments: Array<[number, number]>,
    facts: string[],
    sideChannels = "",
): string {
    const start = Math.min(...compartments.map(([first]) => first));
    const end = Math.max(...compartments.map(([, last]) => last));
    return `<output><compartments>
${compartments
    .map(
        ([
            first,
            last,
        ]) => `<compartment start="${first}" end="${last}" title="Summary ${first}" episode_type="debug" importance="50">
<p1>Detailed summary ${first}.</p1><p2>Short summary.</p2><p3>Tiny summary.</p3><p4>summary</p4>
</compartment>`,
    )
    .join("\n")}
</compartments><facts><PROJECT_RULES>
${facts.map((fact) => `* ${fact}`).join("\n")}
</PROJECT_RULES></facts>${sideChannels}
<meta><messages_processed>${start}-${end}</messages_processed><unprocessed_from>${end + 1}</unprocessed_from></meta></output>`;
}

const weakTailFacts = [
    "[at_compartment=2 messages=1-2] Release tags must be signed.",
    "[at_compartment=3 messages=3,4] The lint configuration must include fixtures.",
    "[at_compartment=1 messages=5] Generated schemas must be reviewed.",
    "[at_compartment=4] Never publish a nonexistent summary's fact.",
    "[at_compartment=0] Never publish a zero-indexed fact.",
    "An unattributed fact does not establish which summary it belongs to.",
    "[at_compartment=unknown] An explicitly unknown anchor cannot establish its summary either.",
];
const weakTailSideChannels = `<user_observations>
* [at_compartment=2] User prefers brief progress updates.
* [at_compartment=1] User prefers detailed final reports.
</user_observations><primer_candidates>
<primer at_compartment="2">How does release signing work?</primer>
<primer at_compartment="1">How are generated schemas checked?</primer>
</primer_candidates>`;

const factSelectionFixture = JSON.parse(
    readFileSync(
        new URL(
            "../../../test-fixtures/runtime/historian-fact-selection-cases.json",
            import.meta.url,
        ),
        "utf8",
    ),
) as {
    facts: string[];
    cases: Array<{
        name: string;
        compartments: Array<[number, number]>;
        chunkEnd: number;
        forceKeep: boolean;
        storedEnds: number[];
        storedFacts: string[];
    }>;
};

function client(
    output = historianXml(),
    beforeHistorianCollect?: () => void,
): PluginContext["client"] {
    return {
        session: {
            get: mock(async () => ({ data: { directory: "/tmp/wrapup-runner" } })),
            create: mock(async () => ({ data: { id: `child-${Math.random()}` } })),
            prompt: mock(async () => ({})),
            messages: mock(async () => {
                beforeHistorianCollect?.();
                return {
                    data: [
                        {
                            info: { role: "assistant", time: { created: 1 } },
                            parts: [{ type: "text", text: output }],
                        },
                    ],
                };
            }),
            delete: mock(async () => ({})),
        },
    } as unknown as PluginContext["client"];
}

function wrapupSnapshot(
    db: Database,
    sessionId: string,
    usagePercentage = 0,
): ProtectedTailBoundarySnapshot {
    return resolveWrapupProtectedTailBoundary({
        db,
        sessionId,
        mode: "manual-wrapup",
        contextLimit: 20,
        executeThresholdPercentage: 50,
        usage: { percentage: usagePercentage, inputTokens: 0 },
        usageSource: "test",
        providerShapeVersion: "test-v1",
        cacheNamespace: "test",
        messagesToKeep: 1,
    }).snapshot;
}

function eligibleWrapupSnapshot(db: Database, sessionId: string, end: number) {
    return {
        ...wrapupSnapshot(db, sessionId),
        protectedTailStart: end + 1,
        protectedTailStartMessageId: `m-${end + 1}`,
        eligibleEndOrdinal: end + 1,
        eligibleEndMessageId: `m-${end}`,
        rawRangeFingerprint: "",
        trueRawEligibleTokens: 1_000,
        summaryRemovedEligibleTokens: 1_000,
    };
}

async function runWithLease(args: {
    db: Database;
    sessionId: string;
    snapshot: ProtectedTailBoundarySnapshot;
    forceKeepLastCompartment?: boolean;
    forceDrainQuota?: boolean;
    refreshBoundarySnapshot?: Parameters<typeof runCompartmentAgent>[0]["refreshBoundarySnapshot"];
    historianChunkTokens?: number;
    output?: string;
    beforeHistorianCollect?: () => void;
    memoryEnabled?: boolean;
}) {
    const holderId = `holder-${Math.random()}`;
    expect(acquireCompartmentLease(args.db, args.sessionId, holderId)).not.toBeNull();
    try {
        await runCompartmentAgent(
            await prepareProducerFixture({
                historianTurnTwo: "off",
                client: client(args.output, args.beforeHistorianCollect),
                db: args.db,
                sessionId: args.sessionId,
                historianChunkTokens: args.historianChunkTokens ?? 10_000,
                historianTimeoutMs: 5_000,
                boundarySnapshot: args.snapshot,
                currentContextLimit: 20,
                directory: "/tmp/wrapup-runner",
                memoryEnabled: args.memoryEnabled ?? true,
                autoPromote: true,
                experimentalUserMemories: true,
                fallbackModels: [],
                compartmentLeaseHolderId: holderId,
                forceKeepLastCompartment: args.forceKeepLastCompartment,
                forceDrainQuota: args.forceDrainQuota,
                preserveInjectionCacheUntilConsumed: true,
                refreshBoundarySnapshot: args.refreshBoundarySnapshot,
            }),
        );
    } finally {
        clearProducerModelObservations();
        releaseCompartmentLease(args.db, args.sessionId, holderId);
    }
}

describe("runCompartmentAgent wrapup controls", () => {
    for (const fixture of factSelectionFixture.cases) {
        it(`matches the Rust fact publication contract: ${fixture.name}`, async () => {
            const db = createDb();
            const sessionId = `ses-fact-selection-${fixture.name}`;
            try {
                await withProvider(sessionId, fixture.chunkEnd + 1, () =>
                    runWithLease({
                        db,
                        sessionId,
                        snapshot: eligibleWrapupSnapshot(db, sessionId, fixture.chunkEnd),
                        output: attributedHistorianXml(
                            fixture.compartments,
                            factSelectionFixture.facts,
                        ),
                        forceKeepLastCompartment: fixture.forceKeep,
                        forceDrainQuota: true,
                    }),
                );
                expect(getCompartments(db, sessionId).map(({ endMessage }) => endMessage)).toEqual(
                    fixture.storedEnds,
                );
                expect(
                    getMemoriesByProject(db, resolveProjectIdentity("/tmp/wrapup-runner"))
                        .map(({ content }) => content)
                        .sort(),
                ).toEqual([...fixture.storedFacts].sort());
            } finally {
                closeQuietly(db);
            }
        });
    }

    for (const forceKeepLastCompartment of [false, true]) {
        it(
            forceKeepLastCompartment
                ? "promotes earlier attributed facts on a forced final wrapup window"
                : "promotes retained facts after discard-last and re-reads the discarded range without duplicating facts",
            async () => {
                const db = createDb();
                const sessionId = `ses-weak-tail-${forceKeepLastCompartment}`;
                const project = resolveProjectIdentity("/tmp/wrapup-runner");
                const storedFacts = () =>
                    getMemoriesByProject(db, project).map(({ id, content }) => ({ id, content }));
                try {
                    await withProvider(sessionId, 7, async () => {
                        const run = (output: string) =>
                            runWithLease({
                                db,
                                sessionId,
                                snapshot: eligibleWrapupSnapshot(db, sessionId, 6),
                                forceKeepLastCompartment,
                                forceDrainQuota: true,
                                output,
                            });
                        // The provisional summary is emitted first, but sorts last.
                        await run(
                            attributedHistorianXml(
                                [
                                    [5, 6],
                                    [1, 2],
                                    [3, 4],
                                ],
                                weakTailFacts,
                                weakTailSideChannels,
                            ),
                        );
                        expect(
                            getCompartments(db, sessionId).map(({ endMessage }) => endMessage),
                        ).toEqual(forceKeepLastCompartment ? [2, 4, 6] : [2, 4]);
                        expect(getUserMemoryCandidates(db)).toHaveLength(0);
                        expect(getPrimerCandidatesForProject(db, project)).toHaveLength(0);
                        const retained = storedFacts();
                        expect(retained.map(({ content }) => content).sort()).toEqual([
                            "Release tags must be signed.",
                            "The lint configuration must include fixtures.",
                        ]);
                        if (forceKeepLastCompartment) return;

                        await run(
                            attributedHistorianXml(
                                [[5, 6]],
                                [
                                    "[at_compartment=1 messages=5] Generated schemas must be reviewed.",
                                    "Release tags must be signed.",
                                ],
                            ),
                        );
                        expect(
                            getCompartments(db, sessionId).map(({ endMessage }) => endMessage),
                        ).toEqual([2, 4, 6]);
                        expect(storedFacts()).toHaveLength(3);
                        expect(storedFacts()).toEqual(
                            expect.arrayContaining([
                                ...retained,
                                expect.objectContaining({
                                    content: "Generated schemas must be reviewed.",
                                }),
                            ]),
                        );
                    });
                } finally {
                    closeQuietly(db);
                }
            },
        );
    }

    it("writes byte-identical memory rows for old and attributed replies with no weak tail", async () => {
        const sessionId = "ses-complete-facts";
        const clock = spyOn(Date, "now").mockReturnValue(1_750_000_000_000);
        const publish = async (prefixes: [string, string]) => {
            const db = createDb();
            try {
                await withProvider(sessionId, 3, () =>
                    runWithLease({
                        db,
                        sessionId,
                        snapshot: eligibleWrapupSnapshot(db, sessionId, 2),
                        forceDrainQuota: true,
                        output: attributedHistorianXml(
                            [[1, 2]],
                            [
                                `${prefixes[0]}Release tags must be signed.`,
                                `${prefixes[1]}Generated schemas must be reviewed.`,
                            ],
                        ),
                    }),
                );
                return db.prepare("SELECT * FROM memories ORDER BY id").all();
            } finally {
                closeQuietly(db);
            }
        };
        try {
            const legacy = await publish(["", ""]);
            expect(legacy).toHaveLength(2);
            const attributed = await publish([
                "[at_compartment=1 messages=1] ",
                "[at_compartment=unknown] ",
            ]);
            expect(JSON.stringify(attributed)).toBe(JSON.stringify(legacy));
        } finally {
            clock.mockRestore();
        }
    });

    it("OpenCode publish reads only new IDs inside the writer and prepares drops outside it", async () => {
        const db = createDb();
        const sessionId = "ses-publish-lock-scope";
        insertTag(db, sessionId, "m-1:p0", "message", 10, 1);
        const scanStates: boolean[] = [];
        const queueStates: boolean[] = [];
        const rawReadStates: boolean[] = [];
        const lockedCompartmentReads: string[] = [];
        // Only the publish writer counts: reference rows are read earlier, in a
        // read snapshot of their own, while the summary prompt is built.
        let writerOpen = false;
        const exec = db.exec.bind(db);
        const execSpy = spyOn(db, "exec").mockImplementation((sql) => {
            if (sql === "BEGIN IMMEDIATE") writerOpen = true;
            if (sql === "COMMIT" || sql === "ROLLBACK") writerOpen = false;
            return exec(sql);
        });
        const prepare = db.prepare.bind(db);
        const prepareSpy = spyOn(db, "prepare").mockImplementation((sql) => {
            if (
                writerOpen &&
                /FROM compartments WHERE session_id = \? ORDER BY sequence/.test(sql)
            ) {
                lockedCompartmentReads.push(sql);
            }
            const statement = prepare(sql);
            if (
                sql.startsWith("SELECT") &&
                sql.includes("FROM tags") &&
                sql.includes("status = 'active'")
            ) {
                const all = statement.all.bind(statement);
                spyOn(statement, "all").mockImplementation((...params) => {
                    scanStates.push(db.inTransaction);
                    return all(...params);
                });
            }
            if (sql.startsWith("INSERT INTO pending_ops")) {
                const run = statement.run.bind(statement);
                spyOn(statement, "run").mockImplementation((...params) => {
                    queueStates.push(db.inTransaction);
                    return run(...params);
                });
            }
            return statement;
        });
        const unregister = setRawMessageProvider(sessionId, {
            readMessages: () => {
                rawReadStates.push(db.inTransaction);
                return rawMessages(3);
            },
            getMessageCount: () => 3,
        });
        try {
            await runWithLease({
                db,
                sessionId,
                snapshot: wrapupSnapshot(db, sessionId),
                forceKeepLastCompartment: true,
                forceDrainQuota: true,
                memoryEnabled: false,
            });
            expect(getCompartments(db, sessionId)).toHaveLength(1);
            expect(getPendingOps(db, sessionId).map((op) => op.tagId)).toEqual([1]);
            expect(scanStates.length).toBeGreaterThan(0);
            expect(scanStates.every((inTransaction) => !inTransaction)).toBe(true);
            expect(rawReadStates.length).toBeGreaterThan(0);
            expect(rawReadStates.every((inTransaction) => !inTransaction)).toBe(true);
            expect(queueStates).toEqual([true]);
            expect(lockedCompartmentReads).toEqual([
                "SELECT id, start_message AS startMessage, end_message AS endMessage FROM compartments WHERE session_id = ? ORDER BY sequence DESC LIMIT ?",
            ]);
        } finally {
            unregister();
            execSpy.mockRestore();
            prepareSpy.mockRestore();
            closeQuietly(db);
        }
    });

    it("persists a forced final compartment but skips facts, user observations, and primers", async () => {
        const project = resolveProjectIdentity("/tmp/wrapup-runner");
        for (const forceKeepLastCompartment of [true, false]) {
            const db = createDb();
            const sessionId = `ses-force-${forceKeepLastCompartment}`;
            try {
                await withProvider(sessionId, 3, () =>
                    runWithLease({
                        db,
                        sessionId,
                        snapshot: wrapupSnapshot(db, sessionId),
                        forceKeepLastCompartment,
                        forceDrainQuota: true,
                    }),
                );

                expect(getCompartments(db, sessionId)).toHaveLength(1);
                if (forceKeepLastCompartment) {
                    expect(getMemoriesByProject(db, project)).toHaveLength(0);
                    expect(getUserMemoryCandidates(db)).toHaveLength(0);
                    expect(getPrimerCandidatesForProject(db, project)).toHaveLength(0);
                } else {
                    expect(getMemoriesByProject(db, project).length).toBeGreaterThan(0);
                }
                const row = db
                    .prepare(
                        "SELECT facts_emitted, events_emitted, facts_by_category_json FROM historian_runs WHERE session_id = ? ORDER BY id DESC LIMIT 1",
                    )
                    .get(sessionId) as {
                    facts_emitted: number;
                    events_emitted: number;
                    facts_by_category_json: string;
                };
                expect(row.facts_emitted).toBe(1);
                expect(row.events_emitted).toBe(1);
                expect(JSON.parse(row.facts_by_category_json)).toEqual(
                    expect.objectContaining({
                        facts_promoted: forceKeepLastCompartment ? 0 : 1,
                        events_published: forceKeepLastCompartment ? 0 : 1,
                    }),
                );
            } finally {
                closeQuietly(db);
            }
        }
    });

    it("refuses to mint a compartment whose raw boundary disappeared during the historian run", async () => {
        const db = createDb();
        const sessionId = "ses-boundary-disappeared";
        const messages = rawMessages(3);
        const logSpy = spyOn(loggerModule, "sessionLog").mockImplementation(() => {});
        try {
            await withProviderMessages(sessionId, messages, () =>
                runWithLease({
                    db,
                    sessionId,
                    snapshot: wrapupSnapshot(db, sessionId),
                    forceKeepLastCompartment: true,
                    forceDrainQuota: true,
                    beforeHistorianCollect: () => {
                        messages.splice(0, 1);
                    },
                }),
            );

            expect(getCompartments(db, sessionId)).toHaveLength(0);
            expect(logSpy).toHaveBeenCalledWith(
                sessionId,
                expect.stringContaining(
                    "historian publish refused: sequence=0 side=start missing_id=m-1",
                ),
            );
            expect(getHistorianFailureState(db, sessionId).failureCount).toBe(1);
            expect(logSpy).toHaveBeenCalledWith(
                sessionId,
                "historian output discarded: reason=dangling_boundary",
            );
            expect(logSpy).toHaveBeenCalledWith(
                sessionId,
                expect.stringContaining(
                    "historian publish stage: stage=dangling-boundary-check status=discarded elapsed=",
                ),
            );
        } finally {
            logSpy.mockRestore();
            closeQuietly(db);
        }
    });

    for (const variant of ["snap-only", "discard-then-snap", "forced-keep-then-snap"] as const) {
        it(`unserved final summary: ${variant} saves the facts of the summaries that were stored`, async () => {
            const db = createDb();
            const sessionId = `ses-unserved-final-${variant}`;
            const eligibleEnd = variant === "snap-only" ? 11 : 8;
            const messages = rawMessages(eligibleEnd + 1);
            markHostUnservedRow(messages[4]);
            markHostUnservedRow(messages[5]);
            if (variant === "forced-keep-then-snap") {
                markHostUnservedRow(messages[6]);
                markHostUnservedRow(messages[7]);
            }
            const ranges: Array<[number, number]> = [
                [1, 2],
                [3, 4],
                [5, 6],
            ];
            if (variant !== "snap-only") ranges.push([7, 8]);
            const facts = ranges.map(
                ([start, end], i) => `[at_compartment=${i + 1}] Summary ${start}-${end} fact.`,
            );
            try {
                await withProviderMessages(sessionId, messages, () =>
                    runWithLease({
                        db,
                        sessionId,
                        snapshot: eligibleWrapupSnapshot(db, sessionId, eligibleEnd),
                        output: attributedHistorianXml(ranges, [...facts, "Unattributed."]),
                        forceKeepLastCompartment: variant === "forced-keep-then-snap",
                        forceDrainQuota: true,
                    }),
                );
                expect(getCompartments(db, sessionId).map(({ endMessage }) => endMessage)).toEqual([
                    2, 4,
                ]);
                expect(
                    getMemoriesByProject(db, resolveProjectIdentity("/tmp/wrapup-runner"))
                        .map(({ content }) => content)
                        .sort(),
                ).toEqual(["Summary 1-2 fact.", "Summary 3-4 fact."]);
            } finally {
                closeQuietly(db);
            }
        });
    }

    it("logs the facts both stored and not stored on a weak final wrapup", async () => {
        const db = createDb();
        const sessionId = "ses-force-final-log";
        const logSpy = spyOn(loggerModule, "sessionLog").mockImplementation(() => {});
        try {
            await withProvider(sessionId, 7, () =>
                runWithLease({
                    db,
                    sessionId,
                    snapshot: eligibleWrapupSnapshot(db, sessionId, 6),
                    forceKeepLastCompartment: true,
                    forceDrainQuota: true,
                    output: attributedHistorianXml(
                        [
                            [5, 6],
                            [1, 2],
                            [3, 4],
                        ],
                        weakTailFacts,
                    ),
                }),
            );

            expect(logSpy).toHaveBeenCalledWith(
                sessionId,
                "historian weak-tail fact promotion: reason=weak_lookahead_final_compartment facts_stored=2 facts_not_stored=5",
            );
        } finally {
            logSpy.mockRestore();
            closeQuietly(db);
        }
    });

    it("downgrades forced final keep on token-capped chunks so discard-last healing still applies", async () => {
        const db = createDb();
        const sessionId = "ses-force-mid-loop-has-more";
        const project = resolveProjectIdentity("/tmp/wrapup-runner");
        try {
            const messages = alternatingMessages(10);
            await withProviderMessages(sessionId, messages, async () => {
                const snapshot = {
                    ...wrapupSnapshot(db, sessionId),
                    protectedTailStart: 9,
                    protectedTailStartMessageId: "m-9",
                    eligibleEndOrdinal: 9,
                    eligibleEndMessageId: "m-8",
                    rawRangeFingerprint: "",
                    trueRawEligibleTokens: 1_000,
                    summaryRemovedEligibleTokens: 1_000,
                };
                const chunk = readSessionChunk(sessionId, 220, 1, snapshot.eligibleEndOrdinal);
                expect(chunk.hasMore).toBe(true);
                expect(chunk.endIndex).toBeGreaterThanOrEqual(4);
                expect(chunk.endIndex).toBeLessThanOrEqual(6);

                await runWithLease({
                    db,
                    sessionId,
                    snapshot,
                    forceKeepLastCompartment: true,
                    forceDrainQuota: true,
                    historianChunkTokens: 220,
                    output: twoCompartmentHistorianXml(),
                });
            });

            // The downgrade proof is the HEALING, not promotion: an un-downgraded
            // forced keep would persist BOTH compartments; the token-capped chunk
            // instead drops the provisional tail (discard-last), and the discarded
            // range re-reads next iteration. Promotion is skipped on discard-last
            // runs by long-standing design (unanchored facts would double-store on
            // the re-read), so no memories may appear here.
            expect(getCompartments(db, sessionId)).toHaveLength(1);
            expect(getCompartments(db, sessionId)[0]?.endMessage).toBe(2);
            expect(getMemoriesByProject(db, project)).toHaveLength(0);
        } finally {
            closeQuietly(db);
        }
    });

    it("does not let wrapup discard-last reopen a completed invocation/result arc", async () => {
        const db = createDb();
        const sessionId = "ses-wrapup-discard-arc";
        try {
            await withProviderMessages(sessionId, completedArcMessages(), async () => {
                const snapshot = {
                    ...wrapupSnapshot(db, sessionId),
                    protectedTailStart: 5,
                    protectedTailStartMessageId: "m-5",
                    eligibleEndOrdinal: 5,
                    eligibleEndMessageId: "m-4",
                    rawRangeFingerprint: "",
                    trueRawEligibleTokens: 1_000,
                    summaryRemovedEligibleTokens: 1_000,
                };
                const chunk = readSessionChunk(sessionId, 10_000, 1, 5);
                expect(chunk.completedToolArcs).toEqual([{ start: 2, end: 3 }]);

                await runWithLease({
                    db,
                    sessionId,
                    snapshot,
                    forceDrainQuota: true,
                    output: twoCompartmentHistorianXml(),
                });
            });

            expect(
                getCompartments(db, sessionId).map((compartment) => compartment.endMessage),
            ).toEqual([2, 4]);
        } finally {
            closeQuietly(db);
        }
    });

    it("forceDrainQuota bypasses an exhausted protected-tail drain window", async () => {
        const db = createDb();
        const sessionId = "ses-quota-bypass";
        try {
            await withProvider(sessionId, 3, async () => {
                const snapshot = wrapupSnapshot(db, sessionId, 83);
                const usable = Math.max(
                    1,
                    Math.round((snapshot.contextLimit * snapshot.executeThresholdPercentage) / 100),
                );
                const perRunCap = 3;
                expect(
                    reserveProtectedTailDrainTokens({
                        db,
                        sessionId,
                        runId: "exhaust-window",
                        trueRawTokens: 9,
                        usagePercentage: snapshot.usagePercentage,
                        usable,
                        perRunCap,
                        executeThresholdPercentage: snapshot.executeThresholdPercentage,
                    }).ok,
                ).toBe(true);

                await runWithLease({
                    db,
                    sessionId,
                    snapshot,
                    forceDrainQuota: true,
                });
            });
            expect(getCompartments(db, sessionId)).toHaveLength(1);
        } finally {
            closeQuietly(db);
        }
    });

    it("keeps a 10K-row v2 post-historian publish bounded and closes every reader", async () => {
        const db = createDb();
        const sessionId = "ses-v2-post-historian";
        const root = createTestTempDirFromPath(join(tmpdir(), "mc-v2-post-historian-"));
        const storePath = join(root, "opencode.db");
        const store = new Database(storePath);
        const embeddingsFinished = Promise.withResolvers<void>();
        const logSpy = spyOn(loggerModule, "sessionLog").mockImplementation((sid, message) => {
            if (sid === sessionId && message.includes("stage=embeddings status="))
                embeddingsFinished.resolve();
        });
        try {
            store.exec(`
                CREATE TABLE session_message(
                    id TEXT PRIMARY KEY,
                    session_id TEXT NOT NULL,
                    type TEXT NOT NULL,
                    seq INTEGER NOT NULL,
                    time_created INTEGER NOT NULL,
                    time_updated INTEGER NOT NULL,
                    data TEXT NOT NULL
                );
                CREATE UNIQUE INDEX session_message_session_seq_idx
                    ON session_message(session_id, seq);
                CREATE INDEX session_message_session_type_seq_idx
                    ON session_message(session_id, type, seq);
            `);
            const insert = store.prepare(
                "INSERT INTO session_message VALUES (?, ?, 'user', ?, ?, ?, ?)",
            );
            store.transaction(() => {
                for (let ordinal = 1; ordinal <= 10_000; ordinal++) {
                    const time = 1_800_000_000_000 + ordinal;
                    insert.run(
                        `message-${ordinal}`,
                        sessionId,
                        ordinal,
                        time,
                        time,
                        JSON.stringify({
                            text: `message ${ordinal} with enough content for the historian`,
                            time: { created: time },
                        }),
                    );
                }
            })();

            appendCompartments(db, sessionId, [
                {
                    sequence: 0,
                    startMessage: 1,
                    endMessage: 9_900,
                    startMessageId: "message-1",
                    endMessageId: "message-9900",
                    title: "Prior history",
                    content: "Previously published history.",
                },
            ]);
            const snapshot: ProtectedTailBoundarySnapshot = {
                sessionId,
                mode: "incremental-runner",
                offset: 9_901,
                offsetMessageId: "message-9901",
                protectedTailStart: 9_951,
                protectedTailStartMessageId: "message-9951",
                eligibleEndOrdinal: 9_951,
                eligibleEndMessageId: "message-9950",
                rawMessageCountAtTrigger: 10_000,
                rawLastMessageIdAtTrigger: "message-10000",
                N: 0,
                usagePercentage: 90,
                usageInputTokens: 90_000,
                usageSource: "test",
                contextLimit: 128_000,
                executeThresholdPercentage: 65,
                triggerBudget: 83_200,
                priorBoundaryOrdinal: 9_951,
                migrationFloorActive: false,
                providerShapeVersion: "opencode-v2",
                cacheNamespace: "test:v2-post-historian",
                createdAt: Date.now(),
                rawRangeFingerprint: "",
                trueRawEligibleTokens: 10_000,
                summaryRemovedEligibleTokens: 10_000,
                oversizeAtomicUnit: false,
                boundaryReason: "test",
            };
            const output = `<output><compartments><compartment start="9901" end="9950" title="New history" episode_type="debug" importance="50"><p1>Newly published history.</p1><p2>New history.</p2><p3>New.</p3><p4>history</p4></compartment></compartments><meta><messages_processed>9901-9950</messages_processed><unprocessed_from>9951</unprocessed_from></meta></output>`;

            resetV2StoreReaderDebugCounters({ captureQueries: true });
            const boundedReader = createV2RawMessageReader(() => new V2StoreReader(storePath));
            const unregister = setBoundedRawMessageProvider(
                sessionId,
                createV2RawMessageProvider(boundedReader, sessionId),
            );
            try {
                await runWithLease({
                    db,
                    sessionId,
                    snapshot,
                    historianChunkTokens: 10_000,
                    forceDrainQuota: true,
                    memoryEnabled: false,
                    output,
                });
            } finally {
                unregister();
            }
            // History embedding can finish after the publish returns, so wait for it
            // before reading the counters.
            await embeddingsFinished.promise;

            const counters = getV2StoreReaderDebugCounters();
            expect(getCompartments(db, sessionId).at(-1)?.endMessage).toBe(9_950);
            expect(counters.operations.history).toBeUndefined();
            expect(counters.decodedRows).toBeLessThanOrEqual(110);
            expect(counters.operations.messageExistsById?.calls).toBe(2);
            expect(counters.operations.messageOrdinalById).toBeUndefined();
            expect(counters.openReaders).toBe(0);
            expect(counters.readersOpened).toBe(counters.readersClosed);
            expect(counters.maxOpenReaders).toBe(1);

            const stageLines = logSpy.mock.calls
                .filter(([loggedSession]) => loggedSession === sessionId)
                .map(([, message]) => String(message));
            for (const stage of [
                "parse",
                "validate",
                "dangling-boundary-check",
                "post-publish-drops",
                "publish-txn",
                "embeddings",
            ]) {
                expect(
                    stageLines.some(
                        (line) =>
                            line.includes(`stage=${stage}`) &&
                            line.includes("status=completed") &&
                            line.includes("elapsed="),
                    ),
                ).toBe(true);
            }
            expect(stageLines.some((line) => line.includes("range=9901-9950"))).toBe(true);

            const rawTypes = [...RAW_MESSAGE_TYPES];
            const plan = store
                .prepare(`EXPLAIN QUERY PLAN ${V2_MESSAGE_PAGE_SQL}`)
                .all(
                    9_900,
                    sessionId,
                    ...rawTypes,
                    9_899,
                    sessionId,
                    sessionId,
                    ...rawTypes,
                    9_949,
                    Number.MAX_SAFE_INTEGER,
                    sessionId,
                    ...rawTypes,
                    32,
                ) as Array<{ detail: string }>;
            const sessionMessageSteps = plan
                .map((row) => row.detail)
                .filter((detail) => detail.includes("session_message"));
            expect(sessionMessageSteps.length).toBeGreaterThan(0);
            expect(sessionMessageSteps.every((detail) => detail.includes("SEARCH"))).toBe(true);
            expect(
                sessionMessageSteps.some((detail) => detail.includes("session_message_session")),
            ).toBe(true);
        } finally {
            logSpy.mockRestore();
            closeQuietly(store);
            closeQuietly(db);
            rmSync(root, { recursive: true, force: true });
        }
    });

    it("keeps the manual quota override when a stale force-band head refreshes below the minimum", async () => {
        const db = createDb();
        const sessionId = "ses-refresh-small-manual-boundary";
        try {
            await withProvider(sessionId, 3, async () => {
                const fresh = {
                    ...wrapupSnapshot(db, sessionId, 87),
                    mode: "incremental-runner" as const,
                    summaryRemovedEligibleTokens: 0,
                };
                await runWithLease({
                    db,
                    sessionId,
                    snapshot: { ...fresh, rawRangeFingerprint: "stale-fingerprint" },
                    forceDrainQuota: true,
                    refreshBoundarySnapshot: () => fresh,
                });
            });
            expect(getCompartments(db, sessionId)[0]?.endMessage).toBe(1);
        } finally {
            closeQuietly(db);
        }
    });

    it("uses refreshBoundarySnapshot when the initial boundary snapshot is stale", async () => {
        const db = createDb();
        const sessionId = "ses-refresh-boundary";
        try {
            await withProvider(sessionId, 3, async () => {
                const fresh = wrapupSnapshot(db, sessionId);
                const stale = {
                    ...fresh,
                    rawMessageCountAtTrigger: 1,
                    rawLastMessageIdAtTrigger: "m-1",
                    rawRangeFingerprint: "stale-fingerprint",
                };
                const refresh = mock(() => fresh);
                await runWithLease({
                    db,
                    sessionId,
                    snapshot: stale,
                    forceDrainQuota: true,
                    refreshBoundarySnapshot: refresh,
                });
                expect(refresh).toHaveBeenCalled();
            });
            expect(getCompartments(db, sessionId)[0]?.endMessage).toBe(1);
        } finally {
            closeQuietly(db);
        }
    });
});

it("persists progress past an ignored notice and reasoning-only head without consuming the protected tail", async () => {
    const db = createDb();
    const sessionId = "ses-filtered-noise-head";
    const messages = rawMessages(4);
    messages[1].parts = [
        {
            type: "text",
            text: "⏳ Context at 114% — Magic Context is comparting history…",
            ignored: true,
        },
    ];
    messages[2].role = "assistant";
    messages[2].parts = [{ type: "reasoning", text: "aborted thought" }];
    appendCompartments(db, sessionId, [
        {
            sequence: 0,
            startMessage: 1,
            endMessage: 1,
            startMessageId: "m-1",
            endMessageId: "m-1",
            title: "Prior",
            content: "Prior content",
            p1: "Prior content",
        },
    ]);
    try {
        await withProviderMessages(sessionId, messages, async () => {
            expect(readSessionChunk(sessionId, 10_000, 2, 4).messageCount).toBe(0);
            const snapshot = {
                ...wrapupSnapshot(db, sessionId, 114),
                offset: 2,
                protectedTailStart: 4,
                eligibleEndOrdinal: 4,
                rawRangeFingerprint: "",
            };
            await runWithLease({ db, sessionId, snapshot, forceDrainQuota: true });
            expect(getLastCompartmentEndMessage(db, sessionId)).toBe(3);
            expect(getCompartments(db, sessionId)).toHaveLength(2);
            expect(wrapupSnapshot(db, sessionId, 114).offset).toBe(4);
            await runWithLease({
                db,
                sessionId,
                snapshot: { ...snapshot, offset: 4 },
                forceDrainQuota: true,
            });
            expect(getCompartments(db, sessionId)).toHaveLength(2);
            expect(readSessionChunk(sessionId, 10_000, 4, 5).text).toContain("message 4");
        });
    } finally {
        closeQuietly(db);
    }
});
