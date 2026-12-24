import { afterEach, describe, expect, test } from "bun:test";
import { closeDatabase } from "../../features/magic-context/storage";
import { readReplayEnvelope } from "../../features/magic-context/storage-replay-document";
import { getTagById, insertTag, updateTagStatus } from "../../features/magic-context/storage-tags";
import type { HostRowReclaim } from "../../hooks/magic-context/host-served-rows";
import type { MessageLike } from "../../hooks/magic-context/tag-messages";
import { openTestDatabase } from "../../shared/test-db";
import { hostServesRowById, servedBoundaryRow } from "../hooks/store";
import type { V2Message } from "../hooks/types";
import type { StoreRow } from "../store-reader";
import {
    cutOffRenderer,
    cutOffSpans,
    forgetCoveredCutOffRows,
    hostLeavesOutCutOffParts,
    joinReclaims,
    markCutOffParts,
    reclaimCutOffRows,
    recordCutOffCheckpoint,
} from "./cut-off-rows";
import { restoreRow } from "./restore";

const model = { providerID: "p", id: "m" };
const CUT = { type: "provider.transport", message: "Connection closed" };

type Item = Record<string, unknown>;
const text = (value: string, native?: Item): Item => ({ type: "text", text: value, native });
const reasoning = (value: string, native?: Item): Item => ({
    type: "reasoning",
    text: value,
    native,
    time: { created: 1, completed: 2 },
});
/** A local call that ran and answered. */
const ran = (id: string, extra: Item = {}): Item => ({
    type: "tool",
    id,
    name: "read",
    time: { created: 1, ran: 2, completed: 3 },
    state: { status: "completed", input: { id }, content: [{ type: "text", text: `${id} out` }] },
    ...extra,
});
/** A call whose arguments never arrived in full, as the host settles it when the stream fails. */
const neverRan = (id: string, type = "provider.transport"): Item => ({
    type: "tool",
    id,
    name: "read",
    time: { created: 1, completed: 3 },
    state: { status: "error", input: {}, content: [], error: { type, message: "not run" } },
});
const row = (content: Item[], data: Item = { error: CUT, finish: "error" }) =>
    ({
        id: "a",
        session_id: "s",
        seq: 7,
        type: "assistant",
        data: { model, content, ...data },
    }) as unknown as StoreRow;
/** What the model sees of a rendered row: its text, reasoning, calls and results in order. */
const seen = (messages: V2Message[]) =>
    messages.flatMap((message) =>
        message.content.map((part) =>
            part.type === "tool-call" || part.type === "tool-result"
                ? `${part.type}:${part.id}`
                : `${part.type}:${part.text}`,
        ),
    );
const host = (source: StoreRow) => restoreRow(source, model);
const whole = (source: StoreRow) => restoreRow(source, model, undefined, "whole");
const metadata = (messages: V2Message[]) =>
    messages.flatMap((message) => message.content.map((part) => part.providerMetadata));

describe("an answer the provider cut off is restored as the host sends it", () => {
    test("text only leaves nothing", () => {
        expect(host(row([text("I will look")]))).toEqual([]);
        expect(seen(whole(row([text("I will look")])))).toEqual(["text:I will look"]);
    });

    test("only a cut-off call leaves nothing", () => {
        expect(host(row([neverRan("cut")]))).toEqual([]);
        expect(seen(whole(row([neverRan("cut")])))).toEqual(["tool-call:cut", "tool-result:cut"]);
    });

    test("everything up to the last local call that ran stays, with its result", () => {
        const source = row([
            text("first"),
            ran("a"),
            text("second"),
            neverRan("cut"),
            text("third"),
        ]);
        expect(seen(host(source))).toEqual(["text:first", "tool-call:a", "tool-result:a"]);
    });

    test("a failed call that did run stays and is the last thing kept", () => {
        const failed = ran("a", {
            state: { status: "error", input: {}, error: { type: "tool.failed", message: "no" } },
        });
        expect(seen(host(row([failed, text("after")])))).toEqual(["tool-call:a", "tool-result:a"]);
    });

    test("a hosted call that ran does not keep what stands before the cut", () => {
        expect(host(row([text("first"), ran("web", { executed: true })]))).toEqual([]);
    });

    test("a call that never ran is left out between calls that did", () => {
        expect(seen(host(row([ran("a"), neverRan("cut"), ran("b")])))).toEqual([
            "tool-call:a",
            "tool-call:b",
            "tool-result:a",
            "tool-result:b",
        ]);
    });

    test("a completed call without a run time, as OpenCode 1 rows have it, counts as run", () => {
        const migrated = ran("a", { time: { created: 1 } });
        expect(seen(host(row([migrated, text("after")])))).toEqual([
            "tool-call:a",
            "tool-result:a",
        ]);
    });

    test("reasoning before the cut goes, reasoning before a call that ran stays reasoning", () => {
        const source = row([
            reasoning("why a", { signature: "sig-a" }),
            ran("a"),
            reasoning("why b", { signature: "sig-b" }),
            text("half"),
        ]);
        const restored = host(source);
        expect(seen(restored)).toEqual(["reasoning:why a", "tool-call:a", "tool-result:a"]);
        expect(metadata(restored)[0]).toEqual({ p: { signature: "sig-a" } });
        // The whole rendering of earlier releases turned it into plain text.
        expect(seen(whole(source))[0]).toBe("text:why a");
        expect(metadata(whole(source)).every((value) => value === undefined)).toBe(true);
    });

    test("an aborted answer keeps its text, but no call that never ran and no open reasoning", () => {
        const aborted = { error: { type: "aborted", message: "Step interrupted" } };
        const source = row(
            [text("so far"), neverRan("cut", "aborted"), reasoning("next")],
            aborted,
        );
        expect(seen(host(source))).toEqual(["text:so far"]);
        expect(host(row([reasoning("only thought")], aborted))).toEqual([]);
        expect(host(row([reasoning("thought"), text(" \n")], aborted))).toEqual([]);
        expect(seen(host(row([reasoning("thought"), text("said")], aborted)))).toEqual([
            "reasoning:thought",
            "text:said",
        ]);
    });

    test("reasoning the provider never closed stays reasoning once output follows it", () => {
        const open = { ...reasoning("thought", { signature: "sig" }), time: { created: 1 } };
        const restored = host(row([open, text("said")], {}));
        expect(seen(restored)).toEqual(["reasoning:thought", "text:said"]);
        expect(metadata(restored)[0]).toEqual({ p: { signature: "sig" } });
    });

    test("an answer without a finish, as a crash leaves it, follows the aborted rule", () => {
        const source = row([text("so far", { id: "t1" }), neverRan("cut")], {});
        expect(seen(host(source))).toEqual(["text:so far"]);
    });

    test("the last block of a cut-off answer goes out without its provider state", () => {
        const source = row([text("one", { id: "t1" }), text("two", { id: "t2" })], {
            error: { type: "aborted", message: "Step interrupted" },
        });
        expect(metadata(host(source))).toEqual([{ p: { id: "t1" } }, undefined]);
        const finished = row([text("one", { id: "t1" }), text("two", { id: "t2" })], {
            finish: "stop",
        });
        expect(metadata(host(finished))).toEqual([{ p: { id: "t1" } }, { p: { id: "t2" } }]);
    });

    test("an input error stays so the model can issue the call again", () => {
        const source = row([neverRan("bad", "tool.input.invalid"), neverRan("cut")], {});
        expect(seen(host(source))).toEqual(["tool-call:bad", "tool-result:bad"]);
        // A failed stream is retried from the last call that ran, input errors included.
        expect(host(row([neverRan("bad", "tool.input.invalid")]))).toEqual([]);
    });

    test("an ordinary failed call of a finished answer stays", () => {
        const source = row([text("try"), neverRan("a", "tool.failed")], { finish: "tool-calls" });
        expect(seen(host(source))).toEqual(["text:try", "tool-call:a", "tool-result:a"]);
        expect(host(source)).toEqual(whole(source));
    });

    test("the whole rendering notes where the parts are that the host leaves out", () => {
        const source = row([
            text(""),
            text("first"),
            ran("web", { executed: true }),
            ran("a"),
            text("half"),
            neverRan("cut"),
        ]);
        const [message] = whole(source);
        expect(message?.content.map((part) => part.type)).toEqual([
            "text",
            "tool-call",
            "tool-result",
            "tool-call",
            "text",
            "tool-call",
        ]);
        expect(message?.cutOff).toEqual({ seq: 7, parts: [4, 5] });
        expect(host(source)[0]?.cutOff).toBeUndefined();
        expect(whole(row([ran("a")]))[0]?.cutOff).toBeUndefined();
    });

    test("no new boundary lands on an answer the host does not send", () => {
        expect(hostServesRowById(row([text("half")]))).toBe(false);
        expect(hostServesRowById(row([text("half")]), "whole")).toBe(true);
        expect(hostServesRowById(row([ran("a"), text("half")]))).toBe(true);
    });

    test("a boundary already stored on such an answer stays where it is", () => {
        const boundary = row([text("half")]);
        const reader = {
            messageById: (_session: string, id: string) => (id === "a" ? boundary : undefined),
            rawRowsThrough: () => {
                throw new Error("looked for an earlier row");
            },
        };
        expect(servedBoundaryRow(reader, "s", "a", "whole")).toBe(boundary);
    });
});

describe("the record of which rows get which rendering", () => {
    const session = "ses-cut-off";
    afterEach(() => closeDatabase());
    const open = async () => {
        const db = await openTestDatabase();
        if (!db) throw new Error("test database unavailable");
        return db;
    };
    const at = (db: Awaited<ReturnType<typeof open>>, ...seqs: number[]) => {
        const render = cutOffRenderer(() => db, session);
        return seqs.map((seq) => render({ ...row([]), seq }));
    };

    test("only released versions before 2.3.0 send the parts themselves", () => {
        for (const version of ["2.0.22", "2.1.0", "2.2.7", "2.2.7+build"])
            expect(hostLeavesOutCutOffParts(version)).toBe(false);
        for (const version of ["2.3.0", "2.6.7", "2.10.1", "3.0.0", "0.0.0-dev-1602", undefined])
            expect(hostLeavesOutCutOffParts(version)).toBe(true);
    });

    test("rows an earlier release restored stay whole, rows of later checkpoints do not", async () => {
        const db = await open();
        expect(at(db, 5)).toEqual(["whole"]);
        recordCutOffCheckpoint(db, session, { previous: 10, running: 20, hostLeavesOut: true });
        expect(at(db, 10, 11, 20, 21)).toEqual(["whole", "host", "host", "whole"]);
    });

    test("the record outlives a host that is put back and upgraded again", async () => {
        const db = await open();
        recordCutOffCheckpoint(db, session, {
            previous: undefined,
            running: 10,
            hostLeavesOut: true,
        });
        recordCutOffCheckpoint(db, session, { previous: 10, running: 20, hostLeavesOut: false });
        recordCutOffCheckpoint(db, session, { previous: 20, running: 30, hostLeavesOut: true });
        expect(at(db, 10, 11, 20, 21)).toEqual(["host", "whole", "whole", "host"]);
    });

    test("a failed or reverted checkpoint's note is replaced by the next one", async () => {
        const db = await open();
        recordCutOffCheckpoint(db, session, {
            previous: undefined,
            running: 10,
            hostLeavesOut: true,
        });
        // The checkpoint at 10 is gone, and its rows were rendered by an older host since.
        recordCutOffCheckpoint(db, session, {
            previous: undefined,
            running: 12,
            hostLeavesOut: false,
        });
        expect(at(db, 5, 11)).toEqual(["whole", "whole"]);
        expect(readReplayEnvelope(db, session).cutOffRows).toBeUndefined();
    });

    test("a host that sends the parts itself writes no record", async () => {
        const db = await open();
        recordCutOffCheckpoint(db, session, { previous: 10, running: 20, hostLeavesOut: false });
        expect(cutOffSpans(db, session)).toEqual([]);
    });

    test("an unreadable record counts as none", async () => {
        const db = await open();
        recordCutOffCheckpoint(db, session, {
            previous: undefined,
            running: 10,
            hostLeavesOut: true,
        });
        for (const value of [
            { through: 1 },
            [{ through: "1", rendering: "host" }],
            [{ through: 1, rendering: "other" }],
            [
                { through: 4, rendering: "host" },
                { through: 4, rendering: "whole" },
            ],
        ]) {
            db.prepare("UPDATE session_meta SET trailing_blank_decisions=? WHERE session_id=?").run(
                JSON.stringify({ version: 2, trailingBlank: {}, cutOffRows: value }),
                session,
            );
            expect(cutOffSpans(db, session)).toEqual([]);
        }
    });

    test("a message with nothing left leaves the array, so no placeholder takes its place", async () => {
        const db = await open();
        const message = (id: string, others: number[]): MessageLike => {
            const info = { id, role: "assistant", sessionID: session };
            markCutOffParts(info, { seq: 7, calls: ["cut"], others, texts: others });
            return {
                info,
                parts: [
                    { type: "text", text: "half" },
                    { type: "tool", callID: "cut" },
                ],
            };
        };
        const partly = message("partly", []);
        const messages = [partly, message("wholly", [0])];
        const reclaim = reclaimCutOffRows(db, session, messages, true, true);
        expect(messages).toEqual([partly]);
        expect(partly.parts).toEqual([{ type: "text", text: "half" }]);
        expect(reclaim?.edits.map((edit) => edit.info.id)).toEqual(["partly", "wholly"]);
    });

    test("tags of removed parts are retired, but one already dropped keeps its status", async () => {
        const db = await open();
        insertTag(db, session, "a:p0", "message", 10, 1);
        insertTag(db, session, "cut", "tool", 10, 2, 0, "read", 0, "a");
        insertTag(db, session, "dropped", "tool", 10, 3, 0, "read", 0, "a");
        updateTagStatus(db, session, 3, "dropped");
        const info = { id: "a", role: "assistant", sessionID: session };
        markCutOffParts(info, { seq: 7, calls: ["cut", "dropped"], others: [0], texts: [0] });
        const messages: MessageLike[] = [{ info, parts: [{ type: "text", text: "half" }] }];
        reclaimCutOffRows(db, session, messages, true, true)?.settle?.();
        expect([1, 2, 3].map((number) => getTagById(db, session, number)?.status)).toEqual([
            "compacted",
            "compacted",
            "dropped",
        ]);
    });

    test("a pass that starts two removals saves, marks and settles both", () => {
        const calls: string[] = [];
        const reclaim = (name: string): HostRowReclaim => ({
            edits: [],
            hasDecisions: true,
            record: (doc) => {
                doc[name] = true;
                return true;
            },
            markRetired: () => calls.push(`${name} marked`),
            settle: () => calls.push(`${name} settled`),
        });
        const doc: Record<string, unknown> = {};
        const both = joinReclaims(reclaim("instructions"), reclaim("answers"));
        expect(both.record(doc as never)).toBe(true);
        expect(doc).toEqual({ instructions: true, answers: true });
        both.markRetired();
        both.settle?.();
        expect(calls).toEqual([
            "instructions marked",
            "answers marked",
            "instructions settled",
            "answers settled",
        ]);
    });

    test("a covered removal is forgotten, an uncovered one is not", async () => {
        const db = await open();
        recordCutOffCheckpoint(db, session, {
            previous: undefined,
            running: 1,
            hostLeavesOut: true,
        });
        const spans = [
            { through: 10, rendering: "trimmed" },
            { through: 20, rendering: "host" },
        ];
        db.prepare("UPDATE session_meta SET trailing_blank_decisions=? WHERE session_id=?").run(
            JSON.stringify({ version: 2, trailingBlank: {}, cutOffRows: spans }),
            session,
        );
        forgetCoveredCutOffRows(db, session, 9);
        expect(cutOffSpans(db, session)).toEqual(spans as never);
        forgetCoveredCutOffRows(db, session, 10);
        expect(cutOffSpans(db, session)).toEqual([{ through: 20, rendering: "host" }]);
    });
});
