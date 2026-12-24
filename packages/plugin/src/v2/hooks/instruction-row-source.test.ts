import { expect, spyOn, test } from "bun:test";
import { getOrCreateSessionMeta } from "../../features/magic-context/storage";
import { initializeDatabase } from "../../features/magic-context/storage-db";
import {
    readReplayEnvelope,
    updateReplayDocument,
} from "../../features/magic-context/storage-replay-document";
import * as decisionLog from "../../features/magic-context/transform-decision-log";
import * as hostRows from "../../hooks/magic-context/host-served-rows";
import * as recoveryPrefix from "../../hooks/magic-context/lkg-recovery-prefix";
import type { MessageLike } from "../../hooks/magic-context/tag-messages";
import { Database } from "../../shared/sqlite";
import {
    reclaimInstructionRows,
    retiredLiveInstructionIDs,
} from "../fold/instruction-supersession";
import { replaceCodeModeCatalog } from "./__tests__/code-mode-catalog.fixture";
import { type Oc2ContextFixture, oc2ContextFixture } from "./__tests__/oc2-context.fixture";

// The host sends an instruction update without its row id. The plugin finds the row
// again by text and order, which fails when several rows have the same text, as they
// do when a server keeps disconnecting. Rows the plugin itself restores from the
// host's store carry the exact row instead.

const code = { notice: "instructions", instructionSources: ["core/codemode"] };
const switchKey = "coveredInstructionSource";
const SESSION = "ses-row-source";

function database(doc: Record<string, unknown> = {}, session = SESSION) {
    const db = new Database(":memory:");
    initializeDatabase(db);
    getOrCreateSessionMeta(db, session);
    updateReplayDocument(db, session, (stored) => {
        stored.version = 2;
        Object.assign(stored, { coveredInstructionSupersession: { on: true } }, doc);
        return true;
    });
    return db;
}

const storeRow = (id: string, seq: number, text = "OLD") => ({
    id,
    session_id: SESSION,
    type: "system",
    seq,
    data: { text: replaceCodeModeCatalog([text]), metadata: code },
});

/** `source` is the exact row; `found` is what the search by text and order gave. */
function served(source?: object, found?: object): MessageLike {
    const message = { info: { role: "system" }, parts: [{ type: "text", text: "x" }] };
    if (source) hostRows.markInstructionRowSource(message.info, source);
    if (found) hostRows.markHostInstructionRow(message.info, found);
    return message as unknown as MessageLike;
}

const reclaim = (
    db: Database,
    permitted: boolean,
    {
        live = [],
        covered = [],
        session = SESSION,
        checkpoint = undefined as number | undefined,
    }: {
        live?: MessageLike[];
        covered?: MessageLike[];
        session?: string;
        checkpoint?: number;
    },
) =>
    reclaimInstructionRows(
        db,
        session,
        live,
        permitted,
        new Map(),
        covered,
        checkpoint,
        undefined,
        checkpoint,
    );

const save = (db: Database, decisions: ReturnType<typeof reclaim>, session = SESSION) =>
    updateReplayDocument(db, session, (doc) => decisions.record(doc));

test("a retired row that only its source identifies leaves the request on a pass that may rebuild, and stays out", () => {
    const db = database({ instructionSupersession: ["old"] });
    const row = storeRow("old", 1);
    const held = served(row);
    const defer = reclaim(db, false, { covered: [held] });
    expect(held.parts).toHaveLength(1);
    expect(defer.hasDecisions).toBe(false);

    const rebuilt = served(row);
    const permitted = reclaim(db, true, { covered: [rebuilt] });
    expect(rebuilt.parts).toHaveLength(0);
    // The caller strips the signed thinking behind each edit.
    expect(permitted.edits).toEqual([rebuilt]);
    expect(permitted.hasDecisions).toBe(true);
    // Until the pass saves its decisions, other passes send what they sent before.
    const concurrent = served(row);
    reclaim(db, false, { covered: [concurrent] });
    expect(concurrent.parts).toHaveLength(1);

    save(db, permitted);
    expect(readReplayEnvelope(db, SESSION)[switchKey]).toEqual({ on: true });
    const later = served(row);
    expect(reclaim(db, false, { covered: [later] }).edits).toHaveLength(0);
    expect(later.parts).toHaveLength(0);
    db.close();
});

test("a row left out because it was taken for a retired one comes back as an edit on a pass that may rebuild", () => {
    const db = database({ instructionSupersession: ["old"] });
    const kept = () => served(storeRow("kept", 2), storeRow("old", 1));
    const held = kept();
    reclaim(db, false, { covered: [held] });
    expect(held.parts).toHaveLength(0);

    const back = kept();
    const permitted = reclaim(db, true, { covered: [back] });
    expect(back.parts).toHaveLength(1);
    expect(permitted.edits).toEqual([back]);
    save(db, permitted);
    const later = kept();
    reclaim(db, false, { covered: [later] });
    expect(later.parts).toHaveLength(1);
    db.close();
});

test("an uncovered row that comes back is an edit, also in a session that followed no covered rows before", () => {
    const db = database({
        instructionSupersession: ["old"],
        coveredInstructionSupersession: undefined,
    });
    const back = served(storeRow("kept", 12), storeRow("old", 1));
    const permitted = reclaim(db, true, { live: [back], checkpoint: 10 });
    expect(back.parts).toHaveLength(1);
    expect(permitted.edits).toEqual([back]);
    db.close();
});

test("the pass that turns the switch on already uses the source of a restored row the summary does not cover yet", () => {
    const db = database({ instructionSupersession: ["old"] });
    const uncovered = served(storeRow("old", 1));
    const permitted = reclaim(db, true, { live: [uncovered], checkpoint: 10 });
    expect(uncovered.parts).toHaveLength(0);
    expect(permitted.edits).toEqual([uncovered]);
    save(db, permitted);
    // The next pass restores the same row as a covered one.
    const covered = served(storeRow("old", 1));
    reclaim(db, false, { covered: [covered], checkpoint: 10 });
    expect(covered.parts).toHaveLength(0);
    db.close();
});

test("a pass with a restored row refuses when the replay document cannot be read", () => {
    const db = database();
    db.prepare("UPDATE session_meta SET trailing_blank_decisions = ? WHERE session_id = ?").run(
        "not json",
        SESSION,
    );
    const row = () => served(storeRow("old", 1));
    expect(() => reclaim(db, false, { covered: [row()] })).toThrow("replay document");
    expect(() => reclaim(db, false, { live: [row()], checkpoint: 10 })).toThrow("replay document");
    // Without an instruction row, no byte of the request depends on the document.
    const none = reclaim(db, true, { checkpoint: 10 });
    expect(none.hasDecisions).toBe(false);
    db.close();
});

test("a fork that copies the switch retires its own copies of the rows", () => {
    // The copied document names the parent's rows; the fork's rows have new ids.
    const db = database({ instructionSupersession: ["old"], [switchKey]: { on: true } });
    const rows = () => [served(storeRow("fork_1", 1, "OLD")), served(storeRow("fork_2", 2, "NEW"))];
    const first = rows();
    const permitted = reclaim(db, true, { covered: first });
    expect(first.map((message) => message.parts.length)).toEqual([0, 1]);
    save(db, permitted);
    const later = rows();
    reclaim(db, false, { covered: later });
    expect(later.map((message) => message.parts.length)).toEqual([0, 1]);
    db.close();
});

type Pass = Awaited<ReturnType<Oc2ContextFixture["pass"]>>;
const options = {
    area: "instruction-row-source",
    instructions: false,
    temporal: false,
    cacheTtl: "never",
};
const texts = (pass: Pick<Pass, "draft">) =>
    pass.draft.messages
        .filter((message) => message.role === "system")
        .flatMap((message) => message.content.map((part) => part.text));
const mayRebuild = (pass: Pick<Pass, "logs">) =>
    pass.logs.some((line) => line.includes("rewrite permission: allowed=true"));
const sameBytes = (later: Pass, earlier: Pass) => {
    expect(mayRebuild(later)).toBe(false);
    expect(later.draft.system).toEqual(earlier.draft.system);
    expect(
        later.draft.messages
            .slice(0, earlier.draft.messages.length)
            .map((message) => JSON.stringify(message)),
    ).toEqual(earlier.draft.messages.map((message) => JSON.stringify(message)));
};
const repeated = replaceCodeModeCatalog(["REPEATED"]);
const newest = replaceCodeModeCatalog(["NEWEST"]);

test("rows with equal text that the summary comes to cover are the same rows on the next pass", async () => {
    const f = await oc2ContextFixture(45191, options);
    try {
        f.compartment(4);
        await f.pass();
        await f.fold(0);
        f.instruction(repeated, code);
        const retired = f.rows.at(-1)!.id;
        f.instruction(repeated, code);
        f.respond(1, 900_000);
        expect(texts(await f.pass())).toEqual([repeated]);
        expect(retiredLiveInstructionIDs(f.db, f.session)).toEqual(new Set([retired]));
        // The host keeps the second row in its own window as well, so neither text nor
        // order says which of the restored rows is which.
        f.user("Keep reviewing.", 1000);
        await f.fold(3);
        f.respond();
        await f.pass();
        f.compartment(f.rows.length - 1);
        f.user("Review the next part.", 1000);
        f.respond(1, 900_000);
        const rebuilt = await f.pass();
        expect(mayRebuild(rebuilt)).toBe(true);
        f.respond();
        const later = await f.pass();
        sameBytes(later, rebuilt);
        await f.restart();
        f.respond();
        sameBytes(await f.pass(), later);
    } finally {
        await f.cleanup();
    }
}, 60000);

/**
 * A summary covers two rows with equal text, of which the first is retired, and the
 * host then repeats an older message in front of its window, so the rows no longer
 * stand in store order.
 */
async function coveredRepeats(seed: number, extra = {}) {
    const f = await oc2ContextFixture(seed, { ...options, ...extra });
    f.compartment(4);
    const anchorID = f.rows.at(-1)!.id;
    f.instruction(repeated, code);
    f.instruction(repeated, code);
    const anchor = (await f.pass()).input.find((message) => message.id === anchorID)!;
    await f.fold(0);
    f.instruction(newest, code);
    f.user("Continue the review.", 1000);
    f.respond();
    f.compartment(f.rows.length - 1);
    const repeat = (draft: Pass["draft"]) => void draft.messages.splice(1, 0, anchor);
    return { f, repeat };
}

/** Serve as the release before the switch did: it knew no exact row. */
function previousRelease(f: Oc2ContextFixture) {
    const spy = spyOn(hostRows, "instructionRowSource").mockReturnValue(undefined);
    return {
        served: () =>
            updateReplayDocument(f.db, f.session, (doc) => {
                delete doc[switchKey];
                return true;
            }),
        end: () => spy.mockRestore(),
    };
}

test("after an upgrade, a retired row the last release still sent leaves only on a pass that may rebuild", async () => {
    const { f, repeat } = await coveredRepeats(45192);
    const old = previousRelease(f);
    try {
        f.setSystem("Review the project again.");
        f.user("Inspect the next module.", 1000);
        await f.pass(repeat);
        f.respond();
        const legacy = await f.pass(repeat);
        old.served();
        expect(texts(legacy)).toContain(repeated);

        old.end();
        await f.restart();
        f.respond();
        const upgraded = await f.pass(repeat);
        sameBytes(upgraded, legacy);
        expect(readReplayEnvelope(f.db, f.session)[switchKey]).toBeUndefined();

        f.respond(1, 900_000);
        const rebuilt = await f.pass(repeat);
        expect(mayRebuild(rebuilt)).toBe(true);
        expect(texts(rebuilt)).toEqual([newest]);
        expect(readReplayEnvelope(f.db, f.session)[switchKey]).toEqual({ on: true });
        await f.restart();
        f.respond();
        sameBytes(await f.pass(repeat), rebuilt);
    } finally {
        old.end();
        await f.cleanup();
    }
}, 60000);

test("a pass that cannot save its decisions does not turn the switch on", async () => {
    const { f, repeat } = await coveredRepeats(45193);
    try {
        f.setSystem("Review the project again.");
        f.user("Inspect the next module.", 1000);
        const lost = spyOn(recoveryPrefix, "persistLkgUntaggedInputIds").mockReturnValue(false);
        const refused = await f.attempt(repeat);
        lost.mockRestore();
        expect(refused.logs.join("\n")).toContain("host-instruction-retention-persistence-failure");
        expect(refused.error).toBeDefined();
        expect(readReplayEnvelope(f.db, f.session)[switchKey]).toBeUndefined();

        f.respond(1, 900_000);
        const rebuilt = await f.pass(repeat);
        expect(readReplayEnvelope(f.db, f.session)[switchKey]).toEqual({ on: true });
        expect(texts(rebuilt)).toEqual([newest]);
    } finally {
        await f.cleanup();
    }
}, 60000);

test("a request refused after its decisions were saved is followed by one that keeps no signed thinking behind the change", async () => {
    const { f, repeat } = await coveredRepeats(45194, {
        provider: "anthropic",
        model: "claude-opus-5-5",
    });
    const old = previousRelease(f);
    try {
        f.setSystem("Review the project again.");
        f.user("Inspect the next module.", 1000);
        await f.pass(repeat);
        f.respondStored({
            content: [
                { type: "reasoning", text: "SIGNED", native: { signature: "signed" } },
                { type: "text", text: "A thought-through reply." },
            ],
            model: { providerID: "anthropic", id: "claude-opus-5-5" },
            finish: "stop",
            time: { created: 1, completed: 2 },
            tokens: { input: 10_000, output: 50, reasoning: 0, cache: { read: 0, write: 0 } },
        });
        f.user("Go on.", 1000);
        const legacy = await f.pass(repeat);
        old.served();
        old.end();
        expect(texts(legacy)).toContain(repeated);
        expect(legacy.bytes).toContain("SIGNED");

        f.respond(1, 900_000);
        const stop = spyOn(decisionLog, "stageOpenCodeV2TransformDecision").mockImplementation(
            () => {
                throw new Error("stopped before sending");
            },
        );
        const refused = await f.attempt(repeat);
        stop.mockRestore();
        expect(refused.error).toBeDefined();
        expect(readReplayEnvelope(f.db, f.session)[switchKey]).toEqual({ on: true });

        f.respond();
        const next = await f.pass(repeat);
        expect(texts(next)).toEqual([newest]);
        expect(next.bytes).not.toContain("SIGNED");
        f.respond();
        sameBytes(await f.pass(repeat), next);
    } finally {
        old.end();
        await f.cleanup();
    }
}, 60000);
