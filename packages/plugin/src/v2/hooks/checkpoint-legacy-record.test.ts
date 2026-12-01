import { expect, spyOn, test } from "bun:test";
import { forgetNativeFoldProvenance } from "../fold/native-replay";
import * as replayV3 from "../fold/native-replay-v3";
import { foldDigest } from "../fold/owner";
import {
    installBusyAdmission,
    installTransientFailure,
    oc2ContextFixture,
} from "./__tests__/oc2-context.fixture";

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
type Fixture = Awaited<ReturnType<typeof oc2ContextFixture>>;
type Pass = Awaited<ReturnType<Fixture["pass"]>>;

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

// Both old releases accepted only these replay keys.
const legacyReplayKeys = [
    "floor",
    "controls",
    "blocked",
    "upgrade",
    "withoutRecentContext",
    "retiredInstructionThrough",
    "retiredInstructionIDs",
];
const replayRecordKeys = (session: string) => [
    `native-fold/v3/${encodeURIComponent(session)}`,
    `native-fold-state/v3/${encodeURIComponent(session)}`,
];
const rebuildKey = (session: string) => `native-fold-rebuild/v3/${encodeURIComponent(session)}`;
/** The admission whose first served pass must rebuild, if one is recorded. */
async function pendingRebuild(f: Fixture): Promise<string | undefined> {
    const value = (await f.hostStorage.get(rebuildKey(f.session))) as {
        admissionID?: string;
    } | null;
    return value?.admissionID ?? undefined;
}

async function admittedReplay(f: Fixture): Promise<replayV3.ReplayStateV3> {
    const record = (await f.hostStorage.get(replayRecordKeys(f.session)[0]!)) as {
        payload: string;
    };
    return JSON.parse(record.payload).replay;
}
async function rewriteAdmission(f: Fixture, edit: (value: replayV3.AdmissionV3) => void) {
    const key = replayRecordKeys(f.session)[0]!;
    const record = (await f.hostStorage.get(key)) as { payload: string };
    const value = JSON.parse(record.payload);
    edit(value);
    const payload = JSON.stringify(value);
    await f.hostStorage.set(key, { payload, digest: foldDigest(payload) });
}
/** Rewrites both durable replay records as a 0.49.95 or 0.49.96 checkpoint left them. */
async function writeLegacyRecords(f: Fixture) {
    for (const key of replayRecordKeys(f.session)) {
        const record = (await f.hostStorage.get(key)) as { payload: string } | undefined;
        if (!record) continue;
        const value = JSON.parse(record.payload);
        delete value.replay.reclaimCoveredInstructionsThrough;
        expect(Object.keys(value.replay).every((name) => legacyReplayKeys.includes(name))).toBe(
            true,
        );
        const payload = JSON.stringify(value);
        await f.hostStorage.set(key, { payload, digest: foldDigest(payload) });
    }
}
/**
 * Serves summary-covered notices, then completes an automatic checkpoint as an
 * old release wrote it. `served` is a notice after the summary boundary, which
 * the old release kept sending after its checkpoint.
 */
async function legacyCheckpoint(f: Fixture, notices: string[], served?: string) {
    for (const notice of notices) f.instruction(notice);
    f.user("Covered boundary", 1000);
    f.compartment(f.rows.length - 1);
    f.respond();
    if (served) f.instruction(served);
    f.user("Continue the review.", 1000);
    const before = await f.pass();
    for (const notice of notices) expect(before.bytes).toContain(notice);
    await f.nativeFold(3, 0, "");
    // This release writes the coordinate; removing it is what makes the record old.
    expect((await admittedReplay(f)).reclaimCoveredInstructionsThrough).toBeNumber();
    await writeLegacyRecords(f);
    expect((await admittedReplay(f)).reclaimCoveredInstructionsThrough).toBeUndefined();
    expect(await pendingRebuild(f)).toBeUndefined();
    return before;
}
const permitted = (pass: Pass, allowed: boolean) =>
    expect(pass.logs).toContainEqual(
        expect.stringContaining(`rewrite permission: allowed=${allowed}`),
    );
const servedChecks = (pass: Pass) => pass.logs.filter((line) => line.includes("served check:"));
/**
 * Validators that also apply the old releases' closed replay key list, on every
 * read path that checks a replay record; the current checks still apply to
 * everything else. Installed only when `install` is called.
 */
function legacyValidators() {
    const rejected: string[] = [];
    const legacyReplay = (value: unknown) =>
        !!value &&
        typeof value === "object" &&
        Object.keys(value).every((name) => legacyReplayKeys.includes(name));
    const { validAdmissionV3, validCapturedReplayV3, validReplayState } = replayV3;
    let spies: { mockRestore(): void }[] = [];
    return {
        rejected,
        install() {
            spies = [
                spyOn(replayV3, "validReplayState").mockImplementation(
                    ((value: unknown) =>
                        legacyReplay(value) && validReplayState(value)) as typeof validReplayState,
                ),
                spyOn(replayV3, "validAdmissionV3").mockImplementation(((value: unknown) => {
                    const replay = (value as { replay?: unknown } | undefined)?.replay;
                    if (!legacyReplay(replay)) rejected.push("admission");
                    return legacyReplay(replay) && validAdmissionV3(value);
                }) as typeof validAdmissionV3),
                spyOn(replayV3, "validCapturedReplayV3").mockImplementation(((value: unknown) => {
                    const replay = (value as { replay?: unknown } | undefined)?.replay;
                    if (!legacyReplay(replay)) rejected.push("captured");
                    return legacyReplay(replay) && validCapturedReplayV3(value);
                }) as typeof validCapturedReplayV3),
            ];
        },
        restore() {
            for (const spy of spies) spy.mockRestore();
            spies = [];
        },
    };
}
/** Publishes a summary over one more turn, so the next checkpoint's floor moves. */
function publishHistory(f: Fixture) {
    f.respond();
    f.user("Another reviewed turn.", 1000);
    f.compartment(f.rows.length - 1);
    f.respond();
    f.user("Keep this live tail after the summary.", 1000);
}
/**
 * The next checkpoint this code completes after an old record: the pass after
 * it rebuilds with permission once, then requests stay byte-identical.
 */
async function nextCheckpointRebuildsOnce(
    f: Fixture,
    hidden: string[],
    restartBeforeRebuild: boolean,
    pass: () => Promise<Pass> = () => f.pass(),
) {
    await f.nativeFold(3, 0, "");
    expect(await pendingRebuild(f)).toBeString();
    if (restartBeforeRebuild) await f.restart();
    const rebuild = await pass();
    permitted(rebuild, true);
    expect(rebuild.logs).toContainEqual(
        expect.stringContaining("host checkpoint head: changed=true"),
    );
    for (const notice of hidden) expect(rebuild.bytes).not.toContain(notice);
    expect(await pendingRebuild(f)).toBeUndefined();

    const steady = await pass();
    permitted(steady, false);
    expect(steady.bytes).toBe(rebuild.bytes);
    expect(servedChecks(steady)).toEqual([]);
    await f.restart();
    const replay = await pass();
    permitted(replay, false);
    expect(replay.bytes).toBe(rebuild.bytes);
    expect(servedChecks(replay)).toEqual([]);
    return rebuild;
}

test("an old-release checkpoint whose next request already dropped the notice stays byte-identical", async () => {
    const f = await oc2ContextFixture(11531, options);
    try {
        const notice = "A covered unmarked notice before an old-release checkpoint.";
        await legacyCheckpoint(f, [notice]);
        await f.restart();
        // The old release served one request after its checkpoint. Without the
        // coordinate this pass reads the record the same way that release did,
        // so its request omits the covered notice as the old release's did.
        const settled = await f.pass();
        expect(settled.bytes).not.toContain(notice);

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
        // Reading an old record arms nothing; only a checkpoint can.
        expect(await pendingRebuild(f)).toBeUndefined();
    } finally {
        await f.cleanup();
    }
}, 60000);

for (const [i, settled] of [false, true].entries()) {
    for (const [j, newHistory] of [false, true].entries()) {
        for (const [k, restart] of [false, true].entries()) {
            const form = settled ? "settled" : "in flight";
            const history = newHistory ? "with" : "without";
            const restarted = restart ? ", restarted before that pass" : "";
            test(`old-release checkpoint ${form}, ${history} new history: the next checkpoint rebuilds once and nothing it hid returns${restarted}`, async () => {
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
                    await nextCheckpointRebuildsOnce(f, [notice], restart);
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
        await nextCheckpointRebuildsOnce(f, notices, false);
    } finally {
        await f.cleanup();
    }
}, 60000);

test("a notice the old release kept sending stays through the rebuild after the next checkpoint", async () => {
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
        const rebuild = await nextCheckpointRebuildsOnce(f, [notice], false);
        expect(rebuild.bytes).toContain(served);
    } finally {
        await f.cleanup();
    }
}, 60000);

test("the rebuild after an old-release checkpoint drops kept signed thinking with what changed in front of it", async () => {
    const f = await oc2ContextFixture(11552, boundModel);
    try {
        const notice = "A covered unmarked notice before an old-release checkpoint.";
        await legacyCheckpoint(f, [notice]);
        await f.restart();
        await f.pass();
        const pass = addThinking(f, 211_000);
        const held = await pass();
        expect(held.bytes).toContain(thinking);
        const rebuild = await nextCheckpointRebuildsOnce(f, [notice], false, pass);
        expect(rebuild.bytes).not.toContain(thinking);
    } finally {
        await f.cleanup();
    }
}, 60000);

test("a busy store or a failing transform before the rebuild after the next checkpoint leaves it pending", async () => {
    for (const [seed, failure] of ["busy", "transform"].entries()) {
        const f = await oc2ContextFixture(11553 + 10 * seed, options);
        const busy = installBusyAdmission();
        const transient = installTransientFailure();
        try {
            const notice = "A covered unmarked notice before an old-release checkpoint.";
            await legacyCheckpoint(f, [notice]);
            await f.restart();
            await f.pass();
            await f.nativeFold(3, 0, "");
            if (failure === "busy") busy.state.exhaustNext = true;
            else transient.state.failNext = true;
            const refused = await f.attempt();
            expect(refused.error).toBeDefined();
            expect(await pendingRebuild(f)).toBeString();

            const rebuild = await f.pass();
            permitted(rebuild, true);
            expect(rebuild.bytes).not.toContain(notice);
            expect(await pendingRebuild(f)).toBeUndefined();
            const steady = await f.pass();
            permitted(steady, false);
            expect(steady.bytes).toBe(rebuild.bytes);
        } finally {
            transient.restore();
            busy.restore();
            await f.cleanup();
        }
    }
}, 60000);

test("an old record served through the managed-history fallback loses no uncovered row in the rebuild", async () => {
    const f = await oc2ContextFixture(11554, options);
    try {
        const notice = "A covered unmarked notice before an old-release checkpoint.";
        const served = "An unmarked notice after the summary boundary that no summary covers.";
        await legacyCheckpoint(f, [notice], served);
        // A record whose proof no longer matches the checkpoint is not
        // replayed natively; the pass rebuilds its input from managed history.
        await rewriteAdmission(f, (value) => {
            value.proof.summaryDigest = foldDigest("a different checkpoint summary");
        });
        await f.restart();
        const fallback = await f.pass();
        expect(fallback.logs).toContainEqual(
            expect.stringContaining("replay refused: invalid checkpoint floor or provenance"),
        );
        expect(fallback.bytes).toContain(served);
        await f.pass();
        const rebuild = await nextCheckpointRebuildsOnce(f, [], false);
        expect(rebuild.bytes).toContain(served);
    } finally {
        await f.cleanup();
    }
}, 60000);

test("two checkpoints of this release in a row never force a rebuild", async () => {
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
        // A key that names another admission means nothing for this one, and
        // the next checkpoint removes it.
        await f.hostStorage.set(rebuildKey(f.session), { admissionID: "another-admission" });
        const between = await f.pass();
        permitted(between, false);
        expect(between.bytes).toContain(notice);
        await f.nativeFold(3, 0, "");
        expect(await pendingRebuild(f)).toBeUndefined();
        const second = await admittedReplay(f);
        expect(second.retiredInstructionThrough).toBe(first.retiredInstructionThrough);
        expect(second.retiredInstructionIDs).toEqual(first.retiredInstructionIDs);
        await f.restart();
        const heldAgain = await f.pass();
        permitted(heldAgain, false);
        expect(heldAgain.bytes).toBe(between.bytes);
        expect(servedChecks(heldAgain)).toEqual([]);
    } finally {
        await f.cleanup();
    }
}, 60000);

test("the rebuild key is written before the record that replaces the old one", async () => {
    const f = await oc2ContextFixture(11557, options);
    try {
        await legacyCheckpoint(f, ["A covered unmarked notice before an old-release checkpoint."]);
        await f.restart();
        await f.pass();
        const writes: string[] = [];
        const set = f.hostStorage.set.bind(f.hostStorage);
        const spy = spyOn(f.hostStorage, "set").mockImplementation((async (
            key: string,
            value: unknown,
        ) => {
            writes.push(key);
            return set(key, value as never);
        }) as typeof f.hostStorage.set);
        try {
            await f.nativeFold(3, 0, "");
        } finally {
            spy.mockRestore();
        }
        const [admission] = replayRecordKeys(f.session);
        expect(writes).toContain(rebuildKey(f.session));
        expect(writes.indexOf(rebuildKey(f.session))).toBeLessThan(writes.indexOf(admission!));
    } finally {
        await f.cleanup();
    }
}, 60000);

test("deleting the session removes the rebuild key with its other native-fold keys", async () => {
    const f = await oc2ContextFixture(11558, options);
    try {
        await legacyCheckpoint(f, ["A covered unmarked notice before an old-release checkpoint."]);
        await f.restart();
        await f.pass();
        await f.nativeFold(3, 0, "");
        expect(await pendingRebuild(f)).toBeString();
        await forgetNativeFoldProvenance(f.hostStorage, f.session);
        expect(await pendingRebuild(f)).toBeUndefined();
        expect(await f.hostStorage.get(replayRecordKeys(f.session)[0]!)).toBeNull();
    } finally {
        await f.cleanup();
    }
}, 60000);

test("an old-release validator ignores the rebuild key and forces nothing", async () => {
    const f = await oc2ContextFixture(11559, options);
    const spies = legacyValidators();
    try {
        const notice = "A covered unmarked notice before an old-release checkpoint.";
        await legacyCheckpoint(f, [notice]);
        await f.restart();
        const served = await f.pass();
        await f.nativeFold(3, 0, "");
        expect(await pendingRebuild(f)).toBeString();
        spies.install();
        await f.restart();
        const downgraded = await f.attempt();
        expect(downgraded.error).toBeUndefined();
        expect(spies.rejected).toContain("admission");
        expect(downgraded.logs).toContainEqual(
            expect.stringContaining("rewrite permission: allowed=false"),
        );
        expect(downgraded.logs.some((line) => line.includes("host checkpoint head:"))).toBe(false);
        // Not caused by the key: an older release cannot admit a record that
        // carries the coordinate, so it rebuilds this request from managed
        // history, whose restore puts the summary-covered notice back once.
        const bytes = JSON.stringify({
            system: downgraded.draft.system,
            messages: downgraded.draft.messages,
        });
        expect(bytes).not.toBe(served.bytes);
        expect(bytes).toContain(notice);
    } finally {
        spies.restore();
        await f.cleanup();
    }
}, 60000);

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
    test(`a ${outcome} checkpoint before the rebuild passes the need on to the next completed one`, async () => {
        const f = await oc2ContextFixture(11560 + seed, options);
        try {
            const notice = "A covered unmarked notice before an old-release checkpoint.";
            await legacyCheckpoint(f, [notice]);
            await f.restart();
            await f.pass();
            await f.nativeFold(3, 0, "", undefined, undefined, outcome as "completed" | "failed");
            expect(await pendingRebuild(f)).toBeString();
            if (outcome === "failed") await f.pass();
            await nextCheckpointRebuildsOnce(f, [notice], false);
        } finally {
            await f.cleanup();
        }
    }, 60000);
}

test("an old manual record that already retired what it hid forces no rebuild", async () => {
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
        expect(await pendingRebuild(f)).toBeUndefined();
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
            expect(await pendingRebuild(f)).toBeUndefined();
            expect((await admittedReplay(f)).reclaimCoveredInstructionsThrough).toBeNumber();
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
