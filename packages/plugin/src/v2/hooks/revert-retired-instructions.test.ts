import { expect, test } from "bun:test";
import {
    readReplayEnvelope,
    updateReplayDocument,
} from "../../features/magic-context/storage-replay-document";
import { markHostInstructionRow } from "../../hooks/magic-context/host-served-rows";
import type { MessageLike } from "../../hooks/magic-context/tag-messages";
import {
    liveRetiredInstructionThrough,
    reclaimInstructionRows,
} from "../fold/instruction-supersession";
import { isLocalCheckpoint } from "../fold/native-replay";
import { seedV2ForkFromParent } from "../fork-inheritance";
import { V2StoreReader } from "../store-reader";
import {
    addCodeModeEntries,
    renderCodeModeCatalog,
    replaceCodeModeCatalog,
} from "./__tests__/code-mode-catalog.fixture";
import { admittedRecord } from "./__tests__/legacy-record.fixture";
import { type Oc2ContextFixture, oc2ContextFixture } from "./__tests__/oc2-context.fixture";

// A retired instruction update row stays out of every request for as long as
// the row exists, including after a committed revert deletes the checkpoint
// that had taken it over (OpenCode 2.0.22 and 2.1.0 then send every surviving
// update row again).

type Event = {
    type: string;
    data: Record<string, unknown>;
    durable?: { aggregateID: string; seq: number };
};

function eventBus() {
    const queue: Array<{ event: Event; handled: () => void }> = [];
    let wake: (() => void) | undefined;
    return {
        emit: (event: Event) =>
            new Promise<void>((handled) => {
                queue.push({ event, handled });
                wake?.();
            }),
        async *stream({ signal }: { signal: AbortSignal }) {
            while (!signal.aborted) {
                const next = queue.shift();
                if (next) {
                    yield next.event;
                    next.handled();
                    continue;
                }
                await new Promise<void>((resolve) => {
                    wake = resolve;
                    signal.addEventListener("abort", resolve, { once: true });
                });
                wake = undefined;
            }
        },
    };
}

const code = { notice: "instructions", instructionSources: ["core/codemode"] };
const oldCatalog = replaceCodeModeCatalog(["OLD_CATALOG"]);
const newCatalog = replaceCodeModeCatalog(["NEW_CATALOG"]);
const throughKey = "instructionSupersessionThrough";

type Served = Awaited<ReturnType<Oc2ContextFixture["pass"]>>;

const systemTexts = (served: Served) =>
    served.draft.messages
        .filter((message) => message.role === "system")
        .flatMap((message) => message.content.map((part) => part.text ?? ""));

const storedThrough = (f: Oc2ContextFixture) => readReplayEnvelope(f.db, f.session)[throughKey];

/**
 * The session from the original report: `OLD` is retired while live (the newer full
 * catalog `NEW` restates it), a manual checkpoint takes `OLD` over, and the
 * next pass that may rewrite the prompt retires `NEW` and prunes `OLD`'s id.
 * `target` is a user row after both updates and before the checkpoint.
 * With `targetFirst`, the target is a user row before both updates instead.
 */
async function checkpointedSession(seed: number, targetFirst = false) {
    const bus = eventBus();
    const f = await oc2ContextFixture(seed, {
        area: "revert-retired-instructions",
        instructions: false,
        temporal: false,
        cacheTtl: "never",
        host: "2.1.0",
        eventStream: bus.stream,
    });
    let current = renderCodeModeCatalog(["INITIAL_CATALOG"]);
    const system = () => [
        { type: "text" as const, text: "Base instructions." },
        { type: "text" as const, text: current },
    ];
    const pass = () =>
        f.pass((draft) => {
            draft.model.limit = { context: 302000 };
            draft.system = system();
        });
    // The host's draft once the checkpoint row is gone: every surviving row,
    // instruction updates included, after a fresh baseline.
    const passWithoutCheckpoint = () =>
        f.pass((draft) => {
            draft.model.limit = { context: 302000 };
            draft.messages = f.rows.map((row) => ({
                ...(row.type === "system" ? {} : { id: row.id }),
                role: row.type,
                content: [{ type: "text" as const, text: row.text }],
                ...(row.type === "user" ? { metadata: {} } : {}),
            }));
            draft.system = system();
        });
    f.compartment(4);
    await pass();
    f.respond();
    let target: string | undefined;
    if (targetFirst) {
        f.user("A turn to revert.", 1000);
        target = f.rows.at(-1)!.id;
        f.respond();
    }
    f.instruction(oldCatalog, code);
    const oldID = f.rows.at(-1)!.id;
    f.user("A turn using the first catalog.", 1000);
    await pass();
    f.respond(1, 260000); // near the window: the next pass may rewrite the prompt
    f.instruction(newCatalog, code);
    const newID = f.rows.at(-1)!.id;
    f.user("Keep reviewing.", 1000);
    expect(systemTexts(await pass())).toEqual([newCatalog]);
    f.respond();
    if (!targetFirst) {
        f.user("A turn to revert.", 1000);
        target = f.rows.at(-1)!.id;
        f.respond();
    }
    await pass();
    const checkpointID = await f.nativeFold(3, 0, "", "manual");
    const checkpointMessage = structuredClone(f.checkpoint!);
    current = renderCodeModeCatalog(["NEW_CATALOG"]);
    f.user("Continue after the checkpoint.", 1000);
    const afterCheckpoint = await pass(); // retires NEW and prunes OLD's id
    const seqs = new Map(f.rows.map((row) => [row.id, row.seq]));
    // Rows a revert deletes keep the seq they had.
    const seqOf = (id: string) => seqs.get(id) ?? f.rows.find((row) => row.id === id)!.seq;
    const checkpointSeq = (
        f.raw.prepare("SELECT seq FROM session_message WHERE id = ?").get(checkpointID) as {
            seq: number;
        }
    ).seq;
    /** Stage and commit a revert to `to`, as the host does. */
    const revert = async (
        to: string,
        options: { stage?: boolean; durable?: boolean; deleteCheckpoint?: string | false } = {},
    ) => {
        const { stage = true, durable = false, deleteCheckpoint = checkpointID } = options;
        // The host's event counter is above every row it ever wrote.
        const commitSeq =
            Math.max(
                checkpointSeq,
                ...f.rows.map((row) => row.seq),
                ...(
                    f.raw
                        .prepare("SELECT seq FROM session_message WHERE session_id = ?")
                        .all(f.session) as Array<{ seq: number }>
                ).map((row) => row.seq),
            ) + 1;
        if (stage)
            await bus.emit({
                type: "session.revert.staged",
                data: { sessionID: f.session, revert: { messageID: to } },
            });
        f.revertBefore(to);
        if (deleteCheckpoint)
            f.raw.prepare("DELETE FROM session_message WHERE id = ?").run(deleteCheckpoint);
        await bus.emit({
            type: "session.revert.committed",
            data: { sessionID: f.session, to },
            ...(durable ? { durable: { aggregateID: f.session, seq: commitSeq } } : {}),
        });
    };
    return {
        f,
        bus,
        pass,
        passWithoutCheckpoint,
        revert,
        afterCheckpoint,
        target: target!,
        oldID,
        newID,
        seqOf,
        checkpointSeq,
        checkpointMessage,
        system,
        setCurrent: (text: string) => {
            current = text;
        },
    };
}

/** Put the last stored row at `seq`, as a host store migration that reseeded the counter can. */
function moveLastRow(f: Oc2ContextFixture, seq: number) {
    const row = f.rows.at(-1)!;
    row.seq = seq;
    f.raw.prepare("UPDATE session_message SET seq = ? WHERE id = ?").run(seq, row.id);
}

test("a revert across a checkpoint on a pass without permission serves neither retired update and changes the request first at the revert target", async () => {
    const s = await checkpointedSession(34101);
    try {
        const targetIndex = s.afterCheckpoint.draft.messages.findIndex(
            (message) => message.id === s.target,
        );
        expect(targetIndex).toBeGreaterThan(0);
        await s.revert(s.target);
        s.f.user("After the revert.", 1000);
        const served = await s.passWithoutCheckpoint();
        expect(served.logs.some((line) => line.includes("rewrite permission: allowed=false"))).toBe(
            true,
        );
        expect(JSON.stringify(served.draft.system)).toContain("NEW_CATALOG");
        expect(systemTexts(served)).not.toContain(oldCatalog);
        expect(systemTexts(served)).not.toContain(newCatalog);
        const before = s.afterCheckpoint.draft.messages.map((message) => JSON.stringify(message));
        const after = served.draft.messages.map((message) => JSON.stringify(message));
        const firstChange = after.findIndex((message, index) => message !== before[index]);
        expect(firstChange).toBe(targetIndex);
        // Nothing before the checkpoint was served after it, so the first pass
        // after it covered every row before it; the revert lowered that to
        // the last row it kept.
        const kept = s.f.rows.filter((row) => row.seq < s.seqOf(s.target));
        expect(storedThrough(s.f)).toEqual({
            session: s.f.session,
            through: Math.max(...kept.map((row) => row.seq)),
        });
    } finally {
        await s.f.cleanup();
    }
}, 60000);

test("an instruction update written after a revert across a checkpoint is served", async () => {
    const s = await checkpointedSession(34102);
    try {
        await s.revert(s.target);
        s.f.user("After the revert.", 1000);
        const later = replaceCodeModeCatalog(["LATER_CATALOG"]);
        s.f.instruction(later, code);
        expect(s.f.rows.at(-1)!.seq).toBeGreaterThan(s.checkpointSeq);
        s.f.user("Continue with the later catalog.", 1000);
        expect(systemTexts(await s.passWithoutCheckpoint())).toEqual([later]);
    } finally {
        await s.f.cleanup();
    }
}, 60000);

test("ids a later checkpoint takes over raise the retired seq, and a revert across that checkpoint serves neither update", async () => {
    const s = await checkpointedSession(34108);
    try {
        const old2 = replaceCodeModeCatalog(["OLD2_CATALOG"]);
        const new2 = replaceCodeModeCatalog(["NEW2_CATALOG"]);
        s.f.respond();
        s.f.instruction(old2, code);
        const old2ID = s.f.rows.at(-1)!.id;
        s.f.user("A turn using the second old catalog.", 1000);
        await s.pass();
        s.f.respond(1, 260000); // near the window: the next pass may rewrite the prompt
        s.f.instruction(new2, code);
        s.f.user("Keep reviewing the second catalog.", 1000);
        expect(systemTexts(await s.pass())).toEqual([new2]);
        s.f.respond();
        s.f.user("A second turn to revert.", 1000);
        const target = s.f.rows.at(-1)!.id;
        s.f.respond();
        await s.pass();
        const checkpointID = await s.f.nativeFold(3, 0, "", "manual");
        s.setCurrent(renderCodeModeCatalog(["NEW2_CATALOG"]));
        s.f.user("Continue after the second checkpoint.", 1000);
        await s.pass(); // retires NEW2 and prunes OLD2's id
        const old2Seq = s.f.rows.find((row) => row.id === old2ID)!.seq;
        expect(storedThrough(s.f)).toEqual({ session: s.f.session, through: old2Seq });
        await s.revert(target, { deleteCheckpoint: checkpointID });
        s.f.user("After the revert.", 1000);
        // The host's draft: the first checkpoint, then every row after it.
        const served = await s.f.pass((draft) => {
            draft.model.limit = { context: 302000 };
            draft.messages = [
                structuredClone(s.checkpointMessage),
                ...s.f.rows
                    .filter((row) => row.seq > s.checkpointSeq)
                    .map((row) => ({
                        ...(row.type === "system" ? {} : { id: row.id }),
                        role: row.type,
                        content: [{ type: "text" as const, text: row.text }],
                        ...(row.type === "user" ? { metadata: {} } : {}),
                    })),
            ];
            draft.system = s.system();
        });
        expect(served.logs.some((line) => line.includes("rewrite permission: allowed=false"))).toBe(
            true,
        );
        expect(systemTexts(served)).not.toContain(old2);
        expect(systemTexts(served)).not.toContain(new2);
    } finally {
        await s.f.cleanup();
    }
}, 60000);

test("a revert that crosses no checkpoint keeps serving the update rows that were never retired", async () => {
    const s = await checkpointedSession(34103);
    try {
        const deltas = [addCodeModeEntries(["First delta"]), addCodeModeEntries(["Second delta"])];
        s.f.respond();
        s.f.instruction(deltas[0]!, code);
        s.f.user("A turn with the first delta.", 1000);
        expect(systemTexts(await s.pass())).toEqual([deltas[0]!]);
        s.f.respond();
        s.f.instruction(deltas[1]!, code);
        s.f.user("A turn to revert after both deltas.", 1000);
        const target = s.f.rows.at(-1)!.id;
        expect(systemTexts(await s.pass())).toEqual(deltas);
        s.f.respond();
        s.f.user("A turn the revert removes.", 1000);
        await s.pass();
        const through = storedThrough(s.f);
        expect(through).toEqual({ session: s.f.session, through: s.checkpointSeq - 1 });
        await s.revert(target, { deleteCheckpoint: false });
        expect(storedThrough(s.f)).toEqual(through);
        s.f.user("After the revert.", 1000);
        const served = await s.pass();
        expect(systemTexts(served)).toEqual(deltas);
    } finally {
        await s.f.cleanup();
    }
}, 60000);

test("a committed revert lowers the retired seq to the last kept row, so an update at a reused seq is served", async () => {
    // The target precedes both updates, so the stored seq lies past it.
    const s = await checkpointedSession(34104, true);
    try {
        const targetSeq = s.seqOf(s.target);
        expect(s.checkpointSeq - 1).toBeGreaterThan(targetSeq);
        const lastKept = Math.max(
            ...s.f.rows.filter((row) => row.seq < targetSeq).map((row) => row.seq),
        );
        await s.revert(s.target);
        expect(storedThrough(s.f)).toEqual({ session: s.f.session, through: lastKept });
        // A host store migration seeds the counter from the last kept row, so
        // the next rows reuse the deleted rows' seqs.
        s.f.user("After the revert.", 1000);
        moveLastRow(s.f, targetSeq);
        const reused = replaceCodeModeCatalog(["REUSED_CATALOG"]);
        s.f.instruction(reused, code);
        moveLastRow(s.f, targetSeq + 1);
        expect(targetSeq + 1).toBeLessThanOrEqual(s.checkpointSeq - 1);
        s.f.user("Continue with the reused catalog.", 1000);
        moveLastRow(s.f, targetSeq + 2);
        expect(systemTexts(await s.passWithoutCheckpoint())).toEqual([reused]);
    } finally {
        await s.f.cleanup();
    }
}, 60000);

test("a commit whose stage was not seen takes the last kept row from the commit event's seq", async () => {
    const s = await checkpointedSession(34105, true);
    try {
        const targetSeq = s.seqOf(s.target);
        const lastKept = Math.max(
            ...s.f.rows.filter((row) => row.seq < targetSeq).map((row) => row.seq),
        );
        await s.revert(s.target, { stage: false, durable: true });
        expect(storedThrough(s.f)).toEqual({ session: s.f.session, through: lastKept });
        s.f.user("After the revert.", 1000);
        moveLastRow(s.f, targetSeq);
        const reused = replaceCodeModeCatalog(["REUSED_CATALOG"]);
        s.f.instruction(reused, code);
        moveLastRow(s.f, targetSeq + 1);
        expect(targetSeq + 1).toBeLessThanOrEqual(s.checkpointSeq - 1);
        s.f.user("Continue with the reused catalog.", 1000);
        moveLastRow(s.f, targetSeq + 2);
        expect(systemTexts(await s.passWithoutCheckpoint())).toEqual([reused]);
    } finally {
        await s.f.cleanup();
    }
}, 60000);

test("a session pruned without a retired seq gets one from its checkpoint without changing the request", async () => {
    const s = await checkpointedSession(34106);
    try {
        const unchanged = await s.pass();
        // The replay document as 0.49.98 to 0.49.100 left it: OLD's id
        // pruned, and no retired seq.
        updateReplayDocument(s.f.db, s.f.session, (doc) => {
            delete doc[throughKey];
            return true;
        });
        expect(storedThrough(s.f)).toBeUndefined();
        const first = await s.pass();
        expect(first.bytes).toBe(unchanged.bytes);
        expect(storedThrough(s.f)).toEqual({
            session: s.f.session,
            through: s.checkpointSeq - 1,
        });
        await s.revert(s.target);
        s.f.user("After the revert.", 1000);
        const served = await s.passWithoutCheckpoint();
        expect(systemTexts(served)).not.toContain(oldCatalog);
        expect(systemTexts(served)).not.toContain(newCatalog);
    } finally {
        await s.f.cleanup();
    }
}, 60000);

test("a retired seq written for another session is never applied", async () => {
    const s = await checkpointedSession(34107);
    try {
        // A fork seeded from its parent copies the parent's replay document;
        // the parent's seq space is not the fork's.
        const foreign = { session: "ses-parent", through: 1_000_000 };
        updateReplayDocument(s.f.db, s.f.session, (doc) => {
            doc[throughKey] = foreign;
            return true;
        });
        await s.revert(s.target);
        s.f.user("After the revert.", 1000);
        const served = await s.passWithoutCheckpoint();
        // Only the id still stored (NEW) is left out; the copied value retires nothing.
        expect(systemTexts(served)).toEqual([oldCatalog]);
        expect(storedThrough(s.f)).toEqual(foreign);
    } finally {
        await s.f.cleanup();
    }
}, 60000);

const storedValue = `json_extract(NEW.trailing_blank_decisions, '$.${throughKey}.through')`;
const previousValue = `json_extract(OLD.trailing_blank_decisions, '$.${throughKey}.through')`;

/**
 * Make every replay-document write of this session that matches `when` lose
 * its compare-and-swap (the update changes nothing), and count the attempts.
 * Returns the counter and a function that stops the losses.
 */
function failWrites(f: Oc2ContextFixture, when: string) {
    f.db.exec(`CREATE TEMP TABLE IF NOT EXISTS lost_writes(n INTEGER);
        CREATE TEMP TRIGGER lose_write BEFORE UPDATE OF trailing_blank_decisions ON session_meta
        WHEN NEW.session_id = '${f.session}' AND (${when})
        BEGIN INSERT INTO lost_writes VALUES (1); SELECT RAISE(IGNORE); END`);
    return {
        attempts: () =>
            (f.db.prepare("SELECT COUNT(*) AS n FROM lost_writes").get() as { n: number }).n,
        stop: () => f.db.exec("DROP TRIGGER lose_write"),
    };
}

test("a revert whose lowering cannot be saved still serves an update at a reused seq, and a later pass saves the lowering", async () => {
    const s = await checkpointedSession(34109, true);
    try {
        const targetSeq = s.seqOf(s.target);
        const lastKept = Math.max(
            ...s.f.rows.filter((row) => row.seq < targetSeq).map((row) => row.seq),
        );
        const before = storedThrough(s.f);
        const lost = failWrites(s.f, `${storedValue} < ${previousValue}`);
        await s.revert(s.target);
        expect(lost.attempts()).toBe(5);
        expect(storedThrough(s.f)).toEqual(before);
        // A host store migration reseeds the counter from the last kept row.
        s.f.user("After the revert.", 1000);
        moveLastRow(s.f, targetSeq);
        const fresh = addCodeModeEntries(["FRESH_AFTER_LOST_WRITE"]);
        s.f.instruction(fresh, code);
        moveLastRow(s.f, targetSeq + 1);
        s.f.user("Use the fresh entry.", 1000);
        moveLastRow(s.f, targetSeq + 2);
        // The write still fails at this pass's start; the value kept in
        // memory applies anyway.
        expect(systemTexts(await s.passWithoutCheckpoint())).toEqual([fresh]);
        expect(storedThrough(s.f)).toEqual(before);
        expect(liveRetiredInstructionThrough(s.f.db, s.f.session)).toBe(lastKept);
        const failures = s.f
            .sessionLogs()
            .filter((line) => line.includes("kept lowered in memory until saved"));
        expect(failures).toHaveLength(1);
        lost.stop();
        expect(systemTexts(await s.passWithoutCheckpoint())).toEqual([fresh]);
        expect(storedThrough(s.f)).toEqual({ session: s.f.session, through: lastKept });
    } finally {
        await s.f.cleanup();
    }
}, 60000);

test("a failed write of the value taken from the checkpoint never refuses a pass, and a later pass writes it once", async () => {
    const s = await checkpointedSession(34110);
    try {
        const baseline = await s.pass();
        updateReplayDocument(s.f.db, s.f.session, (doc) => {
            delete doc[throughKey];
            return true;
        });
        const lost = failWrites(s.f, `${previousValue} IS NULL AND ${storedValue} IS NOT NULL`);
        // The host's own draft, unlike the passes above: this pass runs the
        // whole transform, which tries to write the value.
        const bytes = (served: Awaited<ReturnType<typeof s.f.attempt>>) =>
            JSON.stringify({ system: served.draft.system, messages: served.draft.messages });
        const first = await s.f.attempt();
        expect(first.error).toBeUndefined();
        expect(lost.attempts()).toBeGreaterThan(0);
        const second = await s.f.attempt();
        expect(second.error).toBeUndefined();
        expect(bytes(second)).toBe(bytes(first));
        expect(storedThrough(s.f)).toBeUndefined();
        expect(
            s.f
                .sessionLogs()
                .filter((line) => line.includes("value from the checkpoint not saved")),
        ).toHaveLength(1);
        lost.stop();
        s.f.db.exec(`CREATE TEMP TABLE initial_writes(n INTEGER);
            CREATE TEMP TRIGGER count_initial BEFORE UPDATE OF trailing_blank_decisions ON session_meta
            WHEN NEW.session_id = '${s.f.session}' AND ${previousValue} IS NULL AND ${storedValue} IS NOT NULL
            BEGIN INSERT INTO initial_writes VALUES (1); END`);
        expect((await s.pass()).bytes).toBe(baseline.bytes);
        expect(storedThrough(s.f)).toEqual({ session: s.f.session, through: s.checkpointSeq - 1 });
        expect((await s.pass()).bytes).toBe(baseline.bytes);
        expect(
            (s.f.db.prepare("SELECT COUNT(*) AS n FROM initial_writes").get() as { n: number }).n,
        ).toBe(1);
    } finally {
        await s.f.cleanup();
    }
}, 60000);

test("rows only the retired seq covers are not listed again by id in a later checkpoint's record", async () => {
    const f = await oc2ContextFixture(34111, {
        area: "revert-retired-instructions",
        instructions: false,
        temporal: false,
        cacheTtl: "never",
        host: "2.1.0",
    });
    let current = renderCodeModeCatalog(["INITIAL_CATALOG"]);
    const pass = () =>
        f.pass((draft) => {
            draft.model.limit = { context: 302000 };
            draft.system = [
                { type: "text", text: "Base instructions." },
                { type: "text", text: current },
            ];
        });
    const ids = async () => (await admittedRecord(f))?.replay.retiredInstructionIDs ?? [];
    const stored = () => readReplayEnvelope(f.db, f.session).instructionSupersession as string[];
    try {
        f.compartment(4);
        await pass();
        f.respond();
        // Entries added to the catalog: no later row restates them, so only a
        // checkpoint retires them.
        const entries: string[] = [];
        for (let i = 0; i < 5; i++) {
            f.instruction(addCodeModeEntries([`Entry ${i}`]), code);
            entries.push(f.rows.at(-1)!.id);
        }
        f.user("Use the entries.", 1000);
        await pass();
        f.respond();
        await pass();
        await f.nativeFold(3, 0, "", "manual");
        current = renderCodeModeCatalog(["AFTER_FIRST"]);
        f.user("After the first checkpoint.", 1000);
        await pass(); // the first checkpoint's pass retires the entries by id
        expect(stored()).toEqual(expect.arrayContaining(entries));
        f.instruction(addCodeModeEntries(["Later entry"]), code);
        const later = f.rows.at(-1)!.id;
        f.user("Use the later entry.", 1000);
        await pass();
        f.respond();
        await pass();
        await f.nativeFold(3, 0, "", "manual"); // lists the entries, still in the set
        expect(await ids()).toEqual(expect.arrayContaining(entries));
        current = renderCodeModeCatalog(["AFTER_SECOND"]);
        f.user("After the second checkpoint.", 1000);
        await pass(); // retires the later entry and prunes the entries' ids
        expect(stored()).toEqual([later]);
        expect(liveRetiredInstructionThrough(f.db, f.session)).toBeGreaterThanOrEqual(
            Math.max(...entries.map((id) => f.rows.find((row) => row.id === id)!.seq)),
        );
        f.respond();
        await pass();
        await f.nativeFold(3, 0, "", "manual");
        // The stored seq keeps the entries retired; the record lists only what
        // the set holds.
        const listed = await ids();
        for (const id of entries) expect(listed).not.toContain(id);
        expect(stored()).toEqual([later]);
        current = renderCodeModeCatalog(["AFTER_THIRD"]);
        f.user("After the third checkpoint.", 1000);
        const served = await pass();
        for (const id of entries) {
            const text = f.rows.find((row) => row.id === id)!.text;
            expect(
                served.draft.messages.some((message) =>
                    message.content.some((part) => part.text === text),
                ),
            ).toBe(false);
        }
    } finally {
        await f.cleanup();
    }
}, 60000);

test("a provider-native checkpoint gives no retired seq, so a later request that carries the rows before it serves them as before", async () => {
    const f = await oc2ContextFixture(34112, {
        area: "revert-retired-instructions",
        instructions: false,
        temporal: false,
        cacheTtl: "never",
        host: "2.0.22",
    });
    const notice = "The project instructions changed: a rule kept by no later row.";
    try {
        f.compartment(4);
        await f.pass();
        f.respond();
        f.instruction(notice, {
            notice: "instructions",
            instructionSources: ["project/AGENTS.md"],
        });
        for (let turn = 0; turn < 3; turn++) {
            f.user(`Turn ${turn}.`, 60000);
            await f.pass();
            f.respond();
        }
        // The host compacts with the provider's own compaction: Magic Context
        // supplied nothing, and the checkpoint's window restates nothing.
        f.providerFold(2);
        f.user("After the provider checkpoint.", 60000);
        const inWindow = await f.pass();
        expect(inWindow.bytes).not.toContain(notice);
        f.respond();
        expect(storedThrough(f)).toBeUndefined();
        f.user("A request with the whole history.", 60000);
        const whole = await f.pass((draft) => {
            draft.messages = f.rows.map((row) => ({
                ...(row.type === "system" ? {} : { id: row.id }),
                role: row.type,
                content: [{ type: "text" as const, text: row.text }],
                ...(row.type === "user" ? { metadata: {} } : {}),
            }));
        });
        expect(whole.logs.some((line) => line.includes("rewrite permission: allowed=false"))).toBe(
            true,
        );
        expect(whole.input.some((m) => m.content.some((part) => part.text === notice))).toBe(true);
        expect(whole.bytes).toContain(notice);
        expect(storedThrough(f)).toBeUndefined();
    } finally {
        await f.cleanup();
    }
}, 60000);

test("a reclaim built before a committed revert neither raises the retired seq nor prunes ids when saved after it", async () => {
    const s = await checkpointedSession(34113, true);
    try {
        const targetSeq = s.seqOf(s.target);
        const lastKept = Math.max(
            ...s.f.rows.filter((row) => row.seq < targetSeq).map((row) => row.seq),
        );
        const newSeq = s.seqOf(s.newID);
        expect(newSeq).toBeGreaterThanOrEqual(targetSeq);
        // What a pass read before the commit: the checkpoint has taken the
        // newer catalog row (`s.newID`) over, and the pass retires one more row.
        const row = {
            id: "retired-by-the-pass",
            session_id: s.f.session,
            type: "system",
            seq: s.checkpointSeq + 50,
            data: { text: "x", metadata: code },
        };
        const message = {
            info: {},
            parts: [{ type: "text", text: "x" }],
        } as unknown as MessageLike;
        markHostInstructionRow(message.info, row as never);
        const reclaim = reclaimInstructionRows(
            s.f.db,
            s.f.session,
            [message],
            true,
            new Map([[s.newID, newSeq]]),
            [],
            s.checkpointSeq + 100,
        );
        expect(reclaim.hasDecisions).toBe(true);
        await s.revert(s.target);
        expect(liveRetiredInstructionThrough(s.f.db, s.f.session)).toBe(lastKept);
        expect(updateReplayDocument(s.f.db, s.f.session, (doc) => reclaim.record(doc))).toBe(true);
        reclaim.markRetired();
        reclaim.settle?.();
        expect(liveRetiredInstructionThrough(s.f.db, s.f.session)).toBe(lastKept);
        expect(storedThrough(s.f)).toEqual({ session: s.f.session, through: lastKept });
        // The pass's own decision is recorded; the ids it would have pruned stay.
        const ids = readReplayEnvelope(s.f.db, s.f.session).instructionSupersession;
        expect(ids).toContain(row.id);
        expect(ids).toContain(s.newID);
    } finally {
        await s.f.cleanup();
    }
}, 60000);

test("a reclaim built before a committed revert writes no value from the checkpoint the revert deleted", async () => {
    const s = await checkpointedSession(34114, true);
    try {
        updateReplayDocument(s.f.db, s.f.session, (doc) => {
            delete doc[throughKey];
            return true;
        });
        const reclaim = reclaimInstructionRows(
            s.f.db,
            s.f.session,
            [],
            false,
            new Map(),
            [],
            s.checkpointSeq,
            undefined,
            s.checkpointSeq,
        );
        await s.revert(s.target);
        reclaim.markRetired();
        reclaim.settle?.();
        expect(storedThrough(s.f)).toBeUndefined();
    } finally {
        await s.f.cleanup();
    }
}, 60000);

test("a fork whose parent has no retired seq takes its own from its copied local checkpoint", async () => {
    const s = await checkpointedSession(34115);
    const reader = new V2StoreReader(process.env.OPENCODE_DB!);
    try {
        updateReplayDocument(s.f.db, s.f.session, (doc) => {
            delete doc[throughKey];
            return true;
        });
        const child = "ses-fork-without-parent-seq";
        s.f.raw
            .prepare(
                `INSERT INTO session_v2(id,directory,fork_session_id,fork_boundary)
                 SELECT ?, directory, id, json_object('type','through','messageID',
                     (SELECT id FROM session_message WHERE session_id=? ORDER BY seq DESC LIMIT 1))
                 FROM session_v2 WHERE id=?`,
            )
            .run(child, s.f.session, s.f.session);
        s.f.raw
            .prepare(
                `INSERT INTO session_message(id,session_id,type,seq,time_created,time_updated,data)
                 SELECT ? || '_' || seq, ?, type, seq, time_created, time_updated, data
                 FROM session_message WHERE session_id=?`,
            )
            .run(child, child, s.f.session);
        expect(seedV2ForkFromParent({ db: s.f.db, store: reader, sessionId: child }).kind).toBe(
            "seeded",
        );
        expect(readReplayEnvelope(s.f.db, child)[throughKey]).toBeUndefined();
        // The fork's latest checkpoint is the parent's checkpoint, copied at
        // the same seq.
        const cut = reader.latestCompaction(child)!;
        expect(cut.seq).toBe(s.checkpointSeq);
        expect(isLocalCheckpoint(cut)).toBe(true);
        const reclaim = reclaimInstructionRows(
            s.f.db,
            child,
            [],
            false,
            new Map(),
            [],
            cut.seq,
            undefined,
            cut.seq,
        );
        reclaim.markRetired();
        reclaim.settle?.();
        expect(readReplayEnvelope(s.f.db, child)[throughKey]).toEqual({
            session: child,
            through: cut.seq - 1,
        });
        expect(storedThrough(s.f)).toBeUndefined();
    } finally {
        reader.close();
        await s.f.cleanup();
    }
}, 60000);
