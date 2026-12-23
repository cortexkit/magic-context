import { expect } from "bun:test";
import { writeFileSync } from "node:fs";
import { join } from "node:path";
import { OpenCode } from "@opencode/client";
import { V2StoreReader } from "../../../plugin/src/v2/store-reader";
import { hostTest } from "../../src/host-test";
import { MockProvider } from "../../src/mock-provider/server";
import { cleanupE2ETempDir } from "../../src/temp-dir";
import {
    inspectOpenFiles,
    isolation,
    spawnOpencode2,
    waitForPluginActive,
} from "../../src/opencode2-runner/spawn";

// The provider can close a stream in the middle of a tool call. OpenCode then asks
// again in a new row. From 2.3.0 on it never sends the unfinished part, and a
// host compaction must not make Magic Context put it back into the conversation.

const usage = { input_tokens: 100, output_tokens: 10 };
const FIRST = "First prompt of the conversation";
const HALF_ONE = "I will look at the broken file now";
const HALF_TWO = "Reading the first file worked and now the second";
const CUT_CALLS = ["call_cut_alone", "call_cut_after_ran"];
const RAN = "call_that_ran";

const version = process.env.MC_E2E_OPENCODE2_VERSION ?? "2.0.22";
const [major = 0, minor = 0] = version.split(".").map(Number);
const hostLeavesItOut = major > 2 || (major === 2 && minor >= 3);

type Item = { type?: string; call_id?: string };

/** The conversation in a request: every input item from the first prompt on. */
function conversation(body: Record<string, unknown>): string[] {
    const items = (body.input as Item[]).map((item) => JSON.stringify(item));
    const start = items.findIndex((item) => item.includes(FIRST));
    if (start < 0) throw new Error("the request does not hold the first prompt");
    return items.slice(start);
}

const message = (text: string) => ({
    type: "message",
    role: "assistant",
    content: [{ type: "output_text", text, annotations: [], logprobs: [] }],
});
const call = (id: string, path: string) => ({
    type: "function_call",
    id: `fc_${id}`,
    call_id: id,
    name: "read",
    arguments: JSON.stringify({ path }),
});

hostTest("a /compact leaves an answer the provider cut off as the host had sent it", async () => {
    const mock = new MockProvider();
    const provider = await mock.start();
    const fixture = isolation();
    const database = join(fixture.env.XDG_DATA_HOME!, "opencode", "opencode2.db");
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
        writeFileSync(join(host.cwd, "exists.txt"), "contents of the file\n");
        mock.setDefault({ text: "done", usage });
        const connect = () =>
            OpenCode.make({
                baseUrl: host.url,
                headers: { authorization: `Basic ${btoa(`opencode:${host.password}`)}` },
            });
        let client = connect();
        await waitForPluginActive(client, host.cwd);
        const paths = inspectOpenFiles(host.pid!, host.root, host.env);
        expect(paths).toContain(database);
        const sessionID = (
            await client.session.create({
                title: "cut off answers",
                location: { directory: host.cwd },
                model: { providerID: "openai", id: "mock-model" },
            })
        ).id;
        const turn = async (text: string) => {
            await client.session.prompt({ sessionID, text });
            await client.session.wait({ sessionID }, { signal: AbortSignal.timeout(120_000) });
            const request = mock.requests().at(-1)!;
            expect(JSON.stringify(request.body)).toContain(text);
            return conversation(request.body);
        };
        await turn(FIRST);
        // Nothing ran before this cut.
        mock.enqueue({
            openaiOutput: [message(HALF_ONE), call(CUT_CALLS[0]!, "never-read.txt")],
            openaiCutLastCallAfter: 8,
            usage,
        });
        mock.enqueue({ text: "Second try after the first cut", usage });
        await turn("Look at the broken file");
        // One call ran before this one.
        mock.enqueue({
            openaiOutput: [
                call(RAN, join(host.cwd, "exists.txt")),
                message(HALF_TWO),
                call(CUT_CALLS[1]!, "never-read.txt"),
            ],
            openaiCutLastCallAfter: 8,
            usage,
        });
        mock.enqueue({ text: "Second try after the second cut", usage });
        await turn("Read both files");

        const reader = new V2StoreReader(database);
        try {
            const cut = reader
                .history(sessionID)
                .filter((row) => row.type === "assistant" && row.data.error !== undefined);
            expect(cut).toHaveLength(2);
            const stored = JSON.stringify(cut);
            for (const part of [HALF_ONE, HALF_TWO, RAN, ...CUT_CALLS])
                expect(stored).toContain(part);
        } finally {
            reader.close();
        }

        const before = await turn("Before the compaction");
        const sent = before.join("\n");
        expect(sent).toContain("Second try after the first cut");
        expect(sent).toContain("Second try after the second cut");
        expect(sent).toContain(RAN);
        for (const part of [HALF_ONE, HALF_TWO, ...CUT_CALLS])
            expect([part, sent.includes(part)]).toEqual([part, !hostLeavesItOut]);

        await client.session.compact({ sessionID });
        await client.session.wait({ sessionID }, { signal: AbortSignal.timeout(120_000) });
        const after = await turn("After the compaction");
        expect(after.slice(0, before.length)).toEqual(before);
        // The restored rows come from the store again in a new process.
        await host.stopHost();
        host = await start();
        client = connect();
        await waitForPluginActive(client, host.cwd);
        const restarted = await turn("After the restart");
        expect(restarted.slice(0, after.length)).toEqual(after);
    } finally {
        await host.stop();
        cleanupE2ETempDir(fixture.root);
    }
}, 300_000);
