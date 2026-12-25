/// <reference types="bun-types" />

import { describe, expect, it } from "bun:test";
import {
    COMMIT_VERB_PATTERN,
    commitHashMentions,
    textMentionsRecentCommit,
} from "./commit-detection";

describe("textMentionsRecentCommit", () => {
    it("fires on a hash + commit-action verb in the same text", () => {
        expect(textMentionsRecentCommit("Committed abc1234 with the fix")).toBe(true);
        expect(textMentionsRecentCommit("merged a1b2c3d into main")).toBe(true);
        expect(textMentionsRecentCommit("rebased onto feedb4d cleanly")).toBe(true);
        expect(textMentionsRecentCommit("cherry-picked deadbeef")).toBe(true);
    });

    it("does NOT fire on a hash alone, or the bare word 'hash'/'sha' + hex", () => {
        expect(textMentionsRecentCommit("the value is abc1234")).toBe(false);
        // 'hash'/'sha' are intentionally NOT commit-action verbs (parity contract).
        expect(textMentionsRecentCommit("hash is abc1234567")).toBe(false);
        expect(textMentionsRecentCommit("sha abc1234")).toBe(false);
    });

    it("does NOT fire on a verb alone (no hash)", () => {
        expect(textMentionsRecentCommit("I will commit later")).toBe(false);
    });

    it("respects the 7-12 hex length bound", () => {
        expect(textMentionsRecentCommit("committed abc12")).toBe(false); // too short
        expect(textMentionsRecentCommit("committed abc1234567890abcdef")).toBe(false); // too long
    });

    it("does not match commit-ish words that are not commit actions", () => {
        expect(COMMIT_VERB_PATTERN.test("commitment to abc1234")).toBe(false);
        expect(COMMIT_VERB_PATTERN.test("a merger of abc1234")).toBe(false);
    });
});

describe("commitHashMentions", () => {
    it("keeps the action local to a part, not necessarily adjacent to the hash", () => {
        const text = "Committed the parser fix and the tests, see 7654ABC.";
        expect([...commitHashMentions(text)]).toEqual(["7654abc"]);
        expect(textMentionsRecentCommit(text)).toBe(true);
        expect([...commitHashMentions(text)]).toEqual(["7654abc"]);
    });

    it("accepts punctuation but not extensions, ranges, or plain numbers", () => {
        const text = "Committed (7654abc), `feedb4d`, [def5678] and 123456ABCDEF.";
        expect([...commitHashMentions(text)]).toEqual([
            "7654abc",
            "feedb4d",
            "def5678",
            "123456abcdef",
        ]);
        for (const value of [
            "1234567 tokens",
            "20261224",
            "7654abc.md",
            "7654abc.*",
            "7654abc.**/src",
            "7654abc..8765bcd",
            "7654abc...8765bcd",
        ]) {
            expect(textMentionsRecentCommit(`Committed ${value}`)).toBe(false);
        }
        expect(textMentionsRecentCommit("(Committed 7654abc.) Next.")).toBe(true);
        expect(textMentionsRecentCommit("**Committed 7654abc.**")).toBe(true);
    });

    it("does not split a decomposed accent from a name", () => {
        expect(textMentionsRecentCommit("Committed é7654abc".normalize("NFD"))).toBe(false);
        expect(textMentionsRecentCommit("Committed 7654abć/report".normalize("NFD"))).toBe(false);
    });

    it("does not match either end of a name or path", () => {
        for (const join of ["x", "é", "中", "٣", "_", "-", "/", "\\", "@", "#", "."]) {
            expect(textMentionsRecentCommit(`Committed ${join}7654abc`)).toBe(false);
            expect(textMentionsRecentCommit(`Committed 7654abc${join}file`)).toBe(false);
        }
    });
});
