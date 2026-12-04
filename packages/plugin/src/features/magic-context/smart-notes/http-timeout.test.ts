import { afterEach, beforeEach, expect, jest, spyOn, test } from "bun:test";
import * as http from "node:http";
import type { HiddenCompletionExecutor } from "../../../hooks/magic-context/compartment-runner-types";
import { scaleTest } from "../../../shared/slow-test";
import { evaluateSmartNotes } from "../dreamer/evaluate-smart-notes";
import { acquireLease } from "../dreamer/lease";
import { addNote, getNotes } from "../storage-notes";
import {
    COMPILER_OUTPUT,
    HTTP_CHECK,
    localSmartNoteHttpTransport,
    TIMEOUT_URL,
    timeoutTestDatabase,
} from "./__tests__/http-timeout-fixture.test";
import { createSmartNoteCapabilities } from "./capabilities";
import { compileSmartNoteCheck } from "./compiler";
import { runDueCompiledSmartNoteChecks } from "./runner";
import { runCompiledSmartNoteCheck } from "./sandbox-runner";
import { SMART_NOTE_HTTP_TIMEOUT_MS } from "./ssrf-guard";
import { __wakePlaneTest } from "./wake-plane";

const PROJECT = "git:http-timeout";
const OWNER = "http-timeout-owner";
const LEASE = "http-timeout-lease";
let fixture: ReturnType<typeof timeoutTestDatabase> | undefined;

beforeEach(() => {
    __wakePlaneTest.reset();
    __wakePlaneTest.setCatalogProbe(async () => []);
    fixture = timeoutTestDatabase();
    expect(acquireLease(fixture!.db, "holder", LEASE)).toBe(true);
});
afterEach(() => {
    // Setup can fail before the database fixture is assigned; preserve that original error.
    fixture?.dispose();
    fixture = undefined;
    __wakePlaneTest.reset();
});

function source() {
    return addNote(fixture!.db, "smart", {
        projectPath: PROJECT,
        sessionId: OWNER,
        content: "watch remote state",
        surfaceCondition: "remote resource becomes ready",
    });
}
function state() {
    return getNotes(fixture!.db, { type: "smart", projectPath: PROJECT })[0];
}
function notices() {
    return getNotes(fixture!.db, { type: "session", sessionId: OWNER });
}
function carrier(): HiddenCompletionExecutor {
    return {
        capabilities: { tools: false, harness: "opencode2" },
        open: async () => ({ id: "fake-compiler" }),
        attempt: async () => {},
        collect: async () => ({
            text: COMPILER_OUTPUT,
            reasoning: null,
            usage: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0 },
            lengthCapped: false,
        }),
        close: async () => {},
    };
}
function evaluate() {
    return evaluateSmartNotes({
        db: fixture!.db,
        hiddenCompletionExecutor: carrier(),
        projectIdentity: PROJECT,
        parentSessionId: OWNER,
        sessionDirectory: process.cwd(),
        holderId: "holder",
        leaseKey: LEASE,
        deadline: Date.now() + 60_000,
    });
}
function capabilities(signal: AbortSignal) {
    return createSmartNoteCapabilities({ projectRoot: process.cwd(), signal });
}
function seedCompiled(id: number) {
    fixture!.db
        .prepare(`UPDATE notes SET compiled_check=?, check_status='compiled', policy_version=1,
        check_next_due_at=0, check_quarantined_until=NULL WHERE id=?`)
        .run(HTTP_CHECK, id);
}

async function withControlledHttp(
    run: (peer: {
        waitForRequest: (pending: Promise<unknown>) => Promise<http.ServerResponse>;
        waitForResult: <T>(pending: Promise<T>) => Promise<T>;
        requests: () => number;
    }) => Promise<void>,
) {
    const arrivals: ReturnType<typeof Promise.withResolvers<http.ServerResponse>>[] = [];
    const arrival = (i: number) => (arrivals[i] ??= Promise.withResolvers<http.ServerResponse>());
    let received = 0;
    let observed = 0;
    const fixture = await localSmartNoteHttpTransport(
        new URL(TIMEOUT_URL).hostname,
        (_req, res) => {
            arrival(received++).resolve(res);
        },
    );
    // The local peer stays gated until the guard's JavaScript deadline fires.
    // A native socket inactivity timer is a second, uncontrolled clock.
    const request = http.request;
    const socket = spyOn(http, "request").mockImplementation(((options, callback) =>
        request({ ...options, timeout: 0 }, callback)) as typeof http.request);
    jest.useFakeTimers({ doNotFake: ["setImmediate"] });
    try {
        await run({
            waitForRequest: (pending) =>
                Promise.race([
                    arrival(observed++).promise,
                    pending.then((outcome) => {
                        throw new Error(
                            `smart-note check ended before the HTTP request: ${JSON.stringify(outcome)}`,
                        );
                    }),
                ]),
            waitForResult: (pending) =>
                Promise.race([
                    pending,
                    arrival(observed).promise.then(() => {
                        throw new Error(
                            "another HTTP request started after the last admitted check",
                        );
                    }),
                ]),
            requests: () => received,
        });
    } finally {
        jest.useRealTimers();
        socket.mockRestore();
        await fixture.dispose();
    }
}

function replyAfterThreeSeconds(response: http.ServerResponse): void {
    jest.advanceTimersByTime(3_000);
    response.end('{"ready":false}');
}

test("3-second local HTTP response completes compilation and normal evaluation", async () => {
    await withControlledHttp(async ({ waitForRequest, requests }) => {
        const note = source();
        const compiling = compileSmartNoteCheck({
            hiddenCompletionExecutor: carrier(),
            parentSessionId: undefined,
            sessionDirectory: process.cwd(),
            projectIdentity: PROJECT,
            note,
            capabilityFactory: capabilities,
            signal: new AbortController().signal,
            deadline: Date.now() + 30_000,
        });
        replyAfterThreeSeconds(await waitForRequest(compiling));
        expect(await compiling).toMatchObject({ ok: true, dryRun: { met: false } });
        seedCompiled(note.id);
        const evaluating = evaluate();
        replyAfterThreeSeconds(await waitForRequest(evaluating));
        expect(await evaluating).toEqual({ surfaced: 0, pending: 1, ran: true });
        expect(state()).toMatchObject({
            checkStatus: "compiled",
            checkFailureCount: 0,
            checkNetworkFailureCount: 0,
        });
        expect(requests()).toBe(2);
    });
}, 20_000);

test("HTTP deadline retries compilation without spending fallback strikes", async () => {
    await withControlledHttp(async ({ waitForRequest, requests }) => {
        const note = source();
        // Existing logic strikes must not grow or trigger fallback on transport failure.
        fixture!.db.prepare("UPDATE notes SET check_failure_count=2 WHERE id=?").run(note.id);
        for (let i = 0; i < 2; i++) {
            fixture!.db.prepare("UPDATE notes SET check_next_due_at=0 WHERE id=?").run(note.id);
            const startedAt = Date.now();
            const evaluating = evaluate();
            await waitForRequest(evaluating);
            jest.advanceTimersByTime(SMART_NOTE_HTTP_TIMEOUT_MS);
            expect(await evaluating).toEqual({ surfaced: 0, pending: 1, ran: true });
            expect(state()).toMatchObject({
                status: "pending",
                checkStatus: "uncompiled",
                checkFailureCount: 2,
                checkNetworkFailureCount: i + 1,
                readyReason: null,
            });
            expect(state().checkNextDueAt).toBeGreaterThanOrEqual(startedAt + 5 * 60_000);
            expect(notices()).toEqual([]);
        }
        expect(requests()).toBe(2);
    });
}, 30_000);

test("HTTP deadline retries scheduled checks without reauthoring or fallback", async () => {
    await withControlledHttp(async ({ waitForRequest, requests }) => {
        const note = source();
        for (let i = 0; i < 2; i++) {
            seedCompiled(note.id);
            const startedAt = Date.now();
            const checking = runDueCompiledSmartNoteChecks({
                db: fixture!.db,
                projectIdentity: PROJECT,
                projectRoot: process.cwd(),
                leaseHeld: () => true,
                sweepBudgetMs: 10_000,
            });
            await waitForRequest(checking);
            jest.advanceTimersByTime(SMART_NOTE_HTTP_TIMEOUT_MS);
            expect(await checking).toEqual({ ran: 1, surfaced: 0, failed: 0, networkFailed: 1 });
            expect(state()).toMatchObject({
                status: "pending",
                checkStatus: "compiled",
                checkFailureCount: 0,
                checkNetworkFailureCount: i + 1,
                readyReason: null,
            });
            expect(state().checkNextDueAt).toBeGreaterThanOrEqual(startedAt + 5 * 60_000);
            expect(state().checkQuarantinedUntil).toBe(state().checkNextDueAt);
            expect(notices()).toEqual([]);
        }
        expect(requests()).toBe(2);
    });
}, 30_000);

test("sandbox deadline during HTTP is transient, not a logic strike", async () => {
    await withControlledHttp(async ({ waitForRequest, requests }) => {
        const startedAt = Date.now();
        const checking = runCompiledSmartNoteCheck({
            compiledCheck: HTTP_CHECK,
            capabilityFactory: capabilities,
            timeoutMs: 100,
        });
        await waitForRequest(checking);
        jest.advanceTimersByTime(100);
        const result = await checking;
        expect(result).toMatchObject({
            ok: false,
            cancelled: false,
            network: true,
            persistent: false,
        });
        if (result.ok || result.cancelled) throw new Error("expected transient HTTP failure");
        expect(result.retryAt).toBeGreaterThanOrEqual(startedAt + 5 * 60_000);
        expect(requests()).toBe(1);
    });
}, 20_000);

test("liveness HTTP deadline retries without spending logic strikes", async () => {
    await withControlledHttp(async ({ waitForRequest, requests }) => {
        const note = source();
        seedCompiled(note.id);
        const startedAt = Date.now();
        fixture!.db
            .prepare(`UPDATE notes SET check_next_due_at=?, check_false_since_at=? WHERE id=?`)
            .run(startedAt + 60_000, startedAt - 8 * 24 * 60 * 60_000, note.id);
        const evaluating = evaluate();
        await waitForRequest(evaluating);
        jest.advanceTimersByTime(SMART_NOTE_HTTP_TIMEOUT_MS);
        expect(await evaluating).toEqual({ surfaced: 0, pending: 1, ran: true });
        expect(state()).toMatchObject({
            checkStatus: "compiled",
            checkFailureCount: 0,
            checkNetworkFailureCount: 1,
            readyReason: null,
        });
        expect(state().checkNextDueAt).toBeGreaterThanOrEqual(startedAt + 5 * 60_000);
        expect(state().checkLastLivenessAt).toBeGreaterThanOrEqual(startedAt);
        expect(notices()).toEqual([]);
        expect(requests()).toBe(1);
    });
}, 20_000);

test("busy loops remain logic failures even after a completed HTTP request", async () => {
    await withControlledHttp(async ({ waitForRequest, requests }) => {
        for (const withHttp of [false, true]) {
            let exhaustAtNextSample = false;
            let httpReturnSample = false;
            const clock = spyOn(performance, "now").mockImplementation(() => {
                // First finish accounting for the suspended HTTP wait, then charge
                // guest CPU time when the VM next checks its interrupt handler.
                if (httpReturnSample) {
                    httpReturnSample = false;
                    exhaustAtNextSample = true;
                    return 0;
                }
                return exhaustAtNextSample ? 100 : 0;
            });
            try {
                const checking = runCompiledSmartNoteCheck({
                    compiledCheck: `function check(cap) {
                        ${withHttp ? `cap.httpGet("${TIMEOUT_URL}");` : ""}
                        while (true) {}
                    }`,
                    capabilityFactory: (signal) => {
                        const caps = capabilities(signal);
                        return {
                            ...caps,
                            httpGet: async (url) => {
                                const response = await caps.httpGet(url);
                                httpReturnSample = true;
                                return response;
                            },
                        };
                    },
                    onExecutionStart: () => {
                        exhaustAtNextSample = !withHttp;
                    },
                    timeoutMs: 100,
                });
                if (withHttp) (await waitForRequest(checking)).end('{"ready":false}');
                const result = await checking;
                expect(result).toMatchObject({
                    ok: false,
                    cancelled: false,
                    network: false,
                    persistent: false,
                    error: "smart-note check exceeded CPU budget",
                });
                if (result.ok || result.cancelled) throw new Error("expected execution failure");
                expect(result.retryAt).toBeUndefined();
            } finally {
                clock.mockRestore();
            }
        }
        expect(requests()).toBe(1);
    });
}, 20_000);

const slowSweep = "slow sweeps admit fewer notes instead of cutting the next request short";
scaleTest(
    slowSweep,
    async () => {
        const notes = Array.from({ length: 3 }, () => source());
        // A normally sized sweep doesn't start a check it cannot budget for.
        // Even a small sweep cannot cut short the first check after it starts.
        for (const [sweepBudgetMs, admitted] of [
            [10_000, 2],
            [2_500, 1],
        ] as const) {
            for (const note of notes) seedCompiled(note.id);
            await withControlledHttp(async ({ waitForRequest, waitForResult, requests }) => {
                const sweep = runDueCompiledSmartNoteChecks({
                    db: fixture!.db,
                    projectIdentity: PROJECT,
                    projectRoot: process.cwd(),
                    leaseHeld: () => true,
                    sweepBudgetMs,
                });
                for (let i = 0; i < admitted; i++)
                    replyAfterThreeSeconds(await waitForRequest(sweep));
                expect(await waitForResult(sweep)).toEqual({
                    ran: admitted,
                    surfaced: 0,
                    failed: 0,
                    networkFailed: 0,
                });
                expect(requests()).toBe(admitted);
                const stored = getNotes(fixture!.db, { type: "smart", projectPath: PROJECT });
                expect(stored.filter((n) => n.checkNextDueAt === 0)).toHaveLength(3 - admitted);
            });
        }
    },
    20_000,
);
