/// <reference types="bun-types" />

import { afterEach, beforeEach, describe, expect, it, spyOn } from "bun:test";
import { runMigrations } from "../../features/magic-context/migrations";
import { getTagsBySession, queuePendingOp } from "../../features/magic-context/storage";
import { initializeDatabase } from "../../features/magic-context/storage-db";
import * as replayDocument from "../../features/magic-context/storage-replay-document";
import { createTagger, type Tagger } from "../../features/magic-context/tagger";
import { Database } from "../../shared/sqlite";
import { applyPendingOperations } from "./apply-operations";
import { collectForeignTextParts } from "./foreign-text-parts";
import { captureLkgSlot, replayLkg } from "./lkg-replay";
import { resetLkgSlotsForTest } from "./lkg-slot";
import { type MessageLike, type TagMessagesResult, tagMessages } from "./tag-messages";
import { createTextCompleteHandler } from "./text-complete";
import { createTransform } from "./transform";
import {
    clearWrittenRepliesForTest,
    isTextAsWritten,
    KEEP_UNNUMBERED_REPLIES_KEY,
    noteWrittenText,
    openUnnumberedReplies,
} from "./unnumbered-replies";

const SESSION = "ses-unnumbered-oc1";
const complete = createTextCompleteHandler(() => "anthropic");
let db: Database;
let tagger: Tagger;

beforeEach(() => {
    db = new Database(":memory:");
    initializeDatabase(db);
    runMigrations(db);
    tagger = createTagger();
    keepReplies(true);
});

afterEach(() => {
    clearWrittenRepliesForTest();
    resetLkgSlotsForTest();
    db.close();
});

function keepReplies(on: boolean): void {
    db.prepare("INSERT OR REPLACE INTO schema_migrations_meta (key, value) VALUES (?, ?)").run(
        KEEP_UNNUMBERED_REPLIES_KEY,
        on ? "1" : "0",
    );
}

/** A new process: nothing that lived in memory is left. */
function restart(): void {
    tagger = createTagger();
    clearWrittenRepliesForTest();
}

const message = (id: string, role: string, parts: unknown[]): MessageLike => ({
    info: { id, role, sessionID: SESSION },
    parts,
});
const user = (id: string, text: string) =>
    message(id, "user", [{ id: `prt_${id}`, type: "text", text }]);
const tool = (callID: string, output: string) => ({
    id: `prt_${callID}`,
    type: "tool",
    tool: "read",
    callID,
    state: { status: "completed", input: { path: "a" }, output },
});

/** Finish the texts of a reply as OpenCode 1 does: it stores what the handler returns. */
async function reply(id: string, texts: string[], rest: unknown[] = []): Promise<MessageLike> {
    const parts: unknown[] = [];
    for (const [index, text] of texts.entries()) {
        const partID = `prt_${id}_${index}`;
        const output = { text };
        await complete({ sessionID: SESSION, messageID: id, partID }, output);
        parts.push({ id: partID, type: "text", text: output.text });
    }
    return message(id, "assistant", [...parts, ...rest]);
}

let last: TagMessagesResult;
let served: MessageLike[];
/** One request: the host rebuilds the array from its store, then the transform tags it. */
function pass(messages: MessageLike[]): string[] {
    served = structuredClone(messages);
    tagger.initFromDb(SESSION, db);
    last = tagMessages(SESSION, served, tagger, db, {
        unnumberedReplies: openUnnumberedReplies(db, SESSION),
        foreignTextParts: collectForeignTextParts(served),
    });
    return textsOf(served);
}

function textsOf(messages: MessageLike[]): string[] {
    return messages.flatMap((entry) =>
        entry.parts.flatMap((part) => {
            const { text, state } = part as { text?: string; state?: { output: string } };
            return text ?? state?.output ?? [];
        }),
    );
}

const question = user("msg_u1", "question");

describe("an OpenCode 1 reply that the model wrote without its number", () => {
    it("goes back as it was written, on each later request, after a restart and with the switch off", async () => {
        pass([question]);
        const first = await reply("msg_a1", ["Reading both files."], [tool("call_1", "file")]);
        const expected = ["§1§ question", "Reading both files.", "§3§ file"];
        expect(pass([question, first])).toEqual(expected);
        expect(pass([question, first])).toEqual(expected);

        restart();
        keepReplies(false);
        const next = [question, first, await reply("msg_a2", ["Done."]), user("msg_u2", "thanks")];
        expect(pass(next)).toEqual([...expected, "§4§ Done.", "§5§ thanks"]);
    });

    it("gets the right number when the model wrote one, also beside a text without", async () => {
        const mixed = await reply("msg_a1", ["§7§ First.", "Second."]);
        expect(textsOf([mixed])).toEqual(["First.", "Second."]);
        expect(pass([question, mixed])).toEqual(["§1§ question", "§2§ First.", "Second."]);
    });

    it("is the right one when another plugin put its own text in front", async () => {
        const mixed = await reply("msg_a1", ["First.", "§7§ Second."]);
        mixed.parts.unshift({ type: "text", text: "marker" });
        const expected = ["§1§ question", "marker", "First.", "§3§ Second."];
        expect(pass([question, mixed])).toEqual(expected);
        restart();
        expect(pass([question, mixed])).toEqual(expected);
    });

    it("gets its number when our clean-up changed the text", async () => {
        const trimmed = await reply("msg_a1", ["Reading both files.\n\n"]);
        expect(textsOf([trimmed])).toEqual(["Reading both files."]);
        expect(pass([question, trimmed])[1]).toBe("§2§ Reading both files.");
    });

    it("gets its number when another plugin changed the text after our handler", async () => {
        const changed = await reply("msg_a1", ["Reading both files."]);
        (changed.parts[0] as { text: string }).text = "Reading 2 files.";
        expect(pass([question, changed])[1]).toBe("§2§ Reading 2 files.");
    });

    it("gets its number when the process did not see the model's text", async () => {
        const before = await reply("msg_a1", ["Reading both files."]);
        restart();
        expect(pass([question, before])[1]).toBe("§2§ Reading both files.");

        // A stopped reply is stored without a call of the handler.
        await reply("msg_a2", ["Complete."]);
        const stopped = message("msg_a2", "assistant", [
            { id: "prt_msg_a2_0", type: "text", text: "Complete." },
            { id: "prt_stopped", type: "text", text: "Cut off he" },
        ]);
        expect(pass([question, before, stopped]).slice(2)).toEqual(["Complete.", "§4§ Cut off he"]);
    });

    it("keeps the number that an earlier request had, also when a part in front of it is gone", async () => {
        const thinking = { id: "prt_r", type: "reasoning", text: "" };
        const numbered = await reply("msg_a1", ["First.", "Second."]);
        const expected = ["§1§ question", "§2§ First.", "§3§ Second."];
        keepReplies(false);
        const withThinking = message("msg_a1", "assistant", [thinking, ...numbered.parts]);
        expect(pass([question, withThinking]).filter(Boolean)).toEqual(expected);
        keepReplies(true);
        expect(pass([question, numbered])).toEqual(expected);
        expect(replayDocument.readReplayEnvelope(db, SESSION).unnumberedTexts).toBeUndefined();
    });

    it("gets its number, for good, when a busy database does not take the choice", async () => {
        pass([question]);
        const first = await reply("msg_a1", ["Reading both files."]);
        const write = spyOn(replayDocument, "updateReplayDocument").mockImplementation(() => {
            throw Object.assign(new Error("database is locked"), { code: "SQLITE_BUSY" });
        });
        try {
            expect(pass([question, first])[1]).toBe("§2§ Reading both files.");
            expect(write).toHaveBeenCalledTimes(1);
        } finally {
            write.mockRestore();
        }
        expect(pass([question, first])[1]).toBe("§2§ Reading both files.");
    });

    it("keeps its tag: it is counted, and a drop replaces it", async () => {
        const first = await reply("msg_a1", ["Reading both files."]);
        pass([question, first]);
        const tag = getTagsBySession(db, SESSION).find((row) => row.messageId === "msg_a1:p0");
        expect(tag).toMatchObject({ tagNumber: 2, status: "active" });
        const counted = db
            .prepare("SELECT token_count AS tokens FROM tags WHERE session_id=? AND tag_number=2")
            .get(SESSION) as { tokens: number };
        expect(counted.tokens).toBeGreaterThan(0);
        queuePendingOp(db, SESSION, 2, "drop");
        applyPendingOperations(SESSION, db, last.targets, new Set());
        expect(textsOf(served)[1]).toBe("[dropped §2§]");
    });

    it("goes back as it was written through the whole transform", async () => {
        const transform = createTransform({
            tagger,
            scheduler: { shouldExecute: () => "defer" },
            contextUsageMap: new Map([
                [SESSION, { usage: { percentage: 5, inputTokens: 5_000 }, updatedAt: Date.now() }],
            ]),
            db,
            historyRefreshSessions: new Set<string>(),
            pendingMaterializationSessions: new Set<string>(),
            lastHeuristicsTurnId: new Map<string, string>(),
            clearReasoningAge: 50,
            protectedTokens: 0,
        });
        const input = [
            question,
            await reply("msg_a1", ["Reading.", "§9§ Both."]),
            user("u2", "ok"),
        ];
        for (let request = 0; request < 2; request += 1) {
            const messages = structuredClone(input);
            await transform({}, { messages: messages as never });
            expect(textsOf(messages).slice(-4)).toEqual([
                "§1§ question",
                "Reading.",
                "§3§ Both.",
                "§4§ ok",
            ]);
        }
    });

    it("has the same bytes when the last good request is replayed", async () => {
        const first = await reply("msg_a1", ["Reading both files."], [tool("call_1", "file")]);
        const input = [question, first];
        const expected = pass(input);
        const keys = { sessionId: SESSION, modelKey: "test/model", providerKey: "test" };
        expect(captureLkgSlot({ ...keys, input, output: served, completeOutput: true })).toBe(true);
        const replay = replayLkg({ ...keys, messages: [...input, user("msg_u2", "next")] });
        if (!replay.ok) throw new Error(replay.reason);
        expect(textsOf(replay.messages)).toEqual([...expected, "next"]);
        expect(expected[1]).toBe("Reading both files.");
    });
});

describe("the note of what the model wrote", () => {
    it("holds for the noted reply and part only, and for the exact text", () => {
        noteWrittenText(SESSION, "reply-1", "part-1", "Plain.");
        expect(isTextAsWritten(SESSION, "reply-1", "part-1", "Plain.")).toBe(true);
        expect(isTextAsWritten(SESSION, "reply-1", "part-2", "Plain.")).toBe(false);
        expect(isTextAsWritten(SESSION, "reply-2", "part-1", "Plain.")).toBe(false);
        expect(isTextAsWritten("another", "reply-1", "part-1", "Plain.")).toBe(false);
        expect(isTextAsWritten(SESSION, "reply-1", "part-1", "Plain. ")).toBe(false);
        noteWrittenText(SESSION, "reply-2", "part-9", "Newer.");
        expect(isTextAsWritten(SESSION, "reply-1", "part-1", "Plain.")).toBe(false);
    });

    it("does not hold for a text with a section sign or for a blank text", () => {
        for (const [index, text] of ["§58§", "see § 5", "", " \n"].entries()) {
            noteWrittenText(SESSION, "reply-1", String(index), text);
            expect(isTextAsWritten(SESSION, "reply-1", String(index), text)).toBe(false);
        }
    });

    it("stays when the same text is noted again after a clean-up", () => {
        noteWrittenText(SESSION, "reply-1", "part-1", "§5§ Done.");
        noteWrittenText(SESSION, "reply-1", "part-1", "Done.");
        expect(isTextAsWritten(SESSION, "reply-1", "part-1", "Done.")).toBe(false);
    });
});
