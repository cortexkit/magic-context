/// <reference types="bun-types" />

import { afterEach, beforeEach, describe, expect, it, spyOn } from "bun:test";
import { sessionMetaFixtureRow } from "../../features/magic-context/__tests__/session-meta-fixture";
import { releaseCompartmentLease } from "../../features/magic-context/compartment-lease";
import {
    appendCompartments,
    clearRecompStaging,
    getCompartments,
    getRecompPartialRange,
    getRecompStaging,
    replaceAllCompartments,
    saveRecompStagingPass,
    setRecompPartialRange,
} from "../../features/magic-context/compartment-storage";
import { incrementCompressionDepth } from "../../features/magic-context/compression-depth-storage";
import { initializeDatabase } from "../../features/magic-context/storage-db";
import { getOrCreateSessionMeta } from "../../features/magic-context/storage-meta";
import { _resetHarnessForTesting, setHarness } from "../../shared/harness";
import { pausedRecompReason } from "../../shared/recomp-outcome";
import { Database } from "../../shared/sqlite";
import { closeQuietly } from "../../shared/sqlite-helpers";
import { executeContextRecompWithResult } from "./compartment-runner";
import * as historian from "./compartment-runner-historian";
import type { HiddenCompletionExecutor } from "./compartment-runner-types";
import * as validation from "./compartment-runner-validation";
import * as fitting from "./historian-prompt-fit";
import {
    capturePrefixTrimSourceOrder,
    injectM0M1,
    prepareCachedM0M1Replay,
} from "./inject-compartments";
import { createLiveSessionState } from "./live-session-state";
import * as rawSession from "./read-session-chunk";
import {
    buildRecompDeps,
    type ManagedRecompContext,
    runManagedRecomp,
} from "./recomp-orchestrator";

// OpenCode 2 gives a plugin no SDK client. Recomp used to reach for one
// (`client.session.get`) and never passed the historian the hidden-completion
// executor that host provides, so every run failed with MC-R01.

function executorCoveringRequestedRange(
    answer: (start: number, end: number) => number | null = (_start, end) => end,
): HiddenCompletionExecutor & {
    opened: string[];
    maxOutputCaps: Array<number | undefined>;
    requestedStarts: number[];
} {
    const opened: string[] = [];
    const maxOutputCaps: Array<number | undefined> = [];
    const requestedStarts: number[] = [];
    let prompt = "";
    return {
        opened,
        maxOutputCaps,
        requestedStarts,
        capabilities: { tools: false, harness: "opencode" },
        open: async (run) => {
            opened.push(run.kind);
            maxOutputCaps.push(run.maxOutputTokens);
            return { id: `child-${opened.length}`, childSessionId: `child-${opened.length}` };
        },
        attempt: async (_handle, request) => {
            prompt = JSON.stringify(request);
        },
        collect: async () => {
            const range = prompt.match(/Messages (\d+)-(\d+):/);
            if (!range) throw new Error("historian prompt carried no message range");
            const start = Number(range[1]);
            const chunkEnd = Number(range[2]);
            requestedStarts.push(start);
            const end = answer(start, chunkEnd);
            return {
                text:
                    end === null
                        ? "Invalid history response"
                        : `<output><compartment start="${start}" end="${end}" title="Rebuilt"><p1>Rebuilt ${start}-${end}.</p1></compartment><unprocessed_from>${end + 1}</unprocessed_from></output>`,
                reasoning: null,
                lengthCapped: false,
                usage: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0 },
            };
        },
        close: async () => {},
    };
}

function context(
    db: Database,
    executor: HiddenCompletionExecutor,
    historianMaxOutputTokens?: number,
): ManagedRecompContext {
    return {
        client: undefined as never,
        hiddenCompletionExecutor: executor,
        db,
        liveSessionState: createLiveSessionState(),
        directory: "/tmp/project",
        historianChunkTokens: 10_000,
        historianTimeoutMs: 1_000,
        historianMaxOutputTokens,
        memoryEnabled: false,
        autoPromote: false,
        fallbackModels: [],
        userMemoriesEnabled: false,
        getNotificationParams: () => ({}),
    };
}

async function withMessages<T>(
    sessionId: string,
    count: number,
    run: () => Promise<T>,
    omitIds: number[] = [],
    noiseFrom = Infinity,
    {
        noiseThrough = count - 5,
        text = (ordinal) => `message ${ordinal} alpha beta gamma delta`,
        role = () => "user",
    }: {
        noiseThrough?: number;
        text?: (ordinal: number) => string;
        role?: (ordinal: number) => "user" | "assistant";
    } = {},
): Promise<T> {
    const raw = Array.from({ length: count }, (_, index) => ({
        ordinal: index + 1,
        id: omitIds.includes(index + 1) ? `replacement-${index + 1}` : `m-${index + 1}`,
        role: index + 1 >= noiseFrom && index + 1 <= noiseThrough ? "assistant" : role(index + 1),
        parts:
            index + 1 >= noiseFrom && index + 1 <= noiseThrough
                ? []
                : [{ type: "text", text: text(index + 1) }],
    }));
    const unregister = rawSession.setRawMessageProvider(sessionId, {
        readMessages: () => raw,
        getMessageCount: () => raw.length,
    });
    try {
        return await run();
    } finally {
        unregister();
    }
}

describe("runManagedRecomp without an OpenCode 1 client", () => {
    // The OpenCode 2 harness owns its own compaction rows, so publication does
    // not write the OpenCode 1 marker; the test runs as that harness.
    beforeEach(() => setHarness("opencode2"));
    afterEach(() => _resetHarnessForTesting());

    it("rebuilds the whole history through the hidden executor", async () => {
        const db = new Database(":memory:");
        initializeDatabase(db);
        const sessionId = "ses-recomp-v2-full";
        const executor = executorCoveringRequestedRange();
        try {
            const message = await withMessages(sessionId, 6, () =>
                runManagedRecomp(context(db, executor), sessionId),
            );
            expect(message).toContain("## Magic Recomp — Complete");
            expect(message).not.toContain("MC-R01");
            expect(executor.opened.length).toBeGreaterThan(0);
            expect(executor.maxOutputCaps.every((cap) => cap === undefined)).toBe(true);
            expect(getCompartments(db, sessionId).at(-1)?.content).toContain("Rebuilt");
        } finally {
            closeQuietly(db);
        }
    });

    it("passes the configured historian output cap to the hidden executor", async () => {
        const db = new Database(":memory:");
        initializeDatabase(db);
        const sessionId = "ses-recomp-v2-output-cap";
        const executor = executorCoveringRequestedRange();
        try {
            await withMessages(sessionId, 6, () =>
                runManagedRecomp(context(db, executor, 65_536), sessionId),
            );
            expect(executor.maxOutputCaps.length).toBeGreaterThan(0);
            expect(executor.maxOutputCaps.every((cap) => cap === 65_536)).toBe(true);
        } finally {
            closeQuietly(db);
        }
    });

    it("marks a shorter managed recomp publication without changing its result", async () => {
        const db = new Database(":memory:");
        initializeDatabase(db);
        const sessionId = "ses-recomp-shorter-publication";
        try {
            appendCompartments(db, sessionId, [oldSummary(1, 20, 0)]);
            const message = await withMessages(sessionId, 6, () =>
                runManagedRecomp(context(db, executorCoveringRequestedRange()), sessionId),
            );
            expect(message).toContain("## Magic Recomp — Complete");
            expect(getCompartments(db, sessionId).at(-1)?.endMessage).toBeLessThan(20);
            expect(
                db
                    .prepare(
                        "SELECT 1 FROM session_meta WHERE session_id = ? AND json_type(deferred_execute_state, '$.historyGapRecovery') = 'object'",
                    )
                    .get(sessionId),
            ).toBeTruthy();
        } finally {
            closeQuietly(db);
        }
    });

    it("keeps the later gap when a partial recomp republishes only earlier coverage", async () => {
        const db = new Database(":memory:");
        initializeDatabase(db);
        const sessionId = "ses-recomp-gap-later";
        const mark = () =>
            db
                .prepare(
                    "SELECT json_extract(deferred_execute_state, '$.historyGapRecovery') AS mark FROM session_meta WHERE session_id = ?",
                )
                .get(sessionId)?.mark;
        try {
            appendCompartments(db, sessionId, [
                oldSummary(1, 3, 0),
                oldSummary(4, 6, 1),
                oldSummary(7, 9, 2),
            ]);
            replaceAllCompartments(db, sessionId, [oldSummary(1, 3, 0), oldSummary(4, 6, 1)]);
            const before = mark();
            expect(before).toBeTruthy();
            const message = await withMessages(sessionId, 10, () =>
                runManagedRecomp(context(db, executorCoveringRequestedRange()), sessionId, {
                    range: { start: 1, end: 3 },
                }),
            );
            expect(message).toContain("## Magic Recomp — Partial Complete");
            expect(getCompartments(db, sessionId).at(-1)?.endMessage).toBe(6);
            expect(mark()).toBe(before);
        } finally {
            closeQuietly(db);
        }
    });

    it("rebuilds a range through the hidden executor", async () => {
        const db = new Database(":memory:");
        initializeDatabase(db);
        const sessionId = "ses-recomp-v2-partial";
        appendCompartments(
            db,
            sessionId,
            [
                [1, 3],
                [4, 6],
            ].map(([start, end], sequence) => ({
                sequence,
                startMessage: start as number,
                endMessage: end as number,
                startMessageId: `m-${start}`,
                endMessageId: `m-${end}`,
                title: `Original ${start}-${end}`,
                content: `Original ${start}-${end}`,
            })),
        );
        const executor = executorCoveringRequestedRange();
        try {
            const message = await withMessages(sessionId, 8, () =>
                runManagedRecomp(context(db, executor), sessionId, { range: { start: 1, end: 3 } }),
            );
            expect(message).not.toContain("MC-R01");
            expect(executor.opened.length).toBeGreaterThan(0);
            expect(getCompartments(db, sessionId).map((row) => row.title)).toEqual([
                "Rebuilt",
                "Original 4-6",
            ]);
        } finally {
            closeQuietly(db);
        }
    });
});

const rebuiltPrefix = {
    sequence: 0,
    startMessage: 1,
    endMessage: 18,
    startMessageId: "m-1",
    endMessageId: "m-18",
    title: "Rebuilt",
    content: "Rebuilt 1-18.",
    p1: "Rebuilt 1-18.",
};

function oldSummary(start: number, end: number, sequence: number) {
    return {
        sequence,
        startMessage: start,
        endMessage: end,
        startMessageId: `m-${start}`,
        endMessageId: `m-${end}`,
        title: `Original ${start}-${end}`,
        content: `Original ${start}-${end}`,
    };
}

function noiseMarker(start: number, end: number, sequence: number) {
    return {
        ...oldSummary(start, end, sequence),
        title: "",
        content: "",
        p1: "",
        p2: "",
        p3: "",
        p4: "",
        episodeType: "filtered-noise",
        importance: 1,
    };
}

function storedCarryFlags(db: Database, sessionId: string) {
    return db
        .prepare(
            "SELECT start_message, legacy, rebase_status FROM compartments WHERE session_id = ? AND episode_type = 'filtered-noise' ORDER BY sequence",
        )
        .all(sessionId);
}

function rebuildRequest(db: Database, sessionId: string, count: number, replay: boolean) {
    const messages = Array.from({ length: count }, (_, i) => ({
        info: { id: `m-${i + 1}`, role: "user", sessionID: sessionId },
        parts: [{ type: "text", text: `Original raw message ${i + 1}` }],
    }));
    const result = injectM0M1({
        db,
        sessionId,
        messages,
        state: getOrCreateSessionMeta(db, sessionId),
        injectDocs: false,
        memoryEnabled: false,
        preparedPrefix: replay ? prepareCachedM0M1Replay(db, sessionId) : undefined,
        prefixTrimSourceOrder: capturePrefixTrimSourceOrder(messages),
    });
    expect(result.prefixTrimStatus).toBe("applied");
    return {
        bytes: JSON.stringify(messages),
        raw: messages.flatMap(({ info }) => {
            const match = info.id?.match(/^m-(\d+)$/);
            return match ? [Number(match[1])] : [];
        }),
    };
}

describe("full recomp staging", () => {
    let db: Database;
    const sessionId = "ses-recomp-v2-staging";

    beforeEach(() => {
        setHarness("opencode2");
        db = new Database(":memory:");
        initializeDatabase(db);
    });
    afterEach(() => {
        closeQuietly(db);
        _resetHarnessForTesting();
    });

    it("pauses at message 18 without rewriting twelve published summaries or their cache state", async () => {
        appendCompartments(
            db,
            sessionId,
            Array.from({ length: 12 }, (_, i) => oldSummary(i * 4 + 1, Math.min(i * 4 + 4, 46), i)),
        );
        await withMessages(sessionId, 60, async () => rebuildRequest(db, sessionId, 60, false));
        db.prepare(
            `UPDATE session_meta SET needs_emergency_recovery = 1,
                pending_compaction_marker_state = '{"ordinal":46}' WHERE session_id = ?`,
        ).run(sessionId);
        const cache = () => {
            const row = sessionMetaFixtureRow(db, sessionId);
            return {
                cached_m0_bytes: row?.cached_m0_bytes,
                cached_m1_bytes: row?.cached_m1_bytes,
                cached_m0_last_baseline_end_message_id: row?.cached_m0_last_baseline_end_message_id,
                pending_compaction_marker_state: row?.pending_compaction_marker_state,
                needs_emergency_recovery: row?.needs_emergency_recovery,
            };
        };
        const before = { rows: getCompartments(db, sessionId), cache: cache() };
        const beforeWire = rebuildRequest(db, sessionId, 60, true);
        expect(beforeWire.raw[0]).toBe(47);
        const executor = executorCoveringRequestedRange((start) => (start === 1 ? 18 : null));
        const ctx = context(db, executor);
        const message = await withMessages(sessionId, 60, () => runManagedRecomp(ctx, sessionId));

        expect(executor.requestedStarts).toContain(19);
        expect({ rows: getCompartments(db, sessionId), cache: cache() }).toEqual(before);
        expect(rebuildRequest(db, sessionId, 60, true).bytes).toBe(beforeWire.bytes);
        expect(message).toBe(
            "## Magic Recomp — Paused\n\nRebuilt messages 1-18 of 55, then stopped. History compression could not be rebuilt. (MC-R01)\nYour current history is unchanged.\nRun /ctx-recomp again to continue from message 19.",
        );
        expect(ctx.liveSessionState.recompProgressBySession.get(sessionId)?.phase).toBe("failed");
        expect(
            pausedRecompReason(
                ctx.liveSessionState.recompProgressBySession.get(sessionId)?.message,
            ),
        ).toStartWith("Rebuilt messages 1-18 of 55");
        expect(ctx.liveSessionState.historyRefreshSessions.has(sessionId)).toBe(false);
        expect(getRecompStaging(db, sessionId)?.lastEndMessage).toBe(18);

        // Incremental compression is free to publish while no recomp owns the lease.
        appendCompartments(db, sessionId, [oldSummary(47, 50, 12)]);
        const resumed = executorCoveringRequestedRange();
        const completed = await withMessages(sessionId, 64, () =>
            runManagedRecomp(context(db, resumed), sessionId),
        );
        expect(completed).toContain("Resumed from previous interrupted run.");
        expect(resumed.requestedStarts).toEqual([19]);
        expect(getRecompStaging(db, sessionId)).toBeNull();
        const summaries = getCompartments(db, sessionId);
        const coverage = summaries.flatMap(({ startMessage, endMessage }) =>
            Array.from({ length: endMessage - startMessage + 1 }, (_, i) => startMessage + i),
        );
        expect(coverage.at(-1)).toBe(59);
        const resumedWire = await withMessages(sessionId, 64, async () =>
            rebuildRequest(db, sessionId, 64, false),
        );
        expect(resumedWire.bytes).toContain("Rebuilt 19-59.");
        expect([...coverage, ...resumedWire.raw]).toEqual(
            Array.from({ length: 64 }, (_, i) => i + 1),
        );

        const controlId = `${sessionId}-uninterrupted`;
        await withMessages(controlId, 64, () =>
            runManagedRecomp(
                context(
                    db,
                    executorCoveringRequestedRange((start, end) => (start === 1 ? 18 : end)),
                ),
                controlId,
            ),
        );
        const summaryBytes = (id: string) =>
            JSON.stringify(
                db
                    .prepare(
                        `SELECT sequence, start_message, end_message, start_message_id, end_message_id,
                title, content, p1, p2, p3, p4, importance, episode_type, start_block_index, end_block_index
             FROM compartments WHERE session_id = ? ORDER BY sequence`,
                    )
                    .all(id),
            );
        expect(summaryBytes(sessionId)).toBe(summaryBytes(controlId));
    });

    it.each([
        0, 16, 18,
    ])("still publishes a valid stopped prefix with live coverage ending at %i", async (liveEnd) => {
        if (liveEnd) {
            appendCompartments(db, sessionId, [
                {
                    ...oldSummary(1, liveEnd, 0),
                    endBlockIndex: liveEnd === 18 ? 0 : null,
                },
            ]);
            if (liveEnd === 16)
                db.prepare(
                    "UPDATE compartments SET end_message_id = NULL WHERE session_id = ?",
                ).run(sessionId);
        }
        const executor = executorCoveringRequestedRange((start) => (start === 1 ? 18 : null));
        const result = await withMessages(sessionId, 60, () =>
            runManagedRecomp(context(db, executor), sessionId),
        );
        expect(result).toContain("## Magic Recomp — Partial");
        expect(getCompartments(db, sessionId).map((c) => [c.title, c.endMessage])).toEqual([
            ["Rebuilt", 18],
        ]);
        expect(getRecompStaging(db, sessionId)).toBeNull();
    });

    it.each([
        "m-46",
        null,
        "retired-id",
    ])("compares the live end by raw ordinal or falls back to the stored boundary (%s)", async (endId) => {
        appendCompartments(db, sessionId, [oldSummary(1, endId === "m-46" ? 12 : 46, 0)]);
        db.prepare("UPDATE compartments SET end_message_id = ? WHERE session_id = ?").run(
            endId,
            sessionId,
        );
        const executor = executorCoveringRequestedRange((start) => (start === 1 ? 18 : null));
        const result = await withMessages(sessionId, 60, () =>
            executeContextRecompWithResult(buildRecompDeps(context(db, executor), sessionId)),
        );
        expect(result.message).toStartWith("## Magic Recomp — Paused");
        expect(result.published).toBe(false);
        expect(getRecompStaging(db, sessionId)?.lastEndMessage).toBe(18);
    });

    it.each([
        { count: 17, omitted: [] },
        { count: 60, omitted: [1] },
        { count: 60, omitted: [18] },
    ])("starts at 1 rather than using a staged range no longer in the host ($count, $omitted)", async ({
        count,
        omitted,
    }) => {
        saveRecompStagingPass(
            db,
            sessionId,
            1,
            [rebuiltPrefix],
            [{ category: "test", content: "old staged fact" }],
        );
        const executor = executorCoveringRequestedRange();
        const result = await withMessages(
            sessionId,
            count,
            () => runManagedRecomp(context(db, executor), sessionId),
            omitted,
        );
        expect(result).toContain("## Magic Recomp — Complete");
        expect(result).not.toContain("Resumed");
        expect(executor.requestedStarts).toEqual([1]);
        expect(getRecompStaging(db, sessionId)).toBeNull();
    });

    it("discards a staged range when starting a full rebuild", async () => {
        saveRecompStagingPass(db, sessionId, 1, [rebuiltPrefix], []);
        setRecompPartialRange(db, sessionId, { start: 1, end: 40 });
        const executor = executorCoveringRequestedRange();
        const result = await withMessages(sessionId, 60, () =>
            runManagedRecomp(context(db, executor), sessionId),
        );
        expect(result).toContain("## Magic Recomp — Complete");
        expect(result).not.toContain("Resumed");
        expect(executor.requestedStarts).toEqual([1]);
        expect(getRecompPartialRange(db, sessionId)).toBeNull();
    });

    it("clears both staging tables when no raw messages remain", async () => {
        saveRecompStagingPass(
            db,
            sessionId,
            1,
            [rebuiltPrefix],
            [{ category: "test", content: "old staged fact" }],
        );
        const executor = executorCoveringRequestedRange();
        const message = await withMessages(sessionId, 0, () =>
            runManagedRecomp(context(db, executor), sessionId),
        );
        expect(message).toContain("No raw history exists");
        expect(executor.requestedStarts).toEqual([]);
        expect(getRecompStaging(db, sessionId)).toBeNull();
        expect(
            db.prepare("SELECT * FROM recomp_facts WHERE session_id = ?").all(sessionId),
        ).toEqual([]);
    });

    it("leaves a paused full prefix for the next full run when a range rebuild refuses it", async () => {
        appendCompartments(db, sessionId, [oldSummary(1, 46, 0)]);
        const stopped = executorCoveringRequestedRange((start) => (start === 1 ? 18 : null));
        expect(
            await withMessages(sessionId, 60, () =>
                runManagedRecomp(context(db, stopped), sessionId),
            ),
        ).toStartWith("## Magic Recomp — Paused");
        const staged = getRecompStaging(db, sessionId);
        expect(staged?.lastEndMessage).toBe(18);

        const range = executorCoveringRequestedRange();
        const refusal = await withMessages(sessionId, 60, () =>
            runManagedRecomp(context(db, range), sessionId, { range: { start: 1, end: 10 } }),
        );
        expect(refusal).toBe(
            "## Magic Recomp — Failed\n\nA full rebuild is paused at message 18. Run `/ctx-recomp` without arguments to continue it. A partial recomp can start when it completes or is discarded.",
        );
        expect(range.requestedStarts).toEqual([]);
        expect(getRecompStaging(db, sessionId)).toEqual(staged);

        const resumed = executorCoveringRequestedRange();
        const complete = await withMessages(sessionId, 60, () =>
            runManagedRecomp(context(db, resumed), sessionId),
        );
        expect(complete).toContain("Resumed from previous interrupted run.");
        expect(resumed.requestedStarts).toEqual([19]);
    });

    it("completes an empty tail by carrying aligned live noise coverage exactly once", async () => {
        appendCompartments(db, sessionId, [
            oldSummary(1, 40, 0),
            {
                ...oldSummary(41, 46, 1),
                title: "",
                content: "",
                episodeType: "filtered-noise",
                importance: 1,
                p1: "noise tier one",
                p2: "noise tier two",
                p3: "noise tier three",
                p4: "noise tier four",
                startBlockIndex: 0,
                endBlockIndex: 2,
            },
        ]);
        incrementCompressionDepth(db, sessionId, 1, 46);
        incrementCompressionDepth(db, sessionId, 1, 46);
        const carried = getCompartments(db, sessionId).at(-1)!;
        const executor = executorCoveringRequestedRange((start, end) =>
            Math.min(end, start === 1 ? 20 : 40),
        );
        const markerEnds: number[] = [];
        const deps = buildRecompDeps(context(db, executor), sessionId);
        const result = await withMessages(
            sessionId,
            60,
            () =>
                executeContextRecompWithResult({
                    ...deps,
                    compactionMarkerStrategy: {
                        ...deps.compactionMarkerStrategy,
                        publish: (_db, _sessionId, end) => {
                            markerEnds.push(end);
                            return true;
                        },
                    },
                }),
            [],
            41,
        );
        expect(result.published).toBe(true);
        expect(result.message).toStartWith("## Magic Recomp — Complete");
        expect(result.message).not.toContain("could not be rebuilt");
        expect(executor.requestedStarts).toEqual([1, 21]);
        const live = getCompartments(db, sessionId);
        expect(live.map((row) => [row.sequence, row.startMessage, row.endMessage])).toEqual([
            [0, 1, 20],
            [1, 21, 40],
            [2, 41, 46],
        ]);
        const carriedAfter = live.at(-1)!;
        expect(carriedAfter).toEqual({
            ...carried,
            sequence: 2,
            id: carriedAfter.id,
            createdAt: carriedAfter.createdAt,
        });
        const represented = live.flatMap((row) =>
            Array.from(
                { length: row.endMessage - row.startMessage + 1 },
                (_, i) => row.startMessage + i,
            ),
        );
        const raw = Array.from({ length: 14 }, (_, i) => i + 47);
        expect([...represented, ...raw]).toEqual(Array.from({ length: 60 }, (_, i) => i + 1));
        expect(getRecompStaging(db, sessionId)).toBeNull();
        const depth = db
            .prepare(
                "SELECT message_ordinal, depth FROM compression_depth WHERE session_id = ? ORDER BY message_ordinal",
            )
            .all(sessionId);
        expect(depth).toEqual(
            Array.from({ length: 6 }, (_, i) => ({ message_ordinal: 41 + i, depth: 2 })),
        );
        expect(markerEnds).toEqual([46]);
    });

    it("explains what remains raw when completion reaches an empty chunk beyond live coverage", async () => {
        appendCompartments(db, sessionId, [oldSummary(1, 40, 0)]);
        const ex = executorCoveringRequestedRange((start, end) =>
            Math.min(end, start === 1 ? 20 : 40),
        );
        const ctx = context(db, ex);
        const message = await withMessages(
            sessionId,
            60,
            () => runManagedRecomp(ctx, sessionId),
            [],
            41,
        );
        expect(message).toBe(
            "## Magic Recomp — Complete\n\nRebuilt 2 history blocks through message 40. Messages 41 to 55 have nothing to summarize and stay as they are.",
        );
        expect(ctx.liveSessionState.recompProgressBySession.get(sessionId)?.phase).toBe("done");
        expect(getCompartments(db, sessionId).at(-1)?.endMessage).toBe(40);
        expect(getRecompStaging(db, sessionId)).toBeNull();
    });

    it("reports a protected-tail skip without claiming to have lost a lease", async () => {
        const ex = executorCoveringRequestedRange();
        const ctx = context(db, ex);
        const reason =
            "Nothing to rebuild yet: every message is still in the recent part that is kept raw.";
        const message = await withMessages(sessionId, 5, () => runManagedRecomp(ctx, sessionId));
        expect(message).toBe(`## Magic Recomp — Skipped\n\n${reason}`);
        expect(ctx.liveSessionState.recompProgressBySession.get(sessionId)).toMatchObject({
            phase: "skipped",
            message: reason,
        });
        expect(ex.requestedStarts).toEqual([]);
        expect(getCompartments(db, sessionId)).toEqual([]);
    });

    it("does not carry any of an empty tail if one live row has no endpoint ID", async () => {
        appendCompartments(db, sessionId, [
            oldSummary(1, 40, 0),
            oldSummary(41, 43, 1),
            oldSummary(44, 46, 2),
        ]);
        db.prepare(
            "UPDATE compartments SET end_message_id = NULL WHERE session_id = ? AND sequence = 2",
        ).run(sessionId);
        const live = () =>
            db
                .prepare("SELECT * FROM compartments WHERE session_id = ? ORDER BY sequence")
                .all(sessionId);
        const before = live();
        const ex = executorCoveringRequestedRange((start) => (start === 1 ? 40 : null));
        const run = () =>
            withMessages(sessionId, 60, () => runManagedRecomp(context(db, ex), sessionId), [], 41);
        expect(await run()).toStartWith("## Magic Recomp — Paused");
        expect(getRecompStaging(db, sessionId)?.lastEndMessage).toBe(40);
        expect(await run()).toContain("The unfinished rebuild was discarded.");
        expect(live()).toEqual(before);
        expect(getRecompStaging(db, sessionId)).toBeNull();
    });

    it("preserves a carried noise marker's stored legacy and unresolved status in a full rebuild", async () => {
        appendCompartments(db, sessionId, [oldSummary(1, 40, 0), noiseMarker(41, 46, 1)]);
        db.prepare(
            "UPDATE compartments SET rebase_status = 'unresolved' WHERE session_id = ? AND sequence = 1",
        ).run(sessionId);
        const expected = [{ start_message: 41, legacy: 0, rebase_status: "unresolved" }];
        expect(storedCarryFlags(db, sessionId)).toEqual(expected);

        const ex = executorCoveringRequestedRange((start) => (start === 1 ? 40 : null));
        const result = await withMessages(
            sessionId,
            60,
            () => runManagedRecomp(context(db, ex), sessionId),
            [],
            41,
        );
        expect(result).toContain("Kept 1 existing history block through message 46.");
        expect(storedCarryFlags(db, sessionId)).toEqual(expected);
    });

    it("preserves both carried flanks' stored flags when a range rebuild publishes", async () => {
        appendCompartments(db, sessionId, [
            noiseMarker(1, 3, 0),
            oldSummary(4, 6, 1),
            noiseMarker(7, 9, 2),
        ]);
        db.prepare(
            "UPDATE compartments SET rebase_status = 'unresolved' WHERE session_id = ? AND sequence IN (0, 2)",
        ).run(sessionId);
        const expected = [
            { start_message: 1, legacy: 0, rebase_status: "unresolved" },
            { start_message: 7, legacy: 0, rebase_status: "unresolved" },
        ];
        expect(storedCarryFlags(db, sessionId)).toEqual(expected);

        const ex = executorCoveringRequestedRange();
        const result = await withMessages(sessionId, 15, () =>
            runManagedRecomp(context(db, ex), sessionId, { range: { start: 4, end: 6 } }),
        );
        expect(result).toStartWith("## Magic Recomp — Partial Complete");
        expect(ex.requestedStarts).toEqual([4]);
        expect(storedCarryFlags(db, sessionId)).toEqual(expected);
    });

    it.each([
        ["retired end id", { ...oldSummary(41, 46, 1), endMessageId: "retired-46" }],
        ["retired start id", { ...oldSummary(41, 46, 1), startMessageId: "retired-41" }],
        ["gap at 41", oldSummary(42, 46, 1)],
        ["overlap at 40", oldSummary(40, 46, 1)],
    ] as const)("does not carry an empty tail with a %s", async (_case, tail) => {
        appendCompartments(db, sessionId, [oldSummary(1, 40, 0), tail]);
        const before = getCompartments(db, sessionId);
        const ex = executorCoveringRequestedRange((start) => (start === 1 ? 40 : null));
        const run = () =>
            withMessages(sessionId, 60, () => runManagedRecomp(context(db, ex), sessionId), [], 41);

        expect(await run()).toStartWith("## Magic Recomp — Paused");
        expect(getCompartments(db, sessionId)).toEqual(before);
        expect(getRecompStaging(db, sessionId)?.lastEndMessage).toBe(40);
        expect(await run()).toContain("The unfinished rebuild was discarded.");
        expect(getCompartments(db, sessionId)).toEqual(before);
        expect(getRecompStaging(db, sessionId)).toBeNull();
        expect(ex.requestedStarts).toEqual([1]);
    });

    it("discards a resumed empty tail if a revert retired the live carry ids but not the staged ids", async () => {
        appendCompartments(db, sessionId, [oldSummary(1, 40, 0), oldSummary(41, 46, 1)]);
        saveRecompStagingPass(
            db,
            sessionId,
            1,
            [{ ...oldSummary(1, 40, 0), title: "Rebuilt", p1: "Rebuilt 1-40." }],
            [],
        );
        const before = getCompartments(db, sessionId);
        const ex = executorCoveringRequestedRange();
        const result = await withMessages(
            sessionId,
            60,
            () => runManagedRecomp(context(db, ex), sessionId),
            [41, 42, 43, 44, 45, 46],
            41,
        );
        expect(result).toContain("The unfinished rebuild was discarded.");
        expect(getCompartments(db, sessionId)).toEqual(before);
        expect(getRecompStaging(db, sessionId)).toBeNull();
        expect(ex.requestedStarts).toEqual([]);
    });

    it("pauses on a model failure at an aligned live boundary rather than carrying the live tail", async () => {
        appendCompartments(db, sessionId, [oldSummary(1, 40, 0), oldSummary(41, 46, 1)]);
        const before = getCompartments(db, sessionId);
        const ex = executorCoveringRequestedRange((start) => (start === 1 ? 40 : null));
        const result = await withMessages(sessionId, 60, () =>
            runManagedRecomp(context(db, ex), sessionId),
        );
        expect(result).toStartWith("## Magic Recomp — Paused");
        expect(getCompartments(db, sessionId)).toEqual(before);
        expect(getRecompStaging(db, sessionId)?.lastEndMessage).toBe(40);
        expect(ex.requestedStarts).toContain(41);
    });

    it("keeps a new pass after a resumed run stops, then discards on a repeat without progress", async () => {
        appendCompartments(db, sessionId, [oldSummary(1, 46, 0)]);
        saveRecompStagingPass(db, sessionId, 1, [rebuiltPrefix], []);
        const before = getCompartments(db, sessionId);
        const ex = executorCoveringRequestedRange((start) => (start === 19 ? 30 : null));
        const run = () =>
            withMessages(sessionId, 60, () => runManagedRecomp(context(db, ex), sessionId), [], 31);
        const first = await run();
        expect(first).toStartWith("## Magic Recomp — Paused");
        expect(first).toContain("Messages 1-30 of 55 are rebuilt and kept for the next run.");
        expect(getRecompStaging(db, sessionId)?.lastEndMessage).toBe(30);
        expect(getCompartments(db, sessionId)).toEqual(before);

        expect(await run()).toContain("The unfinished rebuild was discarded.");
        expect(getRecompStaging(db, sessionId)).toBeNull();
        expect(getCompartments(db, sessionId)).toEqual(before);
        expect(ex.requestedStarts).toEqual([19]);
    });

    it("does not replace the resolved furthest end with an out-of-order newest sequence", async () => {
        appendCompartments(db, sessionId, [oldSummary(1, 46, 0), oldSummary(20, 30, 1)]);
        const before = getCompartments(db, sessionId);
        const executor = executorCoveringRequestedRange((start) => (start === 1 ? 35 : null));
        const result = await withMessages(sessionId, 60, () =>
            executeContextRecompWithResult(buildRecompDeps(context(db, executor), sessionId)),
        );
        expect(getCompartments(db, sessionId)).toEqual(before);
        expect(result.published).toBe(false);
        expect(result.message).toStartWith("## Magic Recomp — Paused");
        expect(getRecompStaging(db, sessionId)?.lastEndMessage).toBe(35);
    });

    it.each([
        false,
        true,
    ])("reports history change rather than lease loss when a pass loses its staging (pass succeeds=%s)", async (succeeds) => {
        appendCompartments(db, sessionId, [oldSummary(1, 46, 0)]);
        const before = getCompartments(db, sessionId);
        let removed = false;
        const executor = executorCoveringRequestedRange((start, end) => {
            if (start === 1) return 18;
            if (!removed) {
                expect(getRecompStaging(db, sessionId)?.lastEndMessage).toBe(18);
                clearRecompStaging(db, sessionId);
                removed = true;
            }
            return succeeds ? end : null;
        });
        const result = await withMessages(sessionId, 60, () =>
            executeContextRecompWithResult(buildRecompDeps(context(db, executor), sessionId)),
        );
        expect(removed).toBe(true);
        expect(result).toEqual({
            published: false,
            message:
                "## Magic Recomp — Failed\n\nThe unfinished rebuild was removed because the session's history changed. Nothing was published.\nRun /ctx-recomp again.",
        });
        expect(getCompartments(db, sessionId)).toEqual(before);
        expect(getRecompStaging(db, sessionId)).toBeNull();
    });

    it("rejects noncontiguous resume staging even when every endpoint is present", async () => {
        saveRecompStagingPass(
            db,
            sessionId,
            1,
            [
                rebuiltPrefix,
                {
                    ...rebuiltPrefix,
                    sequence: 1,
                    startMessage: 20,
                    startMessageId: "m-20",
                    endMessage: 25,
                    endMessageId: "m-25",
                },
            ],
            [],
        );
        const executor = executorCoveringRequestedRange();
        const result = await withMessages(sessionId, 60, () =>
            runManagedRecomp(context(db, executor), sessionId),
        );
        expect(executor.requestedStarts).toEqual([1]);
        expect(result).toStartWith("## Magic Recomp — Complete");
        expect(getRecompStaging(db, sessionId)).toBeNull();
    });

    it.each([
        "empty chunk",
        "unsafe chunk",
        "no progress",
    ] as const)("discards a repeated %s stop without making the live history shorter", async (exit) => {
        appendCompartments(db, sessionId, [oldSummary(1, 46, 0)]);
        const before = getCompartments(db, sessionId);
        const ex = executorCoveringRequestedRange((start) => (start === 1 ? 18 : null));
        const realRead = rawSession.readSessionChunk;
        const realCoverage = validation.validateChunkCoverage;
        const realPass = historian.runValidatedHistorianPass;
        const chunk =
            exit === "empty chunk"
                ? spyOn(rawSession, "readSessionChunk").mockImplementation((...args) => {
                      const real = realRead(...args);
                      return (args[2] ?? 1) >= 19 ? { ...real, text: "", messageCount: 0 } : real;
                  })
                : undefined;
        const coverage =
            exit === "unsafe chunk"
                ? spyOn(validation, "validateChunkCoverage").mockImplementation((args) =>
                      args.startIndex >= 19 ? "unrepresented message" : realCoverage(args),
                  )
                : undefined;
        let failedAttempts = 0;
        const pass =
            exit === "no progress"
                ? spyOn(historian, "runValidatedHistorianPass").mockImplementation((args) => {
                      if (args.chunk.startIndex < 19) return realPass(args);
                      if (++failedAttempts > 1)
                          throw new Error("historian was called again without making progress");
                      return Promise.resolve({
                          ok: true,
                          compartments: [{ ...rebuiltPrefix, sequence: 1, startMessage: 19 }],
                          facts: [],
                      });
                  })
                : undefined;
        try {
            const ctx = context(db, ex);
            const run = () => withMessages(sessionId, 60, () => runManagedRecomp(ctx, sessionId));
            const reason = {
                "empty chunk":
                    "Raw history 19-55 could not be turned into a valid historian chunk. (MC-R01)",
                "unsafe chunk": "The next chunk could not be represented safely. (MC-R01)",
                "no progress": "Recomp made no forward progress after messages 19-55. (MC-R01)",
            }[exit];
            const continues =
                "Run /ctx-recomp again to continue from message 19. If it stops at the same place again, the unfinished rebuild is discarded and your history stays as it is.";
            expect(await run()).toBe(
                `## Magic Recomp — Paused\n\nRebuilt messages 1-18 of 55, then stopped. ${reason}\nYour current history is unchanged.\n${continues}`,
            );
            const paused = ctx.liveSessionState.recompProgressBySession.get(sessionId);
            expect(paused?.phase).toBe("failed");
            expect(pausedRecompReason(paused?.message)).toEndWith(continues);
            expect(getRecompStaging(db, sessionId)?.lastEndMessage).toBe(18);
            failedAttempts = 0;
            const result = await run();
            expect(result).toBe(
                `## Magic Recomp — Failed\n\nThe rebuild could not get past message 19. ${reason}\nThe unfinished rebuild was discarded.\nYour current history is unchanged.`,
            );
            expect(result).not.toContain("again");
            const discarded = ctx.liveSessionState.recompProgressBySession.get(sessionId);
            expect(discarded?.phase).toBe("failed");
            expect(pausedRecompReason(discarded?.message)).toBeNull();
            expect(getRecompStaging(db, sessionId)).toBeNull();
            expect(getCompartments(db, sessionId)).toEqual(before);
        } finally {
            chunk?.mockRestore();
            coverage?.mockRestore();
            pass?.mockRestore();
        }
        const range = await withMessages(sessionId, 60, () =>
            runManagedRecomp(context(db, executorCoveringRequestedRange()), sessionId, {
                range: { start: 1, end: 46 },
            }),
        );
        expect(range).toStartWith("## Magic Recomp — Partial Complete");
    });

    it.each([
        ["full budget", false],
        ["model failed", true],
    ] as const)("discards an unsafe resumed chunk only at full budget (%s)", async (_case, modelFailed) => {
        appendCompartments(db, sessionId, [oldSummary(1, 46, 0)]);
        saveRecompStagingPass(db, sessionId, 1, [rebuiltPrefix], []);
        const staged = getRecompStaging(db, sessionId);
        const live = getCompartments(db, sessionId);
        const ex = executorCoveringRequestedRange(() => null);
        const checkedEnds: number[] = [];
        const realCoverage = validation.validateChunkCoverage;
        const coverage = spyOn(validation, "validateChunkCoverage").mockImplementation((chunk) => {
            checkedEnds.push(chunk.endIndex);
            return !modelFailed || ex.requestedStarts.length > 0
                ? "unrepresented message"
                : realCoverage(chunk);
        });
        try {
            const result = await withMessages(
                sessionId,
                60,
                () => runManagedRecomp(context(db, ex), sessionId),
                [],
                Infinity,
                {
                    text: (ordinal) =>
                        `message ${ordinal} ${"lorem ipsum dolor sit amet consectetur adipiscing elit ".repeat(60)}`,
                    role: (ordinal) => (ordinal % 2 === 1 ? "user" : "assistant"),
                },
            );
            expect(result).toContain("The next chunk could not be represented safely. (MC-R01)");
            if (modelFailed) {
                expect(ex.requestedStarts.length).toBeGreaterThan(0);
                expect(ex.requestedStarts.every((start) => start === 19)).toBe(true);
                expect(checkedEnds).toHaveLength(2);
                expect(checkedEnds[1]!).toBeLessThan(checkedEnds[0]!);
                expect(result).toStartWith("## Magic Recomp — Paused");
                expect(getRecompStaging(db, sessionId)).toEqual(staged);
            } else {
                expect(ex.requestedStarts).toEqual([]);
                expect(checkedEnds).toHaveLength(1);
                expect(result).toContain("The unfinished rebuild was discarded.");
                expect(getRecompStaging(db, sessionId)).toBeNull();
            }
            expect(getCompartments(db, sessionId)).toEqual(live);
        } finally {
            coverage.mockRestore();
        }
    });

    it("resumes an empty-chunk pause when the session gains summarizable messages", async () => {
        appendCompartments(db, sessionId, [oldSummary(1, 46, 0)]);
        const ex = executorCoveringRequestedRange((start, end) => (start === 1 ? 18 : end));
        const run = (count: number) =>
            withMessages(
                sessionId,
                count,
                () => runManagedRecomp(context(db, ex), sessionId),
                [],
                19,
                { noiseThrough: 55 },
            );
        expect(await run(60)).toStartWith("## Magic Recomp — Paused");
        expect(getRecompStaging(db, sessionId)?.lastEndMessage).toBe(18);
        expect(await run(70)).toStartWith("## Magic Recomp — Complete");
        expect(ex.requestedStarts).toEqual([1, 19]);
        expect(getCompartments(db, sessionId).at(-1)?.endMessage).toBe(65);
        expect(getRecompStaging(db, sessionId)).toBeNull();
    });

    it.each(["window", "model"] as const)("keeps staging on repeated %s stops", async (exit) => {
        appendCompartments(db, sessionId, [oldSummary(1, 46, 0)]);
        saveRecompStagingPass(db, sessionId, 1, [rebuiltPrefix], []);
        const before = getRecompStaging(db, sessionId);
        const fit =
            exit === "window"
                ? spyOn(fitting, "fitRecompHistorianPrompt").mockReturnValue({
                      ok: false,
                      reason: "fixed instructions exceed the model window",
                  })
                : undefined;
        try {
            const ex = executorCoveringRequestedRange(() => null);
            for (let i = 0; i < 2; i++) {
                const result = await withMessages(sessionId, 60, () =>
                    executeContextRecompWithResult(buildRecompDeps(context(db, ex), sessionId)),
                );
                expect(result.published).toBe(false);
                const reason =
                    exit === "window"
                        ? "History compression is paused because the history model's context window is too small for its instructions. Set historian.model in magic-context.jsonc to a model with a larger context window. (MC-H05)"
                        : "History compression could not be rebuilt. (MC-R01)";
                expect(result.message).toBe(
                    `## Magic Recomp — Paused\n\nMessages 1-18 of 55 are rebuilt and kept for the next run. ${reason}\nYour current history is unchanged.\nRun /ctx-recomp again to continue from message 19.`,
                );
                expect(getRecompStaging(db, sessionId)).toEqual(before);
            }
        } finally {
            fit?.mockRestore();
        }
    });

    it("discards an invalid final set without publishing or offering it for resume", async () => {
        appendCompartments(db, sessionId, [oldSummary(1, 46, 0)]);
        const liveBefore = getCompartments(db, sessionId);
        const pass = spyOn(historian, "runValidatedHistorianPass").mockResolvedValue({
            ok: true,
            compartments: [{ ...rebuiltPrefix, startMessage: 2, endMessage: 55 }],
            facts: [],
        });
        try {
            const result = await withMessages(sessionId, 60, () =>
                executeContextRecompWithResult(
                    buildRecompDeps(context(db, executorCoveringRequestedRange()), sessionId),
                ),
            );
            expect(result).toEqual({
                published: false,
                message:
                    "## Magic Recomp — Failed\n\nHistory compression could not be rebuilt. Run /ctx-recomp again. (MC-R01)",
            });
            expect(getRecompStaging(db, sessionId)).toBeNull();
            expect(getCompartments(db, sessionId)).toEqual(liveBefore);
        } finally {
            pass.mockRestore();
        }
    });

    it.each([
        false,
        true,
    ])("keeps staging and reports Skipped on lease loss (early stop=%s)", async (early) => {
        appendCompartments(db, sessionId, [oldSummary(1, 46, 0)]);
        const liveBefore = getCompartments(db, sessionId);
        const executor = executorCoveringRequestedRange((start, end) => {
            if (early && start === 1) return 18;
            const holder = db
                .prepare("SELECT holder_id FROM compartment_state_lease WHERE session_id = ?")
                .get(sessionId) as { holder_id: string } | null;
            if (holder) releaseCompartmentLease(db, sessionId, holder.holder_id);
            return early ? null : end;
        });
        const result = await withMessages(sessionId, 60, () =>
            executeContextRecompWithResult(buildRecompDeps(context(db, executor), sessionId)),
        );
        expect(result.message).toBe(
            "## Magic Recomp — Skipped\n\nAnother process acquired the compartment-state lease before recomp could publish. No state was written.",
        );
        expect(result.published).toBe(false);
        expect(getRecompStaging(db, sessionId)?.lastEndMessage).toBe(early ? 18 : 55);
        expect(getCompartments(db, sessionId)).toEqual(liveBefore);
    });
});
