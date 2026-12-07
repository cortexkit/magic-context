import { expect, test } from "bun:test";
import { execFileSync } from "node:child_process";
import { mkdirSync, mkdtempSync, readdirSync, readFileSync, realpathSync, rmSync } from "node:fs";
import { join } from "node:path";
import { OpenCode } from "@opencode/client";
import { type RpcPortFileRecord, rpcPortDir } from "../../../plugin/src/shared/rpc-utils";
import { buildMockHistorianPayload, historianRangeInRequest } from "../../src/mock-historian";
import {
    isolation,
    spawnOpencode2,
    waitForOpenCode2Observation,
    waitForPluginActive,
} from "../../src/opencode2-runner/spawn";
import { e2eTempRoot } from "../../src/root-environment";
import { openTestDb } from "../../src/test-db";

const providerID = "local";
const small = "qwen3.5-2b";
const big = "qwen3.8-flash-next";
const bigOnWire = "halogen-qwen3.8-flash-next";
type Host = Awaited<ReturnType<typeof spawnOpencode2>>;

function assertThrowawayDatabases(host: Host): void {
    if (!host.pid) throw new Error("Missing host PID for database inventory");
    const listing = execFileSync("lsof", ["-p", String(host.pid), "-Fn"], { encoding: "utf8" });
    const databases = [
        ...new Set(
            listing
                .split("\n")
                .filter((line) => /^n\/.*\.db(?:-wal|-shm)?$/.test(line))
                .map((line) => line.slice(1)),
        ),
    ];
    console.log(`lsof -p ${host.pid} -Fn (root ${host.root}): ${JSON.stringify(databases)}`);
    expect(databases).toContain(join(host.env.XDG_DATA_HOME!, "opencode", "opencode2.db"));
    expect(databases).toContain(join(host.env.MAGIC_CONTEXT_STORAGE_DIR!, "context.db"));
    for (const path of databases) expect(path.startsWith(`${host.root}/`)).toBe(true);
}

async function historianNotices(host: Host, sessionId: string): Promise<string[]> {
    const directory = rpcPortDir(host.env.MAGIC_CONTEXT_STORAGE_DIR!, host.cwd);
    const file = readdirSync(directory).find((name) => /^port-.*\.json$/.test(name));
    if (!file) throw new Error("Missing notification socket discovery file");
    const { port, token } = JSON.parse(
        readFileSync(join(directory, file), "utf8"),
    ) as RpcPortFileRecord;
    // Bun supports authenticated upgrade headers; the DOM type only declares subprotocols.
    const BunWebSocket = WebSocket as unknown as new (
        url: string,
        options: { headers: Record<string, string> },
    ) => WebSocket;
    const socket = new BunWebSocket(`ws://127.0.0.1:${port}/ws`, {
        headers: { Authorization: `Bearer ${token}` },
    });
    const done = Promise.withResolvers<string[]>();
    const signal = AbortSignal.timeout(10_000);
    signal.addEventListener("abort", () => done.reject(signal.reason), { once: true });
    const notices: string[] = [];
    const hello = JSON.stringify({ type: "hello", protocol: 2, token, sessionId });
    let acked = false;
    socket.addEventListener("open", () => socket.send(hello));
    socket.addEventListener("error", () => done.reject(new Error("Notification socket failed")));
    socket.addEventListener("message", (event) => {
        const frame = JSON.parse(String(event.data)) as {
            type: string;
            notification?: { payload?: { message?: string } };
        };
        if (frame.type === "hello-ack") {
            // The second ack follows every frame in the first backlog, so a
            // missing notice can be asserted without waiting for a quiet period.
            if (acked) done.resolve(notices);
            else {
                acked = true;
                socket.send(hello);
            }
        }
        const message = frame.notification?.payload?.message;
        if (message && /\bMC-H\d+\b/.test(message)) notices.push(message);
    });
    try {
        return await done.promise;
    } finally {
        socket.close();
    }
}

async function observeHistorian(withFallback: boolean) {
    const taskRoot = join(e2eTempRoot(), "magic-context", "issue-1068");
    mkdirSync(taskRoot, { recursive: true });
    const root = realpathSync(mkdtempSync(join(taskRoot, "oc2-")));
    let host: Host | undefined;
    let reader: ReturnType<typeof openTestDb> | undefined;
    const releaseLaterRuns = Promise.withResolvers<void>();
    try {
        const fixture = isolation(root);
        fixture.env.OPENCODE_DISABLE_MODELS_FETCH = "true";
        host = await spawnOpencode2({
            existingIsolation: fixture,
            providerID,
            defaultModelID: big,
            compactionConfig: { auto: false, prune: false, background: false },
            preserveMagicContextDefaults: true,
            magicContextConfig: {
                auto_update: false,
                historian: {
                    opencode: {
                        model: `${providerID}/${small}`,
                        ...(withFallback && { fallback_models: [`${providerID}/${big}`] }),
                    },
                },
                dreamer: { disable: true },
            },
            providerCatalog: (baseURL) => ({
                [providerID]: {
                    name: providerID,
                    package: "aisdk:@ai-sdk/openai-compatible",
                    settings: {
                        baseURL: `${baseURL}/v1`,
                        reasoningEffort: "low",
                        timeout: false,
                        headerTimeout: false,
                        chunkTimeout: false,
                    },
                    models: {
                        [big]: {
                            name: big,
                            modelID: bigOnWire,
                            capabilities: {
                                tools: true,
                                input: ["text", "image"],
                                output: ["text"],
                            },
                            limit: { context: 262_144, output: 65_536 },
                        },
                        [small]: {
                            name: small,
                            modelID: small,
                            capabilities: { tools: false, input: ["text"], output: ["text"] },
                            limit: { context: 16_384, output: 2_048 },
                        },
                    },
                },
            }),
        });
        const client = OpenCode.make({
            baseUrl: host.url,
            headers: { authorization: `Basic ${btoa(`opencode:${host.password}`)}` },
        });
        await waitForPluginActive(client, host.cwd);
        const session = await client.session.create({
            title: "Small historian window",
            location: { directory: host.cwd },
            model: { providerID, id: big },
        });
        const db = openTestDb(join(host.env.MAGIC_CONTEXT_STORAGE_DIR!, "context.db"), {
            readonly: true,
        });
        reader = db;
        const firstRun = db.query<{ status: string; failure_reason: string | null }, [string]>(
            "SELECT status, failure_reason FROM historian_runs WHERE session_id = ? AND status IN ('failed', 'success') ORDER BY id LIMIT 1",
        );
        const models: unknown[] = [];
        const firstRunModels: unknown[] = [];
        const normal = { text: "source answer", usage: { input_tokens: 100, output_tokens: 10 } };
        host.mock.setDefault(normal);
        host.mock.addMatcher((body) => {
            const range = historianRangeInRequest(body);
            if (!range) return null;
            // A later pass may start another run as soon as the first settles. Record
            // its model, but hold its reply so it cannot change the first run's effects.
            const afterFirstRun = firstRun.get(session.id) !== null;
            if (!afterFirstRun) firstRunModels.push(body.model);
            models.push(body.model);
            const until = afterFirstRun ? releaseLaterRuns.promise : undefined;
            if (body.model === small)
                return {
                    until,
                    error: {
                        status: 400,
                        type: "context_length_exceeded",
                        message:
                            "This model's maximum context length is 16384 tokens, however your prompt contains 17591 tokens.",
                    },
                };
            return {
                until,
                text: buildMockHistorianPayload({
                    ...range,
                    title: "Bounded history",
                    body: "The history recorded a configuration choice.",
                }),
                usage: normal.usage,
            };
        });
        const turn = async (text: string) => {
            await client.session.prompt({ sessionID: session.id, text });
            await client.session.wait(
                { sessionID: session.id },
                { signal: AbortSignal.timeout(30_000) },
            );
        };
        await turn("Start the history fixture.");
        assertThrowawayDatabases(host);
        for (let index = 0; index < 16; index++) {
            await turn(
                `Source turn ${index}: ${"The bounded fixture records a configuration choice. ".repeat(300)}`,
            );
        }
        host.mock.setDefault({
            text: "pressure answer",
            usage: { input_tokens: 150_000, output_tokens: 10 },
        });
        await turn("Prime organic pressure for the next turn.");
        host.mock.setDefault(normal);
        await turn("Observe organic historian attempt.");

        const run = await waitForOpenCode2Observation(host, "substantive historian run", () =>
            firstRun.get(session.id) ?? undefined,
        );
        const compartments = db
            .query<{ count: number }, [string]>(
                "SELECT count(*) AS count FROM compartments WHERE session_id = ?",
            )
            .get(session.id)?.count;
        const failures = db
            .query<{ count: number }, [string]>(
                "SELECT historian_failure_count AS count FROM session_meta WHERE session_id = ?",
            )
            .get(session.id)?.count;
        const notices = await historianNotices(host, session.id);
        assertThrowawayDatabases(host);
        console.log(
            JSON.stringify({ withFallback, models, firstRunModels, run, compartments, failures, notices }),
        );
        return { models, firstRunModels, run, compartments, failures, notices, log: host.pluginLog() };
    } finally {
        try {
            await host?.stop();
        } finally {
            releaseLaterRuns.resolve();
            reader?.close();
            rmSync(root, { recursive: true, force: true });
        }
    }
}

test("OpenCode 2 skips the hinted historian and publishes once on the configured fallback", async () => {
    const observed = await observeHistorian(true);
    expect(observed.firstRunModels).toEqual([bigOnWire]);
    expect([...new Set(observed.models)]).toEqual([bigOnWire]);
    expect(observed.run.status).toBe("success");
    expect(observed.compartments).toBe(1);
    expect(observed.failures).toBe(0);
    expect(observed.notices).toEqual([]);
    expect(observed.log).toContain(
        "below the plausibility floor and treated as a hint; using local/qwen3.8-flash-next",
    );
}, 120_000);

test("OpenCode 2 still sends the hinted historian without a fallback and counts its refusal", async () => {
    const observed = await observeHistorian(false);
    expect(observed.firstRunModels).toEqual([small]);
    expect([...new Set(observed.models)]).toEqual([small]);
    expect(observed.run.status).toBe("failed");
    expect(observed.run.failure_reason).not.toContain("producer_prompt_unfit");
    expect(observed.run.failure_reason).toMatch(/(?:^|:)context_length_exceeded(?::|$)/);
    expect(observed.compartments).toBe(0);
    expect(observed.failures).toBe(1);
    expect(observed.notices.filter((message) => message.includes("MC-H05"))).toEqual([]);
}, 120_000);
