import { expect, test } from "bun:test";
import { join } from "node:path";
import { OpenCode } from "@opencode/client";
import { hostTest } from "../../src/host-test";
import { MockProvider } from "../../src/mock-provider/server";
import {
    inspectOpenFiles,
    isolation,
    spawnOpencode2,
    waitForOpenCode2Observation,
    waitForPluginActive,
} from "../../src/opencode2-runner/spawn";
import { cleanupE2ETempDir } from "../../src/temp-dir";
import { openTestDb } from "../../src/test-db";

// From 2.6.0 on, a session can start another one or prompt it. OpenCode then puts one
// more user message in front of each such prompt, on every request, to tell the model
// that no reply is expected. The message has no id and is not stored. The requests of
// the prompted session must keep it exactly there, and Magic Context must still be able
// to save such a request as the session's last good one.

const usage = { input_tokens: 100, output_tokens: 10 };
const OPENING = "Opening prompt from the other session";
const SECOND = "Second prompt from the other session";

const version = process.env.MC_E2E_OPENCODE2_VERSION ?? "2.0.22";
const [major = 0, minor = 0] = version.split(".").map(Number);
const hostHasSessionTools = major > 2 || (major === 2 && minor >= 6);

type Item = { content?: string | Array<{ text?: string }> };

const itemText = (item: string) => {
    const { content = [] } = JSON.parse(item) as Item;
    return typeof content === "string" ? content : content.map((part) => part.text ?? "").join("");
};

hostTest(
    "a session prompted by another session keeps the host's origin notes over restarts, /compact and a fork",
    async () => {
        const mock = new MockProvider();
        const provider = await mock.start();
        const fixture = isolation();
        const start = () =>
            spawnOpencode2({
                existingIsolation: fixture,
                existingMock: { mock, baseURL: provider.baseURL },
                compactionAuto: false,
                magicContextConfig: {
                    memory: { enabled: false },
                    historian: { disable: true },
                    dreamer: { disable: true },
                },
            });
        let host = await start();
        try {
            mock.setDefault({ text: "done", usage });
            const connect = () =>
                OpenCode.make({
                    baseUrl: host.url,
                    headers: { authorization: `Basic ${btoa(`opencode:${host.password}`)}` },
                });
            let client = connect();
            await waitForPluginActive(client, host.cwd);
            const databases = inspectOpenFiles(host.pid!, host.root, host.env).filter((path) =>
                /\.db(?:-wal|-shm)?$/.test(path),
            );
            expect(databases.length).toBeGreaterThan(0);
            expect(databases.every((path) => path.startsWith(`${host.root}/`))).toBe(true);

            const idle = (sessionID: string) =>
                client.session.wait({ sessionID }, { signal: AbortSignal.timeout(120_000) });
            const sender = await client.session.create({
                title: "sender",
                location: { directory: host.cwd },
                model: { providerID: "openai", id: "mock-model" },
            });
            const note = `[From session ${sender.id} — respond normally here, do not reply back unless asked]`;
            /** The sender's model calls the host's own session tool. */
            const send = async (operation: "create" | "prompt", input: Record<string, unknown>) => {
                mock.enqueue({
                    openaiOutput: [
                        {
                            type: "function_call",
                            call_id: `call-${operation}`,
                            name: "execute",
                            arguments: JSON.stringify({
                                code: `return await tools.opencode.session.${operation}(${JSON.stringify(input)});`,
                            }),
                        },
                    ],
                    usage,
                });
                await client.session.prompt({ sessionID: sender.id, text: `Use ${operation}` });
                await idle(sender.id);
            };
            /** The newest request holding `text`, from its first prompt from another session on. */
            const conversation = (text: string) => {
                const request = mock
                    .requests()
                    .findLast(({ body }) => JSON.stringify(body.input).includes(text));
                if (!request) throw new Error(`no request holds: ${text}`);
                const items = (request.body.input as unknown[]).map((item) => JSON.stringify(item));
                const opening = items.findIndex((item) => itemText(item).includes(OPENING));
                expect(opening).toBeGreaterThan(0);
                return items.slice(opening - 1);
            };
            const expectNotes = (items: string[], prompts: string[]) => {
                const at = items.flatMap((item, index) => (item.includes(note) ? [index] : []));
                expect(at.map((index) => itemText(items[index]!))).toEqual(prompts.map(() => note));
                prompts.forEach((prompt, index) =>
                    expect(itemText(items[at[index]! + 1]!)).toContain(prompt),
                );
            };

            await send("create", { title: "receiver", prompt: OPENING });
            const listed = await client.session.list({ directory: host.cwd });
            const receiver = listed.data.find((session) => session.title === "receiver");
            if (!receiver) throw new Error("the host tool created no session");
            await idle(receiver.id);
            expectNotes(conversation(OPENING), [OPENING]);

            const turn = async (text: string, sessionID = receiver.id) => {
                await client.session.prompt({ sessionID, text });
                await idle(sessionID);
                return conversation(text);
            };
            await turn("An ordinary turn");
            await send("prompt", { sessionID: receiver.id, text: SECOND, queue: true });
            await idle(receiver.id);
            const both = [OPENING, SECOND];
            expectNotes(conversation(SECOND), both);
            const before = await turn("Before the restart");
            expectNotes(before, both);

            const inputIds = () => {
                const db = openTestDb(join(fixture.env.MAGIC_CONTEXT_STORAGE_DIR!, "context.db"), {
                    readonly: true,
                });
                try {
                    const row = db
                        .prepare("SELECT input_id_seq AS ids FROM lkg_slots WHERE session_id = ?")
                        .get(receiver.id) as { ids: string } | null | undefined;
                    return row ? (JSON.parse(row.ids) as string[]) : [];
                } finally {
                    db.close();
                }
            };
            // Saved after the request went out, so it can lag behind the reply.
            const saved = await waitForOpenCode2Observation(host, "the saved request", () => {
                const ids = inputIds();
                return ids.filter((id) => id.includes("origin-note")).length === 2 ? ids : undefined;
            });
            // Each saved note stands in front of the row it belongs to.
            for (const [index, id] of saved.entries())
                if (id.includes("origin-note")) expect(id.endsWith(saved[index + 1]!)).toBe(true);

            const restart = async () => {
                await host.stopHost();
                host = await start();
                client = connect();
                await waitForPluginActive(client, host.cwd);
            };
            await restart();
            const restarted = await turn("After the restart");
            expect(restarted.slice(0, before.length)).toEqual(before);
            expectNotes(restarted, both);

            // The host no longer sends the rows before its checkpoint. Magic Context puts
            // them back from the store, where the notes are missing.
            await client.session.compact({ sessionID: receiver.id });
            await idle(receiver.id);
            const compacted = await turn("After the compaction");
            expect(compacted.slice(0, restarted.length)).toEqual(restarted);
            await restart();
            const again = await turn("After the second restart");
            expect(again.slice(0, compacted.length)).toEqual(compacted);
            expectNotes(again, both);

            const fork = await client.session.fork({ sessionID: receiver.id });
            const forked = await turn("In the fork", fork.id);
            expect(forked.slice(0, again.length)).toEqual(again);
            expectNotes(forked, both);
            const forkedAgain = await turn("In the fork again", fork.id);
            expect(forkedAgain.slice(0, forked.length)).toEqual(forked);
        } finally {
            await host.stop();
            cleanupE2ETempDir(fixture.root);
        }
    },
    300_000,
    hostHasSessionTools ? test : (test.skip as typeof test),
);
