import { expect, spyOn, test } from "bun:test";
import {
    loadPersistedLkgInputIds,
    pruneStaleLkgSlots,
} from "../../hooks/magic-context/lkg-persist";
import * as models from "../../shared/models-dev-cache";
import { drainLastGoodSaves, oc2ContextFixture } from "./__tests__/oc2-context.fixture";
import type { SessionContext, V2Message } from "./types";

// OpenCode puts a note in front of a prompt from another session on every request, but
// stores only the origin, in the row's metadata. After a host checkpoint Magic Context
// restores such rows from the store and has to put the note back itself.

const options = { area: "session-origin-restore", temporal: false, cacheTtl: "never" };
type Fixture = Awaited<ReturnType<typeof oc2ContextFixture>>;
type Pass = Awaited<ReturnType<Fixture["pass"]>>;

const note = (from: string): V2Message => ({
    role: "user",
    content: [
        {
            type: "text",
            text: `[From session ${from} — respond normally here, do not reply back unless asked]`,
        },
    ],
});

/** Mark user rows as prompts from another session, and render them as OpenCode does. */
function promptedFrom(f: Fixture, origins: Record<string, string>) {
    for (const [id, sessionID] of Object.entries(origins)) {
        const metadata = { sessionOrigin: { sessionID } };
        f.rows.find((row) => row.id === id)!.metadata = metadata;
        f.raw
            .prepare(
                "UPDATE session_message SET data = json_set(data, '$.metadata', json(?)) WHERE id = ?",
            )
            .run(JSON.stringify(metadata), id);
    }
    return (draft: SessionContext) => {
        draft.messages = draft.messages.flatMap((message) => {
            const sessionID = message.id && origins[message.id];
            if (!sessionID) return [message];
            message.metadata = { sessionOrigin: { sessionID } };
            return sessionID.startsWith("ses") ? [note(sessionID), message] : [message];
        });
    };
}

/** The user rows behind the first summary: rows 0 to 4 are covered in every test. */
const uncoveredUsers = (f: Fixture) => f.rows.slice(5).filter(({ type }) => type === "user");

function expectNotesInPlace(pass: Pass, origins: Record<string, string>) {
    const { messages } = pass.draft;
    const placed = messages.flatMap((message, index) =>
        message.role === "user" && !message.id ? [messages[index + 1]?.id] : [],
    );
    expect(placed).toEqual(
        Object.keys(origins).filter((id) => messages.some((message) => message.id === id)),
    );
}

const permitted = (pass: Pass, allowed: boolean) =>
    expect(pass.logs.join("\n")).toContain(`rewrite permission: allowed=${allowed}`);

async function withFixture(seed: number, run: (f: Fixture) => Promise<void>) {
    const f = await oc2ContextFixture(seed, options);
    const limit = spyOn(models, "getSdkContextLimit").mockReturnValue(1_000_000);
    try {
        await run(f);
    } finally {
        limit.mockRestore();
        await f.cleanup();
    }
}

/** Two prompts from other sessions, one summary, served and saved. */
async function served(f: Fixture) {
    const [first, second] = uncoveredUsers(f);
    const origins = { [first!.id]: "ses_first", [second!.id]: "ses_second" };
    const host = promptedFrom(f, origins);
    f.compartment(4);
    const before = await f.pass(host);
    expectNotesInPlace(before, origins);
    await drainLastGoodSaves();
    return { origins, host, before };
}

for (const reason of [undefined, "manual"] as const) {
    test(
        `notes stay behind ${reason ? "a manual" : "an automatic"} checkpoint when a week later no saved request is left`,
        () =>
            withFixture(17201 + (reason ? 1 : 0), async (f) => {
                const { origins, host, before } = await served(f);
                await f.nativeFold(3, 0, "", reason);
                expect((await f.pass(host)).bytes).toBe(before.bytes);
                await drainLastGoodSaves();
                f.idle(24 * 8);
                expect(pruneStaleLkgSlots(f.db)).toBe(1);
                expect(loadPersistedLkgInputIds(f.db, f.session)).toBeUndefined();
                await f.restart();
                const late = await f.pass(host);
                permitted(late, false);
                expect(late.bytes).toBe(before.bytes);
                expectNotesInPlace(late, origins);
            }),
        60000,
    );
}

test(
    "a saved request older than a prompt does not take the prompt's note away",
    () =>
        withFixture(17203, async (f) => {
            const { host } = await served(f);
            const older = f.db
                .prepare("SELECT input_id_seq AS ids FROM lkg_slots WHERE session_id = ?")
                .get(f.session) as { ids: string };
            f.respond();
            f.user("One more prompt from another session.", 500);
            const id = f.rows.at(-1)!.id;
            const late = promptedFrom(f, { [id]: "ses_late" });
            const edit = (draft: SessionContext) => {
                host(draft);
                late(draft);
            };
            const before = await f.pass(edit);
            await drainLastGoodSaves();
            // As when the save of the last request failed.
            f.db
                .prepare("UPDATE lkg_slots SET input_id_seq = ? WHERE session_id = ?")
                .run(older.ids, f.session);
            await f.nativeFold(3, 0, "", "manual");
            await f.restart();
            const after = await f.pass(edit);
            permitted(after, false);
            expect(after.bytes).toBe(before.bytes);
            expect(after.bytes).toContain("ses_late — respond");
        }),
    60000,
);

test(
    "an origin that is no session id gets no note",
    () =>
        withFixture(17204, async (f) => {
            const [row] = uncoveredUsers(f);
            const host = promptedFrom(f, { [row!.id]: "elsewhere" });
            f.compartment(4);
            const before = await f.pass(host);
            await drainLastGoodSaves();
            await f.nativeFold(3, 0, "", "manual");
            f.db.prepare("DELETE FROM lkg_slots WHERE session_id = ?").run(f.session);
            const after = await f.pass(host);
            expect(after.bytes).toBe(before.bytes);
            expect(after.bytes).not.toContain("[From session");
        }),
    60000,
);

test(
    "a fork of a compacted session starts with the notes of its parent",
    () =>
        withFixture(17205, async (f) => {
            const { origins, host } = await served(f);
            await f.nativeFold(3, 0, "", "manual");
            const parent = await f.pass(host);
            expectNotesInPlace(parent, origins);

            // OpenCode copies the rows with their metadata, under new ids.
            const fork = `ses-fork-${f.session}`;
            const rows = f.raw
                .prepare("SELECT * FROM session_message WHERE session_id = ? ORDER BY seq")
                .all(f.session) as Array<Record<string, string | number | null>>;
            const ids = new Map(rows.map((row) => [row.id as string, `msg_fork_${row.seq}`]));
            const insert = f.raw.prepare(
                "INSERT INTO session_message(id,session_id,type,seq,time_created,time_updated,data) VALUES (?,?,?,?,?,?,?)",
            );
            for (const row of rows)
                insert.run(
                    ids.get(row.id as string)!,
                    fork,
                    row.type,
                    row.seq,
                    row.time_created,
                    row.time_updated,
                    row.data,
                );
            f.raw
                .prepare(
                    "INSERT INTO session_v2(id,directory,fork_session_id,fork_boundary) SELECT ?,directory,?,? FROM session_v2 WHERE id = ?",
                )
                .run(
                    fork,
                    f.session,
                    JSON.stringify({ type: "through", messageID: rows.at(-1)!.id }),
                    f.session,
                );
            const underForkIds = (messages: V2Message[]) =>
                messages.map((message) =>
                    message.id ? { ...message, id: ids.get(message.id) ?? message.id } : message,
                );
            const forked = await f.pass((draft) => {
                host(draft);
                draft.sessionID = fork;
                draft.messages = underForkIds(draft.messages);
            });
            expect(JSON.stringify(forked.draft.messages)).toBe(
                JSON.stringify(underForkIds(parent.draft.messages)),
            );
        }),
    60000,
);

for (const copy of ["on disk", "in memory"] as const) {
    test(
        `rows an older release restored without notes stay so while a saved request shows it (${copy})`,
        () =>
            withFixture(copy === "on disk" ? 17206 : 17207, async (f) => {
                const [row] = uncoveredUsers(f);
                promptedFrom(f, { [row!.id]: "ses_older" });
                f.compartment(4);
                // The request as the older release restored it: the row's metadata names the
                // origin, but no note was sent.
                const before = await f.pass((draft) => {
                    draft.messages.find(({ id }) => id === row!.id)!.metadata = {
                        sessionOrigin: { sessionID: "ses_older" },
                    };
                });
                await drainLastGoodSaves();
                if (copy === "on disk") {
                    await f.nativeFold(3, 0, "", "manual");
                    await f.restart();
                } else {
                    // As when saving it failed.
                    f.db.prepare("DELETE FROM lkg_slots WHERE session_id = ?").run(f.session);
                    await f.fold(0);
                }
                const after = await f.pass();
                permitted(after, false);
                expect(after.bytes).toBe(before.bytes);
                expect(after.bytes).not.toContain("[From session");
            }),
        60000,
    );
}
