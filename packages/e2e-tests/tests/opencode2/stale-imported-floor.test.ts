import { expect } from "bun:test";
import { rmSync } from "node:fs";
import { createOpencodeClient } from "@opencode-ai/sdk";
import { hostTest } from "../../src/host-test";
import { buildMockHistorianPayload } from "../../src/mock-historian";
import { MockProvider } from "../../src/mock-provider/server";
import {
    conversionFixture, SHARED_MOCK_MODEL_ID, SHARED_MOCK_PROVIDER_ID, spawnOpencode1,
} from "../../src/opencode2-runner/conversion-lane";
import { spawnOpencode2, waitForPluginActive } from "../../src/opencode2-runner/spawn";
import { providerSystemText } from "../../src/provider-system-text";
import {
    assertStoreIsolation, clientFor, expectExactlyOnce, expectRestoredHistory, expectUnchangedPrefix, HISTORIAN_SYSTEM,
    IMPORTED_SUMMARY, log, probe, readRows, recomp, revert, seedLegacyPartialRebuild, type Session, state, summaries, waitFor,
} from "./stale-floor-fixture";

const CONTEXT_LIMIT = 64_000;
const PARTIAL_REBUILD_END = 20;
// Let the historian see at least twenty rows alongside its fixed prompt.
// The mock chooses the staged boundary, not the request's chunk budget.
const PARTIAL_REBUILD_CONTEXT_LIMIT = 80_000;
const OUTPUT_LIMIT = 1_024;
const magicContextConfig = {
    execute_threshold_percentage: 40,
    history_budget_percentage: 0.15,
    memory: { enabled: false },
    dreamer: { disable: true },
};
const words = ["boundary", "historian", "compartment", "schedule", "pressure", "tokens", "window", "publish", "transform", "session", "marker", "budget", "eligible", "protected", "ordinal", "snapshot", "replay", "decision", "threshold"];

function ballast(tokens: number): string {
    const parts: string[] = [];
    for (let index = 0, size = 0; size < tokens * 4; index++) {
        const word = words[index % words.length]!;
        parts.push(index % 17 === 0 ? `${word}.` : word);
        size += word.length + 1;
    }
    return parts.join(" ");
}

function historianRange(body: Record<string, unknown>): { start: number; end: number } | undefined {
    const texts: string[] = [];
    function visit(value: unknown): void {
        if (typeof value === "string") texts.push(value);
        else if (value && typeof value === "object") for (const child of Object.values(value)) visit(child);
    }
    visit(body);
    for (const text of texts) {
        const match = text.match(/Messages (\d+)-(\d+):/);
        if (match) return { start: Number(match[1]), end: Number(match[2]) };
    }
    // OpenCode 1's ordinary historian prompt lists the ordinals directly.
    const ordinals = texts.filter(text => text.includes("<new_messages>"))
        .flatMap(text => [...text.matchAll(/\[(\d+)\]/g)].map(match => Number(match[1])));
    if (ordinals.length) return { start: Math.min(...ordinals), end: Math.max(...ordinals) };
}

async function withConvertedSession(label: string, turns: number, scenario: (s: Session, seedPartial: () => Promise<void>) => Promise<void>, convertedContextLimit = CONTEXT_LIMIT): Promise<void> {
    const fixture = conversionFixture(label);
    const mock = new MockProvider();
    const provider = await mock.start();
    let partial = false;
    let usage = 1_000;
    let reply = 0;
    mock.addMatcher((body) => {
        if (!providerSystemText(body).includes(HISTORIAN_SYSTEM))
            return { text: `ASSISTANT-WIRE-${String(++reply).padStart(5, "0")}#`, usage: { input_tokens: usage, output_tokens: 20 } };
        const range = historianRange(body);
        if (!range) return { text: "<output><compartments></compartments><facts></facts><unprocessed_from>1</unprocessed_from></output>", usage: { input_tokens: 500, output_tokens: 50 } };
        if (partial) {
            if (range.start !== 1 || range.end < PARTIAL_REBUILD_END)
                return { text: "No summary could be built.", usage: { input_tokens: 100, output_tokens: 10 } };
            range.end = PARTIAL_REBUILD_END;
        }
        return {
            text: buildMockHistorianPayload({ ...range, title: `History ${range.start}-${range.end}`, body: `Turns ${range.start} to ${range.end} recorded durable history.` }),
            usage: { input_tokens: 500, output_tokens: 200 },
        };
    });
    try {
        const old = await spawnOpencode1({ fixture, mock, mockBaseURL: provider.baseURL, magicContextConfig, modelContextLimit: CONTEXT_LIMIT, modelOutputLimit: OUTPUT_LIMIT });
        let sessionId: string;
        try {
            const client = createOpencodeClient({ baseUrl: old.url, fetch: old.fetch });
            const created = await client.session.create({ query: { directory: fixture.cwd } });
            if (!created.data?.id) throw new Error(`OpenCode 1 session create failed: ${JSON.stringify(created.error)}`);
            sessionId = created.data.id;
            const prompt = async (text: string) => {
                const result = await client.session.prompt({ path: { id: sessionId }, body: { model: { providerID: SHARED_MOCK_PROVIDER_ID, modelID: SHARED_MOCK_MODEL_ID }, parts: [{ type: "text", text }] } });
                if (!result.data || result.data.info.error) throw new Error(`OpenCode 1 prompt failed: ${JSON.stringify(result.error ?? result.data?.info.error)}`);
            };
            for (let index = 1; index <= turns; index++) await prompt(`Turn ${index}: durable signal. ${ballast(3_000)}`);
            const marker = () => readRows<{ boundaryId: string }>(fixture.openCodeDbPath,
                `SELECT json_extract(data, '$.parentID') AS boundaryId FROM message
                WHERE session_id = ? AND json_extract(data, '$.summary') = 1
                AND json_extract(data, '$.providerID') = 'magic-context' ORDER BY time_created DESC LIMIT 1`, sessionId)[0];
            const ready = () => {
                const stored = summaries(fixture.contextDbPath, sessionId);
                return stored.length >= 2 && !!marker() && (stored.at(-1)?.endMessage ?? 0) >= 2 * turns - 4;
            };
            usage = 54_000;
            for (let round = 0; round < 30; round++) {
                await prompt(`Turn P${round}: pressure round. ${ballast(400)}`);
                const deadline = Date.now() + 4_000;
                while (Date.now() < deadline && !ready()) await Bun.sleep(200);
                if (ready()) break;
            }
            expect(ready()).toBe(true);
            usage = 1_000;
            for (let index = turns + 1; index <= turns + 3; index++) await prompt(`Turn ${index}: after the marker. ${ballast(600)}`);
        } finally {
            // Stopping the OpenCode 1 host also runs its launcher's own checks on the
            // paths it had open and on its private database file.
            await old.stop();
        }
        const logPath = fixture.logPath("v2");
        fixture.env.MAGIC_CONTEXT_LOG_PATH = logPath;
        const boot = () => spawnOpencode2({ existingIsolation: fixture, existingMock: { mock, baseURL: provider.baseURL }, magicContextConfig, modelContextLimit: convertedContextLimit, modelOutputLimit: OUTPUT_LIMIT, compactionAuto: false });
        let host = await boot();
        try {
            const client = clientFor(host);
            const s = { host, client, sessionId, logPath };
            await waitForPluginActive(client, fixture.cwd);
            assertStoreIsolation(host);
            expect(state(s).cut?.data.summary).toBe(IMPORTED_SUMMARY);
            const first = await probe(s, `${label}-before-first`);
            const next = await probe(s, `${label}-before-next`);
            expectExactlyOnce(first);
            expectExactlyOnce(next);
            expectUnchangedPrefix(first, next);
            await scenario(s, async () => {
                partial = true;
                try {
                    await seedLegacyPartialRebuild(s, async () => { host = await boot(); return host; }, PARTIAL_REBUILD_END);
                } finally { partial = false; }
            });
        } finally {
            await host.stopHost();
        }
    } finally {
        try {
            await mock.stop();
        } finally {
            if (process.env.MC_E2E_KEEP !== "1") rmSync(fixture.root, { recursive: true, force: true });
        }
    }
}

async function shrink(s: Session, seedPartial: () => Promise<void>, label: string) {
    await seedPartial();
    return [await probe(s, `${label}-partial-first`), await probe(s, `${label}-partial-next`)] as const;
}

hostTest("a partial rebuild of converted history keeps rows below the imported checkpoint visible", async () => {
    await withConvertedSession("imported-partial", 30, async (s, seedPartial) => {
        const [first, next] = await shrink(s, seedPartial, "imported");
        const after = state(s);
        expect(after.seq.get(after.summaries.at(-1)!.endId)!).toBeLessThan(after.cut!.seq);
        expectRestoredHistory(first);
        expectRestoredHistory(next);
        expectUnchangedPrefix(first, next);
    }, PARTIAL_REBUILD_CONTEXT_LIMIT);
}, 600_000);

async function rebuildAndRevert(s: Session, label: string, keepsSummary: boolean): Promise<void> {
    await recomp(s);
    expectExactlyOnce(await probe(s, `${label}-complete`));
    const before = state(s);
    const cut = before.cut!;
    const target = before.conversation.find(row => row.type === "user" && row.seq > cut.seq);
    expect(target).toBeDefined();
    const logOffset = log(s).length;
    await revert(s, target!.id);
    const after = state(s);
    expect(after.cut?.id).toBe(cut.id);
    const surviving = before.summaries.filter(summary => after.seq.has(summary.endId));
    expect(surviving.length < before.summaries.length).toBe(true);
    expect(surviving.length > 0).toBe(keepsSummary);
    if (keepsSummary) expect(after.seq.get(surviving.at(-1)!.endId)!).toBeLessThan(cut.seq);
    const first = await probe(s, `${label}-revert-first`);
    const next = await probe(s, `${label}-revert-next`);
    if (!keepsSummary) {
        expect(first.heads).toEqual([]);
        expect(next.heads).toEqual([]);
    }
    expectRestoredHistory(first);
    expectRestoredHistory(next);
    expectUnchangedPrefix(first, next);
    const retired = before.summaries.filter(summary => !after.seq.has(summary.endId));
    const current = keepsSummary
        ? state(s)
        : await waitFor(() => state(s), value => value.summaries.length > 0, "summary of the surviving history");
    for (const summary of retired) {
        expect(first.heads).not.toContain(summary.title);
        expect(next.heads).not.toContain(summary.title);
        expect(current.seq.has(summary.endId)).toBe(false);
        expect(current.summaries.some(row => row.endId === summary.endId)).toBe(false);
    }
    if (keepsSummary) {
        expect(current.summaries.map(summary => summary.endId)).toEqual(surviving.map(summary => summary.endId));
    } else {
        expect(log(s).slice(logOffset)).toContain("compartment trigger: firing (reason=history_gap)");
        const retainedIds = new Set(after.conversation.map(row => row.id));
        for (const summary of current.summaries) {
            expect(retainedIds.has(summary.startId)).toBe(true);
            expect(retainedIds.has(summary.endId)).toBe(true);
        }
        // Publishing the summary is not permission to rewrite the cached head.
        const published = await probe(s, `${label}-revert-published`);
        expect(published.heads).toEqual([]);
        expectUnchangedPrefix(next, published);
    }
}

hostTest("a revert after a completed rebuild restores rows between the surviving summary and imported checkpoint", async () => {
    await withConvertedSession("imported-reanchor", 30, (s) => rebuildAndRevert(s, "imported-reanchor", true));
}, 600_000);

hostTest("a revert of all summary ends in converted history no longer serves the reverted summaries", async () => {
    await withConvertedSession("imported-retire-all", 10, (s) => rebuildAndRevert(s, "imported-retire-all", false));
}, 600_000);
