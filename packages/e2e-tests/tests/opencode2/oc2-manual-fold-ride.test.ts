import { expect, test } from "bun:test";
import { spawnSync } from "node:child_process";
import { writeFileSync } from "node:fs";
import { join } from "node:path";
import { OpenCode } from "@opencode/client";
import { queuePendingOp } from "../../../plugin/src/features/magic-context/storage-ops";
import { Database } from "../../../plugin/src/shared/sqlite";
import { CHECKPOINT_NOTE } from "../../../plugin/src/v2/fold/summary";
import { rawMessages } from "../../../plugin/src/v2/hooks/store";
import { V2StoreReader } from "../../../plugin/src/v2/store-reader";
import { CLI, isolation, readPluginLog, spawnOpencode2, waitForPluginActive } from "../../src/opencode2-runner/spawn";

// A manual /compact on a session with published history. The compaction hook
// answers with a fixed note for the host to store and commits a new history
// head (the two synthetic messages, m[0] and m[1], that start every request),
// so the next request starts with different bytes and the provider's cached
// prefix is lost on that pass whatever else happens. Work queued for the next
// rebuild (here a drop such as the agent's ctx_reduce tool queues) must land on
// that request.
// Before the fix, real 2.0.22, 2.1.0, 2.2.5 and 2.2.6 hosts all logged
// `rewrite permission: allowed=false ride=none` there, so the drop waited for a
// second, avoidable rebuild.

const hostVersion = spawnSync(CLI, ["--version"], { env: isolation().env, encoding: "utf8" }).stdout.trim().replace(/^opencode\s+v?/, "");
const [major = 0, minor = 0, patch = 0] = hostVersion.split(".").map(Number);
// `experimental.part_rows` moves assistant content into `session_part` from 2.2.6.
const partRowsHost = major > 2 || (major === 2 && (minor > 2 || (minor === 2 && patch >= 6)));

async function manualFoldSession(partRows: boolean) {
    const fixture = isolation();
    fixture.env.MC_OC2_HOST_FOLD_ROWS = "999999";
    const options = {
        existingIsolation: fixture, compactionAuto: false, modelContextLimit: 100000, modelOutputLimit: 1024,
        ...(partRows ? { extraConfig: { experimental: { part_rows: true } } } : {}),
        magicContextConfig: { cache_ttl: "never", protected_tokens: 200, historian: { two_pass: false }, dreamer: { disable: true }, memory: { enabled: false } },
    };
    let host = await spawnOpencode2(options);
    const answer = () => {
        host.mock.setDefault({ text: "DETERMINISTIC_ANSWER", usage: { input_tokens: 100, output_tokens: 10 } });
        host.mock.addMatcher((body: unknown) => {
            const range = JSON.stringify(body).match(/Messages (\d+)-(\d+):/);
            if (!range) return null;
            return { text: `<compartment start="${range[1]}" end="${range[2]}" title="Retained history"><p1>HIST_SUMMARY preserves the earlier work.</p1></compartment>`, usage: { input_tokens: 100, output_tokens: 40 } };
        });
    };
    answer();
    const clientFor = () => OpenCode.make({ baseUrl: host.url, headers: { authorization: `Basic ${btoa(`opencode:${host.password}`)}` } });
    let client = clientFor();
    const context = () => {
        const db = new Database(join(fixture.env.MAGIC_CONTEXT_STORAGE_DIR!, "context.db"));
        db.exec("PRAGMA busy_timeout = 5000");
        return db;
    };
    const source = () => {
        const db = new Database(join(fixture.env.XDG_DATA_HOME!, "opencode", fixture.env.OPENCODE_DB!), { readonly: true });
        db.exec("PRAGMA busy_timeout = 5000");
        return db;
    };
    await waitForPluginActive(client, fixture.cwd);
    const session = await client.session.create({ location: { directory: fixture.cwd }, model: { providerID: "openai", id: "mock-model" } });
    const historian = (body: unknown) => /Messages (\d+)-(\d+):/.test(JSON.stringify(body));
    const turn = async (text: string) => {
        const start = host.mock.requests().length;
        await client.session.prompt({ sessionID: session.id, text });
        await client.session.wait({ sessionID: session.id }, { signal: AbortSignal.timeout(60000) });
        const request = host.mock.requests().slice(start).filter((candidate) => !historian(candidate.body)).at(-1);
        expect(request).toBeDefined();
        return (request!.body.input as unknown[]).map((item) => JSON.stringify(item).replace(/msg_resp_[0-9a-f]+_/g, "msg_resp_"));
    };
    for (let i = 0; i < 10; i++) await turn(`RAW_${i}: ${"durable history ".repeat(50)}`);
    // With part rows the historian reads no assistant content and publishes
    // nothing, so that session keeps raw history only.
    if (!partRows) {
        await client.session.command({ sessionID: session.id, name: "ctx-wrapup", text: "2" });
        const deadline = Date.now() + 60000;
        for (;;) {
            const db = context();
            try {
                const { n } = db.prepare("SELECT COUNT(*) AS n FROM compartments WHERE session_id=?").get(session.id) as { n: number };
                const { state } = db.prepare("SELECT wrapup_in_progress_state AS state FROM session_meta WHERE session_id=?").get(session.id) as { state: string | null };
                if (n > 0 && !state) break;
            } finally { db.close(); }
            if (Date.now() > deadline) throw new Error("the historian published no history");
            await Bun.sleep(100);
        }
        await client.session.command({ sessionID: session.id, name: "ctx-flush", text: "" });
        await turn("FLUSHED: continue");
    }
    for (let i = 0; i < 4; i++) await turn(`MID_${i}: ${"newer work ".repeat(200)}`);
    return {
        host: () => host, session, turn, context, source,
        async restart() {
            await host.stopHost();
            host = await spawnOpencode2(options);
            answer();
            client = clientFor();
            await waitForPluginActive(client, fixture.cwd);
        },
        async compact() {
            await client.session.compact({ sessionID: session.id });
            await client.session.wait({ sessionID: session.id }, { signal: AbortSignal.timeout(60000) });
        },
    };
}

test("the request after a manual compaction that rebuilt the history head carries the queued drop", async () => {
    const s = await manualFoldSession(false);
    try {
        await s.turn("BEFORE_FOLD: continue");
        const sourceDb = s.source();
        const mid0 = (sourceDb.prepare("SELECT id FROM session_message WHERE session_id=? AND type='user' AND json_extract(data,'$.text') LIKE 'MID_0:%'").get(s.session.id) as { id: string }).id;
        sourceDb.close();
        const db = s.context();
        const pending = () => (db.prepare("SELECT COUNT(*) AS n FROM pending_ops WHERE session_id=?").get(s.session.id) as { n: number }).n;
        try {
            const { tag } = db.prepare("SELECT tag_number AS tag FROM tags WHERE session_id=? AND message_id=?").get(s.session.id, `${mid0}:p0`) as { tag: number };
            queuePendingOp(db, s.session.id, tag, "drop");
            const held = await s.turn("HELD: continue");
            expect(held.join("\n")).toContain("MID_0:");
            expect(pending()).toBe(1);
            await s.compact();
            const after = await s.turn("AFTER_FOLD: continue");
            // Every row between the history coverage and the host's cut comes back
            // exactly once, without the host's checkpoint wrapper.
            const text = after.join("\n");
            for (const marker of ["RAW_9:", "FLUSHED:", "MID_1:", "MID_3:", "BEFORE_FOLD:", "HELD:"])
                expect(text.split(marker).length - 1).toBe(1);
            expect(text).not.toContain("conversation-checkpoint");
            expect(text).not.toContain("recent-context");
            // The host stored Magic Context's fixed note; the request never serves it.
            const sourceAfter = s.source();
            const compaction = sourceAfter.prepare("SELECT data FROM session_message WHERE session_id=? AND type='compaction' ORDER BY seq DESC LIMIT 1").get(s.session.id) as { data: string };
            sourceAfter.close();
            expect((JSON.parse(compaction.data) as { summary?: string }).summary).toBe(CHECKPOINT_NOTE);
            expect(text).not.toContain(JSON.stringify(CHECKPOINT_NOTE).slice(1, -1));
            // The head changed, so the provider cache was lost on this pass...
            // OpenCode 2.3+ sends its own developer header as the first input item, so
            // Magic Context's history head is the first user item, not the first item.
            const head = (input: string[]) => input.find((item) => JSON.parse(item).role === "user");
            expect(head(held)).toBeDefined();
            expect(head(after)).not.toBe(head(held));
            expect(head(after)).toContain("HIST_SUMMARY");
            // ...and the held drop must land with it.
            expect(text).not.toContain("MID_0:");
            expect(pending()).toBe(0);
            // One rebuild: the next request keeps that request as its prefix.
            const next = await s.turn("NEXT: continue");
            expect(next.slice(0, after.length)).toEqual(after);
        } finally { db.close(); }
    } finally { await s.host().stop(); }
}, 240000);

// The proof that the compaction replaced the history head is held in memory. A
// restart (an update of the plugin, for example) before the next prompt must not
// turn that prompt into a pass that changes the head without its rebuild.
test("a restart between a manual compaction and the next prompt keeps the rebuild the queued drop waits for", async () => {
    const s = await manualFoldSession(false);
    try {
        const sourceDb = s.source();
        const mid0 = (sourceDb.prepare("SELECT id FROM session_message WHERE session_id=? AND type='user' AND json_extract(data,'$.text') LIKE 'MID_0:%'").get(s.session.id) as { id: string }).id;
        sourceDb.close();
        const db = s.context();
        try {
            const { tag } = db.prepare("SELECT tag_number AS tag FROM tags WHERE session_id=? AND message_id=?").get(s.session.id, `${mid0}:p0`) as { tag: number };
            queuePendingOp(db, s.session.id, tag, "drop");
            const held = await s.turn("HELD: continue");
            expect(held.join("\n")).toContain("MID_0:");
            await s.compact();
            await s.restart();
            const after = await s.turn("AFTER_RESTART: continue");
            const head = (input: string[]) => input.find((item) => JSON.parse(item).role === "user");
            expect(head(after)).not.toBe(head(held));
            expect(after.join("\n")).not.toContain("MID_0:");
            const next = await s.turn("NEXT: continue");
            expect(next.slice(0, after.length)).toEqual(after);
        } finally { db.close(); }
    } finally { await s.host().stop(); }
}, 240000);

// A long turn: one prompt, then only tool steps. A summary can cover the prompt
// and its first steps, and the host can compact before the turn ends. What is
// left after the history head is then assistant rows alone.
test("an automatic compaction inside a turn whose prompt is summarized keeps the history head", async () => {
    const fixture = isolation();
    fixture.env.MC_OC2_HOST_FOLD_ROWS = "999999";
    const host = await spawnOpencode2({
        existingIsolation: fixture, modelContextLimit: 16_000, modelOutputLimit: 1024,
        magicContextConfig: { cache_ttl: "never", historian: { disable: true }, dreamer: { disable: true }, memory: { enabled: false } },
    });
    try {
        const file = join(host.cwd, "exists.txt");
        writeFileSync(file, "contents of the file\n");
        const client = OpenCode.make({ baseUrl: host.url, headers: { authorization: `Basic ${btoa(`opencode:${host.password}`)}` } });
        await waitForPluginActive(client, fixture.cwd);
        const session = await client.session.create({ title: "one long turn", location: { directory: fixture.cwd }, model: { providerID: "openai", id: "mock-model" } });
        const store = join(fixture.env.XDG_DATA_HOME!, "opencode", fixture.env.OPENCODE_DB!);
        const summarizePrompt = () => {
            const reader = new V2StoreReader(store);
            const mc = new Database(join(fixture.env.MAGIC_CONTEXT_STORAGE_DIR!, "context.db"));
            mc.exec("PRAGMA busy_timeout = 5000");
            try {
                const rows = reader.history(session.id);
                const types = new Map(rows.map((row) => [row.id, row.type]));
                const raw = rawMessages(rows);
                const end = raw.findIndex((message) => types.get(message.id) === "assistant");
                mc.prepare(
                    "INSERT INTO compartments (session_id, sequence, start_message, end_message, start_message_id, end_message_id, title, content, p1, created_at, harness) VALUES (?, 0, 1, ?, ?, ?, 'Prompt', 'PROMPT_SUMMARY', 'PROMPT_SUMMARY', ?, 'opencode2')",
                ).run(session.id, end + 1, raw[0]!.id, raw[end]!.id, Date.now());
                mc.prepare("UPDATE session_meta SET cached_m0_system_hash = 'stale' WHERE session_id = ?").run(session.id);
            } finally { mc.close(); reader.close(); }
        };
        const steps: string[][] = [];
        const LAST = 9;
        host.mock.addMatcher((body: unknown) => {
            const input = (body as { input?: unknown[] }).input?.map((item) => JSON.stringify(item));
            if (!input) return null;
            steps.push(input);
            const step = steps.length;
            if (step === 4) summarizePrompt();
            const usage = { input_tokens: step === 6 ? 15_000 : 100, output_tokens: 10 };
            if (step >= LAST) return { text: "finished", usage };
            return {
                openaiOutput: [{ type: "function_call", id: `fc_step_${step}`, call_id: `call_step_${step}`, name: "read", arguments: JSON.stringify({ path: file }) }],
                usage,
            };
        });
        await client.session.prompt({ sessionID: session.id, text: "ONLY_PROMPT: read the file until it changes" });
        await client.session.wait({ sessionID: session.id }, { signal: AbortSignal.timeout(120_000) });
        const reader = new V2StoreReader(store);
        const cut = reader.latestCompaction(session.id);
        reader.close();
        expect(cut?.data.status).toBe("completed");
        expect(steps).toHaveLength(LAST);
        // Steps 5 and 6 come before the checkpoint, 7 to 9 after it.
        for (const input of steps.slice(4)) {
            expect(input.join("\n")).toContain("PROMPT_SUMMARY");
            expect(input.some((item) => item.includes("ONLY_PROMPT:"))).toBe(false);
            expect(input.join("\n")).not.toContain("conversation-checkpoint");
        }
        const [, , , , , , first, second, third] = steps;
        expect(second!.slice(0, first!.length)).toEqual(first!);
        expect(third!.slice(0, second!.length)).toEqual(second!);
    } catch (error) {
        console.error(readPluginLog(fixture.env).slice(-6000));
        throw error;
    } finally { await host.stop(); }
}, 240000);

(partRowsHost ? test : test.skip)("with experimental part_rows, rows restored after a manual compaction keep their assistant replies", async () => {
    const s = await manualFoldSession(true);
    try {
        const before = await s.turn("BEFORE_FOLD: continue");
        const replies = (input: string[]) => input.filter((item) => item.includes("DETERMINISTIC_ANSWER")).length;
        expect(replies(before)).toBeGreaterThan(5);
        await s.compact();
        const after = await s.turn("AFTER_FOLD: continue");
        // Each later request carries every earlier reply: the ones restored from
        // the store before the cut, plus the reply to the previous turn.
        expect(replies(after)).toBe(replies(before) + 1);
        await s.restart();
        const restarted = await s.turn("RESTART: continue");
        expect(replies(restarted)).toBe(replies(before) + 2);
    } finally { await s.host().stop(); }
}, 240000);
