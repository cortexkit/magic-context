import { expect, spyOn, test } from "bun:test";
import { getPendingOps, queuePendingOp } from "../../features/magic-context/storage";
import { getStrippedPlaceholderIds } from "../../features/magic-context/storage-meta-persisted";
import * as replayDocument from "../../features/magic-context/storage-replay-document";
import { readReplayEnvelope } from "../../features/magic-context/storage-replay-document";
import {
    getTagNumberByMessageId,
    insertTag,
    markTagDropped,
} from "../../features/magic-context/storage-tags";
import { setCtxReduceRegisteredGlobally } from "../../hooks/magic-context/ctx-reduce-availability";
import { isLegacyForeignTextTag } from "../../hooks/magic-context/foreign-text-parts";
import * as checkpointRide from "../../hooks/magic-context/host-checkpoint-ride";
import * as lkgRecoveryPrefix from "../../hooks/magic-context/lkg-recovery-prefix";
import { requestPendingMaterialization } from "../../hooks/magic-context/pending-materialization";
import { estimateTokens } from "../../hooks/magic-context/read-session-formatting";
import { HOST_SYSTEM_REPAIR } from "../../hooks/magic-context/served-shape-repair";
import * as instructionSupersession from "../fold/instruction-supersession";
import { retiredLiveInstructionIDs } from "../fold/instruction-supersession";
import { NativeFoldReplay } from "../fold/native-replay";
import { addCodeModeEntries, replaceCodeModeCatalog } from "./__tests__/code-mode-catalog.fixture";
import {
    capturedLastGoodDigest,
    drainLastGoodSaves,
    durableLastGoodDigest,
    installBusyAdmission,
    oc2ContextFixture,
} from "./__tests__/oc2-context.fixture";
import * as payload from "./payload";
import type { SessionContext } from "./types";

const options = { area: "issue-879", instructions: false, temporal: false, cacheTtl: "never" };
const both = { instructionSources: ["core/codemode", "core/mcp-guidance"] };
const code = { instructionSources: ["core/codemode"] };
const mcp = { instructionSources: ["core/mcp-guidance"] };
const guidance = (name: string) =>
    `<mcp_instructions>\n  <server name="review">\n    ${name}\n  </server>\n</mcp_instructions>`;
const fullGuidance = (name: string) =>
    `The available MCP server instructions have changed. This list supersedes the previous one.\n${guidance(name)}`;
const delta =
    'New MCP server instructions are available in addition to those previously listed:\n  <server name="new">\n    NEW_SERVER\n  </server>';
const combined = (name: string) => `${replaceCodeModeCatalog([name])}\n\n${fullGuidance(name)}`;
const instructionTexts = (
    pass: Awaited<ReturnType<Awaited<ReturnType<typeof oc2ContextFixture>>["pass"]>>,
) =>
    pass.draft.messages
        .filter((message) => message.role === "system")
        .flatMap((message) => message.content.map((part) => part.text));

test("OpenCode 2.7 replays legacy instruction bytes, then cleans them on a model rebuild", async () => {
    const f = await oc2ContextFixture(29880, { ...options, appVersion: "2.7.0" });
    const withSystemIDs = (draft: SessionContext) => {
        setCtxReduceRegisteredGlobally(true);
        draft.tools.ctx_reduce = { description: "Reduce context", input: { type: "object" } };
        for (const message of draft.messages) {
            if (message.role === "system")
                message.id = f.rows.find((row) => row.text === message.content[0]?.text)?.id;
        }
    };
    const pass = () => f.pass(withSystemIDs);
    try {
        await pass();
        f.instruction("First app-owned instruction");
        const firstID = f.rows.at(-1)!.id;
        f.instruction("Second app-owned instruction");
        const secondID = f.rows.at(-1)!.id;
        insertTag(f.db, f.session, `${firstID}:p0`, "message", 27, 901);
        insertTag(f.db, f.session, `${secondID}:p0`, "message", 28, 902);
        markTagDropped(f.db, f.session, 902);
        queuePendingOp(f.db, f.session, 901, "drop", Date.now());

        const old = await pass();
        expect(instructionTexts(old)).toEqual([
            "§901§ First app-owned instruction",
            "[dropped §902§]",
        ]);
        expect((await pass()).bytes).toBe(old.bytes);
        expect(getPendingOps(f.db, f.session)).toEqual([]);
        expect(isLegacyForeignTextTag(f.session, 901)).toBe(true);
        expect(readReplayEnvelope(f.db, f.session).servedShapeRepair).toBeUndefined();

        const lastGood = capturedLastGoodDigest(f);
        expect(lastGood).toBeDefined();
        f.db.exec(`CREATE TEMP TRIGGER refuse_instruction_repair
            BEFORE UPDATE OF trailing_blank_decisions ON session_meta
            WHEN json_extract(NEW.trailing_blank_decisions, '$.servedShapeRepair') IS NOT NULL
            BEGIN SELECT RAISE(FAIL, 'refuse repaired request'); END`);
        try {
            f.setModel("gpt-4.1-mini");
            const refused = await f.attempt(withSystemIDs);
            expect(refused.error).toBeInstanceOf(Error);
            expect(readReplayEnvelope(f.db, f.session).servedShapeRepair).toBeUndefined();
            expect(capturedLastGoodDigest(f)).toEqual(lastGood);
        } finally {
            f.db.exec("DROP TRIGGER refuse_instruction_repair");
        }
        expect(instructionTexts(await pass())).toEqual(instructionTexts(old));

        f.setModel("gpt-4.1");
        const rebuilt = await pass();
        expect(instructionTexts(rebuilt)).toEqual([
            "First app-owned instruction",
            "Second app-owned instruction",
        ]);
        expect(Object.keys(readReplayEnvelope(f.db, f.session).servedShapeRepair ?? {})).toEqual([
            `${HOST_SYSTEM_REPAIR}${firstID}`,
            `${HOST_SYSTEM_REPAIR}${secondID}`,
        ]);
        await f.restart();
        expect((await pass()).bytes).toBe(rebuilt.bytes);
    } finally {
        await f.cleanup();
    }
});

test("a late busy replay does not commit the staged host instruction cleanup", async () => {
    const f = await oc2ContextFixture(29882, { ...options, appVersion: "2.7.0" });
    const begin = checkpointRide.beginHostCheckpointPass;
    let pending: Set<string> | undefined;
    const rides = spyOn(checkpointRide, "beginHostCheckpointPass").mockImplementation(
        (id, sessions) => {
            pending = sessions;
            begin(id, sessions);
        },
    );
    const adaptCurrent = payload.adaptPayload;
    let failCommit = false;
    let reachedCleanCommit = false;
    const projection = spyOn(payload, "adaptPayload").mockImplementation((...args) => {
        const result = adaptCurrent(...args);
        const commit = result.commit;
        result.commit = () => {
            if (
                failCommit &&
                result.messages.some(
                    ({ info, parts }) =>
                        info.hostSystemID &&
                        JSON.stringify(parts).includes('"text":"Unnumbered instruction"'),
                )
            ) {
                failCommit = false;
                reachedCleanCommit = true;
                throw Object.assign(new Error("database is locked"), { code: "SQLITE_BUSY" });
            }
            commit();
        };
        return result;
    });
    try {
        const prepare = (draft: SessionContext) => {
            setCtxReduceRegisteredGlobally(true);
            draft.tools.ctx_reduce = { description: "Reduce context", input: { type: "object" } };
            const instruction = draft.messages.find(
                (message) => message.content[0]?.text === "Unnumbered instruction",
            );
            if (instruction)
                instruction.id = f.rows.find((row) => row.text === "Unnumbered instruction")?.id;
        };
        await f.pass(prepare);
        f.instruction("Unnumbered instruction");
        const id = f.rows.at(-1)!.id;
        insertTag(f.db, f.session, `${id}:p0`, "message", 23, 903);
        const served = await f.pass(prepare);
        expect(instructionTexts(served)).toEqual(["§903§ Unnumbered instruction"]);
        const lastGood = capturedLastGoodDigest(f);
        requestPendingMaterialization(pending!, f.session, "user_flush");
        failCommit = true;
        const replay = await f.pass(prepare);
        expect(reachedCleanCommit).toBe(true);
        expect(replay.bytes).toBe(served.bytes);
        expect(readReplayEnvelope(f.db, f.session).servedShapeRepair).toBeUndefined();
        expect(capturedLastGoodDigest(f)).toEqual(lastGood);
    } finally {
        projection.mockRestore();
        rides.mockRestore();
        await f.cleanup();
    }
});

test("a pressure rebuild clears thinking bound to the old numbered instruction", async () => {
    const f = await oc2ContextFixture(29883, {
        ...options,
        appVersion: "2.7.0",
        provider: "anthropic",
        model: "claude-opus-5-5",
        configOverrides: { keep_reasoning_tokens: 10000 },
    });
    try {
        const advertiseTool = (draft: SessionContext) => {
            setCtxReduceRegisteredGlobally(true);
            draft.tools.ctx_reduce = { description: "Reduce context", input: { type: "object" } };
        };
        await f.pass(advertiseTool);
        f.instruction("Read the tool catalogue");
        const id = f.rows.at(-1)!.id;
        f.respond();
        const signed = f.rows.at(-1)!.id;
        f.user("The later question", 1000);
        f.respond();
        f.user("And another question", 1000);
        insertTag(f.db, f.session, `${id}:p0`, "message", 23, 904);
        const prepare = (draft: SessionContext) => {
            advertiseTool(draft);
            draft.messages.find(
                (message) => message.content[0]?.text === "Read the tool catalogue",
            )!.id = id;
            draft.messages
                .find((message) => message.id === signed)!
                .content.unshift({
                    type: "reasoning",
                    text: "Reasoning over the numbered instruction",
                    native: { anthropic: { signature: "signed-with-number" } },
                });
        };
        const served = await f.pass(prepare);
        expect(instructionTexts(served)).toEqual(["§904§ Read the tool catalogue"]);
        expect(served.bytes).toContain("signed-with-number");
        // The provider's high input-token count permits a rebuild without a flush or a head edit.
        f.respond(1, 960000);
        f.user("The provider reported a full window", 1000);
        const rebuilt = await f.pass(prepare);
        expect(instructionTexts(rebuilt)).toEqual(["Read the tool catalogue"]);
        expect(rebuilt.bytes).not.toContain("signed-with-number");
    } finally {
        await f.cleanup();
    }
});

test("an older host's omitted plugin instructions stay out of a signed prefix through restart until a rebuild", async () => {
    const f = await oc2ContextFixture(29881, {
        ...options,
        appVersion: "2.0.22",
        provider: "anthropic",
        model: "claude-opus-5-5",
    });
    const texts = ["[dropped]", "<system-reminder>Background task finished.</system-reminder>"];
    const ids = texts.map((_, index) => `${f.rows[0]!.id}_sysrow${index}`);
    const signedID = f.rows[1]!.id;
    const draftWithRows = (thinking: boolean) => (draft: SessionContext) => {
        setCtxReduceRegisteredGlobally(true);
        draft.tools.ctx_reduce = { description: "Reduce context", input: { type: "object" } };
        draft.messages.splice(
            draft.messages.findIndex((message) => message.id === f.rows[0]!.id) + 1,
            0,
            ...texts.map((text, index) => ({
                id: ids[index],
                role: "system",
                content: [{ type: "text", text }],
            })),
        );
        if (thinking)
            draft.messages
                .find((message) => message.id === signedID)!
                .content.unshift({
                    type: "reasoning",
                    text: "Thinking produced after the two instructions were omitted",
                    native: { anthropic: { signature: "signed-without-plugin-rows" } },
                });
    };
    // Magic Context 0.49.182 used the host ID as the conversation ID. Let the
    // tagger, sentinel code and last-good capture write their usual stored state.
    const adaptCurrent = payload.adaptPayload;
    const oldAdapter = spyOn(payload, "adaptPayload").mockImplementation((...args) => {
        const adapted = adaptCurrent(...args);
        for (const { info } of adapted.messages) {
            if (!info.hostSystemID || !ids.includes(info.hostSystemID)) continue;
            info.id = info.hostSystemID;
            delete info.hostSystemID;
        }
        return adapted;
    });
    try {
        // The reminder must be far enough back that the old heuristic would
        // omit it even if it had not already been marked as dropped.
        for (let turn = 0; turn < 12; turn += 1) {
            f.respond();
            f.user(`Continue with turn ${turn}`, 1000);
        }
        const original = await f.pass(draftWithRows(false));
        expect(instructionTexts(original)).toEqual([]);
        expect(original.logs.filter((line) => line.includes("v2 payload: left out"))).toEqual([
            expect.stringContaining("left out 2 emptied messages"),
        ]);
        expect([...getStrippedPlaceholderIds(f.db, f.session)].sort()).toEqual([...ids].sort());
        for (const id of ids)
            expect(getTagNumberByMessageId(f.db, f.session, `${id}:p0`)).not.toBeNull();
        const signed = await f.pass(draftWithRows(true));
        expect(instructionTexts(signed)).toEqual([]);
        expect(signed.bytes).toContain("signed-without-plugin-rows");
        await drainLastGoodSaves();
        expect(durableLastGoodDigest(f)).toBe(capturedLastGoodDigest(f));

        oldAdapter.mockRestore();
        await f.restart();
        const ordinary = await f.pass(draftWithRows(true));
        expect(ordinary.bytes).toBe(signed.bytes);
        expect(readReplayEnvelope(f.db, f.session).servedShapeRepair).toBeUndefined();
        await f.restart();
        expect((await f.pass(draftWithRows(true))).bytes).toBe(signed.bytes);
        expect(readReplayEnvelope(f.db, f.session).servedShapeRepair).toBeUndefined();

        f.setSystem("The active project instructions changed independently of the plugin update.");
        const rebuilt = await f.pass(draftWithRows(true));
        expect(instructionTexts(rebuilt)).toEqual(texts);
        expect(rebuilt.bytes).not.toContain("signed-without-plugin-rows");
        expect(Object.keys(readReplayEnvelope(f.db, f.session).servedShapeRepair ?? {})).toEqual(
            ids.map((id) => `${HOST_SYSTEM_REPAIR}${id}`),
        );
        await f.restart();
        expect((await f.pass(draftWithRows(true))).bytes).toBe(rebuilt.bytes);
    } finally {
        oldAdapter.mockRestore();
        await f.cleanup();
    }
}, 60000);

test("a retired catalog remains omitted byte-for-byte on a busy request replay", async () => {
    const f = await oc2ContextFixture(29879, options);
    const busy = installBusyAdmission();
    try {
        f.compartment(4);
        await f.pass();
        f.instruction(combined("RETIRED_WIRE_CATALOG"), both);
        f.instruction(combined("CURRENT_WIRE_CATALOG"), both);
        f.respond(1, 900000);
        const retired = await f.pass();
        expect(instructionTexts(retired)).toEqual([combined("CURRENT_WIRE_CATALOG")]);
        busy.state.busyNext = true;
        const replay = await f.pass();
        expect(replay.logs.some((line) => line.endsWith("lkg_replay_served"))).toBe(true);
        expect(replay.bytes).toBe(retired.bytes);
    } finally {
        busy.restore();
        await f.cleanup();
    }
}, 60000);

test("force-band rebuild reclaims sixty combined catalogs by native row identity and replays after restart", async () => {
    const f = await oc2ContextFixture(20879, options);
    const pass = () =>
        f.pass((draft) => {
            draft.model.limit = { context: 302000 };
        });
    try {
        await pass();
        const texts = Array.from({ length: 60 }, (_, i) =>
            combined(`CATALOG_${i} ${"tool description ".repeat(770)}`),
        );
        for (const text of texts) f.instruction(text, both);
        const held = await pass();
        expect(instructionTexts(held)).toEqual(texts);
        const unchanged = await pass();
        expect(unchanged.bytes).toBe(held.bytes);
        const docBefore = f.db
            .prepare("SELECT trailing_blank_decisions AS doc FROM session_meta WHERE session_id=?")
            .get(f.session);
        f.respond(1, 260000);
        const rebuilt = await pass();
        expect(instructionTexts(rebuilt)).toEqual([texts.at(-1)]);
        const reclaimed = texts
            .slice(0, -1)
            .reduce((sum, text) => sum + JSON.stringify(text).length, 0);
        expect(held.bytes.length - rebuilt.bytes.length).toBeGreaterThan(reclaimed - 1000);
        console.log(
            "REPORTER_CATALOG_RECLAIM",
            JSON.stringify({
                contextLimit: 302000,
                providerInputTokens: 260000,
                rowsBefore: texts.length,
                rowsAfter: instructionTexts(rebuilt).length,
                instructionTokens: estimateTokens(texts.join("")),
                expectedReclaimedBytes: reclaimed,
                requestBytesRemoved: held.bytes.length - rebuilt.bytes.length,
            }),
        );
        expect(retiredLiveInstructionIDs(f.db, f.session).size).toBe(59);
        expect(
            f.db
                .prepare(
                    "SELECT trailing_blank_decisions AS doc FROM session_meta WHERE session_id=?",
                )
                .get(f.session),
        ).not.toEqual(docBefore);
        const saved = f.db
            .prepare("SELECT trailing_blank_decisions AS doc FROM session_meta WHERE session_id=?")
            .get(f.session);
        await f.restart();
        expect((await pass()).bytes).toBe(rebuilt.bytes);
        expect(
            f.db
                .prepare(
                    "SELECT trailing_blank_decisions AS doc FROM session_meta WHERE session_id=?",
                )
                .get(f.session),
        ).toEqual(saved);
    } finally {
        await f.cleanup();
    }
}, 60000);

test("automatic checkpoint adoption preserves the first wire request and bounds the live retirement namespace", async () => {
    const firstRequests: string[] = [];
    for (const adopt of [false, true]) {
        const f = await oc2ContextFixture(27879, options);
        let restoreSuppression: (() => void) | undefined;
        try {
            f.compartment(4);
            await f.pass();
            f.instruction(combined("AUTO_OLD"), both);
            const oldID = f.rows.at(-1)!.id;
            f.instruction(combined("AUTO_NEW"), both);
            f.respond(1, 900000);
            const before = await f.pass();
            expect(instructionTexts(before)).not.toContain(combined("AUTO_OLD"));
            if (!adopt) {
                const suppress = spyOn(
                    instructionSupersession,
                    "retiredLiveInstructionIDs",
                ).mockReturnValue(new Set());
                restoreSuppression = () => {
                    suppress.mockRestore();
                };
            }
            await f.nativeFold(3, 0, "");
            restoreSuppression?.();
            restoreSuppression = undefined;
            firstRequests.push((await f.pass()).bytes);
            expect(retiredLiveInstructionIDs(f.db, f.session).has(oldID)).toBe(true);
            if (adopt) {
                f.instruction(combined("AUTO_NEXT_OLD"), both);
                const nextID = f.rows.at(-1)!.id;
                f.instruction(combined("AUTO_NEXT_NEW"), both);
                f.respond(1, 900000);
                await f.pass();
                expect(retiredLiveInstructionIDs(f.db, f.session).has(oldID)).toBe(false);
                expect(retiredLiveInstructionIDs(f.db, f.session).has(nextID)).toBe(true);
                await f.restart();
                expect(instructionTexts(await f.pass())).not.toContain(combined("AUTO_OLD"));
            }
        } finally {
            restoreSuppression?.();
            await f.cleanup();
        }
    }
    expect(firstRequests[1]).toBe(firstRequests[0]);
}, 60000);

test("a checkpoint cannot adopt a live retirement for a row still present in its wire input", async () => {
    const f = await oc2ContextFixture(28879, options);
    const original = NativeFoldReplay.prototype.supply;
    const supply = spyOn(NativeFoldReplay.prototype, "supply").mockImplementation(function (
        this: NativeFoldReplay,
        args,
    ) {
        args.draft.messages.push({
            role: "system",
            content: [{ type: "text", text: combined("STILL_PRESENT") }],
        });
        return original.call(this, args);
    });
    try {
        f.compartment(4);
        await f.pass();
        f.instruction(combined("STILL_PRESENT"), both);
        const oldID = f.rows.at(-1)!.id;
        f.instruction(combined("ACTUAL_NEWEST"), both);
        f.respond(1, 900000);
        await f.pass();
        await f.nativeFold(3, 0, "");
        supply.mockRestore();
        await f.pass();
        f.instruction(combined("GUARD_NEXT_OLD"), both);
        f.instruction(combined("GUARD_NEXT_NEW"), both);
        f.respond(1, 900000);
        await f.pass();
        expect(retiredLiveInstructionIDs(f.db, f.session).has(oldID)).toBe(true);
    } finally {
        supply.mockRestore();
        await f.cleanup();
    }
}, 60000);

test("incremental Code Mode and MCP deltas preserve their bases while independent fully restated rows retire", async () => {
    const f = await oc2ContextFixture(21879, options);
    try {
        await f.pass();
        const old = combined("SUPERSEDED");
        const base = combined("DELTA_BASE");
        const incremental = addCodeModeEntries(["INCREMENTAL_TOOL"]);
        for (const text of [old, base]) f.instruction(text, both);
        f.instruction(incremental, code);
        f.instruction(delta, mcp);
        f.respond(1, 900000);
        expect(instructionTexts(await f.pass())).toEqual([base, incremental, delta]);
    } finally {
        await f.cleanup();
    }
}, 60000);

test("a combined catalog with an MCP delta stays until a newer catalog and a newer MCP list or mention of its server restate it", async () => {
    const f = await oc2ContextFixture(22879, options);
    try {
        await f.pass();
        const base = combined("GUIDANCE_BASE");
        const mixed = `${replaceCodeModeCatalog(["MIXED"])}\n\n${delta}`;
        const latestCode = replaceCodeModeCatalog(["LATEST_CODE"]);
        f.instruction(base, both);
        f.instruction(mixed, both);
        f.instruction(latestCode, code);
        f.respond(1, 900000);
        expect(instructionTexts(await f.pass())).toEqual([base, mixed, latestCode]);
        f.instruction(fullGuidance("LATEST_GUIDANCE"), mcp);
        f.respond(1, 900000);
        expect(instructionTexts(await f.pass())).toEqual([
            latestCode,
            fullGuidance("LATEST_GUIDANCE"),
        ]);
    } finally {
        await f.cleanup();
    }
}, 60000);

test("unknown sources, unrecognized text and unresolved native identities survive a permitted pass", async () => {
    const f = await oc2ContextFixture(23879, options);
    try {
        await f.pass();
        const old = combined("OLD_KNOWN");
        const unknown = combined("UNKNOWN_SOURCE");
        const unrecognized = "Unrecognized Code Mode instruction rendering";
        const newest = combined("NEWEST_KNOWN");
        f.instruction(old, both);
        f.instruction(unknown, {
            instructionSources: [...both.instructionSources, "plugin/policy"],
        });
        f.instruction(unrecognized, code);
        f.instruction(newest, both);
        f.respond(1, 900000);
        const result = await f.pass((draft) => {
            draft.messages.push({
                role: "system",
                content: [{ type: "text", text: combined("UNRESOLVED") }],
            });
        });
        expect(instructionTexts(result)).toEqual([
            unknown,
            unrecognized,
            newest,
            combined("UNRESOLVED"),
        ]);
    } finally {
        await f.cleanup();
    }
}, 60000);

test("a mid-conversation catalog retirement strips a kept later signed block on a prefix-bound model", async () => {
    const f = await oc2ContextFixture(24879, {
        ...options,
        provider: "anthropic",
        model: "claude-opus-5-5",
    });
    try {
        await f.pass();
        f.instruction(combined("BEFORE_THINKING"), both);
        f.respond();
        const signedID = f.rows.at(-1)!.id;
        const addThinking = (draft: Parameters<NonNullable<Parameters<typeof f.pass>[0]>>[0]) => {
            draft.messages
                .find((message) => message.id === signedID)!
                .content.unshift({
                    type: "reasoning",
                    text: "KEEP_SIGNED_REASONING",
                    native: { anthropic: { signature: "signed-block" } },
                });
        };
        const before = await f.pass(addThinking);
        expect(before.bytes).toContain("KEEP_SIGNED_REASONING");
        f.instruction(combined("AFTER_THINKING"), both);
        f.user("Continue after the completed signed turn.", 1000);
        f.respond(1, 900000);
        const after = await f.pass(addThinking);
        expect(instructionTexts(after)).toEqual([combined("AFTER_THINKING")]);
        expect(after.bytes).not.toContain("KEEP_SIGNED_REASONING");
        expect((await f.pass(addThinking)).bytes).toBe(after.bytes);
    } finally {
        await f.cleanup();
    }
}, 60000);

test("manual fold retires a combined row after its boundary using the same per-source rule", async () => {
    const f = await oc2ContextFixture(25879, options);
    const prepare = spyOn(NativeFoldReplay.prototype, "prepareManualFold");
    try {
        f.compartment(4);
        await f.pass();
        f.instruction(combined("MANUAL_OLD"), both);
        const oldID = f.rows.at(-1)!.id;
        f.instruction(replaceCodeModeCatalog(["MANUAL_CODE"]), code);
        f.instruction(guidance("MANUAL_GUIDANCE"), mcp);
        const held = await f.pass();
        expect(instructionTexts(held)).toContain(combined("MANUAL_OLD"));
        // Only a fold that serves another history head may retire a served row.
        f.compartment(8);
        await f.nativeFold(3, 0, "", "manual");
        const replay = await prepare.mock.results.at(-1)!.value;
        expect(replay.retiredInstructionIDs).toContain(oldID);
        expect(instructionTexts(await f.pass())).not.toContain(combined("MANUAL_OLD"));
    } finally {
        prepare.mockRestore();
        await f.cleanup();
    }
}, 60000);

test("folds preserve live retirements and prune covered ids only with the next new retirement", async () => {
    const f = await oc2ContextFixture(26879, options);
    try {
        f.compartment(4);
        await f.pass();
        f.instruction(combined("LIVE_OLD"), both);
        const oldID = f.rows.at(-1)!.id;
        f.instruction(combined("LIVE_NEW"), both);
        f.respond(1, 900000);
        await f.pass();
        expect(retiredLiveInstructionIDs(f.db, f.session).has(oldID)).toBe(true);
        await f.nativeFold(3, 0, "", "manual");
        const folded = await f.pass();
        expect(instructionTexts(folded)).not.toContain(combined("LIVE_OLD"));
        expect(retiredLiveInstructionIDs(f.db, f.session).has(oldID)).toBe(true);
        f.instruction(combined("POST_FOLD_OLD"), both);
        const postFoldID = f.rows.at(-1)!.id;
        f.instruction(combined("POST_FOLD_NEW"), both);
        f.respond(1, 900000);
        await f.pass();
        expect([...retiredLiveInstructionIDs(f.db, f.session)]).toContain(postFoldID);
        expect(retiredLiveInstructionIDs(f.db, f.session).has(oldID)).toBe(false);
        await f.restart();
        const restarted = await f.pass();
        expect(instructionTexts(restarted)).not.toContain(combined("LIVE_OLD"));
        expect(instructionTexts(restarted)).not.toContain(combined("POST_FOLD_OLD"));
    } finally {
        await f.cleanup();
    }
}, 60000);

// A pass that retires instruction rows saves that decision, together with the
// switch that serves covered rows, right before it captures its request, after
// every refusal site. A pass refused at a later site must leave neither saved:
// a later pass would otherwise replay the retirement as a decision already
// served, on rows the provider was last sent with the old request.
const decisionNamespaces = (f: Awaited<ReturnType<typeof oc2ContextFixture>>) => {
    const envelope = readReplayEnvelope(f.db, f.session);
    return JSON.stringify([
        envelope.instructionSupersession,
        envelope.coveredInstructionSupersession,
        envelope.hostInstructionRetention,
    ]);
};
/**
 * Fail every replay-document update that would change the stored instruction
 * decisions, and let every other update through, as a write that fails only
 * on the update carrying them would.
 */
const failDecisionWrites = () => {
    const original = replayDocument.updateReplayDocument;
    return spyOn(replayDocument, "updateReplayDocument").mockImplementation(
        (db, sessionId, mutate) => {
            const probe = structuredClone(
                readReplayEnvelope(db, sessionId),
            ) as replayDocument.ReplayDocument;
            const namespaces = (doc: replayDocument.ReplayDocument) =>
                JSON.stringify([
                    doc.instructionSupersession,
                    doc.coveredInstructionSupersession,
                    doc.hostInstructionRetention,
                ]);
            const stored = namespaces(probe);
            mutate(probe);
            if (namespaces(probe) !== stored) return false;
            return original(db, sessionId, mutate);
        },
    );
};
const refusalSites = {
    // The last-good untagged-message record cannot be written (transform.ts).
    "untagged-record": () => [
        spyOn(lkgRecoveryPrefix, "readPersistedLkgUntaggedInputIds").mockReturnValue([
            "untagged-row-no-longer-served",
        ]),
        spyOn(lkgRecoveryPrefix, "persistLkgUntaggedInputIds").mockReturnValue(false),
    ],
    // The replay-document update that would save the decisions fails.
    "decision-write": () => [failDecisionWrites()],
};
for (const [index, [site, fail]] of Object.entries(refusalSites).entries())
    test(`a pass refused at the ${site} site saves no instruction retirement and no covered-row switch`, async () => {
        const f = await oc2ContextFixture(30879 + index, options);
        try {
            f.compartment(4);
            await f.pass();
            f.instruction(combined("RETIRED_WIRE_CATALOG"), both);
            f.instruction(combined("CURRENT_WIRE_CATALOG"), both);
            f.respond(1, 900000);
            const before = decisionNamespaces(f);
            const spies = fail();
            let refused: Awaited<ReturnType<typeof f.attempt>>;
            try {
                refused = await f.attempt();
            } finally {
                for (const spy of spies) spy.mockRestore();
            }
            expect(
                refused.error !== undefined ||
                    refused.logs.some((line) => line.endsWith("lkg_replay_served")),
            ).toBe(true);
            expect(retiredLiveInstructionIDs(f.db, f.session).size).toBe(0);
            expect(decisionNamespaces(f)).toBe(before);
            // The next pass decides the retirement again and saves it itself.
            const next = await f.pass();
            expect(instructionTexts(next)).toEqual([combined("CURRENT_WIRE_CATALOG")]);
            expect(retiredLiveInstructionIDs(f.db, f.session).size).toBe(1);
        } finally {
            await f.cleanup();
        }
    }, 60000);

// The untagged-message record and the instruction decisions go into the same
// replay-document update, the last refusal site before the capture. A pass
// refused there leaves both as they were. Saved separately, the record could
// be rewritten before the decisions failed, and the wrapper's replay, which
// adds its own untagged messages to the saved record, would then lose
// messages the replayed request still serves untagged.
test("a pass refused at its last-good record update leaves the untagged-message record as it was", async () => {
    const f = await oc2ContextFixture(30889, options);
    try {
        f.compartment(4);
        await f.pass();
        f.instruction(combined("RETIRED_WIRE_CATALOG"), both);
        f.instruction(combined("CURRENT_WIRE_CATALOG"), both);
        f.respond(1, 900000);
        // A record this pass no longer serves untagged, so the pass rewrites it.
        expect(
            lkgRecoveryPrefix.persistLkgUntaggedInputIds(f.db, f.session, [
                "untagged-row-no-longer-served",
            ]),
        ).toBe(true);
        const before = decisionNamespaces(f);
        const spy = failDecisionWrites();
        let refused: Awaited<ReturnType<typeof f.attempt>>;
        try {
            refused = await f.attempt();
        } finally {
            spy.mockRestore();
        }
        expect(
            refused.error !== undefined ||
                refused.logs.some((line) => line.endsWith("lkg_replay_served")),
        ).toBe(true);
        expect(decisionNamespaces(f)).toBe(before);
        // The wrapper's replay adds what it serves untagged to the saved record;
        // the refused pass must not have removed what the record held.
        expect(readReplayEnvelope(f.db, f.session).lkgUntaggedInputIds).toContain(
            "untagged-row-no-longer-served",
        );
    } finally {
        await f.cleanup();
    }
}, 60000);
