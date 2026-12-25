import { expect } from "bun:test";
import { dirname, join } from "node:path";
import { createOpencodeClient } from "@opencode-ai/sdk";
import { hostTest } from "../src/host-test";
import { MockProvider } from "../src/mock-provider/server";
import { createIsolatedEnv, type SpawnOptions, spawnOpencode } from "../src/opencode-runner/spawn";
import {
    expectGitProject,
    expectManagedFirstRequest,
    expectPromptDuringGit,
    expectResponsiveGitWait,
    sampleHealthDuringGit,
    slowProjectGit,
} from "../src/slow-project-git";
import { cleanupE2ETempDir } from "../src/temp-dir";

hostTest("OpenCode 1 manages the first prompt and serves HTTP during slow project Git", async () => {
    const env = createIsolatedEnv();
    const root = dirname(env.workdir);
    const mock = new MockProvider();
    try {
        const prompt = "First turn in the slow Git project.";
        const git = slowProjectGit(env.workdir, root, prompt);
        const { baseURL } = await mock.start();
        mock.setDefault({ text: "Ready.", usage: { input_tokens: 100, output_tokens: 10 } });
        // Session creation itself waits for plugin startup. Create an empty
        // session first so the first prompt can be sent during the next boot.
        const seed = await spawnOpencode({
            existingEnv: env,
            mockProviderURL: baseURL,
            expectedMagicContextState: "configured-disabled",
            magicContextConfig: { enabled: false },
        });
        let sessionId: string;
        try {
            const client = createOpencodeClient({ baseUrl: seed.url, fetch: seed.fetch });
            const created = await client.session.create({
                query: { directory: env.workdir }, body: { title: prompt },
                signal: AbortSignal.timeout(30_000),
            });
            if (!created.data?.id) throw new Error(`Session creation failed: ${JSON.stringify(created.error)}`);
            sessionId = created.data.id;
            expect(mock.requests()).toHaveLength(0);
        } finally {
            await seed.kill();
        }
        const listening = Promise.withResolvers<Parameters<NonNullable<SpawnOptions["onListening"]>>[0]>();
        const ready = spawnOpencode({
            existingEnv: env,
            extraEnv: git.env,
            mockProviderURL: baseURL,
            onListening: listening.resolve,
            magicContextConfig: { dreamer: { disable: true }, historian: { disable: true } },
        });
        const stopSampling = new AbortController();
        try {
            const host = await Promise.race([listening.promise, ready]);
            const health = (signal: AbortSignal) => host.fetch(`${host.url}/global/health`, { signal });
            const deadline = AbortSignal.any([
                stopSampling.signal, AbortSignal.timeout(45_000),
            ]);
            const turn = async () => {
                const response = await health(deadline);
                expect(response.ok).toBe(true);
                const { version } = await response.json() as { version: string };
                await git.waitForStart(deadline);
                let atSubmission: string | undefined;
                const client = createOpencodeClient({
                    baseUrl: host.url,
                    fetch: (...args) => {
                        const result = host.fetch(...args);
                        atSubmission ??= git.trace();
                        return result;
                    },
                });
                const reply = await client.session.prompt({
                    path: { id: sessionId },
                    query: { directory: env.workdir },
                    signal: deadline,
                    body: {
                        model: { providerID: "mock-anthropic", modelID: "mock-sonnet" },
                        parts: [{ type: "text", text: prompt }],
                    },
                });
                expect(reply.error).toBeUndefined();
                return { version, atSubmission };
            };
            const firstTurn = turn();
            const sampling = sampleHealthDuringGit(git, health, deadline, firstTurn);
            const [{ version, atSubmission }, healthSamples] = await Promise.all([firstTurn, sampling]);
            console.log({ version, atSubmission, healthSamples });
            expectManagedFirstRequest(mock, "mock-sonnet", prompt);
            expectGitProject(join(env.dataDir, "cortexkit", "magic-context", "context.db"), sessionId, "opencode", git.identity);
            expectResponsiveGitWait(healthSamples);
            expectPromptDuringGit(atSubmission);
        } finally {
            stopSampling.abort();
            await (await ready).kill();
        }
    } finally {
        await mock.stop();
        cleanupE2ETempDir(root);
    }
}, 120_000);
