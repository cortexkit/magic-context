import { afterEach, describe, expect, jest, spyOn, test } from "bun:test";
import { spawnSync } from "node:child_process";
import { existsSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { Worker } from "node:worker_threads";
import { getHarness } from "../../../shared/harness";
import {
    __resetStoragePrivatePermissionEnforcementForTests,
    setStoragePrivatePermissionEnforcement,
} from "../../../shared/storage-permissions";
import { cleanupTestTempDir, createTestTempDirFromPath } from "../../../shared/test-temp-dir";
import {
    __resetLocalEmbeddingForTests,
    __setLocalEmbeddingTestHooks,
    getLocalEmbeddingNativeMemoryStats,
    LocalEmbeddingProvider,
    resolveLocalEmbeddingWorkerRuntime,
} from "./embedding-local";
import { EmbeddingWorkerClient, type EmbeddingWorkerReply } from "./embedding-worker-client";
import { hostTurn, observeEmbeddingOwners, track } from "./embedding-worker-observer.fixture";

afterEach(() => {
    __resetLocalEmbeddingForTests();
    __resetStoragePrivatePermissionEnforcementForTests();
});

const entry = new URL("./embedding-worker.fixture.ts", import.meta.url);

function providerWithScriptedWorker(onEmbed: (reject: (reason: string) => void) => void) {
    const lines: string[] = [];
    __setLocalEmbeddingTestHooks({
        workerFactory: (data) =>
            new EmbeddingWorkerClient(data, entry, undefined, async () => true),
        log: (line) => lines.push(line),
        modelCacheDir: () => join(import.meta.dir, "nonexistent-fixture-models"),
    });
    const postMessage = Worker.prototype.postMessage;
    // Script the replies at dispatch so both outcomes use the real client's
    // pending requests and abort listener without waiting for inference.
    const send = spyOn(Worker.prototype, "postMessage").mockImplementation(function (
        this: Worker,
        message: { stop?: true; cancel?: number; id: number; texts?: string[] },
        transferList,
    ) {
        if (message.stop) return postMessage.call(this, message, transferList);
        if (message.cancel !== undefined) {
            this.emit("message", { id: message.cancel, loaded: false });
            return;
        }
        const reply = (fields: Omit<EmbeddingWorkerReply, "id">) =>
            this.emit("message", { id: message.id, ...fields });
        if (message.texts) {
            onEmbed((error) => reply({ loaded: false, error }));
        } else {
            reply({
                loaded: true,
                stats: {
                    loaded: true,
                    providerCount: 1,
                    models: [],
                    runtimes: ["wasm"],
                    modelCacheBytes: 0,
                    rssDeltaAtLoad: 100,
                    externalDeltaAtLoad: 50,
                    arrayBuffersDeltaAtLoad: 20,
                },
            });
        }
    });
    const provider = new LocalEmbeddingProvider();
    return {
        provider,
        failureLogs: () => lines.filter((line) => line.includes("embedding worker failed")),
        async cleanup() {
            send.mockRestore();
            await provider.dispose();
        },
    };
}

async function cleanupObservedClient(
    client: EmbeddingWorkerClient,
    owners: ReturnType<typeof observeEmbeddingOwners>,
) {
    try {
        await owners.cleanup();
        await client.dispose();
    } finally {
        jest.useRealTimers();
    }
}

describe("embedding worker transport", () => {
    for (const transport of ["thread", "child"] as const) {
        const inProcess = async () => transport === "thread";
        test(`${transport} cancel skips queued inference without stopping the worker`, async () => {
            const client = new EmbeddingWorkerClient(
                { cancellationProbe: true },
                entry,
                3000,
                inProcess,
            );
            const controller = new AbortController();
            try {
                await client.request();
                const first = client.request(["hold"]);
                const cancelled = client.request(["skip"], controller.signal);
                const third = client.request(["third"]);
                // Let the client dispatch all three requests before sending the cancel.
                await new Promise<void>((resolve) => setImmediate(resolve));
                controller.abort();
                await expect(cancelled).rejects.toThrow("embedding request aborted");

                const replies = await Promise.all([first, third, client.request(["release"])]);
                expect(replies.map((reply) => reply.vectors?.[0]?.[0])).toEqual([1, 2, 3]);
            } finally {
                await client.dispose();
            }
        });

        test(`${transport} idle shutdown releases the owner and restarts with identical vector bytes`, async () => {
            jest.useFakeTimers({ doNotFake: ["setImmediate"] });
            const owners = observeEmbeddingOwners();
            const client = new EmbeddingWorkerClient({}, entry, undefined, inProcess, 80);
            try {
                const before = await client.request(["special-floats", "hello", "pid"]);
                const pid = before.vectors![2]![0]!;
                const original = owners.owner();
                jest.advanceTimersByTime(79);
                expect(client.isRunning()).toBe(true);
                jest.advanceTimersByTime(1);
                expect(client.isRunning()).toBe(false);
                await original.exit;
                const after = await client.request(["special-floats", "hello", "pid"]);
                expect(owners.owner(1).handle).not.toBe(original.handle);
                expect(after.loaded).toBe(true);
                for (const index of [0, 1]) {
                    expect(Buffer.from(after.vectors![index]!.buffer)).toEqual(
                        Buffer.from(before.vectors![index]!.buffer),
                    );
                }
                if (transport === "child") expect(after.vectors![2]![0]).not.toBe(pid);
            } finally {
                await cleanupObservedClient(client, owners);
            }
        });

        test(`${transport} requests racing idle shutdown complete on either owner`, async () => {
            jest.useFakeTimers({ doNotFake: ["setImmediate"] });
            const owners = observeEmbeddingOwners();
            const client = new EmbeddingWorkerClient(
                { holdExit: true },
                entry,
                undefined,
                inProcess,
                80,
            );
            try {
                await client.request();
                const original = owners.owner();
                jest.advanceTimersByTime(79);
                const before = track(client.request(["hold-inference"]));
                await original.waitFor("inference-entered");
                // Sender wins: crossing the old deadline cannot stop the busy owner.
                jest.advanceTimersByTime(1);
                expect(client.isRunning()).toBe(true);
                original.release("finish-inference");
                expect((await before.promise).vectors?.[0]?.[0]).toBe("hold-inference".length);
                // Idle callback wins: a request can run on a new owner while
                // the previous owner is still completing teardown.
                jest.advanceTimersByTime(80);
                expect(client.isRunning()).toBe(false);
                await original.waitFor("stopped");
                expect((await client.request(["at deadline"])).vectors?.[0]?.[0]).toBe(11);
                expect(original.exited()).toBe(false);
                expect(owners.owner(1).handle).not.toBe(original.handle);
                original.release("exit");
                await original.exit;
            } finally {
                await cleanupObservedClient(client, owners);
            }
        });
    }

    test("concurrent startup prepares telemetry once and disposal prevents a late worker", async () => {
        let ready!: (value: boolean) => void;
        let preparations = 0;
        const preparation = new Promise<boolean>((resolve) => {
            ready = resolve;
        });
        const client = new EmbeddingWorkerClient({}, entry, undefined, () => {
            preparations++;
            return preparation;
        });
        const requests = Promise.allSettled([client.request(), client.request()]);
        const disposed = client.dispose();
        ready(true);
        const results = await requests;
        await disposed;
        expect(preparations).toBe(1);
        expect(results.every((result) => result.status === "rejected")).toBe(true);
        expect(client.isRunning()).toBe(false);
    });
    test.skipIf(process.platform !== "linux" || !existsSync("/usr/include/node/node_api.h"))(
        "native getenv sees telemetry disabled before the model worker initializes",
        async () => {
            const dir = createTestTempDirFromPath(join(tmpdir(), "ort-getenv-"));
            const addon = join(dir, "probe.node");
            const build = spawnSync(
                "cc",
                [
                    "-shared",
                    "-fPIC",
                    "-I/usr/include/node",
                    new URL(
                        "../../../../../../scripts/fixtures/onnx-telemetry-probe.c",
                        import.meta.url,
                    ).pathname,
                    "-ldl",
                    "-o",
                    addon,
                ],
                { windowsHide: true },
            );
            try {
                expect(build.status, build.stderr.toString()).toBe(0);
                const script = `import { EmbeddingWorkerClient } from ${JSON.stringify(new URL("./embedding-worker-client.ts", import.meta.url).pathname)};
                    const client = new EmbeddingWorkerClient({probeAddon:${JSON.stringify(addon)}}, new URL(${JSON.stringify(entry.href)}));
                    try {
                        const reply = await client.request(["native-env", "pid"]);
                        console.log(JSON.stringify({native:reply.vectors?.[0]?.[0], workerPid:reply.vectors?.[1]?.[0], hostPid:process.pid}));
                    } finally { await client.dispose(); }`;
                const child = Bun.spawn([process.execPath, "-e", script], {
                    windowsHide: true,
                    env: { ...process.env, ORT_DISABLE_TELEMETRY: "0" },
                    stdout: "pipe",
                    stderr: "pipe",
                });
                const stdout = await new Response(child.stdout).text();
                const stderr = await new Response(child.stderr).text();
                expect(await child.exited, stderr).toBe(0);
                const result = JSON.parse(stdout);
                expect(result.native).toBe(1);
                expect(result.workerPid).toBe(result.hostPid);
            } finally {
                cleanupTestTempDir(dir);
            }
        },
    );
    test("worker inherits the resolved model cache, harness and trusted-group permission policy", async () => {
        let captured: Record<string, unknown> | undefined;
        setStoragePrivatePermissionEnforcement(false);
        __setLocalEmbeddingTestHooks({
            modelCacheDir: () => "/throwaway/custom-model-cache",
            workerFactory: (data) => {
                captured = data;
                return new EmbeddingWorkerClient(data, entry);
            },
        });
        const provider = new LocalEmbeddingProvider();
        expect(captured?.modelCacheDir).toBe("/throwaway/custom-model-cache");
        expect(captured?.harness).toBe(getHarness());
        expect(captured?.enforcePrivateStoragePermissions).toBe(false);
        await provider.dispose();
    });
    test("provider reports worker crashes and recovers lazily without changing its interface", async () => {
        __setLocalEmbeddingTestHooks({
            workerFactory: (data) => new EmbeddingWorkerClient(data, entry),
            log: () => {},
        });
        const provider = new LocalEmbeddingProvider();
        try {
            expect(await provider.embed("crash")).toBeNull();
            expect(provider.getLastFailureReason()?.reason).toContain("exited (7)");
            expect(provider.isLoaded()).toBe(false);
            expect(Array.from((await provider.embed("recovered"))!)).toEqual([9, 0.125, -0.25]);
            expect(provider.isLoaded()).toBe(true);
            expect(provider.getLastFailureReason()).toBeNull();
        } finally {
            await provider.dispose();
        }
    });

    test("in-flight caller abort preserves the loaded embedding worker without recording a failure", async () => {
        const controller = new AbortController();
        const dispatched = Promise.withResolvers<void>();
        const { provider, failureLogs, cleanup } = providerWithScriptedWorker(dispatched.resolve);
        try {
            expect(await provider.initialize()).toBe(true);
            const stats = getLocalEmbeddingNativeMemoryStats();
            expect(stats.providerCount).toBe(1);
            const result = provider.embedBatch(["first query", "second query"], controller.signal);
            await dispatched.promise;
            controller.abort();

            expect(await result).toEqual([null, null]);
            expect({
                loaded: provider.isLoaded(),
                failure: provider.getLastFailureReason(),
                stats: getLocalEmbeddingNativeMemoryStats(),
                logs: failureLogs(),
            }).toEqual({ loaded: true, failure: null, stats, logs: [] });
        } finally {
            await cleanup();
        }
    });

    test("a worker rejection still records a failure if the caller aborts before the catch runs", async () => {
        const controller = new AbortController();
        const { provider, failureLogs, cleanup } = providerWithScriptedWorker((reject) => {
            reject("fixture inference failed");
            controller.abort();
        });
        try {
            expect(await provider.initialize()).toBe(true);
            expect(getLocalEmbeddingNativeMemoryStats().providerCount).toBe(1);

            expect(await provider.embed("query", controller.signal)).toBeNull();
            expect(controller.signal.aborted).toBe(true);
            expect(provider.isLoaded()).toBe(false);
            expect(provider.getLastFailureReason()?.reason).toBe(
                "the local embedding runtime failed: fixture inference failed",
            );
            expect(getLocalEmbeddingNativeMemoryStats().providerCount).toBe(0);
            expect(failureLogs()).toEqual(["[magic-context] embedding worker failed:"]);
        } finally {
            await cleanup();
        }
    });

    test("old Bun worker teardown protection also overrides explicit native", () => {
        expect(
            resolveLocalEmbeddingWorkerRuntime("native", {
                isBun: true,
                isElectron: false,
                bunVersion: "1.3.14",
            }),
        ).toBe("wasm");
        expect(
            resolveLocalEmbeddingWorkerRuntime("native", {
                isBun: true,
                isElectron: false,
                bunVersion: "1.4.0",
            }),
        ).toBe("native");
        expect(
            resolveLocalEmbeddingWorkerRuntime("native", { isBun: false, isElectron: false }),
        ).toBe("native");
    });
    test("host timers remain responsive during a synchronous large batch", async () => {
        const blockedCall = new Int32Array(new SharedArrayBuffer(4));
        const release = () => {
            Atomics.store(blockedCall, 0, 1);
            Atomics.notify(blockedCall, 0);
        };
        const owners = observeEmbeddingOwners();
        const client = new EmbeddingWorkerClient(
            { blockedCall },
            entry,
            undefined,
            async () => true,
        );
        try {
            await client.request();
            const batch = [
                "block-inference",
                ...Array.from({ length: 127 }, () => "embedding input"),
            ];
            const request = track(client.request(batch));
            const entered = await Promise.race([
                owners
                    .owner()
                    .waitFor("inference-entered")
                    .then(() => true),
                request.promise.then(() => false),
            ]);
            expect(entered).toBe(true);
            // Only the host can release the synchronous call. A host turn before
            // doing so shows that inference did not block the caller's event loop.
            await hostTurn();
            expect(request.settled()).toBe(false);
            release();
            expect((await request.promise).vectors).toHaveLength(128);
        } finally {
            release();
            await client.dispose();
            await owners.cleanup();
        }
    });

    test("transferred vectors preserve float32 bits", async () => {
        const client = new EmbeddingWorkerClient({}, entry);
        try {
            const result = await client.request(["hello", "world!"]);
            expect(result.vectors?.map((vector) => Array.from(vector ?? []))).toEqual([
                [5, 0.125, -0.25],
                [6, 0.125, -0.25],
            ]);
            expect(result.vectors?.[0]).toBeInstanceOf(Float32Array);
            const special = (await client.request(["special-floats"])).vectors?.[0];
            expect(Object.is(special?.[0], -0)).toBe(true);
            expect(Number.isNaN(special?.[1])).toBe(true);
            expect(special?.[2]).toBe(Infinity);
            expect(special?.[3]).toBe(-Infinity);
        } finally {
            await client.dispose();
        }
    });

    test("worker crash rejects outstanding requests and a later request recovers", async () => {
        const client = new EmbeddingWorkerClient({}, entry);
        try {
            await expect(client.request(["crash"])).rejects.toThrow("embedding worker exited (7)");
            expect((await client.request(["recovered"])).vectors?.[0]?.[0]).toBe(9);
        } finally {
            await client.dispose();
        }
    });

    test("killed subprocess rejects every in-flight request and restarts lazily", async () => {
        const client = new EmbeddingWorkerClient({}, entry, undefined, async () => false);
        try {
            const pid = (await client.request(["pid"])).vectors?.[0]?.[0];
            expect(pid).toBeDefined();
            const requests = [client.request(["hang-a"]), client.request(["hang-b"])];
            const settled = Promise.allSettled(requests);
            process.kill(pid!, "SIGKILL");
            for (const result of await settled) {
                expect(result.status).toBe("rejected");
                if (result.status === "rejected") {
                    expect(String(result.reason)).toContain("embedding worker exited (SIGKILL)");
                }
            }
            expect((await client.request(["recovered"])).vectors?.[0]?.[0]).toBe(9);
        } finally {
            await client.dispose();
        }
    });

    test("unresponsive worker times out all pending callers and restarts on the next request", async () => {
        jest.useFakeTimers({ doNotFake: ["setImmediate"] });
        const owners = observeEmbeddingOwners();
        const client = new EmbeddingWorkerClient(
            { observeRequests: true },
            entry,
            1000,
            async () => true,
            undefined,
            {
                stopGraceMs: 200,
                log: () => {},
            },
        );
        try {
            await client.request();
            const original = owners.owner();
            const requests = track(
                Promise.allSettled([client.request(["hang-a"]), client.request(["hang-b"])]),
            );
            await Promise.all([original.waitFor("hang-a"), original.waitFor("received:hang-b")]);
            jest.advanceTimersByTime(999);
            expect(client.isRunning()).toBe(true);
            jest.advanceTimersByTime(1);
            await hostTurn();
            expect(requests.settled()).toBe(true);
            for (const result of await requests.promise) {
                expect(result).toEqual({
                    status: "rejected",
                    reason: new Error("embedding worker request timed out"),
                });
            }
            await original.waitFor("stopping");
            jest.advanceTimersByTime(200);
            await original.exit;
            expect((await client.request(["recovered"])).vectors?.[0]?.[0]).toBe(9);
            expect(owners.owner(1).handle).not.toBe(original.handle);
        } finally {
            await cleanupObservedClient(client, owners);
        }
    });

    test("aborted caller settles without waiting for inference", async () => {
        const client = new EmbeddingWorkerClient({}, entry);
        const controller = new AbortController();
        try {
            const request = client.request(["slow"], controller.signal);
            controller.abort();
            await expect(request).rejects.toThrow("aborted");
        } finally {
            await client.dispose();
        }
    });

    test("idle worker does not prevent clean process exit", async () => {
        const script = `import { EmbeddingWorkerClient } from ${JSON.stringify(new URL("./embedding-worker-client.ts", import.meta.url).pathname)};
            const client = new EmbeddingWorkerClient({}, new URL(${JSON.stringify(entry.href)}), undefined, async () => true);
            await client.request(["exit"]);
            console.log("request completed");`;
        const child = Bun.spawn([process.execPath, "-e", script], {
            stdout: "pipe",
            stderr: "pipe",
            windowsHide: true,
        });
        const timeout = setTimeout(() => child.kill("SIGKILL"), 20_000);
        try {
            const [stdout, stderr, status] = await Promise.all([
                new Response(child.stdout).text(),
                new Response(child.stderr).text(),
                child.exited,
            ]);
            expect(stdout.trim()).toBe("request completed");
            expect(
                status,
                `child did not exit cleanly (idle worker may still be ref'd): ${stderr}`,
            ).toBe(0);
        } finally {
            clearTimeout(timeout);
        }
    }, 30_000);
});
