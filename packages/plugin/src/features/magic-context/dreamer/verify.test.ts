/// <reference types="bun-types" />

import { afterEach, describe, expect, spyOn, test } from "bun:test";
import { execFileSync } from "node:child_process";
import { copyFileSync, mkdirSync, realpathSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";
import { createV1HiddenCompletionExecutor } from "../../../hooks/magic-context/compartment-runner-historian";
import * as shared from "../../../shared";
import { hiddenModelCooldowns } from "../../../shared/hidden-model-cooldown";
import * as logger from "../../../shared/logger";
import { Database } from "../../../shared/sqlite";
import { closeQuietly } from "../../../shared/sqlite-helpers";
import { isolatedTestGitEnv } from "../../../shared/test-git-env";
import { createTestTempDirFromPath } from "../../../shared/test-temp-dir";
import {
    getProjectEmbeddings,
    insertMemory,
    loadAllEmbeddings,
    peekProjectEmbeddings,
    resetEmbeddingCacheForTests,
    saveEmbedding,
} from "../memory";
import { applyMemoryVerification } from "../memory/lifecycle-applier";
import { computeNormalizedHash } from "../memory/normalize-hash";
import {
    getMemoryById,
    updateMemoryContent,
    updateMemoryVerification,
} from "../memory/storage-memory";
import {
    getMemoryVerifications,
    recordMemoryVerifications,
} from "../memory/storage-memory-verifications";
import { normalizeVerificationFiles } from "../memory/verification-paths";
import { runMigrations } from "../migrations";
import { initializeDatabase } from "../storage-db";
import { getSubagentInvocations } from "../storage-subagent-invocations";
import { acquireLease } from "./lease";
import { DreamerProviderOutputFailureError } from "./provider-output-failure";
import { getDreamRuns } from "./storage-dream-runs";
import {
    getSkippedDreamTasks,
    getTaskScheduleState,
    seedTaskScheduleState,
} from "./storage-task-schedule";
import { createDreamTaskExecutor } from "./task-executor";
import { getDreamTaskBacklog } from "./task-gates";
import { runManualDream } from "./task-scheduler";
import {
    applyVerifyManifest,
    computeVerifyBatchSliceMs,
    runVerify,
    VERIFY_BATCH_DEFAULT_MS,
    VERIFY_BATCH_FLOOR_MS,
    type VerifyArgs,
} from "./verify";
import { partitionVerifyScope } from "./verify-gate";

const tempDirs: string[] = [];

function freshDb(): Database {
    const db = new Database(":memory:");
    initializeDatabase(db);
    runMigrations(db);
    return db;
}

function tempProject(): string {
    const dir = createTestTempDirFromPath(path.join(tmpdir(), "mc-verify-"));
    tempDirs.push(dir);
    mkdirSync(path.join(dir, "src"), { recursive: true });
    writeFileSync(path.join(dir, "src", "old.ts"), "export const oldValue = 1;", "utf8");
    writeFileSync(path.join(dir, "src", "new.ts"), "export const newValue = 2;", "utf8");
    return dir;
}

/**
 * Git run for fixtures only, isolated from the caller's git setup. Agent shells
 * inject `core.hooksPath` through GIT_CONFIG_* and some users sign commits; a
 * fixture commit that runs hooks or a signer can stall past its timeout under
 * load, so both are switched off here.
 */
function fixtureGit(dir: string, args: string[], extraEnv: Record<string, string> = {}): void {
    execFileSync("git", args, {
        windowsHide: true,
        cwd: dir,
        timeout: 10_000,
        env: isolatedTestGitEnv(extraEnv),
    });
}

function gitProject(): string {
    const dir = tempProject();
    fixtureGit(dir, ["init", "--quiet"]);
    fixtureGit(dir, ["add", "."]);
    fixtureGit(
        dir,
        [
            "-c",
            "user.name=Magic Context Tests",
            "-c",
            "user.email=tests@example.com",
            "commit",
            "--quiet",
            "-m",
            "Initial source",
        ],
        { GIT_AUTHOR_DATE: "2000-01-01T00:00:00Z", GIT_COMMITTER_DATE: "2000-01-01T00:00:00Z" },
    );
    return dir;
}

function verifyArgs(db: Database, sessionDirectory: string, projectIdentity: string): VerifyArgs {
    const holderId = "verify-holder";
    const leaseKey = `verify-${Math.random()}`;
    expect(acquireLease(db, holderId, leaseKey)).toBe(true);
    return {
        db,
        client: {} as never,
        projectIdentity,
        parentSessionId: "ses-parent",
        sessionDirectory,
        holderId,
        leaseKey,
        deadline: Date.now() + VERIFY_BATCH_FLOOR_MS + 60_000,
    };
}

afterEach(() => {
    resetEmbeddingCacheForTests();
    for (const dir of tempDirs.splice(0)) {
        rmSync(dir, { recursive: true, force: true, maxRetries: 10, retryDelay: 100 });
    }
});

function assistantMessages(text: string) {
    return [
        {
            info: { role: "assistant", time: { created: Date.now() } },
            parts: [{ type: "text", text }],
        },
    ];
}

function tokenizedAssistantMessages(
    text: string,
    created: number,
    tokens: { output: number; reasoning: number },
) {
    return [
        {
            info: {
                role: "assistant",
                time: { created },
                finish: "stop",
                error: null,
                tokens,
            },
            parts: [{ type: "text", text }],
        },
    ];
}

type ScriptedVerifyResponse =
    | { kind: "manifest" }
    | { kind: "provider-failure"; text: string }
    | { kind: "text"; text: string; tokens?: { output: number; reasoning: number } };

function scriptedVerifyClient(
    responseFor: (promptCall: number, ids: number[]) => ScriptedVerifyResponse,
): {
    client: unknown;
    promptCalls: () => number;
    promptIds: () => number[][];
    promptModels: () => string[];
} {
    let promptCalls = 0;
    let childCount = 0;
    const promptedIds: number[][] = [];
    const promptedModels: string[] = [];
    const messages = new Map<string, unknown[]>();
    return {
        client: {
            session: {
                create: async () => ({ data: { id: `verify-child-${++childCount}` } }),
                prompt: async (args: {
                    path?: { id?: string };
                    body?: {
                        parts?: Array<{ text?: string }>;
                        model?: { providerID: string; modelID: string };
                    };
                }) => {
                    promptCalls += 1;
                    promptedModels.push(
                        `${args.body?.model?.providerID}/${args.body?.model?.modelID}`,
                    );
                    const prompt = args.body?.parts?.[0]?.text ?? "";
                    const ids = [...prompt.matchAll(/^\[(\d+)\]/gm)].map((match) =>
                        Number(match[1]),
                    );
                    promptedIds.push(ids);
                    const response = responseFor(promptCalls, ids);
                    const text =
                        response.kind === "manifest"
                            ? `<verify>${ids.map((id) => `<verified id="${id}" files="src/old.ts"/>`).join("")}</verify>`
                            : response.text;
                    const tokens =
                        response.kind === "manifest"
                            ? { output: Math.max(40, ids.length * 4), reasoning: 100 }
                            : response.kind === "provider-failure"
                              ? { output: 8, reasoning: 0 }
                              : (response.tokens ?? { output: 40, reasoning: 100 });
                    messages.set(
                        args.path?.id ?? "",
                        tokenizedAssistantMessages(text, promptCalls, tokens),
                    );
                    return {};
                },
                messages: async (args: { path?: { id?: string } }) => ({
                    data: messages.get(args.path?.id ?? "") ?? [],
                }),
                delete: async () => ({}),
            },
        },
        promptCalls: () => promptCalls,
        promptIds: () => promptedIds,
        promptModels: () => promptedModels,
    };
}

function successfulVerifyClient(onPrompt?: () => void) {
    let manifest = "";
    return {
        session: {
            create: async () => ({ data: { id: "verify-child" } }),
            prompt: async (args: { body?: { parts?: Array<{ text?: string }> } }) => {
                const prompt = args.body?.parts?.[0]?.text ?? "";
                const ids = [...prompt.matchAll(/^\[(\d+)\]/gm)].map((match) => Number(match[1]));
                // Confirm every prompted memory against its full backing-file set.
                manifest = `<verify>${ids.map((id) => `<verified id="${id}" files="src/old.ts"/>`).join("")}</verify>`;
                onPrompt?.();
                return {};
            },
            messages: async () => ({ data: assistantMessages(manifest) }),
            delete: async () => ({}),
        },
    };
}

describe.each(["verify", "verify-broad"] as const)("%s checkout admission", (task) => {
    test.each([
        { checkout: "detached", behind: 0, reason: /detached HEAD/ },
        { checkout: "behind threshold", behind: 11, reason: /11 commits behind/ },
        { checkout: "at threshold", behind: 10, reason: null },
        { checkout: "below threshold", behind: 1, reason: null },
        { checkout: "no upstream", behind: 11, reason: null },
        { checkout: "not a Git repository", behind: 0, reason: null },
        { checkout: "current", behind: 0, reason: null },
    ])("$checkout", async ({ checkout, behind, reason }) => {
        const directory = checkout === "not a Git repository" ? tempProject() : gitProject();
        if (checkout !== "not a Git repository") {
            const upstream = path.join(directory, "upstream.git");
            fixtureGit(directory, ["init", "--bare", "--quiet", upstream]);
            fixtureGit(directory, ["switch", "--quiet", "-c", "published"]);
            for (let i = 0; i < behind; i++) {
                fixtureGit(directory, ["commit", "--quiet", "--allow-empty", "-m", `Change ${i}`], {
                    GIT_AUTHOR_NAME: "Magic Context Tests",
                    GIT_AUTHOR_EMAIL: "tests@example.com",
                    GIT_COMMITTER_NAME: "Magic Context Tests",
                    GIT_COMMITTER_EMAIL: "tests@example.com",
                });
            }
            fixtureGit(directory, ["remote", "add", "upstream", upstream]);
            fixtureGit(directory, ["push", "--quiet", "-u", "upstream", "published"]);
            if (checkout === "detached") {
                fixtureGit(directory, ["switch", "--quiet", "--detach"]);
            } else if (behind > 0) {
                fixtureGit(directory, ["switch", "--quiet", "-c", "local", `HEAD~${behind}`]);
                if (checkout !== "no upstream") {
                    fixtureGit(directory, ["branch", "--set-upstream-to=upstream/published"]);
                }
            }
        }

        const db = freshDb();
        try {
            const projectPath = "git:checkout-admission";
            const content = "A mapped fact in the working tree.";
            const memory = insertMemory(db, { projectPath, category: "ARCHITECTURE", content });
            recordMemoryVerifications(db, memory.id, ["src/old.ts"], 0);
            let prompts = 0;
            let parentLookups = 0;
            const executor = createDreamTaskExecutor({
                sessionDirectory: directory,
                findParentSessionId: () => {
                    parentLookups++;
                    return "checkout-parent";
                },
                client: successfulVerifyClient(() => prompts++) as never,
                openOpenCodeDb: () => null,
            });
            const outcome = await runManualDream({
                db,
                projectIdentity: projectPath,
                executor,
                task,
                tasks: [{ task, schedule: "0 3 * * *", timeoutMinutes: 10, model: "test/model" }],
            });
            const [record] = getDreamRuns(db, projectPath);
            expect(record).toBeDefined();
            const [summary] = JSON.parse(record!.tasks_json);
            expect(summary.name).toBe(task);
            expect(getMemoryById(db, memory.id)).toMatchObject({ content, status: "active" });
            if (reason) {
                expect(outcome.ran).toEqual([]);
                expect(summary.status).toBe("skipped");
                expect(summary.skipReason).toMatch(reason);
                expect(getSkippedDreamTasks(db, projectPath)).toEqual([
                    `${task}: ${summary.skipReason}`,
                ]);
                expect(getTaskScheduleState(db, projectPath, task)?.lastBroadRunAt).toBeNull();
                expect(record!.memory_changes_json).toBeNull();
                expect(parentLookups).toBe(0);
                expect(prompts).toBe(0);
                expect(getMemoryVerifications(db, [memory.id]).get(memory.id)?.verifiedAt).toBe(0);
            } else {
                expect(outcome.ran).toEqual([task]);
                expect(summary.status).toBe("completed");
                expect(summary.skipReason).toBeUndefined();
                expect(prompts).toBe(1);
                expect(
                    getMemoryVerifications(db, [memory.id]).get(memory.id)?.verifiedAt,
                ).toBeGreaterThan(0);
            }
        } finally {
            closeQuietly(db);
        }
    });
});

function addMappedMemories(db: Database, projectIdentity: string, count: number): void {
    for (let index = 0; index < count; index += 1) {
        const memory = insertMemory(db, {
            projectPath: projectIdentity,
            category: "ARCHITECTURE",
            content: `Mapped fact ${index}.`,
            sourceSessionId: "ses",
        });
        recordMemoryVerifications(db, memory.id, ["src/old.ts"], 1_000);
    }
}

test("production verification paths normalize tracked files in a real git project", async () => {
    const dir = gitProject();
    const result = await normalizeVerificationFiles({
        cwd: dir,
        files: ["src/old.ts", "src/new.ts", "src/old.ts"],
    });
    expect(result.files).toEqual(["src/new.ts", "src/old.ts"]);
    expect(result.gitRoot).toBe(realpathSync.native(dir));
});

describe("runVerify disposition", () => {
    for (const transport of ["client", "hidden executor"] as const) {
        describe(`short verify output through ${transport}`, () => {
            function createArgs(db: Database, project: string, client: unknown): VerifyArgs {
                const args = verifyArgs(db, tempProject(), project);
                args.client = client as never;
                args.forceBroad = true;
                args.model = "antigravity/primary";
                args.fallbackModels = ["antigravity/fallback"];
                if (transport === "hidden executor") {
                    args.hiddenCompletionExecutor = createV1HiddenCompletionExecutor(
                        args.client,
                        db,
                        args.sessionDirectory,
                    );
                }
                return args;
            }

            test("accepts a complete single-memory reply at 32 output tokens without fallback", async () => {
                const db = freshDb();
                try {
                    const project = `git:verify-short-complete-${transport}`;
                    addMappedMemories(db, project, 1);
                    const scripted = scriptedVerifyClient((_call, ids) => ({
                        kind: "text",
                        text: `<verify><verified id="${ids[0]}" files="src/old.ts"/></verify>`,
                        tokens: { output: 32, reasoning: 0 },
                    }));
                    const args = createArgs(db, project, scripted.client);

                    expect(await runVerify(args)).toMatchObject({
                        verified: 1,
                        remaining: 0,
                        complete: true,
                    });
                    expect(scripted.promptCalls()).toBe(1);
                    expect(scripted.promptModels()).toEqual(["antigravity/primary"]);
                } finally {
                    closeQuietly(db);
                }
            });

            test.each([
                {
                    shape: "wrong id",
                    count: 1,
                    manifest: (_ids: number[]) => '<verify><verified id="999999"/></verify>',
                },
                {
                    shape: "only one of three ids",
                    count: 3,
                    manifest: (ids: number[]) => `<verify><verified id="${ids[0]}"/></verify>`,
                },
                {
                    shape: "an extra id",
                    count: 1,
                    manifest: (ids: number[]) =>
                        `<verify><verified id="${ids[0]}"/><skip id="999999"/></verify>`,
                },
                {
                    shape: "a duplicate id",
                    count: 1,
                    manifest: (ids: number[]) =>
                        `<verify><verified id="${ids[0]}"/><skip id="${ids[0]}"/></verify>`,
                },
                {
                    shape: "an unclosed root",
                    count: 1,
                    manifest: (ids: number[]) => `<verify><verified id="${ids[0]}"/>`,
                },
            ])("treats a short reply with $shape as an outage and falls back", async ({
                count,
                manifest,
            }) => {
                const db = freshDb();
                try {
                    const project = `git:verify-short-incomplete-${transport}`;
                    addMappedMemories(db, project, count);
                    const scripted = scriptedVerifyClient((_call, ids) => ({
                        kind: "text",
                        text: manifest(ids),
                        tokens: { output: 8, reasoning: 0 },
                    }));
                    const args = createArgs(db, project, scripted.client);

                    await expect(runVerify(args)).rejects.toBeInstanceOf(
                        DreamerProviderOutputFailureError,
                    );
                    expect(scripted.promptCalls()).toBe(2);
                    expect(scripted.promptModels()).toEqual([
                        "antigravity/primary",
                        "antigravity/fallback",
                    ]);
                    for (const id of scripted.promptIds()[0]) {
                        expect(getMemoryVerifications(db, [id]).get(id)?.verifiedAt).toBe(1_000);
                    }
                } finally {
                    closeQuietly(db);
                }
            });

            test("falls back after an empty reply", async () => {
                const db = freshDb();
                try {
                    const project = `git:verify-empty-${transport}`;
                    addMappedMemories(db, project, 1);
                    const scripted = scriptedVerifyClient((call) =>
                        call === 1
                            ? { kind: "text", text: "", tokens: { output: 0, reasoning: 0 } }
                            : { kind: "manifest" },
                    );
                    const args = createArgs(db, project, scripted.client);

                    expect(await runVerify(args)).toMatchObject({
                        verified: 1,
                        remaining: 0,
                        complete: true,
                    });
                    expect(scripted.promptCalls()).toBe(2);
                    expect(scripted.promptModels()).toEqual([
                        "antigravity/primary",
                        "antigravity/fallback",
                    ]);
                } finally {
                    closeQuietly(db);
                }
            });
        });
    }

    test("uses configured fallback after a structured quota refusal and skips the primary in later batches", async () => {
        const db = freshDb();
        const log = spyOn(logger, "log").mockImplementation(() => {});
        try {
            const project = "git:verify-quota-cooldown";
            addMappedMemories(db, project, 15);
            const client = scriptedVerifyClient((call) => {
                if (call === 1)
                    throw Object.assign(new Error("provider quota exhausted"), {
                        statusCode: 412,
                        responseHeaders: { "retry-after": "190000" },
                    });
                return { kind: "manifest" };
            });
            const args = verifyArgs(db, tempProject(), project);
            args.client = client.client as never;
            args.model = "google/antigravity-gemini-3.8-flash";
            args.fallbackModels = ["deepseek/deepseek-flash"];
            args.deadline = Date.now() + 10 * 60_000;
            const result = await runVerify(args);
            expect(result).toMatchObject({
                verified: 15,
                batches: 3,
                remaining: 0,
                complete: true,
            });
            expect(client.promptCalls()).toBe(4);
            expect(client.promptModels()).toEqual([
                "google/antigravity-gemini-3.8-flash",
                "deepseek/deepseek-flash",
                "deepseek/deepseek-flash",
                "deepseek/deepseek-flash",
            ]);
            expect(log.mock.calls.some(([line]) => String(line).includes("skipping google/"))).toBe(
                true,
            );
            expect(args.model).toBe("google/antigravity-gemini-3.8-flash");
            expect(args.fallbackModels).toEqual(["deepseek/deepseek-flash"]);
        } finally {
            log.mockRestore();
            hiddenModelCooldowns.succeeded("google/antigravity-gemini-3.8-flash");
            closeQuietly(db);
        }
    });

    test("banks a completed batch and reports the deadline remainder", async () => {
        const db = freshDb();
        try {
            const projectIdentity = "git:verify-deadline";
            const dir = tempProject();
            addMappedMemories(db, projectIdentity, 6);
            const args = verifyArgs(db, dir, projectIdentity);
            args.forceBroad = true;
            args.client = successfulVerifyClient(() => {
                args.deadline = Date.now() - 1;
            }) as never;

            const result = await runVerify(args);

            expect(result.verified).toBe(5);
            expect(result.remaining).toBe(1);
            expect(result.complete).toBe(false);
        } finally {
            closeQuietly(db);
        }
    });

    test("reports complete after fully draining the selected set", async () => {
        const db = freshDb();
        try {
            const projectIdentity = "git:verify-complete";
            const dir = tempProject();
            addMappedMemories(db, projectIdentity, 1);
            const args = verifyArgs(db, dir, projectIdentity);
            args.forceBroad = true;
            args.client = successfulVerifyClient() as never;

            const result = await runVerify(args);
            expect(result.verified).toBe(1);
            expect(result.remaining).toBe(0);
            expect(result.complete).toBe(true);
        } finally {
            closeQuietly(db);
        }
    });

    test("refuses a directive archive, logs it, and completes the run as a skip", async () => {
        const db = freshDb();
        const logSpy = spyOn(logger, "log").mockImplementation(() => {});
        try {
            const projectIdentity = "git:verify-directive-refusal";
            const dir = tempProject();
            const memory = insertMemory(db, {
                projectPath: projectIdentity,
                category: "PROJECT_RULES",
                content:
                    "When told to check a cache bust, run src/old.ts first and never reason by hand.",
                sourceSessionId: "ses",
            });
            recordMemoryVerifications(db, memory.id, ["src/old.ts"], 1_000);
            const scripted = scriptedVerifyClient(() => ({
                kind: "text",
                text: `<verify><archive id="${memory.id}" reason="file does not corroborate the rule"/></verify>`,
            }));
            const progress: Array<{ processed: number; refused: number }> = [];
            const args = verifyArgs(db, dir, projectIdentity);
            args.forceBroad = true;
            args.client = scripted.client as never;
            args.onProgress = (processed, refused) => progress.push({ processed, refused });

            const result = await runVerify(args);

            expect(result).toMatchObject({
                archived: 0,
                refused: 1,
                remaining: 0,
                complete: true,
            });
            expect(progress).toEqual([{ processed: 1, refused: 1 }]);
            expect(getMemoryById(db, memory.id)?.status).toBe("active");
            expect(getMemoryVerifications(db, [memory.id]).get(memory.id)?.verifiedAt).toBe(1_000);
            expect(
                logSpy.mock.calls.some(
                    ([message]) =>
                        typeof message === "string" &&
                        message.includes(`memory_id=${memory.id} verdict=archive`) &&
                        message.includes("reason=directive-shaped-project-rule"),
                ),
            ).toBe(true);
        } finally {
            logSpy.mockRestore();
            closeQuietly(db);
        }
    });

    test("applies changed-file code fact archives with history, including the PROJECT_RULES boundary", async () => {
        const db = freshDb();
        try {
            const projectIdentity = "git:verify-code-fact-archive";
            const dir = gitProject();
            const constraint = insertMemory(db, {
                projectPath: projectIdentity,
                category: "CONSTRAINTS",
                content: "oldValue is exported as 1 from src/old.ts.",
                sourceSessionId: "ses",
            });
            const projectRuleCodeFact = insertMemory(db, {
                projectPath: projectIdentity,
                category: "PROJECT_RULES",
                content: "binds use spread args when invoking registered callbacks.",
                sourceSessionId: "ses",
            });
            for (const memory of [constraint, projectRuleCodeFact]) {
                recordMemoryVerifications(db, memory.id, ["src/old.ts"], Date.now());
            }
            writeFileSync(path.join(dir, "src", "old.ts"), "export const replacement = 2;", "utf8");
            const scripted = scriptedVerifyClient((_call, ids) => ({
                kind: "text",
                text: `<verify>${ids
                    .map(
                        (id) => `<archive id="${id}" reason="the mapped export no longer exists"/>`,
                    )
                    .join("")}</verify>`,
            }));
            const args = verifyArgs(db, dir, projectIdentity);
            args.client = scripted.client as never;

            const result = await runVerify(args);

            expect(scripted.promptIds()).toEqual([[constraint.id, projectRuleCodeFact.id]]);
            expect(result).toMatchObject({
                archived: 2,
                refused: 0,
                remaining: 0,
                complete: true,
            });
            expect(getMemoryById(db, constraint.id)?.status).toBe("archived");
            expect(getMemoryById(db, projectRuleCodeFact.id)?.status).toBe("archived");
            expect(
                db.prepare("SELECT previous_text FROM memory_history ORDER BY id").all(),
            ).toEqual(
                [constraint, projectRuleCodeFact].map((memory) => ({
                    previous_text: memory.content,
                })),
            );
            expect(db.prepare("SELECT COUNT(*) AS n FROM memory_tool_proposals").get()).toEqual({
                n: 0,
            });
        } finally {
            closeQuietly(db);
        }
    });

    test.each([
        "update",
        "archive",
        "verified",
        "skip",
    ] as const)("verify ignores the %s verdict for content edited during the batch", async (verdict) => {
        const db = freshDb();
        try {
            const project = `git:verify-concurrent-edit-${verdict}`;
            const memory = insertMemory(db, {
                projectPath: project,
                category: "ARCHITECTURE",
                content: "The exported counter in src/old.ts starts at zero.",
                sourceSessionId: "ses",
            });
            recordMemoryVerifications(db, memory.id, ["src/old.ts"], 1_000);
            const corrected = "The exported counter in src/old.ts starts at one.";
            const scripted = scriptedVerifyClient(() => {
                updateMemoryContent(db, memory.id, corrected, computeNormalizedHash(corrected));
                const entries = {
                    update: `<update id="${memory.id}">The exported counter in src/old.ts starts at two.</update>`,
                    archive: `<archive id="${memory.id}" reason="the counter no longer exists"/>`,
                    verified: `<verified id="${memory.id}"/>`,
                    skip: `<skip id="${memory.id}" reason="unable to confirm"/>`,
                };
                return { kind: "text", text: `<verify>${entries[verdict]}</verify>` };
            });
            const args = verifyArgs(db, tempProject(), project);
            args.forceBroad = true;
            args.client = scripted.client as never;

            const result = await runVerify(args);

            expect(scripted.promptIds()).toEqual([[memory.id]]);
            expect(getMemoryById(db, memory.id)).toMatchObject({
                content: corrected,
                status: "active",
                metadataJson: memory.metadataJson,
            });
            // A verdict on changed content is refused (a skip stays a skip) and
            // writes nothing; the memory's verification timestamp is not
            // advanced, so it stays due for the next verification run.
            expect(result).toMatchObject({
                verified: 0,
                updated: 0,
                archived: 0,
                skipped: verdict === "skip" ? 1 : 0,
                refused: verdict === "skip" ? 0 : 1,
            });
        } finally {
            closeQuietly(db);
        }
    });

    test("commits a closed subset and re-selects only its silent id on the next verify run", async () => {
        const db = freshDb();
        try {
            const projectIdentity = "git:verify-partial-resume";
            const dir = gitProject();
            const first = insertMemory(db, {
                projectPath: projectIdentity,
                category: "ARCHITECTURE",
                content: "First verified fact.",
                sourceSessionId: "ses",
            });
            const silent = insertMemory(db, {
                projectPath: projectIdentity,
                category: "ARCHITECTURE",
                content: "Silent verified fact.",
                sourceSessionId: "ses",
            });
            recordMemoryVerifications(db, first.id, ["src/old.ts"], 1_000);
            recordMemoryVerifications(db, silent.id, ["src/old.ts"], 1_000);

            const args = verifyArgs(db, dir, projectIdentity);
            const partial = scriptedVerifyClient((_call, ids) => {
                expect([...ids].sort((a, b) => a - b)).toEqual(
                    [first.id, silent.id].sort((a, b) => a - b),
                );
                return {
                    kind: "text",
                    text: `<verify><verified id="${first.id}" files="src/old.ts"/></verify>`,
                };
            });
            args.client = partial.client as never;

            const firstRun = await runVerify(args);

            expect(firstRun).toMatchObject({ verified: 1, remaining: 1, complete: false });
            const afterFirst = getMemoryVerifications(db, [first.id, silent.id]);
            expect(afterFirst.get(first.id)?.verifiedAt).toBeGreaterThan(1_000);
            const head = execFileSync("git", ["rev-parse", "HEAD"], {
                cwd: dir,
                env: isolatedTestGitEnv(),
                encoding: "utf8",
                windowsHide: true,
            }).trim();
            expect(JSON.parse(getMemoryById(db, first.id)?.metadataJson ?? "{}")).toMatchObject({
                dreamerVerifiedAt: afterFirst.get(first.id)?.verifiedAt,
                dreamerVerifiedCommit: head,
            });
            expect(afterFirst.get(silent.id)?.verifiedAt).toBe(1_000);

            const resumed = scriptedVerifyClient((_call, ids) => {
                expect(ids).toEqual([silent.id]);
                return {
                    kind: "text",
                    text: `<verify><verified id="${silent.id}" files="src/old.ts"/></verify>`,
                };
            });
            args.client = resumed.client as never;

            const secondRun = await runVerify(args);

            expect(resumed.promptIds()).toEqual([[silent.id]]);
            expect(secondRun).toMatchObject({
                inScope: 1,
                verified: 1,
                remaining: 0,
                complete: true,
            });
        } finally {
            closeQuietly(db);
        }
    });

    test("a verified verdict that names no files is unmapped and does not bank a confirmation", async () => {
        const db = freshDb();
        try {
            const projectIdentity = "git:verify-files-less-confirmation";
            const dir = gitProject();
            const memory = insertMemory(db, {
                projectPath: projectIdentity,
                category: "ARCHITECTURE",
                content: "The exported counter in src/old.ts starts at zero.",
                sourceSessionId: "ses",
            });
            recordMemoryVerifications(db, memory.id, ["src/old.ts"], 1_000);
            const args = verifyArgs(db, dir, projectIdentity);
            args.client = scriptedVerifyClient(() => ({
                kind: "text",
                text: `<verify><verified id="${memory.id}"/></verify>`,
            })).client as never;

            const result = await runVerify(args);

            // A confirmation must name the backing files it was checked against. An
            // empty set is recorded as unmapped and counted as refused, and the
            // earlier mapping and its timestamp stay as they were.
            expect(result).toMatchObject({ verified: 0, refused: 1 });
            expect(
                db.prepare("SELECT verify_result FROM memories WHERE id = ?").get(memory.id),
            ).toEqual({ verify_result: "unmapped" });
            expect(getMemoryVerifications(db, [memory.id]).get(memory.id)).toMatchObject({
                files: ["src/old.ts"],
                verifiedAt: 1_000,
            });
        } finally {
            closeQuietly(db);
        }
    });

    test("commits a closed subset and re-selects only its silent id in verify-broad", async () => {
        const db = freshDb();
        try {
            const projectIdentity = "git:verify-broad-partial-resume";
            const dir = tempProject();
            const first = insertMemory(db, {
                projectPath: projectIdentity,
                category: "ARCHITECTURE",
                content: "First broad fact.",
                sourceSessionId: "ses",
            });
            const silent = insertMemory(db, {
                projectPath: projectIdentity,
                category: "ARCHITECTURE",
                content: "Silent broad fact.",
                sourceSessionId: "ses",
            });
            recordMemoryVerifications(db, first.id, ["src/old.ts"], 1_000);
            recordMemoryVerifications(db, silent.id, ["src/old.ts"], 1_000);
            seedTaskScheduleState(db, projectIdentity, "verify-broad", null, null, "0 3 * * 0");

            const args = verifyArgs(db, dir, projectIdentity);
            args.forceBroad = true;
            const partial = scriptedVerifyClient((_call, ids) => {
                expect([...ids].sort((a, b) => a - b)).toEqual(
                    [first.id, silent.id].sort((a, b) => a - b),
                );
                return {
                    kind: "text",
                    text: `<verify><verified id="${first.id}" files="src/old.ts"/></verify>`,
                };
            });
            args.client = partial.client as never;

            const firstRun = await runVerify(args);

            expect(firstRun).toMatchObject({
                mode: "broad",
                verified: 1,
                remaining: 1,
                complete: false,
            });
            expect(getMemoryVerifications(db, [silent.id]).get(silent.id)?.verifiedAt).toBe(1_000);

            const resumed = scriptedVerifyClient((_call, ids) => {
                expect(ids).toEqual([silent.id]);
                return {
                    kind: "text",
                    text: `<verify><verified id="${silent.id}" files="src/old.ts"/></verify>`,
                };
            });
            args.client = resumed.client as never;

            const secondRun = await runVerify(args);

            expect(resumed.promptIds()).toEqual([[silent.id]]);
            expect(secondRun).toMatchObject({
                mode: "broad",
                inScope: 1,
                verified: 1,
                complete: true,
            });
            expect(
                getTaskScheduleState(db, projectIdentity, "verify-broad")?.lastBroadRunAt,
            ).toBeNull();
        } finally {
            closeQuietly(db);
        }
    });

    test("continues a broad cycle across deadlines and closes it on the final run", async () => {
        const db = freshDb();
        try {
            const projectIdentity = "git:verify-broad-cycle";
            const dir = tempProject();
            addMappedMemories(db, projectIdentity, 6);
            seedTaskScheduleState(db, projectIdentity, "verify-broad", null, null, "0 3 * * 0");
            const args = verifyArgs(db, dir, projectIdentity);
            args.forceBroad = true;
            args.client = successfulVerifyClient(() => {
                args.deadline = Date.now() - 1;
            }) as never;

            const first = await runVerify(args);
            expect(first.verified).toBe(5);
            expect(first.remaining).toBe(1);
            expect(first.complete).toBe(false);
            const cycleStart = getTaskScheduleState(
                db,
                projectIdentity,
                "verify-broad",
            )?.lastBroadRunAt;
            expect(cycleStart).toBeGreaterThan(0);

            args.deadline = Date.now() + VERIFY_BATCH_FLOOR_MS + 60_000;
            args.client = successfulVerifyClient() as never;
            const second = await runVerify(args);
            expect(second.verified).toBe(1);
            expect(second.remaining).toBe(0);
            expect(second.complete).toBe(true);
            expect(
                getTaskScheduleState(db, projectIdentity, "verify-broad")?.lastBroadRunAt,
            ).toBeNull();
        } finally {
            closeQuietly(db);
        }
    });

    test("classifies invalid outage text and retries every fallback model", async () => {
        const db = freshDb();
        try {
            const projectIdentity = "git:verify-provider-outage";
            const dir = tempProject();
            addMappedMemories(db, projectIdentity, 1);
            seedTaskScheduleState(db, projectIdentity, "verify-broad", null, null, "0 3 * * 0");
            const scripted = scriptedVerifyClient(() => ({
                kind: "provider-failure",
                text: "All Antigravity endpoints failed",
            }));
            const args = verifyArgs(db, dir, projectIdentity);
            args.forceBroad = true;
            args.model = "antigravity/primary";
            args.fallbackModels = ["antigravity/fallback-a", "antigravity/fallback-b"];
            args.client = scripted.client as never;

            let failure: unknown;
            try {
                await runVerify(args);
            } catch (error) {
                failure = error;
            }

            expect(failure).toBeInstanceOf(DreamerProviderOutputFailureError);
            expect(String(failure)).toContain("provider-outage completion");
            expect(String(failure)).not.toContain("manifest missing");
            expect(scripted.promptCalls()).toBe(3);
            expect(
                getTaskScheduleState(db, projectIdentity, "verify-broad")?.lastBroadRunAt,
            ).toBeGreaterThan(0);
        } finally {
            closeQuietly(db);
        }
    });

    test("classifies a closed partial outage fragment before it can apply", async () => {
        const db = freshDb();
        try {
            const projectIdentity = "git:verify-partial-provider-outage";
            const dir = tempProject();
            const first = insertMemory(db, {
                projectPath: projectIdentity,
                category: "ARCHITECTURE",
                content: "First outage fact.",
                sourceSessionId: "ses",
            });
            const silent = insertMemory(db, {
                projectPath: projectIdentity,
                category: "ARCHITECTURE",
                content: "Silent outage fact.",
                sourceSessionId: "ses",
            });
            recordMemoryVerifications(db, first.id, ["src/old.ts"], 1_000);
            recordMemoryVerifications(db, silent.id, ["src/old.ts"], 1_000);
            const scripted = scriptedVerifyClient(() => ({
                kind: "provider-failure",
                text: `<verify><verified id="${first.id}" files="src/old.ts"/></verify>`,
            }));
            const args = verifyArgs(db, dir, projectIdentity);
            args.forceBroad = true;
            args.client = scripted.client as never;

            await expect(runVerify(args)).rejects.toBeInstanceOf(DreamerProviderOutputFailureError);

            expect(scripted.promptCalls()).toBe(1);
            expect(getMemoryById(db, first.id)?.status).toBe("active");
            expect(getMemoryVerifications(db, [first.id]).get(first.id)?.verifiedAt).toBe(1_000);
            expect(getMemoryVerifications(db, [silent.id]).get(silent.id)?.verifiedAt).toBe(1_000);
        } finally {
            closeQuietly(db);
        }
    });

    test("aborts after two identical provider-failure batches", async () => {
        const db = freshDb();
        try {
            const projectIdentity = "git:verify-provider-circuit";
            const dir = tempProject();
            addMappedMemories(db, projectIdentity, 41);
            seedTaskScheduleState(db, projectIdentity, "verify-broad", null, null, "0 3 * * 0");
            const scripted = scriptedVerifyClient(() => ({
                kind: "provider-failure",
                text: "All Antigravity endpoints failed",
            }));
            const args = verifyArgs(db, dir, projectIdentity);
            args.forceBroad = true;
            args.client = scripted.client as never;

            await expect(runVerify(args)).rejects.toBeInstanceOf(DreamerProviderOutputFailureError);
            expect(scripted.promptCalls()).toBe(2);
        } finally {
            closeQuietly(db);
        }
    });

    test("banks completed batches before an outage and resumes the open broad cycle", async () => {
        const db = freshDb();
        try {
            const projectIdentity = "git:verify-provider-resume";
            const dir = tempProject();
            addMappedMemories(db, projectIdentity, 6);
            seedTaskScheduleState(db, projectIdentity, "verify-broad", null, null, "0 3 * * 0");
            const scripted = scriptedVerifyClient((promptCall) =>
                promptCall === 1
                    ? { kind: "manifest" }
                    : {
                          kind: "provider-failure",
                          text: "All Antigravity endpoints failed",
                      },
            );
            const args = verifyArgs(db, dir, projectIdentity);
            args.forceBroad = true;
            args.client = scripted.client as never;

            await expect(runVerify(args)).rejects.toBeInstanceOf(DreamerProviderOutputFailureError);
            expect(scripted.promptCalls()).toBe(2);
            const cycleStart = getTaskScheduleState(
                db,
                projectIdentity,
                "verify-broad",
            )?.lastBroadRunAt;
            expect(cycleStart).toBeGreaterThan(0);

            args.client = successfulVerifyClient() as never;
            args.deadline = Date.now() + VERIFY_BATCH_FLOOR_MS + 60_000;
            const resumed = await runVerify(args);
            expect(resumed.inScope).toBe(1);
            expect(resumed.verified).toBe(1);
            expect(resumed.remaining).toBe(0);
            expect(resumed.complete).toBe(true);
            expect(
                getTaskScheduleState(db, projectIdentity, "verify-broad")?.lastBroadRunAt,
            ).toBeNull();
        } finally {
            closeQuietly(db);
        }
    });

    test("does not start a batch when the remaining budget is below the batch floor", async () => {
        const db = freshDb();
        try {
            const projectIdentity = "git:verify-below-floor";
            const dir = tempProject();
            addMappedMemories(db, projectIdentity, 6);
            const scripted = scriptedVerifyClient(() => ({ kind: "manifest" }));
            const args = verifyArgs(db, dir, projectIdentity);
            args.client = scripted.client as never;
            args.deadline = Date.now() + VERIFY_BATCH_FLOOR_MS - 5_000;

            const result = await runVerify(args);

            expect(scripted.promptCalls()).toBe(0);
            expect(result.complete).toBe(false);
            expect(result.remaining).toBe(6);
            expect(result.stopReason).toBe("deadline");
        } finally {
            closeQuietly(db);
        }
    });

    test("gives a batch at least the floor when an even split would starve it", async () => {
        const db = freshDb();
        const slices: number[] = [];
        const original = shared.promptSyncWithValidatedOutputRetry;
        const spy = spyOn(shared, "promptSyncWithValidatedOutputRetry").mockImplementation(((
            client: never,
            promptArgs: never,
            options: { timeoutMs?: number },
        ) => {
            slices.push(options.timeoutMs ?? 0);
            return original(client, promptArgs, options as never);
        }) as never);
        try {
            const projectIdentity = "git:verify-floor-slice";
            const dir = tempProject();
            // A large scope must not expand the four-minute run ceiling.
            addMappedMemories(db, projectIdentity, 200);
            const args = verifyArgs(db, dir, projectIdentity);
            args.deadline = Date.now() + 20 * 60_000;
            args.client = successfulVerifyClient(() => {
                args.deadline = Date.now() - 1;
            }) as never;

            const result = await runVerify(args);

            expect(slices).toHaveLength(1);
            expect(slices[0]).toBeGreaterThanOrEqual(VERIFY_BATCH_FLOOR_MS);
            expect(result.verified).toBe(5);
            expect(result.complete).toBe(false);
        } finally {
            spy.mockRestore();
            closeQuietly(db);
        }
    });

    test("computeVerifyBatchSliceMs keeps the default or a larger fair share within the deadline", () => {
        // Four minutes is still the default, but no longer caps a longer task's fair share.
        expect(computeVerifyBatchSliceMs(20 * 60_000, 10)).toBe(VERIFY_BATCH_DEFAULT_MS);
        expect(computeVerifyBatchSliceMs(20 * 60_000, 2)).toBe(10 * 60_000);
        expect(computeVerifyBatchSliceMs(20 * 60_000, 1)).toBe(20 * 60_000);
        expect(computeVerifyBatchSliceMs(VERIFY_BATCH_DEFAULT_MS, 1)).toBe(240_000);
        expect(computeVerifyBatchSliceMs(VERIFY_BATCH_FLOOR_MS + 1, 5)).toBe(
            VERIFY_BATCH_FLOOR_MS + 1,
        );
    });

    for (const [label, timeoutError] of [
        ["our slice timer", () => new Error("prompt timed out after 240000ms")],
        [
            "the host request timer",
            () => new DOMException("The operation timed out.", "TimeoutError"),
        ],
    ] as const) {
        test(`a batch timeout from ${label} banks earlier batches and stops cleanly`, async () => {
            const db = freshDb();
            try {
                const projectIdentity = `git:verify-batch-timeout-${label.replaceAll(" ", "-")}`;
                const dir = tempProject();
                addMappedMemories(db, projectIdentity, 15);
                let promptCalls = 0;
                let manifest = "";
                const aborted: string[] = [];
                const args = verifyArgs(db, dir, projectIdentity);
                args.deadline = Date.now() + 20 * 60_000;
                args.client = {
                    session: {
                        create: async () => ({ data: { id: `verify-child-${promptCalls + 1}` } }),
                        prompt: async (promptArgs: {
                            body?: { parts?: Array<{ text?: string }> };
                        }) => {
                            promptCalls += 1;
                            if (promptCalls === 2) throw timeoutError();
                            const text = promptArgs.body?.parts?.[0]?.text ?? "";
                            const ids = [...text.matchAll(/^\[(\d+)\]/gm)].map((match) =>
                                Number(match[1]),
                            );
                            manifest = `<verify>${ids.map((id) => `<verified id="${id}" files="src/old.ts"/>`).join("")}</verify>`;
                            return {};
                        },
                        abort: async (abortArgs: { path: { id: string } }) => {
                            aborted.push(abortArgs.path.id);
                            return {};
                        },
                        messages: async () => ({ data: assistantMessages(manifest) }),
                        delete: async () => ({}),
                    },
                } as never;

                const result = await runVerify(args);

                // The timed-out batch does not end the run with a thrown failure, and
                // the third batch is not started with the same doomed budget.
                expect(promptCalls).toBe(2);
                expect(result.verified).toBe(5);
                expect(result.remaining).toBe(10);
                expect(result.complete).toBe(false);
                expect(result.stopReason).toBe("batch-timeout");
                // This double throws our slice message directly rather than letting a
                // real slice timer fire, so only the host-timer case reaches the
                // abort that follows a timeout.
                if (label === "the host request timer") {
                    expect(aborted).toEqual(["verify-child-2"]);
                }
            } finally {
                closeQuietly(db);
            }
        });
    }

    test("a failed batch row records the child's tokens and model", async () => {
        const db = freshDb();
        try {
            const projectIdentity = "git:verify-failed-row-evidence";
            const dir = tempProject();
            addMappedMemories(db, projectIdentity, 1);
            const args = verifyArgs(db, dir, projectIdentity);
            args.parentSessionId = "ses-parent-verify";
            let prompted = false;
            args.client = {
                session: {
                    create: async () => ({ data: { id: "verify-child" } }),
                    prompt: async () => {
                        prompted = true;
                        throw new DOMException("The operation timed out.", "TimeoutError");
                    },
                    abort: async () => ({}),
                    // The child spent tokens on tool steps before the host timer fired.
                    messages: async () => ({
                        data: prompted
                            ? [
                                  {
                                      info: {
                                          role: "assistant",
                                          providerID: "anthropic",
                                          modelID: "claude-verify",
                                          time: { created: 1, completed: 2 },
                                          tokens: {
                                              input: 1_200,
                                              output: 300,
                                              cache: { read: 50, write: 0 },
                                          },
                                      },
                                      parts: [{ type: "tool" }],
                                  },
                              ]
                            : [],
                    }),
                    delete: async () => ({}),
                },
            } as never;

            await runVerify(args);

            const [row] = getSubagentInvocations(db, "ses-parent-verify", { subagent: "dreamer" });
            expect(row).toMatchObject({
                task: "verify",
                status: "timed_out",
                providerId: "anthropic",
                modelId: "claude-verify",
                inputTokens: 1_200,
                outputTokens: 300,
                cacheReadTokens: 50,
            });
        } finally {
            closeQuietly(db);
        }
    });

    test("reports a swallowed batch failure as incomplete", async () => {
        const db = freshDb();
        try {
            const projectIdentity = "git:verify-failure";
            const dir = tempProject();
            addMappedMemories(db, projectIdentity, 1);
            seedTaskScheduleState(db, projectIdentity, "verify-broad", null, null, "0 3 * * 0");
            const args = verifyArgs(db, dir, projectIdentity);
            args.forceBroad = true;
            args.client = {
                session: {
                    create: async () => {
                        throw new Error("provider unavailable");
                    },
                },
            } as never;

            const result = await runVerify(args);
            expect(result.complete).toBe(false);
            expect(result.remaining).toBe(1);
            expect(
                getTaskScheduleState(db, projectIdentity, "verify-broad")?.lastBroadRunAt,
            ).toBeGreaterThan(0);
        } finally {
            closeQuietly(db);
        }
    });
});

describe("applyVerifyManifest", () => {
    test("skip-only manifests bank the file snapshot and reopen only after mapped evidence changes", async () => {
        const db = freshDb();
        try {
            const projectIdentity = "git:verify-skip";
            const dir = gitProject();
            const memory = insertMemory(db, {
                projectPath: projectIdentity,
                category: "ARCHITECTURE",
                content: "This machine has an external credential helper.",
                metadataJson: JSON.stringify({ retained: "metadata" }),
            });
            recordMemoryVerifications(db, memory.id, ["src/old.ts"], 0);
            const args = verifyArgs(db, dir, projectIdentity);
            const scope = (forceBroad = false) =>
                partitionVerifyScope({
                    db,
                    projectIdentity,
                    projectDirectory: dir,
                    forceBroad,
                });
            const skip = async () => {
                const gate = await scope();
                expect(gate.inScopeIds).toEqual([memory.id]);
                const result = await applyVerifyManifest(
                    args,
                    gate.inScope,
                    `<verify><skip id="${memory.id}" reason="not provable from repository files"/></verify>`,
                );
                expect(result).toEqual({
                    verified: 0,
                    updated: 0,
                    archived: 0,
                    skipped: 1,
                    refused: 0,
                });
                expect((await scope()).inScopeIds).toEqual([]);
                expect((await scope(true)).inScopeIds).toEqual([]);
            };
            await skip();
            const saved = getMemoryById(db, memory.id)!;
            expect(saved.verificationStatus).toBe("unverified");
            expect(saved.verifiedAt).toBeNull();
            expect(getMemoryVerifications(db, [memory.id]).get(memory.id)?.verifiedAt).toBe(0);
            expect(JSON.parse(saved.metadataJson!)).toMatchObject({
                retained: "metadata",
                dreamerVerifyVerdict: "skip",
                dreamerVerifySkip: { contentHash: memory.normalizedHash },
            });
            expect(getDreamTaskBacklog(db, projectIdentity, "verify")).toEqual({
                pending: 0,
                total: 1,
            });
            expect(getDreamTaskBacklog(db, projectIdentity, "verify-broad")).toEqual({
                pending: 0,
                total: 1,
            });
            writeFileSync(path.join(dir, "src/old.ts"), "export const oldValue = 3;");
            await skip(); // the same dirty tree must not cause another prompt
            rmSync(path.join(dir, "src/old.ts"));
            await skip(); // nor an already-recorded deletion
            writeFileSync(path.join(dir, "src/old.ts"), "export const oldValue = 4;");
            await skip();
            recordMemoryVerifications(db, memory.id, ["src/new.ts"], 0);
            await skip();
            db.prepare("UPDATE memories SET content = ?, normalized_hash = ? WHERE id = ?").run(
                "A changed claim about the machine.",
                "changed-claim",
                memory.id,
            );
            expect((await scope()).inScopeIds).toEqual([memory.id]);
        } finally {
            closeQuietly(db);
        }
    });

    test("persists row-level verification status and the verdict for verify, update and archive", async () => {
        const db = freshDb();
        try {
            const projectIdentity = "git:verify-status";
            const dir = gitProject();
            const memories = ["Verified claim.", "Original claim.", "Contradicted claim."].map(
                (content) =>
                    insertMemory(db, {
                        projectPath: projectIdentity,
                        category: "ARCHITECTURE",
                        content,
                    }),
            );
            const [verified, updated, archived] = memories;
            updateMemoryVerification(db, updated!.id, "verified");
            for (const memory of memories)
                recordMemoryVerifications(db, memory.id, ["src/old.ts"], 0);
            const gate = await partitionVerifyScope({ db, projectIdentity, projectDirectory: dir });
            await applyVerifyManifest(
                verifyArgs(db, dir, projectIdentity),
                gate.inScope,
                `<verify><verified id="${verified!.id}" files="src/old.ts"/><update id="${updated!.id}" files="src/new.ts">Corrected claim.</update><archive id="${archived!.id}" reason="contradicted by source"/></verify>`,
            );
            for (const [memory, status, verdict] of [
                [verified!, "verified", "verified"],
                [updated!, "unverified", "update"],
                [archived!, "stale", "archive"],
            ] as const) {
                const saved = getMemoryById(db, memory.id)!;
                expect(saved.verificationStatus).toBe(status);
                expect(JSON.parse(saved.metadataJson!).dreamerVerifyVerdict).toBe(verdict);
            }
            expect(getMemoryById(db, verified!.id)?.verifiedAt).toBeGreaterThan(0);
            expect(
                JSON.parse(getMemoryById(db, verified!.id)!.metadataJson!).dreamerVerifiedCommit,
            ).toMatch(/^[a-f0-9]{40}$/);
        } finally {
            closeQuietly(db);
        }
    });

    test("treats an absent batch id as silence rather than verify or archive", async () => {
        const db = freshDb();
        try {
            const projectIdentity = "git:verify-silence";
            const dir = tempProject();
            const archived = insertMemory(db, {
                projectPath: projectIdentity,
                category: "ARCHITECTURE",
                content: "Archived fact.",
                sourceSessionId: "ses",
            });
            const silent = insertMemory(db, {
                projectPath: projectIdentity,
                category: "ARCHITECTURE",
                content: "Silent fact.",
                sourceSessionId: "ses",
            });
            recordMemoryVerifications(db, archived.id, ["src/old.ts"], 1_000);
            recordMemoryVerifications(db, silent.id, ["src/old.ts"], 1_000);

            const result = await applyVerifyManifest(
                verifyArgs(db, dir, projectIdentity),
                [archived, silent].map((memory) => ({
                    id: memory.id,
                    category: memory.category,
                    content: memory.content,
                    mappedFiles: ["src/old.ts"],
                })),
                `<verify><archive id="${archived.id}" reason="positive contradiction"/></verify>`,
            );

            expect(result).toEqual({
                verified: 0,
                updated: 0,
                archived: 1,
                skipped: 0,
                refused: 0,
            });
            expect(getMemoryById(db, archived.id)?.status).toBe("archived");
            expect(db.prepare("SELECT previous_text FROM memory_history").all()).toEqual([
                { previous_text: archived.content },
            ]);
            expect(db.prepare("SELECT COUNT(*) AS n FROM memory_tool_proposals").get()).toEqual({
                n: 0,
            });
            expect(getMemoryById(db, silent.id)?.status).toBe("active");
            const silentState = getMemoryVerifications(db, [silent.id]).get(silent.id);
            expect(silentState?.files).toEqual(["src/old.ts"]);
            expect(silentState?.verifiedAt).toBe(1_000);
        } finally {
            closeQuietly(db);
        }
    });

    test("drops unknown ids and commits the valid verification remainder", async () => {
        const db = freshDb();
        try {
            const projectIdentity = "git:verify-unknown";
            const dir = tempProject();
            const verified = insertMemory(db, {
                projectPath: projectIdentity,
                category: "ARCHITECTURE",
                content: "Verified fact.",
                sourceSessionId: "ses",
            });
            const silent = insertMemory(db, {
                projectPath: projectIdentity,
                category: "ARCHITECTURE",
                content: "Silent fact.",
                sourceSessionId: "ses",
            });
            const unknown = insertMemory(db, {
                projectPath: projectIdentity,
                category: "ARCHITECTURE",
                content: "Wrong batch fact.",
                sourceSessionId: "ses",
            });
            for (const memory of [verified, silent, unknown]) {
                recordMemoryVerifications(db, memory.id, ["src/old.ts"], 1_000);
            }

            const result = await applyVerifyManifest(
                verifyArgs(db, dir, projectIdentity),
                [verified, silent].map((memory) => ({
                    id: memory.id,
                    category: memory.category,
                    content: memory.content,
                    mappedFiles: ["src/old.ts"],
                })),
                `<verify><verified id="${verified.id}" files="src/old.ts"/><archive id="${unknown.id}" reason="wrong batch"/></verify>`,
            );

            expect(result).toEqual({
                verified: 1,
                updated: 0,
                archived: 0,
                skipped: 0,
                refused: 0,
            });
            expect(
                getMemoryVerifications(db, [verified.id]).get(verified.id)?.verifiedAt,
            ).toBeGreaterThan(1_000);
            expect(getMemoryVerifications(db, [silent.id]).get(silent.id)?.verifiedAt).toBe(1_000);
            expect(getMemoryById(db, unknown.id)?.status).toBe("active");
            expect(getMemoryVerifications(db, [unknown.id]).get(unknown.id)?.verifiedAt).toBe(
                1_000,
            );
        } finally {
            closeQuietly(db);
        }
    });

    test("rejects a mostly-wrong manifest before any verification or archive writes", async () => {
        const db = freshDb();
        try {
            const projectIdentity = "git:verify-mostly-wrong";
            const dir = tempProject();
            const batch = ["First", "Second", "Third"].map((content) =>
                insertMemory(db, {
                    projectPath: projectIdentity,
                    category: "ARCHITECTURE",
                    content,
                    sourceSessionId: "ses",
                }),
            );
            const unknown = insertMemory(db, {
                projectPath: projectIdentity,
                category: "ARCHITECTURE",
                content: "Wrong batch fact.",
                sourceSessionId: "ses",
            });
            for (const memory of [...batch, unknown]) {
                recordMemoryVerifications(db, memory.id, ["src/old.ts"], 1_000);
            }

            await expect(
                applyVerifyManifest(
                    verifyArgs(db, dir, projectIdentity),
                    batch.map((memory) => ({
                        id: memory.id,
                        category: memory.category,
                        content: memory.content,
                        mappedFiles: ["src/old.ts"],
                    })),
                    `<verify><archive id="${batch[0]?.id}" reason="stale"/><verified id="${unknown.id}" files="src/old.ts"/></verify>`,
                ),
            ).rejects.toThrow(/mostly-wrong manifest/);

            for (const memory of [...batch, unknown]) {
                expect(getMemoryById(db, memory.id)?.status).toBe("active");
                expect(getMemoryVerifications(db, [memory.id]).get(memory.id)?.verifiedAt).toBe(
                    1_000,
                );
            }
        } finally {
            closeQuietly(db);
        }
    });

    test("refuses directive-shaped PROJECT_RULES updates before content rewrite", async () => {
        const db = freshDb();
        try {
            const projectIdentity = "git:verify-directive-update";
            const dir = tempProject();
            const memory = insertMemory(db, {
                projectPath: projectIdentity,
                category: "PROJECT_RULES",
                content: "Always run src/old.ts first and brief workers with the complete result.",
                sourceSessionId: "ses",
            });
            recordMemoryVerifications(db, memory.id, ["src/old.ts"], 1_000);

            const result = await applyVerifyManifest(
                verifyArgs(db, dir, projectIdentity),
                [
                    {
                        id: memory.id,
                        category: memory.category,
                        content: memory.content,
                        mappedFiles: ["src/old.ts"],
                    },
                ],
                `<verify><update id="${memory.id}" files="src/new.ts">The analyzer in src/new.ts returns a complete cache-bust result to every worker.</update></verify>`,
            );

            expect(result).toEqual({
                verified: 0,
                updated: 0,
                archived: 0,
                skipped: 0,
                refused: 1,
            });
            expect(getMemoryById(db, memory.id)?.content).toBe(memory.content);
            expect(getMemoryVerifications(db, [memory.id]).get(memory.id)?.verifiedAt).toBe(1_000);
        } finally {
            closeQuietly(db);
        }
    });

    test("refuses and audits a rewrite that drops more than half the original content", async () => {
        const db = freshDb();
        const logSpy = spyOn(logger, "log").mockImplementation(() => {});
        try {
            const projectIdentity = "git:verify-content-loss";
            const dir = tempProject();
            const memory = insertMemory(db, {
                projectPath: projectIdentity,
                category: "ARCHITECTURE",
                content:
                    "The cache verifier reads src/old.ts, compares every stored key, preserves the invalidation reason, and reports the complete mismatch before changing state.",
                sourceSessionId: "ses",
            });
            recordMemoryVerifications(db, memory.id, ["src/old.ts"], 1_000);

            const result = await applyVerifyManifest(
                verifyArgs(db, dir, projectIdentity),
                [
                    {
                        id: memory.id,
                        category: memory.category,
                        content: memory.content,
                        mappedFiles: ["src/old.ts"],
                    },
                ],
                `<verify><update id="${memory.id}" files="src/new.ts">Uses src/new.ts.</update></verify>`,
            );

            expect(result).toEqual({
                verified: 0,
                updated: 0,
                archived: 0,
                skipped: 0,
                refused: 1,
            });
            expect(getMemoryById(db, memory.id)?.content).toBe(memory.content);
            expect(getMemoryVerifications(db, [memory.id]).get(memory.id)).toMatchObject({
                files: ["src/old.ts"],
                verifiedAt: 1_000,
            });
            expect(
                logSpy.mock.calls.some(
                    ([message]) =>
                        typeof message === "string" &&
                        message.includes(`memory_id=${memory.id} verdict=update`) &&
                        message.includes("reason=content-loss"),
                ),
            ).toBe(true);
        } finally {
            logSpy.mockRestore();
            closeQuietly(db);
        }
    });

    test("refuses a rewrite onto another memory's exact content without losing the rest of the batch", async () => {
        const db = freshDb();
        const logSpy = spyOn(logger, "log").mockImplementation(() => {});
        try {
            const projectIdentity = "git:verify-duplicate";
            const dir = tempProject();
            const existing = insertMemory(db, {
                projectPath: projectIdentity,
                category: "ARCHITECTURE",
                content: "The cache verifier now reads src/new.ts before it changes state.",
                sourceSessionId: "ses",
            });
            const target = insertMemory(db, {
                projectPath: projectIdentity,
                category: "ARCHITECTURE",
                content: "The cache verifier reads src/old.ts before it changes state.",
                sourceSessionId: "ses",
            });
            const other = insertMemory(db, {
                projectPath: projectIdentity,
                category: "ARCHITECTURE",
                content: "The store keeps one writer lease per data directory.",
                sourceSessionId: "ses",
            });

            const result = await applyVerifyManifest(
                verifyArgs(db, dir, projectIdentity),
                [target, other].map((memory) => ({
                    id: memory.id,
                    category: memory.category,
                    content: memory.content,
                    mappedFiles: [],
                })),
                `<verify><update id="${target.id}" files="src/new.ts">${existing.content}</update><verified id="${other.id}" files="src/old.ts"/></verify>`,
            );

            // The duplicate rewrite is refused; the same batch still verifies the other memory.
            expect(result).toEqual({
                verified: 1,
                updated: 0,
                archived: 0,
                skipped: 0,
                refused: 1,
            });
            expect(getMemoryById(db, target.id)?.content).toBe(target.content);
            expect(getMemoryById(db, existing.id)?.content).toBe(existing.content);
            expect(
                logSpy.mock.calls.some(
                    ([message]) =>
                        typeof message === "string" &&
                        message.includes(`memory_id=${target.id} verdict=update`) &&
                        message.includes(`reason=duplicate-of duplicate_id=${existing.id}`),
                ),
            ).toBe(true);
        } finally {
            logSpy.mockRestore();
            closeQuietly(db);
        }
    });

    test("applies explicitly marked consolidation and records undo history", async () => {
        const db = freshDb();
        try {
            const projectIdentity = "git:verify-consolidation";
            const dir = tempProject();
            const memory = insertMemory(db, {
                projectPath: projectIdentity,
                category: "ARCHITECTURE",
                content:
                    "The cache verifier reads src/old.ts, compares every stored key, preserves the invalidation reason, and reports the complete mismatch before changing state.",
                sourceSessionId: "ses",
            });
            recordMemoryVerifications(db, memory.id, ["src/old.ts"], 1_000);

            const result = await applyVerifyManifest(
                verifyArgs(db, dir, projectIdentity),
                [
                    {
                        id: memory.id,
                        category: memory.category,
                        content: memory.content,
                        mappedFiles: ["src/old.ts"],
                    },
                ],
                `<verify><update id="${memory.id}" files="src/new.ts" consolidation="true">Uses src/new.ts.</update></verify>`,
            );

            expect(result).toEqual({
                verified: 0,
                updated: 1,
                archived: 0,
                skipped: 0,
                refused: 0,
            });
            expect(getMemoryById(db, memory.id)?.content).toBe("Uses src/new.ts.");
            expect(
                db
                    .prepare("SELECT previous_text FROM memory_history WHERE memory_id=?")
                    .all(memory.id),
            ).toEqual([{ previous_text: memory.content }]);
        } finally {
            closeQuietly(db);
        }
    });

    test("content corrections invalidate file mappings and clear stale embedding cache", async () => {
        const db = freshDb();
        try {
            const projectIdentity = "git:test";
            const dir = tempProject();
            const memory = insertMemory(db, {
                projectPath: projectIdentity,
                category: "ARCHITECTURE",
                content: "Old value lives in src/old.ts.",
                sourceSessionId: "ses",
            });
            recordMemoryVerifications(db, memory.id, ["src/old.ts"], 1_000);
            saveEmbedding(db, memory.id, new Float32Array([1, 2, 3, 4]), "model-a");
            expect(getProjectEmbeddings(db, projectIdentity, "model-a").has(memory.id)).toBe(true);

            const result = await applyVerifyManifest(
                verifyArgs(db, dir, projectIdentity),
                [
                    {
                        id: memory.id,
                        category: memory.category,
                        content: memory.content,
                        mappedFiles: ["src/old.ts"],
                    },
                ],
                `<verify><update id="${memory.id}" files="src/new.ts">New value lives in src/new.ts.</update></verify>`,
            );

            expect(result).toEqual({
                verified: 0,
                updated: 1,
                archived: 0,
                skipped: 0,
                refused: 0,
            });
            expect(getMemoryById(db, memory.id)?.content).toBe("New value lives in src/new.ts.");
            // The rewritten text's evidence has not been checked yet. Keep the
            // reported files as an outcome, not as a fresh confirmation.
            expect(getMemoryVerifications(db, [memory.id]).get(memory.id)).toBeUndefined();
            expect(getMemoryById(db, memory.id)?.verificationStatus).toBe("unverified");
            expect(
                db.prepare("SELECT verify_files_json FROM memories WHERE id=?").get(memory.id),
            ).toEqual({ verify_files_json: JSON.stringify(["src/new.ts"]) });
            expect(loadAllEmbeddings(db, projectIdentity, "model-a").has(memory.id)).toBe(false);
            expect(peekProjectEmbeddings(projectIdentity, "model-a")?.has(memory.id)).toBe(false);
            expect(
                db
                    .prepare("SELECT previous_text FROM memory_history WHERE memory_id=?")
                    .all(memory.id),
            ).toEqual([{ previous_text: memory.content }]);
        } finally {
            closeQuietly(db);
        }
    });

    test("rejects conflicting terminal verdicts for the same memory id", async () => {
        const db = freshDb();
        try {
            const projectIdentity = "git:test";
            const dir = tempProject();
            const memory = insertMemory(db, {
                projectPath: projectIdentity,
                category: "ARCHITECTURE",
                content: "Old value lives in src/old.ts.",
                sourceSessionId: "ses",
            });
            recordMemoryVerifications(db, memory.id, ["src/old.ts"], 1_000);

            await expect(
                applyVerifyManifest(
                    verifyArgs(db, dir, projectIdentity),
                    [
                        {
                            id: memory.id,
                            category: memory.category,
                            content: memory.content,
                            mappedFiles: ["src/old.ts"],
                        },
                    ],
                    `<verify><verified id="${memory.id}" files="src/old.ts"/><archive id="${memory.id}" reason="stale"/></verify>`,
                ),
            ).rejects.toThrow(/duplicate id/);

            expect(getMemoryById(db, memory.id)?.status).toBe("active");
            const state = getMemoryVerifications(db, [memory.id]).get(memory.id);
            expect(state?.files).toEqual(["src/old.ts"]);
            expect(state?.verifiedAt).toBe(1_000);
        } finally {
            closeQuietly(db);
        }
    });

    test("rejects a missing root before any DB write", async () => {
        const db = freshDb();
        try {
            const projectIdentity = "git:verify-missing-root";
            const dir = tempProject();
            const memory = insertMemory(db, {
                projectPath: projectIdentity,
                category: "ARCHITECTURE",
                content: "Old value lives in src/old.ts.",
                sourceSessionId: "ses",
            });
            recordMemoryVerifications(db, memory.id, ["src/old.ts"], 1_000);

            await expect(
                applyVerifyManifest(
                    verifyArgs(db, dir, projectIdentity),
                    [
                        {
                            id: memory.id,
                            category: memory.category,
                            content: memory.content,
                            mappedFiles: ["src/old.ts"],
                        },
                    ],
                    `<archive id="${memory.id}" reason="stale"/>`,
                ),
            ).rejects.toThrow(/root <archive> unrecognized/);

            expect(getMemoryById(db, memory.id)?.status).toBe("active");
            const state = getMemoryVerifications(db, [memory.id]).get(memory.id);
            expect(state?.files).toEqual(["src/old.ts"]);
            expect(state?.verifiedAt).toBe(1_000);
        } finally {
            closeQuietly(db);
        }
    });

    test("rejects a truncated manifest before any DB write", async () => {
        const db = freshDb();
        try {
            const projectIdentity = "git:test";
            const dir = tempProject();
            const memory = insertMemory(db, {
                projectPath: projectIdentity,
                category: "ARCHITECTURE",
                content: "Old value lives in src/old.ts.",
                sourceSessionId: "ses",
            });
            recordMemoryVerifications(db, memory.id, ["src/old.ts"], 1_000);

            await expect(
                applyVerifyManifest(
                    verifyArgs(db, dir, projectIdentity),
                    [
                        {
                            id: memory.id,
                            category: memory.category,
                            content: memory.content,
                            mappedFiles: ["src/old.ts"],
                        },
                    ],
                    `<verify><archive id="${memory.id}" reason="stale"/>`,
                ),
            ).rejects.toThrow(/closing root/);

            expect(getMemoryById(db, memory.id)?.status).toBe("active");
            const state = getMemoryVerifications(db, [memory.id]).get(memory.id);
            expect(state?.files).toEqual(["src/old.ts"]);
            expect(state?.verifiedAt).toBe(1_000);
        } finally {
            closeQuietly(db);
        }
    });
});

describe("verify module applier", () => {
    test("writes through memory.set_verification using shared context row ids", async () => {
        const db = freshDb();
        try {
            const projectIdentity = "git:module-verify";
            const dir = tempProject();
            const memory = insertMemory(db, {
                projectPath: projectIdentity,
                category: "ARCHITECTURE",
                content: "The module owns this verified memory.",
            });
            const calls: Array<{ method: string; body: unknown }> = [];
            const args = verifyArgs(db, dir, projectIdentity);
            args.normalizeFiles = async (files) => [...files];
            args.moduleRoute = {
                moduleClient: {
                    call: async (request) => {
                        calls.push(request);
                        return {
                            accepted: [memory.id],
                            rejected: [],
                            results: [{ memory_id: memory.id, result: "confirmed" }],
                        };
                    },
                },
                moduleSessionId: "ses-module-verify",
                moduleProjectRoot: dir,
                moduleCommandId: "verify-command",
            };

            expect(
                await applyVerifyManifest(
                    args,
                    [
                        {
                            id: memory.id,
                            category: memory.category,
                            content: memory.content,
                            mappedFiles: ["src/old.ts"],
                        },
                    ],
                    `<verify><verified id="${memory.id}" files="src/old.ts"/></verify>`,
                ),
            ).toEqual({ verified: 1, updated: 0, archived: 0, skipped: 0, refused: 0 });
            expect(calls).toHaveLength(1);
            expect(calls[0]).toMatchObject({
                method: "memory.set_verification",
                body: {
                    arguments: {
                        memory_project: projectIdentity,
                        rows: [
                            {
                                memory_id: memory.id,
                                content_hash_at_prompt: memory.normalizedHash,
                                verification_status: "verified",
                                expected_revision: 1,
                                files: ["src/old.ts"],
                                checked_commit: null,
                            },
                        ],
                    },
                },
            });
            expect(getMemoryVerifications(db, [memory.id]).size).toBe(0);
        } finally {
            closeQuietly(db);
        }
    });

    test("records a refused directive archive through MODULE authority without applying it", async () => {
        const db = freshDb();
        try {
            const projectIdentity = "git:module-verify-directive";
            const dir = tempProject();
            const memory = insertMemory(db, {
                projectPath: projectIdentity,
                category: "PROJECT_RULES",
                content: "Never archive workflow rules because a named file omits them.",
            });
            const calls: unknown[] = [];
            const args = verifyArgs(db, dir, projectIdentity);
            args.moduleRoute = {
                moduleClient: {
                    call: async (request) => {
                        calls.push(request);
                        return {
                            accepted: [],
                            rejected: [memory.id],
                            results: [{ memory_id: memory.id, result: "refused" }],
                        };
                    },
                },
                moduleSessionId: "ses-module-verify-directive",
                moduleProjectRoot: dir,
                moduleCommandId: "verify-directive-command",
            };

            expect(
                await applyVerifyManifest(
                    args,
                    [
                        {
                            id: memory.id,
                            category: memory.category,
                            content: memory.content,
                            mappedFiles: ["src/old.ts"],
                        },
                    ],
                    `<verify><archive id="${memory.id}" reason="file does not corroborate it"/></verify>`,
                ),
            ).toEqual({ verified: 0, updated: 0, archived: 0, skipped: 0, refused: 1 });
            expect(calls).toHaveLength(1);
            expect(getMemoryById(db, memory.id)?.status).toBe("active");
        } finally {
            closeQuietly(db);
        }
    });
});

for (const budgeted of [true, false]) {
    test(`${budgeted ? "budget-finalized verification banks" : "non-budget verification rejects"} a 2/5 manifest`, async () => {
        const db = freshDb();
        try {
            const project = "git:budget-verify";
            const dir = gitProject();
            const items = Array.from({ length: 5 }, (_, index) =>
                insertMemory(db, {
                    projectPath: project,
                    category: "ARCHITECTURE",
                    content: `Verified fact ${index}.`,
                }),
            );
            for (const item of items) recordMemoryVerifications(db, item.id, ["src/old.ts"], 1_000);
            let coveredIds: number[] = [];
            let manifest = "";
            const args = verifyArgs(db, dir, project);
            // Stop after the first batch so its omitted ids and the untouched tail
            // can be observed before the next run.
            args.onProgress = () => {
                args.deadline = Date.now();
            };
            let sends = 0;
            let aborted = false;
            const messages: unknown[] = [];
            args.tokenBudget = budgeted ? 100 : undefined;
            args.client = {
                session: {
                    create: async () => ({ data: { id: "verify-budget-child" } }),
                    abort: async () => {
                        aborted = true;
                        return { data: true };
                    },
                    messages: async () => ({ data: [...messages] }),
                    status: async () => {
                        if (budgeted && sends === 1 && !aborted) {
                            if (messages.length === 1)
                                messages.push({
                                    info: {
                                        id: "step",
                                        role: "assistant",
                                        finish: "tool-calls",
                                        tokens: { input: 81 },
                                        time: { created: 1, completed: 2 },
                                    },
                                    parts: [{ type: "tool" }],
                                });
                            return { data: { "verify-budget-child": { type: "busy" } } };
                        }
                        if (messages.length === (budgeted ? 3 : 1))
                            messages.push({
                                info: {
                                    id: "final",
                                    role: "assistant",
                                    finish: "stop",
                                    tokens: { input: 25 },
                                    time: { created: 3, completed: 4 },
                                },
                                parts: [{ type: "text", text: manifest }],
                            });
                        return { data: {} };
                    },
                    promptAsync: async (request: { body: { parts: Array<{ text: string }> } }) => {
                        sends++;
                        if (sends === 1) {
                            coveredIds = [...request.body.parts[0].text.matchAll(/^\[(\d+)\]/gm)]
                                .slice(0, 2)
                                .map((match) => Number(match[1]));
                            manifest = `<verify>${coveredIds.map((id) => `<verified id="${id}" files="src/old.ts"/>`).join("")}</verify>`;
                        }
                        messages.push({
                            info: { id: `user-${sends}`, role: "user" },
                            parts: request.body.parts,
                        });
                        return { data: undefined };
                    },
                    delete: async () => ({}),
                },
            } as never;
            const result = await runVerify(args);
            expect(sends).toBe(budgeted ? 2 : 1);
            expect(result.verified).toBe(budgeted ? 2 : 0);
            expect(result.remaining).toBe(budgeted ? 3 : 5);
            const stored = getMemoryVerifications(
                db,
                items.map((item) => item.id),
            );
            expect(coveredIds).toHaveLength(2);
            for (const item of items) {
                if (budgeted && coveredIds.includes(item.id))
                    expect(stored.get(item.id)?.verifiedAt).toBeGreaterThan(1_000);
                else expect(stored.get(item.id)?.verifiedAt).toBe(1_000);
            }
            if (budgeted) {
                const resumed = scriptedVerifyClient((_call, ids) => {
                    expect([...ids].sort((a, b) => a - b)).toEqual(
                        items
                            .filter((item) => !coveredIds.includes(item.id))
                            .map((item) => item.id)
                            .sort((a, b) => a - b),
                    );
                    return { kind: "manifest" };
                });
                args.client = resumed.client as never;
                args.tokenBudget = undefined;
                args.deadline = Date.now() + VERIFY_BATCH_FLOOR_MS + 60_000;
                expect((await runVerify(args)).verified).toBe(3);
            }
        } finally {
            closeQuietly(db);
        }
    });
}

test("copied store records confirmed unmapped skipped refused and failed with files and checked commit", async () => {
    const dir = gitProject();
    const sourcePath = path.join(dir, "source.db");
    const copyPath = path.join(dir, "copy.db");
    const source = new Database(sourcePath);
    initializeDatabase(source);
    runMigrations(source);
    const project = "git:verify-audit";
    const memories = ["confirmed", "unmapped", "skipped", "refused", "failed"].map((name) =>
        insertMemory(source, {
            projectPath: project,
            category: name === "refused" ? "PROJECT_RULES" : "ARCHITECTURE",
            content:
                name === "refused"
                    ? "Never archive workflow rules because a named file omits them."
                    : `${name} claim lives in src/old.ts.`,
        }),
    );
    for (const [index, memory] of memories.entries())
        if (index !== 1) recordMemoryVerifications(source, memory.id, ["src/old.ts"], 0);
    source.close();
    copyFileSync(sourcePath, copyPath);
    const db = new Database(copyPath);
    try {
        const args = verifyArgs(db, dir, project);
        args.client = scriptedVerifyClient(() => ({ kind: "text", text: "not a manifest" }))
            .client as never;
        await runVerify(args);
        const [confirmed, , skipped, refused] = memories;
        const batch = [confirmed, skipped, refused].map((memory) => ({
            ...memory,
            revision: 1,
            mappedFiles: ["src/old.ts"],
        }));
        expect(
            await applyVerifyManifest(
                args,
                batch,
                `<verify><verified id="${confirmed.id}" files="./src/new.ts,src/old.ts,src/new.ts"/><skip id="${skipped.id}" reason="cannot decide"/><update id="${refused.id}" files="src/new.ts">A changed claim in src/new.ts.</update></verify>`,
            ),
        ).toEqual({ verified: 1, updated: 0, archived: 0, skipped: 1, refused: 1 });
        const head = execFileSync("git", ["rev-parse", "HEAD"], {
            cwd: dir,
            encoding: "utf8",
            windowsHide: true,
        }).trim();
        const rows = db
            .prepare(
                "SELECT verify_result,verify_files_json,verify_commit,verified_at FROM memories ORDER BY id",
            )
            .all() as Array<{
            verify_result: string;
            verify_files_json: string;
            verify_commit: string;
            verified_at: number | null;
        }>;
        expect(rows.map((row) => row.verify_result)).toEqual([
            "confirmed",
            "unmapped",
            "skipped",
            "refused",
            "failed",
        ]);
        expect(rows.map((row) => JSON.parse(row.verify_files_json))).toEqual([
            ["src/new.ts", "src/old.ts"],
            [],
            ["src/old.ts"],
            ["src/new.ts"],
            ["src/old.ts"],
        ]);
        expect(rows.every((row) => row.verify_commit === head)).toBe(true);
        expect(rows[0].verified_at).toBeGreaterThan(0);
        expect(rows.slice(1).every((row) => row.verified_at === null)).toBe(true);
        expect(getMemoryVerifications(db, [confirmed.id]).get(confirmed.id)?.files).toEqual([
            "src/new.ts",
            "src/old.ts",
        ]);
        expect(
            db.prepare("SELECT operation,expected_revisions_json FROM memory_tool_proposals").all(),
        ).toEqual([]);
        for (const memory of memories)
            expect(getMemoryById(db, memory.id)?.content).toBe(memory.content);
        const original = new Database(sourcePath);
        try {
            expect(
                original
                    .prepare("SELECT COUNT(*) AS n FROM memories WHERE verify_result IS NOT NULL")
                    .get(),
            ).toEqual({ n: 0 });
        } finally {
            original.close();
        }
    } finally {
        db.close();
    }
});

test("unchanged_confirmation_is_idempotent and stale revisions or changed commits cannot reinforce", () => {
    const db = freshDb();
    try {
        const memory = insertMemory(db, {
            projectPath: "git:cas",
            category: "ARCHITECTURE",
            content: "Unchanged claim.",
        });
        const request = {
            key: "verify:once",
            projectPath: memory.projectPath,
            memoryId: memory.id,
            expectedRevision: 1,
            contentHashAtPrompt: memory.normalizedHash,
            kind: "verified" as const,
            files: ["src/old.ts"],
            checkedCommit: "a".repeat(40),
            sourceCommitMatches: true,
            checkedAt: 1000,
        };
        expect(applyMemoryVerification(db, request).verificationResult).toBe("confirmed");
        const before = db.prepare("SELECT * FROM memories WHERE id=?").get(memory.id);
        expect(
            applyMemoryVerification(db, { ...request, checkedAt: 2000 }).verificationResult,
        ).toBe("confirmed");
        expect(db.prepare("SELECT * FROM memories WHERE id=?").get(memory.id)).toEqual(before);
        db.prepare("UPDATE memories SET revision=2 WHERE id=?").run(memory.id);
        expect(
            applyMemoryVerification(db, { ...request, key: "verify:stale" }).verificationResult,
        ).toBe("stale");
        expect(getMemoryById(db, memory.id)?.verifiedAt).toBe(1000);
        expect(
            applyMemoryVerification(db, {
                ...request,
                key: "verify:commit",
                expectedRevision: 2,
                sourceCommitMatches: false,
                checkedAt: 3000,
            }).verificationResult,
        ).toBe("failed");
        expect(getMemoryById(db, memory.id)?.verifiedAt).toBe(1000);
        expect(db.prepare("SELECT COUNT(*) AS n FROM memory_history").get()).toEqual({ n: 0 });
        expect(db.prepare("SELECT COUNT(*) AS n FROM memory_mutation_log").get()).toEqual({ n: 0 });
        expect(
            db
                .prepare("SELECT COUNT(*) AS n FROM memory_journal WHERE operation='verification'")
                .get(),
        ).toEqual({ n: 2 });
    } finally {
        db.close();
    }
});

test("verification rechecks the checked commit and prompt revision after file normalization", async () => {
    const db = freshDb();
    try {
        const dir = gitProject();
        const memory = insertMemory(db, {
            projectPath: "git:verify-race",
            category: "ARCHITECTURE",
            content: "Source claim.",
        });
        const args = verifyArgs(db, dir, memory.projectPath);
        const batch = [{ ...memory, revision: 1, mappedFiles: ["src/old.ts"] }];
        args.normalizeFiles = async (files) => {
            fixtureGit(dir, [
                "-c",
                "user.name=Tests",
                "-c",
                "user.email=tests@example.com",
                "commit",
                "--allow-empty",
                "--quiet",
                "-m",
                "Moved HEAD",
            ]);
            return [...files];
        };
        expect(
            (
                await applyVerifyManifest(
                    args,
                    batch,
                    `<verify><verified id="${memory.id}" files="src/old.ts"/></verify>`,
                )
            ).verified,
        ).toBe(0);
        expect(db.prepare("SELECT verify_result FROM memories WHERE id=?").get(memory.id)).toEqual({
            verify_result: "failed",
        });
        expect(getMemoryById(db, memory.id)?.verifiedAt).toBeNull();
        args.normalizeFiles = async (files) => {
            db.prepare("UPDATE memories SET revision=2 WHERE id=?").run(memory.id);
            return [...files];
        };
        expect(
            (
                await applyVerifyManifest(
                    args,
                    batch,
                    `<verify><verified id="${memory.id}" files="src/old.ts"/></verify>`,
                )
            ).verified,
        ).toBe(0);
        expect(getMemoryVerifications(db, [memory.id]).size).toBe(0);
        expect(getMemoryById(db, memory.id)?.verifiedAt).toBeNull();
    } finally {
        db.close();
    }
});

test("direct verification mutations are revision-bound idempotent and never propose work", () => {
    const db = freshDb();
    try {
        for (const kind of ["update", "archive"] as const) {
            const memory = insertMemory(db, {
                projectPath: "git:verify-direct-cas",
                category: "ARCHITECTURE",
                content: `Original ${kind} claim.`,
            });
            const request = {
                key: `verify-direct:${kind}`,
                projectPath: memory.projectPath,
                memoryId: memory.id,
                expectedRevision: 1,
                contentHashAtPrompt: memory.normalizedHash,
                kind,
                content: "Corrected claim.",
                reason: "the files refute this memory",
                files: ["src/old.ts"],
                checkedCommit: null,
                sourceCommitMatches: true,
                checkedAt: 1000,
            };
            expect(
                applyMemoryVerification(db, {
                    ...request,
                    key: `${request.key}:stale`,
                    expectedRevision: 9,
                }).verificationResult,
            ).toBe("stale");
            expect(getMemoryById(db, memory.id)?.content).toBe(memory.content);
            expect(applyMemoryVerification(db, request).verificationResult).toBe(
                kind === "update" ? "updated" : "archived",
            );
            const after = db.prepare("SELECT * FROM memories WHERE id=?").get(memory.id);
            expect(applyMemoryVerification(db, { ...request, checkedAt: 2000 }).state).toBe(
                "applied",
            );
            expect(db.prepare("SELECT * FROM memories WHERE id=?").get(memory.id)).toEqual(after);
            expect(
                db
                    .prepare("SELECT previous_text FROM memory_history WHERE memory_id=?")
                    .all(memory.id),
            ).toEqual([{ previous_text: memory.content }]);
            expect(db.prepare("SELECT revision FROM memories WHERE id=?").get(memory.id)).toEqual({
                revision: 2,
            });
        }
        expect(db.prepare("SELECT COUNT(*) AS n FROM memory_tool_proposals").get()).toEqual({
            n: 0,
        });
        expect(db.prepare("SELECT COUNT(*) AS n FROM memory_mutation_log").get()).toEqual({ n: 0 });
    } finally {
        db.close();
    }
});

for (const content of ["", "x".repeat(20_001)]) {
    test(`invalid ${content.length ? "oversized" : "empty"} verify update never falls back to confirmation`, () => {
        const db = freshDb();
        try {
            const memory = insertMemory(db, {
                projectPath: "git:verify-invalid",
                category: "ARCHITECTURE",
                content: "Original claim.",
            });
            expect(
                applyMemoryVerification(db, {
                    key: "verify-invalid",
                    projectPath: memory.projectPath,
                    memoryId: memory.id,
                    expectedRevision: 1,
                    contentHashAtPrompt: memory.normalizedHash,
                    kind: "update",
                    content,
                    files: ["src/old.ts"],
                    checkedCommit: null,
                    sourceCommitMatches: true,
                    checkedAt: 1000,
                }).verificationResult,
            ).toBe("refused");
            expect(getMemoryById(db, memory.id)?.content).toBe(memory.content);
            expect(getMemoryById(db, memory.id)?.verifiedAt).toBeNull();
            expect(db.prepare("SELECT COUNT(*) AS n FROM memory_history").get()).toEqual({ n: 0 });
            expect(db.prepare("SELECT COUNT(*) AS n FROM memory_tool_proposals").get()).toEqual({
                n: 0,
            });
        } finally {
            db.close();
        }
    });
}

test("a direct correction with an empty backing set is unmapped and cannot inherit the old confirmation", () => {
    const db = freshDb();
    try {
        const memory = insertMemory(db, {
            projectPath: "git:verify-unmapped-update",
            category: "ARCHITECTURE",
            content: "Old claim.",
        });
        const request = {
            key: "verify-old",
            projectPath: memory.projectPath,
            memoryId: memory.id,
            expectedRevision: 1,
            contentHashAtPrompt: memory.normalizedHash,
            kind: "verified" as const,
            files: ["src/old.ts"],
            checkedCommit: null,
            sourceCommitMatches: true,
            checkedAt: 1000,
        };
        expect(applyMemoryVerification(db, request).verificationResult).toBe("confirmed");
        expect(
            applyMemoryVerification(db, {
                ...request,
                key: "verify-new",
                kind: "update",
                content: "New claim.",
                files: [],
                checkedAt: 2000,
            }).verificationResult,
        ).toBe("unmapped");
        expect(getMemoryById(db, memory.id)?.content).toBe("New claim.");
        expect(getMemoryById(db, memory.id)?.verifiedAt).toBeNull();
        expect(getMemoryById(db, memory.id)?.verificationStatus).toBe("unverified");
        expect(getMemoryVerifications(db, [memory.id]).size).toBe(0);
    } finally {
        db.close();
    }
});
