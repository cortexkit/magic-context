import { expect, spyOn, test } from "bun:test";
import * as models from "../../shared/models-dev-cache";
import { foldDigest } from "../fold/owner";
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
        expect((await f.pass()).bytes).toBe(replay.bytes);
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
