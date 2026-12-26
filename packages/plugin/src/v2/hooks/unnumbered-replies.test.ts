/// <reference types="bun-types" />

import { beforeEach, describe, expect, it, spyOn } from "bun:test";
import { runMigrations } from "../../features/magic-context/migrations";
import { initializeDatabase } from "../../features/magic-context/storage-db";
import * as replayDocument from "../../features/magic-context/storage-replay-document";
import { createTagger, type Tagger } from "../../features/magic-context/tagger";
import { type TagMessagesResult, tagMessages } from "../../hooks/magic-context/tag-messages";
import {
    KEEP_UNNUMBERED_REPLIES_KEY,
    openUnnumberedReplies,
} from "../../hooks/magic-context/unnumbered-replies";
import { Database } from "../../shared/sqlite";
import { stripCopiedTagNotation } from "./copied-tag-notation";
import { adaptPayload } from "./payload";
import type { V2Message } from "./types";

const SESSION = "ses-unnumbered";
let db: Database;
let tagger: Tagger;

beforeEach(() => {
    db = new Database(":memory:");
    initializeDatabase(db);
    runMigrations(db);
    tagger = createTagger();
});

function keepReplies(on: boolean): void {
    if (on)
        db.prepare(
            "INSERT OR REPLACE INTO schema_migrations_meta (key, value) VALUES (?, '1')",
        ).run(KEEP_UNNUMBERED_REPLIES_KEY);
    else
        db.prepare("DELETE FROM schema_migrations_meta WHERE key=?").run(
            KEEP_UNNUMBERED_REPLIES_KEY,
        );
}

let last: TagMessagesResult;
/** One OpenCode 2 context pass reduced to the stages that touch text: adapt, tag, commit. */
function pass(messages: V2Message[], floor = 0): string[] {
    const context = {
        sessionID: SESSION,
        model: { providerID: "anthropic", id: "mock-model" },
        agent: "build",
        messages: structuredClone(messages),
        system: [],
        tools: {},
        options: {},
    };
    const mapped = adaptPayload(context);
    tagger.initFromDb(SESSION, db, floor);
    last = tagMessages(SESSION, mapped.messages, tagger, db, {
        unnumberedReplies: openUnnumberedReplies(db, SESSION),
        normalizeRestoredAssistantText: (text, providerID) =>
            stripCopiedTagNotation(text, providerID === "anthropic"),
    });
    mapped.commit();
    return context.messages.flatMap((message) =>
        message.content.flatMap((part) =>
            part.type === "text"
                ? [String(part.text)]
                : part.type === "tool-result"
                  ? [String((part.result as { value: unknown }).value)]
                  : [],
        ),
    );
}

const user = (id: string, text: string): V2Message => ({
    id,
    role: "user",
    content: [{ type: "text", text }],
});
const reply = (id: string, text: string, call?: string): V2Message => ({
    id,
    role: "assistant",
    content: [
        { type: "text", text },
        ...(call ? [{ type: "tool-call", id: call, name: "read", input: { path: "a" } }] : []),
    ],
});
const result = (call: string, value: string): V2Message => ({
    role: "tool",
    content: [{ type: "tool-result", id: call, name: "read", result: { type: "text", value } }],
});

const question = user("msg_u1", "question");
const short = [reply("msg_a1", "Reading both files.", "call_1"), result("call_1", "file")];

describe("a reply that the model wrote without its number", () => {
    it("goes back as it was written, on each later request and after a restart", () => {
        keepReplies(true);
        expect(pass([question])).toEqual(["§1§ question"]);
        const served = ["§1§ question", "Reading both files.", "§3§ file"];
        expect(pass([question, ...short])).toEqual(served);
        expect(pass([question, ...short])).toEqual(served);

        tagger = createTagger();
        const next = [question, ...short, reply("msg_a2", "§4§ Done."), user("msg_u2", "thanks")];
        expect(pass(next)).toEqual([...served, "§4§ Done.", "§5§ thanks"]);
        expect(replayDocument.readReplayEnvelope(db, SESSION).unnumberedTexts).toEqual({
            msg_a1: [0],
        });
    });

    it("keeps the number that an earlier request already had", () => {
        const served = ["§1§ question", "§2§ Reading both files.", "§3§ file"];
        expect(pass([question, ...short])).toEqual(served);
        keepReplies(true);
        expect(pass([question, ...short])).toEqual(served);
        tagger = createTagger();
        expect(pass([question, ...short])).toEqual(served);
        // A load floor leaves old numbers in the store and out of memory.
        tagger = createTagger();
        expect(pass([question, ...short], 100)).toEqual(served);
        expect(replayDocument.readReplayEnvelope(db, SESSION).unnumberedTexts).toBeUndefined();
    });

    it("stays without a number when the switch goes off, and later replies get one again", () => {
        keepReplies(true);
        pass([question, ...short]);
        keepReplies(false);
        tagger = createTagger();
        expect(pass([question, ...short, reply("msg_a2", "Done.")])).toEqual([
            "§1§ question",
            "Reading both files.",
            "§3§ file",
            "§4§ Done.",
        ]);
    });

    it("gets the number when the choice cannot be saved", () => {
        keepReplies(true);
        pass([question]);
        db.prepare(
            "UPDATE session_meta SET trailing_blank_decisions='broken' WHERE session_id=?",
        ).run(SESSION);
        expect(() => pass([question, ...short])).not.toThrow();
        expect(pass([question, ...short])[1]).toBe("§2§ Reading both files.");
    });

    it("keeps two texts of one reply, also when the host leaves a part in front of them out", () => {
        keepReplies(true);
        const texts = ["First.", "§9§ Second.", "Third."].map((text) => ({ type: "text", text }));
        const thinking = { type: "reasoning", text: "", providerMetadata: { sig: "s1" } };
        const served = ["§1§ question", "First.", "§3§ Second.", "Third."];
        const saved = spyOn(replayDocument, "updateReplayDocument");
        try {
            const before = { id: "msg_a1", role: "assistant", content: [thinking, ...texts] };
            expect(pass([question, before])).toEqual(served);
            expect(saved).toHaveBeenCalledTimes(1);
            expect(pass([question, { ...before, content: texts }])).toEqual(served);
            expect(saved).toHaveBeenCalledTimes(1);
            // The host can add a text to a reply that was already in a request.
            const longer = [...texts, { type: "text", text: "Fourth." }];
            expect(pass([question, { ...before, content: longer }])).toEqual([
                ...served,
                "Fourth.",
            ]);
        } finally {
            saved.mockRestore();
        }
    });

    it("decides for the newest reply only", () => {
        keepReplies(true);
        const older = [reply("msg_o1", "Older."), user("msg_u2", "next"), reply("msg_o2", "New.")];
        expect(pass([question, ...older])).toEqual([
            "§1§ question",
            "§2§ Older.",
            "§3§ next",
            "New.",
        ]);
    });

    it("does not keep a wrong number of the model, and a drop still names the tag", () => {
        keepReplies(true);
        expect(pass([question, reply("msg_a1", "§9§ Done."), user("msg_u2", "next")])[1]).toBe(
            "§2§ Done.",
        );
        pass([question, reply("msg_b1", "Plain.")]);
        // The host can store a changed text for the same reply. The choice stays.
        expect(pass([question, reply("msg_b1", "§9§ Plain.")])[1]).toBe("Plain.");
        const target = [...last.targets.entries()].find(
            ([, entry]) => entry.message?.info.id === "msg_b1",
        );
        expect(target?.[1].getContent?.()).toBe("Plain.");
        expect(target?.[1].textPrefix).toBe("");
    });
});
