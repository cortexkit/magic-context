import { afterAll, beforeAll, test } from "bun:test";
import { mkdirSync, readFileSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { OpenCode } from "@opencode/client";
import {
    assertColdRequestRecovery,
    coldRequestConfig,
    coldRequestWordings,
    startColdRequestMock,
} from "../../src/cold-request-overflow-fixture";
import { isolation, spawnOpencode2, waitForPluginActive } from "../../src/opencode2-runner/spawn";

let provider: Awaited<ReturnType<typeof startColdRequestMock>>;
let host: Awaited<ReturnType<typeof spawnOpencode2>>;
let client: ReturnType<typeof OpenCode.make>;
let fixture: ReturnType<typeof isolation>;
let events: string;

beforeAll(async () => {
    provider = await startColdRequestMock();
    fixture = isolation();
    events = join(fixture.root, "events.jsonl");
    const probe = join(fixture.root, "error-probe");
    mkdirSync(probe);
    writeFileSync(events, "");
    writeFileSync(
        join(probe, "server.js"),
        `
import { appendFileSync } from "node:fs";
export default { id: "cold-request-event-probe", async setup(context) {
    const record = (event) => appendFileSync(${JSON.stringify(events)}, JSON.stringify(event) + "\\n");
    (async () => {
        for await (const event of context.event.subscribe({})) {
            if (event.type === "session.error" || event.type.endsWith(".failed") ||
                (event.type === "message.updated" && (event.data?.error || event.data?.info?.error))) record(event);
        }
    })().catch(() => {});
    await context.session.hook("http.response", async ({ kind, sessionID, response }) => {
        if (!response.ok) record({ type: "http.response", kind, sessionID, status: response.status, body: await response.clone().json() });
    });
} };
`,
    );
    host = await spawnOpencode2({
        existingIsolation: fixture,
        existingMock: provider,
        prePlugin: probe,
        additionalModelIDs: ["mock-other-model"],
        compactionAuto: false,
        modelContextLimit: 200_000,
        modelOutputLimit: 1_024,
        historianModel: { id: "mock-historian", contextLimit: 200_000 },
        magicContextConfig: coldRequestConfig,
    });
    client = OpenCode.make({
        baseUrl: host.url,
        headers: { authorization: `Basic ${btoa(`opencode:${host.password}`)}` },
    });
    await waitForPluginActive(client, host.cwd);
}, 120_000);

afterAll(async () => {
    try {
        await host?.stop();
    } finally {
        await provider?.stop();
    }
});

async function createSession(title: string) {
    const { id } = await client.session.create({
        title,
        location: { directory: host.cwd },
        model: { providerID: "openai", id: "mock-model" },
    });
    return {
        id,
        send: async (text: string) => {
            await client.session.prompt({ sessionID: id, text });
            return client.session.wait({ sessionID: id }, { signal: AbortSignal.timeout(60_000) });
        },
    };
}

test.each(
    [...coldRequestWordings],
)("OpenCode 2 recovers after a cold request 413 (%s)", async (wording) => {
    const { pid } = host;
    if (pid === undefined) throw new Error("The OpenCode host did not report its PID");
    await assertColdRequestRecovery(
        {
            root: fixture.root,
            pid,
            hostDb: join(fixture.env.XDG_DATA_HOME!, "opencode", "opencode2.db"),
            contextDir: fixture.env.MAGIC_CONTEXT_STORAGE_DIR!,
            log: fixture.env.MAGIC_CONTEXT_LOG_PATH!,
            provider,
            events: (id) =>
                readFileSync(events, "utf8")
                    .split("\n")
                    .filter((line) => line.includes(id))
                    .map((line) => JSON.parse(line)),
            session: await createSession(`Cold request: ${wording}`),
            createOtherSession: () => createSession("Independent session on the same model"),
            switchModel: async (sessionID) => {
                await client.session.switchModel({
                    sessionID,
                    model: { providerID: "openai", id: "mock-other-model" },
                });
            },
        },
        wording,
    );
}, 120_000);
