import { expect, spyOn, test } from "bun:test";
import { clearCachedM0M1 } from "../../features/magic-context/storage-meta-shared";
import { nativeRowID } from "../fold/native-replay";
import type { AdmissionV3 } from "../fold/native-replay-v3";
import { V2StoreReader } from "../store-reader";
import { oc2ContextFixture } from "./__tests__/oc2-context.fixture";
import type { SessionContext, V2Message } from "./types";

test("an ID-bearing effort change is not a row anchor and replays once after a fold and model switch", async () => {
    const f = await oc2ContextFixture(62971, {
        area: "oc27-effort-replay",
        appVersion: "2.7.0",
        instructions: false,
        temporal: false,
        cacheTtl: "never",
    });
    try {
        const anchor = f.rows.at(-2)!;
        const effort: V2Message = {
            id: "model-switch-event",
            role: "system",
            content: [{ type: "effort", effort: "low", previous: "high" }],
        };
        expect(nativeRowID(effort)).toBeUndefined();
        const withLiveEffort = (draft: SessionContext) => {
            const index = draft.messages.findIndex(({ id }) => id === anchor.id);
            expect(index).toBeGreaterThanOrEqual(0);
            draft.messages.splice(index + 1, 0, structuredClone(effort));
        };
        f.compartment(5);
        const first = await f.pass(withLiveEffort);
        expect(first.draft.messages.filter(({ id }) => id === effort.id)).toEqual([effort]);
        await f.nativeFold(3, 3, "", "manual");
        await f.restart();
        f.setModel("gpt-4.1-mini");
        const keptAt = first.input.findIndex(({ id }) => id === effort.id);
        expect(keptAt).toBeGreaterThanOrEqual(0);
        const tools = { role: "system", content: [{ type: "tools", add: [{ name: "search" }] }] };
        const suffix = structuredClone(first.input.slice(keptAt));
        suffix.splice(1, 0, tools);
        const replay = await f.pass((draft) => {
            // The fixture only includes the checkpoint itself by default.
            draft.messages.push(...suffix);
        });
        expect(
            replay.draft.messages.filter(({ content }) => content[0]?.type === "effort"),
        ).toEqual([effort]);
        const at = replay.draft.messages.findIndex(({ id }) => id === effort.id);
        expect(replay.draft.messages[at + 1]).toEqual(tools);
        expect(replay.draft.messages[at + 2]?.id).toBe(suffix[2]?.id);
        expect(replay.logs.join("\n")).not.toContain("Native carrier has no source row coordinate");
    } finally {
        await f.cleanup();
    }
});

for (const temporal of [false, true]) {
    test(`message times never read the host system ID (${temporal ? "temporal markers" : "anchors only"})`, async () => {
        const f = await oc2ContextFixture(62980 + Number(temporal), {
            area: "oc27-message-times",
            appVersion: "2.7.0",
            instructions: false,
            temporal,
        });
        const times = spyOn(V2StoreReader.prototype, "messageTimes");
        try {
            f.instruction("Host catalogue update");
            const catalog = f.rows.at(-1)!.id;
            const incoming = f.rows.at(-2)!.id;
            const request = await f.pass((draft) => {
                draft.messages.find(
                    (message) => message.content[0]?.text === "Host catalogue update",
                )!.id = catalog;
            });
            const queried = times.mock.calls.flatMap(([, ids]) => ids);
            expect(queried).toContain(incoming);
            expect(queried).not.toContain(catalog);
            expect(request.draft.messages.find(({ id }) => id === catalog)?.role).toBe("system");
        } finally {
            times.mockRestore();
            await f.cleanup();
        }
    });
}

// A fix to native admission should turn this test red on purpose.
test("known gap: a matching admission with a deleted effort-control row refuses before managed restoration", async () => {
    const f = await oc2ContextFixture(62970, {
        area: "oc2-deleted-boundary-control-witness",
        instructions: false,
        temporal: false,
        cacheTtl: "never",
    });
    try {
        const controlAnchor = f.rows[8]!;
        const latestSummaryEnd = f.rows[13]!;
        f.compartment(5);
        await f.pass((draft) => {
            const index = draft.messages.findIndex(({ id }) => id === controlAnchor.id);
            expect(index).toBeGreaterThan(0);
            draft.messages.splice(index + 1, 0, {
                role: "system",
                content: [{ type: "effort", effort: "low", previous: "high" }],
            });
        });
        f.compartment(13);
        await f.nativeFold(3, 2, "", "manual");
        const key = `native-fold/v3/${encodeURIComponent(f.session)}`;
        const receipt = (await f.hostStorage.get(key)) as { payload: string };
        const admission = JSON.parse(receipt.payload) as AdmissionV3;
        expect(admission.replay.floor.id).toBe(latestSummaryEnd.id);
        expect(admission.replay.controls).toContainEqual({
            after: controlAnchor.id,
            effort: "low",
            previous: "high",
        });
        f.user("the turn after the hidden control anchor was removed", 1000);
        f.raw.prepare("DELETE FROM session_message WHERE id = ?").run(controlAnchor.id);
        clearCachedM0M1(f.db, f.session);
        await f.restart();
        const pass = await f.attempt();
        expect(pass.error).toBeInstanceOf(Error);
        expect(pass.logs.join("\n")).toContain("[MC-S06]");
        expect(
            pass.logs.filter((line) =>
                line.includes("replay refused: missing usable checkpoint boundary"),
            ),
        ).toHaveLength(2);
    } finally {
        await f.cleanup();
    }
});
