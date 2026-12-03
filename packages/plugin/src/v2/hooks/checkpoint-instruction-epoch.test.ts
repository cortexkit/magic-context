import { expect, spyOn, test } from "bun:test";
import {
    isHostInstructionRetentionOn,
    setHostInstructionRetentionEnabledForTests,
} from "../../features/magic-context/storage-host-instruction-retention";
import * as models from "../../shared/models-dev-cache";
import { foldDigest } from "../fold/owner";
import * as restore from "../fold/restore";
import { installBusyAdmission, oc2ContextFixture } from "./__tests__/oc2-context.fixture";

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
function addThinking(f: Awaited<ReturnType<typeof oc2ContextFixture>>, tokens: number) {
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

for (const [i, earlierSummary] of [false, true].entries()) {
    for (const [j, fullRebuild] of [false, true].entries()) {
        for (const [k, route] of ["timed", "manual"].entries()) {
            const floor = earlierSummary ? "prior summary" : "start";
            const rebuild = fullRebuild ? "full fold" : "newer-history refresh";
            test(`${route} checkpoint from ${floor}: ${rebuild} keeps a newly covered notice through defer`, async () => {
                const f = await oc2ContextFixture(11520 + 4 * i + 2 * j + k, boundModel);
                try {
                    if (earlierSummary) f.compartment(4);
                    const notice = "Unmarked notice served after the checkpoint's original floor.";
                    f.instruction(notice);
                    f.user("The next summary covers this turn.", 1000);
                    const boundary = f.rows.length - 1;
                    f.respond();
                    f.user("Keep this live tail after the summary.", 1000);
                    const before = await f.pass();
                    expect(before.bytes).toContain(notice);
                    await f.nativeFold(3, 0, "", route === "manual" ? "manual" : undefined);
                    f.compartment(boundary);
                    f.respond(1, 211_000);
                    if (fullRebuild)
                        f.setSystem("Independent system change while publishing history.");
                    const advance = await f.pass();
                    expect(advance.logs).toContainEqual(
                        expect.stringContaining(
                            fullRebuild
                                ? "m[0] HARD fold decision: reason=system_hash executed=true"
                                : "ride=publishedHistory",
                        ),
                    );
                    expect(advance.bytes).toContain(notice);

                    const pass = addThinking(f, 211_000);
                    const held = await pass();
                    expect(held.logs).toContainEqual(
                        expect.stringContaining("rewrite permission: allowed=false"),
                    );
                    expect(held.logs.filter((line) => line.includes("served check:"))).toEqual([]);
                    expect(held.bytes).toContain(notice);
                    expect(held.bytes).toContain(thinking);
                    expect(held.draft.system).toEqual(advance.draft.system);
                    expect(held.draft.messages.slice(0, advance.draft.messages.length)).toEqual(
                        advance.draft.messages,
                    );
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
                    expect(retired.bytes).not.toContain(notice);
                    expect(retired.bytes).not.toContain(thinking);
                    expect((await pass()).bytes).toBe(retired.bytes);
                } finally {
                    await f.cleanup();
                }
            }, 60000);
        }
    }
}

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
