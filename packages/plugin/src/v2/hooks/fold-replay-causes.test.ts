import { expect, test } from "bun:test";
import { queuePendingOp } from "../../features/magic-context/storage-ops";
import { replaceCodeModeCatalog } from "./__tests__/code-mode-catalog.fixture";
import { runFuzzSession } from "./__tests__/fold-replay-fuzz";
import { drainLastGoodSaves, oc2ContextFixture } from "./__tests__/oc2-context.fixture";
import { HEAD_IDS } from "./payload";

// What the first requests after a host fold may change. A pass without rebuild
// permission repeats the last request byte for byte and only adds to it.

const options = {
    area: "fold-replay-causes",
    instructions: false,
    temporal: false,
    cacheTtl: "never",
    instructionEpochs: true,
};
type Fixture = Awaited<ReturnType<typeof oc2ContextFixture>>;
type Pass = Awaited<ReturnType<Fixture["pass"]>>;

const permitted = (pass: Pass) => pass.logs.join("\n").includes("rewrite permission: allowed=true");
const messages = (pass: Pass) => pass.draft.messages.map((message) => JSON.stringify(message));
const ids = (pass: Pass) => pass.draft.messages.map((message) => message.id);

/** The next step of a running turn: the model answered, no user wrote anything. */
async function step(f: Fixture, inputTokens = 10000) {
    f.respond(1, inputTokens);
    const pass = await f.pass();
    await drainLastGoodSaves();
    return pass;
}

function expectAppendOnly(before: Pass, after: Pass) {
    expect(permitted(after)).toBe(false);
    expect(messages(after).slice(0, messages(before).length)).toEqual(messages(before));
    expect(after.draft.system).toEqual(before.draft.system);
}

for (const kind of ["automatic", "before the row", "manual"] as const) {
    test(`a fold (${kind}) inside a turn whose only user message is summarized keeps the history head`, async () => {
        const f = await oc2ContextFixture(77101, options);
        try {
            f.compartment(4);
            await f.pass();
            await step(f);
            await step(f);
            // The summary covers the turn's user message; only answers follow it.
            f.compartment(f.rows.findLastIndex((row) => row.type === "user") + 1);
            const before = await step(f, 900000);
            expect(permitted(before)).toBe(true);
            expect(before.draft.messages.slice(2).every(({ role }) => role === "assistant")).toBe(
                true,
            );
            if (kind === "before the row") await f.fold(0);
            else await f.nativeFold(3, 0, "", kind === "manual" ? "manual" : undefined);
            const folded = await step(f);
            expect(ids(folded).slice(0, 2)).toEqual([...HEAD_IDS]);
            expect(folded.bytes).toContain("Review history 1");
            if (!permitted(folded)) expectAppendOnly(before, folded);
            expectAppendOnly(folded, await step(f));
        } finally {
            await f.cleanup();
        }
    }, 60000);
}

const catalog = { notice: "instructions", instructionSources: ["core/codemode"] };

test("a manual fold that changes no head keeps a superseded instruction row until a pass may rebuild", async () => {
    const f = await oc2ContextFixture(77102, options);
    try {
        const [first, second] = [0, 1].map((n) => replaceCodeModeCatalog([`CATALOG_${n}`]));
        f.compartment(4);
        f.instruction(first!, catalog);
        await f.pass();
        await f.nativeFold(3, 0, "", "manual");
        await step(f);
        // Changed and changed back: the host renders the same system prompt.
        f.instruction(second!, catalog);
        f.instruction(first!, catalog);
        const before = await step(f);
        expect(before.bytes).toContain("CATALOG_1");
        await f.nativeFold(3, 0, "", "manual");
        const folded = await step(f);
        expectAppendOnly(before, folded);
        await f.restart();
        const restarted = await step(f);
        expectAppendOnly(folded, restarted);
        const rebuilt = await step(f, 900000);
        expect(permitted(rebuilt)).toBe(true);
        expect(rebuilt.bytes).not.toContain("CATALOG_1");
        expectAppendOnly(rebuilt, await step(f));
    } finally {
        await f.cleanup();
    }
}, 60000);

test("a summary published after a manual fold cuts no row before a pass may render it", async () => {
    const f = await oc2ContextFixture(77103, options);
    try {
        f.compartment(4);
        await f.pass();
        await f.nativeFold(3, 0, "");
        const before = await step(f);
        await f.nativeFold(3, 0, "", "manual");
        f.compartment(12);
        const held = await step(f);
        expectAppendOnly(before, held);
        expect(held.bytes).not.toContain("Review history 1");
        const rebuilt = await step(f, 900000);
        expect(permitted(rebuilt)).toBe(true);
        expect(rebuilt.bytes).toContain("Review history 1");
        expect(ids(rebuilt)).not.toContain(f.rows[12]!.id);
        expect(ids(rebuilt)).toContain(f.rows[13]!.id);
    } finally {
        await f.cleanup();
    }
}, 60000);

test("a restart between a manual fold and the next request keeps the rebuild queued drops ride on", async () => {
    const f = await oc2ContextFixture(77104, options);
    const queued = () =>
        (
            f.db
                .prepare("SELECT COUNT(*) AS n FROM pending_ops WHERE session_id = ?")
                .get(f.session) as { n: number }
        ).n;
    try {
        f.compartment(4);
        await f.pass();
        f.compartment(10);
        const { tag } = f.db
            .prepare("SELECT tag_number AS tag FROM tags WHERE session_id = ? AND message_id = ?")
            .get(f.session, `${f.rows[13]!.id}:p0`) as { tag: number };
        queuePendingOp(f.db, f.session, tag, "drop");
        const before = await step(f);
        await f.nativeFold(3, 0, "", "manual");
        await f.restart();
        const after = await step(f);
        // The fold replaced the history head: the provider's cache is lost anyway.
        expect(messages(after)[0]).not.toBe(messages(before)[0]);
        expect(permitted(after)).toBe(true);
        expect(queued()).toBe(0);
        expectAppendOnly(after, await step(f));
        // The debt is paid once: another restart starts no second rebuild.
        await f.restart();
        const last = await step(f);
        expect(permitted(last)).toBe(false);
    } finally {
        await f.cleanup();
    }
}, 60000);

test("an instruction row the summary covers is not sent again as a second copy of a newer row with the same text", async () => {
    const problems = await runFuzzSession({
        seed: 1565,
        signed: true,
        ops: [
            { op: "instruction", catalog: 0 },
            { op: "compartment", back: 1 },
            { op: "instruction", catalog: 1 },
            { op: "pass", hot: true },
            { op: "instruction", catalog: 0 },
            { op: "native", manual: true, recent: false },
            { op: "instruction", catalog: 1 },
            { op: "instruction", catalog: 0 },
            { op: "pass", hot: true },
            { op: "instruction", catalog: 1 },
            { op: "compartment", back: 2 },
            { op: "native", manual: true, recent: false },
            { op: "compartment", back: 0 },
            { op: "instruction", catalog: 0 },
            { op: "instruction", catalog: 1 },
            { op: "pass", hot: true },
            { op: "native", manual: false, recent: true },
            { op: "pass", hot: false },
        ],
    });
    expect(problems).toEqual([]);
}, 60000);

test("an instruction row one manual fold left out stays out after the next one, once the summary covers it", async () => {
    const problems = await runFuzzSession({
        seed: 1782,
        signed: false,
        ops: [
            { op: "native", manual: false, recent: false },
            { op: "compartment", back: 3 },
            { op: "instruction", catalog: 0 },
            { op: "instruction", catalog: 1 },
            { op: "pass", hot: false },
            { op: "answer" },
            { op: "pass", hot: false },
            { op: "native", manual: true, recent: false },
            { op: "instruction", catalog: 0 },
            { op: "compartment", back: 3 },
            { op: "fold", kept: 3 },
            { op: "pass", hot: true },
            { op: "native", manual: true, recent: true },
            { op: "pass", hot: false },
        ],
    });
    expect(problems).toEqual([]);
}, 60000);

test("the fixture's host sends its checkpoint and only the rows written after it", async () => {
    const f = await oc2ContextFixture(77105, options);
    try {
        f.compartment(4);
        await f.pass();
        await f.fold(3);
        f.user("After the checkpoint.", 1000);
        const pass = await f.pass();
        expect(pass.inputIds).toEqual([f.checkpoint!.id as string, f.rows.at(-1)!.id]);
    } finally {
        await f.cleanup();
    }
}, 60000);
