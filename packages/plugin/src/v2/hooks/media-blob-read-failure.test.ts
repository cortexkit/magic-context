import { expect, spyOn, test } from "bun:test";
import { createHash } from "node:crypto";
import { V2StoreReader } from "../store-reader";
import { oc2ContextFixture, prose } from "./__tests__/oc2-context.fixture";

// OpenCode 2.3+ with `experimental.media_blob` keeps an attachment's bytes in its `blob`
// table and only `uri: "media:<sha256>"` in the row. After a host fold (OpenCode compacting its own history)
// Magic Context reads those bytes back to restore the row. When that read fails (the
// store is busy, say), the pass must fail the way any other failed read of the host's
// store fails it: a busy store replays the last good request or refuses the turn. It must
// never send the restore's "not available" note in place of the attachment, which the
// next pass would swap back, changing the request bytes twice.

const TEXT = "attached notes";
const HASH = createHash("sha256").update(Buffer.from(TEXT)).digest("hex");
const NOTE = "is not available in this restored history";

/** OpenCode's media blob table, as 2.3+ creates it, holding the attachment's bytes. */
function storeBlob(raw: {
    exec(sql: string): unknown;
    prepare(sql: string): { run(...values: unknown[]): unknown };
}) {
    raw.exec(
        "CREATE TABLE blob (hash TEXT PRIMARY KEY, mime TEXT NOT NULL, bytes INTEGER NOT NULL, width INTEGER, height INTEGER, data BLOB NOT NULL, time_created INTEGER NOT NULL)",
    );
    raw.prepare(
        "INSERT INTO blob(hash,mime,bytes,width,height,data,time_created) VALUES (?,?,?,?,?,?,?)",
    ).run(HASH, "text/plain", TEXT.length, null, null, new Uint8Array(Buffer.from(TEXT)), 1);
}

test("a busy blob read fails the pass like a busy store, and never serves the note", async () => {
    const f = await oc2ContextFixture(1011, { area: "issue-1011", instructions: false });
    try {
        storeBlob(f.raw);
        // An early user row carries a blob-backed text attachment; the fold leaves it
        // before the checkpoint, so only the restore can bring it back.
        const rows = f.rows as unknown as Array<{ id: string; type: string; files?: unknown[] }>;
        const target = rows.filter((row) => row.type === "user")[2]!;
        target.files = [
            {
                mime: "text/plain",
                source: { type: "inline" },
                name: "notes.txt",
                uri: `media:${HASH}`,
            },
        ];
        f.respond();
        await f.pass();
        await f.fold(3);
        f.user(`after the checkpoint: ${prose}`, 120000);
        const restored = await f.pass();
        const attachment = (pass: { draft: { messages: Array<{ id?: string }> } }) =>
            JSON.stringify(pass.draft.messages.filter((message) => message.id === target.id));
        // Precondition: the restore brought the attachment back with its bytes.
        expect(attachment(restored)).toContain(`Attached file: notes.txt\\n\\n${TEXT}`);
        f.respond();

        // A fresh process holds no restored rows, so its first pass reads the blob again.
        await f.restart();
        let reads = 0;
        const busy = spyOn(V2StoreReader.prototype, "mediaBlob").mockImplementation(() => {
            reads++;
            throw Object.assign(new Error("database is locked"), { code: "SQLITE_BUSY" });
        });
        f.user(`a turn while the store is busy: ${prose}`, 120000);
        let attempt: Awaited<ReturnType<typeof f.attempt>>;
        try {
            attempt = await f.attempt();
        } finally {
            busy.mockRestore();
        }
        expect(reads).toBeGreaterThan(0);
        // The pass fails as a busy store fails it: the last good request is replayed when
        // it fits, otherwise the turn is refused with the busy-store notice.
        const replayed = attempt.logs.some((line) => /\blkg_replay_served$/.test(line));
        const refusedBusy =
            attempt.error !== undefined &&
            attempt.logs.some((line) => line.includes("arm=storage-busy"));
        expect({ replayed, refusedBusy }).not.toEqual({ replayed: false, refusedBusy: false });
        expect(attempt.logs.some((line) => line.includes("attachment replaced by a note"))).toBe(
            false,
        );
        expect(JSON.stringify(attempt.draft.messages)).not.toContain(NOTE);

        // The store answers again: the attachment is back with its bytes, never the note.
        const recovered = await f.pass();
        expect(attachment(recovered)).toContain(`Attached file: notes.txt\\n\\n${TEXT}`);
        expect(JSON.stringify(recovered.draft.messages)).not.toContain(NOTE);
    } finally {
        await f.cleanup();
    }
});

// Where blob reads happen. After a native host fold (OpenCode 2.3.1+ stores a running
// checkpoint that Magic Context's compaction hook answers), the fold replay serves the
// rows it recorded from the host's own drafts, so no blob is read until a new process
// has to rebuild them from the store, once; later passes serve that rendering while the
// replay record is retained (a record evicted from the replay's memory budget is rebuilt
// from the store the same way). After a checkpoint restored through the shared path (no
// native record), every pass renders the restored rows from the store again and reads
// each blob-backed attachment once, as it re-encodes every inline attachment once per pass.
test.each([
    [
        "native",
        {
            "before the fold": 0,
            "the fold": 0,
            "first restore": 0,
            "next pass": 0,
            "first pass after a restart": 1,
            "next pass after a restart": 0,
        },
    ],
    [
        "shared",
        {
            "before the fold": 0,
            "the fold": 0,
            "first restore": 1,
            "next pass": 1,
            "first pass after a restart": 1,
            "next pass after a restart": 1,
        },
    ],
] as const)("blob reads per pass after a %s fold", async (kind, expected) => {
    const f = await oc2ContextFixture(kind === "native" ? 1012 : 1013, {
        area: "issue-1011",
        instructions: false,
    });
    let reads = 0;
    const original = V2StoreReader.prototype.mediaBlob;
    const counting = spyOn(V2StoreReader.prototype, "mediaBlob").mockImplementation(function (
        this: V2StoreReader,
        hash: string,
    ) {
        reads++;
        return original.call(this, hash);
    });
    try {
        storeBlob(f.raw);
        const rows = f.rows as unknown as Array<{ id: string; type: string; files?: unknown[] }>;
        rows.filter((row) => row.type === "user")[2]!.files = [
            {
                mime: "text/plain",
                source: { type: "inline" },
                name: "notes.txt",
                uri: `media:${HASH}`,
            },
        ];
        f.respond();
        const counts: Record<string, number> = {};
        const measure = async (label: string, run: () => Promise<unknown>) => {
            reads = 0;
            await run();
            counts[label] = reads;
        };
        await measure("before the fold", () => f.pass());
        await measure("the fold", async () => {
            if (kind === "native") await f.nativeFold(3, 3);
            else await f.fold(3);
        });
        f.user(`after the checkpoint: ${prose}`, 120000);
        await measure("first restore", () => f.pass());
        f.respond();
        f.user(`a later turn: ${prose}`, 120000);
        await measure("next pass", () => f.pass());
        f.respond();
        await f.restart();
        f.user(`after a restart: ${prose}`, 120000);
        await measure("first pass after a restart", () => f.pass());
        f.respond();
        f.user(`and the turn after: ${prose}`, 120000);
        await measure("next pass after a restart", () => f.pass());
        console.log(`ISSUE1011_BLOB_READS ${kind} ${JSON.stringify(counts)}`);
        expect(counts).toEqual(expected);
    } finally {
        counting.mockRestore();
        await f.cleanup();
    }
});
