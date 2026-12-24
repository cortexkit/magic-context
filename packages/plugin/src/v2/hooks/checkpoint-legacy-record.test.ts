import { expect, spyOn, test } from "bun:test";
import { clearSession } from "../../features/magic-context/storage-meta-session";
import { clearPersistedLkgSlot } from "../../hooks/magic-context/lkg-persist";
import { openTestDb } from "../../shared/test-db";
import * as supersession from "../fold/instruction-supersession";
import { instructionsLeftOut } from "../fold/instruction-supersession";
import { bindNativeRowID } from "../fold/native-replay";
import { foldDigest } from "../fold/owner";
import {
    admittedReplay,
    type Fixture,
    hiddenConversationRows,
    legacyCheckpoint,
    legacyValidators,
    oldRelease,
    oldReleasePass,
    type Pass,
    permitted,
    publishHistory,
    realOldRelease,
    recordedLeftOut,
    replayRecordKeys,
    rewriteAdmission,
    servedChecks,
    settle,
    writeLegacyRecords,
} from "./__tests__/legacy-record.fixture";
import {
    capturedLastGoodDigest,
    drainLastGoodSaves,
    durableLastGoodDigest,
    installBusyAdmission,
    installTransientFailure,
    instructionTexts,
    oc2ContextFixture,
} from "./__tests__/oc2-context.fixture";
import type { V2Message } from "./types";

// A checkpoint record written by 0.49.95 or 0.49.96 does not carry the
// covered-row coordinate. These tests rebuild such records by hand from a
// record this code wrote, then check what the first passes of this code do
// with them and what the next checkpoint this code completes does.

const options = {
    area: "checkpoint-legacy-record",
    instructions: false,
    temporal: false,
    cacheTtl: "never",
};
const thinking = `STILL_SIGNED_IN_THIS_TURN ${"Weighing invalidation step by step. ".repeat(420)}`;
const boundModel = {
    ...options,
    model: "claude-opus-5-5",
    provider: "anthropic",
    limit: { context: 302_000 },
};

function addThinking(f: Fixture, tokens: number) {
    f.respond(1, tokens);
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

/**
 * The next checkpoint this code completes after an old record changes nothing
 * on the requests without rebuild permission that follow it, also after a
 * restart: none of `hidden` comes back. The rows leave the request on the next
 * pass with permission for another reason (here an independent change of the
 * host's system prompt), and requests after that are byte-identical again.
 */
async function nextCheckpointKeepsRequest(
    f: Fixture,
    hidden: string[],
    restartAfterCheckpoint: boolean,
    pass: () => Promise<Pass> = () => f.pass(),
) {
    const before = await pass();
    for (const notice of hidden) expect(before.bytes).not.toContain(notice);
    await f.nativeFold(3, 0, "");
    if (restartAfterCheckpoint) await f.restart();
    const held = await pass();
    permitted(held, false);
    expect(held.bytes).toBe(before.bytes);
    expect(servedChecks(held)).toEqual([]);
    await f.restart();
    const replay = await pass();
    permitted(replay, false);
    expect(replay.bytes).toBe(before.bytes);
    expect(servedChecks(replay)).toEqual([]);

    f.setSystem("An independent change of the host's system prompt.");
    const rebuild = await pass();
    permitted(rebuild, true);
    for (const notice of hidden) expect(rebuild.bytes).not.toContain(notice);
    const steady = await pass();
    permitted(steady, false);
    expect(steady.bytes).toBe(rebuild.bytes);
    expect(servedChecks(steady)).toEqual([]);
    return { before, held, rebuild };
}

test("an old-release checkpoint whose next request already dropped the notice stays byte-identical", async () => {
    const f = await oc2ContextFixture(11531, options);
    try {
        const notice = "A covered unmarked notice before an old-release checkpoint.";
        await legacyCheckpoint(f, [notice]);
        const floor = (await admittedReplay(f)).floor.after;
        await f.restart();
        // The old release served one request after its checkpoint. Without the
        // coordinate this pass reads the record the same way that release did,
        // so its request omits the covered notice as the old release's did.
        const settled = await f.pass();
        expect(settled.bytes).not.toContain(notice);
        // The sent request is recorded: every system row through the old
        // floor stays out, whatever later happens to the record.
        expect(recordedLeftOut(f)).toEqual({ through: floor, ids: [] });

        await f.restart();
        const upgraded = await f.pass();
        permitted(upgraded, false);
        expect(upgraded.bytes).toBe(settled.bytes);
        expect(upgraded.bytes).not.toContain(notice);
        expect(servedChecks(upgraded)).toEqual([]);
    } finally {
        await f.cleanup();
    }
}, 60000);

test("an old-release checkpoint with the notice still in flight drops it once on the first updated pass", async () => {
    const f = await oc2ContextFixture(11532, options);
    try {
        const notice = "A covered unmarked notice before an old-release checkpoint.";
        const before = await legacyCheckpoint(f, [notice]);
        const floor = (await admittedReplay(f)).floor.after;
        await f.restart();
        // Known one-time limit of records written before the coordinate
        // existed: the old record cannot say which covered rows the last
        // request still carried, so the summary-covered notice leaves on this
        // pass without rebuild permission. The old release drops it on the
        // same pass, so updating is no worse than staying for this request.
        const upgraded = await f.attempt();
        expect(upgraded.error).toBeUndefined();
        expect(upgraded.logs).toContainEqual(
            expect.stringContaining("rewrite permission: allowed=false"),
        );
        const upgradedBytes = JSON.stringify({
            system: upgraded.draft.system,
            messages: upgraded.draft.messages,
        });
        expect(upgradedBytes).not.toContain(notice);
        expect(upgradedBytes).not.toBe(before.bytes);
        expect(recordedLeftOut(f)).toEqual({ through: floor, ids: [] });
    } finally {
        await f.cleanup();
    }
}, 60000);

for (const [i, settled] of [false, true].entries()) {
    for (const [j, newHistory] of [false, true].entries()) {
        for (const [k, restart] of [false, true].entries()) {
            const form = settled ? "settled" : "in flight";
            const history = newHistory ? "with" : "without";
            const restarted = restart ? ", restarted after it" : "";
            test(`old-release checkpoint ${form}, ${history} new history: the next checkpoint changes nothing without permission and nothing it hid returns${restarted}`, async () => {
                const f = await oc2ContextFixture(11540 + 4 * i + 2 * j + k, options);
                try {
                    const notice = "A covered unmarked notice before an old-release checkpoint.";
                    await legacyCheckpoint(f, [notice]);
                    await f.restart();
                    const first = await f.pass();
                    expect(first.bytes).not.toContain(notice);
                    if (settled) {
                        await f.restart();
                        expect((await f.pass()).bytes).toBe(first.bytes);
                    }
                    if (newHistory) publishHistory(f);
                    await f.pass();
                    await nextCheckpointKeepsRequest(f, [notice], restart);
                } finally {
                    await f.cleanup();
                }
            }, 60000);
        }
    }
}

test("a summary published over an old-release record before any new checkpoint brings nothing back", async () => {
    const f = await oc2ContextFixture(11556, options);
    try {
        const notice = "A covered unmarked notice before an old-release checkpoint.";
        await legacyCheckpoint(f, [notice]);
        await f.restart();
        await f.pass();
        publishHistory(f);
        const refresh = await f.pass();
        expect(refresh.bytes).not.toContain(notice);
        for (const restart of [false, true]) {
            if (restart) await f.restart();
            const next = await f.pass();
            permitted(next, false);
            expect(next.bytes).toBe(refresh.bytes);
            expect(servedChecks(next)).toEqual([]);
        }
    } finally {
        await f.cleanup();
    }
}, 60000);

test("none of 98 rows an old-release checkpoint hid returns after the next checkpoint", async () => {
    const f = await oc2ContextFixture(11550, options);
    try {
        const notices = Array.from(
            { length: 98 },
            (_, index) => `Copy ${index + 1} of the project instructions the old checkpoint hid.`,
        );
        await legacyCheckpoint(f, notices);
        await f.restart();
        const first = await f.pass();
        for (const notice of notices) expect(first.bytes).not.toContain(notice);
        await nextCheckpointKeepsRequest(f, notices, false);
    } finally {
        await f.cleanup();
    }
}, 60000);

for (const olderFinishesFirst of [true, false]) {
    test(`overlapping fixture cleanup restores only after ${olderFinishesFirst ? "the newer test" : "the timed-out test"} finishes`, async () => {
        const originalPath = process.env.OPENCODE_DB;
        const originalClock = Date.now;
        const older = await oc2ContextFixture(11590, options);
        const olderPath = process.env.OPENCODE_DB;
        const resume = Promise.withResolvers<void>();
        const lateBody = (async () => {
            try {
                await resume.promise;
            } finally {
                await older.cleanup();
            }
        })();
        let newer: Fixture | undefined;
        try {
            // Bun can start the next test while the timed-out body is still
            // suspended. Reproduce that ordering without timing out this test.
            newer = await oc2ContextFixture(11591, options);
            const newerPath = process.env.OPENCODE_DB;
            const newerClock = Date.now();
            expect(newerPath).not.toBe(olderPath);
            const before = await newer.pass();
            if (olderFinishesFirst) {
                resume.resolve();
                await lateBody;
                expect(newer.db.prepare("SELECT 1 AS ok").get()).toEqual({ ok: 1 });
                expect(process.env.OPENCODE_DB).toBe(newerPath);
                expect(Date.now()).toBe(newerClock);
                expect((await newer.pass()).bytes).toBe(before.bytes);
            } else {
                await newer.cleanup();
                expect(older.db.prepare("SELECT 1 AS ok").get()).toEqual({ ok: 1 });
            }
        } finally {
            resume.resolve();
            await lateBody;
            await newer?.cleanup();
        }
        expect(process.env.OPENCODE_DB).toBe(originalPath);
        expect(Date.now).toBe(originalClock);
        expect(() => older.db.prepare("SELECT 1").get()).toThrow("Cannot use a closed database");
    }, 60000);
}

test("a notice the old release kept sending stays through the next checkpoint and its permitted rebuild", async () => {
    const f = await oc2ContextFixture(11551, options);
    try {
        const notice = "A covered unmarked notice before an old-release checkpoint.";
        const served =
            "An unmarked notice after the summary boundary the old release kept sending.";
        await legacyCheckpoint(f, [notice], served);
        await f.restart();
        const first = await f.pass();
        expect(first.bytes).not.toContain(notice);
        expect(first.bytes).toContain(served);
        const { held, rebuild } = await nextCheckpointKeepsRequest(f, [notice], false);
        expect(held.bytes).toContain(served);
        expect(rebuild.bytes).toContain(served);
    } finally {
        await f.cleanup();
    }
}, 60000);

test("kept signed thinking stays through the next checkpoint after an old-release record", async () => {
    const f = await oc2ContextFixture(11552, boundModel);
    try {
        const notice = "A covered unmarked notice before an old-release checkpoint.";
        await legacyCheckpoint(f, [notice]);
        await f.restart();
        await f.pass();
        const pass = () => f.pass();
        // Stored signed, so that the row comes back whole from behind the checkpoint.
        f.respondStored({
            content: [
                { type: "reasoning", text: thinking, native: { signature: "signed-prefix" } },
                { type: "text", text: "The answer behind the thinking." },
            ],
            model: { providerID: boundModel.provider, id: boundModel.model },
            finish: "stop",
            tokens: { input: 211_000, output: 50, reasoning: 0, cache: { read: 0, write: 0 } },
        });
        const before = await pass();
        expect(before.bytes).toContain(thinking);
        expect(before.bytes).not.toContain(notice);
        await f.nativeFold(3, 0, "");
        for (const restart of [false, true]) {
            if (restart) await f.restart();
            const held = await pass();
            permitted(held, false);
            expect(held.bytes).toBe(before.bytes);
            expect(servedChecks(held)).toEqual([]);
        }
        // A later permitted pass, after the turn, still leaves the notice out.
        f.respond();
        f.user("The next turn after the checkpoint.", 1000);
        f.setSystem("An independent change of the host's system prompt.");
        const rebuild = await pass();
        permitted(rebuild, true);
        expect(rebuild.bytes).not.toContain(notice);
        const steady = await pass();
        permitted(steady, false);
        expect(steady.bytes).toBe(rebuild.bytes);
    } finally {
        await f.cleanup();
    }
}, 60000);

test("a busy store or a failing transform after the next checkpoint over an old-release record brings nothing back", async () => {
    for (const [seed, failure] of ["busy", "transform"].entries()) {
        const f = await oc2ContextFixture(11553 + 10 * seed, options);
        const busy = installBusyAdmission();
        const transient = installTransientFailure();
        try {
            const notice = "A covered unmarked notice before an old-release checkpoint.";
            await legacyCheckpoint(f, [notice]);
            await f.restart();
            await f.pass();
            const before = await f.pass();
            await f.nativeFold(3, 0, "");
            if (failure === "busy") busy.state.exhaustNext = true;
            else transient.state.failNext = true;
            const refused = await f.attempt();
            expect(refused.error).toBeDefined();

            const next = await f.pass();
            permitted(next, false);
            expect(next.bytes).toBe(before.bytes);
            expect(next.bytes).not.toContain(notice);
            expect(servedChecks(next)).toEqual([]);
        } finally {
            transient.restore();
            busy.restore();
            await f.cleanup();
        }
    }
}, 60000);

test("an old record served through the managed-history fallback keeps what it sent through the next checkpoint until a permitted pass", async () => {
    const f = await oc2ContextFixture(11554, options);
    try {
        const notice = "A covered unmarked notice before an old-release checkpoint.";
        const served = "An unmarked notice after the summary boundary that no summary covers.";
        await legacyCheckpoint(f, [notice], served);
        // A record whose proof no longer matches the checkpoint is not
        // replayed natively; the pass rebuilds its input from managed history,
        // which sends the summary-covered notice, as the old release did.
        await rewriteAdmission(f, (value) => {
            value.proof.summaryDigest = foldDigest("a different checkpoint summary");
        });
        await f.restart();
        const fallback = await f.pass();
        expect(fallback.logs).toContainEqual(
            expect.stringContaining("replay refused: invalid checkpoint floor or provenance"),
        );
        expect(fallback.bytes).toContain(served);
        expect(fallback.bytes).toContain(notice);
        // Recorded: nothing below the floor was left out.
        expect(recordedLeftOut(f)).toEqual({ through: -1, ids: [] });

        const before = await f.pass();
        expect(before.bytes).toBe(fallback.bytes);
        await f.nativeFold(3, 0, "");
        for (const restart of [false, true]) {
            if (restart) await f.restart();
            const held = await f.pass();
            permitted(held, false);
            expect(held.bytes).toBe(before.bytes);
            expect(servedChecks(held)).toEqual([]);
        }
        f.setSystem("An independent change of the host's system prompt.");
        const rebuild = await f.pass();
        permitted(rebuild, true);
        expect(rebuild.bytes).not.toContain(notice);
        expect(rebuild.bytes).toContain(served);
        const steady = await f.pass();
        permitted(steady, false);
        expect(steady.bytes).toBe(rebuild.bytes);
    } finally {
        await f.cleanup();
    }
}, 60000);
/**
 * With nothing recorded yet, the first request of this release sends what the
 * old release's own next request would have sent. After its own failed
 * checkpoint the old release rebuilt its request from managed history, which
 * carries the covered notice; the request it saved shows that.
 */
for (const [seed, kept] of [false, true].entries()) {
    // Only the old release's own code shows what its fallback sends after its
    // failed checkpoint; this code standing in for it leaves the notice out.
    test.skipIf(!realOldRelease)(
        `after an old release's own request over its failed checkpoint, the first request of this release is the same${kept ? ", kept signed thinking included" : ""}`,
        async () => {
            const f = await oc2ContextFixture(11568 + seed, kept ? boundModel : options);
            const old = oldRelease(f);
            try {
                const notice = "A covered unmarked notice before an old-release checkpoint.";
                await legacyCheckpoint(f, [notice]);
                await f.restart();
                await oldReleasePass(f);
                await old.install();
                let oldServed: Pass;
                let pass = () => f.pass();
                try {
                    await f.restart();
                    await f.nativeFold(3, 0, "", undefined, undefined, "failed");
                    await writeLegacyRecords(f);
                    if (kept) pass = addThinking(f, 211_000);
                    oldServed = await pass();
                    await settle();
                } finally {
                    await old.restore();
                }
                expect(oldServed.bytes).toContain(notice);
                if (kept) expect(oldServed.bytes).toContain(thinking);

                await f.restart();
                const upgraded = await pass();
                permitted(upgraded, false);
                expect(upgraded.bytes).toBe(oldServed.bytes);
                expect(recordedLeftOut(f)).toEqual({ through: -1, ids: [] });
                const next = await pass();
                permitted(next, false);
                expect(next.bytes).toBe(upgraded.bytes);
                expect(servedChecks(next)).toEqual([]);
            } finally {
                await old.restore();
                await f.cleanup();
            }
        },
        60000,
    );
}

/**
 * The corner the old release's rule cannot see: its last request was served
 * natively, then its checkpoint failed before it sent another. Its next
 * request would have come from managed history; with the request it saved,
 * this release keeps the last request's rows instead. Without that saved
 * request it follows the old release's rule, and the covered notice comes
 * back once, as it would have on the old release's next request, also in
 * front of kept signed thinking.
 */
for (const [seed, [saved, kept]] of [
    [true, false],
    [false, false],
    [false, true],
].entries()) {
    // Only the old release's own code leaves the state in which its next
    // request comes from managed history with the covered notice.
    test.skipIf(!realOldRelease)(
        `an old release's failed checkpoint after a natively served request: ${saved ? "its saved request keeps the notice out" : `without a saved request the notice comes back once${kept ? " in front of kept signed thinking" : ""}`}`,
        async () => {
            const f = await oc2ContextFixture(11574 + seed, kept ? boundModel : options);
            const old = oldRelease(f);
            try {
                const notice = "A covered unmarked notice before an old-release checkpoint.";
                await legacyCheckpoint(f, [notice]);
                const floor = (await admittedReplay(f)).floor.after;
                await f.restart();
                const pass = kept ? addThinking(f, 211_000) : () => f.pass();
                const oldServed = await oldReleasePass(f, pass);
                expect(oldServed.bytes).not.toContain(notice);
                if (kept) expect(oldServed.bytes).toContain(thinking);
                await old.install();
                try {
                    await f.restart();
                    await f.nativeFold(3, 0, "", undefined, undefined, "failed");
                    await writeLegacyRecords(f);
                } finally {
                    await old.restore();
                }
                if (!saved) clearPersistedLkgSlot(f.db, f.session);
                await f.restart();
                const upgraded = await pass();
                permitted(upgraded, false);
                if (kept) expect(upgraded.bytes).toContain(thinking);
                if (saved) {
                    expect(upgraded.bytes).toBe(oldServed.bytes);
                    expect(recordedLeftOut(f)).toEqual({ through: floor, ids: [] });
                } else {
                    expect(upgraded.bytes).toContain(notice);
                    expect(recordedLeftOut(f)).toEqual({ through: -1, ids: [] });
                }
                const next = await pass();
                permitted(next, false);
                expect(next.bytes).toBe(upgraded.bytes);
            } finally {
                await old.restore();
                await f.cleanup();
            }
        },
        60000,
    );
}

/**
 * An old record lost before this release sent a request leaves nothing that
 * says what it left out: the request is rebuilt from managed history, which
 * carries the covered notice, as the old release's own fallback does.
 */
test("an old record lost before this release sent a request: the covered notice comes back once", async () => {
    const f = await oc2ContextFixture(11571, options);
    try {
        const notice = "A covered unmarked notice before an old-release checkpoint.";
        await legacyCheckpoint(f, [notice]);
        await f.restart();
        const oldServed = await oldReleasePass(f);
        expect(oldServed.bytes).not.toContain(notice);
        for (const key of replayRecordKeys(f.session)) await f.hostStorage.set(key, null);
        await f.restart();
        const upgraded = await f.pass();
        permitted(upgraded, false);
        expect(upgraded.bytes).toContain(notice);
        expect(recordedLeftOut(f)).toBeUndefined();
        const next = await f.pass();
        expect(next.bytes).toBe(upgraded.bytes);
    } finally {
        await f.cleanup();
    }
}, 60000);

/**
 * A summary published over an old record makes the first pass replace that
 * record with one that carries the coordinate, which would put the hidden rows
 * back; while what the old record left out cannot be recorded, the record is
 * kept as it is.
 */
test("an old record is not refreshed while what it left out cannot be recorded", async () => {
    const f = await oc2ContextFixture(11572, options);
    try {
        const notice = "A covered unmarked notice before an old-release checkpoint.";
        await legacyCheckpoint(f, [notice]);
        await f.restart();
        publishHistory(f);
        // The first updated pass may rewrite the prefix, so it serves the new
        // summary and capture would refresh the record over the higher floor.
        f.setSystem("An independent change of the host's system prompt.");
        const spy = spyOn(supersession, "recordInstructionsLeftOut").mockReturnValue(false);
        let first: Pass;
        try {
            first = await f.pass();
        } finally {
            spy.mockRestore();
        }
        permitted(first, true);
        expect(first.bytes).not.toContain(notice);
        expect(recordedLeftOut(f)).toBeUndefined();
        expect((await admittedReplay(f)).reclaimCoveredInstructionsThrough).toBeUndefined();
        const next = await f.pass();
        permitted(next, false);
        expect(next.bytes).toBe(first.bytes);
        expect(servedChecks(next)).toEqual([]);
    } finally {
        await f.cleanup();
    }
}, 60000);

test("a refused first pass records nothing, and the next sent pass records what it left out", async () => {
    const f = await oc2ContextFixture(11573, options);
    const transient = installTransientFailure();
    try {
        const notice = "A covered unmarked notice before an old-release checkpoint.";
        await legacyCheckpoint(f, [notice]);
        const floor = (await admittedReplay(f)).floor.after;
        await f.restart();
        transient.state.failNext = true;
        const refused = await f.attempt();
        expect(refused.error).toBeDefined();
        expect(recordedLeftOut(f)).toBeUndefined();
        const sent = await f.pass();
        expect(sent.bytes).not.toContain(notice);
        expect(recordedLeftOut(f)).toEqual({ through: floor, ids: [] });
    } finally {
        transient.restore();
        await f.cleanup();
    }
}, 60000);

test("a refused pass cannot leave a value for a later request with no old record", async () => {
    const f = await oc2ContextFixture(11581, options);
    const transient = installTransientFailure();
    try {
        await legacyCheckpoint(f, ["A covered notice from an older checkpoint."]);
        await f.restart();
        transient.state.failNext = true;
        const refused = await f.attempt();
        expect(refused.error).toBeDefined();
        expect(recordedLeftOut(f)).toBeUndefined();

        for (const key of replayRecordKeys(f.session)) await f.hostStorage.set(key, null);
        const sent = await f.pass();
        expect(sent.bytes).toContain("A covered notice from an older checkpoint.");
        expect(recordedLeftOut(f)).toBeUndefined();
    } finally {
        transient.restore();
        await f.cleanup();
    }
}, 60000);

test("a second writer merges a stale floor and new IDs into the recorded value", async () => {
    const f = await oc2ContextFixture(11582, options);
    try {
        await f.pass();
        const { file } = f.db.prepare("PRAGMA database_list").get() as { file: string };
        const secondConnection = openTestDb(file);
        const first = { through: 26, ids: ["row-from-first-writer"] };
        const second = { through: 12, ids: ["row-from-second-writer"] };
        try {
            expect(instructionsLeftOut(secondConnection, f.session)).toBeUndefined();
            expect(supersession.recordInstructionsLeftOut(f.db, f.session, first)).toBe(true);
            expect(
                supersession.recordInstructionsLeftOut(secondConnection, f.session, second),
            ).toBe(true);
            expect(recordedLeftOut(f)).toEqual({ through: 26, ids: [...first.ids, ...second.ids] });
        } finally {
            secondConnection.close();
        }
    } finally {
        await f.cleanup();
    }
}, 60000);

test("replacing an old record at a checkpoint does not raise an already recorded fallback", async () => {
    const f = await oc2ContextFixture(11588, options);
    try {
        const notice = "The managed-history request carried this covered notice.";
        await legacyCheckpoint(f, [notice]);
        const key = replayRecordKeys(f.session)[0]!;
        const original = await f.hostStorage.get(key);
        await rewriteAdmission(f, (record) => {
            record.proof.summaryDigest = foldDigest("Mismatch forces managed history.");
        });
        await f.restart();
        expect((await f.pass()).bytes).toContain(notice);
        const recorded = recordedLeftOut(f);
        expect(recorded).toEqual({ through: -1, ids: [] });

        // The record is admissible again, but the checkpoint hook has no new
        // request proving that the already-recorded notice was left out.
        await f.hostStorage.set(key, original);
        await settle();
        clearPersistedLkgSlot(f.db, f.session);
        await f.restart();
        await f.nativeFold(3, 0, "");
        expect((await admittedReplay(f)).reclaimCoveredInstructionsThrough).toBeNumber();
        expect(recordedLeftOut(f)).toEqual(recorded);
    } finally {
        await f.cleanup();
    }
}, 60000);

test("a session of this release records nothing and reads no more host storage per pass than the release before", async () => {
    const f = await oc2ContextFixture(11567, options);
    try {
        f.instruction("A covered notice in a session that never met an old record.");
        f.user("Covered boundary", 1000);
        f.compartment(f.rows.length - 1);
        f.respond();
        f.user("Continue the review.", 1000);
        await f.pass();
        await f.nativeFold(3, 0, "");
        await f.pass();
        const reads: string[] = [];
        const get = f.hostStorage.get.bind(f.hostStorage);
        const reading = spyOn(f.hostStorage, "get").mockImplementation((async (key: string) => {
            reads.push(key.split("/").slice(0, 2).join("/"));
            return get(key);
        }) as typeof f.hostStorage.get);
        const recording = spyOn(supersession, "recordInstructionsLeftOut");
        try {
            for (let n = 0; n < 10; n++) {
                reads.length = 0;
                f.respond();
                f.user(`Ordinary turn ${n} after the checkpoint.`, 1000);
                await f.pass();
                const counts: Record<string, number> = {};
                for (const key of reads) counts[key] = (counts[key] ?? 0) + 1;
                // 0.49.95 reads exactly these on the same pass of the same
                // session: the checkpoint record 7 times and the captured
                // replay 4 times.
                expect(counts).toEqual({ "native-fold/v3": 7, "native-fold-state/v3": 4 });
            }
            expect(recording).not.toHaveBeenCalled();
        } finally {
            reading.mockRestore();
            recording.mockRestore();
        }
        expect(recordedLeftOut(f)).toBeUndefined();
    } finally {
        await f.cleanup();
    }
}, 60000);

test("two checkpoints of this release in a row record nothing and leave held requests alone", async () => {
    const f = await oc2ContextFixture(11555, options);
    try {
        const notice = "A covered unmarked notice the checkpoints keep on held requests.";
        f.instruction(notice);
        f.user("Covered boundary", 1000);
        f.compartment(f.rows.length - 1);
        f.respond();
        f.user("Continue the review.", 1000);
        const before = await f.pass();
        await f.nativeFold(3, 0, "");
        const first = await admittedReplay(f);
        await f.restart();
        const held = await f.pass();
        permitted(held, false);
        expect(held.bytes).toBe(before.bytes);

        f.respond();
        f.user("A turn between the two checkpoints.", 1000);
        const between = await f.pass();
        permitted(between, false);
        expect(between.bytes).toContain(notice);
        await f.nativeFold(3, 0, "");
        const second = await admittedReplay(f);
        expect(second.retiredInstructionThrough).toBe(first.retiredInstructionThrough);
        expect(second.retiredInstructionIDs).toEqual(first.retiredInstructionIDs);
        await f.restart();
        const heldAgain = await f.pass();
        permitted(heldAgain, false);
        expect(heldAgain.bytes).toBe(between.bytes);
        expect(servedChecks(heldAgain)).toEqual([]);
        // A session that never met an old record records nothing.
        expect(recordedLeftOut(f)).toBeUndefined();
    } finally {
        await f.cleanup();
    }
}, 60000);

test("what an old record left out is recorded before a checkpoint replaces it", async () => {
    const f = await oc2ContextFixture(11557, options);
    try {
        const notice = "A covered unmarked notice before an old-release checkpoint.";
        await legacyCheckpoint(f, [notice]);
        const floor = (await admittedReplay(f)).floor.after;
        await f.restart();
        // The first thing after the update is a checkpoint: no request of this
        // code has been sent, so nothing is recorded yet. Without a saved
        // request the old release's rule decides: its record names the latest
        // completed checkpoint and its proof holds, so it was served natively.
        const oldServed = await oldReleasePass(f);
        expect(recordedLeftOut(f)).toBeUndefined();
        clearPersistedLkgSlot(f.db, f.session);
        await f.restart();
        const atRecordWrite: unknown[] = [];
        const set = f.hostStorage.set.bind(f.hostStorage);
        const spy = spyOn(f.hostStorage, "set").mockImplementation((async (
            key: string,
            value: unknown,
        ) => {
            if (key === replayRecordKeys(f.session)[0]) atRecordWrite.push(recordedLeftOut(f));
            return set(key, value as never);
        }) as typeof f.hostStorage.set);
        try {
            await f.nativeFold(3, 0, "");
        } finally {
            spy.mockRestore();
        }
        expect(atRecordWrite.length).toBeGreaterThan(0);
        for (const value of atRecordWrite) expect(value).toEqual({ through: floor, ids: [] });
        const next = await f.pass();
        permitted(next, false);
        expect(next.bytes).toBe(oldServed.bytes);
        expect(next.bytes).not.toContain(notice);
        expect(servedChecks(next)).toEqual([]);
    } finally {
        await f.cleanup();
    }
}, 60000);

test("when what an old record left out cannot be recorded, the checkpoint keeps the old record", async () => {
    const f = await oc2ContextFixture(11563, options);
    try {
        const notice = "A covered unmarked notice before an old-release checkpoint.";
        await legacyCheckpoint(f, [notice]);
        const old = await admittedReplay(f);
        await f.restart();
        const oldServed = await oldReleasePass(f);
        const spy = spyOn(supersession, "recordInstructionsLeftOut").mockReturnValue(false);
        try {
            await f.nativeFold(3, 0, "");
        } finally {
            spy.mockRestore();
        }
        // The host completed its checkpoint; the old record still stands and
        // names the one before it.
        expect(await admittedReplay(f)).toEqual(old);
        expect(recordedLeftOut(f)).toBeUndefined();
        // Nothing recorded and a record that names an older checkpoint: the
        // rows are taken as the old release's native path left them out.
        const next = await f.pass();
        permitted(next, false);
        expect(next.bytes).not.toContain(notice);
        expect(instructionTexts(next.draft.messages)).toEqual(
            instructionTexts(oldServed.draft.messages),
        );
        // With no record of this checkpoint the history head is served from
        // the host's checkpoint, which changes the head without permission;
        // the release before this change does the same, with or without an
        // old record.
        expect(servedChecks(next).every((line) => line.includes("first_index=0"))).toBe(true);
        expect(recordedLeftOut(f)).toEqual({ through: old.floor.after, ids: [] });
    } finally {
        await f.cleanup();
    }
}, 60000);

test("a completed checkpoint whose record write fails after an old-release record brings nothing back", async () => {
    const f = await oc2ContextFixture(11564, options);
    try {
        const notice = "A covered unmarked notice before an old-release checkpoint.";
        await legacyCheckpoint(f, [notice]);
        const old = await admittedReplay(f);
        await f.restart();
        await f.pass();
        const before = await f.pass();
        const set = f.hostStorage.set.bind(f.hostStorage);
        let failed = 0;
        const spy = spyOn(f.hostStorage, "set").mockImplementation((async (
            key: string,
            value: unknown,
        ) => {
            if (key === replayRecordKeys(f.session)[0] && failed === 0) {
                failed++;
                throw new Error("injected host storage failure");
            }
            return set(key, value as never);
        }) as typeof f.hostStorage.set);
        try {
            await f.nativeFold(3, 0, "");
        } finally {
            spy.mockRestore();
        }
        expect(failed).toBe(1);
        expect((await admittedReplay(f)).floor).toEqual(old.floor);
        for (const restart of [false, true]) {
            if (restart) await f.restart();
            const next = await f.pass();
            permitted(next, false);
            expect(next.bytes).not.toContain(notice);
            // Same instruction rows; the history head changes as it does on
            // the release before this change whenever this record write fails.
            expect(instructionTexts(next.draft.messages)).toEqual(
                instructionTexts(before.draft.messages),
            );
        }
    } finally {
        await f.cleanup();
    }
}, 60000);

test("a sent pass whose left-out rows cannot be recorded is sent, and the next pass leaves out the same rows", async () => {
    const f = await oc2ContextFixture(11565, options);
    try {
        const notice = "A covered unmarked notice before an old-release checkpoint.";
        await legacyCheckpoint(f, [notice]);
        const floor = (await admittedReplay(f)).floor.after;
        await f.restart();
        const spy = spyOn(supersession, "recordInstructionsLeftOut").mockReturnValue(false);
        let first: Pass;
        try {
            first = await f.pass();
        } finally {
            spy.mockRestore();
        }
        expect(first.bytes).not.toContain(notice);
        expect(first.logs).toContainEqual(
            expect.stringContaining(
                "instruction rows an older checkpoint record left out were not recorded",
            ),
        );
        expect(recordedLeftOut(f)).toBeUndefined();
        const second = await f.pass();
        permitted(second, false);
        expect(second.bytes).toBe(first.bytes);
        expect(recordedLeftOut(f)).toEqual({ through: floor, ids: [] });
    } finally {
        await f.cleanup();
    }
}, 60000);

test("no restore path brings back a row an old record left out", async () => {
    const f = await oc2ContextFixture(11566, options);
    try {
        const notice = "A covered marked notice before an old-release checkpoint.";
        await legacyCheckpoint(f, [notice]);
        await f.restart();
        const first = await f.pass();
        const row = f.rows.find((candidate) => candidate.text === notice)!;
        expect(row.seq).toBeLessThanOrEqual(recordedLeftOut(f)!.through);
        // Whatever builds the request, a message that stands for that stored
        // row reaches the final step that every restore path ends in.
        const injected = await f.pass((draft) => {
            const message: V2Message = {
                role: "system",
                content: [{ type: "text", text: notice }],
            };
            bindNativeRowID(message, row.id, row.seq);
            draft.messages.splice(1, 0, message);
        });
        expect(injected.bytes).not.toContain(notice);
        expect(injected.bytes).toBe(first.bytes);
    } finally {
        await f.cleanup();
    }
}, 60000);

test("deleting the session removes what an old record left out with its other state", async () => {
    const f = await oc2ContextFixture(11558, options);
    try {
        await legacyCheckpoint(f, ["A covered unmarked notice before an old-release checkpoint."]);
        await f.restart();
        await f.pass();
        expect(recordedLeftOut(f)).toBeDefined();
        clearSession(f.db, f.session, false, true);
        expect(recordedLeftOut(f)).toBeUndefined();
        // Another session id (a fork, or this id after the host recreates it
        // and its native-fold keys are gone) starts with nothing recorded.
        expect(instructionsLeftOut(f.db, `${f.session}-fork`)).toBeUndefined();
    } finally {
        await f.cleanup();
    }
}, 60000);

test("a downgrade to an old release and back keeps what the old release left out", async () => {
    const f = await oc2ContextFixture(11559, options);
    const old = oldRelease(f);
    try {
        const notice = "A covered unmarked notice before an old-release checkpoint.";
        await legacyCheckpoint(f, [notice]);
        await f.restart();
        const served = await f.pass();
        const recorded = recordedLeftOut(f)!;
        await f.nativeFold(3, 0, "");

        await old.install();
        await f.restart();
        const downgraded = await f.attempt();
        expect(downgraded.error).toBeUndefined();
        if (!realOldRelease) expect(old.rejected).toContain("admission");
        permitted(downgraded as Pass, false);
        // An older release cannot admit a record that carries the coordinate,
        // so it rebuilds this request from managed history, whose restore puts
        // the summary-covered notice back once.
        const bytes = JSON.stringify({
            system: downgraded.draft.system,
            messages: downgraded.draft.messages,
        });
        expect(bytes).not.toBe(served.bytes);
        expect(bytes).toContain(notice);
        // The old release checkpoints over newly published history and
        // serves the request after it.
        old.relax();
        publishHistory(f);
        f.setSystem("The old release's host changed its system prompt.");
        await f.pass();
        await f.nativeFold(3, 0, "");
        await writeLegacyRecords(f);
        const oldServed = await f.pass();
        const floor = (await admittedReplay(f)).floor.after;
        expect(floor).toBeGreaterThan(recorded.through);
        await old.restore();

        await f.restart();
        const upgraded = await f.pass();
        permitted(upgraded, false);
        expect(upgraded.bytes).toBe(oldServed.bytes);
        expect(servedChecks(upgraded)).toEqual([]);
        // The record is newer than what was recorded before the downgrade;
        // this sent request leaves out what the newer record hides.
        expect(recordedLeftOut(f)!.through).toBe(floor);
    } finally {
        await old.restore();
        await f.cleanup();
    }
}, 60000);

for (const [i, carried] of [false, true].entries()) {
    test.skipIf(!realOldRelease)(
        `returning after a newer old checkpoint keeps its additional notice ${carried ? "in" : "out"} as last sent`,
        async () => {
            const f = await oc2ContextFixture(11586 + i, options);
            const old = oldRelease(f);
            const earlier = "A notice covered by the first checkpoint.";
            const added = "A notice covered only by the newer checkpoint.";
            try {
                await legacyCheckpoint(f, [earlier]);
                await f.restart();
                expect((await f.pass()).bytes).not.toContain(earlier);
                const recorded = recordedLeftOut(f)!;
                await f.nativeFold(3, 0, "");

                await old.install();
                await f.restart();
                f.instruction(added);
                const addedSeq = f.rows.at(-1)!.seq;
                publishHistory(f);
                f.setSystem("The old release's host changed its system prompt.");
                expect((await f.pass()).bytes).toContain(added);
                await f.nativeFold(3, 0, "");
                const floor = (await admittedReplay(f)).floor.after;
                expect(addedSeq).toBeGreaterThan(recorded.through);
                expect(addedSeq).toBeLessThanOrEqual(floor);
                expect((await f.pass()).bytes).not.toContain(added);
                if (carried) {
                    const [row] = await hiddenConversationRows(f);
                    f.edit(row!.id, "The host rewrote a reply before its newer checkpoint.");
                }
                const lastOld = await f.pass();
                expect(lastOld.bytes.includes(added)).toBe(carried);
                await settle();
                await old.restore();
                await f.restart();

                const upgraded = await f.pass();
                permitted(upgraded, false);
                // The first notice is already recorded as left out. The only
                // decision here is what happens to the notice above that floor.
                expect(upgraded.bytes).not.toContain(earlier);
                expect(upgraded.bytes.includes(added)).toBe(carried);
                if (!carried) expect(upgraded.bytes).toBe(lastOld.bytes);
                expect(recordedLeftOut(f)!.through).toBe(carried ? recorded.through : floor);

                f.setSystem("The host changed its system prompt again.");
                const rebuild = await f.pass();
                permitted(rebuild, true);
                expect(rebuild.bytes).not.toContain(added);
                expect(recordedLeftOut(f)!.through).toBe(floor);
            } finally {
                await old.restore();
                await f.cleanup();
            }
        },
        60000,
    );
}

const legacyNotice = "The previous release carried this project instruction.";

function keptThinking(pass: Pass) {
    expect(pass.logs).toContainEqual(expect.stringContaining("thinking_hold=true"));
    expect(pass.bytes).toContain("signed-prefix");
}

for (const [i, cause] of ["missed record read", "hidden-row edit"].entries()) {
    test.skipIf(!realOldRelease)(
        `an old managed-history request after a ${cause} keeps its covered row on native admission`,
        async () => {
            const f = await oc2ContextFixture(11583 + i, boundModel);
            try {
                await legacyCheckpoint(f, [legacyNotice]);
                const pass = addThinking(f, 211_000);
                const native = await oldReleasePass(f, pass);
                expect(native.bytes).not.toContain(legacyNotice);
                const key = replayRecordKeys(f.session)[0]!;
                const original = await f.hostStorage.get(key);
                const get = f.hostStorage.get.bind(f.hostStorage);
                const miss =
                    cause === "missed record read" &&
                    spyOn(f.hostStorage, "get").mockImplementation(async (name: string) =>
                        name === key ? undefined : get(name),
                    );
                if (!miss) {
                    const [row] = await hiddenConversationRows(f);
                    f.edit(row!.id, "An edit to a reply before the checkpoint.");
                }
                let lastOld: Pass;
                try {
                    lastOld = await oldReleasePass(f, pass);
                } finally {
                    if (miss) miss.mockRestore();
                }
                if (miss) expect(await f.hostStorage.get(key)).toEqual(original);
                else expect(await f.hostStorage.get(key)).not.toEqual(original);
                expect(lastOld.bytes).toContain(legacyNotice);
                keptThinking(lastOld);
                expect(recordedLeftOut(f)).toBeUndefined();

                for (let turn = 0; turn < 3; turn++) {
                    if (turn === 2) await f.restart();
                    const after = await pass();
                    permitted(after, false);
                    keptThinking(after);
                    expect(after.bytes).toBe(lastOld.bytes);
                    expect(servedChecks(after)).toEqual([]);
                    expect(recordedLeftOut(f)).toEqual({ through: -1, ids: [] });
                }
            } finally {
                await f.cleanup();
            }
        },
        60000,
    );
}

test.skipIf(!realOldRelease)(
    "native re-admission keeps the recorded fallback after two hidden-row edits until permission",
    async () => {
        const f = await oc2ContextFixture(11585, boundModel);
        try {
            await legacyCheckpoint(f, [legacyNotice]);
            const pass = addThinking(f, 211_000);
            expect((await oldReleasePass(f, pass)).bytes).not.toContain(legacyNotice);
            const [first, second] = await hiddenConversationRows(f);
            f.edit(first!.id, "The old release sees the first in-place edit.");
            expect((await oldReleasePass(f, pass)).bytes).toContain(legacyNotice);
            f.edit(second!.id, "The new release sees the second in-place edit.");
            const fallback = await pass();
            permitted(fallback, true);
            expect(fallback.bytes).toContain(legacyNotice);
            keptThinking(fallback);
            const floor = (await admittedReplay(f)).floor.after;
            expect(recordedLeftOut(f)).toEqual({ through: -1, ids: [] });

            for (const restart of [false, true]) {
                if (restart) {
                    // The fallback rebuilt the head. Compare cold bytes only
                    // after the saved request describes that head.
                    await drainLastGoodSaves();
                    expect(durableLastGoodDigest(f)).toBe(capturedLastGoodDigest(f));
                    await f.restart();
                }
                const held = await pass();
                permitted(held, false);
                keptThinking(held);
                expect(held.bytes).toBe(fallback.bytes);
                expect(servedChecks(held)).toEqual([]);
                expect(recordedLeftOut(f)).toEqual({ through: -1, ids: [] });
            }

            f.setSystem("The host changed its system prompt independently of the checkpoint.");
            const rebuild = await f.pass();
            permitted(rebuild, true);
            expect(rebuild.bytes).not.toContain(legacyNotice);
            expect(recordedLeftOut(f)).toEqual({ through: floor, ids: [] });
            expect((await f.pass()).bytes).toBe(rebuild.bytes);
        } finally {
            await f.cleanup();
        }
    },
    60000,
);

test("an old-release validator rejects a coordinate record and serves the same request from managed history", async () => {
    const f = await oc2ContextFixture(11533, options);
    const spies = legacyValidators();
    try {
        const notice = "A covered unmarked notice the checkpoint keeps on held requests.";
        f.instruction(notice);
        f.user("Covered boundary", 1000);
        f.compartment(f.rows.length - 1);
        f.respond();
        f.user("Continue the review.", 1000);
        await f.pass();
        await f.nativeFold(3, 0, "");
        const held = await f.pass();
        expect(held.bytes).toContain(notice);
        expect((await admittedReplay(f)).reclaimCoveredInstructionsThrough).toBeNumber();

        spies.install();
        await f.restart();
        const downgraded = await f.attempt();
        expect(downgraded.error).toBeUndefined();
        expect(spies.rejected).toContain("admission");
        expect(downgraded.logs).toContainEqual(
            expect.stringContaining("rewrite permission: allowed=false"),
        );
        expect(
            JSON.stringify({
                system: downgraded.draft.system,
                messages: downgraded.draft.messages,
            }),
        ).toBe(held.bytes);
    } finally {
        spies.restore();
        await f.cleanup();
    }
}, 60000);

for (const [seed, outcome] of ["completed", "failed"].entries()) {
    test(`a ${outcome} checkpoint after an old-release record changes nothing on the requests up to the next completed one`, async () => {
        const f = await oc2ContextFixture(11560 + seed, options);
        try {
            const notice = "A covered unmarked notice before an old-release checkpoint.";
            await legacyCheckpoint(f, [notice]);
            await f.restart();
            const first = await f.pass();
            expect(first.bytes).not.toContain(notice);
            await f.nativeFold(3, 0, "", undefined, undefined, outcome as "completed" | "failed");
            // The request in between: a failed checkpoint leaves a record that
            // names it, which no longer matches the latest completed one.
            for (const restart of [false, true]) {
                if (restart) await f.restart();
                const between = await f.pass();
                permitted(between, false);
                expect(between.bytes).toBe(first.bytes);
                expect(between.bytes).not.toContain(notice);
                expect(servedChecks(between)).toEqual([]);
            }
            await nextCheckpointKeepsRequest(f, [notice], false);
        } finally {
            await f.cleanup();
        }
    }, 60000);
}

test("an old manual record that already retired what it hid: the next checkpoint changes nothing", async () => {
    const f = await oc2ContextFixture(11562, options);
    try {
        const notice = "A covered unmarked notice an old manual checkpoint retired.";
        f.instruction(notice);
        f.user("Covered boundary", 1000);
        f.compartment(f.rows.length - 1);
        f.respond();
        f.user("Continue the review.", 1000);
        await f.pass();
        await f.nativeFold(3, 0, "", "manual");
        // The old manual route recorded every row through its floor as retired.
        await rewriteAdmission(f, (value) => {
            value.replay.retiredInstructionThrough = value.replay.floor.after;
        });
        await writeLegacyRecords(f);
        await f.restart();
        const replay = await f.pass();
        expect(replay.bytes).not.toContain(notice);
        await f.nativeFold(3, 0, "");
        const next = await f.pass();
        permitted(next, false);
        expect(next.bytes).toBe(replay.bytes);
        expect(servedChecks(next)).toEqual([]);
    } finally {
        await f.cleanup();
    }
}, 60000);

/**
 * The record a new checkpoint follows can be missing or unreadable, and the
 * one a failed second checkpoint leaves names a cut that never completed. In
 * each case the pass before the checkpoint rebuilt its input from managed
 * history; the first pass after the checkpoint, without rebuild permission,
 * must serve the same request.
 */
for (const [seed, state] of ["missing", "damaged", "failed second checkpoint"].entries()) {
    test(`a checkpoint over a ${state} record changes nothing on the next pass without permission`, async () => {
        const f = await oc2ContextFixture(11570 + seed, options);
        try {
            const notice = "A covered unmarked notice before the first checkpoint.";
            f.instruction(notice);
            f.user("Covered boundary", 1000);
            f.compartment(f.rows.length - 1);
            f.respond();
            f.user("Continue the review.", 1000);
            await f.pass();
            await f.nativeFold(3, 0, "");
            if (state === "missing")
                for (const key of replayRecordKeys(f.session)) await f.hostStorage.set(key, null);
            else if (state === "damaged")
                await f.hostStorage.set(replayRecordKeys(f.session)[0]!, {
                    payload: "{ not a record",
                    digest: foldDigest("something else"),
                });
            else await f.nativeFold(3, 0, "", undefined, undefined, "failed");
            await f.restart();
            await f.pass();
            f.respond();
            f.user("A turn before the next checkpoint.", 1000);
            const before = await f.pass();
            // Managed history served the covered notice, so the coordinate that
            // reaches back to the session's first row keeps it where it was.
            expect(before.bytes).toContain(notice);
            await f.nativeFold(3, 0, "");
            expect((await admittedReplay(f)).reclaimCoveredInstructionsThrough).toBeNumber();
            // None of these records is one without the coordinate.
            expect(recordedLeftOut(f)).toBeUndefined();
            const next = await f.pass();
            permitted(next, false);
            expect(servedChecks(next)).toEqual([]);
            expect(next.bytes).toBe(before.bytes);
            await f.restart();
            expect((await f.pass()).bytes).toBe(before.bytes);
        } finally {
            await f.cleanup();
        }
    }, 60000);
}
