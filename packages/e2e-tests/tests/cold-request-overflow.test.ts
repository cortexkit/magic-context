import { afterAll, beforeAll, expect, test } from "bun:test";
import { readFileSync, writeFileSync } from "node:fs";
import { dirname, join } from "node:path";
import {
    assertColdRequestRecovery,
    coldRequestConfig,
    coldRequestWordings,
    startColdRequestMock,
} from "../src/cold-request-overflow-fixture";
import { createIsolatedEnv, PLUGIN_ENTRY, spawnOpencode } from "../src/opencode-runner/spawn";

let provider: Awaited<ReturnType<typeof startColdRequestMock>>;
let host: Awaited<ReturnType<typeof spawnOpencode>>;
const env = createIsolatedEnv();
const root = dirname(env.dataDir);
const log = join(root, "magic-context.log");
const events = join(root, "events.jsonl");

beforeAll(async () => {
    provider = await startColdRequestMock();
    const probe = join(env.workdir, "cold-request-event-probe.js");
    writeFileSync(events, "");
    writeFileSync(
        probe,
        `
import { appendFileSync } from "node:fs";
export default async () => ({ async event({ event }) {
    if (event.type === "session.error" || (event.type === "message.updated" && event.properties.info.error)) {
        appendFileSync(${JSON.stringify(events)}, JSON.stringify(event) + "\\n");
    }
} });
`,
    );
    host = await spawnOpencode({
        existingEnv: env,
        mockProviderURL: provider.baseURL,
        mockProviderAPI: "@ai-sdk/openai",
        mockProviderID: "openai",
        mockModelID: "mock-model",
        modelContextLimit: 200_000,
        historianMockModel: { id: "mock-historian", contextLimit: 200_000 },
        magicContextConfig: coldRequestConfig,
        openCodeConfigExtra: {
            plugin: [
                `file://${process.env.MC_E2E_PLUGIN_ENTRY ?? PLUGIN_ENTRY}`,
                `file://${probe}`,
            ],
        },
        extraEnv: { MAGIC_CONTEXT_LOG_PATH: log },
    });
    const health = (await fetch(`${host.url}/global/health`).then((response) =>
        response.json(),
    )) as { version: string };
    expect(health.version).toMatch(/^1\./);
    console.log(`OpenCode ${health.version}`);
}, 120_000);

afterAll(async () => {
    try {
        await host?.kill();
    } finally {
        await provider?.stop();
    }
});

test.each(
    [...coldRequestWordings],
)("OpenCode 1 recovers after a cold request 413 (%s)", async (wording) => {
    const post = async (path: string, body: unknown) => {
        const response = await fetch(`${host.url}${path}`, {
            method: "POST",
            headers: { "content-type": "application/json" },
            body: JSON.stringify(body),
            signal: AbortSignal.timeout(60_000),
        });
        expect(response.ok).toBe(true);
        return response.json();
    };
    const { id } = (await post("/session", { title: `Cold request: ${wording}` })) as {
        id: string;
    };
    await assertColdRequestRecovery(
        {
            root,
            pid: host.pid,
            log,
            provider,
            hostDb: join(env.dataDir, "opencode", "opencode.db"),
            contextDir: join(env.dataDir, "cortexkit", "magic-context"),
            events: (id) =>
                readFileSync(events, "utf8")
                    .split("\n")
                    .filter((line) => line.includes(id))
                    .map((line) => JSON.parse(line)),
            session: {
                id,
                send: async (text) => {
                    const result = (await post(`/session/${id}/message`, {
                        model: { providerID: "openai", modelID: "mock-model" },
                        parts: [{ type: "text", text }],
                    })) as { info?: { error?: unknown } };
                    return result.info?.error;
                },
            },
        },
        wording,
    );
}, 120_000);
