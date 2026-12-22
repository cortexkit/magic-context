/// <reference types="bun-types" />

// A first install must not be refused because another Oh My Pi session is
// running. An Oh My Pi host stays alive on a store of its own for the whole
// file; while it lives, a second host and a hidden child each start on a store
// that holds no tables (there is no store file yet). Before the fix, the
// migration guard counted the live host (and the background daemon Oh My Pi
// 19.4 starts) as a possible holder of an older build, and both refused with
// "storage fatal: refusing to migrate … while confirmed Pi harness PID … still
// use the old plugin build".

import { afterAll, beforeAll, expect, it } from "bun:test";
import { existsSync, mkdirSync, readFileSync, writeFileSync } from "node:fs";
import { join, resolve } from "node:path";
import { LATEST_SUPPORTED_VERSION } from "../../plugin/src/features/magic-context/storage-db";
import { buildArgs } from "../../pi-plugin/src/subagent-runner";
import { OMP_CHILD_TOOL_CONFIG } from "../../pi-plugin/src/subagent-tool-boundary";
import { inspectHostOpenFiles } from "../src/host-open-files";
import { withHostTimeZone } from "../src/host-time-zone";
import { MockProvider } from "../src/mock-provider/server";
import { PiTestHarness } from "../src/pi-harness";
import { forEachHost } from "../src/scenario-hosts";
import { cleanupE2ETempDir, createE2ETempDir } from "../src/temp-dir";
import { openTestDb } from "../src/test-db";

function persistedVersion(dbPath: string): number {
    const db = openTestDb(dbPath, { readonly: true });
    try {
        const row = db
            .prepare("SELECT COALESCE(MAX(version), 0) AS version FROM schema_migrations WHERE version < 10000")
            .get() as { version: number };
        return row.version;
    } finally {
        db.close();
    }
}

/** The Magic Context log lines that explain a refused or failed store open. */
function storageLines(logPath: string): string {
    if (!existsSync(logPath)) return "(no Magic Context log)";
    return readFileSync(logPath, "utf8")
        .split("\n")
        .filter((line) => line.includes("storage"))
        .slice(-20)
        .join("\n");
}

forEachHost(import.meta.url, null, (host) => {
    if (host !== "omp") throw new Error(`unsupported host ${host}`);
    let liveHost: PiTestHarness | undefined;

    beforeAll(async () => {
        // A prepared store of its own, as every running session has.
        liveHost = await PiTestHarness.create({ host: "omp" });
        const reply = await liveHost.sendPrompt("Reply once with a short acknowledgment.");
        expect(reply.events.some((event) => event.type === "agent_end")).toBe(true);
        const proof = inspectHostOpenFiles(liveHost.hostPid!, liveHost.env.baseDir, liveHost.contextDbPath());
        console.log("[live host]", JSON.stringify({ pid: liveHost.hostPid, databases: proof.databases }));
    }, 240_000);

    afterAll(async () => {
        await liveHost?.dispose();
    });

    it("a second host starts on a store that holds no tables and answers while another Oh My Pi host is alive", async () => {
        const liveHostPid = liveHost!.hostPid!;
        process.kill(liveHostPid, 0);
        const logRoot = createE2ETempDir("omp-new-store-log-");
        const logPath = join(logRoot, "second-host.log");
        const previousLogPath = process.env.MAGIC_CONTEXT_LOG_PATH;
        // childEnv copies this into the host's environment at start.
        process.env.MAGIC_CONTEXT_LOG_PATH = logPath;
        let second: PiTestHarness | undefined;
        let failure: unknown;
        try {
            second = await PiTestHarness.create({ host: "omp", prepareStore: false });
            const dbPath = second.contextDbPath();
            const reply = await second.sendPrompt("Reply once with a short acknowledgment.");
            expect(reply.events.some((event) => event.type === "agent_end")).toBe(true);
            expect(persistedVersion(dbPath)).toBe(LATEST_SUPPORTED_VERSION);
            expect(readFileSync(logPath, "utf8")).not.toContain("storage fatal");
            const proof = inspectHostOpenFiles(second.hostPid!, second.env.baseDir, dbPath);
            console.log(
                "[second host]",
                JSON.stringify({ pid: second.hostPid, liveHostPid, databases: proof.databases }),
            );
        } catch (error) {
            failure = new Error(`${String(error)}\nMagic Context storage log:\n${storageLines(logPath)}`, {
                cause: error,
            });
        }
        if (previousLogPath === undefined) delete process.env.MAGIC_CONTEXT_LOG_PATH;
        else process.env.MAGIC_CONTEXT_LOG_PATH = previousLogPath;
        try {
            await second?.dispose();
        } catch (error) {
            // A host whose store never opened can fail its own teardown checks;
            // report the cause of the test failure, not that follow-on error.
            if (failure === undefined) failure = error;
            else console.log("[second host] dispose after a failure:", String(error));
        }
        cleanupE2ETempDir(logRoot);
        if (failure !== undefined) throw failure;
    }, 240_000);

    it("a hidden child starts on a store that holds no tables while another Oh My Pi host is alive", async () => {
        process.kill(liveHost!.hostPid!, 0);
        const root = createE2ETempDir("omp-new-store-child-");
        const mock = new MockProvider();
        try {
            const { baseURL } = await mock.start();
            mock.script([{ text: "done", usage: { input_tokens: 100, output_tokens: 20 } }]);
            const agentDir = join(root, "agent");
            const workdir = join(root, "work");
            mkdirSync(join(agentDir, "extensions"), { recursive: true });
            mkdirSync(workdir);
            // The same pinned child host the tool-boundary scenarios start.
            const packageRoot = resolve(import.meta.dir, "../../pi-plugin/node_modules/omp-coding-agent-1812");
            expect(JSON.parse(readFileSync(join(packageRoot, "package.json"), "utf8")).version).toBe("18.12.3");
            writeFileSync(
                join(agentDir, "config.yml"),
                JSON.stringify({ compaction: { enabled: false }, retry: { enabled: false } }),
            );
            // The child reaches the mock provider only through this discovered extension.
            writeFileSync(
                join(agentDir, "extensions/provider.ts"),
                `
export default function(pi) {
    pi.registerProvider("mock", {
        api: "anthropic-messages", baseUrl: ${JSON.stringify(baseURL)}, apiKey: "inert-test-key",
        models: [{ id: "mock-model", name: "Mock", input: ["text"], contextWindow: 200000,
            maxTokens: 1024, reasoning: false, cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0 } }],
    });
}
`,
            );
            const systemPromptPath = join(root, "system-prompt.txt");
            writeFileSync(systemPromptPath, "Reply once.");
            const ompToolConfigPath = join(root, "tool-boundary.yml");
            writeFileSync(ompToolConfigPath, OMP_CHILD_TOOL_CONFIG);
            const logPath = join(root, "magic-context.log");
            const storageDir = join(root, "storage");
            // No store is prepared: the child is the first process to open it.
            const env: Record<string, string> = {
                PATH: process.env.PATH!,
                HOME: root,
                CFFIXED_USER_HOME: root,
                TMPDIR: root,
                XDG_CONFIG_HOME: join(root, "config"),
                XDG_DATA_HOME: join(root, "data"),
                XDG_CACHE_HOME: join(root, "cache"),
                XDG_STATE_HOME: join(root, "state"),
                XDG_RUNTIME_DIR: join(root, "runtime"),
                OPENCODE_DB: join(root, "data", "opencode", "opencode.db"),
                PI_CODING_AGENT_DIR: agentDir,
                MAGIC_CONTEXT_STORAGE_DIR: storageDir,
                MAGIC_CONTEXT_LOG_PATH: logPath,
                MAGIC_CONTEXT_LOG_SYNC: "1",
                MAGIC_CONTEXT_PI_SUBAGENT: "1",
                PI_OFFLINE: "1",
                PI_SKIP_VERSION_CHECK: "1",
                ANTHROPIC_API_KEY: "inert-test-key",
            };
            expect(existsSync(join(storageDir, "context.db"))).toBe(false);
            const userMessage = "New store probe";
            const args = buildArgs(
                { agent: "dreamer-retrospective", model: "mock/mock-model", systemPrompt: "Reply once.", userMessage },
                {
                    targetHarness: "omp",
                    ompToolConfigPath,
                    systemPromptPath,
                    subagentEntryPath: resolve(import.meta.dir, "../../pi-plugin/dist/subagent-entry.js"),
                    historianCalibrationEntryPath: resolve(
                        import.meta.dir,
                        "../../pi-plugin/dist/historian-calibration-extension.js",
                    ),
                },
            );
            let childPid = 0;
            let databases: string[] | undefined;
            // Inventory the child's open files while it is mid-request, so the
            // proof covers the store it just created.
            mock.addMatcher(() => {
                if (!databases) databases = inspectHostOpenFiles(childPid, root).databases;
                return null;
            });
            const child = Bun.spawn([process.execPath, join(packageRoot, "src/cli.ts"), ...args], {
                cwd: workdir,
                env: withHostTimeZone(env),
                stdin: new Blob([userMessage]),
                stdout: "pipe",
                stderr: "pipe",
                timeout: 60_000,
            });
            childPid = child.pid;
            const [exit, stdout, stderr] = await Promise.all([
                child.exited,
                new Response(child.stdout).text(),
                new Response(child.stderr).text(),
            ]);
            const childLog = existsSync(logPath) ? readFileSync(logPath, "utf8") : "";
            try {
                expect(exit).toBe(0);
                expect(childLog).toContain("[pi-subagent] registered tools: ctx_search");
                expect(stdout).toContain('"type":"agent_end"');
                expect(stdout).toContain('"text":"done"');
                expect(persistedVersion(join(storageDir, "context.db"))).toBe(LATEST_SUPPORTED_VERSION);
                expect(databases).toBeDefined();
                console.log("[hidden child]", JSON.stringify({ pid: childPid, databases }));
            } catch (error) {
                throw new Error(
                    `${String(error)}\nexit=${exit}\nstderr:\n${stderr}\nMagic Context storage log:\n${storageLines(logPath)}`,
                    { cause: error },
                );
            }
        } finally {
            await mock.stop();
            cleanupE2ETempDir(root);
        }
    }, 120_000);
});
