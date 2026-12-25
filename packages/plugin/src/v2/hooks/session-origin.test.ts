import { expect, spyOn, test } from "bun:test";
import { loadPersistedLkgSlot } from "../../hooks/magic-context/lkg-persist";
import { getSlot } from "../../hooks/magic-context/lkg-slot";
import * as models from "../../shared/models-dev-cache";
import {
    drainLastGoodSaves,
    durableLastGoodDigest,
    installBusyAdmission,
    oc2ContextFixture,
} from "./__tests__/oc2-context.fixture";
import type { SessionContext, V2Message } from "./types";

const options = { area: "session-origin", temporal: false, cacheTtl: "never" };

const originNote = (id: string): V2Message => ({
    role: "user",
    content: [
        {
            type: "text",
            text: `[From session ${id} — respond normally here, do not reply back unless asked]`,
        },
    ],
});

function insertNote(draft: SessionContext, owner: string, note: V2Message) {
    const index = draft.messages.findIndex(({ id }) => id === owner);
    if (index !== -1) draft.messages.splice(index, 0, note);
}

for (const count of [1, 2]) {
    test(`OC2 captures and replays ${count} session origin note(s) without changing request bytes`, async () => {
        const f = await oc2ContextFixture(17100 + count, options);
        const busy = installBusyAdmission();
        const limit = spyOn(models, "getSdkContextLimit").mockReturnValue(1_000_000);
        try {
            const users = f.rows.filter(({ type }) => type === "user");
            const owners =
                count === 1 ? [users[0]!] : [users[0]!, users[Math.floor(users.length / 2)]!];
            const notes = owners.map((_, index) => originNote(`ses_${index + 1}`));
            const edit = (draft: SessionContext, withNotes = true) => {
                owners.forEach(({ id }, index) => {
                    const owner = draft.messages.find((message) => message.id === id)!;
                    if (index === 1) owner.metadata = { sessionOrigin: { sessionID: "ses_2" } };
                    else delete owner.metadata;
                    if (withNotes) insertNote(draft, id, notes[index]!);
                });
            };
            const baseline = count === 2 ? await f.pass((draft) => edit(draft, false)) : undefined;
            const before = await f.pass(edit);
            for (const [index, owner] of owners.entries()) {
                const position = before.draft.messages.findIndex(({ id }) => id === owner.id);
                expect(position).toBeGreaterThan(0);
                expect(before.draft.messages[position - 1]).toEqual(notes[index]!);
            }
            if (baseline) {
                edit(baseline.draft);
                expect(before.bytes).toBe(
                    JSON.stringify({
                        system: baseline.draft.system,
                        messages: baseline.draft.messages,
                    }),
                );
            }
            await drainLastGoodSaves();
            const slot = loadPersistedLkgSlot(f.db, f.session);
            for (const note of notes)
                expect(slot?.jsonPrefix ?? "").toContain(note.content[0]!.text as string);
            const steady = await f.pass(edit);
            expect(steady.bytes).toBe(before.bytes);
            await f.restart();
            const first = await f.pass(edit);
            expect(first.logs.join("\n")).not.toContain("lkg_restart_rebuild");
            expect(first.logs.join("\n")).toContain("rewrite permission: allowed=false");
            expect(first.bytes).toBe(before.bytes);
            expect(getSlot(f.session)?.inputIdSeq).toEqual(slot?.inputIdSeq);

            busy.state.exhaustNext = true;
            const replay = await f.attempt(edit);
            expect(replay.error, replay.logs.join("\n")).toBeUndefined();
            expect(replay.logs.join("\n")).toContain("lkg_replay_served");
            expect(
                JSON.stringify({ system: replay.draft.system, messages: replay.draft.messages }),
            ).toBe(before.bytes);
        } finally {
            limit.mockRestore();
            busy.restore();
            await f.cleanup();
        }
    }, 60000);
}

test("OC2 keeps an origin note that arrives after a last-good replay", async () => {
    const f = await oc2ContextFixture(17106, options);
    const busy = installBusyAdmission();
    const limit = spyOn(models, "getSdkContextLimit").mockReturnValue(1_000_000);
    try {
        await f.pass();
        await drainLastGoodSaves();
        busy.state.exhaustNext = true;
        const replay = await f.attempt();
        expect(replay.logs.join("\n")).toContain("lkg_replay_served");

        f.respond();
        f.user("Continue with the review.", 500);
        const owner = f.rows.filter(({ type }) => type === "user").at(-1)!;
        const note = originNote("ses_after_replay");
        const edit = (draft: SessionContext) => {
            draft.messages.find(({ id }) => id === owner.id)!.metadata = {
                sessionOrigin: { sessionID: "ses_after_replay" },
            };
            insertNote(draft, owner.id, note);
        };
        for (let pass = 0; pass < 2; pass++) {
            const result = await f.pass(edit);
            expect(result.logs.join("\n")).toContain("rewrite permission: allowed=false");
            const position = result.draft.messages.findIndex(({ id }) => id === owner.id);
            expect(position).toBeGreaterThan(0);
            expect(result.draft.messages[position - 1]).toEqual(note);
            expect(result.bytes.split("ses_after_replay — respond").length).toBe(2);
        }
    } finally {
        limit.mockRestore();
        busy.restore();
        await f.cleanup();
    }
}, 60000);

test("OC2 cuts an origin note with its summarized user row", async () => {
    const f = await oc2ContextFixture(17103, options);
    try {
        const owner = f.rows.find(({ type }) => type === "user")!;
        const note = originNote("ses_covered");
        f.compartment(4);
        const result = await f.pass((draft) => {
            delete draft.messages.find(({ id }) => id === owner.id)!.metadata;
            insertNote(draft, owner.id, note);
        });
        expect(result.draft.messages.some(({ id }) => id === owner.id)).toBe(false);
        expect(result.bytes).not.toContain("ses_covered");
        expect(result.logs.join("\n")).not.toContain("capture unavailable");
    } finally {
        await f.cleanup();
    }
}, 60000);

for (const admission of ["native", "none"] as const) {
    test(`OC2 checkpoint (admission: ${admission}) keeps an uncovered origin note after a cold load`, async () => {
        const f = await oc2ContextFixture(17105, options);
        try {
            const owner = f.rows.slice(5).find(({ type }) => type === "user")!;
            const note = originNote("ses_checkpoint");
            const metadata = { sessionOrigin: { sessionID: "ses_checkpoint" } };
            f.raw
                .prepare(
                    "UPDATE session_message SET data = json_set(data, '$.metadata', json(?)) WHERE id = ?",
                )
                .run(JSON.stringify(metadata), owner.id);
            f.compartment(4);
            const before = await f.pass((draft) => {
                draft.messages.find(({ id }) => id === owner.id)!.metadata = metadata;
                insertNote(draft, owner.id, note);
            });
            expect(before.bytes).toContain("ses_checkpoint");
            await drainLastGoodSaves();
            if (admission === "native") await f.nativeFold(3, 0, "", "manual");
            else await f.fold(0);
            expect((await f.pass()).bytes).toBe(before.bytes);
            await f.restart();
            expect((await f.pass()).bytes).toBe(before.bytes);
        } finally {
            await f.cleanup();
        }
    }, 60000);
}

for (const { note, metadata } of [
    { note: { role: "user", content: [{ type: "text", text: "Unknown user message" }] } },
    { note: originNote("ses_contradicted"), metadata: {} },
    {
        note: originNote("ses_wrong_source"),
        metadata: { sessionOrigin: { sessionID: "ses_different" } },
    },
]) {
    test(`OC2 declines an unbound user carrier: ${note.content[0]!.text}`, async () => {
        const f = await oc2ContextFixture(17104, options);
        try {
            const owner = f.rows.find(({ type }) => type === "user")!;
            const result = await f.pass((draft) => {
                const row = draft.messages.find(({ id }) => id === owner.id)!;
                if (metadata) row.metadata = metadata;
                else delete row.metadata;
                insertNote(draft, owner.id, note);
            });
            expect(result.logs.join("\n")).toContain("capture unavailable");
            await drainLastGoodSaves();
            expect(durableLastGoodDigest(f)).toBeUndefined();
        } finally {
            await f.cleanup();
        }
    }, 60000);
}
