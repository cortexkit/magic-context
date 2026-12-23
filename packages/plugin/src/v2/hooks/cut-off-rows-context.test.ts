import { describe, expect, spyOn, test } from "bun:test";
import { getPendingOps, queuePendingOp } from "../../features/magic-context/storage-ops";
import * as cutOff from "../fold/cut-off-rows";
import { realOldRelease, selectRelease } from "./__tests__/legacy-record.fixture";
import {
    installBusyAdmission,
    lkgEvents,
    oc2ContextFixture,
    replayDifference,
} from "./__tests__/oc2-context.fixture";
import type { V2Message } from "./types";

// The provider can end a stream in the middle of an answer. OpenCode stores what
// arrived, answers again in a new row, and from 2.3.0 on never sends the
// unfinished part (issue 1175). Magic Context renders the rows a host checkpoint
// hides from the store; these tests drive the real context hook over such rows.

type Fixture = Awaited<ReturnType<typeof oc2ContextFixture>>;
type Pass = Awaited<ReturnType<Fixture["pass"]>>;

const KEPT = "NOTE_BEFORE_THE_CALL_THAT_RAN";
const HALF = "HALF_A_SENTENCE_BEFORE_THE_CUT";
const ONLY = "ONLY_TEXT_OF_AN_ANSWER_CUT_OFF";
const TRACES = [HALF, ONLY, "cut-call", "only-call", "Connection closed"];
const traces = (value: unknown) => {
    const bytes = JSON.stringify(value);
    return TRACES.filter((trace) => bytes.includes(trace));
};

const error = { type: "provider.transport", message: "Connection closed" };
const neverRan = (id: string) => ({
    type: "tool",
    id,
    name: "read",
    time: { created: 1, completed: 2 },
    state: { status: "error", input: {}, content: [], error },
});
const ranCall = {
    type: "tool",
    id: "ran-call",
    name: "read",
    time: { created: 1, ran: 1, completed: 2 },
    state: {
        status: "completed",
        input: { path: "a.md" },
        content: [{ type: "text", text: "contents of a.md" }],
    },
};

/** Two answers the provider cut off, each answered again: one after a call that ran, one before. */
function cutOffAnswers(f: Fixture, thinking?: { signature: string }) {
    const partly = f.respondStored({
        error,
        finish: "error",
        content: [
            { type: "text", text: KEPT },
            ranCall,
            { type: "text", text: HALF },
            neverRan("cut-call"),
        ],
    });
    f.respond();
    f.user("go on", 1000);
    const wholly = f.respondStored({
        error,
        finish: "error",
        content: [{ type: "text", text: ONLY }, neverRan("only-call")],
    });
    f.respondStored({
        finish: "stop",
        content: [
            ...(thinking
                ? [
                      {
                          type: "reasoning",
                          text: "SIGNED_THINKING",
                          native: thinking,
                          time: { created: 1, completed: 2 },
                      },
                  ]
                : []),
            { type: "text", text: "the answer of the second try" },
        ],
    });
    f.user("thanks", 1000);
    return { partly, wholly };
}

/** The conversation in a request: everything but Magic Context's own head and the checkpoint. */
const conversation = (f: Fixture, messages: readonly V2Message[]) => {
    const rows = new Set(f.rows.map((row) => row.id));
    return messages.filter((message) => message.role === "tool" || rows.has(message.id ?? ""));
};

/**
 * Run `act` with the release before the record existed: rows are restored whole,
 * nothing is recorded and nothing is taken out. With MC_OLD_RELEASE_ROOT set, a
 * checkout of an older release does it itself.
 */
async function withOldRelease<T>(f: Fixture, act: () => Promise<T>): Promise<T> {
    if (realOldRelease) {
        await selectRelease(f, true);
        await f.restart();
        try {
            return await act();
        } finally {
            await selectRelease(f, false);
            await f.restart();
        }
    }
    const old = spyOn(cutOff, "hostLeavesOutCutOffParts").mockReturnValue(false);
    try {
        await f.restart();
        return await act();
    } finally {
        old.mockRestore();
        await f.restart();
    }
}

const options = {
    area: "issue-1175",
    instructions: false,
    temporal: false,
    cacheTtl: "1h",
    appVersion: "2.6.7" as string | undefined,
};
const permitted = (pass: Pass) =>
    pass.logs.some((line) => /rewrite permission: allowed=true/.test(line));

/** The next request, on a pass that rebuilds the prefix because the system prompt changed. */
async function rebuild(f: Fixture) {
    f.setSystem("Review the isolated project with a changed system prompt.");
    f.user("after the change", 1000);
    const pass = await f.pass();
    expect(permitted(pass)).toBe(true);
    return pass;
}

/** `later` serves everything `earlier` served, byte for byte, and only adds to its end. */
function expectSamePrefix(later: Pass, earlier: Pass) {
    expect(JSON.stringify(later.draft.system)).toBe(JSON.stringify(earlier.draft.system));
    const served = earlier.draft.messages.map((message) => JSON.stringify(message));
    expect(
        later.draft.messages.slice(0, served.length).map((message) => JSON.stringify(message)),
    ).toEqual(served);
}

/** A session with published history, and its context hook. */
async function using<T>(
    seed: number,
    overrides: Partial<NonNullable<Parameters<typeof oc2ContextFixture>[1]>>,
    act: (f: Fixture) => Promise<T>,
) {
    const f = await oc2ContextFixture(seed, { ...options, ...overrides });
    try {
        f.compartment(4);
        return await act(f);
    } finally {
        await f.cleanup();
    }
}

for (const kind of ["manual", "idle"] as const)
    test(
        `a ${kind} checkpoint leaves the conversation as the host sent it`,
        () =>
            using(kind === "manual" ? 11750 : 11751, {}, async (f) => {
                await f.pass();
                cutOffAnswers(f);
                const before = await f.pass();
                expect(traces(before.draft.messages)).toEqual([]);
                expect(before.bytes).toContain(KEPT);
                await f.nativeFold(3, 0, "", kind === "manual" ? "manual" : undefined);
                const after = await f.pass();
                expect(conversation(f, after.draft.messages)).toEqual(
                    conversation(f, before.draft.messages),
                );
                // A new process renders every row from the store.
                await f.restart();
                const restarted = await f.pass();
                expect(conversation(f, restarted.draft.messages)).toEqual(
                    conversation(f, before.draft.messages),
                );
            }),
        60000,
    );

test(
    "a host before 2.3.0 sends the parts itself, and a checkpoint keeps them",
    () =>
        using(11752, { appVersion: "2.0.22" }, async (f) => {
            await f.pass();
            cutOffAnswers(f);
            const before = await f.pass();
            expect(traces(before.draft.messages)).toEqual(TRACES);
            await f.nativeFold(3, 0, "", "manual");
            const after = await f.pass();
            expect(conversation(f, after.draft.messages)).toEqual(
                conversation(f, before.draft.messages),
            );
            const rebuilt = await rebuild(f);
            expect(traces(rebuilt.draft.messages)).toEqual(TRACES);
        }),
    60000,
);

/** A session an earlier release compacted: the parts are in requests already sent. */
async function compactedByOldRelease(
    f: Fixture,
    { thinking, admitted = true }: { thinking?: { signature: string }; admitted?: boolean } = {},
) {
    const sent = await withOldRelease(f, async () => {
        await f.pass();
        const ids = cutOffAnswers(f, thinking);
        await f.pass();
        // Without an admission record the rows come back on a separate path.
        if (admitted) await f.nativeFold(3, 0, "", "manual");
        else await f.fold(0);
        await f.pass();
        f.respond();
        f.user("one more", 1000);
        return { ...ids, pass: await f.pass() };
    });
    expect(traces(sent.pass.draft.messages)).toEqual(TRACES);
    return sent;
}

/** What a request holds of the partly kept answer, as text and calls. */
const answer = (pass: Pass, id: string) =>
    pass.draft.messages
        .find((message) => message.id === id)
        ?.content.map((part) => String(part.text ?? part.id).replace(/^(§\d+§ )+/, ""));

describe("a session an earlier release compacted", () => {
    for (const [name, seed, provider, model, admitted] of [
        ["OpenAI", 11753, "openai", "gpt-4.1", true],
        ["Anthropic", 11754, "anthropic", "claude-sonnet-4-5", true],
        ["no admission record", 11764, "openai", "gpt-4.1", false],
    ] as const)
        test(
            `keeps its request until a rebuild and is clean from then on (${name})`,
            () =>
                using(seed, { provider, model }, async (f) => {
                    const sent = await compactedByOldRelease(f, { admitted });
                    for (let turn = 0; turn < 2; turn++) {
                        const next = await f.pass();
                        expect(permitted(next)).toBe(false);
                        expectSamePrefix(next, sent.pass);
                        f.respond();
                        f.user(`turn ${turn}`, 1000);
                        await f.restart();
                    }
                    const rebuilt = await rebuild(f);
                    expect(traces(rebuilt.draft.messages)).toEqual([]);
                    expect(answer(rebuilt, sent.partly)).toEqual([KEPT, "ran-call"]);
                    expect(rebuilt.draft.messages.some(({ id }) => id === sent.wholly)).toBe(false);
                    // The next requests repeat it, in this process and in a new one.
                    const again = await f.pass();
                    expect(permitted(again)).toBe(false);
                    expect(again.bytes).toBe(rebuilt.bytes);
                    f.respond();
                    f.user("and on", 1000);
                    await f.restart();
                    expectSamePrefix(await f.pass(), rebuilt);
                }),
            60000,
        );

    // Claude 5.1 and later bind a signed block to every byte in front of it. A changed
    // system prompt invalidates all of them anyway; under pressure alone, the removed
    // parts are the only edit in front of the block.
    for (const cause of ["a changed system prompt", "pressure alone"] as const)
        test(
            `keeps signed thinking in place, and has none behind a removed part (${cause})`,
            () =>
                using(
                    cause === "pressure alone" ? 11755 : 11763,
                    { provider: "anthropic", model: "claude-fable-5-2" },
                    async (f) => {
                        const sent = await compactedByOldRelease(f, {
                            thinking: { signature: "bound-to-its-prefix" },
                        });
                        expect(sent.pass.bytes).toContain("bound-to-its-prefix");
                        const next = await f.pass();
                        expect(permitted(next)).toBe(false);
                        expectSamePrefix(next, sent.pass);
                        let rebuilt: Pass;
                        if (cause === "pressure alone") {
                            f.respond(1, 900000);
                            f.user("under pressure", 1000);
                            rebuilt = await f.pass();
                            expect(permitted(rebuilt)).toBe(true);
                        } else rebuilt = await rebuild(f);
                        expect(traces(rebuilt.draft.messages)).toEqual([]);
                        expect(rebuilt.bytes).toContain("the answer of the second try");
                        expect(rebuilt.bytes).not.toContain("bound-to-its-prefix");
                        await f.restart();
                        expectSamePrefix(await f.pass(), rebuilt);
                    },
                ),
            60000,
        );

    test(
        "keeps what was recorded when the host is put back and upgraded again",
        () =>
            using(11756, {}, async (f) => {
                await compactedByOldRelease(f);
                const rebuilt = await rebuild(f);
                expect(traces(rebuilt.draft.messages)).toEqual([]);
                for (const version of ["2.2.7", "2.6.7"]) {
                    f.setAppVersion(version);
                    await f.restart();
                    expect((await f.pass()).bytes).toBe(rebuilt.bytes);
                }
            }),
        60000,
    );

    test(
        "stays whole when only the host is upgraded, until a rebuild",
        () =>
            using(11757, { appVersion: "2.2.7" }, async (f) => {
                await f.pass();
                cutOffAnswers(f);
                await f.pass();
                await f.nativeFold(3, 0, "", "manual");
                const sent = await f.pass();
                expect(traces(sent.draft.messages)).toEqual(TRACES);
                f.setAppVersion("2.6.7");
                await f.restart();
                expect((await f.pass()).bytes).toBe(sent.bytes);
                expect(traces((await rebuild(f)).draft.messages)).toEqual([]);
            }),
        60000,
    );

    test(
        "a checkpoint made on the new host stays as sent when the host is put back",
        () =>
            using(11758, {}, async (f) => {
                await f.pass();
                cutOffAnswers(f);
                await f.pass();
                await f.nativeFold(3, 0, "", "manual");
                const sent = await f.pass();
                f.setAppVersion("2.0.22");
                await f.restart();
                expect((await f.pass()).bytes).toBe(sent.bytes);
                expect(traces((await rebuild(f)).draft.messages)).toEqual([]);
            }),
        60000,
    );

    test(
        "forgets the removal once a summary covers the rows",
        () =>
            using(11759, {}, async (f) => {
                await compactedByOldRelease(f);
                await rebuild(f);
                const trimmed = () =>
                    cutOff
                        .cutOffSpans(f.db, f.session)
                        .filter(({ rendering }) => rendering === "trimmed");
                expect(trimmed()).toHaveLength(1);
                // Covers only a part of the rows: the removal is still needed.
                f.compartment(10);
                await f.nativeFold(3, 0, "", "manual");
                expect(traces((await f.pass()).draft.messages)).toEqual([]);
                expect(trimmed()).toHaveLength(1);
                f.compartment(f.rows.length - 1);
                f.respond();
                f.user("and on", 1000);
                await f.nativeFold(3, 0, "", "manual");
                const covered = await f.pass();
                expect(traces(covered.draft.messages)).toEqual([]);
                expect(trimmed()).toEqual([]);
                expectSamePrefix(await f.pass(), covered);
            }),
        60000,
    );

    // Older releases could end a summary on such an answer.
    for (const covered of [true, false])
        test(
            `a summary that ends ${covered ? "after" : "inside"} the last cut-off answer ${covered ? "ends" : "keeps"} the removal`,
            () =>
                using(covered ? 11765 : 11766, {}, async (f) => {
                    const sent = await compactedByOldRelease(f);
                    await rebuild(f);
                    const trimmed = () =>
                        cutOff
                            .cutOffSpans(f.db, f.session)
                            .some(({ rendering }) => rendering === "trimmed");
                    expect(trimmed()).toBe(true);
                    const last = f.rows.findIndex((row) => row.id === sent.wholly);
                    f.compartment(last, covered ? undefined : 0);
                    f.setSystem("Review the isolated project with one more change.");
                    const summarized = await f.pass();
                    expect(permitted(summarized)).toBe(true);
                    expect(summarized.bytes).not.toContain(KEPT);
                    expect(traces(summarized.draft.messages)).toEqual([]);
                    expect(trimmed()).toBe(!covered);
                    await f.restart();
                    expect((await f.pass()).bytes).toBe(summarized.bytes);
                }),
            60000,
        );

    test(
        "retires the tags of the removed parts and the drops queued on them",
        () =>
            using(11760, {}, async (f) => {
                const sent = await compactedByOldRelease(f);
                const tags = () =>
                    f.db
                        .prepare(
                            `SELECT tag_number AS tag, message_id AS id, status FROM tags
                         WHERE session_id=? AND (message_id LIKE ? OR message_id LIKE ? OR tool_owner_message_id IN (?, ?))
                         ORDER BY tag_number`,
                        )
                        .all(
                            f.session,
                            `${sent.partly}:%`,
                            `${sent.wholly}:%`,
                            sent.partly,
                            sent.wholly,
                        ) as Array<{ tag: number; id: string; status: string }>;
                const status = (id: string) => tags().find((tag) => tag.id === id)?.status;
                const removed = [`${sent.partly}:p2`, "cut-call", `${sent.wholly}:p0`, "only-call"];
                const kept = [`${sent.partly}:p0`, "ran-call"];
                for (const id of [...removed, ...kept])
                    expect([id, status(id)]).toEqual([id, "active"]);
                queuePendingOp(
                    f.db,
                    f.session,
                    tags().find((tag) => tag.id === `${sent.partly}:p2`)!.tag,
                    "drop",
                );
                // A pass that may not rebuild leaves both alone.
                expectSamePrefix(await f.pass(), sent.pass);
                expect(getPendingOps(f.db, f.session)).toHaveLength(1);
                const rebuilt = await rebuild(f);
                expect(traces(rebuilt.draft.messages)).toEqual([]);
                for (const id of removed)
                    expect([id, status(id) === "active"]).toEqual([id, false]);
                for (const id of kept) expect([id, status(id)]).toEqual([id, "active"]);
                expect(getPendingOps(f.db, f.session)).toEqual([]);
                const count = tags().length;
                expect((await f.pass()).bytes).toBe(rebuilt.bytes);
                expect(tags()).toHaveLength(count);
            }),
        60000,
    );

    test(
        "asks side questions and replays a busy store without the removed parts",
        () =>
            using(11761, {}, async (f) => {
                await compactedByOldRelease(f);
                const busy = installBusyAdmission();
                try {
                    const rebuilt = await rebuild(f);
                    expect(traces((await f.generate("a side question")).messages)).toEqual([]);
                    // The saved request is the rebuilt one first, then one that repeats it.
                    for (const saved of [rebuilt, await f.pass()]) {
                        busy.state.busyNext = true;
                        const replay = await f.attempt();
                        expect(replay.error).toBeUndefined();
                        expect(lkgEvents(replay.logs)).toContain("lkg_replay");
                        expect(replayDifference(replay, saved, saved.inputIds.at(-1)!)).toBeNull();
                    }
                } finally {
                    busy.restore();
                }
            }),
        60000,
    );

    test(
        "replays a busy store with the parts before the rebuild",
        () =>
            using(11762, {}, async (f) => {
                await compactedByOldRelease(f);
                // A saved request is only replayed in the process that sent it.
                const sent = await f.pass();
                const busy = installBusyAdmission();
                try {
                    expect(traces(sent.draft.messages)).toEqual(TRACES);
                    busy.state.busyNext = true;
                    const replay = await f.attempt();
                    expect(replay.error).toBeUndefined();
                    expect(lkgEvents(replay.logs)).toContain("lkg_replay");
                    expect(replayDifference(replay, sent, sent.inputIds.at(-1)!)).toBeNull();
                } finally {
                    busy.restore();
                }
            }),
        60000,
    );
});
