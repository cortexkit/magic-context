import { describe, expect, it, jest } from "bun:test";
import { hostTurn } from "../../features/magic-context/memory/embedding-worker-observer.fixture";

import {
    type HiddenCompletionExecutor,
    HiddenCompletionRefusal,
    type HiddenRunHandle,
} from "./compartment-runner-types";
import { HistorianHostRunner, type HistorianHostRunnerDeps } from "./historian-host-runner";

/**
 * One queued historian run, claimed by two different hosts in turn.
 *
 * The claim carries the queuing request's per-attempt timeout
 * (`historian_timeout_ms`) next to its model chain and await budget, and the
 * claimant times each model with it rather than with its OWN `historian_timeout_ms`
 * (`attemptTimeoutMs`), exactly as the module's own lane uses the request's timeout.
 * This test claims the same run from a host configured with a short per-attempt
 * timeout and from one with none, lets the first model outlast the request's
 * timeout, and compares their terminal reports at the same deadline. It does so for a
 * completion executor that waits inside `attempt` (as the OpenCode 1 and OpenCode 2
 * hosts do) and for one that returns
 * from `attempt` at once and waits inside `collect`.
 *
 * A claim from a module that predates the field carries no timeout, and then each
 * claimant falls back to its own configuration.
 */

function claimOnlyModule(
    reports: string[],
    requestTimeoutMs: number | undefined,
): HistorianHostRunnerDeps["call"] {
    let claimed = false;
    return async ({ method, body }) => {
        switch (method) {
            case "historian.pending":
                return claimed
                    ? { ok: true, runs: [] }
                    : {
                          ok: true,
                          runs: [
                              {
                                  run_id: "run-1",
                                  session_id: "ses-1",
                                  chunk_fingerprint: "fp",
                                  prompt_bytes_len: 10,
                                  deadline_ms: Date.now() + 60_000,
                              },
                          ],
                      };
            case "historian.claim":
                claimed = true;
                return {
                    ok: true,
                    run_id: body.run_id,
                    session_id: "ses-1",
                    attempt: 1,
                    token: "token-1",
                    prompt: { system: "system", user: "user" },
                    // A hard timeout leaves the fallback unused: the caller's time is spent.
                    model_chain: ["prov/first", "prov/second"],
                    // The queuing request's wait: its own per-attempt timeout plus the
                    // module's recovery margin.
                    await_budget_ms: 2_000,
                    ...(requestTimeoutMs === undefined
                        ? {}
                        : { historian_timeout_ms: requestTimeoutMs }),
                    claim_deadline_ms: Date.now() + 60_000,
                    heartbeat_interval_ms: 30_000,
                };
            case "historian.heartbeat":
                return { ok: true, claim_deadline_ms: Date.now() + 60_000 };
            case "historian.complete":
                reports.push(JSON.stringify(body.error ?? body.output ?? null));
                return { ok: true, accepted: true, publish: "immediate" };
        }
    };
}

/** Hold the first model at dispatch or collection, whichever the host uses to wait. */
function heldModelExecutor(
    models: string[],
    waitsIn: "attempt" | "collect",
    hold: () => Promise<void> = async () => {},
): HiddenCompletionExecutor {
    return {
        capabilities: { tools: false, harness: "opencode" },
        open: async (): Promise<HiddenRunHandle> => ({ id: "child", childSessionId: "child" }),
        attempt: async (_handle, request) => {
            const body = (request as { body?: { model?: { modelID?: string } } }).body;
            models.push(String(body?.model?.modelID ?? "?"));
            if (models.length === 1 && waitsIn === "attempt") await hold();
        },
        collect: async () => {
            if (models.length === 1 && waitsIn === "collect") await hold();
            return {
                text: "<compartments/>",
                usage: { input: 0, output: 0, reasoning: 0, cache: 0 },
                lengthCapped: false,
            } as never;
        },
        close: async () => {},
    };
}

async function exerciseAttemptDeadline(
    attemptTimeoutMs: number | undefined,
    requestTimeoutMs: number | undefined,
    waitsIn: "attempt" | "collect" = "attempt",
) {
    jest.useFakeTimers({ doNotFake: ["setImmediate"] });
    const models: string[] = [];
    const reports: string[] = [];
    const entered = Promise.withResolvers<void>();
    const answer = Promise.withResolvers<void>();
    const runner = new HistorianHostRunner({
        call: claimOnlyModule(reports, requestTimeoutMs),
        claimantInstanceId: "install",
        openExecutor: () => ({
            executor: heldModelExecutor(models, waitsIn, () => {
                entered.resolve();
                return answer.promise;
            }),
            sessionDirectory: "/tmp/p",
        }),
        enabled: () => true,
        attemptTimeoutMs: () => attemptTimeoutMs,
    });
    try {
        await runner.pump("ses-1");
        await entered.promise;
        expect(models).toEqual(["first"]);
        jest.advanceTimersByTime(149);
        await hostTurn();
        expect(reports).toEqual([]);
        jest.advanceTimersByTime(1);
        await hostTurn();
        if (attemptTimeoutMs === undefined && requestTimeoutMs === undefined) {
            expect(reports).toEqual([]);
            jest.advanceTimersByTime(250);
            answer.resolve();
            await hostTurn();
        }
        return { models: [...models], reports: [...reports] };
    } finally {
        answer.resolve();
        await runner.stop();
        jest.useRealTimers();
    }
}

describe("historian host runner: per-attempt timeout", () => {
    it("reports a typed setup timeout to the module as a local refusal", async () => {
        const models: string[] = [];
        const reports: string[] = [];
        const done = Promise.withResolvers<void>();
        const call = claimOnlyModule(reports, 1_000);
        const executor = heldModelExecutor(models, "attempt");
        executor.attempt = async (_handle, request) => {
            models.push(request.body.model?.modelID ?? "?");
            throw new HiddenCompletionRefusal(
                "hidden_setup_timeout",
                "Hidden completion setup timed out while switching the child model",
                true,
            );
        };
        const runner = new HistorianHostRunner({
            call: async (input) => {
                const response = await call(input);
                if (input.method === "historian.complete") done.resolve();
                return response;
            },
            claimantInstanceId: "install",
            openExecutor: () => ({ executor, sessionDirectory: "/project" }),
            enabled: () => true,
        });
        try {
            void runner.pump("ses-1");
            await done.promise;
            expect(models).toEqual(["first"]);
            expect(reports.map((report) => JSON.parse(report))).toEqual([
                {
                    code: "local_refusal",
                    message:
                        "hidden_setup_timeout: Hidden completion setup timed out while switching the child model",
                },
            ]);
        } finally {
            await runner.stop();
        }
    });

    it("attempts one claimed run the same way whichever host claims it", async () => {
        const shortHost = await exerciseAttemptDeadline(150, 150);
        const defaultHost = await exerciseAttemptDeadline(undefined, 150);
        expect(shortHost).toEqual({
            models: ["first"],
            reports: [
                JSON.stringify({ code: "timed_out", message: "prompt timed out after 150ms" }),
            ],
        });
        expect(defaultHost).toEqual(shortHost);
    });

    it("holds a carrier that waits inside collect to the same per-attempt timeout", async () => {
        const waitsInAttempt = await exerciseAttemptDeadline(undefined, 150, "attempt");
        const waitsInCollect = await exerciseAttemptDeadline(undefined, 150, "collect");
        expect(waitsInCollect).toEqual(waitsInAttempt);
        expect(waitsInCollect.models).toEqual(["first"]);
        expect(waitsInCollect.reports).toEqual([
            JSON.stringify({ code: "timed_out", message: "prompt timed out after 150ms" }),
        ]);
    });

    it("falls back to the claimant's own timeout when the claim carries none", async () => {
        const shortHost = await exerciseAttemptDeadline(150, undefined);
        const defaultHost = await exerciseAttemptDeadline(undefined, undefined);
        expect(shortHost.models).toEqual(["first"]);
        expect(defaultHost.models).toEqual(["first"]);
        expect(shortHost.reports).toEqual([
            JSON.stringify({ code: "timed_out", message: "prompt timed out after 150ms" }),
        ]);
        expect(defaultHost.reports).toEqual([
            JSON.stringify({ text: "<compartments/>", length_capped: false }),
        ]);
    });
});
