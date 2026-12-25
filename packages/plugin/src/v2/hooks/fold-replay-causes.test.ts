import { expect, spyOn, test } from "bun:test";
import { queuePendingOp } from "../../features/magic-context/storage-ops";
import { owedHostCheckpointHead } from "../../features/magic-context/storage-unserved-rewrite";
import * as channel2Cycle from "../../hooks/magic-context/channel2-cycle";
import { setCoveredInstructionSupersessionEnabledForTests } from "../fold/instruction-supersession";
import { stageManualBaseline } from "../fold/manual-baseline";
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

/** A drop is queued, a newer summary is published, and /compact replaces the head. */
async function compactedWithQueuedDrop(seed: number) {
    const f = await oc2ContextFixture(seed, options);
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
        return { f, before };
    } catch (error) {
        await f.cleanup();
        throw error;
    }
}
const queuedDrops = (f: Fixture) =>
    (
        f.db
            .prepare("SELECT COUNT(*) AS n FROM pending_ops WHERE session_id = ?")
            .get(f.session) as { n: number }
    ).n;

for (const restarts of ["none", "between the two", "after both"] as const)
    test(`a second /compact that changes no head keeps the rebuild the first one is owed (restart: ${restarts})`, async () => {
        const { f, before } = await compactedWithQueuedDrop(77106);
        const rearm = spyOn(channel2Cycle, "rearmChannel2AfterCoverageAdvancingHardFold");
        try {
            if (restarts === "between the two") await f.restart();
            await f.nativeFold(3, 0, "", "manual");
            if (restarts === "after both") await f.restart();
            const after = await step(f);
            expect(messages(after)[0]).not.toBe(messages(before)[0]);
            expect(permitted(after)).toBe(true);
            expect(queuedDrops(f)).toBe(0);
            // The rebuild knows how far the head the provider had reached, so
            // reminders start over for the newly summarized rows.
            expect(rearm.mock.calls.at(-1)?.[0]).toMatchObject({
                previousCoverage: 0,
                currentCoverage: 1,
            });
            expectAppendOnly(after, await step(f));
            await f.restart();
            expectAppendOnly(after, await step(f));
        } finally {
            rearm.mockRestore();
            await f.cleanup();
        }
    }, 60000);

test("a head another process committed goes out with its rebuild, once", async () => {
    const f = await oc2ContextFixture(77107, options);
    try {
        f.compartment(4);
        await f.pass();
        const before = await step(f);
        // Only the store tells this process of a /compact another one answered.
        stageManualBaseline(f.db, f.session, () => {
            f.db
                .prepare(
                    "UPDATE session_meta SET cached_m0_bytes = CAST(REPLACE(CAST(cached_m0_bytes AS TEXT), 'Review history 0', 'Rewritten history') AS BLOB) WHERE session_id = ?",
                )
                .run(f.session);
            return "";
        }).commit();
        f.compartment(10);
        const { tag } = f.db
            .prepare("SELECT tag_number AS tag FROM tags WHERE session_id = ? AND message_id = ?")
            .get(f.session, `${f.rows[13]!.id}:p0`) as { tag: number };
        queuePendingOp(f.db, f.session, tag, "drop");
        const next = await step(f);
        expect(messages(next)[0]).toContain("Rewritten history");
        expect(messages(before)[0]).not.toContain("Rewritten history");
        expect(permitted(next)).toBe(true);
        expect(queuedDrops(f)).toBe(0);
        expect(next.bytes).toContain("Review history 1");
        expect(ids(next)).not.toContain(f.rows[10]!.id);
        expect(ids(next)).toContain(f.rows[11]!.id);
        expect(owedHostCheckpointHead(f.db, f.session)).toBeUndefined();
        expectAppendOnly(next, await step(f));
        await f.restart();
        expectAppendOnly(next, await step(f));
    } finally {
        await f.cleanup();
    }
}, 60000);

test("a summary published between a manual fold and a restart lands in the rebuild the fold is owed", async () => {
    const { f } = await compactedWithQueuedDrop(77108);
    try {
        f.compartment(16);
        await f.restart();
        const after = await step(f);
        expect(permitted(after)).toBe(true);
        expect(after.bytes).toContain("Review history 2");
        expect(ids(after)).not.toContain(f.rows[16]!.id);
        expectAppendOnly(after, await step(f));
    } finally {
        await f.cleanup();
    }
}, 60000);

test("a manual fold in a subagent, whose requests carry no head, starts no rebuild", async () => {
    const f = await oc2ContextFixture(77109, options);
    try {
        f.raw
            .prepare("UPDATE session_v2 SET parent_id = 'ses-fixture-parent' WHERE id = ?")
            .run(f.session);
        await f.pass();
        f.compartment(4);
        await f.nativeFold(3, 0, "", "manual");
        await step(f);
        expect(owedHostCheckpointHead(f.db, f.session)).toBeDefined();
        const before = await step(f);
        const after = await step(f);
        expectAppendOnly(before, after);
        expect(after.logs.join("\n")).not.toContain("host checkpoint head:");
    } finally {
        await f.cleanup();
    }
}, 60000);

test("a manual fold that changes no head keeps the covered rows an older release still sends", async () => {
    const f = await oc2ContextFixture(77110, options);
    try {
        const [first, second] = [0, 1].map((n) => replaceCodeModeCatalog([`CATALOG_${n}`]));
        // That release left a retired row out only until a summary covered it.
        setCoveredInstructionSupersessionEnabledForTests(false);
        f.compartment(4);
        f.instruction(first!, catalog);
        await f.pass();
        await f.nativeFold(3, 0, "");
        await step(f);
        // Changed and changed back: the next fold renders the same system prompt.
        f.instruction(second!, catalog);
        f.instruction(first!, catalog);
        expect((await step(f, 900000)).bytes).not.toContain("CATALOG_1");
        f.compartment(f.rows.length - 1);
        // A changed system prompt renders every summary into the head, so the fold finds it current.
        f.setSystem("Changed system prompt.");
        await step(f);
        await step(f);
        const before = await step(f);
        expect(before.bytes).toContain("CATALOG_1");
        setCoveredInstructionSupersessionEnabledForTests(true);
        await f.restart();
        await f.nativeFold(3, 0, "", "manual");
        expectAppendOnly(before, await step(f));
        const rebuilt = await step(f, 900000);
        expect(permitted(rebuilt)).toBe(true);
        expect(rebuilt.bytes).not.toContain("CATALOG_1");
    } finally {
        setCoveredInstructionSupersessionEnabledForTests(true);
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

test("a covered instruction row is not taken for a retired newer row with the same text, so it stays out after the next fold", async () => {
    const problems = await runFuzzSession({
        seed: 20269,
        signed: true,
        ops: [
            { op: "fold", kept: 0 },
            { op: "instruction", catalog: 1 },
            { op: "pass", hot: false },
            { op: "instruction", catalog: 0 },
            { op: "compartment", back: 1 },
            { op: "instruction", catalog: 1 },
            { op: "instruction", catalog: 0 },
            { op: "native", manual: true, recent: false },
            { op: "pass", hot: false },
            { op: "native", manual: false, recent: false },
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
