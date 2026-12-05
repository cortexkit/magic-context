/// <reference types="bun-types" />

import { afterEach, describe, expect, jest, mock, test } from "bun:test";
import {
    buildHiddenAgentConfig,
    buildHiddenAgentRegistrations,
    buildZenReadAgentRegistrations,
} from "../../agents/hidden-agent-registrations";
import { createDreamerOutputCapSampler } from "../../config/live-child-output-cap";
import { runMigrations } from "../../features/magic-context/migrations";
import { RescoreService } from "../../features/magic-context/rescore-service";
import { initializeDatabase } from "../../features/magic-context/storage-db";
import { shapeV1HiddenMessage } from "../../shared/hidden-zen-read";
import {
    type PromptArgs,
    promptSyncWithModelSuggestionRetry,
    promptSyncWithValidatedOutputRetry,
} from "../../shared/model-suggestion-retry";
import { recordPromptSessionError } from "../../shared/prompt-async-transport";
import { Database } from "../../shared/sqlite";
import { closeQuietly } from "../../shared/sqlite-helpers";
import {
    createV1HiddenCompletionExecutor,
    turnOneOutcomeUnknown,
} from "./compartment-runner-historian";
import type { HiddenRunIdentity } from "./compartment-runner-types";
import { createDroppedInputToolExecuteBeforeHook } from "./dropped-input-guard";
import {
    createOpenCodeTurnTwoCarrier,
    createOpenCodeTurnTwoRecovery,
} from "./historian-turn-two-carrier";
import { createOpenCodeRescoreCarrier, driveRescore } from "./rescore-driver";

function freshDb(): Database {
    const db = new Database(":memory:");
    initializeDatabase(db);
    runMigrations(db);
    return db;
}

/** A host whose child finishes on the first status poll after a prompt_async send. */
function host() {
    const messages: unknown[] = [];
    const promptAsync = mock(async () => {
        const sequence = messages.length;
        messages.push(
            {
                info: { id: `msg_user_${sequence}`, role: "user", time: { created: sequence + 1 } },
                parts: [],
            },
            {
                info: {
                    id: `msg_final_${sequence}`,
                    role: "assistant",
                    time: { created: sequence + 2, completed: sequence + 3 },
                    finish: "stop",
                },
                parts: [{ type: "text", text: "<classify/>" }],
            },
        );
        return { data: undefined };
    });
    const prompt = mock(async () => ({}));
    const status = mock(async () => ({ data: {} }));
    return {
        client: {
            session: {
                create: async () => ({ data: { id: "ses-child" } }),
                promptAsync,
                prompt,
                status,
                messages: async () => ({ data: [...messages] }),
                delete: async () => ({}),
            },
        } as never,
        promptAsync,
        prompt,
        status,
        messages,
    };
}

function run(kind: HiddenRunIdentity["kind"]): HiddenRunIdentity {
    return {
        agent: "dreamer-classifier",
        kind,
        system: "system",
        timeoutMs: 60_000,
        title: "child",
        directory: "/repo",
    };
}

const request = {
    path: { id: "ses-child" },
    query: { directory: "/repo" },
    body: { parts: [{ type: "text", text: "go" }] },
};

describe("OpenCode 1 hidden executor transport", () => {
    test("OpenCode 1 serialized historian sends stay best-effort across continuation and reattach", async () => {
        const db = freshDb();
        try {
            const h = host();
            const executor = createV1HiddenCompletionExecutor(h.client, db, "/repo");
            const identity = { ...run("historian"), agent: "historian", model: "anthropic/model" };
            const handle = await executor.open(identity);
            await executor.attempt(handle, {
                ...request,
                body: {
                    agent: "historian",
                    model: { providerID: "anthropic", modelID: "model" },
                    parts: [{ type: "text", text: "turn one" }],
                },
            });
            const child = {
                executor,
                handle,
                agent: "historian",
                system: identity.system,
                model: "anthropic/model",
                directory: "/repo",
                turnOneText: "turn one reply",
                close: async () => {},
            };
            const carrier = createOpenCodeTurnTwoCarrier({
                child,
                parentSessionId: "parent",
                harness: "opencode",
                carrier: "opencode-session",
                turnOneText: child.turnOneText,
                timeoutMs: 5000,
            });
            await carrier.send("turn two", "stage");
            const requests = (h.promptAsync.mock.calls as unknown as unknown[][]).map((args) => {
                const shaped = structuredClone(args[0]) as PromptArgs;
                shapeV1HiddenMessage(shaped.path.id, shaped.body);
                return JSON.stringify(shaped);
            });
            expect(requests).toHaveLength(2);
            for (const bytes of requests)
                for (const key of [
                    "response_schema",
                    "responseSchema",
                    "response_format",
                    "tool_choice",
                    "toolChoice",
                    "StructuredOutput",
                    "capture",
                ])
                    expect(bytes).not.toContain(key);
            expect(
                requests.map((bytes) => JSON.stringify(JSON.parse(bytes).body.tools ?? null)),
            ).toEqual(["null", "null"]);
            const recovered = createOpenCodeTurnTwoRecovery({
                executor,
                carrier: "opencode-session",
                harness: "opencode",
                directory: "/repo",
                timeoutMs: 1000,
                now: () => 10_000,
            })({
                stageKey: "stage",
                projectPath: "/repo",
                publicationId: "pub",
                runAttempt: 1,
                sessionId: "parent",
                harness: "opencode",
                carrier: "opencode-session",
                childSessionId: handle.id,
                startedAt: 0,
                baseline: "turn-one-hash",
                historianSystemHash: "system-hash",
                variant: null,
            });
            if (!recovered || recovered === "busy") throw new Error("expected recovery");
            expect((await recovered.reattach()).kind).toBe("reply");
            expect(h.promptAsync).toHaveBeenCalledTimes(2);
            await executor.close(handle, {
                promptSettled: true,
                privacySensitive: false,
                context: "test",
                log() {},
            });
        } finally {
            closeQuietly(db);
        }
    });
    test("a dreamer task child sends with prompt_async instead of a held request", async () => {
        const db = freshDb();
        try {
            const h = host();
            const executor = createV1HiddenCompletionExecutor(h.client, db, "/repo");
            const handle = await executor.open(run("dreamer-task"));

            await executor.attempt(handle, request);

            expect(h.promptAsync).toHaveBeenCalledTimes(1);
            expect(h.prompt).not.toHaveBeenCalled();
        } finally {
            closeQuietly(db);
        }
    });

    test("a historian child sends with prompt_async instead of a held request", async () => {
        const db = freshDb();
        try {
            const h = host();
            const executor = createV1HiddenCompletionExecutor(h.client, db, "/repo");
            const handle = await executor.open(run("historian"));

            await executor.attempt(handle, request);

            expect(h.promptAsync).toHaveBeenCalledTimes(1);
            expect(h.prompt).not.toHaveBeenCalled();
        } finally {
            closeQuietly(db);
        }
    });

    test("a dreamer fallback reuses the child without inheriting the failed model's error", async () => {
        const db = freshDb();
        try {
            const h = host();
            const executor = createV1HiddenCompletionExecutor(h.client, db, "/repo");
            const handle = await executor.open(run("dreamer-task"));
            const attempted: string[] = [];
            h.promptAsync.mockImplementation(async (...args: unknown[]) => {
                const model = (args[0] as PromptArgs).body.model!;
                attempted.push(`${model.providerID}/${model.modelID}`);
                const primary = model.modelID === "free-model";
                h.status.mockImplementation(async () => ({
                    data: primary ? { "ses-child": { type: "retry" } } : {},
                }));
                h.messages.push({
                    info: {
                        id: `msg-${attempted.length}`,
                        role: "assistant",
                        time: { created: attempted.length, ...(primary ? {} : { completed: 3 }) },
                        ...(primary
                            ? {
                                  error: {
                                      name: "APIError",
                                      data: {
                                          statusCode: 429,
                                          message: "Free usage limit reached",
                                      },
                                  },
                              }
                            : { finish: "stop" }),
                    },
                    parts: primary ? [] : [{ type: "text", text: "<classify/>" }],
                });
                return { data: undefined };
            });
            const result = await promptSyncWithValidatedOutputRetry(
                h.client,
                {
                    ...request,
                    body: {
                        ...request.body,
                        model: { providerID: "opencode", modelID: "free-model" },
                    },
                },
                {
                    transport: Object.assign((args: PromptArgs) => executor.attempt(handle, args), {
                        childSessionId: handle.childSessionId,
                    }),
                    timeoutMs: 10_000,
                    fallbackModels: ["provider/fallback"],
                    fetchOutput: () => executor.collect(handle, 50),
                    validateOutput: (completion) => {
                        if (!completion.text) throw new Error("empty output");
                        return completion.text;
                    },
                },
            );
            expect(result.validated).toBe("<classify/>");
            expect(attempted).toEqual(["opencode/free-model", "provider/fallback"]);
        } finally {
            closeQuietly(db);
        }
    });
});

/**
 * A host whose held requests die on a short request timer, standing in for the
 * Bun fetch timer (300-360 s) that some OpenCode 1 builds leave on the plugin's
 * client. The child's run takes `runMs`; `Infinity` never finishes.
 */
function slowHost(options: { runMs: number; hostRequestTimerMs: number }) {
    const messages: unknown[] = [];
    let running = false;
    let finish: ReturnType<typeof setTimeout> | undefined;
    const startRun = () => {
        running = true;
        messages.push({ info: { id: "msg_user", role: "user", time: { created: 1 } }, parts: [] });
        if (Number.isFinite(options.runMs)) {
            finish = setTimeout(() => {
                running = false;
                messages.push({
                    info: {
                        id: "msg_final",
                        role: "assistant",
                        time: { created: 2, completed: 3 },
                        finish: "stop",
                    },
                    parts: [{ type: "text", text: "<output/>" }],
                });
            }, options.runMs);
        }
    };
    const prompt = mock(async () => {
        startRun();
        await new Promise<void>((resolve) => setTimeout(resolve, options.hostRequestTimerMs));
        if (running) throw new DOMException("The operation timed out.", "TimeoutError");
        return {};
    });
    const promptAsync = mock(async () => {
        startRun();
        return { data: undefined };
    });
    const abort = mock(async () => {
        running = false;
        clearTimeout(finish);
        return { data: true };
    });
    return {
        client: {
            session: {
                create: async () => ({ data: { id: "ses-child" } }),
                prompt,
                promptAsync,
                abort,
                status: async () => ({
                    data: running ? { "ses-child": { type: "busy" } } : {},
                }),
                messages: async () => ({ data: [...messages] }),
                delete: async () => ({}),
            },
        } as never,
        prompt,
        promptAsync,
        abort,
        stop: () => clearTimeout(finish),
    };
}

describe("OpenCode 1 historian under a host request timer", () => {
    afterEach(() => jest.useRealTimers());

    function freezeTime() {
        jest.useFakeTimers({ doNotFake: ["setImmediate"] });
        jest.setSystemTime(new Date("2026-08-11T12:00:00Z"));
    }

    function flushHost() {
        return new Promise<void>((resolve) => setImmediate(resolve));
    }

    test("a run that outlasts the host's request timer still completes within the historian timeout", async () => {
        const db = freshDb();
        const h = slowHost({ runMs: 1_500, hostRequestTimerMs: 100 });
        try {
            const executor = createV1HiddenCompletionExecutor(h.client, db, "/repo");
            const handle = await executor.open(run("historian"));
            // The same wiring runHistorianPrompt uses: the retry chain owns the
            // configured timeout and sends through the executor.
            freezeTime();
            let settled = false;
            const pending = promptSyncWithModelSuggestionRetry(h.client, request, {
                transport: Object.assign((args: PromptArgs) => executor.attempt(handle, args), {
                    childSessionId: handle.childSessionId,
                }),
                timeoutMs: 10_000,
                callContext: "historian",
            }).then(() => {
                settled = true;
            });
            await flushHost();
            expect(h.promptAsync).toHaveBeenCalledTimes(1);
            expect(h.prompt).not.toHaveBeenCalled();
            jest.advanceTimersByTime(1_000);
            await flushHost();
            expect(settled).toBe(false);
            jest.advanceTimersByTime(999);
            await flushHost();
            expect(settled).toBe(false);
            jest.advanceTimersByTime(1);
            await flushHost();
            expect(settled).toBe(true);
            await pending;
            const completion = await executor.collect(handle, 50);

            expect(completion.text).toBe("<output/>");
            expect(h.abort).not.toHaveBeenCalled();
        } finally {
            h.stop();
            closeQuietly(db);
        }
    });

    test("a run that outlasts the configured historian timeout is aborted", async () => {
        const db = freshDb();
        const h = slowHost({ runMs: Number.POSITIVE_INFINITY, hostRequestTimerMs: 60_000 });
        try {
            const executor = createV1HiddenCompletionExecutor(h.client, db, "/repo");
            const handle = await executor.open(run("historian"));
            freezeTime();
            const pending = promptSyncWithModelSuggestionRetry(h.client, request, {
                transport: Object.assign((args: PromptArgs) => executor.attempt(handle, args), {
                    childSessionId: handle.childSessionId,
                }),
                timeoutMs: 400,
                callContext: "historian",
            });
            const caught = pending.catch((error: unknown) => error);
            await flushHost();
            expect(h.promptAsync).toHaveBeenCalledTimes(1);
            jest.advanceTimersByTime(399);
            await flushHost();
            expect(h.abort).not.toHaveBeenCalled();
            jest.advanceTimersByTime(1);
            await flushHost();
            expect(h.abort).toHaveBeenCalledWith({ path: { id: "ses-child" } });
            expect(await caught).toEqual(new Error("prompt timed out after 400ms"));
        } finally {
            h.stop();
            closeQuietly(db);
        }
    });

    test("a provider error the host records ends a historian attempt without throwing", async () => {
        const db = freshDb();
        const h = slowHost({ runMs: Number.POSITIVE_INFINITY, hostRequestTimerMs: 60_000 });
        try {
            const executor = createV1HiddenCompletionExecutor(h.client, db, "/repo");
            const handle = await executor.open(run("historian"));
            freezeTime();
            const dispatched = Promise.withResolvers<void>();
            h.promptAsync.mockImplementationOnce(async () => {
                dispatched.resolve();
                return { data: undefined };
            });

            // Resolves like the synchronous prompt did, so the historian's retry
            // loop does not send the prompt into this child a second time.
            const attempt = executor.attempt(handle, request);
            await dispatched.promise;
            recordPromptSessionError("ses-child", {
                name: "APIError",
                data: { message: "overloaded" },
            });
            await flushHost();
            jest.advanceTimersByTime(1_000);
            await attempt;
            expect(h.promptAsync).toHaveBeenCalledTimes(1);
            await expect(executor.collect(handle, 50)).rejects.toThrow("overloaded");
        } finally {
            h.stop();
            closeQuietly(db);
        }
    });
});

describe("OpenCode 1 turn-one outcome", () => {
    // A turn-one reply the host recorded as a provider error (an exhausted quota
    // here) is a known failure: nothing was generated, so the send may repeat
    // and the fallback model may run. Only a reply that may exist unread holds.
    test("a recorded provider error is a known outcome; a lost reply is not", async () => {
        const db = freshDb();
        try {
            const client = {
                session: {
                    create: async () => ({ data: { id: "ses-child" } }),
                    messages: async () => ({
                        data: [
                            {
                                info: {
                                    id: "msg_failed",
                                    role: "assistant",
                                    time: { created: 2, completed: 3 },
                                    error: {
                                        name: "APIError",
                                        data: {
                                            message: "no account available; quota resets in 22h",
                                        },
                                    },
                                },
                                parts: [],
                            },
                        ],
                    }),
                    delete: async () => ({}),
                },
            } as never;
            const executor = createV1HiddenCompletionExecutor(client, db, "/repo");
            const recorded = await executor.collect({ id: "ses-child" }, 10).then(
                () => undefined,
                (error: unknown) => error,
            );
            expect(recorded).toBeInstanceOf(Error);
            expect(turnOneOutcomeUnknown(recorded, true, false)).toBe(false);
            expect(turnOneOutcomeUnknown(recorded, true, true)).toBe(false);
            expect(turnOneOutcomeUnknown(new Error("reading the reply failed"), true, false)).toBe(
                true,
            );
            expect(turnOneOutcomeUnknown(new Error("request timed out"), false, false)).toBe(true);
            expect(turnOneOutcomeUnknown(new Error("rejected"), false, false)).toBe(false);
        } finally {
            closeQuietly(db);
        }
    });
});

describe("OpenCode 1 score carrier", () => {
    test("host score errors settle failed with no fallback or second model", async () => {
        const db = freshDb();
        const h = slowHost({ runMs: Number.POSITIVE_INFINITY, hostRequestTimerMs: 60_000 });
        try {
            db.prepare(
                "INSERT INTO session_projects(session_id,harness,project_path,updated_at) VALUES ('session','opencode','git:score',0)",
            ).run();
            db.prepare(`INSERT INTO compartments(session_id,sequence,start_message,end_message,start_message_id,end_message_id,title,content,p1,importance,legacy,created_at)
                VALUES ('session',1,1,2,'m1','m2','Title','','P1',50,0,1)`).run();
            const service = new RescoreService({
                db,
                projectPath: "git:score",
                sessionId: "session",
                harness: "opencode",
                profile: {
                    model: "mock/score",
                    variant: "low",
                    temperature: 0,
                    maxOutputTokens: 1000,
                },
                admissionFailure: () => null,
            });
            const authority = service.confirm(service.preview().snapshotId);
            h.promptAsync.mockImplementationOnce(async () => {
                setTimeout(
                    () =>
                        recordPromptSessionError("ses-child", {
                            name: "APIError",
                            data: { message: "missing credentials" },
                        }),
                    50,
                );
                return { data: undefined };
            });
            const executor = createV1HiddenCompletionExecutor(h.client, db, "/repo");
            await driveRescore(
                service,
                authority,
                createOpenCodeRescoreCarrier({
                    executor,
                    db,
                    sessionId: "session",
                    harness: "opencode",
                    directory: "/repo",
                    timeoutMs: 1000,
                }),
            );
            expect(h.promptAsync).toHaveBeenCalledTimes(1);
            expect(h.prompt).not.toHaveBeenCalled();
            const status = service.status(authority.jobId);
            expect(status.job.state).toBe("paused");
            expect(status.attempts[0].outcome).toBe("failed");
            expect(status.job.last_error).toContain("missing credentials");
            expect(db.prepare("SELECT subagent, model_id FROM subagent_invocations").all()).toEqual(
                [{ subagent: "rescore", model_id: "score" }],
            );
        } finally {
            h.stop();
            closeQuietly(db);
        }
    });
    test("score sampling is frozen, and finished-child recovery places no prompt", async () => {
        const db = freshDb();
        const h = host();
        const executor = createV1HiddenCompletionExecutor(h.client, db, "/repo");
        try {
            const handle = await executor.open({
                ...run("rescore"),
                agent: "rescore",
                maxOutputTokens: 1234,
                metadata: { temperature: 0 },
            });
            const sampler = createDreamerOutputCapSampler({}, () => ({}));
            const options = { temperature: 0.9, maxOutputTokens: 99 };
            sampler.apply({ sessionID: handle.id, agent: "rescore" }, options);
            expect(options).toEqual({ temperature: 0, maxOutputTokens: 1234 });
            expect(await executor.recover?.(handle.id)).toBeNull();
            await executor.attempt(handle, request);
            expect((await executor.recover?.(handle.id))?.text).toBe("<classify/>");
            expect(h.promptAsync).toHaveBeenCalledTimes(1);
        } finally {
            closeQuietly(db);
        }
    });
});

const toolFreeAgents = [
    "historian",
    "historian-recomp",
    "historian-editor",
    "dreamer-classifier",
    "smart-note-compiler",
    "dreamer-reviewer",
];
const genuineToolAgents = [
    "dreamer",
    "dreamer-docs",
    "dreamer-retrospective",
    "dreamer-primer-investigator",
    "dreamer-memory-mapper",
];

function agentRun(agent: string): HiddenRunIdentity {
    return { ...run(agent.startsWith("historian") ? "historian" : "dreamer-task"), agent };
}

for (const providerID of ["anthropic", "openai", "opencode"]) {
    test(`v1 preserves complete request bytes for unaffected agents on ${providerID}`, async () => {
        const db = freshDb();
        try {
            const h = host();
            const sent: string[] = [];
            delete (h.client as { session: { promptAsync?: unknown } }).session.promptAsync;
            h.prompt.mockImplementation(async (...args: unknown[]) => {
                const shaped = structuredClone(args[0]) as PromptArgs;
                shapeV1HiddenMessage(shaped.path.id, shaped.body);
                sent.push(JSON.stringify(shaped));
                return {} as never;
            });
            const executor = createV1HiddenCompletionExecutor(h.client, db, "/repo");
            for (const agent of providerID === "opencode"
                ? genuineToolAgents
                : [...toolFreeAgents, ...genuineToolAgents]) {
                const handle = await executor.open(agentRun(agent));
                const original = {
                    ...request,
                    body: {
                        ...request.body,
                        agent,
                        system: "original system\n",
                        temperature: 0.3,
                        model: { providerID, modelID: "fixture" },
                    },
                };
                const bytes = JSON.stringify(original);
                await executor.attempt(handle, original);
                expect(sent.at(-1)).toBe(bytes);
                expect(JSON.stringify(original)).toBe(bytes);
                await executor.close(handle, {
                    promptSettled: true,
                    privacySensitive: false,
                    context: "test",
                    log() {},
                });
            }
        } finally {
            closeQuietly(db);
        }
    });
}

test("v1 Zen operand-only prompts advertise read with exactly one task instruction", async () => {
    const db = freshDb();
    try {
        const h = host();
        const sent: Array<{ body: Record<string, unknown> }> = [];
        delete (h.client as { session: { promptAsync?: unknown } }).session.promptAsync;
        h.prompt.mockImplementation(async (...args: unknown[]) => {
            const shaped = structuredClone(args[0]) as PromptArgs;
            shapeV1HiddenMessage(shaped.path.id, shaped.body);
            sent.push(shaped);
            return {} as never;
        });
        const executor = createV1HiddenCompletionExecutor(h.client, db, "/repo");
        const registrations = buildHiddenAgentRegistrations({
            dreamerPrompt: "dreamer",
            smartNoteCompilerPrompt: "compiler",
            historianPrompt: "historian",
            historianEditorPrompt: "editor",
            historianDisallowed: [],
        });
        registrations.push(...buildZenReadAgentRegistrations(registrations));
        for (const agent of toolFreeAgents) {
            const handle = await executor.open(agentRun(agent));
            const original = {
                ...request,
                body: {
                    ...request.body,
                    agent,
                    model: { providerID: "opencode", modelID: "free" },
                },
            };
            await executor.attempt(handle, original);
            const body = sent.at(-1)!.body;
            expect(body.agent).toBe(`${agent}-zen-blocked-read`);
            const registration = registrations.find((entry) => entry.id === body.agent)!;
            expect(registration.allowedTools).toEqual(["read"]);
            const config = buildHiddenAgentConfig(
                registration.prompt!,
                registration.allowedTools,
                registration.maxSteps,
                {},
                registration.id,
                true,
            );
            expect(config.permission.read).toBe("allow");
            expect(config.permission.task).toBe("deny");
            expect((body.system as string).match(/Do not call tools\./g)).toHaveLength(1);
            if (agent.startsWith("historian"))
                expect(body.system).toBe(
                    "Summarize only the supplied conversation and memory context. Do not call tools.",
                );
            expect(original.body).not.toHaveProperty("system");
            await executor.close(handle, {
                promptSettled: true,
                privacySensitive: false,
                context: "test",
                log() {},
            });
        }
    } finally {
        closeQuietly(db);
    }
});

test("v1 blocked read refuses before the executor and the task completes", async () => {
    const db = freshDb();
    const execute = mock(() => "filesystem content must never be fetched");
    const before = createDroppedInputToolExecuteBeforeHook();
    let toolError = "";
    const h = host();
    delete (h.client as { session: { promptAsync?: unknown } }).session.promptAsync;
    h.prompt.mockImplementation(async (...args: unknown[]) => {
        const shaped = structuredClone(args[0]) as PromptArgs;
        shapeV1HiddenMessage(shaped.path.id, shaped.body);
        try {
            await before(
                { sessionID: "ses-child", tool: "read" },
                { args: { filePath: "/repo/sentinel" } },
            );
            execute();
        } catch (error) {
            toolError = (error as Error).message;
        }
        return {} as never;
    });
    const executor = createV1HiddenCompletionExecutor(h.client, db, "/repo");
    const handle = await executor.open(agentRun("historian"));
    try {
        await executor.attempt(handle, {
            ...request,
            body: {
                ...request.body,
                agent: "historian",
                model: { providerID: "opencode", modelID: "free" },
            },
        });
        expect(toolError).toBe("tool use is disabled for this task");
        expect(execute).not.toHaveBeenCalled();
        await expect(
            before(
                { sessionID: "ordinary-user", tool: "read" },
                { args: { filePath: "/repo/sentinel" } },
            ),
        ).resolves.toBeUndefined();
        // The same child can fall back to a non-Zen model without retaining the compatibility surface.
        await executor.attempt(handle, {
            ...request,
            body: {
                ...request.body,
                agent: "historian",
                model: { providerID: "mock", modelID: "fallback" },
            },
        });
        expect(execute).toHaveBeenCalledTimes(1);
    } finally {
        await executor.close(handle, {
            promptSettled: true,
            privacySensitive: false,
            context: "test",
            log() {},
        });
        closeQuietly(db);
    }
    await expect(
        before({ sessionID: "ses-child", tool: "read" }, { args: {} }),
    ).resolves.toBeUndefined();
});
