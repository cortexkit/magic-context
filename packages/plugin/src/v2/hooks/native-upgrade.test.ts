import { expect, spyOn, test } from "bun:test";
import * as fs from "node:fs";
import { NativeFoldReplay } from "../fold/native-replay";
import { encodeAdmissionV3, floorFor, hostCheckpointCarrier } from "../fold/native-replay-v3";
import { foldDigest } from "../fold/owner";
import { CHECKPOINT_NOTE } from "../fold/summary";
import { V2StoreReader } from "../store-reader";
import { oc2ContextFixture } from "./__tests__/oc2-context.fixture";
import { HEAD_IDS } from "./payload";

const text = (messages: Array<{ content: Array<Record<string, unknown>> }>) =>
    messages
        .flatMap((message) => message.content)
        .map((part) => part.text ?? "")
        .join("\n");

test.each([
    ["checkpoint only", true, false, true],
    ["checkpoint and tail", false, false, false],
    ["checkpoint without its historical transcript", true, true, false],
] as const)("an old host-checkpoint receipt depends on its own served carrier (%s)", async (_, onlyCheckpoint, withoutRecentContext, usesCarrier) => {
    const f = await oc2ContextFixture(8659, { instructions: false, temporal: false });
    try {
        for (const row of f.rows) f.edit(row.id, `Legacy source row ${row.seq} ends here.`);
        await f.pass();
        const cutID = await f.nativeFold(3, 2, "", "manual");
        const original = f.rows.map((row) => row.text);
        const summary = "The old host wrote this summary.";
        f.raw
            .prepare("UPDATE session_message SET data=? WHERE id=?")
            .run(
                JSON.stringify({ status: "completed", summary, recent: original.join("\n") }),
                cutID,
            );
        const reader = new V2StoreReader(process.env.OPENCODE_DB!);
        try {
            const cut = reader.latestCompaction(f.session)!;
            expect(cut.id).toBe(cutID);
            const payload = encodeAdmissionV3({
                version: 3,
                replay: {
                    floor: floorFor(cut, "host-checkpoint"),
                    controls: [],
                    ...(withoutRecentContext ? { withoutRecentContext } : {}),
                },
                proof: {
                    admissionID: cut.id,
                    sessionID: f.session,
                    sourceDigest: foldDigest(reader.hostIdentity()),
                    summaryDigest: foldDigest(summary),
                    historyDigest: foldDigest("[]"),
                },
            });
            await f.hostStorage.set(`native-fold/v3/${f.session}`, {
                payload,
                digest: foldDigest(payload),
            });
            await f.restart();
            if (!onlyCheckpoint) f.user("Now continue with a raw tail", 1_000);
            const served = await f.pass((draft) => {
                const carrier = hostCheckpointCarrier(cut);
                draft.messages = onlyCheckpoint ? [carrier] : [carrier, draft.messages.at(-1)!];
            });
            const body = text(served.draft.messages);
            expect(body.includes(summary)).toBe(usesCarrier);
            expect(body.includes("<conversation-checkpoint>")).toBe(usesCarrier);
            for (const snippet of original) expect(body.split(snippet)).toHaveLength(2);
        } finally {
            reader.close();
        }
    } finally {
        await f.cleanup();
    }
});

test("a V2 upgrade preserves warm and expired bytes and converts only on an independently rebuilding pass", async () => {
    const f = await oc2ContextFixture(8631, {
        area: "native-v2-upgrade",
        instructions: false,
        temporal: false,
        cacheTtl: "30s",
    });
    try {
        f.respond();
        const before = await f.pass();
        const oldTexts = f.rows.map((row) => row.text);
        for (const value of oldTexts) expect(text(before.draft.messages)).toContain(value);
        await f.nativeFold(2);
        await f.restart();
        const warm = await f.pass();
        expect(warm.bytes).toBe(before.bytes);
        expect(warm.logs.some((line) => line.includes("upgrade-state HARD"))).toBe(false);
        expect(
            await f.hostStorage.get(`native-fold/v3/${encodeURIComponent(f.session)}`),
        ).toBeUndefined();
        f.idle(1);
        // An expired cache alone replays the warm bytes and converts nothing.
        const expired = await f.pass();
        expect(expired.bytes).toBe(before.bytes);
        expect(expired.logs.some((line) => line.includes("upgrade-state HARD"))).toBe(false);
        f.setSystem("A changed system prefix rebuilds the request.");
        const upgraded = await f.pass();
        expect(
            upgraded.logs.filter((line) => line.includes("upgrade-state HARD mode=source-repair")),
        ).toHaveLength(1);
        for (const value of oldTexts) expect(text(upgraded.draft.messages)).toContain(value);
        expect(text(upgraded.draft.messages)).not.toContain("<recent-context>");
        expect((await f.pass()).bytes).toBe(upgraded.bytes);
        await f.restart();
        expect((await f.pass()).bytes).toBe(upgraded.bytes);
        f.respond();
        f.user("new user turn after the upgrade", 1000);
        const growing = await f.pass();
        for (const value of oldTexts) expect(text(growing.draft.messages)).toContain(value);
        await f.nativeFold();
        const folded = await f.pass();
        expect(folded.bytes).toBe(growing.bytes);
        await f.restart();
        const restarted = await f.pass();
        expect(restarted.bytes).toBe(folded.bytes);
        for (const value of oldTexts) expect(text(restarted.draft.messages)).toContain(value);
        expect(f.sessionLogs().filter((line) => line.includes("upgrade-state HARD"))).toHaveLength(
            1,
        );
    } finally {
        await f.cleanup();
    }
}, 60000);

test("a V2 upgrade retires an oversized host transcript only after a permitted summary rebuild", async () => {
    const f = await oc2ContextFixture(8632, {
        area: "native-v2-upgrade",
        instructions: false,
        temporal: false,
        cacheTtl: "30s",
    });
    try {
        await f.pass();
        await f.nativeFold(2, 0, "duplicated host transcript ".repeat(360000));
        expect(text([f.checkpoint!])).toContain("<recent-context>");
        f.compartment(f.rows.length - 1);
        f.user("continue after the completed host checkpoint", 1000);
        await f.restart();
        f.idle(1);
        // The repair needs a pass that may replace the prefix; an expiry alone is not one.
        f.setModel("second-model");
        const repaired = await f.pass();
        const sent = text(repaired.draft.messages);
        expect(sent).toContain("<session-history>");
        expect(sent).not.toContain("<recent-context>");
        expect(sent).not.toContain("duplicated host transcript");
        expect(Buffer.byteLength(repaired.bytes)).toBeLessThan(50000);
        expect(repaired.logs.filter((line) => line.includes("upgrade-state HARD"))).toHaveLength(1);
        expect((await f.pass()).bytes).toBe(repaired.bytes);
        await f.restart();
        expect((await f.pass()).bytes).toBe(repaired.bytes);
        // The head the hook answers with stays in Magic Context; capture what it
        // hands native admission to compare it with the served head.
        const supplied: Array<{ summary: string; checkpointText?: string }> = [];
        const realSupply = NativeFoldReplay.prototype.supply;
        const supply = spyOn(NativeFoldReplay.prototype, "supply").mockImplementation(function (
            this: NativeFoldReplay,
            args,
        ) {
            supplied.push({ summary: args.summary, checkpointText: args.checkpointText });
            return realSupply.call(this, args);
        });
        let nextCut: string;
        try {
            nextCut = await f.nativeFold();
        } finally {
            supply.mockRestore();
        }
        const data = f.raw.prepare("SELECT data FROM session_message WHERE id=?").get(nextCut) as {
            data: string;
        };
        const summary = JSON.parse(data.data).summary as string;
        // The host stores the fixed note; the fold stands for the head Magic
        // Context served, which the pass after the fold serves unchanged.
        expect(summary).toBe(CHECKPOINT_NOTE);
        const head = repaired.draft.messages.find((message) => message.id === HEAD_IDS[0])
            ?.content[0]?.text;
        expect(supplied).toEqual([{ summary: head!, checkpointText: CHECKPOINT_NOTE }]);
        expect(head).toContain("<session-history>");
        expect(sent).toContain(head!);
        expect(sent).not.toContain("<conversation-checkpoint>");
        // The permitted rebuild is now a model-change fold, which merges the new
        // summary into m[0]; the published compartment is served there.
        expect(head).toContain("Review history 0");
        const delta = repaired.draft.messages.find((message) => message.id === HEAD_IDS[1]);
        expect(JSON.stringify(delta?.content)).toContain(
            "no new content since last materialization",
        );
        expect((await f.pass()).bytes).toBe(repaired.bytes);
    } finally {
        await f.cleanup();
    }
}, 60000);

test("a legacy source repair preserves the unsummarized gap before keepID and advances the durable floor once", async () => {
    const f = await oc2ContextFixture(8633, {
        area: "native-v2-upgrade",
        host: "2.1.0",
        instructions: false,
        temporal: false,
        cacheTtl: "30s",
    });
    try {
        f.respond(120);
        await f.pass();
        const old = f.rows.map((row) => ({ ...row }));
        await f.nativeFold(2, 2, "");
        f.compartment(old.length - 6);
        f.user("continue after repairing the legacy source gap", 1000);
        await f.restart();
        f.idle(1);
        // The repair needs a pass that may replace the prefix; an expiry alone is not one.
        f.setSystem("A changed system prefix rebuilds the request.");
        const repaired = await f.pass();
        const body = text(repaired.draft.messages);
        expect(body).toContain("<session-history>");
        for (const row of old.slice(f.coveredThrough + 1)) expect(body).toContain(row.text);
        expect(repaired.logs.filter((line) => line.includes("mode=source-repair"))).toHaveLength(1);
        const receipt = (await f.hostStorage.get(
            `native-fold/v3/${encodeURIComponent(f.session)}`,
        )) as { payload: string };
        const saved = JSON.parse(receipt.payload);
        expect(saved.replay.floor.id).toBe(old[f.coveredThrough]!.id);
        expect(saved.replay.floor.after).toBe(old[f.coveredThrough]!.seq);
        const range = spyOn(V2StoreReader.prototype, "range");
        try {
            await f.restart();
            expect((await f.pass()).bytes).toBe(repaired.bytes);
            await f.nativeFold();
            expect((await f.pass()).bytes).toBe(repaired.bytes);
            expect(range.mock.calls.length).toBeGreaterThan(0);
            expect(range.mock.calls.every(([, after]) => after >= saved.replay.floor.seq - 1)).toBe(
                true,
            );
        } finally {
            range.mockRestore();
        }
        expect(f.sessionLogs().filter((line) => line.includes("upgrade-state HARD"))).toHaveLength(
            1,
        );
    } finally {
        await f.cleanup();
    }
}, 60000);

test("the context pass and its optional capture use only the existing path stats", async () => {
    const f = await oc2ContextFixture(8673, { instructions: false, temporal: false });
    const path = process.env.OPENCODE_DB!;
    const stat = fs.statSync;
    let count = 0;
    const stats = spyOn(fs, "statSync").mockImplementation((...args) => {
        if (args[0] === path) count++;
        return stat(...args);
    });
    const capture = spyOn(NativeFoldReplay.prototype, "capture");
    try {
        await f.pass();
        const first = count;
        count = 0;
        await f.pass();
        // Measured with the production files from before capture took the
        // draft reader's identity: the same 10 stats on the first pass (one
        // pooled miss, one standalone open by the subagent check when the
        // session's meta row is created, and pooled hits) and 5 on the warm
        // pass. The identity comes from the pass reader the context hook
        // already opened, so passing it adds none.
        expect({ first, warm: count }).toEqual({ first: 10, warm: 5 });
        expect(capture).toHaveBeenCalledTimes(2);
    } finally {
        capture.mockRestore();
        stats.mockRestore();
        await f.cleanup();
    }
});

test("a host file exchanged between the context pass's draft read and its capture saves no capture", async () => {
    const f = await oc2ContextFixture(8674, { instructions: false, temporal: false });
    const path = process.env.OPENCODE_DB!;
    const key = `native-fold-state/v3/${encodeURIComponent(f.session)}`;
    const original = NativeFoldReplay.prototype.capture;
    let exchange = true;
    const capture = spyOn(NativeFoldReplay.prototype, "capture").mockImplementation(async function (
        this: NativeFoldReplay,
        ...args: Parameters<NativeFoldReplay["capture"]>
    ) {
        if (exchange) {
            // A backup with the same rows is moved over the path after the
            // pass read its draft and before the optional capture runs.
            f.raw.exec("PRAGMA wal_checkpoint(TRUNCATE)");
            fs.copyFileSync(path, `${path}.restored`);
            fs.renameSync(`${path}.restored`, path);
            exchange = false;
        }
        return original.apply(this, args);
    });
    try {
        const skipped = await f.pass();
        expect(skipped.logs.filter((line) => line.includes("capture skipped"))).toHaveLength(1);
        expect(await f.hostStorage.get(key)).toBeUndefined();
        // The next pass reads the new file throughout, so its capture is saved.
        const next = await f.pass();
        expect(next.logs.filter((line) => line.includes("capture skipped"))).toEqual([]);
        const reader = new V2StoreReader(path);
        const identity = reader.hostIdentity();
        reader.close();
        const saved = (await f.hostStorage.get(key)) as { payload: string };
        expect(JSON.parse(saved.payload).sourceDigest).toBe(foldDigest(identity));
        expect(capture).toHaveBeenCalledTimes(2);
    } finally {
        capture.mockRestore();
        await f.cleanup();
    }
});
