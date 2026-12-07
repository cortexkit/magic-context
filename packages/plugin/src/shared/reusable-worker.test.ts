import { afterEach, describe, expect, jest, spyOn, test } from "bun:test";
import { spawnSync } from "node:child_process";
import { once } from "node:events";
import { readFileSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { fileURLToPath } from "node:url";
import { MessageChannel, Worker } from "node:worker_threads";
import { createReusableWorkerScope, reuseWorker } from "./reusable-worker";
import { withTestTempDir } from "./test-temp-dir";

const entry = new URL("./reusable-worker.fixture.ts", import.meta.url);
let key = 0;
function start(path: string, input: Record<string, unknown> = {}, idleMs = 60_000) {
    return reuseWorker(entry, { workerData: { path, ...input } }, idleMs);
}
async function result(worker: Worker) {
    const reply = once(worker, "message");
    const exit = once(worker, "exit");
    const [message] = await reply;
    await exit;
    return message as { threadId: number; value?: string };
}

describe("reusable job workers", () => {
    afterEach(() => jest.useRealTimers());

    test("reuses a thread but gives each job fresh input and port state", async () => {
        const path = `reuse-${++key}`;
        const first = await result(start(path, { value: "first" }));
        const second = await result(start(path, { value: "second" }));
        expect(second.threadId).toBe(first.threadId);
        expect(second.value).toBe("second");
    });

    test("a scoped reader reuses one thread and joins its exit on stop", async () => {
        const scope = createReusableWorkerScope();
        try {
            const first = await result(scope.reuse(entry, { workerData: { path: "source-a" } }));
            const held = scope.reuse(entry, {
                workerData: { path: "source-b", hang: true, acknowledgeHang: true },
            });
            const events: string[] = [];
            held.once("exit", () => events.push("exit"));
            const [reply] = await once(held, "message");
            expect(reply).toEqual({ threadId: first.threadId, hanging: true });
            await scope.stop();
            events.push("stop complete");
            expect(events).toEqual(["exit", "stop complete"]);
            expect(() => scope.reuse(entry, {})).toThrow("worker scope is stopped");
        } finally {
            await scope.stop();
        }
    });

    test("a scoped reader replaces an idle worker before exit and joins both on stop", async () => {
        jest.useFakeTimers({ doNotFake: ["setImmediate"] });
        const scope = createReusableWorkerScope();
        const terminate = Worker.prototype.terminate;
        const release = Promise.withResolvers<void>();
        let retiring: Worker | undefined;
        let oldExit: Promise<unknown> | undefined;
        const replacementExit = Promise.withResolvers<void>();
        const end = spyOn(Worker.prototype, "terminate").mockImplementation(function (
            this: Worker,
        ) {
            if (!retiring) {
                retiring = this;
                oldExit = once(this, "exit");
                return release.promise.then(() => terminate.call(this));
            }
            if (this === retiring) return release.promise.then(() => 0);
            this.once("exit", replacementExit.resolve);
            return terminate.call(this);
        });
        try {
            const run = () => result(scope.reuse(entry, { workerData: { value: "read" } }));
            const first = await run();
            jest.advanceTimersByTime(60_000);
            expect(retiring?.threadId).toBe(first.threadId);
            const next = await run();
            expect(next.threadId).not.toBe(first.threadId);
            expect(next.value).toBe("read");

            const order: string[] = [];
            const exited = oldExit?.then(() => order.push("old exit"));
            const stopped = scope.stop().then(() => order.push("stopped"));
            await replacementExit.promise;
            release.resolve();
            await Promise.all([exited, stopped]);
            expect(order).toEqual(["old exit", "stopped"]);
        } finally {
            release.resolve();
            end.mockRestore();
            await scope.stop();
            await oldExit;
        }
    });

    test("replaces a crashed worker and fails its job", async () => {
        const path = `crash-${++key}`;
        const first = await result(start(path));
        const crashed = start(path, { crash: true });
        const error = new Promise<Error>((resolve) => crashed.once("error", resolve));
        const exit = new Promise<void>((resolve) => crashed.once("exit", () => resolve()));
        expect((await error).message).toContain("injected worker crash");
        await exit;
        const next = await result(start(path));
        expect(next.threadId).not.toBe(first.threadId);
    });

    test("terminates a hung job and replaces its thread", async () => {
        const path = `hang-${++key}`;
        const first = await result(start(path));
        const hung = start(path, { hang: true, acknowledgeHang: true });
        try {
            const [reply] = await once(hung, "message");
            expect(reply).toEqual({ threadId: first.threadId, hanging: true });
        } finally {
            await hung.terminate();
        }
        const next = await result(start(path));
        expect(next.threadId).not.toBe(first.threadId);
    });

    test("shuts the thread down after its idle lifetime", async () => {
        jest.useFakeTimers({ doNotFake: ["setImmediate"] });
        const path = `idle-${++key}`;
        const first = await result(start(path, {}, 20));
        jest.advanceTimersByTime(19);
        expect((await result(start(path, {}, 20))).threadId).toBe(first.threadId);
        jest.advanceTimersByTime(20);
        const next = await result(start(path, {}, 20));
        expect(next.threadId).not.toBe(first.threadId);
        jest.advanceTimersByTime(20);
    });

    test("rejects late replies from a released job", async () => {
        const path = `late-${++key}`;
        const prior = start(path, { late: true });
        const oldReplies: unknown[] = [];
        prior.on("message", (reply) => oldReplies.push(reply));
        const first = await result(prior);
        const next = start(path, { deliverLate: true, value: "next" });
        const replies: unknown[] = [];
        next.on("message", (reply) => replies.push(reply));
        // The fixture sends both stale packets before acknowledging the next job.
        const nextReply = await result(next);
        expect(nextReply).toEqual({ threadId: first.threadId, value: "next" });
        expect(oldReplies).toHaveLength(1);
        expect(replies).toEqual([nextReply]);
        expect(first.threadId).toBeGreaterThan(0);
    });

    test("queues concurrent jobs without sharing job input", async () => {
        const path = `queue-${++key}`;
        const [a, b] = await Promise.all([
            result(start(path, { value: "a" })),
            result(start(path, { value: "b" })),
        ]);
        expect(a.threadId).toBe(b.threadId);
        expect([a.value, b.value]).toEqual(["a", "b"]);
    });

    test("a scoped worker starts queued jobs in arrival order", async () => {
        const scope = createReusableWorkerScope();
        try {
            const shared = new SharedArrayBuffer(4);
            const held = scope.reuse(entry, { workerData: { shared } });
            const [reply] = await once(held, "message");
            expect(reply.shared).toBe(0);
            const heldExit = once(held, "exit");
            const order: string[] = [];
            const enqueue = (value: string) => {
                const job = scope.reuse(entry, { workerData: { value } });
                job.once("message", (message) => order.push(message.value));
                return once(job, "exit");
            };
            const first = enqueue("first");
            const second = enqueue("second");
            held.postMessage({ read: true });
            await Promise.all([heldExit, first, second]);
            expect(order).toEqual(["first", "second"]);
        } finally {
            await scope.stop();
        }
    });

    test("a crash does not fail a queued job that never entered the thread", async () => {
        const path = `queued-crash-${++key}`;
        const crashed = start(path, { crash: true });
        crashed.on("error", () => {});
        const next = await result(start(path, { value: "unstarted" }));
        expect(next.value).toBe("unstarted");
    });

    test("keeps different database paths in separate threads", async () => {
        const a = await result(start(`db-a-${++key}`));
        const b = await result(start(`db-b-${++key}`));
        expect(a.threadId).not.toBe(b.threadId);
    });

    test("copies a job's input before dispatch", async () => {
        const data = { path: `copy-${++key}`, value: "submitted" };
        const job = reuseWorker(entry, { workerData: data });
        data.value = "changed after submission";
        expect((await result(job)).value).toBe("submitted");
    });

    test("job input keeps shared coordination live in both directions", async () => {
        const state = new Int32Array(new SharedArrayBuffer(4));
        Atomics.store(state, 0, 1);
        const worker = start(`shared-${++key}`, { shared: state.buffer });
        const first = once(worker, "message");
        const exit = once(worker, "exit");
        expect((await first)[0].shared).toBe(1);
        const changed = once(worker, "message");
        Atomics.store(state, 0, 7);
        worker.postMessage({ read: true });
        expect((await changed)[0].shared).toBe(7);
        await exit;
        expect(Atomics.load(state, 0)).toBe(8);
    });

    test("a nonzero job exit fails the lease and replaces the thread", async () => {
        const path = `exit-code-${++key}`;
        const first = await result(start(path));
        const failed = start(path, { exitCode: true });
        expect((await once(failed, "exit"))[0]).toBe(1);
        expect((await result(start(path))).threadId).not.toBe(first.threadId);
    });

    test("process shutdown releases queued jobs without starting a replacement worker", async () => {
        const path = `shutdown-${++key}`;
        await result(start(path));
        const active = start(path, { hang: true });
        const queued = start(path, { value: "must not run during shutdown" });
        const replies: unknown[] = [];
        queued.on("message", (message) => replies.push(message));
        const activeExit = once(active, "exit");
        const queuedExit = once(queued, "exit");
        await Promise.resolve();

        // Invoke only the registry's callback: emitting process exit would also
        // tear down Bun's test runner before it could check the queued lease.
        const abortAll = process.listeners("exit").find((listener) => listener.name === "abortAll");
        expect(abortAll).toBeDefined();
        abortAll!();

        await activeExit;
        await queuedExit;
        expect(replies).toEqual([]);
    });

    test("a file ending with queued jobs cannot interrupt the next parallel file", () => {
        withTestTempDir("reusable-worker-files-", (dir) => {
            const outcomes = join(dir, "outcomes.jsonl");
            const owner = join(dir, "owner-started");
            writeFileSync(outcomes, "");
            // The single Bun worker visits both files, but it need not visit them
            // in filename order. The first file to run takes the owner role.
            const fixture = `import { expect, test } from "bun:test";
import { appendFileSync, existsSync, readFileSync, writeFileSync } from "node:fs";
import { reuseWorker } from ${JSON.stringify(new URL("./reusable-worker.ts", import.meta.url).href)};
const owner = ${JSON.stringify(owner)};
if (!existsSync(owner)) {
    test("owner finishes with queued work", async () => {
        writeFileSync(owner, "");
        const entry = new URL(${JSON.stringify(entry.href)});
        const active = reuseWorker(entry, { workerData: { path: "file-exit", hang: true } });
        active.on("error", () => {});
        for (let id = 0; id < 3; id++) {
            const queued = reuseWorker(entry, { workerData: { path: "file-exit", value: "queued" } });
            let replied = false;
            let failed = false;
            queued.on("message", () => { replied = true; });
            queued.on("error", () => { failed = true; });
            queued.on("exit", code => appendFileSync(${JSON.stringify(outcomes)}, JSON.stringify({
                id, outcome: code === 0 && replied && !failed ? "completed" : "failed",
            }) + "\\n"));
        }
        await Promise.resolve();
    });
} else {
    test("still registers after every queued client settles once", () => {
        const outcomes = readFileSync(${JSON.stringify(outcomes)}, "utf8").trim().split("\\n").filter(Boolean).map(line => JSON.parse(line));
        expect(outcomes).toHaveLength(3);
        for (let id = 0; id < 3; id++) {
            const client = outcomes.filter(outcome => outcome.id === id);
            expect(client).toHaveLength(1);
            expect(["completed", "failed"]).toContain(client[0].outcome);
        }
    });
}`;
            for (const name of ["a.test.ts", "b.test.ts"]) writeFileSync(join(dir, name), fixture);
            // The real preload owns file teardown. Bun may discard a bare file's
            // callbacks without notifying its workers' clients during VM teardown.
            const child = spawnSync(
                process.execPath,
                [
                    "test",
                    "--parallel=1",
                    "--preload",
                    fileURLToPath(new URL("../../test-preload.ts", import.meta.url)),
                    dir,
                ],
                { cwd: dir, encoding: "utf8", timeout: 5_000, windowsHide: true },
            );
            const output = child.stdout + child.stderr;
            expect(output).toContain("2 pass");
            expect(output).toContain("0 fail");
            expect(output).toContain("(pass) owner finishes with queued work");
            expect(output).toContain(
                "(pass) still registers after every queued client settles once",
            );
            expect(output).not.toContain("Unhandled error");
            expect(child.status).toBe(0);
            const settled = readFileSync(outcomes, "utf8").trim().split("\n").filter(Boolean);
            expect(settled).toHaveLength(3);
        });
    }, 10_000);

    test("replacement construction failure settles every queued client exactly once", async () => {
        const path = `replacement-failure-${++key}`;
        const { port1, port2 } = new MessageChannel();
        try {
            const crashed = reuseWorker(entry, {
                workerData: { path, crash: true },
                transferList: [port1],
            });
            crashed.on("error", () => {});
            const clients = [start(path), start(path)].map((worker) => {
                const errors: unknown[] = [];
                const exits: number[] = [];
                worker.on("error", (error) => errors.push(error));
                const done = new Promise<void>((resolve) =>
                    worker.on("exit", (code) => {
                        exits.push(code);
                        resolve();
                    }),
                );
                return { errors, exits, done };
            });
            await Promise.all(clients.map((client) => client.done));
            await new Promise((resolve) => setImmediate(resolve));
            for (const client of clients) {
                expect(client.errors).toHaveLength(1);
                expect(client.exits).toEqual([1]);
            }
        } finally {
            port2.close();
        }
    });
});
