/// <reference types="bun-types" />

import { describe, expect, it } from "bun:test";
import { runMigrations } from "../features/magic-context/migrations";
import type { ContextDatabase } from "../features/magic-context/storage";
import { initializeDatabase } from "../features/magic-context/storage-db";
import type { Tagger, ToolTagAccounting } from "../features/magic-context/tagger";
import { createTagger } from "../features/magic-context/tagger";
import { Database } from "./sqlite";
import { type TagTranscriptOptions, tagTranscript } from "./tag-transcript";
import type { Transcript, TranscriptPart, TranscriptPartKind } from "./transcript";

class FakeTagger implements Tagger {
    private nextTag = 1;
    private toolTags = new Map<string, number>();
    readonly owners: string[] = [];
    readonly byteSizes = new Map<number, number>();
    private readonly toolAccounting = new Map<number, ToolTagAccounting>();

    assignTag(): number {
        return this.nextTag++;
    }

    getTag(): number | undefined {
        return undefined;
    }

    assignToolTag(
        _sessionId: string,
        callId: string,
        ownerMsgId: string,
        byteSize: number,
    ): number {
        const key = `${ownerMsgId}\0${callId}`;
        const existing = this.toolTags.get(key);
        if (existing !== undefined) return existing;
        const tag = this.nextTag++;
        this.toolTags.set(key, tag);
        this.byteSizes.set(tag, byteSize);
        this.owners.push(ownerMsgId);
        return tag;
    }

    getToolTag(_sessionId: string, callId: string, ownerMsgId: string): number | undefined {
        return this.toolTags.get(`${ownerMsgId}\0${callId}`);
    }

    getToolTagAccounting(
        _sessionId: string,
        callId: string,
        ownerMsgId: string,
    ): ToolTagAccounting | undefined {
        const tag = this.getToolTag(_sessionId, callId, ownerMsgId);
        return tag === undefined ? undefined : this.toolAccounting.get(tag);
    }

    setToolTagAccounting(
        _sessionId: string,
        tagNumber: number,
        accounting: ToolTagAccounting,
    ): void {
        this.toolAccounting.set(tagNumber, accounting);
    }

    bindTag(): void {}

    bindToolTag(_sessionId: string, callId: string, ownerMsgId: string, tagNumber: number): void {
        this.toolTags.set(`${ownerMsgId}\0${callId}`, tagNumber);
    }

    getAssignments(): ReadonlyMap<string, number> {
        return this.toolTags;
    }

    resetCounter(): void {
        this.nextTag = 1;
    }

    getCounter(): number {
        return this.nextTag - 1;
    }

    initFromDb(): void {}

    cleanup(): void {}
}

class TestPart implements TranscriptPart {
    constructor(
        readonly kind: TranscriptPartKind,
        readonly id: string | undefined,
        private text: string,
        private readonly toolName = "read",
    ) {}

    getText(): string | undefined {
        return this.text;
    }

    setText(newText: string): boolean {
        if (this.text === newText) return false;
        this.text = newText;
        return true;
    }

    setToolOutput(newText: string): boolean {
        return this.setText(newText);
    }

    getToolMetadata(): { toolName: string | undefined; inputByteSize: number } {
        return {
            toolName: this.toolName,
            inputByteSize: this.kind === "tool_use" ? this.text.length : 0,
        };
    }

    replaceWithSentinel(sentinelText: string): boolean {
        return this.setText(sentinelText);
    }
}

class ThrowingToolOutputPart extends TestPart {
    setToolOutput(): boolean {
        throw new Error("setToolOutput on assistant part");
    }
}

class NonTextToolResultPart extends TestPart {
    constructor(
        id: string,
        readonly content: unknown,
    ) {
        super("tool_result", id, "");
    }

    getText(): string | undefined {
        return undefined;
    }

    setText(): boolean {
        return false;
    }
}

class FakeDb {
    readonly byteSizeUpdates: Array<{ byteSize: number; sessionId: string; tagNumber: number }> =
        [];
    readonly tokenCountUpdates: Array<{
        sessionId: string;
        tagNumber: number;
        tokenCount: number;
    }> = [];

    prepare(sql: string): { run: (...args: unknown[]) => void } {
        return {
            run: (...args: unknown[]) => {
                const [value, sessionId, tagNumber] = args;
                if (
                    typeof value !== "number" ||
                    typeof sessionId !== "string" ||
                    typeof tagNumber !== "number"
                ) {
                    return;
                }
                if (sql.startsWith("UPDATE tags SET byte_size =")) {
                    this.byteSizeUpdates.push({ byteSize: value, sessionId, tagNumber });
                } else if (sql.startsWith("UPDATE tags SET token_count =")) {
                    this.tokenCountUpdates.push({
                        sessionId,
                        tagNumber,
                        tokenCount: value,
                    });
                }
            },
        };
    }
}

describe("tagTranscript tool aggregation", () => {
    it("keeps repeated callIds in separate owner-scoped aggregate targets", () => {
        const tagger = new FakeTagger();
        const firstUse = new TestPart("tool_use", "read:32", '{"file":"long-a"}');
        const firstResult = new TestPart("tool_result", "read:32", "r1");
        const secondUse = new TestPart("tool_use", "read:32", '{"file":"long-b"}');
        const secondResult = new TestPart("tool_result", "read:32", "r2");
        const transcript: Transcript = {
            harness: "pi",
            messages: [
                { info: { id: "assistant-1", role: "assistant" }, parts: [firstUse] },
                { info: { id: "user-1", role: "user" }, parts: [firstResult] },
                { info: { id: "assistant-2", role: "assistant" }, parts: [secondUse] },
                { info: { id: "user-2", role: "user" }, parts: [secondResult] },
            ],
            commit() {},
        };

        const { targets } = tagTranscript(
            "session-1",
            transcript,
            tagger,
            new FakeDb() as unknown as ContextDatabase,
        );

        const firstTag = tagger.getToolTag("session-1", "read:32", "assistant-1");
        const secondTag = tagger.getToolTag("session-1", "read:32", "assistant-2");
        expect(firstTag).toBeDefined();
        expect(secondTag).toBeDefined();
        expect(firstTag).not.toBe(secondTag);
        expect(tagger.owners).toEqual(["assistant-1", "assistant-2"]);
        expect(targets.size).toBe(2);

        expect(targets.get(firstTag ?? -1)?.drop()).toBe("removed");
        expect(firstUse.getText()).toBe(`[dropped §${firstTag}§]`);
        expect(firstResult.getText()).toBe(`[dropped §${firstTag}§]`);
        expect(secondUse.getText()).toBe('{"file":"long-b"}');
        expect(secondResult.getText()).toContain("r2");
    });

    it("truncates assistant tool_use parts via text fallback when setToolOutput asserts", () => {
        const tagger = new FakeTagger();
        const toolUse = new ThrowingToolOutputPart("tool_use", "read:99", '{"file":"long-a"}');
        const toolResult = new TestPart("tool_result", "read:99", "result");
        const transcript: Transcript = {
            harness: "pi",
            messages: [
                { info: { id: "assistant-1", role: "assistant" }, parts: [toolUse] },
                { info: { id: "user-1", role: "user" }, parts: [toolResult] },
            ],
            commit() {},
        };

        const { targets } = tagTranscript(
            "session-1",
            transcript,
            tagger,
            new FakeDb() as unknown as ContextDatabase,
        );
        const tag = tagger.getToolTag("session-1", "read:99", "assistant-1");

        let result: "truncated" | "absent" | undefined;
        expect(() => {
            result = targets.get(tag ?? -1)?.truncate?.();
        }).not.toThrow();
        expect(result).toBe("truncated");
        // Skeleton-drop now renders the one canonical placeholder, not a
        // separate "[truncated]" vocabulary.
        expect(toolUse.getText()).toBe(`[dropped \u00a7${tag}\u00a7]`);
        expect(toolResult.getText()).toBe(`[dropped \u00a7${tag}\u00a7]`);
    });

    it("drops every contiguous folded tool_result block for the paired callId", () => {
        const tagger = new FakeTagger();
        const toolUse = new TestPart("tool_use", "read:multi", '{"file":"long-a"}');
        const firstResult = new TestPart("tool_result", "read:multi", "r1");
        const secondResult = new TestPart("tool_result", "read:multi", "r2");
        const transcript: Transcript = {
            harness: "pi",
            messages: [
                { info: { id: "assistant-1", role: "assistant" }, parts: [toolUse] },
                { info: { id: "user-1", role: "user" }, parts: [firstResult, secondResult] },
            ],
            commit() {},
        };

        const { targets } = tagTranscript(
            "session-1",
            transcript,
            tagger,
            new FakeDb() as unknown as ContextDatabase,
        );
        const tag = tagger.getToolTag("session-1", "read:multi", "assistant-1");

        expect(targets.size).toBe(1);
        expect(targets.get(tag ?? -1)?.drop()).toBe("removed");
        expect(toolUse.getText()).toBe(`[dropped §${tag}§]`);
        expect(firstResult.getText()).toBe(`[dropped §${tag}§]`);
        expect(secondResult.getText()).toBe(`[dropped §${tag}§]`);
    });

    it("pairs a reused callId result with the nearest previous unresolved owner", () => {
        const tagger = new FakeTagger();
        const olderUse = new TestPart("tool_use", "read:reused", '{"file":"older"}');
        const nearestUse = new TestPart("tool_use", "read:reused", '{"file":"nearest"}');
        const result = new TestPart("tool_result", "read:reused", "nearest result");
        const transcript: Transcript = {
            harness: "pi",
            messages: [
                { info: { id: "assistant-old", role: "assistant" }, parts: [olderUse] },
                { info: { id: "assistant-near", role: "assistant" }, parts: [nearestUse] },
                { info: { id: "user-result", role: "user" }, parts: [result] },
            ],
            commit() {},
        };

        const { targets } = tagTranscript(
            "session-1",
            transcript,
            tagger,
            new FakeDb() as unknown as ContextDatabase,
        );

        const olderTag = tagger.getToolTag("session-1", "read:reused", "assistant-old");
        const nearestTag = tagger.getToolTag("session-1", "read:reused", "assistant-near");
        expect(olderTag).toBeDefined();
        expect(nearestTag).toBeDefined();
        expect(olderTag).not.toBe(nearestTag);

        expect(targets.get(nearestTag ?? -1)?.drop()).toBe("removed");
        expect(olderUse.getText()).toBe('{"file":"older"}');
        expect(nearestUse.getText()).toBe(`[dropped §${nearestTag}§]`);
        expect(result.getText()).toBe(`[dropped §${nearestTag}§]`);
    });

    it("reuses owner-scoped identities without collapsing duplicate callIds", () => {
        const tagger = new FakeTagger();
        const seedDb = new FakeDb();
        const seedTranscript: Transcript = {
            harness: "pi",
            messages: [
                {
                    info: { id: "assistant-old", role: "assistant" },
                    parts: [new TestPart("tool_use", "duplicate-call", '{"turn":1}')],
                },
                {
                    info: { id: "user-old", role: "user" },
                    parts: [new TestPart("tool_result", "duplicate-call", "old result")],
                },
                {
                    info: { id: "assistant-new", role: "assistant" },
                    parts: [new TestPart("tool_use", "duplicate-call", '{"turn":2}')],
                },
                {
                    info: { id: "user-new", role: "user" },
                    parts: [new TestPart("tool_result", "duplicate-call", "new result")],
                },
            ],
            commit() {},
        };
        tagTranscript(
            "session-duplicate-reuse",
            seedTranscript,
            tagger,
            seedDb as unknown as ContextDatabase,
        );

        const reusedParts = {
            oldUse: new TestPart("tool_use", "duplicate-call", '{"turn":1}'),
            oldResult: new TestPart("tool_result", "duplicate-call", "old result"),
            newUse: new TestPart("tool_use", "duplicate-call", '{"turn":2}'),
            newResult: new TestPart("tool_result", "duplicate-call", "new result"),
        };
        const reusedTranscript: Transcript = {
            harness: "pi",
            messages: [
                {
                    info: { id: "assistant-old", role: "assistant" },
                    parts: [reusedParts.oldUse],
                },
                {
                    info: { id: "user-old", role: "user" },
                    parts: [reusedParts.oldResult],
                },
                {
                    info: { id: "assistant-new", role: "assistant" },
                    parts: [reusedParts.newUse],
                },
                {
                    info: { id: "user-new", role: "user" },
                    parts: [reusedParts.newResult],
                },
            ],
            commit() {},
        };
        const reuseDb = new FakeDb();
        const reused = tagTranscript(
            "session-duplicate-reuse",
            reusedTranscript,
            tagger,
            reuseDb as unknown as ContextDatabase,
            {
                reuseMessageIds: new Set([
                    "assistant-old",
                    "user-old",
                    "assistant-new",
                    "user-new",
                ]),
            },
        );

        const oldTag = tagger.getToolTag(
            "session-duplicate-reuse",
            "duplicate-call",
            "assistant-old",
        );
        const newTag = tagger.getToolTag(
            "session-duplicate-reuse",
            "duplicate-call",
            "assistant-new",
        );
        expect(oldTag).toBeDefined();
        expect(newTag).toBeDefined();
        expect(oldTag).not.toBe(newTag);
        expect(reused.targets.size).toBe(2);
        expect(reusedParts.oldResult.getText()).toBe(`§${oldTag}§ old result`);
        expect(reusedParts.newResult.getText()).toBe(`§${newTag}§ new result`);
        expect(reuseDb.byteSizeUpdates).toEqual([]);
    });

    it("backfills a newly appended result after reusing its stable invocation", () => {
        const tagger = new FakeTagger();
        const callId = "late-result";
        tagTranscript(
            "session-late-result",
            {
                harness: "pi",
                messages: [
                    {
                        info: { id: "assistant-owner", role: "assistant" },
                        parts: [new TestPart("tool_use", callId, '{"path":"a"}')],
                    },
                ],
                commit() {},
            },
            tagger,
            new FakeDb() as unknown as ContextDatabase,
        );

        const result = new TestPart("tool_result", callId, "late output");
        const db = new FakeDb();
        tagTranscript(
            "session-late-result",
            {
                harness: "pi",
                messages: [
                    {
                        info: { id: "assistant-owner", role: "assistant" },
                        parts: [new TestPart("tool_use", callId, '{"path":"a"}')],
                    },
                    {
                        info: { id: "user-result", role: "user" },
                        parts: [result],
                    },
                ],
                commit() {},
            },
            tagger,
            db as unknown as ContextDatabase,
            { reuseMessageIds: new Set(["assistant-owner"]) },
        );

        const tag = tagger.getToolTag("session-late-result", callId, "assistant-owner");
        expect(result.getText()).toBe(`§${tag}§ late output`);
        expect(db.byteSizeUpdates.some((update) => update.tagNumber === tag)).toBe(true);
    });

    it("persists the same grown folded-result accounting with reuse or full derivation", () => {
        interface AccountingRow {
            tagNumber: number;
            byteSize: number;
            tokenCount: number;
        }

        const runScenario = (reuse: boolean): { before: AccountingRow; after: AccountingRow } => {
            const db = new Database(":memory:");
            initializeDatabase(db);
            runMigrations(db);
            const sessionId = reuse ? "session-grown-reuse" : "session-grown-derive";
            const tagger = createTagger();
            tagger.initFromDb(sessionId, db);
            const callId = "folded-growth";
            const makeTranscript = (resultText: string): Transcript => ({
                harness: "pi",
                messages: [
                    {
                        info: { id: "assistant-owner", role: "assistant" },
                        parts: [new TestPart("tool_use", callId, '{"path":"a"}')],
                    },
                    {
                        // Pi folds the tool result into this following user entry, so
                        // reuse is decided from the user's stable id.
                        info: { id: "user-fold-target", role: "user" },
                        parts: [new TestPart("tool_result", callId, resultText)],
                    },
                ],
                commit() {},
            });
            const readAccounting = (): AccountingRow => {
                const row = db
                    .prepare(
                        "SELECT tag_number AS tagNumber, byte_size AS byteSize, token_count AS tokenCount FROM tags WHERE session_id = ? AND type = 'tool'",
                    )
                    .get(sessionId) as AccountingRow | null;
                if (!row) throw new Error("missing tool accounting row");
                return row;
            };

            tagTranscript(sessionId, makeTranscript("small result"), tagger, db);
            const before = readAccounting();
            const nextPassTagger = createTagger();
            nextPassTagger.initFromDb(sessionId, db);
            tagTranscript(
                sessionId,
                makeTranscript("larger result ".repeat(80)),
                nextPassTagger,
                db,
                {
                    reuseMessageIds: reuse
                        ? new Set(["assistant-owner", "user-fold-target"])
                        : undefined,
                },
            );
            const after = readAccounting();
            db.close();
            return { before, after };
        };

        const reused = runScenario(true);
        const derived = runScenario(false);
        expect(reused.after.tagNumber).toBe(reused.before.tagNumber);
        expect(reused.after.byteSize).toBeGreaterThan(reused.before.byteSize);
        expect(reused.after.tokenCount).toBeGreaterThan(reused.before.tokenCount);
        expect(reused.after).toEqual(derived.after);
    });

    it("accounts non-text tool_result content when ranking tool output byte size", () => {
        const tagger = new FakeTagger();
        const db = new FakeDb();
        const toolUse = new TestPart("tool_use", "read:image", "{}");
        const caption = new TestPart("tool_result", "read:image", "c");
        const image = new NonTextToolResultPart("read:image", {
            type: "image",
            data: "x".repeat(512),
            mediaType: "image/png",
        });
        const transcript: Transcript = {
            harness: "pi",
            messages: [
                { info: { id: "assistant-1", role: "assistant" }, parts: [toolUse] },
                { info: { id: "user-1", role: "user" }, parts: [caption, image] },
            ],
            commit() {},
        };

        tagTranscript("session-1", transcript, tagger, db as unknown as ContextDatabase);

        const tag = tagger.getToolTag("session-1", "read:image", "assistant-1");
        expect(tag).toBeDefined();
        // byte_size is OUTPUT-only: the tag reserves at 0 on the tool_use
        // occurrence (args live in inputByteSize), then updates to the real
        // result payload size when the tool_result (incl. the non-text image
        // block) is seen — proving non-text content is byte-accounted.
        expect(tagger.byteSizes.get(tag ?? -1)).toBe(0);
        // Two tool_result blocks (caption text + image) under one callId; the
        // tag byte_size climbs to the LARGEST output block (the image > 512B).
        const updatesForTag = db.byteSizeUpdates.filter((u) => u.tagNumber === tag);
        expect(updatesForTag.length).toBeGreaterThanOrEqual(1);
        expect(Math.max(...updatesForTag.map((u) => u.byteSize))).toBeGreaterThan(512);
    });
});

describe("tagTranscript with stored tags only", () => {
    const build = (withNewRows: boolean) => {
        const rows: [id: string, role: string, parts: TestPart[]][] = [
            [
                "answer",
                "assistant",
                [
                    new TestPart("text", undefined, "first"),
                    new TestPart("text", undefined, "second"),
                    new TestPart("tool_use", "call-1", '{"file":"a"}'),
                    new TestPart("tool_use", undefined, '{"file":"b"}'),
                ],
            ],
            ["result", "user", [new TestPart("tool_result", "call-1", "body")]],
        ];
        if (withNewRows) {
            rows[0][2].push(new TestPart("text", undefined, "third"));
            rows.push(
                [
                    "new-answer",
                    "assistant",
                    [
                        new TestPart("text", undefined, "new text"),
                        new TestPart("tool_use", "call-2", '{"file":"c"}'),
                        new TestPart("tool_use", undefined, '{"file":"d"}'),
                    ],
                ],
                [
                    "new-result",
                    "user",
                    [
                        new TestPart("tool_result", "call-2", "new body"),
                        new TestPart("tool_result", "call-2", "more of it"),
                    ],
                ],
            );
        }
        const transcript: Transcript = {
            harness: "pi",
            messages: rows.map(([id, role, parts]) => ({ info: { id, role }, parts })),
            commit() {},
        };
        const texts = () => rows.flatMap(([, , parts]) => parts.map((part) => part.getText()));
        return { transcript, texts };
    };

    it("sends stored numbers, from memory or the database, and gives out none", () => {
        const db = new Database(":memory:");
        initializeDatabase(db);
        runMigrations(db);
        const sessionId = "stored-only";
        const tagger = createTagger();
        const own = build(false);
        const ownTargets = tagTranscript(sessionId, own.transcript, tagger, db).targets;
        const stored = () =>
            ["tags", "source_contents", "session_meta"].map((table) =>
                db.prepare(`SELECT * FROM ${table}`).all(),
            );
        const before = stored();
        const assignments = [...tagger.getAssignments(sessionId)];

        for (const reader of [tagger, createTagger()]) {
            const beside = build(true);
            const { targets } = tagTranscript(sessionId, beside.transcript, reader, db, {
                storedTagsOnly: true,
            });
            expect(beside.texts()).toEqual([
                ...own.texts().slice(0, 4),
                "third",
                own.texts()[4],
                "new text",
                '{"file":"c"}',
                '{"file":"d"}',
                "new body",
                "more of it",
            ]);
            expect([...targets.keys()]).toEqual([...ownTargets.keys()]);
            expect(stored()).toEqual(before);
        }
        expect([...tagger.getAssignments(sessionId)]).toEqual(assignments);
        expect(own.texts()[4]).toMatch(/^§\d+§ body$/);

        const later = build(true);
        const { targets } = tagTranscript(sessionId, later.transcript, tagger, db);
        expect(targets.size).toBe(ownTargets.size + 4);
        db.close();
    });
});

describe("tagTranscript texts without a number", () => {
    const written = "Reading both files.";

    /** One pass over a reply whose text the model wrote without a number. */
    function run(options: TagTranscriptOptions, replyId = "a1") {
        const db = new Database(":memory:");
        initializeDatabase(db);
        runMigrations(db);
        const tagger = createTagger();
        const kept: Array<[string, readonly number[]]> = [];
        const saved = new Set<string>();
        const pass = (extra: TagTranscriptOptions) => {
            let text = written;
            const part = {
                kind: "text",
                getText: () => text,
                setText: (value: string) => {
                    text = value;
                    return true;
                },
            } as unknown as TranscriptPart;
            const transcript = {
                harness: "pi",
                messages: [{ info: { id: replyId, role: "assistant" }, parts: [part] }],
                commit: () => {},
            } as Transcript;
            const { targets } = tagTranscript("ses", transcript, tagger, db, {
                unnumberedReplies: {
                    has: (id, position) => saved.has(`${id}:${position}`),
                    keep: (id, positions) => {
                        kept.push([id, positions]);
                        for (const position of positions) saved.add(`${id}:${position}`);
                    },
                },
                newestReply: {
                    messageId: "a1",
                    isAsWritten: (position, value) => position === 0 && value === written,
                },
                ...extra,
            });
            return { text: () => text, targets };
        };
        return { kept, pass, first: pass(options) };
    }

    it("keeps the newest reply as written, and a drop still names its tag", () => {
        const { kept, first } = run({});
        expect(kept).toEqual([["a1", [0]]]);
        expect(first.text()).toBe(written);
        expect(first.targets.get(1)?.textPrefix).toBe("");
        first.targets.get(1)?.setContent("[dropped §1§]");
        expect(first.text()).toBe("[dropped §1§]");
    });

    it("numbers an older reply", () => {
        const { kept, first } = run({}, "a0");
        expect(kept).toEqual([]);
        expect(first.text()).toBe(`§1§ ${written}`);
    });

    it("chooses nothing for a text that has a tag, also under a content-derived id", () => {
        const drifted = { textIdentityDriftMessageIds: new Set(["a1"]) };
        for (const options of [{}, drifted]) {
            const { kept, pass } = run({ ...options, newestReply: undefined });
            expect(pass(options).text()).toBe(`§1§ ${written}`);
            expect(kept).toEqual([]);
        }
    });

    it("chooses nothing in a side turn or while numbers are not shown", () => {
        const { kept, pass } = run({ storedTagsOnly: true });
        pass({ skipPrefixInjection: true });
        expect(kept).toEqual([]);
    });

    it("chooses nothing for a text that the model did not write so", () => {
        const { kept, first } = run({
            newestReply: { messageId: "a1", isAsWritten: () => false },
        });
        expect(kept).toEqual([]);
        expect(first.text()).toBe(`§1§ ${written}`);
    });
});
