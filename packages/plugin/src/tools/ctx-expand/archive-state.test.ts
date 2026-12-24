import { afterEach, expect, test } from "bun:test";
import { join } from "node:path";
import { contextStore } from "../../features/magic-context/__tests__/host-stalls.fixture";
import {
    __resetMessageIndexAsyncForTests,
    isMessageIndexSearchable,
    scheduleClearAndReindex,
} from "../../features/magic-context/message-index-async";
import { setBoundedRawMessageProvider } from "../../hooks/magic-context/read-session-chunk";
import type { Database } from "../../shared/sqlite";
import { createV2RawMessageProvider, createV2RawMessageReader } from "../../v2/hooks/store";
import { ordinalFixture } from "../../v2/ordinal-range.fixture";
import { V2StoreReader } from "../../v2/store-reader";
import { readWithArchiveState, renderSearchArchiveOffThread } from "./search-archive";
import { createCtxExpandTools } from "./tools";
import { stopV2ArchiveReader } from "./v2-archive-reader";

const SESSION = "s";

afterEach(() => __resetMessageIndexAsyncForTests());

/** An undo that cannot be recorded: the index doesn't know the message, and the host isn't ready. */
function undoThatWaits(db: Database): void {
    scheduleClearAndReindex(
        db,
        SESSION,
        { prepare: async () => false, getCount: () => 0, readPage: () => [] },
        "never-indexed",
    );
    expect(isMessageIndexSearchable(SESSION)).toBe(false);
}

test("an archive read runs again, closed, when an undo arrives during it", async () => {
    const f = ordinalFixture();
    const db = contextStore(join(f.path, "..", "context.db"));
    try {
        const reads: boolean[] = [];
        const text = await readWithArchiveState(SESSION, async (closed) => {
            reads.push(closed);
            if (reads.length === 1) undoThatWaits(db);
            return closed ? null : "undone text";
        });
        expect(reads).toEqual([false, true]);
        expect(text).toBeNull();
        // Without another undo one read is enough.
        reads.length = 0;
        await readWithArchiveState(SESSION, async (closed) => reads.push(closed));
        expect(reads).toEqual([true]);
    } finally {
        db.close();
        f.cleanup();
    }
}, 30_000);

test("the OpenCode 2 worker shows no archived text while an undo waits", async () => {
    const f = ordinalFixture();
    const db = contextStore(join(f.path, "..", "context.db"));
    const read = createV2RawMessageReader(() => new V2StoreReader(f.path), f.path);
    const unregister = setBoundedRawMessageProvider(
        SESSION,
        createV2RawMessageProvider(read, SESSION),
    );
    const ordinal = 26_640;
    try {
        // The host has another message at this position, so the text comes from the archive.
        db.prepare(
            "INSERT INTO message_history_fts(session_id,message_ordinal,message_id,role,content) VALUES (?,?,'pruned','user','archivedword')",
        ).run(SESSION, ordinal);
        const expand = createCtxExpandTools({ db }).ctx_expand;
        const use = (args: object) =>
            expand.execute(args as never, { sessionID: SESSION } as never);
        const texts = async () => ({
            range: await renderSearchArchiveOffThread(db, SESSION, ordinal, ordinal, 6_000),
            message: await use({ message: ordinal }),
            verbose: await use({ start: ordinal, end: ordinal, verbose: true }),
        });
        for (const [kind, text] of Object.entries(await texts()))
            expect(text, kind).toContain("archivedword");
        undoThatWaits(db);
        for (const [kind, text] of Object.entries(await texts()))
            expect(text ?? "", kind).not.toContain("archivedword");
        expect(isMessageIndexSearchable(SESSION)).toBe(false);
    } finally {
        await stopV2ArchiveReader();
        unregister();
        db.close();
        f.cleanup();
    }
}, 30_000);
