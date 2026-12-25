import { describe, expect, spyOn, test } from "bun:test";
import type { HiddenCompletionExecutor } from "../../../hooks/magic-context/compartment-runner-types";
import type { PluginContext } from "../../../plugin/types";
import * as logger from "../../../shared/logger";
import { Database } from "../../../shared/sqlite";
import { toolLoopMessages } from "../../../v2/hidden-completion";
import { HiddenAgentStepLimit } from "../../../v2/hooks/hidden-child";
import { runMigrations } from "../migrations";
import { initializeDatabase } from "../storage-db";
import { createPrimer, getActivePrimers, insertPrimerCandidates } from "../storage-primers";
import { getSubagentInvocations } from "../storage-subagent-invocations";
import { acquireLeaseWithAcquisition, releaseLease } from "./lease";
import { type RefreshPrimersArgs, refreshPrimers } from "./refresh-primers";
import { getDreamRuns } from "./storage-dream-runs";
import { getFailingDreamTasks, getTaskScheduleState } from "./storage-task-schedule";
import { createDreamTaskExecutor } from "./task-executor";
import { leaseKeyFor } from "./task-registry";
import type { DreamTaskRuntimeConfig } from "./task-scheduler";
import { runManualDream } from "./task-scheduler";
import { DreamTokenBudgetExceeded } from "./token-budget";

const project = "git:primer-evidence";
const oldAnswer = "Use the old cache.";
const newAnswer = "The cache is in src/cache.ts.";
const text = JSON.stringify({ answer: newAnswer });
const image = { type: "image", data: "eA==", mimeType: "image/png" };
type Outcome = "failed" | "pending" | "image-only";

async function checkRefresh(
    carrier:
        | { client: PluginContext["client"] }
        | { hiddenCompletionExecutor: HiddenCompletionExecutor },
    expected: string,
) {
    const db = new Database(":memory:");
    try {
        initializeDatabase(db);
        runMigrations(db);
        const now = Date.now();
        const question = "Where is the cache?";
        const sourceCandidateIds = insertPrimerCandidates(db, [
            {
                projectPath: project,
                harness: "opencode",
                sessionId: "origin",
                question,
                sourceCompartmentStart: 1,
                sourceCompartmentEnd: 1,
                sourceStartMessageId: "origin-message",
                sourceEndMessageId: "origin-message",
                sourceMessageTime: now,
            },
        ]);
        createPrimer(db, {
            projectPath: project,
            question,
            answer: oldAnswer,
            totalSupport: 1,
            lastObservedAt: now,
            sourceCandidateIds,
        });
        const leaseAcquisition = acquireLeaseWithAcquisition(db, "holder", "primer-lease");
        if (!leaseAcquisition) throw new Error("Could not acquire primer fixture lease");
        await refreshPrimers({
            ...carrier,
            db,
            projectIdentity: project,
            sessionDirectory: "/fixture",
            parentSessionId: undefined,
            holderId: "holder",
            leaseKey: "primer-lease",
            leaseAcquisition,
            deadline: now + 60_000,
            rawProviderFactory: () => ({
                readMessages: () => [
                    {
                        id: "origin-message",
                        role: "user",
                        ordinal: 1,
                        parts: [{ type: "text", text: question }],
                    },
                ],
            }),
        });
        expect(getActivePrimers(db, project)[0]?.answer).toBe(expected);
    } finally {
        db.close();
    }
}

test.each<Outcome>([
    "failed",
    "pending",
    "image-only",
])("OpenCode 1: refresh after a %s read", async (outcome) => {
    const input = { filePath: "/fixture/cache.png" };
    const state =
        outcome === "image-only"
            ? {
                  status: "completed",
                  input,
                  output: "",
                  attachments: [
                      { type: "file", mime: "image/png", url: "data:image/png;base64,eA==" },
                  ],
              }
            : outcome === "failed"
              ? { status: "error", input, error: "File not found" }
              : { status: "running", input };
    const client = {
        backgroundSessionsAreHidden: true,
        session: {
            create: async () => ({ data: { id: "primer-child" } }),
            prompt: async () => ({ data: {} }),
            messages: async () => ({
                data: [
                    {
                        info: { role: "assistant", finish: "stop" },
                        parts: [
                            { type: "tool", tool: "read", callID: "read-1", state },
                            { type: "text", text },
                        ],
                    },
                ],
            }),
            delete: async () => ({}),
        },
    } as unknown as PluginContext["client"];
    await checkRefresh({ client }, outcome === "image-only" ? newAnswer : oldAnswer);
});

test.each<Outcome>([
    "failed",
    "pending",
    "image-only",
])("OpenCode 2: refresh after a %s read", async (outcome) => {
    const observedMessages = [
        {
            role: "assistant",
            content: [
                {
                    type: "tool-call",
                    id: "read-1",
                    name: "read",
                    input: { filePath: "/fixture/cache.png" },
                },
            ],
        },
        ...(outcome === "pending"
            ? []
            : [
                  {
                      role: "tool",
                      content: [
                          {
                              type: "tool-result",
                              id: "read-1",
                              ...(outcome === "failed"
                                  ? {
                                        resultType: "error",
                                        result: { error: "Permission refused", content: [] },
                                    }
                                  : { result: { type: "content", value: [image] } }),
                          },
                      ],
                  },
              ]),
    ];
    await checkRefresh(
        {
            hiddenCompletionExecutor: {
                capabilities: { tools: true, harness: "opencode" },
                open: async () => ({ id: "primer-child" }),
                attempt: async () => {},
                collect: async () => ({
                    text,
                    lengthCapped: false,
                    usage: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0 },
                    messages: toolLoopMessages({ observedMessages } as Parameters<
                        typeof toolLoopMessages
                    >[0]),
                }),
                close: async () => {},
            },
        },
        outcome === "image-only" ? newAnswer : oldAnswer,
    );
});

type CarrierKind = "client" | "hidden";

interface UsageSpec {
    input: number;
    output?: number;
    cacheRead?: number;
    cacheWrite?: number;
}

type ChildOutcome =
    | { kind: "refresh"; answer?: string; usage?: UsageSpec }
    | { kind: "check"; answer?: string; usage?: UsageSpec }
    | { kind: "bad-answer"; text: string; usage?: UsageSpec }
    | {
          kind: "fail";
          error: unknown | ((sessionId: string) => unknown);
          usage?: UsageSpec;
          messageText?: string;
          includeUsageInMessages?: boolean;
          messagesThrow?: boolean;
          beforeThrow?: () => void | Promise<void>;
      };

const ISOLATION_PROJECT = "git:primer-failure-isolation";
const PARENT_SESSION = "ses-parent";
const TASK_LEASE_KEY = leaseKeyFor("refresh-primers", ISOLATION_PROJECT);

function freshIsolationDb(): Database {
    const db = new Database(":memory:");
    initializeDatabase(db);
    runMigrations(db);
    return db;
}

const refreshedAnswerFor = (question: string): string =>
    `Grounded answer for ${question} read in src/cache.ts.`;

function seedIsolationPrimers(
    db: Database,
    specs: Array<{
        question: string;
        answer?: string;
        answerRefreshedAt?: number | null;
        lastObservedAt?: number;
    }>,
): number[] {
    return specs.map((spec, index) => {
        const messageId = `origin-message-${index}`;
        const candidateIds = insertPrimerCandidates(db, [
            {
                projectPath: ISOLATION_PROJECT,
                harness: "opencode",
                sessionId: "origin",
                question: spec.question,
                sourceCompartmentStart: 1,
                sourceCompartmentEnd: 1,
                sourceStartMessageId: messageId,
                sourceEndMessageId: messageId,
                sourceMessageTime: 1_000 + index,
            },
        ]);
        const id = createPrimer(db, {
            projectPath: ISOLATION_PROJECT,
            question: spec.question,
            answer: spec.answer ?? "",
            totalSupport: 1,
            lastObservedAt: spec.lastObservedAt ?? 1_000 + index,
            sourceCandidateIds: candidateIds,
        });
        if (spec.answerRefreshedAt !== undefined) {
            db.prepare("UPDATE primers SET answer_refreshed_at = ? WHERE id = ?").run(
                spec.answerRefreshedAt,
                id,
            );
        }
        return id;
    });
}

function originRawProviderFactory() {
    return () => ({
        readMessages: () =>
            [0, 1, 2, 3, 4].map((index) => ({
                id: `origin-message-${index}`,
                role: "user",
                ordinal: index + 1,
                parts: [{ type: "text", text: `Origin question ${index}` }],
            })),
    });
}

function makeCarrier(
    kind: CarrierKind,
    questions: readonly string[],
    outcomeFor: (question: string) => ChildOutcome,
) {
    interface AttemptRecord {
        question: string;
        sessionId: string;
        timeoutMs: number;
    }
    const attempts: AttemptRecord[] = [];
    const sessionQuestion = new Map<string, string>();
    const sessionOutcome = new Map<string, ChildOutcome>();
    const openTimeout = new Map<string, number>();
    let counter = 0;

    const findQuestion = (promptText: string): string =>
        questions.find((question) => promptText.includes(question)) ?? promptText;
    const promptTextOf = (body: unknown): string => {
        const parts = (body as { parts?: Array<{ text?: string }> })?.parts ?? [];
        return parts.map((part) => part.text ?? "").join("\n");
    };
    const defaultUsage = { input: 1_000, output: 100, cacheRead: 200, cacheWrite: 0 };

    const buildMessages = (sessionId: string, question: string, outcome: ChildOutcome) => {
        if (outcome.kind === "fail" && outcome.messagesThrow) {
            throw new Error("child messages cannot be read");
        }
        const usage = outcome.usage ?? defaultUsage;
        const text =
            outcome.kind === "fail"
                ? (outcome.messageText ?? "interrupted before answer")
                : outcome.kind === "bad-answer"
                  ? outcome.text
                  : JSON.stringify({ answer: outcome.answer ?? refreshedAnswerFor(question) });
        const parts: Record<string, unknown>[] = [];
        if (outcome.kind !== "check") {
            parts.push({
                type: "tool",
                tool: "read",
                callID: `read-${sessionId}`,
                state: {
                    status: "completed",
                    input: { filePath: "/src/cache.ts" },
                    output: "export const cache = true;",
                },
            });
        }
        parts.push({ type: "text", text });
        const includeTokens = !(
            outcome.kind === "fail" && outcome.includeUsageInMessages === false
        );
        return [
            {
                info: {
                    role: "assistant",
                    finish: "stop",
                    providerID: "fixture-provider",
                    modelID: "answering-model",
                    ...(includeTokens
                        ? {
                              tokens: {
                                  input: usage.input,
                                  output: usage.output ?? 0,
                                  cache: {
                                      read: usage.cacheRead ?? 0,
                                      write: usage.cacheWrite ?? 0,
                                  },
                              },
                          }
                        : {}),
                },
                parts,
            },
        ];
    };

    const client = {
        backgroundSessionsAreHidden: true,
        session: {
            create: async () => ({ data: { id: `ses_child_${++counter}` } }),
            prompt: async (args: { path: { id: string }; body: unknown }) => {
                const sessionId = args.path.id;
                const question = findQuestion(promptTextOf(args.body));
                sessionQuestion.set(sessionId, question);
                const outcome = outcomeFor(question);
                sessionOutcome.set(sessionId, outcome);
                attempts.push({ question, sessionId, timeoutMs: 0 });
                if (outcome.kind === "fail") {
                    await outcome.beforeThrow?.();
                    throw typeof outcome.error === "function"
                        ? outcome.error(sessionId)
                        : outcome.error;
                }
                return { data: {} };
            },
            messages: async (args: { path: { id: string } }) => {
                const sessionId = args.path.id;
                const outcome = sessionOutcome.get(sessionId) ?? { kind: "refresh" as const };
                return {
                    data: buildMessages(sessionId, sessionQuestion.get(sessionId) ?? "", outcome),
                };
            },
            update: async () => ({}),
            delete: async () => ({}),
        },
    };

    const hiddenCompletionExecutor: HiddenCompletionExecutor = {
        capabilities: { tools: true, harness: "opencode2" },
        open: async (identity) => {
            const id = `ses_child_${++counter}`;
            openTimeout.set(id, identity.timeoutMs);
            return { id };
        },
        attempt: async (handle, request) => {
            const sessionId = handle.id;
            const question = findQuestion(promptTextOf(request.body));
            sessionQuestion.set(sessionId, question);
            const outcome = outcomeFor(question);
            sessionOutcome.set(sessionId, outcome);
            attempts.push({
                question,
                sessionId,
                timeoutMs: openTimeout.get(sessionId) ?? 0,
            });
            if (outcome.kind === "fail") {
                await outcome.beforeThrow?.();
                throw typeof outcome.error === "function"
                    ? outcome.error(sessionId)
                    : outcome.error;
            }
        },
        collect: async (handle) => {
            const outcome = sessionOutcome.get(handle.id) ?? { kind: "refresh" as const };
            const question = sessionQuestion.get(handle.id) ?? "";
            const usage = outcome.usage ?? defaultUsage;
            const answer =
                outcome.kind === "fail"
                    ? "partial"
                    : (outcome.answer ?? refreshedAnswerFor(question));
            return {
                text:
                    outcome.kind === "bad-answer"
                        ? outcome.text
                        : outcome.kind === "fail"
                          ? (outcome.messageText ?? answer)
                          : (outcome.messageText ?? JSON.stringify({ answer })),
                lengthCapped: false,
                usage: {
                    input: usage.input,
                    output: usage.output ?? 0,
                    cacheRead: usage.cacheRead ?? 0,
                    cacheWrite: usage.cacheWrite ?? 0,
                },
                messages: buildMessages(handle.id, question, outcome),
            };
        },
        collectPartial: async (handle) => {
            const outcome = sessionOutcome.get(handle.id) ?? { kind: "refresh" as const };
            const question = sessionQuestion.get(handle.id) ?? "";
            const usage = outcome.usage ?? defaultUsage;
            return {
                text:
                    outcome.kind === "bad-answer"
                        ? outcome.text
                        : outcome.kind === "fail"
                          ? (outcome.messageText ?? "")
                          : JSON.stringify({
                                answer: outcome.answer ?? refreshedAnswerFor(question),
                            }),
                lengthCapped: false,
                usage: {
                    input: usage.input,
                    output: usage.output ?? 0,
                    cacheRead: usage.cacheRead ?? 0,
                    cacheWrite: usage.cacheWrite ?? 0,
                },
                messages: buildMessages(handle.id, question, outcome),
            };
        },
        close: async () => {},
    };

    return {
        attempts,
        args:
            kind === "client"
                ? { client: client as unknown as PluginContext["client"] }
                : { hiddenCompletionExecutor },
    };
}

function directRefreshArgs(
    carrierArgs:
        | Pick<RefreshPrimersArgs, "client">
        | Pick<RefreshPrimersArgs, "hiddenCompletionExecutor">,
    db: Database,
    extra: Partial<RefreshPrimersArgs> = {},
): RefreshPrimersArgs {
    const holderId = "primer-holder";
    const leaseKey = "primer-lease";
    const leaseAcquisition = acquireLeaseWithAcquisition(db, holderId, leaseKey);
    if (!leaseAcquisition) throw new Error("fixture lease unavailable");
    return {
        db,
        ...carrierArgs,
        projectIdentity: ISOLATION_PROJECT,
        parentSessionId: PARENT_SESSION,
        sessionDirectory: "/fixture/primer-refresh",
        holderId,
        leaseKey,
        leaseAcquisition,
        deadline: Date.now() + 120_000,
        tokenBudget: 350_000,
        rawProviderFactory: originRawProviderFactory(),
        ...extra,
    };
}

function makeTaskExecutor(
    carrierArgs:
        | Pick<RefreshPrimersArgs, "client">
        | Pick<RefreshPrimersArgs, "hiddenCompletionExecutor">,
    extraDeps: Record<string, unknown> = {},
) {
    return createDreamTaskExecutor({
        ...carrierArgs,
        parentSessionId: PARENT_SESSION,
        sessionDirectory: "/fixture/primer-refresh",
        openOpenCodeDb: () => null,
        primerRawProviderFactory: originRawProviderFactory(),
        ...extraDeps,
    });
}

async function runTaskOnce(
    db: Database,
    executor: ReturnType<typeof makeTaskExecutor>,
    extraConfig: Partial<DreamTaskRuntimeConfig> = {},
) {
    const holderId = "executor-holder";
    const leaseKey = TASK_LEASE_KEY;
    const leaseAcquisition = acquireLeaseWithAcquisition(db, holderId, leaseKey);
    if (!leaseAcquisition) throw new Error("executor lease unavailable");
    try {
        return await executor(
            {
                task: "refresh-primers",
                schedule: "",
                timeoutMinutes: 10,
                tokenBudget: 350_000,
                ...extraConfig,
            },
            { db, projectIdentity: ISOLATION_PROJECT, holderId, leaseKey, leaseAcquisition },
        );
    } finally {
        releaseLease(db, holderId, leaseKey);
    }
}

function invocationRows(db: Database) {
    return getSubagentInvocations(db, PARENT_SESSION, { subagent: "dreamer", limit: 100 }).sort(
        (a, b) => a.id - b.id,
    );
}

function promptTokensOfRow(row: {
    inputTokens: number;
    cacheReadTokens: number;
    cacheWriteTokens: number;
}) {
    return row.inputTokens + row.cacheReadTokens + row.cacheWriteTokens;
}

function latestDreamRunTask(db: Database) {
    const runs = getDreamRuns(db, ISOLATION_PROJECT, 50).sort((a, b) => a.id - b.id);
    const latest = runs.at(-1);
    if (!latest) throw new Error("expected a dream_runs row");
    const tasks = JSON.parse(latest.tasks_json) as Array<{
        name: string;
        status?: string;
        error?: string;
        progress?: string;
        tokenBudget?: { spent: number };
        children?: Array<{ sessionId: string; promptTokens: number }>;
    }>;
    return { row: latest, task: tasks[0]! };
}

describe.each<CarrierKind>([
    "client",
    "hidden",
])("refresh-primers failure isolation (%s)", (kind) => {
    test("first primer over budget, second refreshed: run completed with one failed and the spend of both", async () => {
        const db = freshIsolationDb();
        const logSpy = spyOn(logger, "log").mockImplementation(() => {});
        try {
            const q1 = "Where is the alpha cache stored?";
            const q2 = "Where is the beta index stored?";
            const ids = seedIsolationPrimers(db, [
                { question: q1, answer: "old alpha", lastObservedAt: 1_000 },
                { question: q2, answer: "old beta", lastObservedAt: 2_000 },
            ]);
            const carrier = makeCarrier(kind, [q1, q2], (question) =>
                question === q1
                    ? {
                          kind: "fail",
                          error: (sessionId) => new DreamTokenBudgetExceeded(sessionId, 350_000),
                          usage: { input: 300_000, cacheRead: 50_000, output: 4_000 },
                      }
                    : {
                          kind: "refresh",
                          usage: { input: 60_000, cacheRead: 10_000, output: 2_000 },
                      },
            );
            const outcome = await runTaskOnce(db, makeTaskExecutor(carrier.args));

            expect(outcome.status).toBe("completed");
            expect(outcome.detail).toContain("refreshed=1");
            expect(outcome.detail).toContain("failed=1");
            expect(outcome.schedulePatch?.taskStateJson).toBeTruthy();
            expect(
                JSON.parse(outcome.schedulePatch?.taskStateJson ?? "{}").unsavedPrimerIds,
            ).toEqual([ids[0]]);
            expect(carrier.attempts.map((attempt) => attempt.question)).toEqual([q1, q2]);

            const primersById = new Map(
                getActivePrimers(db, ISOLATION_PROJECT).map((p) => [p.id, p]),
            );
            expect(primersById.get(ids[0])?.answer).toBe("old alpha");
            expect(primersById.get(ids[1])?.answer).toBe(refreshedAnswerFor(q2));

            const lines = logSpy.mock.calls.map((call) => String(call[0]));
            expect(
                lines.some(
                    (line) =>
                        line.includes(`primer #${ids[0]}`) &&
                        line.includes("token_budget") &&
                        line.includes("[dreamer] refresh-primers failed"),
                ),
            ).toBe(true);
            expect(
                lines.some(
                    (line) =>
                        line.includes("[dreamer] refresh-primers:") &&
                        line.includes("refreshed=1") &&
                        line.includes("failed=1"),
                ),
            ).toBe(true);

            // Invocation rows: failed child carries its spend, completed child too.
            const invocations = invocationRows(db);
            expect(invocations).toHaveLength(2);
            expect(invocations[0].status).not.toBe("completed");
            expect(promptTokensOfRow(invocations[0])).toBeGreaterThanOrEqual(350_000);
            expect(invocations[0].inputTokens).toBe(300_000);
            expect(invocations[0].cacheReadTokens).toBe(50_000);
            expect(invocations[0].outputTokens).toBe(4_000);
            expect(invocations[1].status).toBe("completed");
            expect(invocations[1].inputTokens).toBe(60_000);
            expect(invocations[1].cacheReadTokens).toBe(10_000);

            // The task's own dream_runs row sums what both children spent.
            const { row, task } = latestDreamRunTask(db);
            expect(task.status).toBe("completed");
            expect(task.progress).toContain("failed=1");
            expect(task.progress).toContain("refreshed=1");
            expect(row.tasks_failed).toBe(0);
            expect(task.tokenBudget?.spent).toBe(420_000);
            expect(task.children).toHaveLength(2);
            expect(task.children?.reduce((sum, child) => sum + child.promptTokens, 0)).toBe(
                420_000,
            );
        } finally {
            logSpy.mockRestore();
            db.close();
        }
    });

    test("no usable answer, model error and time over each fail only their own primer; a checked primer is banked", async () => {
        const db = freshIsolationDb();
        const logSpy = spyOn(logger, "log").mockImplementation(() => {});
        try {
            const questions = [
                "Primer one about alpha?",
                "Primer two about beta?",
                "Primer three about gamma?",
                "Primer four about delta?",
                "Primer five about epsilon?",
            ];
            const ids = seedIsolationPrimers(
                db,
                questions.map((question, index) => ({
                    question,
                    answer: `old ${index}`,
                    lastObservedAt: 1_000 + index,
                })),
            );
            const carrier = makeCarrier(kind, questions, (question) => {
                switch (question) {
                    case questions[0]:
                        return { kind: "bad-answer", text: "this is prose, not JSON" };
                    case questions[1]:
                        return {
                            kind: "fail",
                            error: new Error("503 Service Unavailable: provider overloaded"),
                            usage: { input: 5_000, output: 0, cacheRead: 0, cacheWrite: 0 },
                        };
                    case questions[2]:
                        return {
                            kind: "fail",
                            error: new Error("prompt timed out after 45000ms"),
                            usage: { input: 7_000, output: 50, cacheRead: 0, cacheWrite: 0 },
                        };
                    case questions[3]:
                        // Child answered but produced no successful investigation tool
                        // result: the primer was checked, not refreshed and not failed.
                        return { kind: "check", answer: "unchanged" };
                    default:
                        return { kind: "refresh" };
                }
            });
            const outcome = await runTaskOnce(db, makeTaskExecutor(carrier.args));

            expect(outcome.status).toBe("completed");
            expect(outcome.detail).toBe("refresh-primers: refreshed=1 skipped=1 failed=3");
            expect(carrier.attempts.map((attempt) => attempt.question)).toEqual(questions);
            expect(
                JSON.parse(outcome.schedulePatch?.taskStateJson ?? "{}").unsavedPrimerIds,
            ).toEqual([ids[0], ids[1], ids[2], ids[3]]);
            expect(invocationRows(db)).toHaveLength(5);

            const lines = logSpy.mock.calls.map((call) => String(call[0]));
            for (const id of [ids[0], ids[1], ids[2]]) {
                expect(
                    lines.some(
                        (line) =>
                            line.includes("[dreamer] refresh-primers failed") &&
                            line.includes(`primer #${id}`),
                    ),
                ).toBe(true);
            }
            expect(lines.some((line) => line.includes("no JSON"))).toBe(true);
            expect(lines.some((line) => line.includes("overloaded"))).toBe(true);
            expect(lines.some((line) => line.includes("timed out"))).toBe(true);
        } finally {
            logSpy.mockRestore();
            db.close();
        }
    });

    test("all tried primers over budget: task fails with the first error, both children attempted and spend recorded, status surfaces show failure", async () => {
        const db = freshIsolationDb();
        try {
            const q1 = "Over-budget primer one?";
            const q2 = "Over-budget primer two?";
            const ids = seedIsolationPrimers(db, [{ question: q1 }, { question: q2 }]);
            const carrier = makeCarrier(kind, [q1, q2], (question) => ({
                kind: "fail",
                error: (sessionId: string) =>
                    new DreamTokenBudgetExceeded(sessionId, question === q1 ? 111_000 : 222_000),
                usage: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0 },
                includeUsageInMessages: false,
            }));
            const outcome = await runTaskOnce(db, makeTaskExecutor(carrier.args));

            // Both over-budget primers were tried before giving up (not stopped at #1).
            expect(carrier.attempts.map((attempt) => attempt.question)).toEqual([q1, q2]);
            expect(outcome.status).toBe("failed");
            // The failed run reports the first error (111000), not the second (222000).
            expect(outcome.error).toContain("111000");
            expect(outcome.error).not.toContain("222000");
            expect(outcome.transient).toBe(false);

            const invocations = invocationRows(db);
            expect(invocations).toHaveLength(2);
            expect(promptTokensOfRow(invocations[0])).toBeGreaterThanOrEqual(111_000);
            expect(invocations[0].inputTokens).toBeGreaterThanOrEqual(111_000);
            expect(promptTokensOfRow(invocations[1])).toBeGreaterThanOrEqual(222_000);

            const { row, task } = latestDreamRunTask(db);
            expect(row.tasks_failed).toBe(1);
            expect(row.tasks_succeeded).toBe(0);
            expect(task.status).toBe("failed");
            expect(task.error).toContain("111000");
            expect(task.tokenBudget?.spent).toBe(333_000);

            // Next run through the scheduler records last_status = failed and last_error
            // in task_schedule_state, which is what /ctx-status reads.
            const manualCarrier = makeCarrier(kind, [q1, q2], (question: string) => ({
                kind: "fail",
                error: (sessionId: string) =>
                    new DreamTokenBudgetExceeded(sessionId, question === q1 ? 111_000 : 222_000),
                messagesThrow: true,
            }));
            const manual = await runManualDream({
                db,
                projectIdentity: ISOLATION_PROJECT,
                tasks: [
                    {
                        task: "refresh-primers",
                        schedule: "",
                        timeoutMinutes: 10,
                        tokenBudget: 350_000,
                    },
                ],
                executor: makeTaskExecutor(manualCarrier.args),
                task: "refresh-primers",
                projectMemoryEnabled: true,
            });
            expect(manual.failed).toContain("refresh-primers");
            expect(manual.ran).not.toContain("refresh-primers");
            const schedule = getTaskScheduleState(db, ISOLATION_PROJECT, "refresh-primers");
            expect(schedule?.lastStatus).toBe("failed");
            expect(schedule?.lastError).toContain("111000");
            expect(
                getFailingDreamTasks(db, ISOLATION_PROJECT).map((failure) => failure.task),
            ).toContain("refresh-primers");
            expect(JSON.parse(schedule?.taskStateJson ?? "{}").unsavedPrimerIds).toEqual(ids);
        } finally {
            db.close();
        }
    });

    test("a checked primer alongside a failed one still completes the task (at least one refreshed or checked)", async () => {
        const db = freshIsolationDb();
        try {
            const q1 = "Fails over budget?";
            const q2 = "Checked but ungrounded?";
            seedIsolationPrimers(db, [{ question: q1 }, { question: q2 }]);
            const carrier = makeCarrier(kind, [q1, q2], (question) =>
                question === q1
                    ? {
                          kind: "fail",
                          error: (sessionId: string) =>
                              new DreamTokenBudgetExceeded(sessionId, 40_000),
                          messagesThrow: true,
                      }
                    : { kind: "check", answer: "still the same" },
            );
            const result = await refreshPrimers(
                directRefreshArgs(carrier.args, db, {
                    deadline: Date.now() + 60_000,
                }),
            );
            expect(result.refreshed).toBe(0);
            expect(result.skipped).toBe(1);
            expect(result.failed).toBe(1);
        } finally {
            db.close();
        }
    });

    test("over-budget child without readable messages records at least error.spent", async () => {
        const db = freshIsolationDb();
        try {
            const q1 = "Unreadable over-budget child?";
            seedIsolationPrimers(db, [{ question: q1 }]);
            const carrier = makeCarrier(kind, [q1], () => ({
                kind: "fail",
                error: (sessionId: string) => new DreamTokenBudgetExceeded(sessionId, 123_456),
                usage: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0 },
                messagesThrow: true,
            }));
            const outcome = await runTaskOnce(db, makeTaskExecutor(carrier.args));
            expect(outcome.status).toBe("failed");
            const invocations = invocationRows(db);
            expect(invocations).toHaveLength(1);
            expect(invocations[0].status).not.toBe("completed");
            expect(invocations[0].inputTokens).toBeGreaterThanOrEqual(123_456);
            expect(promptTokensOfRow(invocations[0])).toBeGreaterThanOrEqual(123_456);
            expect(latestDreamRunTask(db).task.tokenBudget?.spent).toBeGreaterThanOrEqual(123_456);
        } finally {
            db.close();
        }
    });

    test("prefers the failed child's real usage numbers when they cover the spend", async () => {
        const db = freshIsolationDb();
        try {
            const q1 = "Over-budget child with real cache usage?";
            seedIsolationPrimers(db, [{ question: q1 }]);
            const carrier = makeCarrier(kind, [q1], () => ({
                kind: "fail",
                error: (sessionId: string) => new DreamTokenBudgetExceeded(sessionId, 350_000),
                usage: { input: 200_000, output: 7_000, cacheRead: 180_000, cacheWrite: 0 },
                ...(kind === "hidden" ? { includeUsageInMessages: false } : {}),
            }));
            const outcome = await runTaskOnce(db, makeTaskExecutor(carrier.args));
            expect(outcome.status).toBe("failed");
            const invocations = invocationRows(db);
            expect(invocations).toHaveLength(1);
            expect(invocations[0].modelId).toBe("answering-model");
            expect(invocations[0].inputTokens).toBe(200_000);
            expect(invocations[0].cacheReadTokens).toBe(180_000);
            expect(invocations[0].outputTokens).toBe(7_000);
            expect(latestDreamRunTask(db).task.tokenBudget?.spent).toBe(380_000);
        } finally {
            db.close();
        }
    });

    test("a refused sign-in, a missing model or used-up quota ends the run at the second primer", async () => {
        for (const [message, transient] of [
            ["401 Unauthorized: invalid API key", false],
            ["Model not found: provider/does-not-exist", false],
            ["insufficient_quota: account quota used up", false],
            // "please" is no lost lease.
            ["Your credit balance is too low. Please purchase credits.", false],
            ["503 Service Unavailable: provider overloaded", true],
        ] as const) {
            const db = freshIsolationDb();
            try {
                const questions = ["Wide primer 1?", "Wide primer 2?", "Wide primer 3?"];
                const ids = seedIsolationPrimers(
                    db,
                    questions.map((question) => ({ question })),
                );
                const carrier = makeCarrier(kind, questions, () => ({
                    kind: "fail",
                    error: new Error(message),
                    usage: { input: 500, output: 0, cacheRead: 0, cacheWrite: 0 },
                }));
                const outcome = await runTaskOnce(db, makeTaskExecutor(carrier.args));
                expect(outcome.status).toBe("failed");
                expect(outcome.transient).toBe(transient);
                expect(outcome.error).toContain(message.slice(0, 20));
                expect(carrier.attempts.map(({ question }) => question)).toEqual(
                    questions.slice(0, 2),
                );
                expect(invocationRows(db)).toHaveLength(2);
                // The next run starts with the primer this one didn't reach.
                const state = getTaskScheduleState(db, ISOLATION_PROJECT, "refresh-primers");
                expect(JSON.parse(state?.taskStateJson ?? "{}").unsavedPrimerIds).toEqual(
                    ids.slice(0, 2),
                );
            } finally {
                db.close();
            }
        }
    });

    test("a primer whose prompt is too long for the model keeps no other from its turn", async () => {
        const db = freshIsolationDb();
        try {
            const questions = ["Too long?", "Second?", "Too long as well?", "Fourth?", "Fifth?"];
            const ids = seedIsolationPrimers(
                db,
                questions.map((question) => ({ question })),
            );
            const carrier = makeCarrier(kind, questions, (question) =>
                question.startsWith("Too long")
                    ? {
                          kind: "fail",
                          error: new Error("prompt is too long: 213012 tokens > 200000 maximum"),
                      }
                    : { kind: "refresh" },
            );
            const outcome = await runTaskOnce(db, makeTaskExecutor(carrier.args));
            expect(outcome.status).toBe("completed");
            expect(outcome.detail).toBe("refresh-primers: refreshed=3 skipped=0 failed=2");
            expect(
                JSON.parse(outcome.schedulePatch?.taskStateJson ?? "{}").unsavedPrimerIds,
            ).toEqual([ids[0], ids[2]]);
        } finally {
            db.close();
        }
    });

    test("a primer the model did answer proves the sign-in works, even when it failed", async () => {
        const db = freshIsolationDb();
        try {
            const questions = ["Refused?", "Over budget?", "Refused again?", "Last?"];
            seedIsolationPrimers(
                db,
                questions.map((question) => ({ question })),
            );
            const carrier = makeCarrier(kind, questions, (question) => {
                if (question === "Last?") return { kind: "refresh" };
                return {
                    kind: "fail",
                    error: (sessionId: string) =>
                        question === "Over budget?"
                            ? new DreamTokenBudgetExceeded(sessionId, 12_000)
                            : new Error("400 Bad Request"),
                };
            });
            const outcome = await runTaskOnce(db, makeTaskExecutor(carrier.args));
            expect(outcome.status).toBe("completed");
            expect(carrier.attempts).toHaveLength(questions.length);
        } finally {
            db.close();
        }
    });

    test("a child whose answer could not be saved is recorded once, with what it used", async () => {
        const db = freshIsolationDb();
        try {
            const question = "Answered, then the lease was gone?";
            seedIsolationPrimers(db, [{ question }]);
            const carrier = makeCarrier(kind, [question], () => {
                releaseLease(db, "executor-holder", TASK_LEASE_KEY);
                return {
                    kind: "refresh",
                    usage: { input: 9_000, output: 10, cacheRead: 0, cacheWrite: 0 },
                };
            });
            const outcome = await runTaskOnce(db, makeTaskExecutor(carrier.args));
            expect(outcome.status).toBe("failed");
            const rows = invocationRows(db);
            expect(rows.map((row) => row.status)).toEqual(["completed"]);
            expect(promptTokensOfRow(rows[0])).toBe(9_000);
        } finally {
            db.close();
        }
    });

    test("lease lost in the middle stops at once even when the child error looks per-primer", async () => {
        const db = freshIsolationDb();
        try {
            const questions = ["Lease primer 1?", "Lease primer 2?", "Lease primer 3?"];
            const ids = seedIsolationPrimers(db, [
                { question: questions[0], answer: "old 0" },
                { question: questions[1], answer: "old 1" },
                { question: questions[2], answer: "old 2" },
            ]);
            const carrier = makeCarrier(kind, questions, (question) => {
                if (question === questions[0]) return { kind: "refresh" };
                return {
                    kind: "fail",
                    error: (sessionId: string) => new DreamTokenBudgetExceeded(sessionId, 10_000),
                    beforeThrow: () => {
                        // Another worker takes the lease mid-run (bumps generation).
                        releaseLease(db, "executor-holder", TASK_LEASE_KEY);
                        const taken = acquireLeaseWithAcquisition(
                            db,
                            "other-holder",
                            TASK_LEASE_KEY,
                        );
                        expect(taken).not.toBeNull();
                    },
                };
            });
            const holderId = "executor-holder";
            const leaseAcquisition = acquireLeaseWithAcquisition(db, holderId, TASK_LEASE_KEY);
            expect(leaseAcquisition).not.toBeNull();
            const outcome = await makeTaskExecutor(carrier.args)(
                { task: "refresh-primers", schedule: "", timeoutMinutes: 10, tokenBudget: 350_000 },
                {
                    db,
                    projectIdentity: ISOLATION_PROJECT,
                    holderId,
                    leaseKey: TASK_LEASE_KEY,
                    leaseAcquisition: leaseAcquisition!,
                },
            );
            expect(outcome.status).toBe("failed");
            expect(outcome.error).toMatch(/lease/i);
            expect(outcome.transient).toBe(true);
            expect(carrier.attempts.map((attempt) => attempt.question)).toEqual([
                questions[0],
                questions[1],
            ]);
            const primersById = new Map(
                getActivePrimers(db, ISOLATION_PROJECT).map((p) => [p.id, p]),
            );
            expect(primersById.get(ids[0])?.answer).toBe(refreshedAnswerFor(questions[0]));
            expect(primersById.get(ids[2])?.answer).toBe("old 2");
        } finally {
            db.close();
        }
    });

    test("run abort stops at once instead of failing only that primer", async () => {
        const db = freshIsolationDb();
        try {
            const questions = ["Aborted primer 1?", "Aborted primer 2?"];
            seedIsolationPrimers(
                db,
                questions.map((question) => ({ question })),
            );
            const carrier = makeCarrier(kind, questions, (question) =>
                question === questions[0]
                    ? {
                          kind: "fail",
                          error: Object.assign(new Error("The operation was aborted"), {
                              name: "AbortError",
                          }),
                      }
                    : { kind: "refresh" },
            );
            await expect(refreshPrimers(directRefreshArgs(carrier.args, db))).rejects.toThrow(
                "The operation was aborted",
            );
            expect(carrier.attempts).toHaveLength(1);
        } finally {
            db.close();
        }
    });

    test("a step limit and an empty answer fail only their own primer", async () => {
        const db = freshIsolationDb();
        try {
            const questions = ["Too many steps?", "Nothing written?", "Fine?"];
            seedIsolationPrimers(
                db,
                questions.map((question) => ({ question })),
            );
            const carrier = makeCarrier(kind, questions, (question) => {
                if (question === questions[0]) {
                    return { kind: "fail", error: new HiddenAgentStepLimit("dreamer", 30) };
                }
                return question === questions[1]
                    ? { kind: "bad-answer", text: "" }
                    : { kind: "refresh" };
            });
            const outcome = await runTaskOnce(db, makeTaskExecutor(carrier.args));
            expect(outcome.detail).toBe("refresh-primers: refreshed=1 skipped=0 failed=2");
        } finally {
            db.close();
        }
    });

    test("a lease lost between two primers starts no further child", async () => {
        const db = freshIsolationDb();
        try {
            const questions = ["Before the loss?", "After the loss?"];
            seedIsolationPrimers(
                db,
                questions.map((question) => ({ question })),
            );
            const carrier = makeCarrier(kind, questions, () => ({ kind: "refresh" }));
            const run = refreshPrimers(
                directRefreshArgs(carrier.args, db, {
                    onProgress: () => releaseLease(db, "primer-holder", "primer-lease"),
                }),
            );
            await expect(run).rejects.toThrow("Dream lease lost during refresh-primers");
            expect(carrier.attempts).toHaveLength(1);
        } finally {
            db.close();
        }
    });

    test("a lease lost during the last primer is the run's error, not the primer's", async () => {
        const db = freshIsolationDb();
        try {
            const question = "Lost while this one ran?";
            seedIsolationPrimers(db, [{ question }]);
            const carrier = makeCarrier(kind, [question], () => ({
                kind: "fail",
                error: (sessionId: string) => new DreamTokenBudgetExceeded(sessionId, 12_000),
                beforeThrow: () => releaseLease(db, "primer-holder", "primer-lease"),
            }));
            await expect(refreshPrimers(directRefreshArgs(carrier.args, db))).rejects.toThrow(
                "Dream lease lost during refresh-primers",
            );
        } finally {
            db.close();
        }
    });

    test("a lost lease ends a child that never answers", async () => {
        const db = freshIsolationDb();
        const timers = spyOn(globalThis, "setInterval");
        try {
            const question = "Lost while this one is silent?";
            seedIsolationPrimers(db, [{ question }]);
            const carrier = makeCarrier(kind, [question], () => ({
                kind: "fail",
                error: new Error("unreachable"),
                beforeThrow: () => {
                    releaseLease(db, "primer-holder", "primer-lease");
                    acquireLeaseWithAcquisition(db, "another process", "primer-lease");
                    // The lease's heartbeat, which would come 40 seconds later.
                    const beat = timers.mock.calls.find(([, delay]) => delay === 40_000)?.[0];
                    (beat as () => void)();
                    return new Promise<void>(() => {});
                },
            }));
            const run = refreshPrimers(
                directRefreshArgs(carrier.args, db, {
                    manualShutdown: new AbortController().signal,
                }),
            );
            await expect(run).rejects.toThrow("Dream lease lost during refresh-primers");
        } finally {
            timers.mockRestore();
            db.close();
        }
    });

    test("a run that lost its lease after the last primer writes no list for the next night", async () => {
        const db = freshIsolationDb();
        try {
            const questions = ["Which one fails?", "Which one is the last?"];
            seedIsolationPrimers(
                db,
                questions.map((question) => ({ question })),
            );
            const carrier = makeCarrier(kind, questions, (question) =>
                question === questions[0]
                    ? {
                          kind: "fail",
                          error: (sessionId: string) =>
                              new DreamTokenBudgetExceeded(sessionId, 12_000),
                      }
                    : { kind: "refresh" },
            );
            const run = refreshPrimers(
                directRefreshArgs(carrier.args, db, {
                    onProgress: (done) => {
                        if (done === questions.length)
                            releaseLease(db, "primer-holder", "primer-lease");
                    },
                }),
            );
            await expect(run).rejects.toThrow();
            expect(carrier.attempts).toHaveLength(questions.length);
            expect(
                getTaskScheduleState(db, ISOLATION_PROJECT, "refresh-primers")?.taskStateJson,
            ).toBeFalsy();
        } finally {
            db.close();
        }
    });

    test("a stop ends a child that never answers, and before the start it starts none", async () => {
        const db = freshIsolationDb();
        const shutdown = new AbortController();
        const stopped = new Error("stopped by the person");
        try {
            const question = "Does this one ever answer?";
            seedIsolationPrimers(db, [{ question }]);
            const carrier = makeCarrier(kind, [question], () => ({
                kind: "fail",
                error: new Error("unreachable"),
                beforeThrow: () => {
                    shutdown.abort(stopped);
                    return new Promise<void>(() => {});
                },
            }));
            const executor = makeTaskExecutor(carrier.args, { manualShutdown: shutdown.signal });
            await expect(runTaskOnce(db, executor)).rejects.toThrow("stopped by the person");
            expect(carrier.attempts).toHaveLength(1);

            const again = refreshPrimers(
                directRefreshArgs(carrier.args, db, { manualShutdown: shutdown.signal }),
            );
            await expect(again).rejects.toThrow("stopped by the person");
            expect(carrier.attempts).toHaveLength(1);
        } finally {
            db.close();
        }
    });

    test("person stops the run / host shuts down (manualShutdown) stops at once and propagates abort", async () => {
        const db = freshIsolationDb();
        const shutdown = new AbortController();
        try {
            const questions = ["Shutdown primer 1?", "Shutdown primer 2?"];
            seedIsolationPrimers(
                db,
                questions.map((question) => ({ question })),
            );
            const carrier = makeCarrier(kind, questions, (question) =>
                question === questions[0]
                    ? {
                          kind: "fail",
                          error: Object.assign(new Error("aborted"), { name: "AbortError" }),
                          beforeThrow: () => {
                              shutdown.abort();
                          },
                      }
                    : { kind: "refresh" },
            );
            await expect(
                runTaskOnce(
                    db,
                    makeTaskExecutor(carrier.args, { manualShutdown: shutdown.signal }),
                ),
            ).rejects.toThrow();
            expect(carrier.attempts).toHaveLength(1);
        } finally {
            db.close();
        }
    });
});

test("an early primer failure leaves its unused time slice to the primers that follow", async () => {
    const db = freshIsolationDb();
    try {
        const q1 = "Fast over-budget primer?";
        const q2 = "Later primer that gets the spare time?";
        seedIsolationPrimers(db, [{ question: q1 }, { question: q2 }]);
        const carrier = makeCarrier("hidden", [q1, q2], (question) =>
            question === q1
                ? {
                      kind: "fail",
                      error: (sessionId: string) => new DreamTokenBudgetExceeded(sessionId, 50_000),
                  }
                : { kind: "refresh" },
        );
        const result = await refreshPrimers(
            directRefreshArgs(carrier.args, db, {
                // 40s total: first slice ~20s, remaining slice ~40s after early failure.
                deadline: Date.now() + 40_000,
            }),
        );
        expect(result.refreshed).toBe(1);
        expect(result.failed).toBe(1);
        expect(carrier.attempts).toHaveLength(2);
        const firstSlice = carrier.attempts[0].timeoutMs;
        const secondSlice = carrier.attempts[1].timeoutMs;
        expect(firstSlice).toBeGreaterThan(15_000);
        expect(firstSlice).toBeLessThanOrEqual(20_000);
        expect(secondSlice).toBeGreaterThan(35_000);
        expect(secondSlice).toBeGreaterThan(firstSlice);
    } finally {
        db.close();
    }
});

describe.each<CarrierKind>(["client", "hidden"])("refresh-primers failed ordering (%s)", (kind) => {
    test("last night's failed primer is tried last the next night, then returns to its normal place after succeeding", async () => {
        const db = freshIsolationDb();
        try {
            const qA = "Primer A about cache invalidation?";
            const qB = "Primer B about compaction?";
            const qC = "Primer C about tagging?";
            const [idA, idB, idC] = seedIsolationPrimers(db, [
                { question: qA, answer: "old A", answerRefreshedAt: 1_000, lastObservedAt: 5_000 },
                { question: qB, answer: "old B", answerRefreshedAt: 2_000, lastObservedAt: 5_000 },
                { question: qC, answer: "old C", answerRefreshedAt: 3_000, lastObservedAt: 5_000 },
            ]);

            let outcomeFor: (question: string) => ChildOutcome = (question) =>
                question === qA
                    ? {
                          kind: "fail",
                          error: (sessionId: string) =>
                              new DreamTokenBudgetExceeded(sessionId, 80_000),
                      }
                    : { kind: "refresh" };

            const runNight = async () => {
                const nightCarrier = makeCarrier(kind, [qA, qB, qC], (q) => outcomeFor(q));
                const outcome = await runTaskOnce(db, makeTaskExecutor(nightCarrier.args));
                if (outcome.schedulePatch?.taskStateJson !== undefined) {
                    // The scheduler commits schedulePatch via writeTaskScheduleState;
                    // refreshPrimers also persists it directly, so both agree here.
                    expect(
                        getTaskScheduleState(db, ISOLATION_PROJECT, "refresh-primers")
                            ?.taskStateJson,
                    ).toBe(outcome.schedulePatch.taskStateJson);
                }
                return { outcome, attempted: nightCarrier.attempts.map((a) => a.question) };
            };

            // Night 1: A naturally sorts first (oldest answerRefreshedAt) and fails; B and C refresh.
            const night1 = await runNight();
            expect(night1.outcome.status).toBe("completed");
            expect(night1.attempted).toEqual([qA, qB, qC]);
            const stateAfterNight1 = getTaskScheduleState(
                db,
                ISOLATION_PROJECT,
                "refresh-primers",
            )?.taskStateJson;
            expect(JSON.parse(stateAfterNight1 ?? "{}").unsavedPrimerIds).toEqual([idA]);
            // Task state lives in the existing taskStateJson column (last_checked_commit), no new column.
            const columns = db.prepare("PRAGMA table_info(task_schedule_state)").all() as Array<{
                name: string;
            }>;
            expect(columns.map((column) => column.name)).not.toContain("failed_primer_ids");

            // Make all three stale again without changing their relative staleness:
            // A (never refreshed on night 1) is still first by answerRefreshedAt.
            db.prepare("UPDATE primers SET last_observed_at = ? WHERE project_path = ?").run(
                Date.now() + 10_000,
                ISOLATION_PROJECT,
            );

            // Night 2: A must be tried after B and C; A now succeeds.
            outcomeFor = (question) =>
                question === qA
                    ? { kind: "refresh" }
                    : ({ kind: "check", answer: "still fine" } satisfies ChildOutcome);
            const night2 = await runNight();
            expect(night2.outcome.status).toBe("completed");
            expect(night2.attempted).toEqual([qB, qC, qA]);

            const stateAfterNight2 = getTaskScheduleState(
                db,
                ISOLATION_PROJECT,
                "refresh-primers",
            )?.taskStateJson;
            // B and C were only checked in night 2, which saves no answer either.
            expect(JSON.parse(stateAfterNight2 ?? "{}").unsavedPrimerIds).toEqual([idB, idC]);

            // Night 3: put A back at the front of the natural staleness order; with A
            // cleared from unsavedPrimerIds it must run in that normal first position.
            db.prepare(
                "UPDATE primers SET answer_refreshed_at = 1000, last_observed_at = ? WHERE id = ?",
            ).run(Date.now() + 20_000, idA);
            db.prepare("UPDATE primers SET last_observed_at = ? WHERE id IN (?, ?)").run(
                Date.now() + 20_000,
                idB,
                idC,
            );
            outcomeFor = () => ({ kind: "refresh" });
            const night3 = await runNight();
            expect(night3.outcome.status).toBe("completed");
            // B and C refreshed on night 1 (answerRefreshedAt ~night1 > 1000), so A is
            // back to its normal first place rather than pinned to the end.
            expect(night3.attempted).toEqual([qA, qB, qC]);
            expect(night3.outcome.schedulePatch?.taskStateJson).toBe('{"unsavedPrimerIds":[]}');
        } finally {
            db.close();
        }
    });

    test("failed ids persist in task_schedule_state even when refreshPrimers is called directly", async () => {
        const db = freshIsolationDb();
        try {
            const qA = "Direct state A?";
            const qB = "Direct state B?";
            seedIsolationPrimers(db, [
                { question: qA, answer: "old A", answerRefreshedAt: 1_000, lastObservedAt: 5_000 },
                { question: qB, answer: "old B", answerRefreshedAt: 2_000, lastObservedAt: 5_000 },
            ]);
            const night1Carrier = makeCarrier(kind, [qA, qB], (question) =>
                question === qA
                    ? {
                          kind: "fail",
                          error: (sessionId: string) =>
                              new DreamTokenBudgetExceeded(sessionId, 12_000),
                      }
                    : { kind: "refresh" },
            );
            const night1 = await refreshPrimers(directRefreshArgs(night1Carrier.args, db));
            expect(night1.failed).toBe(1);
            expect(night1.taskStateJson).toBeDefined();

            db.prepare("UPDATE primers SET last_observed_at = ? WHERE project_path = ?").run(
                Date.now() + 10_000,
                ISOLATION_PROJECT,
            );
            const night2Carrier = makeCarrier(kind, [qA, qB], () => ({ kind: "check" }));
            const night2 = await refreshPrimers(directRefreshArgs(night2Carrier.args, db));
            expect(night2.failed).toBe(0);
            expect(night2Carrier.attempts.map((a) => a.question)).toEqual([qB, qA]);
        } finally {
            db.close();
        }
    });
});

test("primers that never succeed don't keep the others from their turn, and take turns among themselves", async () => {
    const db = freshIsolationDb();
    try {
        const questions = [1, 2, 3, 4, 5, 6].map((n) => `Primer number ${n}?`);
        const ids = seedIsolationPrimers(
            db,
            questions.map((question, index) => ({
                question,
                answer: `old ${index}`,
                answerRefreshedAt: 1_000 + index,
                lastObservedAt: 5_000,
            })),
        );
        const last = questions[5];
        const night = async () => {
            db.prepare("UPDATE primers SET last_observed_at = ?").run(Date.now() + 10_000);
            const carrier = makeCarrier("client", questions, (question) =>
                question === last
                    ? { kind: "refresh" }
                    : {
                          kind: "fail",
                          error: (sessionId: string) =>
                              new DreamTokenBudgetExceeded(sessionId, 12_000),
                      },
            );
            await refreshPrimers(directRefreshArgs(carrier.args, db)).catch(() => {});
            const stored = getTaskScheduleState(
                db,
                ISOLATION_PROJECT,
                "refresh-primers",
            )?.taskStateJson;
            return {
                tried: carrier.attempts.map((attempt) => questions.indexOf(attempt.question) + 1),
                waiting: JSON.parse(stored ?? "{}").unsavedPrimerIds,
            };
        };

        // Five run each night. All five of the first night fail.
        expect((await night()).tried).toEqual([1, 2, 3, 4, 5]);
        const second = await night();
        expect(second.tried).toEqual([6, 1, 2, 3, 4]);
        expect(second.waiting).toEqual([4, 0, 1, 2, 3].map((index) => ids[index]));
        expect((await night()).tried).toEqual([6, 5, 1, 2, 3]);

        // A primer that is gone leaves the list.
        db.prepare("DELETE FROM primers WHERE id = ?").run(ids[0]);
        expect((await night()).waiting).not.toContain(ids[0]);
    } finally {
        db.close();
    }
});

test("a sign-in error OpenCode 1 records on the child ends the run at the second primer", async () => {
    const db = freshIsolationDb();
    try {
        seedIsolationPrimers(
            db,
            ["One?", "Two?", "Three?"].map((question) => ({ question })),
        );
        const started: string[] = [];
        let created = 0;
        const recorded = (id: string) => ({
            info: {
                id: `answer-${id}`,
                role: "assistant",
                time: { created: 1, completed: 2 },
                error: {
                    name: "ProviderAuthError",
                    data: { providerID: "anthropic", message: "invalid x-api-key" },
                },
            },
            parts: [],
        });
        const client = {
            backgroundSessionsAreHidden: true,
            session: {
                create: async () => ({ data: { id: `ses_auth_${++created}` } }),
                promptAsync: async ({ path }: { path: { id: string } }) => {
                    started.push(path.id);
                    return { data: undefined };
                },
                status: async () => ({ data: {} }),
                messages: async ({ path }: { path: { id: string } }) => ({
                    data: started.includes(path.id) ? [recorded(path.id)] : [],
                }),
                abort: async () => ({}),
                update: async () => ({}),
                delete: async () => ({}),
            },
        } as unknown as PluginContext["client"];
        const outcome = await runTaskOnce(db, makeTaskExecutor({ client }));
        expect(outcome.status).toBe("failed");
        expect(outcome.error).toContain("invalid x-api-key");
        expect(started).toHaveLength(2);
    } finally {
        db.close();
    }
});

test("Pi sync client transport: failed over-budget child records spend and the second primer still refreshes", async () => {
    const db = freshIsolationDb();
    try {
        const q1 = "Pi primer that runs over budget?";
        const q2 = "Pi primer that refreshes next?";
        seedIsolationPrimers(db, [{ question: q1 }, { question: q2 }]);
        const spentBySession = new Map<string, number>();
        const questionBySession = new Map<string, string>();
        let counter = 0;
        const attempted: string[] = [];
        const questions = [q1, q2];
        const piMessagesFor = (sessionId: string, question: string, ok: boolean) => [
            {
                info: { role: "assistant", finish: "stop" },
                usage: ok
                    ? { input: 40_000, output: 2_000, cacheRead: 10_000, cacheWrite: 0 }
                    : { input: 150_000, output: 1_000, cacheRead: 50_000, cacheWrite: 0 },
                parts: [
                    ...(ok
                        ? [
                              {
                                  type: "tool",
                                  tool: "read",
                                  callID: `pi-read-${sessionId}`,
                                  state: {
                                      status: "completed",
                                      input: { filePath: "/src/cache.ts" },
                                      output: "code",
                                  },
                              },
                          ]
                        : []),
                    {
                        type: "text",
                        text: JSON.stringify({ answer: ok ? refreshedAnswerFor(question) : "" }),
                    },
                ],
            },
        ];
        const piClient = {
            backgroundSessionsAreHidden: true,
            readChildTokenBudget: (sessionId: string) => ({
                budget: 350_000,
                spent: spentBySession.get(sessionId) ?? 0,
                finalizeFired: false,
                refusedCalls: 0,
                hardStopped: false,
            }),
            session: {
                create: async () => ({ data: { id: `pi_child_${++counter}` } }),
                prompt: async (args: {
                    path: { id: string };
                    body: { parts: Array<{ text?: string }> };
                }) => {
                    const sessionId = args.path.id;
                    const promptText = args.body.parts.map((part) => part.text ?? "").join("\n");
                    const question = questions.find((q) => promptText.includes(q)) ?? promptText;
                    questionBySession.set(sessionId, question);
                    attempted.push(question);
                    if (question === q1) {
                        spentBySession.set(sessionId, 200_000);
                        throw new DreamTokenBudgetExceeded(sessionId, 200_000);
                    }
                    spentBySession.set(sessionId, 50_000);
                    return { data: {} };
                },
                messages: async (args: { path: { id: string } }) => {
                    const failed = (spentBySession.get(args.path.id) ?? 0) >= 200_000;
                    return {
                        data: piMessagesFor(
                            args.path.id,
                            questionBySession.get(args.path.id) ?? q2,
                            !failed,
                        ),
                    };
                },
                update: async () => ({}),
                delete: async () => ({}),
            },
        };

        const holderId = "pi-holder";
        const leaseAcquisition = acquireLeaseWithAcquisition(db, holderId, TASK_LEASE_KEY);
        expect(leaseAcquisition).not.toBeNull();
        const outcome = await createDreamTaskExecutor({
            client: piClient as unknown as PluginContext["client"],
            parentSessionId: PARENT_SESSION,
            sessionDirectory: "/fixture/pi-primer",
            openOpenCodeDb: () => null,
        })(
            {
                task: "refresh-primers",
                schedule: "",
                timeoutMinutes: 10,
                tokenBudget: 350_000,
            },
            {
                db,
                projectIdentity: ISOLATION_PROJECT,
                holderId,
                leaseKey: TASK_LEASE_KEY,
                leaseAcquisition: leaseAcquisition!,
            },
        );

        expect(outcome.status).toBe("completed");
        expect(attempted).toEqual([q1, q2]);
        const invocations = invocationRows(db);
        expect(invocations).toHaveLength(2);
        expect(invocations[0].status).not.toBe("completed");
        // Pi messages carry usage on message.usage: 150_000 + 50_000 = 200_000 prompt.
        expect(promptTokensOfRow(invocations[0])).toBe(200_000);
        expect(latestDreamRunTask(db).task.tokenBudget?.spent).toBe(250_000);
    } finally {
        db.close();
    }
});
