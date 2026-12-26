/// <reference types="bun-types" />

import { describe, expect, it } from "bun:test";
import { runMigrations } from "../../features/magic-context/migrations";
import { initializeDatabase } from "../../features/magic-context/storage-db";
import { getTagsBySession } from "../../features/magic-context/storage-tags";
import { createTagger } from "../../features/magic-context/tagger";
import type { Database as DatabaseType } from "../../shared/sqlite";
import { Database } from "../../shared/sqlite";
import { createExistingTagResolver, type ExistingTagResolver } from "./tag-id-fallback";
import { type MessageLike, tagMessages } from "./transform-operations";

type TestPart = { type: "text"; text: string } | { type: "metadata"; value?: string };

function openTestDb(): DatabaseType {
    const db = new Database(":memory:");
    initializeDatabase(db);
    runMigrations(db);
    return db;
}

function message(id: string, parts: TestPart[]): MessageLike {
    return {
        info: { id, role: "user", sessionID: "ses-fallback" },
        parts,
    } as unknown as MessageLike;
}

function textAt(messages: MessageLike[], messageIndex: number, partIndex: number): string {
    const part = messages[messageIndex]?.parts[partIndex] as { text?: string } | undefined;
    return part?.text ?? "";
}

describe("OpenCode tag id fallback adoption", () => {
    it("unbinds the old content id so a data_version-only cache hit cannot reuse a stale alias", () => {
        const db = openTestDb();
        const sessionId = "ses-fallback";
        const tagger = createTagger();

        // Pass 1: OpenCode exposes the text at part index 1, so the tag is keyed
        // as m-stable:p1. initFromDb records the pre-write data_version signature.
        tagger.initFromDb(sessionId, db);
        const pass1 = [
            message("m-stable", [{ type: "metadata" }, { type: "text", text: "alpha" }]),
        ];
        tagMessages(sessionId, pass1, tagger, db);
        expect(textAt(pass1, 0, 1)).toBe("§1§ alpha");
        expect(tagger.getTag(sessionId, "m-stable:p1", "message")).toBe(1);

        // Pass 2: the same message is now exposed at part index 0. The fallback
        // resolver migrates tag 1 from m-stable:p1 to m-stable:p0 and must drop
        // the old in-memory alias because initFromDb now cache-hits on data_version.
        tagger.initFromDb(sessionId, db);
        const pass2 = [message("m-stable", [{ type: "text", text: "alpha" }])];
        tagMessages(sessionId, pass2, tagger, db);
        expect(textAt(pass2, 0, 0)).toBe("§1§ alpha");
        expect(tagger.getTag(sessionId, "m-stable:p0", "message")).toBe(1);
        expect(tagger.getTag(sessionId, "m-stable:p1", "message")).toBeUndefined();

        // Pass 3: m-stable:p1 is a real new text part. With the stale alias still
        // present this would incorrectly reuse §1§; with unbind+data_version-only
        // caching it allocates §2§ while preserving the migrated §1§ prefix.
        tagger.initFromDb(sessionId, db);
        const pass3 = [
            message("m-stable", [
                { type: "text", text: "alpha" },
                { type: "text", text: "beta" },
            ]),
        ];
        tagMessages(sessionId, pass3, tagger, db);

        expect(textAt(pass3, 0, 0)).toBe("§1§ alpha");
        expect(textAt(pass3, 0, 1)).toBe("§2§ beta");
        expect(
            getTagsBySession(db, sessionId).map((tag) => ({
                tagNumber: tag.tagNumber,
                messageId: tag.messageId,
            })),
        ).toEqual([
            { tagNumber: 1, messageId: "m-stable:p0" },
            { tagNumber: 2, messageId: "m-stable:p1" },
        ]);
    });

    it("cold initFromDb reload preserves byte-identical tag prefixes after restart", () => {
        const db = openTestDb();
        const sessionId = "ses-cold-restart";
        const tagger = createTagger();

        tagger.initFromDb(sessionId, db);
        const firstPass = [
            message("m-one", [{ type: "text", text: "one" }]),
            message("m-two", [{ type: "text", text: "two" }]),
        ];
        tagMessages(sessionId, firstPass, tagger, db);
        expect(firstPass.map((msg) => (msg.parts[0] as { text: string }).text)).toEqual([
            "§1§ one",
            "§2§ two",
        ]);

        const restarted = createTagger();
        restarted.initFromDb(sessionId, db);
        const replayPass = [
            message("m-one", [{ type: "text", text: "one" }]),
            message("m-two", [{ type: "text", text: "two" }]),
        ];
        tagMessages(sessionId, replayPass, restarted, db);

        expect(replayPass.map((msg) => (msg.parts[0] as { text: string }).text)).toEqual([
            "§1§ one",
            "§2§ two",
        ]);
        expect(restarted.assignTag(sessionId, "m-three:p0", "message", 3, db)).toBe(3);
    });

    it("never hands a tag allocated earlier in the same pass to a later part through the ordinal fallback", () => {
        const db = openTestDb();
        const sessionId = "ses-fallback";
        const tagger = createTagger();

        // Pass 1: two text parts at indexes 1 and 2 get tags 1 and 2.
        tagger.initFromDb(sessionId, db);
        const pass1 = [
            message("m-shift", [
                { type: "metadata" },
                { type: "text", text: "alpha" },
                { type: "text", text: "beta" },
            ]),
        ];
        tagMessages(sessionId, pass1, tagger, db);
        expect([textAt(pass1, 0, 1), textAt(pass1, 0, 2)]).toEqual(["§1§ alpha", "§2§ beta"]);

        // Pass 2: the text parts move to indexes 2, 3 and 4. Index 3 has no tag,
        // so the walk allocates a new one there; that allocation changes the
        // assignment count and rebuilds the fallback view, which then lists the
        // just-allocated tag at the ordinal index 4 looks up.
        tagger.initFromDb(sessionId, db);
        const pass2 = [
            message("m-shift", [
                { type: "metadata" },
                { type: "metadata" },
                { type: "text", text: "alpha" },
                { type: "text", text: "beta" },
                { type: "text", text: "gamma" },
            ]),
        ];
        tagMessages(sessionId, pass2, tagger, db);

        const served = [2, 3, 4].map((index) => /^§(\d+)§/.exec(textAt(pass2, 0, index))?.[1]);
        expect(served.every((tag) => tag !== undefined)).toBe(true);
        expect(new Set(served).size).toBe(served.length);
        const owners = new Map<number, string>();
        for (const [contentId, tagNumber] of tagger.getAssignments(sessionId)) {
            expect(owners.get(tagNumber)).toBeUndefined();
            owners.set(tagNumber, contentId);
        }
    });
});

/** Reference: rebuild the stable ordinal view whenever the assignment count changes. */
function rebuildingResolver(
    assignments: Map<string, number>,
): Pick<ExistingTagResolver, "close" | "resolve"> {
    let size = -1;
    let scoped = new Map<string, Array<{ id: string; tag: number; index: number }>>();
    const claimed = new Set<string>();
    const used = new Set<number>();
    return {
        close() {},
        resolve(owner, kind, id, ordinal, options) {
            const accept = options?.accept ?? (() => true);
            claimed.add(id);
            const exact = assignments.get(id);
            if (exact !== undefined && accept(exact)) {
                used.add(exact);
                return exact;
            }
            if (size !== assignments.size) {
                size = assignments.size;
                scoped = new Map();
                for (const [key, tag] of assignments) {
                    const match = /^(.*):(p|file)(\d+)$/.exec(key);
                    if (!match) continue;
                    const group = `${match[1]}:${match[2]}`;
                    const entries = scoped.get(group) ?? [];
                    entries.push({ id: key, tag, index: Number.parseInt(match[3], 10) });
                    scoped.set(group, entries);
                }
                for (const entries of scoped.values()) entries.sort((a, b) => a.index - b.index);
            }
            const entry = scoped.get(`${owner}:${kind === "message" ? "p" : "file"}`)?.[ordinal];
            if (!entry || used.has(entry.tag) || claimed.has(entry.id) || !accept(entry.tag))
                return undefined;
            assignments.delete(entry.id);
            assignments.set(id, entry.tag);
            used.add(entry.tag);
            return entry.tag;
        },
    };
}

it("keeps the rebuilding resolver's answers over generated legacy and growing histories", () => {
    const db = openTestDb();
    try {
        let rng = 0x1124;
        function pick(limit: number): number {
            rng = (Math.imul(rng, 1664525) + 1013904223) >>> 0;
            return (rng >>> 12) % limit;
        }
        let fallbacks = 0;
        let misses = 0;
        for (let history = 0; history < 80; history++) {
            const session = `generated-${history}`;
            const tagger = createTagger();
            const oldMap = new Map<string, number>();
            const resolver = createExistingTagResolver(session, tagger, db);
            const reference = rebuildingResolver(oldMap);
            let count = 0;
            const bind = (id: string) => {
                tagger.bindTag(session, id, ++count);
                oldMap.set(id, count);
            };
            try {
                for (let row = 0; row < 20; row++) {
                    const owner = `origin:${row}`;
                    bind(owner); // Unscoped legacy rows do not occupy a part ordinal.
                    for (const suffix of ["p02", "p2", "p5", "p8", "file1", "file6"])
                        if (pick(4) !== 0) bind(`${owner}:${suffix}`);
                }
                for (let step = 0; step < 100; step++) {
                    const owner = `origin:${pick(28)}`;
                    const kind = pick(4) === 0 ? "file" : "message";
                    const id = `${owner}:${kind === "file" ? "file" : "p"}${pick(10)}`;
                    if (pick(8) === 0) {
                        tagger.unbindTag(session, id);
                        oldMap.delete(id);
                        bind(id);
                    }
                    const ordinal = pick(5);
                    const rejected = pick(count + 2);
                    const options = { accept: (tag: number) => tag !== rejected };
                    const wasExact = oldMap.get(id);
                    const expected = reference.resolve(owner, kind, id, ordinal, options);
                    expect(resolver.resolve(owner, kind, id, ordinal, options)).toBe(expected);
                    if (expected !== undefined && expected !== wasExact) fallbacks++;
                    if (expected === undefined) {
                        misses++;
                        if (!oldMap.has(id) && pick(2) === 0) bind(id);
                    }
                }
                expect([...tagger.getAssignments(session)]).toEqual([...oldMap]);
            } finally {
                resolver.close();
            }
        }
        expect(fallbacks).toBeGreaterThan(100);
        expect(misses).toBeGreaterThan(1_000);
    } finally {
        db.close();
    }
});

it("does not enumerate all assignments again when a new message gets a tag", () => {
    const db = openTestDb();
    const session = "growing-index";
    const tagger = createTagger();
    const assignments = tagger.getAssignments(session);
    let enumerations = 0;
    Object.defineProperty(assignments, Symbol.iterator, {
        value: () => {
            enumerations++;
            return Map.prototype.entries.call(assignments);
        },
    });
    const resolver = createExistingTagResolver(session, tagger, db);
    try {
        for (let i = 0; i < 1_000; i++) {
            const owner = `new-${i}`;
            const id = `${owner}:p0`;
            expect(resolver.resolve(owner, "message", id, 0)).toBeUndefined();
            tagger.bindTag(session, id, i + 1);
        }
        expect(enumerations).toBe(1);
    } finally {
        resolver.close();
        db.close();
    }
});
