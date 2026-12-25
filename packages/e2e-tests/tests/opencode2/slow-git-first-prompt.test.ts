import { expect, test } from "bun:test";
import { mkdirSync } from "node:fs";
import { join } from "node:path";
import { OpenCode } from "@opencode/client";
import {
    isolation,
    type OpenCode2Handoff,
    type OpenCode2Isolation,
    spawnOpencode2,
} from "../../src/opencode2-runner/spawn";
import {
    expectGitProject,
    expectManagedFirstRequest,
    expectPromptDuringGit,
    expectResponsiveGitWait,
    sampleHealthDuringGit,
    slowProjectGit,
} from "../../src/slow-project-git";
import { cleanupE2ETempDir } from "../../src/temp-dir";

function clientHeaders(host: OpenCode2Handoff) {
    return { authorization: `Basic ${btoa(`opencode:${host.password}`)}` };
}

async function seedSession(fixture: OpenCode2Isolation, title: string) {
    const host = await spawnOpencode2({ existingIsolation: fixture, includeMagicContext: false });
    try {
        const client = OpenCode.make({ baseUrl: host.url, headers: clientHeaders(host) });
        const session = await client.session.create({
            title,
            location: { directory: host.cwd },
            model: { providerID: "openai", id: "mock-model" },
        }, { signal: AbortSignal.timeout(30_000) });
        expect(host.mock.requests().filter((request) => request.body.model === "mock-model")).toHaveLength(0);
        return session.id;
    } finally {
        await host.stop();
    }
}

async function firstPrompt(
    fixture: OpenCode2Isolation,
    git: ReturnType<typeof slowProjectGit>,
    sessionId: string,
    prompt: string,
) {
    const listening = Promise.withResolvers<OpenCode2Handoff>();
    const ready = spawnOpencode2({
        existingIsolation: { ...fixture, env: { ...fixture.env, ...git.env } },
        onHandoff: listening.resolve,
        waitForTransport: false,
        magicContextConfig: { dreamer: { disable: true }, historian: { disable: true } },
    });
    const stopSampling = new AbortController();
    try {
        const host = await Promise.race([listening.promise, ready]);
        const headers = clientHeaders(host);
        const health = (signal: AbortSignal) => fetch(`${host.url}/health`, { headers, signal });
        const deadline = AbortSignal.any([
            stopSampling.signal, AbortSignal.timeout(45_000),
        ]);
        const turn = async () => {
            for (;;) {
                const response = await health(deadline);
                await response.arrayBuffer();
                if (response.ok) break;
                if (response.status !== 503) throw new Error(`Health returned HTTP ${response.status}`);
                await Bun.sleep(50);
            }
            await git.waitForStart(deadline);
            let atSubmission: string | undefined;
            const client = OpenCode.make({
                baseUrl: host.url,
                headers,
                fetch: Object.assign((...args: Parameters<typeof fetch>) => {
                    const result = fetch(...args);
                    atSubmission ??= git.trace();
                    return result;
                }, { preconnect: fetch.preconnect }),
            });
            await client.session.prompt({ sessionID: sessionId, text: prompt }, { signal: deadline });
            await client.session.wait({ sessionID: sessionId }, { signal: deadline });
            return atSubmission;
        };
        const firstTurn = turn();
        const sampling = sampleHealthDuringGit(git, health, deadline, firstTurn);
        const [atSubmission, healthSamples, started] = await Promise.all([firstTurn, sampling, ready]);
        console.log({ version: started.version, atSubmission, healthSamples });
        expectManagedFirstRequest(host.mock, "mock-model", prompt);
        expectGitProject(join(host.env.MAGIC_CONTEXT_STORAGE_DIR!, "context.db"), sessionId, "opencode2", git.identity);
        expectResponsiveGitWait(healthSamples);
        expectPromptDuringGit(atSubmission);
    } finally {
        stopSampling.abort();
        await (await ready).stop();
    }
}

test("OpenCode 2 manages the first prompt and serves HTTP during slow project Git across plugin reload", async () => {
    const fixture = isolation();
    try {
        const secondRoot = join(fixture.root, "reloaded");
        const second = { ...fixture, cwd: join(secondRoot, "work") };
        mkdirSync(second.cwd, { recursive: true });
        const firstText = "First turn in the slow Git project.";
        const secondText = "First turn after reloading in a second project.";
        const firstGit = slowProjectGit(fixture.cwd, fixture.root, firstText);
        const secondGit = slowProjectGit(second.cwd, secondRoot, secondText);
        // Session creation itself waits for plugin startup. Seed empty sessions
        // before loading Magic Context so the prompt can be sent during startup.
        const firstId = await seedSession(fixture, firstText);
        const secondId = await seedSession(second, secondText);
        await firstPrompt(fixture, firstGit, firstId, firstText);
        // The harness reloads plugins by restarting the host against the same
        // store. Change its working directory so the next startup probes a new repo.
        await firstPrompt(second, secondGit, secondId, secondText);
    } finally {
        cleanupE2ETempDir(fixture.root);
    }
}, 120_000);
