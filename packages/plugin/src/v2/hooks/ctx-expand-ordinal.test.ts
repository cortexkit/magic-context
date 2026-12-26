import { describe, expect, it, spyOn } from "bun:test";
import { join } from "node:path";

import { runMigrations } from "../../features/magic-context/migrations";
import { initializeDatabase } from "../../features/magic-context/storage-db";
import { insertTag } from "../../features/magic-context/storage-tags";
import { setBoundedRawMessageProvider } from "../../hooks/magic-context/read-session-chunk";
import { estimateTokens } from "../../hooks/magic-context/read-session-formatting";
import { Database } from "../../shared/sqlite";
import { createTestTempDir } from "../../shared/test-temp-dir";
import { createCtxExpandTools } from "../../tools/ctx-expand/tools";
import { stopV2ArchiveReader } from "../../tools/ctx-expand/v2-archive-reader";
import { IMPORTED_MC_SUMMARY } from "../imported-compaction";
import { V2StoreReader } from "../store-reader";
import { createV2RecoveryAttachments } from "./expand-attachments";
import { readV2ExpandRange } from "./expand-range";
import { createV2RawMessageProvider, createV2RawMessageReader } from "./store";

const SESSION_ID = "ses-expand-out-of-range";
const FIRST_MESSAGE_TEXT = "first source text must never be labelled as 9999";

function createSessionDatabase(path: string): Database {
    const db = new Database(path);
    db.exec(`
        CREATE TABLE session_message(
            id TEXT PRIMARY KEY,
            session_id TEXT NOT NULL,
            type TEXT NOT NULL,
            seq INTEGER NOT NULL,
            time_created INTEGER NOT NULL DEFAULT 0,
            data TEXT NOT NULL
        );
        CREATE TABLE compartments(
            session_id TEXT NOT NULL,
            end_message INTEGER,
            rebase_status TEXT
        );
    `);
    const insert = db.prepare(
        "INSERT INTO session_message(id, session_id, type, seq, data) VALUES (?, ?, ?, ?, ?)",
    );
    insert.run("user-1", SESSION_ID, "user", 1, JSON.stringify({ text: FIRST_MESSAGE_TEXT }));
    insert.run(
        "assistant-2",
        SESSION_ID,
        "assistant",
        2,
        JSON.stringify({ content: [{ type: "text", text: "second message text" }] }),
    );
    insert.run("user-3", SESSION_ID, "user", 3, JSON.stringify({ text: "third message text" }));
    return db;
}

function addImportedMarker(db: Database, id: string, seq: number, summary = IMPORTED_MC_SUMMARY) {
    db.prepare(
        "INSERT INTO session_message(id,session_id,type,seq,data) VALUES (?,?,'compaction',?,?)",
    ).run(id, SESSION_ID, seq, JSON.stringify({ status: "completed", summary }));
}

function createLegacyTables(db: Database) {
    db.exec(`CREATE TABLE message(id TEXT PRIMARY KEY, session_id TEXT NOT NULL, data TEXT NOT NULL);
        CREATE TABLE part(id TEXT PRIMARY KEY, message_id TEXT NOT NULL, session_id TEXT NOT NULL,
                          time_created INTEGER NOT NULL, data TEXT NOT NULL);
        CREATE INDEX part_message_id_idx ON part(message_id);`);
}

function addLegacyUser(db: Database, id: string, text?: string) {
    db.prepare("INSERT INTO message VALUES (?, ?, ?)").run(id, SESSION_ID, '{"role":"user"}');
    if (text !== undefined) addLegacyPart(db, id, "first", 1, { type: "text", text });
}

function addLegacyPart(db: Database, id: string, suffix: string, time: number, data: unknown) {
    db.prepare("INSERT INTO part VALUES (?, ?, ?, ?, ?)").run(
        `${id}-${suffix}`,
        id,
        SESSION_ID,
        time,
        JSON.stringify(data),
    );
}

const recoveredHeading = (ordinal: number) =>
    `Not numbered, written by the user after message ${ordinal} (OpenCode's conversion replaced it with an old compaction record):`;

describe("OpenCode 2 ctx_expand ordinal resolution", () => {
    it("only plain ranges recover converted words at their stored place without assigning an ordinal", async () => {
        const { dir: root, cleanup } = createTestTempDir("mc-v2-expand-converted-");
        const path = join(root, "opencode.db");
        const db = createSessionDatabase(path);
        const contextDb = new Database(join(root, "context.db"));
        initializeDatabase(contextDb);
        runMigrations(contextDb);
        const reader = createV2RawMessageReader(() => new V2StoreReader(path), path);
        const provider = createV2RawMessageProvider(reader, SESSION_ID);
        const page = spyOn(provider, "readMessagePage");
        const unregister = setBoundedRawMessageProvider(SESSION_ID, provider);
        const expand = createCtxExpandTools({ db: contextDb }).ctx_expand;
        const ctx = { sessionID: SESSION_ID } as never;
        try {
            db.exec("UPDATE session_message SET seq = seq * 10");
            const unchanged = await expand.execute({ start: 1, end: 3 }, ctx);
            const numbered = await expand.execute({ message: 2 }, ctx);
            const verbose = await expand.execute({ start: 1, end: 3, verbose: true }, ctx);
            addImportedMarker(db, "first-marker", 12);
            addImportedMarker(db, "tail-marker", 21);
            addImportedMarker(db, "other-marker", 22, `${IMPORTED_MC_SUMMARY} extra`);
            addImportedMarker(db, "missing-parts", 23);
            addImportedMarker(db, "missing-message", 24);
            addImportedMarker(db, "not-the-person", 25);
            addImportedMarker(db, "after-last", 35);
            expect(await expand.execute({ start: 1, end: 3 }, ctx)).toBe(unchanged);

            createLegacyTables(db);
            addLegacyPart(db, "first-marker", "second", 2, {
                type: "text",
                text: "before deploying.",
            });
            addLegacyUser(
                db,
                "first-marker",
                "Check   the\ncache <system-reminder>internal noise</system-reminder>",
            );
            addLegacyPart(db, "first-marker", "marker", 3, { type: "compaction" });
            addLegacyUser(db, "tail-marker", "Keep the trace.");
            addLegacyUser(db, "other-marker", "This is a different checkpoint.");
            addLegacyUser(db, "missing-parts");
            addLegacyUser(db, "not-the-person", "Said by the model.");
            db.exec(
                `UPDATE message SET data = '{"role":"assistant"}' WHERE id = 'not-the-person'`,
            );
            addLegacyUser(db, "after-last", "Record the run ID.");
            addLegacyPart(db, "missing-message", "first", 1, {
                type: "text",
                text: "Orphaned text.",
            });

            const full = await expand.execute({ start: 1, end: 3 }, ctx);
            expect(full).toBe(
                [
                    unchanged,
                    `${recoveredHeading(1)}\nU: Check the cache / before deploying.`,
                    `${recoveredHeading(2)}\nU: Keep the trace.`,
                    `${recoveredHeading(3)}\nU: Record the run ID.`,
                ].join("\n\n"),
            );
            expect(full).toContain("Messages 1-3 (3 messages,");
            expect((await expand.execute({ start: 2, end: 2 }, ctx)).split("\n").slice(2)).toEqual([
                "[2] A: second message text",
                "",
                recoveredHeading(2),
                "U: Keep the trace.",
            ]);
            expect(numbered).toContain("[2] A (assistant)");
            expect(await expand.execute({ message: 2 }, ctx)).toBe(numbered);
            expect(verbose).toContain("[2] A (assistant)");
            expect(await expand.execute({ start: 1, end: 3, verbose: true }, ctx)).toBe(verbose);
            expect(page).not.toHaveBeenCalled();
        } finally {
            await stopV2ArchiveReader();
            page.mockRestore();
            unregister();
            contextDb.close();
            db.close();
            cleanup();
        }
    }, 30_000);

    it("loads old parts once for the ordinals actually shown and gives recovered text its own limit", () => {
        const { dir: root, cleanup } = createTestTempDir("mc-v2-expand-converted-budget-");
        const path = join(root, "opencode.db");
        const db = createSessionDatabase(path);
        const reader = new V2StoreReader(path);
        const legacy = spyOn(reader, "expandImportedUserParts");
        try {
            db.exec("UPDATE session_message SET seq = seq * 10");
            const ordinary = readV2ExpandRange(reader, SESSION_ID, 1, 3, 32);
            expect(ordinary.chunk.text).toContain("[2] A: second message text");
            expect(legacy).not.toHaveBeenCalled();

            createLegacyTables(db);
            addImportedMarker(db, "first", 21);
            addImportedMarker(db, "second", 22);
            addLegacyUser(db, "first", "Save these measurements. ".repeat(80));
            addLegacyUser(db, "second", "Keep the raw files.");
            const head = readV2ExpandRange(reader, SESSION_ID, 1, 3, 10);
            expect(head.chunk.endIndex).toBe(1);
            expect(head.recovered).toEqual([]);
            expect(legacy).not.toHaveBeenCalled();

            const continuation = readV2ExpandRange(
                reader,
                SESSION_ID,
                head.chunk.endIndex + 1,
                2,
                16,
            );
            expect(continuation.chunk.text).toBe("[2] A: second message text");
            expect(continuation.recovered).toHaveLength(2);
            const truncated = continuation.recovered[0]?.split("\n")[1]?.slice(3) ?? "";
            expect(truncated).toStartWith("Save these measurements.");
            expect(truncated).toEndWith("… [truncated]");
            expect(estimateTokens(truncated)).toBeLessThanOrEqual(16);
            expect(continuation.recovered[1]).toBe(
                `${recoveredHeading(2)}\nU: Keep the raw files.`,
            );
            expect(readV2ExpandRange(reader, SESSION_ID, 3, 3, 16).recovered).toEqual([]);
            expect(legacy.mock.calls).toEqual([[["first", "second"]]]);
        } finally {
            legacy.mockRestore();
            reader.close();
            db.close();
            cleanup();
        }
    });

    it("recovers attachment metadata only on the expand path, leaving shared projection bytes unchanged", async () => {
        const { dir: root, cleanup } = createTestTempDir("mc-v2-expand-files-");
        const path = join(root, "opencode.db");
        const db = createSessionDatabase(path);
        const contextDb = new Database(join(root, "context.db"));
        initializeDatabase(contextDb);
        runMigrations(contextDb);
        const reader = createV2RawMessageReader(() => new V2StoreReader(path), path);
        const sharedBefore = JSON.stringify(reader.findById(SESSION_ID, "user-1"));
        const files = [
            {
                name: "report.pdf",
                mime: "application/pdf",
                data: "secret-file-bytes",
                source: { type: "uri", uri: "file:///work/report.pdf" },
            },
            {
                name: "screenshot.png",
                mime: "image/png",
                data: "secret-image-bytes",
                source: { type: "inline" },
            },
        ];
        db.prepare("UPDATE session_message SET data = ? WHERE id = 'user-1'").run(
            JSON.stringify({ text: FIRST_MESSAGE_TEXT, files }),
        );
        const provider = createV2RawMessageProvider(reader, SESSION_ID);
        const byId = spyOn(provider, "readMessageById");
        const page = spyOn(provider, "readMessagePage");
        const range = spyOn(provider, "readMessageIdOrdinalsForRange");
        const unregister = setBoundedRawMessageProvider(SESSION_ID, provider);
        try {
            expect(JSON.stringify(reader.findById(SESSION_ID, "user-1"))).toBe(sharedBefore);
            expect(JSON.stringify(reader.readPage(SESSION_ID, 0, 1, 3)[0])).toBe(sharedBefore);
            const metadataReader = new V2StoreReader(path);
            try {
                expect(createV2RecoveryAttachments(metadataReader)(SESSION_ID, "user-1")).toEqual([
                    {
                        type: "file",
                        filename: "report.pdf",
                        mime: "application/pdf",
                        url: "file:///work/report.pdf",
                        partIndex: 1,
                    },
                    {
                        type: "file",
                        filename: "screenshot.png",
                        mime: "image/png",
                        url: undefined,
                        partIndex: 2,
                    },
                ]);
            } finally {
                metadataReader.close();
            }
            const expand = createCtxExpandTools({
                db: contextDb,
                recoveryAttachments: () => {
                    throw new Error(
                        "OpenCode 2 recovery must not read attachments on the main thread",
                    );
                },
            }).ctx_expand;
            const ctx = { sessionID: SESSION_ID } as never;
            const notices = [
                "[file] report.pdf (application/pdf) — stored location: file:///work/report.pdf; content not recovered. If needed, ask the user to attach it again.",
                "[file] screenshot.png (image/png); content not recovered. If needed, ask the user to attach it again.",
            ];
            for (const [index, notice] of notices.entries()) {
                insertTag(contextDb, SESSION_ID, `user-1:file${index + 1}`, "file", 10, index + 1);
                for (const args of [
                    { tag: index + 1 },
                    { message: 1 },
                    { start: 1, end: 3, verbose: true },
                ]) {
                    const output = await expand.execute(args, ctx);
                    expect(output).toContain(notice);
                    expect(output).not.toContain("secret-");
                }
            }
            expect(byId).not.toHaveBeenCalled();
            expect(page).not.toHaveBeenCalled();
            expect(range).not.toHaveBeenCalled();
            expect(JSON.stringify(reader.findById(SESSION_ID, "user-1"))).toBe(sharedBefore);
        } finally {
            await stopV2ArchiveReader();
            byId.mockRestore();
            page.mockRestore();
            range.mockRestore();
            unregister();
            contextDb.close();
            db.close();
            cleanup();
        }
    }, 30_000);

    it("does not relabel the first source message as an out-of-range ordinal", async () => {
        const { dir: root, cleanup } = createTestTempDir("mc-v2-ctx-expand-ordinal-");
        const path = join(root, "opencode.db");
        let db: Database | undefined;
        let contextDb: Database | undefined;
        let unregister: (() => void) | undefined;

        try {
            db = createSessionDatabase(path);
            contextDb = new Database(":memory:");
            initializeDatabase(contextDb);
            runMigrations(contextDb);
            const reader = createV2RawMessageReader(() => new V2StoreReader(path));
            unregister = setBoundedRawMessageProvider(
                SESSION_ID,
                createV2RawMessageProvider(reader, SESSION_ID),
            );
            const ctxExpand = createCtxExpandTools({ db: contextDb as never }).ctx_expand;
            const context = { sessionID: SESSION_ID } as never;

            const message = await ctxExpand.execute({ message: 9999 }, context);
            const range = await ctxExpand.execute({ start: 9999, end: 10000 }, context);
            const partialRange = await ctxExpand.execute({ start: 1, end: 10000 }, context);
            const verboseRange = await ctxExpand.execute(
                { start: 9999, end: 10000, verbose: true },
                context,
            );

            expect(message).toContain("No message at ordinal 9999");
            expect(message).not.toContain(FIRST_MESSAGE_TEXT);
            expect(range).toContain("No messages found in range 9999-10000");
            expect(range).not.toContain(FIRST_MESSAGE_TEXT);
            expect(partialRange).toContain("Messages 1-3 (3 messages,");
            expect(partialRange).toContain("[1] U:");
            expect(partialRange).toContain("[2] A:");
            expect(partialRange).toContain("[3] U:");
            expect(partialRange).not.toContain("[10000]");
            expect(verboseRange).toContain("No messages found in range 9999-10000");
            expect(verboseRange).not.toContain(FIRST_MESSAGE_TEXT);
        } finally {
            unregister?.();
            contextDb?.close();
            db?.close();
            cleanup();
        }
    });
});
