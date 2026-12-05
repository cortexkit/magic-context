import { expect, spyOn, test } from "bun:test";
import {
    isHostInstructionRetentionOn,
    setHostInstructionRetentionEnabledForTests,
} from "../../features/magic-context/storage-host-instruction-retention";
import { __test as decisionLog } from "../../features/magic-context/transform-decision-log";
import {
    createDbLkgPersistence,
    loadPersistedLkgSlot,
    saveLkgSlotToDb,
} from "../../hooks/magic-context/lkg-persist";
import { readServedMarker, recordServedCapture } from "../../hooks/magic-context/lkg-served-marker";
import {
    captureSlot,
    dropSlot,
    getInMemorySlot,
    type LkgSlot,
    registerLkgPersistence,
} from "../../hooks/magic-context/lkg-slot";
import { getServedCheckCountersForTest } from "../../hooks/magic-context/served-check";
import * as models from "../../shared/models-dev-cache";
import { openTestDb } from "../../shared/test-db";
import { foldDigest } from "../fold/owner";
import * as restore from "../fold/restore";
import {
    capturedLastGoodDigest,
    drainLastGoodSaves,
    durableLastGoodDigest,
    installBusyAdmission,
    type Oc2ContextFixture,
    oc2ContextFixture,
} from "./__tests__/oc2-context.fixture";

const options = {
    area: "checkpoint-instruction-epoch",
    instructions: false,
    temporal: false,
    cacheTtl: "never",
};
const update = { notice: "instructions", instructionSources: ["core/instructions"] };

test("a completed host checkpoint retires only marked updates from its older epoch on a rebuild", async () => {
    for (const [seed, kind] of ["automatic", "manual"].entries()) {
        const f = await oc2ContextFixture(11500 + seed, options);
        try {
            f.compartment(4);
            f.setSystem("The active working language is English.");
            const older = "The instructions changed: the active working language is French.";
            const newer = "The instructions changed: the active working language is German.";
            const unmarked = "Carry over this unmarked migration notice.";
            const malformed = "This notice names no instruction source.";
            const postCut = "The instructions changed: the active working language is Spanish.";
            f.instruction(older, update);
            f.instruction(newer, {
                ...update,
                instructionSources: ["core/instructions", "api/policy"],
            });
            f.instruction(unmarked);
            f.instruction(malformed, { ...update, instructionSources: [] });
            f.user("Continue the review.", 1000);
            const before = await f.pass();
            for (const text of [older, newer, unmarked, malformed])
                expect(before.bytes).toContain(text);

            await f.nativeFold(3, 0, "", kind === "manual" ? "manual" : undefined);
            f.setSystem("The active working language is German.");
            f.instruction(postCut, update);
            f.user("Continue after the checkpoint.", 1000);
            const after = await f.pass();
            expect(after.logs).toContainEqual(
                expect.stringContaining("rewrite permission: allowed=true"),
            );
            expect(after.bytes).toContain("The active working language is German.");
            for (const text of [unmarked, malformed, postCut]) expect(after.bytes).toContain(text);
            for (const text of [older, newer]) expect(after.bytes).not.toContain(text);

            await f.restart();
            expect((await f.pass()).bytes).toBe(after.bytes);
        } finally {
            await f.cleanup();
        }
    }
}, 60000);

test("failed and running compactions do not retire marked rows even during a separate rebuild", async () => {
    const f = await oc2ContextFixture(11507, options);
    try {
        f.compartment(4);
        await f.pass();
        await f.nativeFold(3, 0, "");
        const text = "A marked project instruction after the last completed checkpoint.";
        f.instruction(text, update);
        for (const [index, status] of ["failed", "running"].entries()) {
            f.raw
                .prepare(
                    `INSERT INTO session_message(id,session_id,type,seq,time_created,data) VALUES (?, ?, 'compaction', ?, ?, ?)`,
                )
                .run(
                    `uncompleted-checkpoint-${status}`,
                    f.session,
                    f.rows.at(-1)!.seq + index + 1,
                    Date.now(),
                    JSON.stringify({ status }),
                );
        }
        f.setSystem("Independent system change while a checkpoint has not completed.");
        const pass = await f.pass();
        expect(pass.logs).toContainEqual(
            expect.stringContaining("rewrite permission: allowed=true"),
        );
        expect(pass.bytes).toContain(text);
    } finally {
        await f.cleanup();
    }
}, 60000);

test("a failed second checkpoint preserves held bytes but leaves an unmarked covered notice on a rebuild", async () => {
    const f = await oc2ContextFixture(11530, options);
    try {
        const marked = "An old marked change in the checkpoint baseline.";
        const unmarked = "An unmarked notice covered by the first checkpoint.";
        f.instruction(marked, update);
        f.instruction(unmarked);
        f.user("The user turn that the summary ends at.", 1000);
        f.compartment(f.rows.length - 1);
        f.respond();
        f.user("Continue after the summary boundary.", 1000);
        const before = await f.pass();
        expect(before.bytes).toContain(marked);
        expect(before.bytes).toContain(unmarked);
        await f.nativeFold(3, 0, "");
        const first = await f.pass();
        expect(first.bytes).toBe(before.bytes);
        await f.nativeFold(3, 0, "", undefined, undefined, "failed");
        await f.restart();
        const held = await f.pass();
        expect(held.logs).toContainEqual(
            expect.stringContaining("rewrite permission: allowed=false"),
        );
        expect(held.bytes).toBe(first.bytes);

        f.setSystem("Independent system change permits retirement after the failed checkpoint.");
        const rebuilt = await f.pass();
        expect(rebuilt.logs).toContainEqual(
            expect.stringContaining("rewrite permission: allowed=true"),
        );
        expect(rebuilt.bytes).not.toContain(marked);
        expect(rebuilt.bytes).toContain(unmarked);
    } finally {
        await f.cleanup();
    }
}, 60000);

test("the last-good request after a checkpoint keeps its instruction retirement on a busy pass", async () => {
    const f = await oc2ContextFixture(11508, options);
    const busy = installBusyAdmission();
    const limit = spyOn(models, "getSdkContextLimit").mockReturnValue(1_000_000);
    try {
        const marked = "An obsolete project notice covered by the first summary.";
        const unmarked = "An older unmarked notice covered by the first summary.";
        f.instruction(marked, update);
        f.instruction(unmarked);
        f.user("Covered boundary", 1_000);
        f.compartment(f.rows.length - 1);
        f.respond();
        f.user("Open a live tail", 1_000);
        await f.pass();
        await f.nativeFold(3, 0, "");
        f.setSystem("The checkpoint restates current project instructions.");
        const served = await f.pass();
        for (const text of [marked, unmarked]) expect(served.bytes).not.toContain(text);
        busy.state.busyNext = true;
        const replay = await f.pass();
        expect(replay.logs.some((line) => line.endsWith("lkg_replay_served"))).toBe(true);
        expect(replay.bytes).toBe(served.bytes);
    } finally {
        limit.mockRestore();
        busy.restore();
        await f.cleanup();
    }
}, 60000);

test("pre-upgrade checkpoint retirements are never resurrected", async () => {
    const f = await oc2ContextFixture(11504, options);
    try {
        const instruction = "A legacy notice the running checkpoint had already retired.";
        f.instruction(instruction);
        const instructionID = f.rows.at(-1)!.id;
        f.user("Covered boundary", 1000);
        f.compartment(f.rows.length - 1);
        f.respond();
        f.user("Continue the review.", 1000);
        await f.pass();
        await f.nativeFold(3, 0, "", "manual");
        const key = `native-fold/v3/${f.session}`;
        const record = (await f.hostStorage.get(key)) as { payload: string };
        const admission = JSON.parse(record.payload);
        admission.replay.retiredInstructionThrough = admission.replay.floor.after;
        delete admission.replay.reclaimCoveredInstructionsThrough;
        const payload = JSON.stringify(admission);
        await f.hostStorage.set(key, { payload, digest: foldDigest(payload) });
        await f.restart();
        const replay = await f.pass();
        expect(replay.bytes).not.toContain(instruction);
        await f.nativeFold(3, 0, "");
        await f.restart();
        const rendered = spyOn(restore, "restoreRow");
        try {
            expect((await f.pass()).bytes).toBe(replay.bytes);
            // The final retirements filter would also hide the row. Check that
            // checkpoint replay never renders it in the first place.
            expect(rendered.mock.calls.some(([row]) => row.id === instructionID)).toBe(false);
        } finally {
            rendered.mockRestore();
        }
    } finally {
        await f.cleanup();
    }
}, 60000);

const thinking = `STILL_SIGNED_IN_THIS_TURN ${"Weighing invalidation step by step. ".repeat(420)}`;
const boundModel = {
    ...options,
    model: "claude-opus-5-5",
    provider: "anthropic",
    limit: { context: 302_000 },
};
function addThinking(f: Oc2ContextFixture, tokens: number, { storeThinking = false } = {}) {
    f.respond(1, tokens, storeThinking ? thinking : undefined);
    const id = f.rows.at(-1)!.id;
    return () =>
        f.pass((draft) => {
            draft.messages
                .find((message) => message.id === id)
                ?.content.unshift({
                    type: "reasoning",
                    text: thinking,
                    native: { anthropic: { signature: "signed-prefix" } },
                });
        });
}

const newlyCoveredNotice = "Unmarked notice served after the checkpoint's original floor.";
const newHeadSystem = "Independent system change while publishing history.";
const restartStripLog =
    "restart: the history head differs from the saved last-good request's; stripping signed thinking";

async function serveNoticeBeforeCheckpoint(f: Oc2ContextFixture, earlierSummary: boolean) {
    if (earlierSummary) f.compartment(4);
    f.instruction(newlyCoveredNotice);
    f.user("The next summary covers this turn.", 1000);
    const boundary = f.rows.length - 1;
    f.respond();
    f.user("Keep this live tail after the summary.", 1000);
    const before = await f.pass();
    expect(before.bytes).toContain(newlyCoveredNotice);
    return boundary;
}

async function publishHistoryOverNotice(
    f: Oc2ContextFixture,
    boundary: number,
    fullRebuild: boolean,
    manual: boolean,
) {
    await f.nativeFold(3, 0, "", manual ? "manual" : undefined);
    f.compartment(boundary);
    f.respond(1, 211_000);
    if (fullRebuild) f.setSystem(newHeadSystem);
    return f.pass();
}

async function failPendingLastGoodSave(f: Oc2ContextFixture) {
    const { file } = f.db.prepare("PRAGMA database_list").get() as { file: string };
    const { timeout } = f.db.prepare("PRAGMA busy_timeout").get() as { timeout: number };
    const competing = openTestDb(file);
    try {
        // Take the writer lock after the pass returns, while its save is still queued.
        const before = f.sessionLogs().length;
        competing.exec("BEGIN IMMEDIATE");
        try {
            f.db.exec("PRAGMA busy_timeout = 0");
            await drainLastGoodSaves();
        } finally {
            competing.exec("ROLLBACK");
            f.db.exec(`PRAGMA busy_timeout = ${timeout}`);
        }
        expect(f.sessionLogs().slice(before)).toContainEqual(
            expect.stringMatching(/LKG snapshot persistence failed .*database is locked/),
        );
    } finally {
        competing.close();
    }
}

function holdLastGoodSaves() {
    const immediate = globalThis.setImmediate;
    const pending: (() => void)[] = [];
    const scheduler = spyOn(globalThis, "setImmediate").mockImplementation((callback, ...args) => {
        // The deferred save is a named function in the current code. Match it by its
        // body too, so that this helper also holds the save when the test file is run
        // against sources in which that callback has no name.
        if (
            callback.name !== "saveDeferredLastGood" &&
            !String(callback).includes("saveLkgSlotToDb(db, sessionId, capturedSlot")
        )
            return immediate(callback, ...args);
        // Isolate only the last-good writes. All other event-loop work runs as usual.
        pending.push(() => callback(...args));
        return immediate(() => {});
    });
    return { pending, restore: () => scheduler.mockRestore() };
}

async function queueSecondLastGood(f: Oc2ContextFixture, pending: (() => void)[]) {
    await serveNoticeBeforeCheckpoint(f, false);
    expect(pending).toHaveLength(1);
    pending.shift()!();
    const first = loadPersistedLkgSlot(f.db, f.session)!;
    f.respond();
    f.user("A new tail in the queued last-good request.", 1000);
    await f.pass();
    expect(pending).toHaveLength(1);
    const latest = getInMemorySlot(f.session)!;
    expect(latest.jsonPrefix).not.toBe(first.jsonPrefix);
    return { first, latest };
}

function evictLastGood(f: Oc2ContextFixture) {
    // Three 60 MiB accounting entries exceed the shared 160 MiB cache budget.
    const jsonPrefix = "x".repeat(30_000_000);
    for (let n = 0; n < 3; n++)
        expect(
            captureSlot(`eviction-${f.session}-${n}`, {
                jsonPrefix,
                inputIdSeq: [],
                inputContentDigests: [],
                lastInputMessageId: "",
                modelKey: null,
                providerKey: null,
                capturedAt: Date.now(),
            }),
        ).toBe(true);
    expect(getInMemorySlot(f.session)).toBeUndefined();
}

function failLastGoodCallback(f: Oc2ContextFixture, save: () => void) {
    const { file } = f.db.prepare("PRAGMA database_list").get() as { file: string };
    const { timeout } = f.db.prepare("PRAGMA busy_timeout").get() as { timeout: number };
    const competing = openTestDb(file);
    const logStart = f.sessionLogs().length;
    try {
        competing.exec("BEGIN IMMEDIATE");
        f.db.exec("PRAGMA busy_timeout = 0");
        save();
    } finally {
        competing.close();
        f.db.exec(`PRAGMA busy_timeout = ${timeout}`);
    }
    expect(f.sessionLogs().slice(logStart)).toContainEqual(
        expect.stringMatching(/LKG snapshot persistence failed .*database is locked/),
    );
}

async function serveHeldWithPendingSaves(
    f: Oc2ContextFixture,
    pending: ReturnType<typeof holdLastGoodSaves>["pending"],
) {
    const boundary = await serveNoticeBeforeCheckpoint(f, false);
    expect(pending).toHaveLength(1);
    pending.shift()!();
    const old = loadPersistedLkgSlot(f.db, f.session)!;
    expect(old.jsonPrefix).toBe(getInMemorySlot(f.session)?.jsonPrefix);
    await publishHistoryOverNotice(f, boundary, true, false);
    const pass = addThinking(f, 211_000, { storeThinking: true });
    const held = await pass();
    const latest = getInMemorySlot(f.session)!;
    expect(readServedMarker(f.db, f.session)).toMatchObject({
        servedCaptureId: latest.servedCaptureId,
        fullCoverage: latest.fullCoverage,
    });
    expect(held.bytes).toContain(thinking);
    expect(held.logs).toContainEqual(expect.stringContaining("held=true reason=heavy_reasoning"));
    expect(latest.jsonPrefix).not.toBe(old.jsonPrefix);
    expect(latest.capturedAt).toBeGreaterThan(old.capturedAt);
    expect(durableLastGoodDigest(f)).toBe(foldDigest(old.jsonPrefix));
    expect(pending).toHaveLength(2);
    return { old, latest: persistedCapture(latest), pass, held };
}

function persistedCapture({
    fullCoverage: _,
    servedCaptureWithheld: __,
    ...stored
}: LkgSlot): LkgSlot {
    return stored;
}

async function expectColdStripOnce(pass: ReturnType<typeof addThinking>) {
    const replay = await pass();
    expect(replay.bytes).not.toContain(thinking);
    expect(replay.bytes).toContain(newlyCoveredNotice);
    expect(replay.logs.filter((line) => line.includes(restartStripLog))).toHaveLength(1);
    const next = await pass();
    expect(next.bytes).toBe(replay.bytes);
    expect(next.logs.filter((line) => line.includes(restartStripLog))).toHaveLength(0);
}

for (const [i, earlierSummary] of [false, true].entries()) {
    for (const [j, fullRebuild] of [false, true].entries()) {
        for (const [k, route] of ["timed", "manual"].entries()) {
            const floor = earlierSummary ? "prior summary" : "start";
            const rebuild = fullRebuild ? "full fold" : "newer-history refresh";
            test(`${route} checkpoint from ${floor}: ${rebuild} keeps a newly covered notice through defer`, async () => {
                const f = await oc2ContextFixture(11520 + 4 * i + 2 * j + k, boundModel);
                try {
                    const boundary = await serveNoticeBeforeCheckpoint(f, earlierSummary);
                    const advance = await publishHistoryOverNotice(
                        f,
                        boundary,
                        fullRebuild,
                        route === "manual",
                    );
                    expect(advance.logs).toContainEqual(
                        expect.stringContaining(
                            fullRebuild
                                ? "m[0] HARD fold decision: reason=system_hash executed=true"
                                : "ride=publishedHistory",
                        ),
                    );
                    expect(advance.bytes).toContain(newlyCoveredNotice);

                    const pass = addThinking(f, 211_000);
                    const held = await pass();
                    expect(held.logs).toContainEqual(
                        expect.stringContaining("rewrite permission: allowed=false"),
                    );
                    expect(held.logs.filter((line) => line.includes("served check:"))).toEqual([]);
                    expect(held.bytes).toContain(newlyCoveredNotice);
                    expect(held.bytes).toContain(thinking);
                    expect(held.draft.system).toEqual(advance.draft.system);
                    expect(held.draft.messages.slice(0, advance.draft.messages.length)).toEqual(
                        advance.draft.messages,
                    );
                    // A cold pass checks the saved request's history head. Verify the
                    // new head has reached disk before expecting the held bytes back.
                    await drainLastGoodSaves();
                    expect(durableLastGoodDigest(f)).toBe(capturedLastGoodDigest(f));
                    await f.restart();
                    const replay = await pass();
                    expect(replay.bytes).toBe(held.bytes);
                    expect(replay.logs.filter((line) => line.includes("served check:"))).toEqual(
                        [],
                    );

                    f.user("Begin a new turn after the held request.", 1000);
                    f.setSystem("Independent system change permits retirement.");
                    const retired = await pass();
                    expect(retired.logs).toContainEqual(
                        expect.stringContaining("rewrite permission: allowed=true"),
                    );
                    expect(retired.bytes).not.toContain(newlyCoveredNotice);
                    expect(retired.bytes).not.toContain(thinking);
                    expect((await pass()).bytes).toBe(retired.bytes);
                } finally {
                    await f.cleanup();
                }
            }, 60000);
        }
    }
}

test("the deferred save writes its capture after another session evicts it", async () => {
    const f = await oc2ContextFixture(11591, boundModel);
    const saves = holdLastGoodSaves();
    try {
        const { latest } = await queueSecondLastGood(f, saves.pending);
        evictLastGood(f);
        saves.pending.shift()!();
        expect(durableLastGoodDigest(f)).toBe(foldDigest(latest.jsonPrefix));
        await f.disposeHook();
        expect(durableLastGoodDigest(f)).toBe(foldDigest(latest.jsonPrefix));
    } finally {
        saves.restore();
        await f.cleanup();
    }
}, 60000);

test("dispose saves an evicted queued capture without leaving its callback another write", async () => {
    const f = await oc2ContextFixture(11592, boundModel);
    const saves = holdLastGoodSaves();
    try {
        const { latest } = await queueSecondLastGood(f, saves.pending);
        evictLastGood(f);
        await f.disposeHook();
        expect(durableLastGoodDigest(f)).toBe(foldDigest(latest.jsonPrefix));
        const prepare = spyOn(f.db, "prepare");
        try {
            saves.pending.shift()!();
            expect(prepare.mock.calls).toEqual([]);
        } finally {
            prepare.mockRestore();
        }
    } finally {
        saves.restore();
        await f.cleanup();
    }
}, 60000);

test("a deferred callback cannot resurrect a dropped last-good request", async () => {
    const f = await oc2ContextFixture(11593, boundModel);
    const saves = holdLastGoodSaves();
    try {
        await queueSecondLastGood(f, saves.pending);
        evictLastGood(f);
        registerLkgPersistence(createDbLkgPersistence(f.db));
        dropSlot(f.session);
        expect(loadPersistedLkgSlot(f.db, f.session)).toBeUndefined();
        saves.pending.shift()!();
        expect(loadPersistedLkgSlot(f.db, f.session)).toBeUndefined();
    } finally {
        saves.restore();
        await f.cleanup();
    }
}, 60000);

for (const evicted of [false, true]) {
    test(evicted
        ? "dispose cannot resurrect a dropped last-good request after eviction"
        : "dispose cannot resurrect a dropped last-good request without prior eviction", async () => {
        const f = await oc2ContextFixture(evicted ? 11613 : 11612, boundModel);
        const saves = holdLastGoodSaves();
        try {
            await queueSecondLastGood(f, saves.pending);
            if (evicted) evictLastGood(f);
            registerLkgPersistence(createDbLkgPersistence(f.db));
            dropSlot(f.session);
            expect(durableLastGoodDigest(f)).toBeUndefined();
            await f.disposeHook();
            expect(durableLastGoodDigest(f)).toBeUndefined();
            saves.pending.shift()!();
            expect(durableLastGoodDigest(f)).toBeUndefined();
        } finally {
            saves.restore();
            await f.cleanup();
        }
    }, 60000);
}

test("finishing an older callback leaves the newer evicted capture queued for dispose", async () => {
    const f = await oc2ContextFixture(11614, boundModel);
    const saves = holdLastGoodSaves();
    try {
        await serveNoticeBeforeCheckpoint(f, false);
        expect(saves.pending).toHaveLength(1);
        f.respond();
        f.user("A second capture while the first save is still queued.", 1000);
        await f.pass();
        expect(saves.pending).toHaveLength(2);
        const latest = capturedLastGoodDigest(f);
        saves.pending.shift()!();
        expect(durableLastGoodDigest(f)).toBeUndefined();
        evictLastGood(f);
        await f.disposeHook();
        expect(durableLastGoodDigest(f)).toBe(latest);
        const prepare = spyOn(f.db, "prepare");
        try {
            saves.pending.shift()!();
            expect(prepare.mock.calls).toEqual([]);
        } finally {
            prepare.mockRestore();
        }
    } finally {
        saves.restore();
        await f.cleanup();
    }
}, 60000);

test("dispose skips an evicted capture when another writer has captured a newer request", async () => {
    const f = await oc2ContextFixture(11615, boundModel);
    const saves = holdLastGoodSaves();
    try {
        const { first, latest } = await queueSecondLastGood(f, saves.pending);
        evictLastGood(f);
        // Model another instance capturing for this session without yet making its request durable.
        expect(
            captureSlot(f.session, {
                ...latest,
                jsonPrefix: `${latest.jsonPrefix} `,
                capturedAt: latest.capturedAt + 1,
            }),
        ).toBe(true);
        const firstDigest = foldDigest(first.jsonPrefix);
        await f.disposeHook();
        expect(durableLastGoodDigest(f)).toBe(firstDigest);
        saves.pending.shift()!();
        expect(durableLastGoodDigest(f)).toBe(firstDigest);
    } finally {
        saves.restore();
        await f.cleanup();
    }
}, 60000);

for (const evicted of [false, true]) {
    test(evicted
        ? "ordering limit: a failed and evicted capture is not saved at dispose"
        : "dispose retries a failed last-good callback while its capture stays cached", async () => {
        const f = await oc2ContextFixture(evicted ? 11595 : 11594, boundModel);
        const saves = holdLastGoodSaves();
        try {
            const { first, latest } = await queueSecondLastGood(f, saves.pending);
            failLastGoodCallback(f, saves.pending.shift()!);
            expect(durableLastGoodDigest(f)).toBe(foldDigest(first.jsonPrefix));
            if (evicted) evictLastGood(f);
            await f.disposeHook();
            expect(durableLastGoodDigest(f)).toBe(
                foldDigest((evicted ? first : latest).jsonPrefix),
            );
        } finally {
            saves.restore();
            await f.cleanup();
        }
    }, 60000);
}

test("dispose neither loads nor writes a last-good capture that already landed", async () => {
    const f = await oc2ContextFixture(11596, boundModel);
    const saves = holdLastGoodSaves();
    try {
        const { latest } = await queueSecondLastGood(f, saves.pending);
        saves.pending.shift()!();
        expect(durableLastGoodDigest(f)).toBe(foldDigest(latest.jsonPrefix));
        const prepare = spyOn(f.db, "prepare");
        try {
            await f.disposeHook();
            expect(
                prepare.mock.calls
                    .map(([sql]) => sql)
                    .filter((sql) => /\blkg_slot(s|_chunks)\b/.test(sql)),
            ).toEqual([]);
        } finally {
            prepare.mockRestore();
        }
    } finally {
        saves.restore();
        await f.cleanup();
    }
}, 60000);

test("graceful dispose saves the queued last-good request before a cold replay", async () => {
    const f = await oc2ContextFixture(11531, boundModel);
    const saves = holdLastGoodSaves();
    try {
        const { latest, pass, held } = await serveHeldWithPendingSaves(f, saves.pending);
        await f.restart();
        expect(loadPersistedLkgSlot(f.db, f.session)).toEqual(latest);
        expect(saves.pending).toHaveLength(2);
        const cold = await pass();
        expect(cold.bytes).toBe(held.bytes);
        expect(cold.logs.some((line) => line.includes(restartStripLog))).toBe(false);
    } finally {
        saves.restore();
        await f.cleanup();
    }
}, 60000);

test("a superseded deferred last-good callback cannot replace the disposed request", async () => {
    const f = await oc2ContextFixture(11532, boundModel);
    const saves = holdLastGoodSaves();
    try {
        const { latest } = await serveHeldWithPendingSaves(f, saves.pending);
        await f.disposeHook();
        expect(loadPersistedLkgSlot(f.db, f.session)).toEqual(latest);
        saves.pending.shift()!();
        expect(loadPersistedLkgSlot(f.db, f.session)).toEqual(latest);
    } finally {
        saves.restore();
        await f.cleanup();
    }
}, 60000);

test("dispose gives up once with the writer held and the cold pass strips thinking once", async () => {
    const f = await oc2ContextFixture(11533, boundModel);
    const saves = holdLastGoodSaves();
    try {
        const { old, pass } = await serveHeldWithPendingSaves(f, saves.pending);
        const { file } = f.db.prepare("PRAGMA database_list").get() as { file: string };
        const { timeout } = f.db.prepare("PRAGMA busy_timeout").get() as { timeout: number };
        const competing = openTestDb(file);
        const logStart = f.sessionLogs().length;
        try {
            competing.exec("BEGIN IMMEDIATE");
            // SQLite supplies the bounded attempt. Release the lock only after dispose
            // signals completion, and then run the queued saves to check they do not retry.
            await f.disposeHook();
            expect(f.db.prepare("PRAGMA busy_timeout").get()).toEqual({ timeout });
            expect(
                f
                    .sessionLogs()
                    .slice(logStart)
                    .filter((line) => line.includes("publication given up")),
            ).toEqual([
                expect.stringMatching(
                    /Last-good dispose publication given up:.*database is locked/,
                ),
            ]);
        } finally {
            competing.close();
        }
        for (const save of saves.pending.splice(0)) save();
        expect(loadPersistedLkgSlot(f.db, f.session)).toEqual(old);
        await f.restart();
        await expectColdStripOnce(pass);
    } finally {
        saves.restore();
        await f.cleanup();
    }
}, 60000);

test("busy disposal stops after its first session and leaves the next session's save queued", async () => {
    const f = await oc2ContextFixture(11597, boundModel);
    const saves = holdLastGoodSaves();
    const sibling = `${f.session}-sibling`;
    try {
        await f.pass();
        // Give the same context hook a second session with its own messages in the host store.
        f.raw
            .prepare(
                "INSERT INTO session_v2(id,directory) SELECT ?,directory FROM session_v2 WHERE id=?",
            )
            .run(sibling, f.session);
        f.raw
            .prepare(`INSERT INTO session_message(id,session_id,type,seq,time_created,time_updated,data)
            SELECT id || '-sibling', ?, type, seq, time_created, time_updated, data
            FROM session_message WHERE session_id=?`)
            .run(sibling, f.session);
        await f.pass((draft) => {
            draft.sessionID = sibling;
            for (const message of draft.messages) if (message.id) message.id += "-sibling";
        });
        expect(saves.pending).toHaveLength(2);
        const siblingCapture = getInMemorySlot(sibling)!;
        expect(siblingCapture).toBeDefined();
        expect(readServedMarker(f.db, sibling)).toMatchObject({
            servedCaptureId: siblingCapture.servedCaptureId,
            fullCoverage: siblingCapture.fullCoverage,
        });
        expect(loadPersistedLkgSlot(f.db, f.session)).toBeUndefined();
        expect(loadPersistedLkgSlot(f.db, sibling)).toBeUndefined();

        const { file } = f.db.prepare("PRAGMA database_list").get() as { file: string };
        const { timeout } = f.db.prepare("PRAGMA busy_timeout").get() as { timeout: number };
        const competing = openTestDb(file);
        const logStart = f.sessionLogs().length;
        try {
            competing.exec("BEGIN IMMEDIATE");
            f.db.exec("PRAGMA busy_timeout = 0");
            await f.disposeHook();
            const giveUps = f
                .sessionLogs()
                .slice(logStart)
                .filter((line) => line.includes("publication given up"));
            expect(giveUps).toHaveLength(1);
            expect(giveUps[0]).toContain(`${f.session} Last-good dispose publication given up:`);
        } finally {
            competing.close();
            f.db.exec(`PRAGMA busy_timeout = ${timeout}`);
        }
        for (const save of saves.pending.splice(0)) save();
        expect(loadPersistedLkgSlot(f.db, f.session)).toBeUndefined();
        expect(loadPersistedLkgSlot(f.db, sibling)).toEqual(persistedCapture(siblingCapture));
    } finally {
        saves.restore();
        await f.cleanup();
    }
}, 60000);

test("dispose does not replace a different request already stored at a later capture time", async () => {
    const f = await oc2ContextFixture(11534, boundModel);
    const saves = holdLastGoodSaves();
    try {
        const { old, latest } = await serveHeldWithPendingSaves(f, saves.pending);
        const { file } = f.db.prepare("PRAGMA database_list").get() as { file: string };
        const sibling = openTestDb(file);
        let other: LkgSlot;
        try {
            other = {
                ...old,
                jsonPrefix: old.jsonPrefix.replace(
                    newlyCoveredNotice,
                    "The other instance's notice.",
                ),
                capturedAt: latest.capturedAt + 1,
                servedCaptureId: recordServedCapture(sibling, f.session, true),
            };
            expect(other.servedCaptureId).toBeDefined();
            expect(saveLkgSlotToDb(sibling, f.session, other)).toBe(true);
        } finally {
            sibling.close();
        }
        expect(loadPersistedLkgSlot(f.db, f.session)).toEqual(other);
        await f.disposeHook();
        for (const save of saves.pending.splice(0)) save();
        expect(loadPersistedLkgSlot(f.db, f.session)).toEqual(other);
    } finally {
        saves.restore();
        await f.cleanup();
    }
}, 60000);

test("ordering limit: a later identical save does not advance the stored time, so a cold pass can still strip thinking once", async () => {
    const f = await oc2ContextFixture(11535, boundModel);
    const saves = holdLastGoodSaves();
    try {
        const { old, latest, pass } = await serveHeldWithPendingSaves(f, saves.pending);
        // Compaction-off publishers still use timestamps alone. Exercise that
        // ordering with the two actual heads but without their served markers.
        const first = { ...latest, capturedAt: 1, servedCaptureId: undefined };
        const disposed = { ...old, capturedAt: 2, servedCaptureId: undefined };
        expect(saveLkgSlotToDb(f.db, f.session, first)).toBe(true);
        expect(saveLkgSlotToDb(f.db, f.session, { ...first, capturedAt: 3 })).toBe(true);
        expect(loadPersistedLkgSlot(f.db, f.session)).toEqual(first);
        expect(saveLkgSlotToDb(f.db, f.session, disposed, undefined, { onlyIfNewer: true })).toBe(
            true,
        );
        expect(loadPersistedLkgSlot(f.db, f.session)).toEqual(disposed);
        await f.restartAfterKill();
        await expectColdStripOnce(pass);
    } finally {
        saves.restore();
        await f.cleanup();
    }
}, 60000);

test("a kill before the new head's last-good request was saved drops the kept thinking once", async () => {
    const f = await oc2ContextFixture(11509, boundModel);
    try {
        const boundary = await serveNoticeBeforeCheckpoint(f, false);
        await drainLastGoodSaves();
        const oldDigest = capturedLastGoodDigest(f);
        expect(durableLastGoodDigest(f)).toBe(oldDigest);

        const advance = await publishHistoryOverNotice(f, boundary, true, false);
        await failPendingLastGoodSave(f);
        expect(advance.logs).toContainEqual(
            expect.stringContaining("m[0] HARD fold decision: reason=system_hash executed=true"),
        );

        const pass = addThinking(f, 211_000, { storeThinking: true });
        const held = await pass();
        await failPendingLastGoodSave(f);
        expect(held.logs).toContainEqual(
            expect.stringContaining("rewrite permission: allowed=false"),
        );
        expect(held.bytes).toContain(thinking);
        expect(durableLastGoodDigest(f)).toBe(oldDigest);
        expect(capturedLastGoodDigest(f)).not.toBe(oldDigest);

        const rawRows = () =>
            f.raw
                .prepare("SELECT * FROM session_message WHERE session_id = ? ORDER BY seq")
                .all(f.session);
        const compartments = () =>
            f.db
                .prepare("SELECT * FROM compartments WHERE session_id = ? ORDER BY sequence")
                .all(f.session);
        const hostRowsBefore = rawRows();
        expect(JSON.stringify(hostRowsBefore)).toContain(thinking);
        const compartmentsBefore = compartments();
        expect(compartmentsBefore).toHaveLength(1);

        // The saved request on disk still describes the old history head, so
        // after a restart nothing proves the provider ever saw the new one.
        // The model's thinking block carries a provider signature over the
        // bytes before it; resending it behind a head the provider may not
        // have seen risks a rejected request, so the cold pass removes it
        // (the request is still sent, only without that block). This test
        // pins that behaviour when there was no orderly dispose.
        await f.restartAfterKill();
        const replay = await pass();
        const messagesWithoutThinking = held.draft.messages.map((message) => ({
            ...message,
            content: message.content.filter(
                (part) => part.type !== "reasoning" || part.text !== thinking,
            ),
        }));
        expect(replay.bytes).toBe(
            JSON.stringify({ system: held.draft.system, messages: messagesWithoutThinking }),
        );
        expect(replay.bytes).toContain(newlyCoveredNotice);
        expect(replay.bytes).toContain(newHeadSystem);
        expect(replay.logs).toContainEqual(
            expect.stringContaining(
                "restart: the history head differs from the saved last-good request's; stripping signed thinking",
            ),
        );
        expect(rawRows()).toEqual(hostRowsBefore);
        expect(compartments()).toEqual(compartmentsBefore);

        // Decisions are logged against the reply to each served request.
        f.respond(1, 211_000);
        const replayReply = f.rows.at(-1)!.id;
        const steady = await pass();
        expect(steady.draft.system).toEqual(replay.draft.system);
        expect(steady.draft.messages.slice(0, replay.draft.messages.length)).toEqual(
            replay.draft.messages,
        );
        expect(steady.bytes).not.toContain(thinking);
        f.respond(1, 211_000);
        const steadyReply = f.rows.at(-1)!.id;
        await pass();
        await decisionLog.waitForWrites(f.session);
        const decisions = f.db
            .prepare(
                `SELECT message_id, materialize_reason FROM transform_decisions
             WHERE session_id = ? AND message_id IN (?, ?)`,
            )
            .all(f.session, replayReply, steadyReply);
        expect(decisions).toEqual([
            {
                message_id: replayReply,
                materialize_reason: expect.stringMatching(
                    /^lkg_frozen_release:lkg_restart_head_changed(?:;|$)/,
                ),
            },
        ]);
        expect(getServedCheckCountersForTest(f.session)).toMatchObject({ commits: 3, refused: 0 });
    } finally {
        await f.cleanup();
    }
}, 60000);

test("an unchanged checkpoint preserves the legacy wire before the first upgraded rebuild", async () => {
    const f = await oc2ContextFixture(11528, boundModel);
    try {
        const notice = "Unmarked notice below the legacy summary boundary.";
        f.instruction(notice);
        f.user("The published summary covers this turn.", 1000);
        f.compartment(f.rows.length - 1);
        f.respond();
        f.user("Keep this live tail after the summary.", 1000);
        setHostInstructionRetentionEnabledForTests(false);
        await f.pass();
        const pass = addThinking(f, 211_000);
        const before = await pass();
        // The visible summary boundary made the earlier trim extract the
        // notice before the delivery trim could retain it.
        expect(before.bytes).not.toContain(notice);
        expect(before.bytes).toContain(thinking);
        setHostInstructionRetentionEnabledForTests(true);
        await f.restart();
        const upgraded = await pass();
        expect(upgraded.bytes).toBe(before.bytes);
        expect(upgraded.logs).toContainEqual(
            expect.stringContaining("rewrite permission: allowed=false"),
        );
        expect(isHostInstructionRetentionOn(f.db, f.session)).toBe(false);

        await f.nativeFold(3, 0, "");
        const held = await pass();
        expect(held.logs).toContainEqual(
            expect.stringContaining("rewrite permission: allowed=false"),
        );
        expect(held.bytes).toBe(before.bytes);
        expect(held.logs.filter((line) => line.includes("served check:"))).toEqual([]);
    } finally {
        setHostInstructionRetentionEnabledForTests(true);
        await f.cleanup();
    }
}, 60000);

test("a force-band rebuild that only retires a live instruction row strips thinking with an unchanged history head", async () => {
    const f = await oc2ContextFixture(11529, boundModel);
    try {
        const notice = "A marked checkpoint update before kept signed thinking.";
        f.compartment(4);
        f.instruction(notice, update);
        f.user("Keep the history head frozen.", 1000);
        const before = await f.pass();
        expect(before.bytes).toContain(notice);
        await f.nativeFold(3, 0, "");
        expect((await f.pass()).bytes).toBe(before.bytes);

        const pass = addThinking(f, 260_000);
        const rebuild = await pass();
        expect(rebuild.logs).toContainEqual(expect.stringContaining("ride=force"));
        expect(rebuild.draft.messages.slice(0, 2)).toEqual(before.draft.messages.slice(0, 2));
        expect(rebuild.bytes).not.toContain(notice);
        expect(rebuild.bytes).not.toContain(thinking);
    } finally {
        await f.cleanup();
    }
}, 60000);

for (const changedSystem of [false, true]) {
    test(`a ${changedSystem ? "changed" : "stable"} checkpoint system prompt retires covered rows with signed thinking on just one rebuild`, async () => {
        const f = await oc2ContextFixture(changedSystem ? 11506 : 11505, {
            ...options,
            model: "claude-opus-5-5",
            provider: "anthropic",
            limit: { context: 302_000 },
        });
        try {
            const marked = "An earlier project instruction update.";
            const unmarked = "An older unmarked instruction notice.";
            f.instruction(marked, update);
            f.instruction(unmarked);
            f.user("First summary boundary", 1_000);
            f.compartment(f.rows.length - 1);
            f.respond();
            f.user("Second summary boundary", 1_000);
            const boundary = f.rows.length - 1;
            f.respond();
            f.user("Latest thinking turn", 1_000);
            await f.pass();
            f.respond(1, 211_000);
            const signedID = f.rows.at(-1)!.id;
            const thinking = `STILL_SIGNED_IN_THIS_TURN ${"Weighing invalidation step by step. ".repeat(420)}`;
            const pass = () =>
                f.pass((draft) => {
                    draft.messages
                        .find((message) => message.id === signedID)
                        ?.content.unshift({
                            type: "reasoning",
                            text: thinking,
                            native: { anthropic: { signature: "signed-prefix" } },
                        });
                });
            const served = await pass();
            expect(served.bytes).toContain(thinking);
            expect(served.logs).toContainEqual(
                expect.stringContaining("held=true reason=heavy_reasoning"),
            );
            f.compartment(boundary);
            await f.nativeFold(3, 3, "");
            if (changedSystem) {
                f.setSystem("The checkpoint restates current project instructions.");
            } else {
                const held = await pass();
                expect(held.bytes).toBe(served.bytes);
                expect(held.logs).toContainEqual(
                    expect.stringContaining("rewrite permission: allowed=false"),
                );
            }
            f.user("Begin the next user turn.", 1_000);
            const rebuild = await pass();
            expect(rebuild.logs).toContainEqual(
                expect.stringContaining("rewrite permission: allowed=true"),
            );
            expect(rebuild.bytes).toContain("Review history 1");
            for (const text of [marked, unmarked, thinking])
                expect(rebuild.bytes).not.toContain(text);
            const steady = await pass();
            expect(steady.logs).toContainEqual(
                expect.stringContaining("rewrite permission: allowed=false"),
            );
            expect(steady.bytes).toBe(rebuild.bytes);
        } finally {
            await f.cleanup();
        }
    }, 60000);
}

test("covered instruction rows wait for a rebuild after an unchanged checkpoint", async () => {
    for (const [seed, kind] of ["automatic", "manual"].entries()) {
        const f = await oc2ContextFixture(11502 + seed, options);
        try {
            const marked = "An earlier instruction update canceled out in the current baseline.";
            const unmarked = "An earlier unmarked notice already covered by history.";
            f.instruction(marked, update);
            f.instruction(unmarked);
            f.user("Covered boundary", 1000);
            f.compartment(f.rows.length - 1);
            f.respond();
            f.user("Continue the review.", 1000);
            const before = await f.pass();
            for (const text of [marked, unmarked]) expect(before.bytes).toContain(text);

            await f.nativeFold(3, 0, "", kind === "manual" ? "manual" : undefined);
            await f.restart();
            const held = await f.pass();
            f.setSystem("The independently edited system prompt.");
            const rebuild = await f.pass();
            await f.restart();
            const replay = await f.pass();

            const rewrites = [before, held, rebuild, replay].map(({ logs }) =>
                logs.some((line) => line.includes("rewrite permission: allowed=true")),
            );
            const requests = [before, held, rebuild, replay];
            const byteChanges = requests.map(
                (request, index) => request.bytes !== requests[index - 1]?.bytes,
            );
            console.log(
                `checkpoint ${kind}: priced passes=${rewrites.filter(Boolean).length}, changed wire prefixes=${byteChanges.filter(Boolean).length}`,
                { rewrites, byteChanges },
            );
            expect(rewrites).toEqual([true, false, true, false]);
            expect(held.bytes).toBe(before.bytes);
            expect(byteChanges).toEqual([true, false, true, false]);
            for (const text of [marked, unmarked]) expect(rebuild.bytes).not.toContain(text);
            expect(replay.bytes).toBe(rebuild.bytes);
        } finally {
            await f.cleanup();
        }
    }
}, 60000);
