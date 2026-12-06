import { afterEach, beforeEach, describe, expect, it } from "bun:test";
import { join } from "node:path";
import {
    appendCompartments,
    getCompartments,
    getRecompStaging,
} from "../../features/magic-context/compartment-storage";
import { getMemoryCount } from "../../features/magic-context/memory/storage-memory";
import {
    getHistorianFailureState,
    getPendingOps,
    insertTag,
} from "../../features/magic-context/storage";
import { initializeDatabase } from "../../features/magic-context/storage-db";
import { _resetHarnessForTesting, setHarness } from "../../shared/harness";
import { resetOpenCodeDbPathStateForTesting } from "../../shared/opencode-db-path";
import { Database } from "../../shared/sqlite";
import { createTestTempDir } from "../../shared/test-temp-dir";
import { createV2RawMessageProvider, createV2RawMessageReader } from "../../v2/hooks/store";
import { V2StoreReader } from "../../v2/store-reader";
import {
    executeContextRecompWithResult,
    getActiveCompartmentRun,
    startCompartmentAgent,
} from "./compartment-runner";
import type { HiddenCompletionExecutor } from "./compartment-runner-types";
import { writeOpenCodeV1FixtureStore } from "./opencode-v1-store-fixture";
import {
    prepareRawSessionOrdinals,
    readSessionChunk,
    setRawMessageProvider,
    visitRawSessionMessagesAsync,
} from "./read-session-chunk";
import { closeReadOnlySessionDb } from "./read-session-db";

const sessionId = "publication-fence";
const originalText = "The selected configuration is the original blue setting.";
const sameLengthText = originalText.replace("blue", "pink");
const editedText = "The selected configuration is now the revised green setting.";
const originalResult = "Unrendered tool output before the request";
const editedResult = "Unrendered tool output after the request";
const publishedTitle = "Reviewed history";
const messageCount = 20;

async function withStore(run: (fixture: ReturnType<typeof createStore>) => Promise<void>) {
    const fixture = createStore();
    try {
        await run(fixture);
    } finally {
        fixture.cleanup();
    }
}

function createStore() {
    const temp = createTestTempDir("publication-fence-");
    const path = join(temp.dir, "opencode.db");
    const raw = new Database(path);
    const db = new Database(":memory:");
    initializeDatabase(db);
    raw.exec(`CREATE TABLE session_message (id TEXT PRIMARY KEY, session_id TEXT, type TEXT,
        seq INTEGER, time_created INTEGER, time_updated INTEGER, data TEXT);
        CREATE TABLE session_part (message_id TEXT NOT NULL, session_id TEXT NOT NULL,
        ordinal INTEGER NOT NULL, type TEXT NOT NULL, call_id TEXT, time_created INTEGER NOT NULL,
        time_updated INTEGER NOT NULL, data TEXT NOT NULL, PRIMARY KEY (message_id, ordinal));`);
    const insert = raw.prepare("INSERT INTO session_message VALUES (?, ?, ?, ?, ?, ?, ?)");
    function toolMessage(output: string) {
        return JSON.stringify({
            content: [
                { type: "text", text: "Checked the configuration." },
                {
                    type: "tool",
                    name: "read",
                    id: "read-config",
                    state: {
                        status: "completed",
                        input: { filePath: "config.ts" },
                        content: [{ type: "text", text: output }],
                    },
                },
            ],
        });
    }
    for (let seq = 1; seq <= messageCount; seq++) {
        const text = `Turn ${seq}: Review the configuration before changing the default setting.`;
        const user = seq % 2 === 1;
        const data = user ? { text } : { content: seq === 4 ? [] : [{ type: "text", text }] };
        insert.run(
            `m-${seq}`,
            sessionId,
            user ? "user" : "assistant",
            seq,
            seq,
            seq,
            seq === 6 ? toolMessage(originalResult) : JSON.stringify(data),
        );
    }
    raw.prepare("INSERT INTO session_part VALUES ('m-4', ?, 0, 'text', NULL, 4, 4, ?)").run(
        sessionId,
        JSON.stringify({ type: "text", text: originalText }),
    );
    const reader = createV2RawMessageReader(() => new V2StoreReader(path), path);
    const unregister = setRawMessageProvider(sessionId, {
        ...createV2RawMessageProvider(reader, sessionId),
        readMessages: () => reader.readPage(sessionId, 0, messageCount, messageCount),
    });
    insertTag(db, sessionId, "read-config", "tool", 100, 1, 0, "read", 0, "m-6");
    return {
        deps: {
            client: undefined as never,
            db,
            sessionId,
            directory: temp.dir,
            historianChunkTokens: 10_000,
            memoryEnabled: true,
        },
        edit: (text: string) =>
            raw
                .prepare(
                    "UPDATE session_part SET data = ?, time_updated = 21 WHERE message_id = 'm-4' AND ordinal = 0",
                )
                .run(JSON.stringify({ type: "text", text })).changes,
        editInline: (ordinal: number) =>
            raw
                .prepare("UPDATE session_message SET data = ?, time_updated = 21 WHERE id = ?")
                .run(
                    JSON.stringify(
                        ordinal % 2
                            ? { text: editedText }
                            : { content: [{ type: "text", text: editedText }] },
                    ),
                    `m-${ordinal}`,
                ).changes,
        editToolResult: () =>
            raw
                .prepare("UPDATE session_message SET data = ?, time_updated = 21 WHERE id = 'm-6'")
                .run(toolMessage(editedResult)).changes,
        cleanup: () => {
            unregister();
            db.close();
            raw.close();
            temp.cleanup();
        },
    };
}

function historianExecutor(
    afterRead?: () => void,
    shape: "full" | "split" | "prefix" = "full",
    harness: "opencode" | "opencode2" = "opencode2",
) {
    const prompts: string[] = [];
    const executor: HiddenCompletionExecutor = {
        capabilities: { tools: false, harness },
        open: async () => ({ id: "historian-child" }),
        attempt: async (_, request) => {
            prompts.push(JSON.stringify(request));
        },
        collect: async () => {
            const range = prompts.at(-1)?.match(/Messages (\d+)-(\d+):/);
            if (!range) throw new Error("Missing historian input range");
            const [, start, end] = range;
            afterRead?.();
            const compartment = (first: number, last: number, title: string) =>
                `<compartment start="${first}" end="${last}" title="${title}"><p1>${originalText}</p1></compartment>`;
            const last = shape === "prefix" ? 6 : Number(end);
            const compartments =
                shape === "split"
                    ? compartment(Number(start), 6, publishedTitle) +
                      compartment(7, Number(end), "Provisional summary")
                    : Number(start) <= last
                      ? compartment(Number(start), last, publishedTitle)
                      : "";
            return {
                text: `<output>${compartments}<unprocessed_from>${last + 1}</unprocessed_from><facts><CONFIG_VALUES>\n* [at_compartment=1] Use the blue configuration by default.\n</CONFIG_VALUES></facts></output>`,
                reasoning: null,
                lengthCapped: false,
                usage: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0 },
            };
        },
        close: async () => {},
    };
    return { executor, prompts };
}

function expectOriginalInput(prompts: string[], outcome?: string) {
    expect(prompts, outcome).toHaveLength(1);
    expect(prompts[0]).toContain("Messages 1-10:");
    expect(prompts[0]).toContain(originalText);
    expect(prompts[0]).not.toContain(editedText);
    expect(prompts[0]).not.toContain(sameLengthText);
    expect(prompts[0]).not.toContain(originalResult);
}

const changes = [
    "unchanged input",
    "same-length interior part edit",
    "different-length interior part edit",
    "outside-range edit",
    "tool-result-only edit",
] as const;

function applyEdit(fixture: ReturnType<typeof createStore>, change: (typeof changes)[number]) {
    switch (change) {
        case "unchanged input":
            return 0;
        case "same-length interior part edit":
            return fixture.edit(sameLengthText);
        case "different-length interior part edit":
            return fixture.edit(editedText);
        case "outside-range edit":
            return fixture.editInline(12);
        case "tool-result-only edit":
            return fixture.editToolResult();
    }
}

function seedPublishedHistory({ deps }: ReturnType<typeof createStore>) {
    appendCompartments(deps.db, sessionId, [
        {
            sequence: 0,
            startMessage: 1,
            endMessage: 10,
            startMessageId: "m-1",
            endMessageId: "m-10",
            title: "Previous history",
            content: "Previously published summary.",
        },
    ]);
    return getCompartments(deps.db, sessionId);
}

function expectDigestCaptureParity(expectedToolText: string) {
    const expandTools = { read: "Read ${input.filePath}: ${output}" };
    const original = readSessionChunk(sessionId, 10_000, 1, 10, { expandTools });
    const captured = readSessionChunk(sessionId, 10_000, 1, 10, {
        expandTools,
        captureInputDigests: true,
    });
    expect(original.text).toContain(expectedToolText);
    expect(captured.text).toBe(original.text);
    // The upper bound is exclusive: the chunk does not contain message 10.
    expect(captured.inputDigests?.size).toBe(9);
    expect(captured.inputDigests?.has(4)).toBe(true);
}

it.each([
    "unchanged input",
    "same-length edit",
])("OpenCode 1 incremental publication with %s", async (change) => {
    const edit = change === "same-length edit";
    const temp = createTestTempDir("publication-v1-");
    const path = join(temp.dir, "opencode.db");
    const previousPath = process.env.OPENCODE_DB;
    writeOpenCodeV1FixtureStore(path, [{ sessionId, turns: 10 }]);
    const raw = new Database(path);
    const db = new Database(":memory:");
    try {
        setHarness("opencode");
        process.env.OPENCODE_DB = path;
        resetOpenCodeDbPathStateForTesting();
        closeReadOnlySessionDb();
        initializeDatabase(db);
        expect(await prepareRawSessionOrdinals(sessionId)).toBe(true);
        expectDigestCaptureParity("Read /src/File2.kt: xxxx");
        let edits = 0;
        const { executor, prompts } = historianExecutor(
            () => {
                if (!edit) return;
                edits = raw
                    .prepare("UPDATE part SET data = ? WHERE id = ?")
                    .run(
                        JSON.stringify({ type: "text", text: "reply! 2" }),
                        `${sessionId}-a000002-p2`,
                    ).changes;
            },
            "full",
            "opencode",
        );
        startCompartmentAgent({
            client: undefined as never,
            db,
            sessionId,
            directory: temp.dir,
            historianChunkTokens: 10_000,
            hiddenCompletionExecutor: executor,
            forceDrainQuota: true,
        });
        await getActiveCompartmentRun(sessionId)?.promise;
        expect(prompts).toHaveLength(1);
        expect(prompts[0]).toContain("answer 2");
        expect(edits).toBe(edit ? 1 : 0);
        expect(getCompartments(db, sessionId)).toHaveLength(edit ? 0 : 1);
    } finally {
        closeReadOnlySessionDb();
        if (previousPath === undefined) delete process.env.OPENCODE_DB;
        else process.env.OPENCODE_DB = previousPath;
        resetOpenCodeDbPathStateForTesting();
        _resetHarnessForTesting();
        db.close();
        raw.close();
        temp.cleanup();
    }
});

describe("OpenCode 2 history publication", () => {
    beforeEach(() => setHarness("opencode2"));
    afterEach(() => _resetHarnessForTesting());

    it("preserves rendered tool calls with digest capture", () =>
        withStore(async () => expectDigestCaptureParity(`Read config.ts: ${originalResult}`)));

    it("refuses to capture digests with expansion disabled", () => {
        expect(() =>
            readSessionChunk(sessionId, 10_000, 1, 10, {
                expand: false,
                captureInputDigests: true,
            }),
        ).toThrow("Historian input digests require tool expansion");
    });

    it("yields between pages of the bounded history visitor", () =>
        withStore(async () => {
            let turnRan = false;
            await visitRawSessionMessagesAsync(
                sessionId,
                1,
                4,
                ({ ordinal }) => {
                    if (ordinal === 2)
                        setImmediate(() => {
                            turnRan = true;
                        });
                    if (ordinal === 3) expect(turnRan).toBe(true);
                    return true;
                },
                { pageSize: 2, yieldBetweenPages: true },
            );
            expect(turnRan).toBe(true);
        }));

    it.each(["full", "range"] as const)("counts the third mismatched %s rebuild", (kind) =>
        withStore(async (fixture) => {
            const { deps, edit } = fixture;
            const previous = seedPublishedHistory(fixture);
            const options = kind === "range" ? { range: { start: 3, end: 6 } } : {};
            for (const [index, text] of [sameLengthText, editedText, originalText].entries()) {
                const { executor } = historianExecutor(() => {
                    edit(text);
                });
                const result = await executeContextRecompWithResult(
                    { ...deps, hiddenCompletionExecutor: executor },
                    options,
                );
                expect(result.message).toContain(index === 2 ? "Failed" : "Deferred");
                expect(getHistorianFailureState(deps.db, sessionId).failureCount).toBe(
                    index === 2 ? 1 : 0,
                );
                expect(getCompartments(deps.db, sessionId)).toEqual(previous);
                expect(getRecompStaging(deps.db, sessionId)).toBeNull();
            }
        }));

    describe.each(changes)("with %s", (change) => {
        const rejects =
            change === "same-length interior part edit" ||
            change === "different-length interior part edit";
        const expectedEdits = change === "unchanged input" ? 0 : 1;

        it("publishes only current incremental historian input", () =>
            withStore(async (fixture) => {
                const { deps } = fixture;
                let edits = 0;
                const { executor, prompts } = historianExecutor(() => {
                    edits += applyEdit(fixture, change);
                });
                startCompartmentAgent({
                    ...deps,
                    hiddenCompletionExecutor: executor,
                    forceDrainQuota: true,
                });
                await getActiveCompartmentRun(sessionId)?.promise;
                expectOriginalInput(prompts);
                expect(edits).toBe(expectedEdits);

                const rows = getCompartments(deps.db, sessionId);
                expect(rows.length, `Incremental historian: ${rows.length} published rows`).toBe(
                    rejects ? 0 : 1,
                );
                if (!rejects) expect(rows[0]?.title).toBe(publishedTitle);
                expect(getMemoryCount(deps.db)).toBe(rejects ? 0 : 1);
                expect(getPendingOps(deps.db, sessionId)).toHaveLength(rejects ? 0 : 1);
            }));

        it("promotes only current staged passes in a manual full rebuild", () =>
            withStore(async (fixture) => {
                const { deps } = fixture;
                const previous = seedPublishedHistory(fixture);
                let stagedRows = 0;
                let edits = 0;
                const { executor, prompts } = historianExecutor();
                const result = await executeContextRecompWithResult({
                    ...deps,
                    hiddenCompletionExecutor: executor,
                    onRecompProgress: ({ passCount }) => {
                        if (passCount !== 1) return;
                        stagedRows = getRecompStaging(deps.db, sessionId)?.compartments.length ?? 0;
                        if (stagedRows === 1) edits += applyEdit(fixture, change);
                    },
                });
                expectOriginalInput(prompts, result.message);
                expect(stagedRows, result.message).toBe(1);
                expect(edits).toBe(expectedEdits);

                const rows = getCompartments(deps.db, sessionId);
                const promotedRows = rows.filter((row) => row.title === publishedTitle).length;
                expect(promotedRows, `Manual full rebuild: ${promotedRows} published rows`).toBe(
                    rejects ? 0 : 1,
                );
                expect(result.published).toBe(!rejects);
                if (rejects) expect(rows).toEqual(previous);
                expect(getMemoryCount(deps.db)).toBe(0);
                expect(getPendingOps(deps.db, sessionId)).toHaveLength(rejects ? 0 : 1);
            }));

        it("replaces only current staged input in a range rebuild", () =>
            withStore(async (fixture) => {
                const { deps } = fixture;
                const previous = seedPublishedHistory(fixture);
                let edits = 0;
                const { executor, prompts } = historianExecutor(() => {
                    edits += applyEdit(fixture, change);
                });
                const result = await executeContextRecompWithResult(
                    { ...deps, hiddenCompletionExecutor: executor },
                    { range: { start: 3, end: 6 } },
                );
                expectOriginalInput(prompts, result.message);
                expect(edits).toBe(expectedEdits);
                expect(result.published, result.message).toBe(!rejects);
                const rows = getCompartments(deps.db, sessionId);
                if (rejects) expect(rows).toEqual(previous);
                else expect(rows.map(({ title }) => title)).toEqual([publishedTitle]);
                expect(getMemoryCount(deps.db)).toBe(0);
                expect(getPendingOps(deps.db, sessionId)).toHaveLength(0);
            }));
    });

    it("publishes the kept summary when an edit affects only the discarded summary", () =>
        withStore(async ({ deps, editInline }) => {
            let edits = 0;
            const { executor, prompts } = historianExecutor(() => {
                edits += editInline(8);
            }, "split");
            startCompartmentAgent({
                ...deps,
                hiddenCompletionExecutor: executor,
                forceDrainQuota: true,
            });
            await getActiveCompartmentRun(sessionId)?.promise;
            expectOriginalInput(prompts);
            expect(edits).toBe(1);
            expect(getCompartments(deps.db, sessionId).map(({ endMessage }) => endMessage)).toEqual(
                [6],
            );
            expect(getMemoryCount(deps.db)).toBe(1);
            expect(getPendingOps(deps.db, sessionId)).toHaveLength(1);
        }));

    it("rejects a tool result edit when the active template renders its output", () =>
        withStore(async ({ deps, editToolResult }) => {
            const { executor, prompts } = historianExecutor(() => {
                editToolResult();
            });
            startCompartmentAgent({
                ...deps,
                hiddenCompletionExecutor: executor,
                forceDrainQuota: true,
                historianExpandTools: { read: "Read ${input.filePath}: ${output}" },
            });
            await getActiveCompartmentRun(sessionId)?.promise;
            expect(prompts).toHaveLength(1);
            expect(prompts[0]).toContain(originalResult);
            expect(getCompartments(deps.db, sessionId)).toHaveLength(0);
            expect(getPendingOps(deps.db, sessionId)).toHaveLength(0);
            expect(getMemoryCount(deps.db)).toBe(0);
        }));

    it.each([
        "staged summary",
        "unprocessed suffix",
    ] as const)("checks only the staged prefix when a full rebuild stops after an edit to the %s", (changed) =>
        withStore(async ({ deps, edit, editInline }) => {
            let edits = 0;
            const { executor, prompts } = historianExecutor(undefined, "prefix");
            const result = await executeContextRecompWithResult({
                ...deps,
                hiddenCompletionExecutor: executor,
                onRecompProgress: ({ passCount }) => {
                    if (passCount !== 1 || edits !== 0) return;
                    edits += changed === "staged summary" ? edit(editedText) : editInline(8);
                },
            });
            expect(prompts[0]).toContain(originalText);
            expect(prompts[1]).toContain("Messages 7-10:");
            expect(edits).toBe(1);
            const publishes = changed === "unprocessed suffix";
            expect(result.published, result.message).toBe(publishes);
            const rows = getCompartments(deps.db, sessionId);
            expect(rows.map(({ endMessage }) => endMessage)).toEqual(publishes ? [6] : []);
            expect(getPendingOps(deps.db, sessionId)).toHaveLength(publishes ? 1 : 0);
        }));

    it.each([
        "full",
        "range",
    ] as const)("checks a summary from the previous attempt when a %s rebuild resumes in the same process", (kind) =>
        withStore(async (fixture) => {
            const { deps, edit } = fixture;
            const previous = seedPublishedHistory(fixture);
            const options = kind === "range" ? { range: { start: 3, end: 6 } } : {};
            const first = historianExecutor(undefined, "prefix");
            const stopped = await executeContextRecompWithResult(
                { ...deps, hiddenCompletionExecutor: first.executor },
                options,
            );
            expect(stopped.published).toBe(false);
            const staging = getRecompStaging(deps.db, sessionId);
            expect(staging?.lastEndMessage, stopped.message).toBe(6);
            expect(edit(editedText)).toBe(1);

            const resumed = historianExecutor();
            const result = await executeContextRecompWithResult(
                { ...deps, hiddenCompletionExecutor: resumed.executor },
                options,
            );
            expect(resumed.prompts).toHaveLength(1);
            expect(resumed.prompts[0]).toContain("Messages 7-10:");
            expect(result.published, result.message).toBe(false);
            expect(result.message).toContain("Deferred");
            expect(getCompartments(deps.db, sessionId)).toEqual(previous);
            expect(getRecompStaging(deps.db, sessionId)).toBeNull();
        }));

    it("counts only the third consecutive stale input as a failure and reads current input next", () =>
        withStore(async ({ deps, edit }) => {
            let notifications = 0;
            const snapshots = [originalText, sameLengthText, editedText, originalText];
            for (const [index, text] of snapshots.slice(1).entries()) {
                const { executor, prompts } = historianExecutor(() => {
                    edit(text);
                });
                startCompartmentAgent({
                    ...deps,
                    hiddenCompletionExecutor: executor,
                    forceDrainQuota: true,
                    getNotificationParams: () => ({
                        onDelivered: () => {
                            notifications++;
                        },
                    }),
                });
                await getActiveCompartmentRun(sessionId)?.promise;
                expect(prompts).toHaveLength(1);
                expect(prompts[0]).toContain(snapshots[index]);
                expect(getCompartments(deps.db, sessionId)).toHaveLength(0);
                expect(getHistorianFailureState(deps.db, sessionId).failureCount).toBe(
                    index === 2 ? 1 : 0,
                );
                expect(notifications).toBe(index === 2 ? 1 : 0);
            }
            const { executor, prompts } = historianExecutor();
            startCompartmentAgent({
                ...deps,
                hiddenCompletionExecutor: executor,
                forceDrainQuota: true,
            });
            await getActiveCompartmentRun(sessionId)?.promise;
            expectOriginalInput(prompts);
            expect(getCompartments(deps.db, sessionId)).toHaveLength(1);
            expect(getHistorianFailureState(deps.db, sessionId).failureCount).toBe(0);
        }));
});
