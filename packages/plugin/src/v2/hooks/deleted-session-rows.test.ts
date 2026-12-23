import { expect, spyOn, test } from "bun:test";
import { snapshotSessionRows } from "../../features/magic-context/session-retention.fixture";
import { retryPendingSessionCleanups } from "../../features/magic-context/storage";
import * as sqlite from "../../shared/sqlite";
import { aborted } from "../event-subscription.fixture";
import {
    drainLastGoodSaves,
    type Oc2ContextFixture,
    oc2ContextFixture,
} from "./__tests__/oc2-context.fixture";

type HostEvent = "session.deleted" | "session.created";

/** A chat whose host events the test sends; `send` returns once the plugin has handled one. */
async function chat(seed: number) {
    const queue: { type: HostEvent; handled: () => void }[] = [];
    let wake = Promise.withResolvers<void>();
    let session = "";
    const f = await oc2ContextFixture(seed, {
        area: "deleted-session-rows",
        eventStream: async function* ({ signal }) {
            while (!signal.aborted) {
                const next = queue.shift();
                if (!next) {
                    await Promise.race([wake.promise, aborted(signal)]);
                    continue;
                }
                yield { type: next.type, data: { sessionID: session } };
                next.handled();
            }
        },
    });
    session = f.session;
    return Object.assign(f, {
        send: (type: HostEvent) =>
            new Promise<void>((handled) => {
                queue.push({ type, handled });
                wake.resolve();
                wake = Promise.withResolvers<void>();
            }),
    });
}

/** Run the next request; `meanwhile` happens while it waits for the store, before it writes. */
async function requestThatWaits(
    f: Oc2ContextFixture,
    meanwhile: () => Promise<void>,
): Promise<Awaited<ReturnType<Oc2ContextFixture["attempt"]>>> {
    const admit = sqlite.withAsyncPrivilegedWriter;
    let waited = false;
    const wait = spyOn(sqlite, "withAsyncPrivilegedWriter").mockImplementation((async (
        ...args: Parameters<typeof admit>
    ) => {
        if (!waited) {
            waited = true;
            await meanwhile();
        }
        return admit(...args);
    }) as typeof admit);
    try {
        const request = await f.attempt();
        await drainLastGoodSaves();
        expect(waited).toBe(true);
        return request;
    } finally {
        wait.mockRestore();
    }
}

const writeNote = (f: Oc2ContextFixture) =>
    f.db
        .prepare(
            "INSERT INTO notes (type, status, content, session_id, harness, created_at, updated_at) VALUES ('session', 'active', 'written after the return', ?, 'opencode2', 0, 0)",
        )
        .run(f.session);
const stored = (f: Oc2ContextFixture) =>
    Object.fromEntries(
        Object.entries(snapshotSessionRows(f.db, f.session))
            .filter(([, rows]) => rows.length > 0)
            .map(([table, rows]) => [table, rows.length]),
    );

test("a chat deleted while its first request waits for the store leaves no rows", async () => {
    const f = await chat(116401);
    try {
        const request = await requestThatWaits(f, () => f.send("session.deleted"));
        expect(request.error).toBeUndefined();
        expect(stored(f)).toEqual({});
    } finally {
        await f.cleanup();
    }
});

test("a failed clean-up after the request is logged and retried, and the request still succeeds", async () => {
    const f = await chat(116402);
    try {
        const request = await requestThatWaits(f, async () => {
            await f.send("session.deleted");
            f.db.exec(
                "CREATE TRIGGER keep_rows BEFORE DELETE ON session_meta BEGIN SELECT RAISE(ABORT, 'injected clean-up failure'); END",
            );
        });
        expect(request.error).toBeUndefined();
        expect(request.logs.join("\n")).toContain("injected clean-up failure");
        expect(stored(f)).toMatchObject({ session_meta: 1, pending_session_cleanup: 1 });
        f.db.exec("DROP TRIGGER keep_rows");
        expect(retryPendingSessionCleanups(f.db)).toMatchObject({ cleared: 1 });
        expect(stored(f)).toEqual({});
    } finally {
        await f.cleanup();
    }
});

test("a deleted chat that is created again is managed again and keeps its rows", async () => {
    const f = await chat(116403);
    try {
        await f.pass();
        await f.send("session.deleted");
        await f.send("session.created");
        writeNote(f);
        const request = await f.pass();
        await drainLastGoodSaves();
        expect(request.bytes).toContain("<session-history>");
        expect(stored(f)).toMatchObject({ notes: 1, session_meta: 1 });
        expect(stored(f).tags).toBeGreaterThan(0);
    } finally {
        await f.cleanup();
    }
});

test("a failed clean-up is not retried on a chat that came back", async () => {
    const f = await chat(116406);
    try {
        await f.pass();
        f.db.exec(
            "CREATE TRIGGER keep_rows BEFORE DELETE ON session_meta BEGIN SELECT RAISE(ABORT, 'injected clean-up failure'); END",
        );
        await f.send("session.deleted");
        expect(stored(f)).toMatchObject({ pending_session_cleanup: 1 });
        f.db.exec("DROP TRIGGER keep_rows");
        await f.send("session.created");
        writeNote(f);
        expect(retryPendingSessionCleanups(f.db)).toMatchObject({ attempted: 0 });
        expect(stored(f)).toMatchObject({ notes: 1, session_meta: 1 });
    } finally {
        await f.cleanup();
    }
});

test("a request from before the deletion keeps the rows of the chat that came back", async () => {
    const f = await chat(116404);
    try {
        await requestThatWaits(f, async () => {
            await f.send("session.deleted");
            await f.send("session.created");
            writeNote(f);
        });
        expect(stored(f)).toMatchObject({ notes: 1 });
    } finally {
        await f.cleanup();
    }
});

test("a chat that came back unannounced keeps its rows", async () => {
    const f = await chat(116405);
    try {
        await f.pass();
        await f.send("session.deleted");
        writeNote(f);
        await f.pass();
        expect(stored(f)).toMatchObject({ notes: 1 });
    } finally {
        await f.cleanup();
    }
});
