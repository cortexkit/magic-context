import { expect, test } from "bun:test";
import { join } from "node:path";
import { estimateTokens } from "../../../plugin/src/hooks/magic-context/read-session-formatting";
import { MockProvider } from "../../src/mock-provider/server";
import { isolation, spawnOpencode2, waitForOpenCode2HistorianIdle, waitForPluginActive } from "../../src/opencode2-runner/spawn";
import { openTestDb } from "../../src/test-db";
import { isolation, spawnOpencode2, waitForPluginActive } from "../../src/opencode2-runner/spawn";
import { sessionMetaFieldValueSql } from "../../src/session-meta-fields";
import {
    assertStoreIsolation, clientFor, expectRestoredHistory, expectUnchangedPrefix, probe,
    log, readRows, recomp, requestTokens, revert, seedLegacyPartialRebuild, seedUnprovedRevert,
    type Session, state, turn, waitFor,
} from "./stale-floor-fixture";

const WINDOW = 60_000;
const TURN_TEXT = "durable history ".repeat(2500);
const HISTORIAN_MODEL = { id: "historian-model", contextLimit: 200_000 };

async function compact(s: Session): Promise<void> {
    const previous = state(s).checkpoints.length;
    await s.client.session.compact({ sessionID: s.sessionId });
    await s.client.session.wait({ sessionID: s.sessionId }, { signal: AbortSignal.timeout(60_000) });
    await waitFor(() => state(s), current => current.checkpoints.length > previous && !!current.cut, "host checkpoint");
}

async function withSession(label: string, testScenario: (s: Session, controls: {
    seedPartial(): Promise<void>;
    seedOldRevert(cutoff: number): Promise<void>;
    enforceWindow(): void;
}) => Promise<void>, earlyCut = false, turnText = TURN_TEXT): Promise<void> {
    const fixture = isolation();
    const logPath = join(fixture.root, `${label}.log`);
    fixture.env.MAGIC_CONTEXT_LOG_PATH = logPath;
    const mock = new MockProvider();
    const provider = await mock.start();
    const boot = () => spawnOpencode2({
        existingIsolation: fixture,
        existingMock: { mock, baseURL: provider.baseURL },
        magicContextPlugin: process.env.MC_RELEASE_PLUGIN,
        modelContextLimit: WINDOW,
        modelOutputLimit: 1_024,
        compactionAuto: false,
        magicContextConfig: { memory: { enabled: false }, dreamer: { disable: true }, historian: { two_pass: false } },
        historianModel: HISTORIAN_MODEL,
    });
    let host: Awaited<ReturnType<typeof boot>> | undefined;
    try {
        host = await boot();
        let partial = false;
        let enforce = false;
        let ordinary = 0;
        host.mock.addMatcher((body) => {
            if (body.model === HISTORIAN_MODEL.id) {
                const range = JSON.stringify(body).match(/Messages (\d+)-(\d+):/);
                if (!range || (partial && range[1] !== "1"))
                    return { text: "No summary could be built.", usage: { input_tokens: 100, output_tokens: 10 } };
                return {
                    text: `<compartment start="${range[1]}" end="${range[2]}" title="History ${range[1]}-${range[2]}"><p1>Turns ${range[1]} to ${range[2]} recorded durable history.</p1></compartment>`,
                    usage: { input_tokens: 100, output_tokens: 40 },
                };
            }
            // Build the fixture with controlled usage, then enforce the actual
            // wire size when testing the production pressure path.
            const size = enforce ? requestTokens(body) : 100;
            if (enforce && size > WINDOW)
                return { error: { status: 400, type: "invalid_request_error", message: `prompt is too long: ${size} tokens > ${WINDOW} maximum` } };
            return { text: `ASSISTANT-WIRE-${String(++ordinary).padStart(5, "0")}#`, usage: { input_tokens: size, output_tokens: 10 } };
        });
        const client = clientFor(host);
        const session = await client.session.create({ title: label, location: { directory: host.cwd }, model: { providerID: "openai", id: "mock-model" } });
        await waitForPluginActive(client, host.cwd);
        const s = { host, client, sessionId: session.id, logPath };
        assertStoreIsolation(host);
        for (let index = 0; index < 24; index++) {
            await turn(s, `Turn ${index}: ${turnText}`);
            if (index === 0 && earlyCut) await compact(s);
            if (index === 11 || index === 23) {
                const count = state(s).summaries.length;
                await client.session.command({ sessionID: session.id, name: "ctx-wrapup", text: "2" });
                await waitFor(() => state(s).summaries.length, size => size > count, "wrapup publication");
                await waitForOpenCode2HistorianIdle(host, session.id);
            }
        }
        await client.session.command({ sessionID: session.id, name: "ctx-flush", text: "" });
        await turn(s, "Turn 24: settle the baseline");
        await compact(s);
        await turn(s, "Turn 25: after the host compaction");
        await waitForOpenCode2HistorianIdle(host, session.id);
        await client.session.command({ sessionID: session.id, name: "ctx-flush", text: "" });
        await turn(s, "Turn 26: settle the baseline after the compaction");
        const restart = async () => { host = await boot(); return host; };
        await testScenario(s, {
            async seedPartial() {
                partial = true;
                try {
                    await seedLegacyPartialRebuild(s, restart, 18);
                } finally { partial = false; }
            },
            seedOldRevert(cutoff) { return seedUnprovedRevert(s, cutoff, restart); },
            enforceWindow() { enforce = true; },
        });
    } finally {
        try { await host?.stopHost(); } finally { await mock.stop(); }
    }
}

test("a partial rebuild after manual compact keeps the unreached rows visible", async () => {
    await withSession("native-partial", async (s, controls) => {
        const before = state(s);
        await controls.seedPartial();
        const after = state(s);
        expect(after.cut?.id).toBe(before.cut?.id);
        expect(after.summaries.at(-1)!.endMessage).toBeLessThan(before.summaries.at(-1)!.endMessage);
        const first = await probe(s, "native-partial-first");
        const next = await probe(s, "native-partial-next");
        expectRestoredHistory(first);
        expectRestoredHistory(next);
        expectUnchangedPrefix(first, next);
    });
}, 600_000);

test("a committed revert after the early checkpoint restores the surviving rows when no summary end survives", async () => {
    await withSession("native-revert", async (s) => {
        const before = state(s);
        expect(before.checkpoints).toHaveLength(2);
        const early = before.checkpoints[0]!;
        const firstEnd = before.seq.get(before.summaries[0]!.endId)!;
        const target = before.conversation.find(row => row.type === "user" && row.seq > early.seq && row.seq <= firstEnd);
        expect(target).toBeDefined();
        await revert(s, target!.id);
        const after = state(s);
        expect(after.cut?.id).toBe(early.id);
        expect(before.summaries.every(summary => !after.seq.has(summary.endId))).toBe(true);
        const first = await probe(s, "native-revert-first");
        const next = await probe(s, "native-revert-next");
        expectRestoredHistory(first);
        expectRestoredHistory(next);
        expect(first.heads).toEqual([]);
        expect(next.heads).toEqual([]);
        expect(state(s).summaries).toEqual([]);
        expectUnchangedPrefix(first, next);
    }, true);
}, 600_000);

test("pressure after a partial rebuild leaves an unreached range larger than the window", async () => {
    await withSession("native-pressure", async (s, controls) => {
        const before = state(s);
        await controls.seedPartial();
        const after = state(s);
        const first = after.seq.get(after.summaries.at(-1)!.endId)!;
        const last = before.seq.get(before.summaries.at(-1)!.endId)!;
        const unreached = after.conversation.filter(row => row.seq > first && row.seq <= last && row.type === "user");
        // Count only the long user-turn text, not system text, tools, replies or
        // tags, so the figure is a lower bound.
        const gapTokens = estimateTokens(TURN_TEXT) * unreached.length;
        console.log(`over-window gap: ${unreached.length} long user rows, at least ${gapTokens} estimated tokens (window ${WINDOW})`);
        expect(gapTokens).toBeGreaterThan(WINDOW);
        controls.enforceWindow();
        for (let index = 0; index < 8; index++) {
            const result = await probe(s, `native-pressure-${index}`);
            const newest = state(s).summaries.at(-1)?.endMessage;
            console.log(`over-window turn ${index}: sent=${result.sent}, newest summary end=${newest}`);
        }
    });
}, 600_000);

for (const padded of [true, false]) {
test(padded
    ? "a committed revert promptly republishes the surviving gap below the normal trigger"
    : "a committed revert keeps its protected gap until ordinary conversation makes it eligible", async () => {
    await withSession(padded ? "native-revert-gap" : "native-revert-waiting-gap", async (s) => {
        const before = state(s);
        const ranges = before.summaries.slice(1).map((removed, index) => {
            const anchor = before.summaries[index]!;
            const first = before.seq.get(anchor.endId)!;
            const last = before.seq.get(removed.endId)!;
            const targets = before.conversation.filter(row => row.type === "user" && row.seq > first && row.seq <= last);
            const target = padded ? targets.at(-1) : targets[Math.min(4, targets.length - 1)];
            const gap = before.conversation.filter(row => row.seq > first && row.seq < (target?.seq ?? first));
            return { anchor, removed, target, gap };
        }).sort((left, right) => right.gap.length - left.gap.length);
        expect(ranges[0]?.gap.length).toBeGreaterThanOrEqual(4);
        const { anchor, removed, target, gap } = ranges[0]!;
        const suffix = padded ? "" : "-waiting";
        const beforeRevert = await probe(s, `before-revert-gap${suffix}`);
        expect(beforeRevert.heads).toContain(removed.title);

        await revert(s, target!.id);
        const from = log(s).length;
        // Padding fills the protected tail in the immediate-admission case;
        // the other case deliberately reopens the gap with a normal prompt.
        const reopened = await probe(s, `reopened-revert-gap${suffix}`, padded ? ` ${"new work horizon ".repeat(7_000)}` : "");
        expectRestoredHistory(reopened);
        expect(reopened.heads).not.toContain(removed.title);
        expect(reopened.accounted.some(row => row.placeholders > 0 && gap.some(message => message.id === row.id))).toBe(true);
        if (!padded) {
            expect(log(s).slice(from)).not.toContain("compartment trigger: firing");
            const readMark = () => readRows<{id: string | null; checkedAt: number | null}>(
                join(s.host.env.MAGIC_CONTEXT_STORAGE_DIR!, "context.db"), `SELECT
                json_extract(deferred_execute_state, '$.historyGapRecovery.id') AS id,
                json_extract(deferred_execute_state, '$.historyGapRecovery.checkedAt') AS checkedAt
                FROM session_meta WHERE session_id = ?`, s.sessionId)[0];
            const mark = readMark();
            expect(mark?.id).toEqual(expect.any(String));
            expect(mark?.checkedAt).toEqual(expect.any(Number));
            const setCheckedAt = (checkedAt: number) => {
                const db = openTestDb(join(s.host.env.MAGIC_CONTEXT_STORAGE_DIR!, "context.db"));
                try {
                    db.exec("PRAGMA busy_timeout = 5000");
                    expect(db.query(`UPDATE session_meta SET deferred_execute_state = json_set(
                        deferred_execute_state, '$.historyGapRecovery.checkedAt', ?)
                        WHERE session_id = ? AND json_extract(deferred_execute_state, '$.historyGapRecovery.id') = ?`)
                        .run(checkedAt, s.sessionId, mark!.id).changes).toBe(1);
                } finally { db.close(true); }
            };
            for (let index = 0; index < 14; index++) {
                // Keep the check fresh while ordinary turns are added.
                setCheckedAt(Date.now());
                await turn(s, `Turn P${index}: ${"ordinary follow-up work ".repeat(260)}`);
            }
            expect(log(s).slice(from)).not.toContain("compartment trigger: firing");
            expect(readMark()?.id).toBe(mark!.id);
            // Age only the saved check past the retry interval, leaving the gap
            // and the history grown by the ordinary turns intact.
            setCheckedAt(Date.now() - 61_000);
            await probe(s, "grown-revert-gap-waiting");
        }
        expect(log(s).slice(from)).toContain("compartment trigger: firing (reason=history_gap)");
        const publish = await waitFor(() => state(s), current => current.summaries.some(row => row.startMessage === anchor.endMessage + 1 && current.seq.get(row.endId)! >= gap.at(-1)!.seq), "republication of the uncovered gap");
        const republished = publish.summaries.find(row => row.startMessage === anchor.endMessage + 1)!;
        await s.client.session.command({ sessionID: s.sessionId, name: "ctx-flush", text: "" });
        const refreshed = await probe(s, `published-revert-gap${suffix}`);
        expectRestoredHistory(refreshed);
        expect(refreshed.heads).toContain(republished.title);
        assertStoreIsolation(s.host);
    }, true, "durable history ".repeat(420));
}, 600_000);
}

test("a complete rebuild recovers a session refused before the update", async () => {
    await withSession("native-old-revert", async (s, controls) => {
        const before = state(s);
        expect(before.checkpoints).toHaveLength(2);
        const early = before.checkpoints[0]!;
        const firstEnd = before.seq.get(before.summaries[0]!.endId)!;
        const target = before.conversation.find(row => row.type === "user" && row.seq > early.seq && row.seq <= firstEnd);
        expect(target).toBeDefined();
        await controls.seedOldRevert(target!.seq);
        const seeded = state(s);
        expect(seeded.cut?.id).toBe(early.id);
        expect(seeded.summaries).toEqual(before.summaries);
        expect(seeded.summaries.every(summary => !seeded.seq.has(summary.endId))).toBe(true);
        const cached = readRows(join(s.host.env.MAGIC_CONTEXT_STORAGE_DIR!, "context.db"), `
            SELECT ${sessionMetaFieldValueSql("cached_m0_bytes")} IS NOT NULL AS present, cached_m0_last_baseline_end_message_id AS endId
            FROM session_meta WHERE session_id = ?
        `, s.sessionId);
        expect(cached).toEqual([{ present: 1, endId: before.summaries.at(-1)!.endId }]);
        const offset = log(s).length;
        const refused = await probe(s, "native-old-revert-refused");
        expect(refused.sent).toBe(0);
        expect(log(s).slice(offset)).toMatch(/MC-S06.*Host checkpoint replay boundary is unavailable/);

        expect(await recomp(s)).toContain("Magic Recomp — Complete");
        expect(state(s).summaries.length).toBeGreaterThan(0);
        expectRestoredHistory(await probe(s, "native-old-revert-recovered"));
    }, true);
}, 600_000);
