import { afterEach, expect, spyOn, test } from "bun:test";
import { clearCachedM0M1 } from "../../features/magic-context/storage-meta-shared";
import { queuePendingOp } from "../../features/magic-context/storage-ops";
import * as helpers from "../../hooks/magic-context/transform-message-helpers";
import * as postprocess from "../../hooks/magic-context/transform-postprocess-phase";
import {
    drainLastGoodSaves,
    installTransientFailure,
    oc2ContextFixture,
} from "./__tests__/oc2-context.fixture";
import * as channel2 from "./channel2";
import * as missingHead from "./missing-history-head";
import { HEAD_IDS } from "./payload";

// Older releases sent requests without the history head while no user message
// was left behind the summaries. The first request after the update puts the
// head back: a first render of that prefix, with everything a rebuild brings.

const options = {
    area: "missing-history-head",
    instructions: false,
    temporal: false,
    cacheTtl: "never",
};
type Options = Parameters<typeof oc2ContextFixture>[1];
type Fixture = Awaited<ReturnType<typeof oc2ContextFixture>>;
type Pass = Pick<Awaited<ReturnType<Fixture["pass"]>>, "draft" | "logs">;

const recognised = "the last request went out without the history head";
const spies: { mockRestore(): void }[] = [];
afterEach(() => {
    for (const spy of spies.splice(0)) spy.mockRestore();
});

/** Serve like the releases that found the session only on a user message. */
function oldRelease() {
    spies.push(
        spyOn(helpers, "findSessionId").mockImplementation((messages) => {
            const user = messages.findLast(
                ({ info }) => info.role === "user" && typeof info.sessionID === "string",
            );
            return (user?.info.sessionID as string | undefined) ?? null;
        }),
        spyOn(missingHead, "lastRequestLackedHistoryHead").mockReturnValue(false),
    );
}
async function update(f: Fixture) {
    for (const spy of spies.splice(0)) spy.mockRestore();
    await f.restart();
}

const log = (pass: Pass) => pass.logs.join("\n");
const permitted = (pass: Pass) => log(pass).includes("rewrite permission: allowed=true");
const messages = (pass: Pass) => pass.draft.messages.map((message) => JSON.stringify(message));
const hasHead = (pass: Pass) => pass.draft.messages[0]?.id === HEAD_IDS[0];

function expectAppendOnly(before: Pass, after: Pass) {
    expect(permitted(after)).toBe(false);
    expect(log(after)).not.toContain(recognised);
    expect(messages(after).slice(0, messages(before).length)).toEqual(messages(before));
}

/** One step of the turn: a tool call and its result, after signed thinking when `thinking` is given. */
function answer(f: Fixture, inputTokens = 10000, thinking?: string) {
    const step = f.rows.length;
    f.respondStored({
        content: [
            ...(thinking === undefined
                ? []
                : [{ type: "reasoning", text: thinking, native: { signature: "signed" } }]),
            { type: "text", text: `Step ${step}` },
            {
                type: "tool",
                id: `call-${step}`,
                name: "read",
                state: {
                    status: "completed",
                    input: { path: `file-${step}` },
                    content: [{ type: "text", text: `Contents of file ${step}` }],
                },
            },
        ],
        finish: "tool-calls",
        tokens: { input: inputTokens, output: 50, reasoning: 0, cache: { read: 0, write: 0 } },
    });
}
async function step(f: Fixture, inputTokens?: number, thinking?: string) {
    answer(f, inputTokens, thinking);
    const pass = await f.pass();
    await drainLastGoodSaves();
    return pass;
}

/**
 * One long turn: the summaries come to cover its only user message, then the
 * host folds. Returns the last request before the fold; it had the head.
 */
async function foldInLongTurn(f: Fixture, thinking?: string) {
    f.compartment(4);
    await f.pass();
    await step(f, undefined, thinking);
    f.compartment(f.rows.findLastIndex((row) => row.type === "user") + 1);
    await step(f, 900000, thinking);
    const before = await step(f, undefined, thinking);
    await f.nativeFold(3, 0, "");
    return before;
}

/** The same turn on an older release, stopped after two requests without the head. */
async function updatedFixture(seed: number, thinking?: string, more?: Options) {
    const f = await oc2ContextFixture(seed, { ...options, ...more });
    try {
        await foldInLongTurn(f, thinking);
        oldRelease();
        expect(hasHead(await step(f, undefined, thinking))).toBe(false);
        const last = await step(f, thinking && 211_000, thinking);
        expect(hasHead(last)).toBe(false);
        if (thinking) expect(messages(last).join()).toContain(thinking);
        await update(f);
        return { f, last };
    } catch (error) {
        await f.cleanup();
        throw error;
    }
}

for (const next of ["the running turn", "a new prompt"]) {
    test(`the first request after the update puts the head back (${next}), and queued drops land with it`, async () => {
        const { f } = await updatedFixture(77201);
        try {
            const kept = f.rows.at(-1)!;
            answer(f);
            if (next === "a new prompt") f.user("Go on after the update.", 1000);
            // A drop needs a tag, and the older release tagged no row it sent without the head.
            const { tag, id } = f.db
                .prepare(
                    "SELECT tag_number AS tag, message_id AS id FROM tags WHERE session_id = ? AND type = 'message' ORDER BY tag_number DESC LIMIT 1",
                )
                .get(f.session) as { tag: number; id: string };
            queuePendingOp(f.db, f.session, tag, "drop");
            const first = await f.pass();
            await drainLastGoodSaves();
            expect(log(first)).toContain(recognised);
            expect(hasHead(first)).toBe(true);
            expect(permitted(first)).toBe(true);
            expect(first.draft.messages.some((message) => message.id === kept.id)).toBe(true);
            const dropped = first.draft.messages.find(
                (message) => message.id === id.replace(/:p\d+$/, ""),
            );
            expect(JSON.stringify(dropped)).toContain("[dropped");
            const second = await step(f);
            expectAppendOnly(first, second);
            await f.restart();
            expectAppendOnly(second, await step(f));
        } finally {
            await f.cleanup();
        }
    }, 60000);
}

const thinking = `SIGNED ${"Weighing the next step carefully. ".repeat(420)}`;
for (const [model, bound] of [
    ["claude-opus-5-5", true],
    ["claude-sonnet-4-5", false],
] as const) {
    test(`the returning head ${bound ? "takes signed thinking bound to the old bytes along" : "leaves signed thinking no bytes are bound to"} (${model})`, async () => {
        const { f } = await updatedFixture(77202, thinking, {
            provider: "anthropic",
            model,
            limit: { context: 302_000 },
        });
        try {
            const first = await step(f, 211_000, thinking);
            expect(hasHead(first)).toBe(true);
            expect(permitted(first)).toBe(true);
            // The newest answer: signed behind the request without the head.
            // Any rebuild takes the thinking of the steps before it, on every
            // model, once no user message opens their turn.
            const newest = first.draft.messages.find(({ id }) => id === f.rows.at(-1)!.id);
            expect(newest?.content.some((part) => part.type === "reasoning")).toBe(!bound);
            expectAppendOnly(first, await step(f, 211_000, thinking));
        } finally {
            await f.cleanup();
        }
    }, 60000);
}

for (const [at, restart, model] of [
    ["after it saved its tags", false, "claude-opus-5-5"],
    ["after it saved its tags", true, "claude-opus-5-5"],
    ["after it saved its tags", true, "claude-sonnet-4-5"],
    ["after the transform", false, "claude-opus-5-5"],
    ["after the transform", true, "claude-opus-5-5"],
] as const)
    test(`a pass refused ${at}${restart ? ", then a restart," : ""} is followed by the same request and no second rebuild (${model})`, async () => {
        const bound = { provider: "anthropic", model };
        const run = async (refuse: boolean) => {
            const { f } = await updatedFixture(77203, thinking, bound);
            try {
                answer(f);
                if (refuse) {
                    const fail = () => {
                        throw new Error("the pass ends here");
                    };
                    const spy =
                        at === "after the transform"
                            ? spyOn(channel2, "deliverPendingChannel2").mockImplementationOnce(fail)
                            : spyOn(postprocess, "runPostTransformPhase").mockImplementationOnce(
                                  fail,
                              );
                    try {
                        expect((await f.attempt()).error).toBeDefined();
                    } finally {
                        spy.mockRestore();
                    }
                    if (restart) await f.restart();
                }
                const first = await f.pass();
                await drainLastGoodSaves();
                const second = await step(f);
                return { first, second };
            } finally {
                await f.cleanup();
            }
        };
        const expected = await run(false);
        const actual = await run(true);
        expect(hasHead(expected.first)).toBe(true);
        expect(actual.first.bytes).toBe(expected.first.bytes);
        // Once a pass went through the transform, its rebuild is paid for.
        expect(permitted(actual.first)).toBe(at === "after it saved its tags");
        if (model === "claude-opus-5-5") expect(actual.first.bytes).not.toContain(thinking);
        expectAppendOnly(actual.first, actual.second);
        expect(actual.second.bytes).toBe(expected.second.bytes);
    }, 60000);

test("a session with a user message behind the summaries sends the same bytes across the update", async () => {
    const f = await oc2ContextFixture(77204, options);
    try {
        f.compartment(4);
        await f.pass();
        oldRelease();
        await f.nativeFold(3, 0, "");
        await step(f);
        const before = await step(f);
        expect(hasHead(before)).toBe(true);
        await update(f);
        expectAppendOnly(before, await step(f));
    } finally {
        await f.cleanup();
    }
}, 60000);

test("an update right after the fold, before any request without the head, changes nothing", async () => {
    const f = await oc2ContextFixture(77205, options);
    try {
        const before = await foldInLongTurn(f);
        await f.restart();
        const after = await step(f);
        expect(hasHead(after)).toBe(true);
        expectAppendOnly(before, after);
    } finally {
        await f.cleanup();
    }
}, 60000);

test("without ctx_reduce every row is still tagged, so a restart in the long turn changes nothing", async () => {
    const f = await oc2ContextFixture(77206, options);
    try {
        await foldInLongTurn(f);
        await step(f);
        const before = await step(f);
        expect(log(before)).toContain("ctxReduce=false");
        await f.restart();
        expectAppendOnly(before, await step(f));
    } finally {
        await f.cleanup();
    }
}, 60000);

test("a subagent, which gets no history head, sends the same bytes across the update", async () => {
    const f = await oc2ContextFixture(77207, options);
    try {
        f.raw
            .prepare("UPDATE session_v2 SET parent_id = 'ses-fixture-parent' WHERE id = ?")
            .run(f.session);
        await f.pass();
        oldRelease();
        await f.nativeFold(3, 0, "");
        await step(f);
        const before = await step(f);
        expect(hasHead(before)).toBe(false);
        await update(f);
        expectAppendOnly(before, await step(f));
    } finally {
        await f.cleanup();
    }
}, 60000);

test("with compaction off no row is tagged and the head still replays unchanged", async () => {
    const f = await oc2ContextFixture(77208, {
        ...options,
        configOverrides: { compaction: { enabled: false } },
    });
    try {
        const asked = spyOn(missingHead, "lastRequestLackedHistoryHead");
        spies.push(asked);
        await f.pass();
        await f.hostFold("The host's own summary.", 0);
        await step(f);
        const before = await step(f);
        const { n } = f.db
            .prepare("SELECT COUNT(*) AS n FROM tags WHERE session_id = ?")
            .get(f.session) as { n: number };
        expect(n).toBe(0);
        await f.restart();
        expectAppendOnly(before, await step(f));
        expect(asked).not.toHaveBeenCalled();
    } finally {
        await f.cleanup();
    }
}, 60000);

test("a turn of tool steps without text is known by the tags of its calls, also behind an unfinished one", async () => {
    const f = await oc2ContextFixture(77211, options);
    const call = (status: "completed" | "running") =>
        f.respondStored({
            content: [
                {
                    type: "tool",
                    id: `call-${f.rows.length}`,
                    name: "read",
                    state: {
                        status,
                        input: { path: "file" },
                        ...(status === "completed"
                            ? { content: [{ type: "text", text: "Contents" }] }
                            : {}),
                    },
                },
            ],
            finish: "tool-calls",
        });
    try {
        await foldInLongTurn(f);
        await step(f);
        call("completed");
        const finished = await f.pass();
        await drainLastGoodSaves();
        await f.restart();
        const known = await step(f);
        expectAppendOnly(finished, known);
        // The host was stopped inside this call; nothing tags it.
        call("running");
        const unfinished = await f.pass();
        await drainLastGoodSaves();
        await f.restart();
        expectAppendOnly(unfinished, await step(f));
    } finally {
        await f.cleanup();
    }
}, 60000);

test("a fold right after a request replayed from the last good one, whose new row has no tag, changes nothing", async () => {
    const f = await oc2ContextFixture(77212, options);
    const transient = installTransientFailure();
    try {
        f.compartment(4);
        await f.pass();
        await step(f);
        f.compartment(f.rows.findLastIndex((row) => row.type === "user"));
        await step(f, 900000);
        await step(f);
        transient.state.failNext = true;
        const replayed = await step(f);
        expect(log(replayed)).toContain("lkg_replay_served");
        expect(hasHead(replayed)).toBe(true);
        await f.nativeFold(3, 0, "");
        expectAppendOnly(replayed, await step(f));
    } finally {
        transient.restore();
        await f.cleanup();
    }
}, 60000);

test("a request without tags counts as sent without the head only when nothing else explains it", async () => {
    const f = await oc2ContextFixture(77210, options);
    const row = (id: string, role: "user" | "assistant") => ({
        id,
        role,
        content: [{ type: "text", text: id }],
    });
    const lacked = (...messages: ReturnType<typeof row>[]) =>
        missingHead.lastRequestLackedHistoryHead(f.db, f.session, messages);
    const sent = row("sent", "assistant");
    const reply = row("answer", "assistant");
    try {
        // No stored head yet.
        expect(lacked(sent, reply)).toBe(false);
        f.compartment(4);
        await f.pass();
        expect(lacked(sent, reply)).toBe(true);
        // A prompt the provider has not seen does not count, one it has seen does.
        expect(lacked(sent, reply, row("new", "user"))).toBe(true);
        expect(lacked(row("old", "user"), sent, reply)).toBe(false);
        // Text that is only a copied tag mark gets no tag, so the row before it decides.
        // A lone section sign counts as such a mark, as in the requests already sent.
        for (const text of ["§12§", "§"]) {
            const mark = { ...sent, id: "mark", content: [{ type: "text", text }] };
            expect(lacked(mark, reply)).toBe(false);
        }
        // Nothing was sent since the fold.
        expect(lacked(reply)).toBe(false);
        const tagged = row(f.rows.findLast(({ type }) => type === "assistant")!.id, "assistant");
        expect(lacked(sent, tagged, reply)).toBe(false);
        f.db.prepare("UPDATE session_meta SET is_subagent = 1 WHERE session_id = ?").run(f.session);
        expect(lacked(sent, reply)).toBe(false);
    } finally {
        await f.cleanup();
    }
}, 60000);

test("a session Magic Context never rendered a head for gets an ordinary first render", async () => {
    const f = await oc2ContextFixture(77209, options);
    try {
        await foldInLongTurn(f);
        // Nothing this plugin knows about the session is left but its summaries.
        clearCachedM0M1(f.db, f.session);
        f.db.prepare("DELETE FROM tags WHERE session_id = ?").run(f.session);
        await f.restart();
        const first = await step(f);
        expect(log(first)).not.toContain(recognised);
        expect(log(first)).toContain("first_render=true");
        expect(hasHead(first)).toBe(true);
        expectAppendOnly(first, await step(f));
    } finally {
        await f.cleanup();
    }
}, 60000);
