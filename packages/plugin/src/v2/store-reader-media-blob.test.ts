import { afterEach, expect, test } from "bun:test";
import { createHash } from "node:crypto";
import { mkdirSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { Media } from "@opencode/ai/media";
import { Message } from "@opencode/ai/schema/messages";
import { Database, isTransientSqliteError } from "../shared/sqlite";
import { cleanupTestTempDir, createTestTempDirFromPath } from "../shared/test-temp-dir";
import { rememberHostMedia, resetHostMediaForTests } from "./fold/host-media";
import { readerRestoreMedia, restoreRow } from "./fold/restore";
import { gaStorePaths, V2StoreReader } from "./store-reader";

// OpenCode 2.3+ with `experimental.media_blob: true` stores an attachment's bytes once in
// its `blob` table and keeps only `uri: "media:<sha256>"` in the message row (issue
// 1011). Before rendering its own history the host reads the bytes back by hash and puts
// the attachment back into the inline form, so a row restored from the store after a host
// fold must do the same to reach the provider with the same bytes.

const roots: string[] = [];
afterEach(() => {
    for (const root of roots.splice(0)) cleanupTestTempDir(root);
    resetHostMediaForTests();
});

const PNG = Buffer.from(
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==",
    "base64",
);
const HASH = createHash("sha256").update(PNG).digest("hex");
const model = { providerID: "openai", id: "mock-model" };
const file = { mime: "image/png", source: { type: "inline" }, name: "pixel.png" };
const readTool = (entry: object) => ({
    type: "tool",
    id: "call-1",
    name: "read",
    state: {
        status: "completed",
        input: { path: "pixel.png" },
        content: [{ type: "text", text: "Image read successfully" }, entry],
    },
});

/**
 * A small OpenCode 2 store holding the same image attachment and tool-result image,
 * inline (as OpenCode 2.0 to 2.2 and media_blob off write them) or blob-backed (as 2.3+
 * writes them with media_blob on). `blobTable` creates the 2.3+ tables; `blobRow` stores
 * the bytes in them.
 */
function store({
    blobBacked,
    blobTable,
    blobRow,
}: {
    blobBacked: boolean;
    blobTable: boolean;
    blobRow: boolean;
}) {
    const base = join(tmpdir(), "magic-context", "oc2-media-blob");
    mkdirSync(base, { recursive: true });
    const root = createTestTempDirFromPath(join(base, "store-"));
    roots.push(root);
    const path = join(root, "opencode.db");
    const db = new Database(path);
    db.exec(`CREATE TABLE session_message (id TEXT PRIMARY KEY, session_id TEXT, type TEXT,
        seq INTEGER, time_created INTEGER, time_updated INTEGER, data TEXT)`);
    if (blobTable) {
        db.exec(`CREATE TABLE blob (hash TEXT PRIMARY KEY, mime TEXT NOT NULL, bytes INTEGER NOT NULL,
            width INTEGER, height INTEGER, data BLOB NOT NULL, time_created INTEGER NOT NULL)`);
        db.exec(`CREATE TABLE blob_ref (session_id TEXT NOT NULL, message_id TEXT NOT NULL,
            hash TEXT NOT NULL, seq INTEGER NOT NULL, PRIMARY KEY (session_id, message_id, hash))`);
    }
    if (blobRow)
        db.prepare(
            "INSERT INTO blob(hash,mime,bytes,width,height,data,time_created) VALUES (?,?,?,?,?,?,?)",
        ).run(HASH, "image/png", PNG.byteLength, 1, 1, new Uint8Array(PNG), 1000);
    const insert = db.prepare(
        "INSERT INTO session_message(id,session_id,type,seq,time_created,time_updated,data) VALUES (?,?,?,?,?,?,?)",
    );
    const attachment = blobBacked
        ? { ...file, uri: `media:${HASH}` }
        : { data: PNG.toString("base64"), ...file };
    const toolImage = blobBacked
        ? { type: "file", uri: `media:${HASH}`, mime: "image/png", name: "/work/pixel.png" }
        : {
              type: "file",
              uri: `data:image/png;base64,${PNG.toString("base64")}`,
              mime: "image/png",
              name: "/work/pixel.png",
          };
    insert.run(
        "m-user",
        "s",
        "user",
        1,
        1000,
        1000,
        JSON.stringify({ text: "look", files: [attachment], time: { created: 1000 } }),
    );
    insert.run(
        "m-assistant",
        "s",
        "assistant",
        2,
        2000,
        2000,
        JSON.stringify({
            content: [readTool(toolImage)],
            model,
            time: { created: 2000, completed: 3000 },
        }),
    );
    db.close();
    return path;
}

function restoreAll(path: string, reports: unknown[] = []) {
    // The host's message class, as the context hook learns it from a draft.
    rememberHostMedia([Message.make({ role: "user", content: [{ type: "text", text: "hi" }] })]);
    const reader = new V2StoreReader(path);
    try {
        return reader.range("s", -1, 2).flatMap((row) =>
            restoreRow(
                row,
                model,
                readerRestoreMedia(reader, (detail) => reports.push(detail)),
            ),
        );
    } finally {
        reader.close();
    }
}

test("a blob-backed attachment and tool-result image restore exactly as the same rows stored inline", () => {
    const inline = restoreAll(store({ blobBacked: false, blobTable: false, blobRow: false }));
    const reports: unknown[] = [];
    const blob = restoreAll(store({ blobBacked: true, blobTable: true, blobRow: true }), reports);
    expect(blob).toEqual(inline);
    expect(JSON.stringify(blob)).toBe(JSON.stringify(inline));
    const media = blob[0]?.content.find((part) => part.type === "media");
    expect(media?.media).toBeInstanceOf(Media.Asset);
    expect(media?.media).toEqual(Media.base64(PNG.toString("base64"), "image/png"));
    expect(JSON.stringify(blob)).toContain(`data:image/png;base64,${PNG.toString("base64")}`);
    expect(JSON.stringify(blob)).not.toContain("media:");
    expect(reports).toEqual([]);
});

test("disk blobs use the selected host root and require a matching session reference and digest", () => {
    const database = store({ blobBacked: true, blobTable: true, blobRow: false });
    const dataHome = join(dirname(database), "host-data");
    const paths = gaStorePaths(dataHome, "latest", { OPENCODE_DB: database });
    expect(paths.database).toBe(database);
    expect(paths.blobs).toBe(join(dataHome, "opencode", "blobs"));
    mkdirSync(paths.blobs, { recursive: true });
    const file = join(paths.blobs, HASH);
    writeFileSync(file, PNG);
    const db = new Database(database);
    db.exec(`CREATE TABLE blob_v2 (id TEXT PRIMARY KEY, session_id TEXT, hash TEXT);
        CREATE TABLE blob_ref_v2 (session_id TEXT, message_id TEXT, blob_id TEXT, seq INTEGER)`);
    db.prepare("INSERT INTO blob_v2 VALUES ('b', 's', ?)").run(HASH);
    const reader = new V2StoreReader(paths.database, undefined, paths.blobs);
    try {
        expect(reader.mediaBlob(HASH, "s")).toBeNull();
        db.exec("INSERT INTO blob_ref_v2 VALUES ('s', 'm-user', 'b', 1)");
        expect(reader.mediaBlob(HASH, "wrong-session")).toBeNull();
        expect(reader.mediaBlob(HASH, "s")).toEqual({
            data: PNG.toString("base64"),
            savedPath: file,
        });
        writeFileSync(file, "corrupt bytes");
        expect(() => reader.mediaBlob(HASH, "s")).toThrow("failed SHA-256 verification");
        expect(() => reader.mediaBlob("../not-a-hash", "s")).toThrow("Invalid media blob hash");
        rmSync(file);
        expect(reader.mediaBlob(HASH, "s")).toBeNull();
        db.prepare("INSERT INTO blob VALUES (?, 'image/png', ?, 1, 1, ?, 1000)").run(
            HASH,
            PNG.byteLength,
            new Uint8Array(PNG),
        );
        expect(reader.mediaBlob(HASH, "s")).toBe(PNG.toString("base64"));
        mkdirSync(file);
        expect(() => reader.mediaBlob(HASH, "s")).toThrow("EISDIR");
    } finally {
        reader.close();
        db.close();
    }
});

test("a hash with no blob row restores as the host's own stand-in, not the restore's note", () => {
    const reports: unknown[] = [];
    const [user, assistant, tool] = restoreAll(
        store({ blobBacked: true, blobTable: true, blobRow: false }),
        reports,
    );
    // The host turns the attachment into a text/plain file holding this text.
    expect(user?.content).toEqual([
        { type: "text", text: "look" },
        {
            type: "text",
            text: "\n\nAttached file: pixel.png\n\n[media unavailable: pixel.png (image/png)]",
            metadata: {
                attachment: {
                    source: { type: "inline" },
                    name: "pixel.png",
                    description: undefined,
                },
            },
        },
    ]);
    // A tool result's file becomes a text entry with the same wording.
    expect(JSON.stringify([assistant, tool])).toContain(
        '{"type":"text","text":"[media unavailable: /work/pixel.png (image/png)]"}',
    );
    expect(reports).toEqual([]);
});

test("a store without a blob table answers undefined, checked once per connection", () => {
    const path = store({ blobBacked: false, blobTable: false, blobRow: false });
    const reader = new V2StoreReader(path);
    try {
        expect(reader.mediaBlob(HASH, "s")).toBeUndefined();
        // Created after the first check, through another connection: the reader does not
        // look again for this connection.
        const writer = new Database(path);
        writer.exec(`CREATE TABLE blob (hash TEXT PRIMARY KEY, mime TEXT NOT NULL, bytes INTEGER NOT NULL,
            width INTEGER, height INTEGER, data BLOB NOT NULL, time_created INTEGER NOT NULL)`);
        writer.close();
        expect(reader.mediaBlob(HASH, "s")).toBeUndefined();
    } finally {
        reader.close();
    }
});

test("the 2.5 artifact table alone does not enable disk-backed session blobs", () => {
    const path = store({ blobBacked: true, blobTable: true, blobRow: true });
    const writer = new Database(path);
    try {
        writer.exec("CREATE TABLE blob_v2 (id TEXT PRIMARY KEY, hash TEXT)");
    } finally {
        writer.close();
    }
    const reader = new V2StoreReader(path);
    try {
        expect(reader.mediaBlob(HASH, "s")).toBe(PNG.toString("base64"));
    } finally {
        reader.close();
    }
});

test("rows stored inline never query the blob table", () => {
    rememberHostMedia([Message.make({ role: "user", content: [{ type: "text", text: "hi" }] })]);
    const reader = new V2StoreReader(
        store({ blobBacked: false, blobTable: false, blobRow: false }),
    );
    try {
        const media = {
            ...readerRestoreMedia(reader),
            blob: () => {
                throw new Error("inline rows must not look up blobs");
            },
        };
        const restored = reader.range("s", -1, 2).flatMap((row) => restoreRow(row, model, media));
        expect(JSON.stringify(restored)).toContain(PNG.toString("base64"));
    } finally {
        reader.close();
    }
});

/** A store holding one blob row whose stored value is exactly `value`. */
function blobStore(
    name: string,
    value: Uint8Array | string | undefined,
    table = true,
    hash = HASH,
) {
    const base = join(tmpdir(), "magic-context", "oc2-media-blob");
    mkdirSync(base, { recursive: true });
    const root = createTestTempDirFromPath(join(base, `${name}-`));
    roots.push(root);
    const path = join(root, "opencode.db");
    const db = new Database(path);
    db.exec(`CREATE TABLE session_message (id TEXT PRIMARY KEY, session_id TEXT, type TEXT,
        seq INTEGER, time_created INTEGER, time_updated INTEGER, data TEXT)`);
    if (table) db.exec("CREATE TABLE blob (hash TEXT PRIMARY KEY, data BLOB NOT NULL)");
    if (table && value !== undefined)
        db.prepare("INSERT INTO blob(hash, data) VALUES (?, ?)").run(hash, value);
    db.close();
    return path;
}

// Each read asks the store it is for, now. A payload remembered across reads or stores
// would answer for a store that has no such blob (or no blob table at all), where the
// host itself renders its "[media unavailable]" text.
test("every read answers from this store as it is now, never from another read", () => {
    const healthy = new V2StoreReader(blobStore("healthy", new Uint8Array(PNG)));
    const without = new V2StoreReader(blobStore("without", undefined));
    const noTable = new V2StoreReader(blobStore("no-table", undefined, false));
    const damaged = new V2StoreReader(blobStore("damaged", new Uint8Array(Buffer.from("other"))));
    try {
        expect(healthy.mediaBlob(HASH, "s")).toBe(PNG.toString("base64"));
        expect(without.mediaBlob(HASH, "s")).toBeNull();
        expect(noTable.mediaBlob(HASH, "s")).toBeUndefined();
        // Bytes stored under a hash they do not have answer only for their own store.
        expect(damaged.mediaBlob(HASH, "s")).toBe(Buffer.from("other").toString("base64"));
        expect(healthy.mediaBlob(HASH, "s")).toBe(PNG.toString("base64"));
    } finally {
        for (const reader of [healthy, without, noTable, damaged]) reader.close();
    }
});

test("a blob deleted after it was read reads as missing and restores as the host's stand-in", () => {
    rememberHostMedia([Message.make({ role: "user", content: [{ type: "text", text: "hi" }] })]);
    const path = store({ blobBacked: true, blobTable: true, blobRow: true });
    const reader = new V2StoreReader(path);
    try {
        expect(reader.mediaBlob(HASH, "s")).toBe(PNG.toString("base64"));
        const writer = new Database(path);
        writer.prepare("DELETE FROM blob WHERE hash = ?").run(HASH);
        writer.close();
        expect(reader.mediaBlob(HASH, "s")).toBeNull();
        const [user] = reader
            .range("s", -1, 1)
            .flatMap((row) => restoreRow(row, model, readerRestoreMedia(reader)));
        expect(user?.content.at(-1)?.text).toBe(
            "\n\nAttached file: pixel.png\n\n[media unavailable: pixel.png (image/png)]",
        );
    } finally {
        reader.close();
    }
});

// A read that fails is not an answer about the attachment: it propagates out of the
// restore, so the pass fails the way any other failed read of the host's store does (a
// busy store retries, replays the last good request or refuses the turn), and the next
// pass never swaps a note for the image.
test("a store locked by another connection fails the restore with a transient error, not a note", () => {
    rememberHostMedia([Message.make({ role: "user", content: [{ type: "text", text: "hi" }] })]);
    const path = store({ blobBacked: true, blobTable: true, blobRow: true });
    // sqlite-busy-timeout: no-wait -- the lock holder never waits; it only holds the lock.
    const holder = new Database(path);
    // A rollback journal, so an exclusive lock also keeps readers out.
    holder.exec("PRAGMA journal_mode = DELETE");
    const reader = new V2StoreReader(path);
    const reports: unknown[] = [];
    const restore = () =>
        reader.range("s", -1, 1).flatMap((row) =>
            restoreRow(
                row,
                model,
                readerRestoreMedia(reader, (detail) => reports.push(detail)),
            ),
        );
    try {
        // Rows are read before the lock; only the blob read meets it.
        const rows = reader.range("s", -1, 1);
        holder.exec("BEGIN EXCLUSIVE");
        let thrown: unknown;
        try {
            rows.flatMap((row) =>
                restoreRow(
                    row,
                    model,
                    readerRestoreMedia(reader, (detail) => reports.push(detail)),
                ),
            );
        } catch (error) {
            thrown = error;
        }
        holder.exec("ROLLBACK");
        expect(isTransientSqliteError(thrown)).toBe(true);
        expect(reports).toEqual([]);
        const media = restore()[0]?.content.find((part) => part.type === "media");
        expect(media?.media).toEqual(Media.base64(PNG.toString("base64"), "image/png"));
    } finally {
        holder.close();
        reader.close();
    }
});

test.each([
    "a blob stored as text",
    "a closed reader",
])("%s fails the restore instead of becoming a note", (kind) => {
    rememberHostMedia([Message.make({ role: "user", content: [{ type: "text", text: "hi" }] })]);
    const path = store({
        blobBacked: true,
        blobTable: true,
        blobRow: kind !== "a blob stored as text",
    });
    if (kind === "a blob stored as text") {
        const writer = new Database(path);
        writer
            .prepare(
                "INSERT INTO blob(hash,mime,bytes,width,height,data,time_created) VALUES (?,?,?,?,?,CAST(? AS TEXT),?)",
            )
            .run(HASH, "image/png", 3, 1, 1, "abc", 1000);
        writer.close();
    }
    const reader = new V2StoreReader(path);
    const rows = reader.range("s", -1, 1);
    if (kind === "a closed reader") reader.close();
    const reports: unknown[] = [];
    try {
        expect(() =>
            rows.flatMap((row) =>
                restoreRow(
                    row,
                    model,
                    readerRestoreMedia(reader, (detail) => reports.push(detail)),
                ),
            ),
        ).toThrow(kind === "a closed reader" ? "Store reader is closed" : "is not stored as bytes");
        expect(reports).toEqual([]);
    } finally {
        reader.close();
    }
});

// An empty payload is a real attachment (an empty file or folder, or an image with no
// bytes) and the host renders it: an empty image becomes `data:image/png;base64,` on
// OpenCode 2.4.2, a folder becomes its "Attached directory" line. A zero-byte blob
// restores exactly as the same row stored inline with `data: ""`.
test.each([
    ["image/png", "pixel.png", { type: "inline" }],
    ["text/plain", "notes.txt", { type: "inline" }],
    ["application/x-directory", "empty-dir", { type: "uri", uri: "file:///work/empty-dir" }],
])("an empty %s payload restores as the host renders it, inline or from a zero-byte blob", (mime, name, source) => {
    rememberHostMedia([Message.make({ role: "user", content: [{ type: "text", text: "hi" }] })]);
    const emptyHash = createHash("sha256").update(Buffer.alloc(0)).digest("hex");
    const row = (file: object) =>
        ({
            id: "m-user",
            session_id: "s",
            type: "user",
            seq: 1,
            data: { text: "look", files: [{ mime, source, name, ...file }] },
        }) as unknown as Parameters<typeof restoreRow>[0];
    const reports: unknown[] = [];
    const inline = restoreRow(row({ data: "" }), model, {
        ...readerRestoreMedia({ mediaBlob: () => undefined }),
        unavailable: (detail) => reports.push(detail),
    });
    const reader = new V2StoreReader(blobStore("empty", new Uint8Array(0), true, emptyHash));
    let blob: ReturnType<typeof restoreRow>;
    try {
        expect(reader.mediaBlob(emptyHash, "s")).toBe("");
        blob = restoreRow(
            row({ uri: `media:${emptyHash}` }),
            model,
            readerRestoreMedia(reader, (detail) => reports.push(detail)),
        );
    } finally {
        reader.close();
    }
    expect(JSON.stringify(blob)).toBe(JSON.stringify(inline));
    expect(reports).toEqual([]);
    const last = inline[0]?.content.at(-1);
    if (mime === "image/png") expect(last?.media).toEqual(Media.base64("", "image/png"));
    else if (mime === "text/plain") expect(last?.text).toBe("\n\nAttached file: notes.txt\n\n");
    else expect(last?.text).toBe("\n\nAttached directory: /work/empty-dir");
});
