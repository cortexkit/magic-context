import { afterEach, expect, test } from "bun:test";
import { createHash } from "node:crypto";
import { mkdirSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { Media } from "@opencode/ai/media";
import { Message } from "@opencode/ai/schema/messages";
import { Database } from "../shared/sqlite";
import { cleanupTestTempDir, createTestTempDirFromPath } from "../shared/test-temp-dir";
import { rememberHostMedia, resetHostMediaForTests } from "./fold/host-media";
import { readerRestoreMedia, restoreRow } from "./fold/restore";
import { MediaBlobCache, resetMediaBlobCacheForTests, V2StoreReader } from "./store-reader";

// OpenCode 2.3+ with `experimental.media_blob: true` stores an attachment's bytes once in
// its `blob` table and keeps only `uri: "media:<sha256>"` in the message row (issue
// 1011). Before rendering its own history the host reads the bytes back by hash and puts
// the attachment back into the inline form, so a row restored from the store after a host
// fold must do the same to reach the provider with the same bytes.

const roots: string[] = [];
afterEach(() => {
    for (const root of roots.splice(0)) cleanupTestTempDir(root);
    resetHostMediaForTests();
    resetMediaBlobCacheForTests();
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
        expect(reader.mediaBlob(HASH)).toBeUndefined();
        // Created after the first check, through another connection: the reader does not
        // look again for this connection.
        const writer = new Database(path);
        writer.exec(`CREATE TABLE blob (hash TEXT PRIMARY KEY, mime TEXT NOT NULL, bytes INTEGER NOT NULL,
            width INTEGER, height INTEGER, data BLOB NOT NULL, time_created INTEGER NOT NULL)`);
        writer.close();
        expect(reader.mediaBlob(HASH)).toBeUndefined();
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

test("a payload once read is served again without reading the store", () => {
    const path = store({ blobBacked: true, blobTable: true, blobRow: true });
    const reader = new V2StoreReader(path);
    try {
        expect(reader.mediaBlob(HASH)).toBe(PNG.toString("base64"));
        // A blob is named by the hash of its bytes, so the cached payload stays correct.
        const writer = new Database(path);
        writer.prepare("DELETE FROM blob WHERE hash = ?").run(HASH);
        writer.close();
        expect(reader.mediaBlob(HASH)).toBe(PNG.toString("base64"));
        // A hash with no blob is not cached: it is looked up again every time.
        expect(reader.mediaBlob("0".repeat(64))).toBeNull();
    } finally {
        reader.close();
    }
});

test("the payload cache is bounded by the total length of its text and drops the least recently used first", () => {
    const cache = new MediaBlobCache(10);
    cache.set("a", "1234");
    cache.set("b", "1234");
    expect(cache.get("a")).toBe("1234");
    cache.set("c", "1234");
    // Over the limit: "b" was used least recently.
    expect(cache.get("b")).toBeUndefined();
    expect(cache.get("a")).toBe("1234");
    expect(cache.get("c")).toBe("1234");
    expect(cache.bytes()).toBe(8);
    // A payload larger than the whole cache is never kept.
    cache.set("d", "12345678901");
    expect(cache.get("d")).toBeUndefined();
    expect(cache.bytes()).toBe(8);
});
