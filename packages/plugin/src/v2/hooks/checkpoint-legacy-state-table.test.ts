import { expect, spyOn, test } from "bun:test";
import * as supersession from "../fold/instruction-supersession";
import { foldDigest } from "../fold/owner";
import {
    admittedRecord,
    type Fixture,
    failNextWrite,
    hiddenConversationRows,
    legacyCheckpoint,
    oldRelease,
    oldReleasePass,
    type Pass,
    permitted,
    recordedLeftOut,
    replayRecordKeys,
    rewriteAdmission,
    servedChecks,
    settle,
    writeLegacyRecords,
} from "./__tests__/legacy-record.fixture";
import { instructionTexts, oc2ContextFixture } from "./__tests__/oc2-context.fixture";

// Every state the checkpoint record and the recorded left-out rows can be in
// when a request is built without permission to change the cached prompt:
//   record: written by an old release (no covered-row coordinate), written by
//           this release, or missing;
//   names:  the latest completed checkpoint, an older completed one, a failed
//           one or a running one (a missing record names nothing);
//   recorded left-out rows: none yet, recorded from a natively served old
//           record, or recorded from one served through managed history.
// In each state the next request, and the one after a restart, holds the same
// instruction rows as the last request sent before the state was reached:
// nothing that had left comes back and nothing that was sent leaves.
//
// States in which the old release itself wrote a record for a failed or
// running checkpoint after this release recorded what it left out exist only
// after a downgrade to the old release and back; they are built that way.

type Form = "old" | "new" | "missing";
type Names = "latest" | "older" | "failed" | "running" | "nothing";
type Recorded = "absent" | "native" | "fallback";

const options = {
    area: "checkpoint-legacy-state-table",
    instructions: false,
    temporal: false,
    cacheTtl: "never",
};
const notice = "A summary-covered notice before the first checkpoint.";
const otherSummary = foldDigest("a summary the old release's proof no longer matches");

/** The checkpoint every state starts from, and what the first requests after it record. */
async function origin(f: Fixture, oldRecord: boolean, recorded: Recorded) {
    if (oldRecord) {
        await legacyCheckpoint(f, [notice]);
        // An old record whose proof no longer matches its checkpoint was
        // served through managed history by the old release, and by this one.
        if (recorded === "fallback")
            await rewriteAdmission(f, (value) => {
                value.proof.summaryDigest = otherSummary;
            });
    } else {
        f.instruction(notice);
        f.user("Covered boundary", 1000);
        f.compartment(f.rows.length - 1);
        f.respond();
        f.user("Continue the review.", 1000);
        await f.pass();
        await f.nativeFold(3, 0, "");
    }
    await f.restart();
    if (recorded === "absent") return oldRecord ? oldReleasePass(f) : f.pass();
    await f.pass();
    expect(recordedLeftOut(f)).toBeDefined();
    return f.pass();
}

/** A checkpoint the old release attempts; `outcome` is how the host ends it. */
async function oldReleaseAttempt(f: Fixture, outcome: "failed" | "running") {
    const old = oldRelease(f);
    await old.install();
    try {
        await f.restart();
        await f.nativeFold(3, 0, "", undefined, undefined, outcome);
        await writeLegacyRecords(f);
    } finally {
        await old.restore();
    }
    await f.restart();
}

/**
 * A checkpoint the host completes while no record of it is written: the write
 * of the record fails, or, before anything is recorded as left out, the
 * recording fails and the record is kept (how this release leaves an old
 * record that names an older checkpoint).
 */
async function completedWithoutRecord(f: Fixture, recordingFails: boolean) {
    const previous = await admittedRecord(f);
    const recording = recordingFails
        ? spyOn(supersession, "recordInstructionsLeftOut").mockReturnValue(false)
        : undefined;
    const failure = recordingFails ? undefined : failNextWrite(f, replayRecordKeys(f.session)[0]!);
    try {
        await f.nativeFold(3, 0, "");
    } finally {
        failure?.restore();
        recording?.mockRestore();
    }
    if (failure) expect(failure.failed).toBe(1);
    expect((await admittedRecord(f))?.proof.admissionID).toBe(previous?.proof.admissionID);
}

/**
 * Reaches the state and returns the last request sent before it, and whether
 * the state is one in which no record names the latest completed checkpoint
 * because its write failed (see below).
 */
async function reach(f: Fixture, form: Form, names: Names, recorded: Recorded) {
    const oldOrigin = form === "old" || recorded !== "absent";
    let before = await origin(f, oldOrigin, recorded);
    if (form === "old") {
        if (names === "older") await completedWithoutRecord(f, recorded === "absent");
        else if (names === "failed" || names === "running") await oldReleaseAttempt(f, names);
    } else if (form === "new") {
        // A record of this release over the old one: its next checkpoint.
        if (oldOrigin) {
            await f.nativeFold(3, 0, "");
            before = await f.pass();
        }
        if (names === "older") await completedWithoutRecord(f, false);
        else if (names === "failed" || names === "running")
            await f.nativeFold(3, 0, "", undefined, undefined, names);
    } else {
        for (const key of replayRecordKeys(f.session)) await f.hostStorage.set(key, null);
    }
    return { before, recordWriteFailed: names === "older" };
}

function sameInstructionRows(after: Pass, before: Pass, recordWriteFailed: boolean) {
    permitted(after, false);
    expect(after.bytes.includes(notice)).toBe(before.bytes.includes(notice));
    if (!recordWriteFailed) {
        expect(after.bytes).toBe(before.bytes);
        expect(servedChecks(after)).toEqual([]);
        return;
    }
    // With no record for the latest completed checkpoint the history head is
    // served from the host's checkpoint, which changes the head without
    // permission. The release before this change does the same in a session
    // that never met an old record. The instruction rows stay as they were.
    expect(instructionTexts(after.draft.messages)).toEqual(instructionTexts(before.draft.messages));
    expect(servedChecks(after).every((line) => line.includes("first_index=0"))).toBe(true);
}

const rows: [Form, Names][] = [
    ["old", "latest"],
    ["old", "older"],
    ["old", "failed"],
    ["old", "running"],
    ["new", "latest"],
    ["new", "older"],
    ["new", "failed"],
    ["new", "running"],
    ["missing", "nothing"],
];
const recordedStates: Recorded[] = ["absent", "native", "fallback"];

for (const [i, [form, names]] of rows.entries()) {
    for (const [j, recorded] of recordedStates.entries()) {
        const record =
            form === "missing"
                ? "a missing record"
                : `${form === "old" ? "an old-release record" : "a record of this release"} naming the ${names} checkpoint`;
        test(`${record}, left-out rows ${recorded === "absent" ? "not recorded" : `recorded from the ${recorded} path`}: the next requests keep their instruction rows`, async () => {
            const f = await oc2ContextFixture(12000 + 10 * i + j, options);
            try {
                const { before, recordWriteFailed } = await reach(f, form, names, recorded);
                const state = await admittedRecord(f);
                if (form === "missing") expect(state).toBeUndefined();
                else
                    expect(state?.replay.reclaimCoveredInstructionsThrough === undefined).toBe(
                        form === "old",
                    );
                const after = await f.pass();
                sameInstructionRows(after, before, recordWriteFailed);
                await f.restart();
                const restarted = await f.pass();
                sameInstructionRows(restarted, before, recordWriteFailed);
                expect(restarted.bytes).toBe(after.bytes);
            } finally {
                await f.cleanup();
            }
        }, 60000);
    }
}

test("an admissible old record whose last request came from managed history: the next requests keep their instruction rows", async () => {
    const f = await oc2ContextFixture(12100, options);
    const old = oldRelease(f);
    try {
        const native = await origin(f, true, "absent");
        expect(native.bytes).not.toContain(notice);
        const [row] = await hiddenConversationRows(f);
        f.edit(row!.id, "The host edited a hidden reply before the checkpoint.");
        // The old release did not consult the remembered instruction rows on
        // its fallback, even when its previous request was native.
        await old.install();
        await f.restart();
        const before = await f.pass();
        await settle();
        await old.restore();
        permitted(before, true);
        expect(before.bytes).toContain(notice);
        expect((await admittedRecord(f))?.replay.reclaimCoveredInstructionsThrough).toBeUndefined();
        expect(recordedLeftOut(f)).toBeUndefined();

        await f.restart();
        sameInstructionRows(await f.pass(), before, false);
        await f.restart();
        sameInstructionRows(await f.pass(), before, false);
    } finally {
        await old.restore();
        await f.cleanup();
    }
}, 60000);
