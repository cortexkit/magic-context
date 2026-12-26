import { afterEach, describe, expect, it, mock, spyOn } from "bun:test";
import { createHash } from "node:crypto";
import { readdirSync, readFileSync } from "node:fs";
import { SubcCallError } from "@cortexkit/subc-client";
import * as logger from "../../../shared/logger";
import {
    getSynapseEmbeddingRowMetadata,
    type SynapseClientLike,
    SynapseEmbeddingError,
    SynapseEmbeddingProvider,
} from "./embedding-synapse";

const fixtureDir = new URL("./__fixtures__/synapse-embed-result-v1/", import.meta.url);
const nextFixtureDir = new URL("./__fixtures__/synapse-embed-result-v1-20261226/", import.meta.url);
const fixtureFiles = readdirSync(fixtureDir).filter((file) => file.endsWith(".json"));

type WireRow = { id: string; vector: number[] };
type Sample = {
    request: { method: string; params: Record<string, unknown> };
    response: {
        code?: string;
        message?: string;
        result?: Record<string, unknown> & { vectors?: WireRow[] };
    };
};

function sample(name: string, fixtures = fixtureDir): Sample {
    return JSON.parse(readFileSync(new URL(`${name}.json`, fixtures), "utf8"));
}

function result(name: string, fixtures = fixtureDir): NonNullable<Sample["response"]["result"]> {
    const body = sample(name, fixtures).response.result;
    if (!body) throw new Error(`No result in ${name}`);
    return body;
}

function sha256(bytes: Uint8Array | string): string {
    return createHash("sha256").update(bytes).digest("hex");
}

const items = (sample("batch-job").request.params.items as { id: string; text: string }[]).map(
    (item) => ({ ...item, contentSha256: sha256(item.text) }),
);
const pagedJob = "job-paged-sample";
const finishedPages = ["done-page-0", "done-page-1", "done-page-2"];
const inline = result("batch-inline");

function batchFor(jobId: string, fixtures = fixtureDir): Sample["response"] {
    return { result: { ...result("batch-job", fixtures), job_id: jobId } };
}

function runningWithPageZero(): Sample["response"] {
    // Derived from running.json: page 1 is still unavailable after page 0 commits.
    return { result: { ...result("running"), pages_available: 1 } };
}

function captureSynapseLogs() {
    const spy = spyOn(logger, "log").mockImplementation(() => {});
    // Other tests may already have installed a shared logger spy.
    const start = spy.mock.calls.length;
    return () =>
        spy.mock.calls.slice(start).filter(([line]) => line.startsWith("[magic-context] Synapse "));
}
afterEach(() => mock.restore());

type Step =
    | string
    | Sample["response"]
    | Error
    | (() => Sample["response"] | Promise<Sample["response"]>);

function setup(
    batch: Step[],
    poll: Step[],
    options: {
        fixtures?: URL;
        pollTimeoutMs?: number;
        onSleep?: (signal?: AbortSignal) => Promise<void>;
    } = {},
) {
    const fixtures = options.fixtures ?? fixtureDir;
    const metadata = result("batch-inline", fixtures);
    const requests: { method: string; params: unknown; timeoutMs?: number }[] = [];
    const sleeps: number[] = [];
    let now = 0;
    let deadline: { at: number; controller: AbortController } | undefined;
    const advance = (ms: number) => {
        now += ms;
        if (deadline && now >= deadline.at) deadline.controller.abort();
    };
    const pollClock = {
        now: () => now,
        sleep: async (ms: number, signal?: AbortSignal) => {
            sleeps.push(ms);
            advance(ms);
            await options.onSleep?.(signal);
        },
        timeoutSignal: (ms: number) => {
            const controller = new AbortController();
            deadline = { at: now + ms, controller };
            return controller.signal;
        },
    };
    const client: SynapseClientLike = {
        async call<T>(
            _module: string,
            method: string,
            params?: unknown,
            callOptions?: { timeoutMs?: number },
        ) {
            requests.push({ method, params, timeoutMs: callOptions?.timeoutMs });
            const next = (method === "embed.batch" ? batch : poll).shift();
            if (next instanceof Error) throw next;
            if (next === undefined) {
                throw new SynapseEmbeddingError("schema_violation", `Unexpected ${method} call`);
            }
            const reply =
                typeof next === "string"
                    ? sample(next, fixtures).response
                    : typeof next === "function"
                      ? await next()
                      : next;
            if (reply.code) {
                throw Object.assign(
                    new SubcCallError("terminal", reply.message ?? reply.code, reply.code),
                    {
                        retry_after_ms: 0,
                    },
                );
            }
            return reply as T;
        },
        close() {},
    };
    const provider = new SynapseEmbeddingProvider({
        connectionFile: "fixture-only",
        projectRoot: "/repo",
        session: "synapse-result-test",
        metadata: {
            model: "test-minilm",
            fingerprint: metadata.fingerprint as string,
            table_epoch: metadata.table_epoch as number,
            dims: metadata.dims as number,
            laneIdentity: "fixture-only",
            max_tokens: 512,
            max_tokens_source: "worker_bucket",
        },
        clientFactory: async () => client,
        pollClock,
        pollTimeoutMs: options.pollTimeoutMs,
    });
    return {
        provider,
        requests,
        sleeps,
        advance,
        resultParams: () =>
            requests.filter(({ method }) => method === "embed.result").map(({ params }) => params),
    };
}

function params(jobId: string, ...pages: number[]) {
    return pages.map((page) => ({ job_id: jobId, page }));
}

function expectRowsFromFixtures(
    vectors: Map<string, Float32Array>,
    fixtures: URL,
    names: string[],
) {
    const wireRows = names.flatMap((name) => result(name, fixtures).vectors ?? []);
    expect([...vectors.keys()]).toEqual(wireRows.map(({ id }) => id));
    for (const { id, vector } of wireRows) {
        const actual = vectors.get(id);
        expect(actual?.[0]).toBe(Math.fround(vector[0] ?? 0));
        expect(actual).toEqual(Float32Array.from(vector));
    }
}

function expectRows(vectors: Map<string, Float32Array>, ...names: string[]) {
    expectRowsFromFixtures(vectors, fixtureDir, names);
}

describe("Synapse embed.result wire protocol", () => {
    it("matches every service fixture checksum", () => {
        expect(fixtureFiles).toHaveLength(14);
        const manifest = readFileSync(new URL("SHA256SUMS", fixtureDir), "utf8");
        const actual = fixtureFiles.map(
            (file) => `${sha256(readFileSync(new URL(file, fixtureDir)))}  ${file}`,
        );
        expect(actual.sort()).toEqual(manifest.trimEnd().split("\n").sort());
    });

    it("leaves the sampled inline batch request, rows and logs unchanged", async () => {
        const logs = captureSynapseLogs();
        const wire = setup(["batch-inline"], []);
        expectRows(await wire.provider.embedItems(items.slice(0, 1)), "batch-inline");
        expect(wire.requests).toEqual([
            {
                method: "embed.batch",
                params: {
                    items: [
                        { id: "a", text: "hello world", content_sha256: items[0]?.contentSha256 },
                    ],
                    request_key: "a8108339a66facc500cc201e0bc169ab27e9aef95e12d8159af8773088888a70",
                    purpose: "passage",
                    model: "test-minilm",
                    required_fingerprint: inline.fingerprint,
                    required_epoch: inline.table_epoch,
                    allow_equivalent: false,
                },
                timeoutMs: 120_000,
            },
        ]);
        expect(logs()).toEqual([]);
    });

    it("waits on queued and running statuses and advances past a committed running page", async () => {
        const wire = setup(
            ["batch-job"],
            [
                "queued",
                "running",
                "running-page-0",
                runningWithPageZero(),
                "done-page-1",
                "done-page-2",
            ],
        );
        const rows = await wire.provider.embedItems(items);
        expectRows(rows, ...finishedPages);
        expect(wire.resultParams()).toEqual(params(pagedJob, 0, 0, 0, 1, 1, 2));
        expect(wire.sleeps).toEqual([250, 500, 1000]);
    });

    it("reads finished pages from zero through page_count without an extra poll", async () => {
        const wire = setup(["batch-job"], [...finishedPages]);
        expectRows(await wire.provider.embedItems(items), ...finishedPages);
        expect(wire.resultParams()).toEqual(params(pagedJob, 0, 1, 2));
        expect(wire.sleeps).toEqual([]);
    });

    it("returns partial rows at the limit, keeps missing rows pending, and leaves the provider usable", async () => {
        const logs = captureSynapseLogs();
        const wire = setup(
            ["batch-job", "batch-job"],
            ["running-page-0", ...Array.from({ length: 6 }, runningWithPageZero), ...finishedPages],
            { pollTimeoutMs: 6200 },
        );
        const partial = await wire.provider.embedItems(items);
        expectRows(partial, "running-page-0");
        expect(items.filter(({ id }) => !partial.has(id)).map(({ id }) => id)).toEqual(["b", "c"]);
        expect(wire.resultParams()).toEqual(params(pagedJob, 0, 1, 1, 1, 1, 1, 1));
        expect(wire.sleeps).toEqual([250, 500, 1000, 2000, 2000, 450]);
        expect(wire.provider.getLastFailureReason()).toBeNull();
        expectRows(await wire.provider.embedItems(items), ...finishedPages);
        expect(
            wire.requests
                .filter(({ method }) => method === "embed.batch")
                .map(({ params }) => params),
        ).toEqual([wire.requests[0]?.params, wire.requests[0]?.params]);
        expect(wire.resultParams()).toEqual(params(pagedJob, 0, 1, 1, 1, 1, 1, 1, 0, 1, 2));
        expect(logs()).toEqual([
            [expect.stringMatching(/job-paged-sample.*state=running.*pages_read=1/)],
        ]);
    });

    it("classifies a failed-transient deadline like an embed.batch timeout", async () => {
        const logs = captureSynapseLogs();
        const job = "job-deadline-sample";
        const wire = setup([batchFor(job), "batch-inline"], ["failed-transient-deadline"]);
        expectRows(await wire.provider.embedItems(items));
        expect(wire.resultParams()).toEqual(params(job, 0));
        expect(wire.provider.getLastFailureReason()).toEqual({
            class: "transport_error",
            reason: "durable job execution TTL expired",
            retryable: true,
        });
        expect(logs()).toEqual([[expect.stringContaining("embed.batch failed: timeout")]]);
        expectRows(await wire.provider.embedItems(items.slice(0, 1)), "batch-inline");
    });

    it("keeps committed rows on a failed status that does not rethrow", async () => {
        const failure = {
            result: {
                ...result("failed-transient-deadline"),
                job_id: pagedJob,
                pages_available: 1,
            },
        };
        const wire = setup(["batch-job"], ["running-page-0", failure]);
        expectRows(await wire.provider.embedItems(items), "running-page-0");
        expect(wire.resultParams()).toEqual(params(pagedJob, 0, 1));
        expect(wire.provider.getLastFailureReason()).toMatchObject({ retryable: true });
    });

    it("reads retained pages before rethrowing a failed-permanent idempotency conflict", async () => {
        const logs = captureSynapseLogs();
        const job = "job-permanent-sample";
        // The failed job's three retained pages are represented by the same page bodies,
        // with its job ID and a nonterminal state so page 3 exposes the failed status.
        const retainedPages = finishedPages.map((name) => ({
            result: { ...result(name), job_id: job, state: "running" },
        }));
        const wire = setup([batchFor(job)], [...retainedPages, "failed-permanent"]);
        await expect(wire.provider.embedItems(items)).rejects.toMatchObject({
            code: "idempotency_conflict",
            permanent: true,
        });
        expect(wire.resultParams()).toEqual(params(job, 0, 1, 2, 3));
        expect(wire.provider.getLastFailureReason()).toMatchObject({
            class: "transport_error",
            retryable: false,
        });
        expect(logs()).toEqual([
            [expect.stringContaining("embed.batch failed: idempotency_conflict")],
        ]);
        expectRows(await wire.provider.embedItems(items));
        expect(wire.requests.filter(({ method }) => method === "embed.batch")).toHaveLength(1);
    });

    it.each([
        ["unknown-job", "job-never-issued"],
        ["expired-job", "job-deadline-sample"],
    ])("ends only the job on %s without retrying the channel error", async (name, job) => {
        const logs = captureSynapseLogs();
        const wire = setup([batchFor(job), "batch-inline"], [name]);
        expectRows(await wire.provider.embedItems(items));
        expect(wire.resultParams()).toEqual(params(job, 0));
        expect(wire.provider.getLastFailureReason()).toBeNull();
        expectRows(await wire.provider.embedItems(items.slice(0, 1)), "batch-inline");
        expect(logs()).toEqual([
            [expect.stringContaining(`job_id=${job} page=0 code=invalid_request`)],
        ]);
    });

    it("keeps committed rows when the channel returns page-out-of-range", async () => {
        const logs = captureSynapseLogs();
        const pageTwoStillRunning = { result: { ...result("done-page-2"), state: "running" } };
        const wire = setup(
            ["batch-job", "batch-inline"],
            [
                "running-page-0",
                { result: { ...result("done-page-1"), state: "running" } },
                pageTwoStillRunning,
                "page-out-of-range",
            ],
        );
        expectRows(await wire.provider.embedItems(items), ...finishedPages);
        expect(wire.resultParams()).toEqual(params(pagedJob, 0, 1, 2, 3));
        expect(wire.provider.getLastFailureReason()).toBeNull();
        expectRows(await wire.provider.embedItems(items.slice(0, 1)), "batch-inline");
        expect(logs()).toEqual([
            [expect.stringContaining(`job_id=${pagedJob} page=3 code=invalid_request`)],
        ]);
    });

    it("interrupts a status wait on caller abort and discards this job's rows", async () => {
        const controller = new AbortController();
        const logs = captureSynapseLogs();
        let interrupted = false;
        const wire = setup(["batch-job"], ["running-page-0", runningWithPageZero()], {
            onSleep: (signal) =>
                new Promise<void>((resolve, reject) => {
                    signal?.addEventListener(
                        "abort",
                        () => {
                            interrupted = true;
                            reject(signal.reason);
                        },
                        { once: true },
                    );
                    controller.abort();
                    if (!interrupted) resolve();
                }),
        });
        expectRows(await wire.provider.embedItems(items, controller.signal));
        expect(interrupted).toBe(true);
        expect(wire.sleeps).toEqual([250]);
        expect(wire.resultParams()).toEqual(params(pagedJob, 0, 1));
        expect(logs()).toEqual([]);
    });

    it.each([
        { result: { ...result("running"), state: "new-state" } },
        { result: { ...result("done-page-0"), page: 1 } },
        { result: { ...result("running"), state: "done" } },
        { result: { ...result("running"), vectors: [] } },
    ])("rejects a malformed page or status as schema_violation %#", async (reply) => {
        const wire = setup(["batch-job"], [reply]);
        await expect(wire.provider.embedItems(items)).rejects.toMatchObject({
            code: "schema_violation",
        });
        expect(wire.resultParams()).toEqual(params(pagedJob, 0));
    });

    it.each([
        ["fingerprint", "fp-other"],
        ["table_epoch", 999],
    ])("validates the %s on an intermediate page, before advancing", async (field, value) => {
        const wire = setup(
            ["batch-job"],
            [
                "done-page-0",
                { result: { ...result("done-page-1"), [field]: value } },
                "done-page-2",
            ],
        );
        expectRows(await wire.provider.embedItems(items), "done-page-0");
        expect(wire.resultParams()).toEqual(params(pagedJob, 0, 1));
        expect(wire.provider.getLastFailureReason()).toMatchObject({
            class: "substitution_rejected",
        });
    });

    it("resubmits once with the same request key after module restart and keeps each row once", async () => {
        const logs = captureSynapseLogs();
        const pageZero = result("done-page-0");
        // Distinguish the replay from the original so a Map overwrite cannot pass as deduplication.
        const replay = {
            result: {
                ...pageZero,
                vectors: pageZero.vectors?.map((row) => ({
                    ...row,
                    vector: row.vector.map(() => 0),
                })),
            },
        };
        const wire = setup(
            ["batch-job", "batch-job"],
            [
                "running-page-0",
                new SubcCallError("terminal", "module restarted", "module_restarted"),
                replay,
                "done-page-1",
                "done-page-2",
            ],
        );
        const rows = await wire.provider.embedItems(items);
        expectRows(rows, ...finishedPages);
        const first = rows.get("a");
        expect(first && getSynapseEmbeddingRowMetadata(first)?.effectiveTokens).toBe(2);
        expect(wire.resultParams()).toEqual(params(pagedJob, 0, 1, 0, 1, 2));
        expect(
            wire.requests
                .filter(({ method }) => method === "embed.batch")
                .map(({ params }) => params),
        ).toEqual([wire.requests[0]?.params, wire.requests[0]?.params]);
        expect(logs()).toEqual([]);
    });

    it("does not resubmit again after a second module restart", async () => {
        const restart = new SubcCallError("terminal", "module restarted", "module_restarted");
        const wire = setup(["batch-job", "batch-job"], ["running-page-0", restart, restart]);
        expectRows(await wire.provider.embedItems(items), "running-page-0");
        expect(wire.resultParams()).toEqual(params(pagedJob, 0, 1, 0));
        expect(wire.requests.filter(({ method }) => method === "embed.batch")).toHaveLength(2);
        expect(wire.provider.getLastFailureReason()).toMatchObject({ retryable: true });
    });

    it("bounds an in-flight poll and does not reset the job deadline on restart", async () => {
        const logs = captureSynapseLogs();
        const wire = setup(
            ["batch-job", "batch-job"],
            [
                "running-page-0",
                () => {
                    wire.advance(299_000);
                    throw new SubcCallError("terminal", "module restarted", "module_restarted");
                },
                () => {
                    const timeoutMs = wire.requests.at(-1)?.timeoutMs;
                    wire.advance(1_000);
                    // Stay in flight only when the request actually has the remaining budget.
                    return timeoutMs === 1_000
                        ? new Promise(() => {})
                        : sample("done-page-0").response;
                },
            ],
        );
        expectRows(await wire.provider.embedItems(items), "running-page-0");
        expect(wire.resultParams()).toEqual(params(pagedJob, 0, 1, 0));
        expect(wire.requests.at(-1)?.timeoutMs).toBe(1_000);
        expect(wire.provider.getLastFailureReason()).toBeNull();
        expect(logs()).toEqual([
            [expect.stringMatching(/job-paged-sample.*state=running.*pages_read=1/)],
        ]);
    }, 1000);
});

describe("Synapse next-engine embed.batch and embed.result wire protocol", () => {
    const options = { fixtures: nextFixtureDir };

    it("matches the upstream checksums of the copied samples", () => {
        const files = readdirSync(nextFixtureDir).filter((file) => file.endsWith(".json"));
        expect(files).toHaveLength(9);
        const manifest = readFileSync(new URL("SHA256SUMS", nextFixtureDir), "utf8")
            .trimEnd()
            .split("\n")
            .filter((line) => files.includes(line.split("  ")[1]));
        const actual = files.map(
            (file) => `${sha256(readFileSync(new URL(file, nextFixtureDir)))}  ${file}`,
        );
        expect(actual.sort()).toEqual(manifest.sort());
    });

    it("returns the same Float32 vectors from next-engine inline and paged decimals", async () => {
        const wire = setup(["batch-inline", "batch-job"], [...finishedPages], options);
        expectRows(await wire.provider.embedItems(items.slice(0, 1)), "batch-inline");
        const rows = await wire.provider.embedItems(items);
        expectRowsFromFixtures(rows, nextFixtureDir, finishedPages);
        for (const name of finishedPages) {
            for (const { id, vector } of result(name).vectors ?? []) {
                expect(rows.get(id)).toEqual(Float32Array.from(vector));
            }
        }
        expect(wire.resultParams()).toEqual(params(pagedJob, 0, 1, 2));
    });

    it("ends without an error when the next-engine page after the last is a done status", async () => {
        const logs = captureSynapseLogs();
        // The last page may be committed before the job status changes to done.
        const remainingRunningPages = finishedPages.slice(1).map((name) => ({
            result: { ...result(name, nextFixtureDir), state: "running" },
        }));
        const wire = setup(
            ["batch-job", "batch-inline"],
            ["running-page-0", ...remainingRunningPages, "page-after-last"],
            options,
        );
        expectRowsFromFixtures(
            await wire.provider.embedItems(items),
            nextFixtureDir,
            finishedPages,
        );
        expect(wire.resultParams()).toEqual(params(pagedJob, 0, 1, 2, 3));
        expect(wire.sleeps).toEqual([]);
        expect(wire.provider.getLastFailureReason()).toBeNull();
        expectRows(await wire.provider.embedItems(items.slice(0, 1)), "batch-inline");
        expect(logs()).toEqual([]);
    });

    it("does not treat an inconsistent done status as the page after the last", async () => {
        const status = (counts: { page_count?: number; pages_available: number }) => ({
            result: { ...result("page-after-last", nextFixtureDir), ...counts },
        });
        for (const poll of [
            ["running-page-0", status({ pages_available: 1 })],
            [status({ page_count: 0, pages_available: 0 })],
        ]) {
            const pages = [...poll.keys()];
            const wire = setup(["batch-job"], poll, options);
            await expect(wire.provider.embedItems(items)).rejects.toMatchObject({
                code: "schema_violation",
            });
            expect(wire.resultParams()).toEqual(params(pagedJob, ...pages));
        }
    });

    it("throws the next-engine inline idempotency conflict without polling or resubmitting", async () => {
        const wire = setup(["batch-key-conflict"], [], options);
        await expect(wire.provider.embedItems(items)).rejects.toMatchObject({
            code: "idempotency_conflict",
            permanent: true,
        });
        expect(wire.provider.getLastFailureReason()).toMatchObject({ retryable: false });
        expectRows(await wire.provider.embedItems(items));
        expect(wire.requests.map(({ method }) => method)).toEqual(["embed.batch"]);
    });

    it("keeps the next-engine damaged-artifact job failure permanent without rethrowing", async () => {
        const job = "job-permanent-sample";
        const wire = setup([batchFor(job, nextFixtureDir)], ["failed-permanent"], options);
        expectRows(await wire.provider.embedItems(items));
        expect(wire.resultParams()).toEqual(params(job, 0));
        expect(wire.provider.getLastFailureReason()).toEqual({
            class: "invalid_envelope",
            reason: "a file of the model is damaged",
            retryable: false,
        });
        expectRows(await wire.provider.embedItems(items));
        expect(wire.requests.map(({ method }) => method)).toEqual(["embed.batch", "embed.result"]);
    });
});
