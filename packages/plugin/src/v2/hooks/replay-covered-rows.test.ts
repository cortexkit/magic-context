import { expect, test } from "bun:test";
import {
    drainLastGoodSaves,
    installBusyAdmission,
    installTransientFailure,
    oc2ContextFixture,
} from "./__tests__/oc2-context.fixture";
import { HEAD_IDS } from "./payload";
import type { SessionContext } from "./types";

// When the database fails, a request is replayed from the last good one. It
// repeats that request byte for byte and only adds the rows written since.

const options = {
    area: "replay-covered-rows",
    instructions: false,
    temporal: false,
    cacheTtl: "never",
};
type Fixture = Awaited<ReturnType<typeof oc2ContextFixture>>;
type Attempt = Awaited<ReturnType<Fixture["attempt"]>>;

const messages = (attempt: Attempt) => attempt.draft.messages.map((m) => JSON.stringify(m));
const ids = (attempt: Attempt) => attempt.draft.messages.map(({ id }) => id);
const replayed = (attempt: Attempt) => attempt.logs.join("\n").includes("lkg_replay_served");
const permitted = (attempt: Attempt) =>
    attempt.logs.join("\n").includes("rewrite permission: allowed=true");
/** Sessions whose agent may call ctx_reduce see a §N§ tag on every row. */
const withTags = (draft: SessionContext) => {
    draft.tools.ctx_reduce = { description: "Reduce context", input: { type: "object" } };
};

async function session(
    seed: number,
    { tags = false, ...further }: { tags?: boolean; provider?: string; model?: string } = {},
) {
    const f = await oc2ContextFixture(seed, { ...options, ...further });
    const transient = installTransientFailure();
    const admission = installBusyAdmission();
    const request = async () => {
        const attempt = await f.attempt(tags ? withTags : undefined);
        await drainLastGoodSaves();
        return attempt;
    };
    return {
        f,
        request,
        /** The next step of a running turn: the model answered, no user wrote anything. */
        step(inputTokens = 10000, failed = false) {
            f.respondWithTool(
                {
                    name: "read",
                    input: { path: `file ${f.rows.length}` },
                    output: failed ? "No such file" : "Contents",
                    failed,
                },
                inputTokens,
            );
            return request();
        },
        failNext(where: "transform" | "admission" = "transform") {
            if (where === "transform") transient.state.failNext = true;
            else admission.state.exhaustNext = true;
        },
        async cleanup() {
            admission.restore();
            transient.restore();
            await f.cleanup();
        },
    };
}

function expectAppendOnly(before: Attempt, after: Attempt) {
    expect(after.error).toBeUndefined();
    expect(permitted(after)).toBe(false);
    expect(messages(after).slice(0, messages(before).length)).toEqual(messages(before));
    expect(after.draft.system).toEqual(before.draft.system);
}

for (const where of ["transform", "admission"] as const)
    for (const instruction of [false, true])
        test(`a replay after a database error (${where}) sends no row the summary covers${instruction ? ", also around an instruction row" : ""}`, async () => {
            const s = await session(77301);
            const { f } = s;
            try {
                f.compartment(4);
                await s.request();
                await s.step();
                if (instruction) f.instruction("Today's date is now: Friday.");
                await s.step();
                // The summary ends behind the newest user message.
                f.compartment(f.rows.length - 1);
                const covered = f.rows.slice(-2).map(({ id }) => id);
                expect(permitted(await s.step(900000))).toBe(true);
                const before = await s.step();
                expect(ids(before).slice(0, 2)).toEqual([...HEAD_IDS]);
                expect(ids(before)).not.toContain(covered[1]);
                s.failNext(where);
                const after = await s.step();
                expect(replayed(after)).toBe(true);
                expectAppendOnly(before, after);
                expect(ids(after)).toContain(f.rows.at(-1)!.id);
                expectAppendOnly(after, await s.step());
            } finally {
                await s.cleanup();
            }
        }, 60000);

for (const summary of [false, true])
    test(`a replay in the middle of a turn keeps the tags of the rows already sent${summary ? ", behind a summary that covers its prompt" : ""}`, async () => {
        const s = await session(77302, { tags: true });
        const { f } = s;
        try {
            f.compartment(4);
            await s.request();
            await s.step();
            if (summary) f.compartment(f.rows.length - 1);
            await s.step(900000);
            const before = await s.step();
            expect(messages(before).at(-2)).toContain("§");
            s.failNext();
            const after = await s.step();
            expect(replayed(after)).toBe(true);
            expectAppendOnly(before, after);
            expectAppendOnly(after, await s.step());
        } finally {
            await s.cleanup();
        }
    }, 60000);

test("a step whose tool call failed is replayed like any other", async () => {
    const s = await session(77308, { tags: true });
    try {
        s.f.compartment(4);
        await s.request();
        await s.step();
        const before = await s.step(10000, true);
        expect(messages(before).at(-1)).toContain("No such file");
        s.failNext();
        const after = await s.step();
        expect(replayed(after)).toBe(true);
        expectAppendOnly(before, after);
        expectAppendOnly(after, await s.step());
    } finally {
        await s.cleanup();
    }
}, 60000);

test("the host changed the row behind a failed step: the replay keeps the saved request up to that step", async () => {
    const s = await session(77309, { tags: true });
    const { f } = s;
    try {
        f.compartment(4);
        await s.request();
        f.user("Two steps, please.", 1000);
        await s.request();
        await s.step(10000, true);
        const failed = f.rows.at(-1)!.id;
        const before = await s.step();
        f.edit(f.rows.at(-1)!.id, "Changed by the host.");
        s.failNext();
        const after = await s.step();
        expect(after.error).toBeUndefined();
        expect(replayed(after)).toBe(true);
        // The failed step is an answer and its error.
        const same = ids(before).indexOf(failed) + 2;
        expect(messages(after).slice(0, same)).toEqual(messages(before).slice(0, same));
        expect(messages(after)[same]).toContain("Changed by the host.");
        expect(messages(after)).toHaveLength(same + 4);
    } finally {
        await s.cleanup();
    }
}, 60000);

/** A turn of four steps is sent; then the host changes one of its rows and the database fails. */
async function changedRow(
    s: Awaited<ReturnType<typeof session>>,
    change: (steps: string[], instruction: string) => void,
) {
    const { f } = s;
    f.compartment(4);
    await s.request();
    f.user("Four steps, please.", 1000);
    await s.request();
    const steps: string[] = [];
    let instruction = "";
    let before: Attempt | undefined;
    for (let n = 0; n < 4; n++) {
        if (n === 2) {
            f.instruction("Today's date is now: Friday.");
            instruction = f.rows.at(-1)!.id;
        }
        before = await s.step();
        steps.push(f.rows.at(-1)!.id);
    }
    change(steps, instruction);
    s.failNext();
    return { before: before!, after: await s.step(), steps };
}

for (const [name, kept, change] of [
    ["an answer", 1, (f: Fixture, steps: string[]) => f.edit(steps[1]!, "Changed by the host.")],
    [
        "an instruction row",
        2,
        (f: Fixture, _steps: string[], row: string) => f.edit(row, "Changed by the host."),
    ],
    [
        "the answer behind an instruction row",
        3,
        (f: Fixture, steps: string[]) => f.edit(steps[2]!, "Changed by the host."),
    ],
    [
        "the newest answers, replaced by another one,",
        3,
        (f: Fixture, steps: string[]) => {
            f.revertBefore(steps[2]!);
            f.respond();
        },
    ],
] as const)
    test(`the host changed ${name} behind the newest user message: the replay keeps the saved request up to there`, async () => {
        const s = await session(77303, { tags: true });
        try {
            const { before, after, steps } = await changedRow(s, (all, row) =>
                change(s.f, all, row),
            );
            expect(after.error).toBeUndefined();
            expect(replayed(after)).toBe(true);
            // Rows of the turn that stay as sent. Every step is an answer and its tool result.
            const firstStep = ids(before).indexOf(steps[0]);
            const same = firstStep + [0, 2, 4, 5][kept]!;
            expect(messages(before)[firstStep]).toContain("§");
            expect(messages(after).slice(0, same)).toEqual(messages(before).slice(0, same));
            const host = after.input.map((message) => JSON.stringify(message));
            expect(messages(after).slice(same)).toEqual(
                host.slice(host.length - (messages(after).length - same)),
            );
            expect(messages(after)[same]).not.toBe(messages(before)[same]);
            // Nothing is left out and nothing is sent twice.
            const turn = after.input.findIndex((message) => message.id === steps[0]);
            expect(messages(after).length - firstStep).toBe(host.length - turn);
        } finally {
            await s.cleanup();
        }
    }, 60000);

test("the host changed the first row behind the summary: the replay repeats the history head and sends the host's rows", async () => {
    const s = await session(77306);
    const { f } = s;
    try {
        f.compartment(4);
        await s.request();
        await s.step();
        // The summary ends behind the newest user message.
        f.compartment(f.rows.length - 1);
        await s.step(900000);
        const first = f.rows.at(-1)!.id;
        const before = await s.step();
        expect(ids(before)[HEAD_IDS.length]).toBe(first);
        f.edit(first, "Changed by the host.");
        s.failNext();
        const after = await s.step();
        expect(after.error).toBeUndefined();
        expect(replayed(after)).toBe(true);
        expect(messages(after).slice(0, 2)).toEqual(messages(before).slice(0, 2));
        const host = after.input.map((message) => JSON.stringify(message));
        const start = after.input.findIndex(({ id }) => id === first);
        expect(messages(after).slice(2)).toEqual(host.slice(start));
        expect(messages(after)[2]).toContain("Changed by the host.");
    } finally {
        await s.cleanup();
    }
}, 60000);

test("the host changed an instruction row at the very end of the saved request: everything before it stays as sent", async () => {
    const s = await session(77307, { tags: true });
    const { f } = s;
    try {
        f.compartment(4);
        await s.request();
        f.user("One step, please.", 1000);
        await s.request();
        await s.step();
        f.instruction("Today's date is now: Friday.");
        const row = f.rows.at(-1)!.id;
        const before = await s.request();
        expect(messages(before).at(-1)).toContain("Friday");
        f.edit(row, "Changed by the host.");
        s.failNext();
        const after = await s.step();
        expect(after.error).toBeUndefined();
        expect(replayed(after)).toBe(true);
        const same = messages(before).length - 1;
        expect(messages(after).slice(0, same)).toEqual(messages(before).slice(0, same));
        // The changed row, then the new step and its tool result.
        expect(messages(after)[same]).toContain("Changed by the host.");
        expect(messages(after)).toHaveLength(same + 3);
    } finally {
        await s.cleanup();
    }
}, 60000);

test("the host changed a row behind the newest user message on a model that binds thinking to its prefix: the turn is refused", async () => {
    const s = await session(77304, {
        tags: true,
        provider: "anthropic",
        model: "claude-opus-5-5",
    });
    try {
        const { after } = await changedRow(s, (steps) =>
            s.f.edit(steps[1]!, "Changed by the host."),
        );
        expect(replayed(after)).toBe(false);
        expect(String(after.error)).toContain("database is busy");
    } finally {
        await s.cleanup();
    }
}, 60000);

test("the host changed the newest user message itself: the turn is refused, as for any earlier row", async () => {
    const s = await session(77305, { tags: true });
    try {
        const { after } = await changedRow(s, () =>
            s.f.edit(s.f.rows.findLast(({ type }) => type === "user")!.id, "Changed prompt."),
        );
        expect(replayed(after)).toBe(false);
        expect(String(after.error)).toContain("database is busy");
    } finally {
        await s.cleanup();
    }
}, 60000);
