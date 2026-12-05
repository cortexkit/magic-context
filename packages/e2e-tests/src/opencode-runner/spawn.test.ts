/// <reference types="bun-types" />
import { createTestTempDirFromPath } from "../../../plugin/src/shared/test-temp-dir";

import { afterEach, describe, expect, it, spyOn } from "bun:test";
import { spawn } from "node:child_process";
import { existsSync, readFileSync, rmSync, statSync, writeFileSync } from "node:fs";
import { createServer, type Socket } from "node:net";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { loadPluginConfigDetailed } from "../../../plugin/src/config";
import { migrateConfigFile } from "../../../plugin/src/config/migrate-config-location";
import { createIsolatedEnv, waitForReady, writeConfigs } from "./spawn";

let server: ReturnType<typeof Bun.serve> | undefined;
const tempDirs: string[] = [];

function readyProviderConfig(): Response {
    return Response.json({
        providers: [
            {
                id: "mock-anthropic",
                models: { "mock-sonnet": { id: "mock-sonnet" } },
            },
        ],
    });
}

function mockReadinessFetch(respond: (path: string) => Response | Promise<Response>) {
    return spyOn(globalThis, "fetch").mockImplementation(Object.assign(
        async (request: Parameters<typeof fetch>[0]) => respond(new URL(String(request)).pathname),
        { preconnect: globalThis.fetch.preconnect },
    ));
}

function newPluginLogPath(): string {
    const directory = createTestTempDirFromPath(join(tmpdir(), "mc-opencode-readiness-"));
    tempDirs.push(directory);
    return join(directory, "magic-context.log");
}

afterEach(() => {
    server?.stop(true);
    server = undefined;
    for (const directory of tempDirs.splice(0)) {
        rmSync(directory, { recursive: true, force: true });
    }
});

describe("opencode configuration", () => {
    it("registers extra mock models at the primary window without rerouting the historian", () => {
        const env = createIsolatedEnv();
        tempDirs.push(dirname(env.dataDir));
        writeConfigs(env, "http://127.0.0.1:12345", {
            mockProviderURL: "http://127.0.0.1:12345",
            modelContextLimit: 100_000,
            additionalModelIDs: ["mock-model-hard-fold"],
        });
        const config = JSON.parse(readFileSync(join(env.configDir, "opencode.json"), "utf8"));
        const models = config.provider["mock-anthropic"].models;
        expect(models["mock-model-hard-fold"].limit).toEqual({ context: 100_000, output: 8192 });
        expect(models["mock-model-hard-fold"].limit).toEqual(models["mock-sonnet"].limit);
        expect(config.model).toBe("mock-anthropic/mock-sonnet");
        const policy = JSON.parse(readFileSync(join(env.configDir, "cortexkit", "magic-context.jsonc"), "utf8"));
        expect(policy.historian.opencode.model).toBe("mock-anthropic/mock-sonnet");
    });

    it("restart config edits replace the authoritative CortexKit user policy", () => {
        const env = createIsolatedEnv();
        tempDirs.push(dirname(env.dataDir));
        const previousConfigHome = process.env.XDG_CONFIG_HOME;
        process.env.XDG_CONFIG_HOME = env.configDir;
        try {
            const options = {
                mockProviderURL: "http://127.0.0.1:12345",
                magicContextConfig: { cache_ttl: "0" },
            };
            const authoritative = join(env.configDir, "cortexkit", "magic-context.jsonc");
            const legacy = join(env.configDir, "opencode", "magic-context.jsonc");
            writeConfigs(env, options.mockProviderURL, options);
            // Simulate the first host boot: an old harness writer gets migrated here.
            // The next write must update the target rather than recreate the old source.
            migrateConfigFile({
                scope: "user",
                targetPath: authoritative,
                legacySources: [{ path: legacy, label: "OpenCode user" }],
            });
            expect(loadPluginConfigDetailed(env.workdir, false).config.cache_ttl).toBe("0");
            writeConfigs(env, options.mockProviderURL, {
                ...options,
                magicContextConfig: { cache_ttl: "5m" },
                openCodeGlobalConfigExtra: { compaction: { auto: false } },
            });
            expect(loadPluginConfigDetailed(env.workdir, false).config.cache_ttl).toBe("5m");
            expect(JSON.parse(readFileSync(authoritative, "utf8")).cache_ttl).toBe("5m");
            expect(existsSync(legacy)).toBe(false);
            const globalHostConfig = JSON.parse(
                readFileSync(join(env.configDir, "opencode", "opencode.json"), "utf8"),
            );
            expect(globalHostConfig.compaction).toEqual({ auto: false });
        } finally {
            if (previousConfigHome === undefined) delete process.env.XDG_CONFIG_HOME;
            else process.env.XDG_CONFIG_HOME = previousConfigHome;
        }
    });
});

describe("opencode readiness", () => {
    it("reports a listening port and counts session timeouts when it never answers", async () => {
        const sockets = new Set<Socket>();
        const listener = createServer((socket) => sockets.add(socket));
        try {
            await new Promise<void>((ready, reject) => {
                listener.once("error", reject);
                listener.listen(0, "127.0.0.1", ready);
            });
            const address = listener.address();
            if (!address || typeof address === "string") throw new Error("fixture has no TCP address");
            await expect(
                waitForReady(`http://127.0.0.1:${address.port}`, "/isolated/workdir", 20),
            ).rejects.toThrow(/failedStage=session[\s\S]*readinessErrors=\{"timed out":1\}[\s\S]*portProbe=accepts connections/);
        } finally {
            for (const socket of sockets) socket.destroy();
            listener.close();
        }
    });

    it("abandons readiness when the child exits while a session request is in flight", async () => {
        const child = spawn(process.execPath, ["-e", `
            console.log("announced listener");
            await Bun.stdin.text();
            console.error("startup crashed");
            process.exit(23);
        `]);
        const closed = new Promise<void>((done) => child.once("close", () => done()));
        let stdout = "";
        let stderr = "";
        child.stdout.on("data", (chunk: Buffer) => { stdout += chunk.toString(); });
        child.stderr.on("data", (chunk: Buffer) => { stderr += chunk.toString(); });

        const sockets = new Set<Socket>();
        const listener = createServer((socket) => sockets.add(socket));
        const paths: string[] = [];
        const probedAgain = Promise.withResolvers<never>();
        // Keep the session probe in flight through the actual child exit. A
        // successful session reply must not send readiness on to the next stage.
        const fetchProbe = mockReadinessFetch(async (path) => {
            paths.push(path);
            if (paths.length > 1) probedAgain.reject(new Error(`Probed after child exit: ${path}`));
            child.stdin.end();
            await closed;
            if (path === "/session") return Response.json([]);
            if (path === "/experimental/tool/ids") return Response.json(["ctx_search"]);
            return readyProviderConfig();
        });
        try {
            await new Promise<void>((ready, reject) => {
                listener.once("error", reject);
                listener.listen(0, "127.0.0.1", ready);
            });
            const address = listener.address();
            if (!address || typeof address === "string") throw new Error("fixture has no TCP address");
            const readiness = waitForReady(
                `http://127.0.0.1:${address.port}`, "/isolated/workdir", 60_000,
                { host: { child, stdout: () => stdout, stderr: () => stderr } },
            );
            await expect(Promise.race([readiness, probedAgain.promise])).rejects.toThrow(new RegExp(
                `opencode serve exited before becoming ready[\\s\\S]*failedStage=session[\\s\\S]*pid=${child.pid} exitCode=23 signalCode=null` +
                "[\\s\\S]*portProbe=accepts connections[\\s\\S]*stdout tail:\\nannounced listener[\\s\\S]*stderr tail:\\nstartup crashed",
            ));
            expect(paths).toEqual(["/session"]);
        } finally {
            fetchProbe.mockRestore();
            child.stdin.end();
            for (const socket of sockets) socket.destroy();
            listener.close();
            await closed;
        }
    }, 60_000);

    it("waits for the session API after the documentation endpoint responds", async () => {
        let sessionAttempts = 0;
        let toolAttempts = 0;
        let providerAttempts = 0;
        const observedDirectories: string[] = [];
        server = Bun.serve({
            port: 0,
            fetch(request) {
                const requestUrl = new URL(request.url);
                if (requestUrl.pathname === "/doc") return new Response("ready");
                if (requestUrl.pathname === "/experimental/tool/ids") {
                    toolAttempts += 1;
                    return Response.json(["ctx_search"]);
                }
                if (requestUrl.pathname === "/config/providers") {
                    providerAttempts += 1;
                    return readyProviderConfig();
                }
                if (requestUrl.pathname !== "/session") return new Response(null, { status: 404 });

                sessionAttempts += 1;
                observedDirectories.push(requestUrl.searchParams.get("directory") ?? "");
                if (sessionAttempts === 1) return new Response(null, { status: 503 });
                if (sessionAttempts === 2) return Response.json({ warming: true });
                return Response.json([]);
            },
        });

        const url = `http://127.0.0.1:${server.port}`;
        expect((await fetch(`${url}/doc`)).ok).toBe(true);

        await waitForReady(url, "/isolated/workdir", 2_000);

        expect(sessionAttempts).toBe(3);
        expect(toolAttempts).toBe(1);
        expect(providerAttempts).toBe(1);
        expect(observedDirectories).toEqual([
            "/isolated/workdir",
            "/isolated/workdir",
            "/isolated/workdir",
        ]);
    });

    it("waits for Magic Context hooks before probing the configured model", async () => {
        let sessionAttempts = 0;
        let toolAttempts = 0;
        let providerAttempts = 0;
        const observedDirectories = new Set<string>();
        server = Bun.serve({
            port: 0,
            fetch(request) {
                const requestUrl = new URL(request.url);
                observedDirectories.add(requestUrl.searchParams.get("directory") ?? "");
                if (requestUrl.pathname === "/session") {
                    sessionAttempts += 1;
                    return Response.json([]);
                }
                if (requestUrl.pathname === "/experimental/tool/ids") {
                    toolAttempts += 1;
                    return Response.json(toolAttempts >= 2 ? ["ctx_search"] : []);
                }
                if (requestUrl.pathname === "/config/providers") {
                    providerAttempts += 1;
                    return providerAttempts >= 3
                        ? readyProviderConfig()
                        : Response.json({ providers: [] });
                }
                return new Response(null, { status: 404 });
            },
        });

        await waitForReady(`http://127.0.0.1:${server.port}`, "/isolated/workdir", 2_000);

        expect(sessionAttempts).toBe(1);
        expect(toolAttempts).toBe(2);
        expect(providerAttempts).toBe(3);
        expect([...observedDirectories]).toEqual(["/isolated/workdir"]);
    });

    it("rejects session-only readiness when Magic Context hooks never register", async () => {
        let providerAttempts = 0;
        server = Bun.serve({
            port: 0,
            fetch(request) {
                const requestUrl = new URL(request.url);
                if (requestUrl.pathname === "/session") return Response.json([]);
                if (requestUrl.pathname === "/experimental/tool/ids") return Response.json([]);
                if (requestUrl.pathname === "/config/providers") {
                    providerAttempts += 1;
                    return readyProviderConfig();
                }
                return new Response(null, { status: 404 });
            },
        });

        await expect(
            waitForReady(`http://127.0.0.1:${server.port}`, "/isolated/workdir", 20),
        ).rejects.toThrow("Magic Context tool registry is not ready");
        expect(providerAttempts).toBe(0);
    });

    it("uses the conflict-disable verdict instead of waiting for absent tools", async () => {
        let toolAttempts = 0;
        let providerAttempts = 0;
        const pluginLogPath = newPluginLogPath();
        const fetchProbe = mockReadinessFetch((path) => {
            if (path === "/session") return Response.json([]);
            if (path === "/experimental/tool/ids") {
                toolAttempts += 1;
                return Response.json([]);
            }
            if (path === "/config/providers") {
                providerAttempts += 1;
                return readyProviderConfig();
            }
            return new Response(null, { status: 404 });
        });

        const rejectedEmptyLog = Promise.withResolvers<"retry">();
        const releaseRetry = Promise.withResolvers<void>();
        // A scheduled retry witnesses that the log probe already ran and refused
        // the missing verdict. Hold just that retry until the verdict is written.
        const retry = spyOn(Bun, "sleep").mockImplementation(() => {
            rejectedEmptyLog.resolve("retry");
            return releaseRetry.promise;
        });
        const readiness = waitForReady(
            "http://127.0.0.1:12345",
            "/isolated/workdir",
            60_000,
            {
                expectedMagicContextState: "conflict-disabled",
                pluginLogPath,
            },
        );
        try {
            expect(await Promise.race([rejectedEmptyLog.promise, readiness])).toBe("retry");
            expect(providerAttempts).toBe(0);
            writeFileSync(
                pluginLogPath,
                "[2026-08-17T00:00:00.000Z] [magic-context] disabled due to conflicts: OpenCode auto-compaction is enabled\n",
            );
            releaseRetry.resolve();
            await readiness;
            expect(toolAttempts).toBe(0);
            expect(providerAttempts).toBe(1);
        } finally {
            fetchProbe.mockRestore();
            retry.mockRestore();
            releaseRetry.resolve();
        }
    }, 60_000);

    it("ignores conflict-disable verdicts written before the current boot", async () => {
        const pluginLogPath = newPluginLogPath();
        writeFileSync(
            pluginLogPath,
            "[2026-08-16T00:00:00.000Z] [magic-context] disabled due to conflicts: stale boot\n",
        );
        const pluginLogStartOffset = statSync(pluginLogPath).size;
        server = Bun.serve({
            port: 0,
            fetch(request) {
                const requestUrl = new URL(request.url);
                if (requestUrl.pathname === "/session") return Response.json([]);
                if (requestUrl.pathname === "/config/providers") return readyProviderConfig();
                return new Response(null, { status: 404 });
            },
        });

        await expect(
            waitForReady(
                `http://127.0.0.1:${server.port}`,
                "/isolated/workdir",
                20,
                {
                    expectedMagicContextState: "conflict-disabled",
                    pluginLogPath,
                    pluginLogStartOffset,
                },
            ),
        ).rejects.toThrow("Magic Context conflict-disable verdict is not ready");
    });
});
