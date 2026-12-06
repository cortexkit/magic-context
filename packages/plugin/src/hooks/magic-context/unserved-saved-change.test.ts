/// <reference types="bun-types" />
// A change to bytes already sent that was saved without a served request
// carrying it (a /ctx-flush before a restart, or a rebuilding pass refused
// after it saved the change) must never be replayed in front of signed
// thinking produced before it. The saved-change record
// (storage-unserved-rewrite.ts) makes the next pass a rebuild: it removes the
// kept signed thinking, reports the rewrite, and the request after it is a
// plain cache hit.
//
// Each case drives the real OpenCode transform through the production
// messages-transform wrapper, for OpenCode 1 and for OpenCode 2's store
// generation. A signed thinking block on this model is valid only while every
// byte in front of it is unchanged; the oracle flags a signed block served
// behind provider-visible bytes that differ from the request the block was
// produced after (a gap-free run of the oldest blocks may be missing).
import { afterEach, describe, expect, it, spyOn } from "bun:test";
import { writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { appendCompartments } from "../../features/magic-context/compartment-storage";
import { insertMemory } from "../../features/magic-context/memory";
import { resolveProjectIdentity } from "../../features/magic-context/memory/project-identity";
import { createScheduler } from "../../features/magic-context/scheduler";
import {
    closeDatabase,
    getOrCreateSessionMeta,
    getTagsBySession,
    insertTag,
    openDatabase,
    queuePendingOp,
    updateSessionMeta,
    updateTagStatus,
} from "../../features/magic-context/storage";
import * as persistedMeta from "../../features/magic-context/storage-meta-persisted";
import { THINKING_BINDING_RECOVERY_FROZEN_PREFIX } from "../../features/magic-context/storage-meta-persisted";
import { clearCachedM0M1 } from "../../features/magic-context/storage-meta-shared";
import { addNote } from "../../features/magic-context/storage-notes";
import { bumpProjectMemoryEpoch } from "../../features/magic-context/storage-project-state";
import {
    readAllTrailingBlankDecisions,
    updateReplayDocument,
} from "../../features/magic-context/storage-replay-document";
import * as unservedRewriteStore from "../../features/magic-context/storage-unserved-rewrite";
import {
    raiseRewriteEpoch,
    readUnservedRewrite,
} from "../../features/magic-context/storage-unserved-rewrite";
import { createTagger } from "../../features/magic-context/tagger";
import { createMessagesTransformHandler } from "../../plugin/messages-transform";
import * as loggerModule from "../../shared/logger";
import { cleanupTestTempDir, createTestTempDirFromPath } from "../../shared/test-temp-dir";
import { stageManualBaseline } from "../../v2/fold/manual-baseline";
import { drainLastGoodSaves } from "../../v2/hooks/__tests__/oc2-context.fixture";
import { resolveModelKey } from "./event-resolvers";
import { executeFlushCounted } from "./execute-flush";
import { noteHostCheckpointCommit } from "./host-checkpoint-ride";
import { clearPersistedLkgSlotStrict, createDbLkgPersistence } from "./lkg-persist";
import * as lkgRecoveryPrefix from "./lkg-recovery-prefix";
import { dropSlot, registerLkgPersistence, resetLkgSlotsForTest } from "./lkg-slot";
import { onNoteTrigger } from "./note-nudger";
import { noteFlushedChange, requestPendingMaterialization } from "./pending-materialization";
import { providerVisiblePart } from "./provider-visible-parts";
import { bindSystemDateRequestIdentity, registerSystemDateRefresh } from "./system-date-refresh";
import { createSystemPromptHashHandler } from "./system-prompt-hash";
import { createTransform } from "./transform";
import * as postprocessPhase from "./transform-postprocess-phase";

const VERBOSE = process.env.MC_SIGNED_THINKING_VERBOSE === "1";
const MODEL = { providerID: "anthropic", modelID: "claude-opus-5-5" };
const BULK = "ROW value = compute(input, options); // generated line\n".repeat(40);

type Part = Record<string, unknown>;
type Message = { info: Record<string, unknown>; parts: Part[] };
type View = { role: unknown; parts: string[] };

const tempDirs: string[] = [];
const originalXdgDataHome = process.env.XDG_DATA_HOME;
afterEach(() => {
    resetLkgSlotsForTest();
    closeDatabase();
    if (originalXdgDataHome === undefined) delete process.env.XDG_DATA_HOME;
    else process.env.XDG_DATA_HOME = originalXdgDataHome;
    for (const dir of tempDirs) cleanupTestTempDir(dir);
    tempDirs.length = 0;
});

const isThinking = (part: Part) =>
    part.type === "reasoning" &&
    typeof part.text === "string" &&
    part.text !== "" &&
    (part.metadata as { anthropic?: unknown } | undefined)?.anthropic !== undefined;
const signatureOf = (part: Part) =>
    String(
        (part.metadata as { anthropic?: { signature?: unknown } } | undefined)?.anthropic
            ?.signature,
    );

function view(message: Message): View {
    return {
        role: message.info.role,
        parts: message.parts
            .filter((p) => !((p.type === "text" || p.type === "reasoning") && p.text === ""))
            .filter((p) => p.ignored !== true)
            .map((p) =>
                isThinking(p)
                    ? `THINK:${signatureOf(p)}:${String(p.text)}`
                    : JSON.stringify(providerVisiblePart(p as never)),
            ),
    };
}

function firstDiff(a: string[], b: string[]): string {
    for (let i = 0; i < Math.max(a.length, b.length); i++)
        if (a[i] !== b[i])
            return `part ${i}: ${String(a[i]).slice(0, 90)} -> ${String(b[i]).slice(0, 90)}`;
    return "same";
}

/**
 * Null when `now` (the bytes now served in front of a signed block) still
 * matches `birth` (the bytes in front of it when it was produced), allowing
 * only a gap-free run of the oldest thinking blocks to be missing.
 */
function bindingProblem(birth: View[], now: View[]): string | null {
    if (birth.length !== now.length)
        return `prefix has ${now.length} messages, birth had ${birth.length}`;
    const born: string[] = [];
    const kept: string[] = [];
    for (let i = 0; i < birth.length; i++) {
        const a = birth[i]!;
        const b = now[i]!;
        if (a.role !== b.role) return `message ${i} role changed`;
        const ao = a.parts.filter((p) => !p.startsWith("THINK:"));
        const bo = b.parts.filter((p) => !p.startsWith("THINK:"));
        if (JSON.stringify(ao) !== JSON.stringify(bo))
            return `message ${i} bytes changed (${firstDiff(ao, bo)})`;
        born.push(...a.parts.filter((p) => p.startsWith("THINK:")));
        kept.push(...b.parts.filter((p) => p.startsWith("THINK:")));
    }
    const offset = born.length - kept.length;
    if (offset < 0) return "prefix gained thinking blocks";
    for (let i = 0; i < kept.length; i++)
        if (born[offset + i] !== kept[i]) return "thinking removed from the middle or edited";
    return null;
}

const signedSignatures = (messages: Message[]) =>
    messages.flatMap((m) => m.parts.filter(isThinking).map(signatureOf));

interface SessionOptions {
    compactionOff?: boolean;
    memory?: boolean;
    /** The session's model; Opus 5.5 (prefix-bound signed thinking) by default. */
    model?: { providerID: string; modelID: string };
}

/**
 * One OpenCode session on Opus 5.5, as in signed-thinking-prefix-edits.test.ts.
 * `pass()` serves the current source through the production wrapper and, when
 * given a date, the system-prompt hook after it (OpenCode 2's order, both
 * stages bound to one request identity).
 */
function session(host: "opencode1" | "opencode2", sessionId: string, options: SessionOptions = {}) {
    let model = options.model ?? MODEL;
    const liveModels = new Map([[sessionId, model]]);
    const dataHome = createTestTempDirFromPath(join(tmpdir(), "mc-review-refused-rebuild-data-"));
    const directory = createTestTempDirFromPath(
        join(tmpdir(), "mc-review-refused-rebuild-session-"),
    );
    tempDirs.push(dataHome, directory);
    process.env.XDG_DATA_HOME = dataHome;
    writeFileSync(join(directory, "ARCHITECTURE.md"), "# Architecture\n\nv1\n");
    let db = openDatabase();
    getOrCreateSessionMeta(db, sessionId);
    updateSessionMeta(db, sessionId, { cacheTtl: "5m", lastResponseTime: Date.now() });
    const usage = new Map([
        [
            sessionId,
            {
                usage: { percentage: 30, inputTokens: 30_000 },
                updatedAt: Date.now(),
                hasUsageTokens: true,
            },
        ],
    ]);
    const pending = new Set<string>();
    const historyRefreshSessions = new Set<string>();
    const systemPromptRefreshSessions = new Set<string>();
    registerSystemDateRefresh(historyRefreshSessions);
    const logs: string[] = [];
    let handler!: (input: unknown, output: unknown) => Promise<unknown>;
    let systemHandler!: (input: unknown, output: unknown) => Promise<unknown>;
    const build = () => {
        // As the plugin's start-up does (hook.ts): the last-good request is saved
        // in the database, so after a restart the transform can still read it,
        // along with the record of whether a replay of it was still being served.
        registerLkgPersistence(createDbLkgPersistence(db));
        const transform = createTransform({
            db,
            tagger: createTagger(),
            scheduler: createScheduler({ executeThresholdPercentage: 65 }),
            contextUsageMap: usage,
            historyRefreshSessions,
            pendingMaterializationSessions: pending,
            lastHeuristicsTurnId: new Map(),
            liveModelBySession: liveModels,
            protectedTokens: 2000,
            protectedTools: { bash: 0 },
            historianRunnable: false,
            directory,
            sessionDirectoryBySession: new Map([[sessionId, directory]]),
            ...(options.compactionOff ? { compactionOff: true, injectDocs: true } : {}),
            ...(options.memory
                ? { memoryConfig: { enabled: true, injectionBudgetTokens: 500, autoPromote: true } }
                : {}),
            ...(host === "opencode2"
                ? {
                      storeGeneration: "v2" as const,
                      hostCleanupCompactionMarkers: () => ({
                          verified: true,
                          removedLineages: 0,
                          removedRows: 0,
                          retainedLineages: 0,
                      }),
                  }
                : {}),
        } as never);
        handler = createMessagesTransformHandler({
            magicContext: {
                "experimental.chat.messages.transform": async (input: unknown, output: unknown) => {
                    await transform(input as never, output as never);
                },
            },
        } as never) as never;
        systemHandler = createSystemPromptHashHandler({
            db,
            dreamerEnabled: false,
            resolveModel: () => model,
            historyRefreshSessions,
            systemPromptRefreshSessions,
            pendingMaterializationSessions: pending,
            lastHeuristicsTurnId: new Map(),
        } as never).handler as never;
    };
    build();
    const source: Message[] = [];
    const births = new Map<string, { views: View[]; date: string | undefined }>();
    const problems: string[] = [];
    let served: Message[] = [];
    let servedDate: string | undefined;
    let clock = 1;
    let passNumber = 0;
    const projectIdentity = resolveProjectIdentity(directory);
    return {
        get db() {
            return db;
        },
        sessionId,
        logs,
        problems,
        /** How many passes have run so far; problems name their pass by this number. */
        get passNumber() {
            return passNumber;
        },
        /** The person switches the session's model; later turns use it. */
        setModel(next: { providerID: string; modelID: string }) {
            model = next;
            liveModels.set(sessionId, next);
        },
        setUsage(percentage: number) {
            usage.set(sessionId, {
                usage: { percentage, inputTokens: percentage * 1000 },
                updatedAt: Date.now(),
                hasUsageTokens: true,
            });
        },
        /** A process restart: in-memory last-good state is lost, the database reopens. */
        restart() {
            // A real restart also loses the process-local one-shot signal sets
            // (/ctx-flush's pending materialization and history refresh).
            pending.clear();
            historyRefreshSessions.clear();
            systemPromptRefreshSessions.clear();
            resetLkgSlotsForTest();
            closeDatabase();
            db = openDatabase();
            build();
        },
        user(text: string) {
            source.push({
                info: {
                    id: `u${clock}`,
                    role: "user",
                    sessionID: sessionId,
                    time: { created: clock++ },
                },
                parts: [{ type: "text", text }],
            });
        },
        /** One tool-loop step, with signed thinking of `reasoning` tokens. */
        step(n: number, reasoning: number) {
            source.push({
                info: {
                    id: `step-${n}`,
                    role: "assistant",
                    sessionID: sessionId,
                    time: { created: clock++ },
                    finish: "tool-calls",
                    ...model,
                    tokens: { input: 0, output: 300, reasoning },
                },
                parts: [
                    {
                        type: "reasoning",
                        text: `step ${n}: run the next command`,
                        metadata: { anthropic: { signature: `sig-${n}` } },
                    },
                    {
                        type: "tool",
                        callID: `call-${n}`,
                        tool: "bash",
                        state: {
                            status: "completed",
                            input: { command: `seq ${n}` },
                            output: `${n}\n${BULK}`,
                        },
                    },
                ],
            });
            births.set(`sig-${n}`, { views: served.map(view), date: servedDate });
        },
        /** A final answer without thinking, which ends the turn. */
        reply(text: string) {
            source.push({
                info: {
                    id: `reply-${clock}`,
                    role: "assistant",
                    sessionID: sessionId,
                    time: { created: clock++ },
                    finish: "stop",
                    ...model,
                    tokens: { input: 0, output: 50, reasoning: 0 },
                },
                parts: [{ type: "text", text }],
            });
        },
        editMemory(content: string) {
            insertMemory(db, {
                projectPath: projectIdentity,
                category: "USER_DIRECTIVES",
                content,
            });
            bumpProjectMemoryEpoch(db, projectIdentity);
        },
        /** Queue a ctx_reduce drop of a source message's first tagged part. */
        queueDrop(messageId: string) {
            const tag = getTagsBySession(db, sessionId).find(
                (row) => row.type === "message" && row.messageId.startsWith(`${messageId}:`),
            );
            if (!tag) throw new Error(`no tag for ${messageId}`);
            queuePendingOp(db, sessionId, tag.tagNumber, "drop");
            return tag.tagNumber;
        },
        /** Append a message as the host would store it. */
        raw(message: Message) {
            source.push(message);
        },
        /** The process's pending-materialization set (what the hooks signal). */
        get pending() {
            return pending;
        },
        /** Queue a ctx_reduce drop of a tool call's output. */
        queueToolDrop(callId: string) {
            const tag = getTagsBySession(db, sessionId).find(
                (row) => row.type === "tool" && row.messageId.includes(callId),
            );
            if (!tag) throw new Error(`no tool tag for ${callId}`);
            queuePendingOp(db, sessionId, tag.tagNumber, "drop");
            return tag.tagNumber;
        },
        /** /ctx-flush as command-handler.ts / rpc-handlers.ts run it. */
        flush() {
            const result = executeFlushCounted(db, sessionId);
            historyRefreshSessions.add(sessionId);
            systemPromptRefreshSessions.add(sessionId);
            requestPendingMaterialization(pending, sessionId, "user_flush");
            if (result.dropped > 0) noteFlushedChange(pending, sessionId);
            return result.message;
        },
        /** Remove every saved last-good request, in memory and in the store. */
        forgetLastGood() {
            dropSlot(sessionId, "probe");
            resetLkgSlotsForTest();
            clearPersistedLkgSlotStrict(db, sessionId);
        },
        signalState() {
            return {
                pending: pending.has(sessionId),
                history: historyRefreshSessions.has(sessionId),
            };
        },
        clearHead() {
            clearCachedM0M1(db, sessionId);
        },
        cachedM0() {
            return getOrCreateSessionMeta(db, sessionId).cachedM0Bytes?.toString() ?? null;
        },
        cachedM1() {
            return getOrCreateSessionMeta(db, sessionId).cachedM1Bytes?.toString() ?? null;
        },
        /**
         * Serves one request; returns null messages when the turn was refused.
         * `bust` is the pass's rewrite report, undefined when no pass completed
         * (a refusal or a replay of the last good request).
         */
        async pass(
            date?: string,
        ): Promise<{ messages: Message[] | null; prompt?: string; bust?: boolean }> {
            passNumber++;
            logs.length = 0;
            let bust: boolean | undefined;
            const runPhase = postprocessPhase.runPostTransformPhase;
            const phase = spyOn(postprocessPhase, "runPostTransformPhase").mockImplementation(
                async (phaseArgs) => {
                    const result = await runPhase(phaseArgs);
                    bust = result.bustedThisPass;
                    return result;
                },
            );
            const log = spyOn(loggerModule, "sessionLog").mockImplementation(
                (...args: unknown[]) => {
                    logs.push(args.slice(1).map(String).join(" "));
                },
            );
            try {
                const messages = structuredClone(source);
                const output = { messages };
                const identity = {};
                bindSystemDateRequestIdentity(output, identity);
                const system =
                    date === undefined
                        ? undefined
                        : {
                              system: [
                                  `Base instructions\n<plugin-env>\n  Date: ${date}\n</plugin-env>`,
                              ],
                          };
                try {
                    await handler({}, output);
                } catch (error) {
                    logs.push(`REFUSED ${(error as Error).message}`);
                    return { messages: null };
                }
                // A replay of the last good request runs no postprocess phase to
                // completion, so its report stays undefined.
                if (logs.some((line) => /lkg_replay_served/.test(line))) bust = undefined;
                if (system)
                    await systemHandler(
                        { sessionID: sessionId, dateRefreshRequest: identity },
                        system,
                    );
                let prompt: string | undefined;
                if (system) {
                    prompt = system.system.join("\n");
                    servedDate = /Date: (\S+)/.exec(prompt)?.[1];
                }
                const views = output.messages.map(view);
                for (let i = 0; i < output.messages.length; i++)
                    for (const part of output.messages[i]!.parts) {
                        if (!isThinking(part)) continue;
                        const birth = births.get(signatureOf(part));
                        if (!birth) continue;
                        const problem = bindingProblem(birth.views, views.slice(0, i));
                        if (problem)
                            problems.push(`pass ${passNumber}: ${signatureOf(part)}: ${problem}`);
                        else if (
                            date !== undefined &&
                            birth.date !== undefined &&
                            birth.date !== servedDate
                        )
                            problems.push(
                                `pass ${passNumber}: ${signatureOf(part)}: system date ${birth.date} -> ${servedDate}`,
                            );
                    }
                served = output.messages;
                updateSessionMeta(db, sessionId, { lastResponseTime: Date.now() });
                return { messages: output.messages, prompt, bust };
            } finally {
                phase.mockRestore();
                log.mockRestore();
                await drainLastGoodSaves();
            }
        },
        relevantLogs() {
            if (VERBOSE) return logs.filter((l) => !l.startsWith("transform stage:"));
            return logs.filter((l) =>
                /hold|frozen|strip|fold decision|lkg|LKG|REFUSED|date|release|rewrite permission|recovery/i.test(
                    l,
                ),
            );
        },
    };
}

const HOSTS = ["opencode1", "opencode2"] as const;
type Session = ReturnType<typeof session>;
type Served = { label: string; messages: Message[]; bust?: boolean };

/** Fail the pass at its last refusal site, right before it saves its request as the last good one. */
function failLate(): () => void {
    const spies = [
        spyOn(lkgRecoveryPrefix, "readPersistedLkgUntaggedInputIds").mockReturnValue([
            "untagged-row-no-longer-served",
        ]),
        spyOn(lkgRecoveryPrefix, "persistLkgUntaggedInputIds").mockReturnValue(false),
    ];
    return () => {
        for (const spy of spies) spy.mockRestore();
    };
}

/**
 * Fail the saved removal of signed thinking at the end of the postprocess
 * phase, after the pass drained its queued drops: the pass is refused with the
 * drop saved and the removal not.
 */
function failThinkingStrip(): () => void {
    const add = persistedMeta.addMergedReasoningStrippedIds;
    const spy = spyOn(persistedMeta, "addMergedReasoningStrippedIds").mockImplementation(
        (db, sessionId, ids) =>
            [...ids].some((id) => String(id).startsWith(THINKING_BINDING_RECOVERY_FROZEN_PREFIX))
                ? false
                : add(db, sessionId, ids),
    );
    return () => spy.mockRestore();
}

const visibleOnly = (messages: Message[]) =>
    JSON.stringify(
        messages.map((message) => {
            const v = view(message);
            return { role: v.role, parts: v.parts.filter((part) => !part.startsWith("THINK:")) };
        }),
    );

/**
 * The first served request whose provider-visible bytes differ from the
 * request served before the event must report the rewrite, and the request
 * after it must be a plain cache hit: the same bytes, no rewrite reported.
 *
 * A refused pass the wrapper answers with its recovery replay reports nothing
 * and records nothing as served, so the pass after it still owes the release:
 * it serves the same bytes and may report the rewrite, and the cache hit is
 * the request after that.
 */
function rewriteThenCacheHit(warm: Message[], served: Served[]): string[] {
    const problems: string[] = [];
    let index = served.findIndex((request) => visibleOnly(request.messages) !== visibleOnly(warm));
    if (index < 0) return problems;
    let changed = served[index] as Served;
    if (changed.bust === undefined) {
        const owedPass = served[index + 1];
        if (owedPass && JSON.stringify(owedPass.messages) !== JSON.stringify(changed.messages))
            problems.push(`${owedPass.label}: not the same bytes as the replay before it`);
        index += 1;
        changed = owedPass ?? changed;
    } else if (changed.bust !== true)
        problems.push(`${changed.label}: changed bytes without reporting a rewrite`);
    const next = served[index + 1];
    if (next) {
        if (JSON.stringify(next.messages) !== JSON.stringify(changed.messages))
            problems.push(`${next.label}: not the same bytes as ${changed.label}`);
        if (next.bust !== false)
            problems.push(`${next.label}: reported a rewrite after the rewrite`);
    }
    return problems;
}

type OcMode = "control" | "restart" | "late-replay" | "late-refusal" | "strip-refused";

async function ocScenario(
    host: (typeof HOSTS)[number],
    mode: OcMode,
    flush: boolean,
): Promise<{
    problems: string[];
    owedAfterExecuting: boolean;
    servedBefore: number;
    servedAfter: number;
}> {
    const sessionId = `unserved-oc-${host}-${mode}-${flush ? "flush" : "force"}`;
    const s: Session = session(host, sessionId);
    s.user("PLAIN DROP SOURCE long task");
    await s.pass();
    for (let n = 1; n <= 2; n++) {
        s.step(n, 200);
        await s.pass();
    }
    s.reply("done");
    s.user("next task");
    const warm = await s.pass();
    s.queueDrop("u1");
    if (flush) s.flush();
    else s.setUsage(90);
    const servedBefore = readUnservedRewrite(s.db, sessionId).servedEpoch;
    if (mode === "restart") s.restart();
    let restore: (() => void) | undefined;
    if (mode === "late-refusal") s.forgetLastGood();
    if (mode === "late-replay" || mode === "late-refusal") restore = failLate();
    if (mode === "strip-refused") restore = failThinkingStrip();
    const served: Served[] = [];
    try {
        const executing = await s.pass();
        if (executing.messages)
            served.push({ label: "executing", messages: executing.messages, bust: executing.bust });
    } finally {
        restore?.();
    }
    const owedAfterExecuting = readUnservedRewrite(s.db, sessionId).owed;
    const servedAfter = readUnservedRewrite(s.db, sessionId).servedEpoch;
    if (!flush) s.setUsage(30);
    for (let i = 1; i <= 2; i++) {
        const next = await s.pass();
        if (next.messages)
            served.push({ label: `next ${i}`, messages: next.messages, bust: next.bust });
        else s.problems.push(`next ${i}: refused`);
    }
    const problems = [...s.problems, ...rewriteThenCacheHit(warm.messages ?? [], served)];
    // After a recovery replay the replay holds the change back until a pass
    // that may rewrite releases it; until then the debt waits, unacted on.
    if (mode !== "late-replay" && readUnservedRewrite(s.db, sessionId).owed)
        problems.push("a release is still owed at the end");
    resetLkgSlotsForTest();
    closeDatabase();
    return { problems, owedAfterExecuting, servedBefore, servedAfter };
}

describe("a saved change no served request carried (OpenCode 1 and 2)", () => {
    for (const host of HOSTS)
        for (const flush of [true, false])
            for (const mode of [
                "control",
                "restart",
                "late-replay",
                "late-refusal",
                "strip-refused",
            ] as OcMode[])
                it(`${host} ${flush ? "flushed" : "queued (force band)"} drop, ${mode}: no kept thinking behind the change; the rewrite is reported once`, async () => {
                    const result = await ocScenario(host, mode, flush);
                    expect(result.problems).toEqual([]);
                    if (
                        mode === "late-replay" ||
                        mode === "late-refusal" ||
                        mode === "strip-refused"
                    ) {
                        // A refused pass leaves the debt; neither a refusal nor a
                        // replay of the last good request records anything as served.
                        expect(result.owedAfterExecuting).toBe(true);
                        expect(result.servedAfter).toBe(result.servedBefore);
                    }
                }, 30_000);
});

describe("an owed release on OpenCode beyond the plain case", () => {
    for (const host of HOSTS)
        for (const refusedFirst of [false, true])
            it(`${host}: a flush under a signed-thinking hold, ${refusedFirst ? "the flush pass refused, " : ""}then a restart before any served request: the saved-change record makes the next pass the rebuild`, async () => {
                const sessionId = `unserved-oc-${host}-held-${refusedFirst}`;
                const s: Session = session(host, sessionId);
                s.user("PLAIN DROP SOURCE long task");
                await s.pass();
                // Heavy reasoning on an open tool loop: the next passes hold the
                // bytes in front of that signed thinking unchanged.
                for (let n = 1; n <= 2; n++) {
                    s.step(n, 30_000);
                    await s.pass();
                }
                s.queueDrop("u1");
                s.flush();
                if (refusedFirst) {
                    // The flush pass is not held; it is refused at its last
                    // site, so nothing it decided reaches the provider.
                    s.forgetLastGood();
                    const restore = failLate();
                    try {
                        expect((await s.pass()).messages).toBeNull();
                    } finally {
                        restore();
                    }
                }
                expect(readUnservedRewrite(s.db, sessionId).owed).toBe(true);
                s.restart();
                const first = await s.pass();
                const second = await s.pass();
                expect(first.messages).not.toBeNull();
                expect(signedSignatures(first.messages ?? [])).toEqual([]);
                expect(JSON.stringify(first.messages)).toContain("[dropped §");
                expect(first.bust).toBe(true);
                expect(second.bust).toBe(false);
                expect(JSON.stringify(second.messages)).toBe(JSON.stringify(first.messages));
                expect(s.problems).toEqual([]);
                expect(readUnservedRewrite(s.db, sessionId).owed).toBe(false);
                resetLkgSlotsForTest();
                closeDatabase();
            }, 30_000);
});

describe("a debt raised on one model and paid on another (OpenCode 1 and 2)", () => {
    const NOT_BOUND = { providerID: "anthropic", modelID: "claude-sonnet-4-5" };
    for (const host of HOSTS)
        for (const [from, to, acts] of [
            [NOT_BOUND, MODEL, true],
            [MODEL, NOT_BOUND, false],
        ] as const)
            it(`${host}: flush and restart on ${from.modelID}, then a turn on ${to.modelID}: the first pass rebuilds and clears the debt`, async () => {
                const sessionId = `unserved-oc-${host}-switch-${from.modelID}`;
                const s: Session = session(host, sessionId, { model: from });
                s.user("PLAIN DROP SOURCE long task");
                await s.pass();
                for (let n = 1; n <= 2; n++) {
                    s.step(n, 200);
                    await s.pass();
                }
                s.reply("done");
                s.user("next task");
                await s.pass();
                s.queueDrop("u1");
                s.flush();
                s.restart();
                expect(readUnservedRewrite(s.db, sessionId).owed).toBe(true);
                s.setModel(to);
                s.user("continue on the other model");
                const first = await s.pass();
                // The owed release is asked of the model this request goes to.
                expect(s.logs.some((line) => line.startsWith("saved change not yet served"))).toBe(
                    acts,
                );
                const second = await s.pass();
                expect(first.messages).not.toBeNull();
                expect(first.bust).toBe(true);
                expect(second.bust).toBe(false);
                expect(JSON.stringify(second.messages)).toBe(JSON.stringify(first.messages));
                // Thinking kept for a model whose signed thinking is not bound to
                // the bytes in front of it is no risk, and the model-change fold
                // keeps it as it did before this change; the signed-thinking
                // binding check applies only to a prefix-bound model.
                if (acts) expect(s.problems).toEqual([]);
                expect(readUnservedRewrite(s.db, sessionId).owed).toBe(false);
                resetLkgSlotsForTest();
                closeDatabase();
            }, 30_000);
});

// A /ctx-flush that dropped something has already changed bytes in front of
// the kept signed thinking: the flushed rows are saved as dropped when the
// command runs, and every pass renders them. The pass that carries the flush
// is therefore not held: it removes the kept signed thinking, reports the
// rewrite, and the request after it is a plain cache hit.
describe("a /ctx-flush under a signed-thinking hold (OpenCode 1 and 2)", () => {
    type Kind = "text" | "tool" | "both";
    /** Heavy reasoning on an open tool loop: the passes after it are held. */
    async function heldSession(host: (typeof HOSTS)[number], name: string) {
        const sessionId = `flush-hold-oc-${host}-${name}`;
        const s: Session = session(host, sessionId);
        s.user("PLAIN DROP SOURCE long task");
        await s.pass();
        let holdLogged = false;
        let held: Awaited<ReturnType<Session["pass"]>> | undefined;
        for (let n = 1; n <= 2; n++) {
            s.step(n, 30_000);
            held = await s.pass();
            holdLogged ||= s.logs.some((line) => line.includes("signed thinking hold: held=true"));
        }
        expect(holdLogged).toBe(true);
        expect(signedSignatures(held?.messages ?? [])).toEqual(["sig-1", "sig-2"]);
        return { s, sessionId, held: held?.messages ?? [] };
    }
    const queue = (s: Session, kind: Kind): number[] => [
        ...(kind === "tool" ? [] : [s.queueDrop("u1")]),
        ...(kind === "text" ? [] : [s.queueToolDrop("call-1")]),
    ];
    const expectRebuilt = (
        s: Session,
        first: { messages: Message[] | null; bust?: boolean },
        second: { messages: Message[] | null; bust?: boolean },
        tags: number[],
    ) => {
        // The binding oracle first: it names what changed in front of which
        // signed block.
        expect(s.problems).toEqual([]);
        expect(first.messages).not.toBeNull();
        expect(signedSignatures(first.messages ?? [])).toEqual([]);
        const rows = getTagsBySession(s.db, s.sessionId);
        for (const tag of tags) {
            const placeholder = `[dropped §${tag}§]`;
            const row = rows.find((candidate) => candidate.tagNumber === tag);
            expect(row?.status).toBe("dropped");
            if (row?.type === "tool") {
                // A dropped tool output is sent as its placeholder or not at all.
                const part = (first.messages ?? [])
                    .flatMap((message) => message.parts)
                    .find(
                        (candidate) => candidate.type === "tool" && candidate.callID === "call-1",
                    );
                if (part) expect((part.state as { output?: unknown }).output).toBe(placeholder);
            } else expect(JSON.stringify(first.messages)).toContain(placeholder);
        }
        expect(first.bust).toBe(true);
        expect(second.bust).toBe(false);
        expect(JSON.stringify(second.messages)).toBe(JSON.stringify(first.messages));
    };
    const finish = () => {
        resetLkgSlotsForTest();
        closeDatabase();
    };

    for (const host of HOSTS) {
        for (const kind of ["text", "tool", "both"] as Kind[])
            it(`${host}, ${kind} drop: the flush pass rebuilds, removes the signed thinking and reports the rewrite; the next pass is a cache hit`, async () => {
                const { s, sessionId } = await heldSession(host, kind);
                const tags = queue(s, kind);
                s.flush();
                const first = await s.pass();
                const second = await s.pass();
                expectRebuilt(s, first, second, tags);
                expect(readUnservedRewrite(s.db, sessionId).owed).toBe(false);
                finish();
            }, 30_000);

        it(`${host}: a flush that dropped nothing keeps the hold`, async () => {
            const { s, held } = await heldSession(host, "empty");
            s.flush();
            const after = await s.pass();
            expect(signedSignatures(after.messages ?? [])).toEqual(["sig-1", "sig-2"]);
            expect(after.bust).toBe(false);
            expect(JSON.stringify(after.messages)).toBe(JSON.stringify(held));
            expect(s.problems).toEqual([]);
            finish();
        }, 30_000);

        it(`${host}: with a saved-change record that cannot be read, the flush pass still rebuilds`, async () => {
            const { s } = await heldSession(host, "unreadable");
            // The owed rebuild neither consults nor writes such a document, so
            // only the flush itself can lift the hold here.
            expect(
                updateReplayDocument(s.db, s.sessionId, (doc) => {
                    doc.version = 2;
                    doc.rewriteEpoch = "not a number";
                    return true;
                }),
            ).toBe(true);
            const tags = queue(s, "both");
            s.flush();
            const first = await s.pass();
            const second = await s.pass();
            expectRebuilt(s, first, second, tags);
            finish();
        }, 30_000);

        it(`${host}: a flush that dropped nothing does not hold back an older saved change`, async () => {
            const { s, sessionId } = await heldSession(host, "empty-debt");
            // An earlier rebuilding pass saved a change and was refused.
            raiseRewriteEpoch(s.db, sessionId);
            s.flush();
            const first = await s.pass();
            const second = await s.pass();
            expect(first.messages).not.toBeNull();
            expect(signedSignatures(first.messages ?? [])).toEqual([]);
            expect(first.bust).toBe(true);
            expect(second.bust).toBe(false);
            expect(JSON.stringify(second.messages)).toBe(JSON.stringify(first.messages));
            expect(readUnservedRewrite(s.db, sessionId).owed).toBe(false);
            finish();
        }, 30_000);

        for (const refusal of ["late-refusal", "strip-refused"] as const)
            it(`${host}: the flush pass is refused (${refusal}); the next pass rebuilds and the one after is a cache hit`, async () => {
                const { s, sessionId } = await heldSession(host, refusal);
                const tags = queue(s, "both");
                s.flush();
                s.forgetLastGood();
                const restore = refusal === "late-refusal" ? failLate() : failThinkingStrip();
                let refused: Awaited<ReturnType<Session["pass"]>>;
                try {
                    refused = await s.pass();
                } finally {
                    restore();
                }
                expect(refused.messages).toBeNull();
                const first = await s.pass();
                const second = await s.pass();
                expectRebuilt(s, first, second, tags);
                expect(readUnservedRewrite(s.db, sessionId).owed).toBe(false);
                finish();
            }, 30_000);
    }
});

// One raise per pass, at the decision that the pass may change bytes an
// earlier request served, never taken back; a changed history head raises in
// its own write. Every case: a pass saves a change and is refused, and the
// next request carries no signed thinking behind the changed bytes, reports
// the rewrite once, and the request after it is a plain cache hit.
describe("rule S: saves that need no list of lanes (OpenCode 1 and 2)", () => {
    const assistantRow = (id: string, parts: Part[]): Message => ({
        info: {
            id,
            role: "assistant",
            time: { created: 500 },
            finish: "stop",
            ...MODEL,
            tokens: { input: 0, output: 20, reasoning: 0 },
        },
        parts,
    });
    /** A refused pass, then one declared rebuild, then a cache hit; nothing owed at the end. */
    async function refusedThenRebuild(s: Session, restore: () => void) {
        let refused: Awaited<ReturnType<Session["pass"]>>;
        try {
            refused = await s.pass();
        } finally {
            restore();
        }
        expect(refused.messages).toBeNull();
        await rebuildAfterRefusal(s);
    }
    async function rebuildAfterRefusal(s: Session) {
        expect(readUnservedRewrite(s.db, s.sessionId).owed).toBe(true);
        const next = await s.pass();
        const following = await s.pass();
        expect(s.problems).toEqual([]);
        expect(next.messages).not.toBeNull();
        expect(signedSignatures(next.messages ?? [])).toEqual([]);
        expect(next.bust).toBe(true);
        expect(following.bust).toBe(false);
        expect(JSON.stringify(following.messages)).toBe(JSON.stringify(next.messages));
        expect(readUnservedRewrite(s.db, s.sessionId).owed).toBe(false);
        resetLkgSlotsForTest();
        closeDatabase();
    }

    for (const host of HOSTS) {
        // The late strips save after every drain and cleanup lane; a pass
        // refused at the thinking-strip save used to leave no debt for them.
        for (const lane of ["image", "placeholder", "stale-reduce", "stand-in"] as const)
            it(lane === "stand-in"
                ? `${host}: a stand-in lane that saves under the permission is covered without touching the counters`
                : `${host}: a late ${lane} strip saved by a refused pass is not replayed in front of kept thinking`, async () => {
                const s: Session = session(host, `rule-s-${host}-${lane}`);
                s.user("seed");
                await s.pass();
                if (lane === "placeholder")
                    s.raw(
                        assistantRow("late-placeholder", [
                            { type: "text", text: "[dropped §99§]" },
                        ]),
                    );
                else if (lane === "image" || lane === "stand-in")
                    s.raw({
                        info: { id: "late-image", role: "user", time: { created: 502 } },
                        parts: [
                            { type: "text", text: "old image" },
                            {
                                type: "file",
                                mime: "image/png",
                                url: `data:image/png;base64,${"a".repeat(240)}`,
                            },
                        ],
                    });
                else
                    for (let i = 0; i < 6; i++)
                        s.raw(
                            assistantRow(`late-reduce-${i}`, [
                                {
                                    type: "tool",
                                    callID: `late-reduce-call-${i}`,
                                    tool: "ctx_reduce",
                                    state: { status: "completed", input: {}, output: "ok" },
                                },
                            ]),
                        );
                // Push the candidate out of every protection window.
                for (let i = 0; i < 30; i++) {
                    s.raw({
                        info: { id: `pad-u-${i}`, role: "user", time: { created: 600 + i } },
                        parts: [{ type: "text", text: `padding ${i} ${BULK}` }],
                    });
                    s.raw(assistantRow(`pad-a-${i}`, [{ type: "text", text: `ack ${i}` }]));
                }
                s.user("before the signed reply");
                await s.pass();
                s.step(99, 200);
                s.user("latest question");
                await s.pass();
                if (lane === "image" || lane === "stand-in") {
                    const watermark =
                        Math.max(
                            ...getTagsBySession(s.db, s.sessionId).map((tag) => tag.tagNumber),
                        ) + 1;
                    insertTag(s.db, s.sessionId, "late-off-branch-image", "tool", 10, watermark);
                    updateTagStatus(s.db, s.sessionId, watermark, "dropped");
                }
                // The stand-in lane: wherever a lane saves under the permission
                // (here beside the image strip's own save), a plain store write
                // of a change that later requests render, with no counter call.
                let standInSaved = false;
                const seedTag = getTagsBySession(s.db, s.sessionId).find(
                    (row) => row.type === "message" && row.messageId.startsWith("u1:"),
                );
                const add = persistedMeta.addProcessedImageStrippedIds;
                const standIn =
                    lane === "stand-in"
                        ? spyOn(persistedMeta, "addProcessedImageStrippedIds").mockImplementation(
                              (db, sessionId, ids, markers) => {
                                  if (seedTag && !standInSaved) {
                                      updateTagStatus(db, sessionId, seedTag.tagNumber, "dropped");
                                      standInSaved = true;
                                  }
                                  return add(db, sessionId, ids, markers);
                              },
                          )
                        : undefined;
                // An empty flush gives the pass rebuild permission and nothing to drain.
                s.flush();
                s.forgetLastGood();
                const strip = failThinkingStrip();
                await refusedThenRebuild(s, () => {
                    strip();
                    standIn?.mockRestore();
                });
                if (lane === "stand-in") expect(standInSaved).toBe(true);
            }, 30_000);

        // A new history head saved by a pass that is then refused, with no last
        // good request to fall back on.
        for (const lane of ["m0-fold", "m1-refresh-and-cut"] as const)
            it(`${host}: a ${lane} saved by a refused pass is not replayed in front of kept thinking`, async () => {
                const s: Session = session(host, `rule-s-${host}-${lane}`, { memory: true });
                s.user("an early question that history will cover");
                await s.pass();
                s.reply("an early answer");
                s.user("start the task");
                await s.pass();
                s.step(1, 200);
                s.user("latest question");
                await s.pass();
                if (lane === "m0-fold") s.editMemory("Always use Bun for scripts");
                else {
                    appendCompartments(s.db, s.sessionId, [
                        {
                            sequence: 0,
                            startMessage: 0,
                            endMessage: 1,
                            startMessageId: "u1",
                            endMessageId: "u1",
                            title: "early question",
                            content: "",
                            p1: "the early question and its answer",
                            p2: "dense",
                            p3: "brief",
                            p4: "anchor",
                            importance: 50,
                        },
                    ] as never);
                    s.setUsage(70);
                }
                s.forgetLastGood();
                await refusedThenRebuild(s, failThinkingStrip());
            }, 30_000);

        // The same head written by a pass refused right after the head write,
        // before it reaches its rebuild permission: only the head's own raise
        // records the change.
        for (const lane of ["m0-fold", "m1-refresh-and-cut"] as const)
            it(`${host}: a ${lane} saved by a pass refused before its permission is not replayed in front of kept thinking`, async () => {
                const s: Session = session(host, `rule-s-${host}-${lane}-at-head`, {
                    memory: true,
                });
                s.user("an early question that history will cover");
                await s.pass();
                s.reply("an early answer");
                s.user("start the task");
                await s.pass();
                s.step(1, 200);
                s.user("latest question");
                await s.pass();
                if (lane === "m0-fold") s.editMemory("Always use Bun for scripts");
                else {
                    appendCompartments(s.db, s.sessionId, [
                        {
                            sequence: 0,
                            startMessage: 0,
                            endMessage: 1,
                            startMessageId: "u1",
                            endMessageId: "u1",
                            title: "early question",
                            content: "",
                            p1: "the early question and its answer",
                            p2: "dense",
                            p3: "brief",
                            p4: "anchor",
                            importance: 50,
                        },
                    ] as never);
                    s.setUsage(70);
                }
                s.forgetLastGood();
                let refusedAtHead = false;
                const atHead = spyOn(
                    unservedRewriteStore,
                    "peekHeadWriteRaise",
                ).mockImplementationOnce(() => {
                    refusedAtHead = true;
                    throw new Error("refused after the head write, before the permission");
                });
                await refusedThenRebuild(s, () => atHead.mockRestore());
                expect(refusedAtHead).toBe(true);
            }, 30_000);

        // A permitted pass that saved nothing and is refused still leaves its
        // raise (there is no take-back): the next pass removes kept thinking
        // once without need. Never a wrong request.
        it(`${host}: a permitted pass that saves nothing and is refused costs one needless rebuild, never a wrong request`, async () => {
            const s: Session = session(host, `rule-s-${host}-no-save`);
            s.user("nothing queued");
            await s.pass();
            for (let n = 1; n <= 2; n++) {
                s.step(n, 200);
                await s.pass();
            }
            s.reply("done");
            s.user("next task");
            await s.pass();
            // An empty flush gives the pass rebuild permission and nothing to save.
            s.flush();
            s.forgetLastGood();
            await refusedThenRebuild(s, failLate());
        }, 30_000);
    }
});

describe("rule S: heads written outside a pass, the upgrade case, and writes on passes that do not rebuild (OpenCode)", () => {
    const counterDoc = (s: Session) => readUnservedRewrite(s.db, s.sessionId);

    for (const restart of [true, false])
        it(`opencode2: /compact commits a new head${restart ? ", then a restart" : ""}: the next request is one declared rebuild`, async () => {
            const s: Session = session("opencode2", `rule-s-hook-${restart}`);
            s.user("PLAIN DROP SOURCE");
            await s.pass();
            s.step(1, 200);
            s.user("latest question");
            await s.pass();
            // As the compaction hook does: stage a head, then commit it once
            // the host admits the compaction.
            const staged = stageManualBaseline(s.db, s.sessionId, () => {
                s.db
                    .prepare("UPDATE session_meta SET cached_m1_bytes = ? WHERE session_id = ?")
                    .run(
                        Buffer.from(
                            "<session-history-since>compacted by the host</session-history-since>",
                        ),
                        s.sessionId,
                    );
                return "summary";
            });
            // The staged render was put back and raised nothing.
            expect(counterDoc(s).owed).toBe(false);
            staged.commit();
            expect(counterDoc(s).owed).toBe(true);
            expect(s.cachedM1()).toContain("compacted by the host");
            if (restart) s.restart();
            else {
                noteHostCheckpointCommit(s.sessionId, staged.headCommit());
                requestPendingMaterialization(s.pending, s.sessionId, "host_compaction");
            }
            const next = await s.pass();
            const following = await s.pass();
            expect(s.problems).toEqual([]);
            expect(signedSignatures(next.messages ?? [])).toEqual([]);
            expect(next.bust).toBe(true);
            expect(following.bust).toBe(false);
            expect(JSON.stringify(following.messages)).toBe(JSON.stringify(next.messages));
            expect(counterDoc(s).owed).toBe(false);
            resetLkgSlotsForTest();
            closeDatabase();
        }, 30_000);

    for (const host of HOSTS) {
        it(`${host}: a session stored before the counters existed is not owed on its first pass after the update`, async () => {
            const s: Session = session(host, `rule-s-upgrade-${host}`);
            s.user("an existing session");
            await s.pass();
            s.step(1, 200);
            s.user("latest question");
            const served = await s.pass();
            // The document as an older version left it: no counters at all.
            updateReplayDocument(s.db, s.sessionId, (doc) => {
                delete doc.rewriteEpoch;
                delete doc.servedEpoch;
                return true;
            });
            s.restart();
            expect(counterDoc(s)).toMatchObject({ owed: false, readable: true });
            const first = await s.pass();
            expect(first.bust).toBe(false);
            expect(JSON.stringify(first.messages)).toBe(JSON.stringify(served.messages));
            expect(signedSignatures(first.messages ?? [])).toEqual(["sig-1"]);
            expect(s.problems).toEqual([]);
            resetLkgSlotsForTest();
            closeDatabase();
        }, 30_000);

        it(`${host}: the newest-only writes of a defer pass (trailing blank, note nudge) raise nothing`, async () => {
            const s: Session = session(host, `rule-s-newest-${host}`);
            s.user("first question");
            await s.pass();
            s.step(1, 200);
            s.user("second question");
            await s.pass();
            const before = counterDoc(s);
            // The newest assistant ends in a blank text part: a defer pass
            // decides its trailing blank.
            s.raw({
                info: {
                    id: "blank-tail",
                    role: "assistant",
                    time: { created: 900 },
                    finish: "stop",
                    ...MODEL,
                    tokens: { input: 0, output: 20, reasoning: 0 },
                },
                parts: [
                    { type: "text", text: "an answer" },
                    { type: "text", text: "" },
                ],
            });
            const blankDecisions = () => {
                const row = s.db
                    .prepare(
                        "SELECT trailing_blank_decisions AS raw FROM session_meta WHERE session_id = ?",
                    )
                    .get(s.sessionId) as { raw: string | null };
                return JSON.stringify([
                    ...readAllTrailingBlankDecisions(s.db, s.sessionId, row.raw),
                ]);
            };
            const decisionsBefore = blankDecisions();
            const blank = await s.pass();
            expect(blank.bust).toBe(false);
            expect(blankDecisions()).not.toBe(decisionsBefore);
            // A note nudge is delivered on the first serve of a new user message.
            addNote(s.db, "session", { sessionId: s.sessionId, content: "remember the release" });
            onNoteTrigger(s.db, s.sessionId, "todos_complete" as never);
            s.user("third question");
            const nudged = await s.pass();
            expect(JSON.stringify(nudged.messages)).toContain("deferred_notes");
            expect(counterDoc(s)).toEqual(before);
            resetLkgSlotsForTest();
            closeDatabase();
        }, 30_000);
    }
});

// ---------------------------------------------------------------------------
// Generated sequences (OpenCode 1 and 2), from an independent check. The
// harness above records, for every signed step, the request served last before
// the provider produced it, and flags any later served request that shows
// different bytes in front of it. The generator only decides what happens; it
// never states expected bytes. The seeds below once sent such a request.
// ---------------------------------------------------------------------------
const GEN_UNBOUND = { providerID: "anthropic", modelID: "claude-sonnet-4-5" };
/** What the host's usage event stores when a reply finishes (the model that answered). */
function observedModel(s: Session, model: { providerID: string; modelID: string }) {
    updateSessionMeta(s.db, s.sessionId, {
        lastInputTokens: 1000,
        lastObservedModelKey: resolveModelKey(model.providerID, model.modelID),
    });
}
function genRng(seed: number) {
    let s = (seed * 2654435761) >>> 0 || 1;
    return () => {
        s ^= s << 13;
        s >>>= 0;
        s ^= s >>> 17;
        s ^= s << 5;
        s >>>= 0;
        return s / 4294967296;
    };
}
type GenRefusal = "none" | "late" | "late-nolkg" | "strip" | "head" | "raise-throws" | "cas-lost";
const GEN_REFUSALS: GenRefusal[] = [
    "late",
    "late-nolkg",
    "strip",
    "head",
    "raise-throws",
    "cas-lost",
];
const GEN_SKIP = new Set<string>();

function genArm(s: Session, refusal: GenRefusal): () => void {
    if (refusal === "late") return failLate();
    if (refusal === "late-nolkg") {
        s.forgetLastGood();
        return failLate();
    }
    if (refusal === "strip") return failThinkingStrip();
    if (refusal === "head") {
        const spy = spyOn(unservedRewriteStore, "peekHeadWriteRaise").mockImplementationOnce(() => {
            throw new Error("generated refusal after the head write, before the permission");
        });
        return () => spy.mockRestore();
    }
    if (refusal === "raise-throws") {
        const spy = spyOn(unservedRewriteStore, "raiseRewriteEpoch").mockImplementationOnce(() => {
            throw new Error("SQLITE_BUSY: generated busy store at the raise");
        });
        return () => spy.mockRestore();
    }
    if (refusal === "cas-lost") {
        const spy = spyOn(unservedRewriteStore, "raiseRewriteEpoch").mockImplementationOnce(
            () => null,
        );
        return () => spy.mockRestore();
    }
    return () => {};
}

interface GenResult {
    host: string;
    seed: number;
    requests: number;
    refused: number;
    replayed: number;
    owedRebuilds: number;
    maxOwedRun: number;
    maxServedOwedRun: number;
    violations: string[];
    trace: string[];
}

async function genSequence(
    host: "opencode1" | "opencode2",
    seed: number,
    steps: number,
): Promise<GenResult> {
    const r = genRng(seed);
    const pick = <T>(xs: readonly T[]): T => xs[Math.floor(r() * xs.length)]!;
    const s: Session = session(host, `gen-${host}-${seed}`, { memory: true });
    const trace: string[] = [];
    const unboundSigs = new Set<string>();
    const passBound = new Map<number, boolean>();
    let bound = true;
    let sig = 0;
    let requests = 0;
    let refused = 0;
    let replayed = 0;
    let owedRebuilds = 0;
    let owedRun = 0;
    let maxOwedRun = 0;
    let servedOwedRun = 0;
    let maxServedOwedRun = 0;
    const servedOwedRepeats: string[] = [];
    const userIds: string[] = [];
    const callIds: string[] = [];
    const addUser = (text: string) => {
        s.user(text);
        userIds.push(`u${userIds.length}`);
    };
    try {
        addUser(`seed question ${seed}: please look at the repository and report`);
        for (let i = 0; i < steps; i++) {
            const events = r() < 0.45 ? 0 : r() < 0.7 ? 1 : 2;
            for (let e = 0; e < events; e++) {
                const ev = pick([
                    "drop",
                    "drop",
                    "tooldrop",
                    "flush",
                    "flush",
                    "restart",
                    "restart",
                    "memory",
                    "usage",
                    "usage",
                    "usage",
                    "forget",
                    "clearhead",
                    "model",
                    "compact",
                    "note",
                ] as const);
                if (GEN_SKIP.has(ev)) continue;
                try {
                    if (ev === "drop") {
                        const tags = getTagsBySession(s.db, s.sessionId).filter(
                            (t) => t.type === "message" && t.status === "active",
                        );
                        if (tags.length) {
                            const t = pick(tags);
                            queuePendingOp(s.db, s.sessionId, t.tagNumber, "drop");
                            trace.push(`${i}:drop#${t.tagNumber}`);
                        }
                    } else if (ev === "tooldrop") {
                        const tags = getTagsBySession(s.db, s.sessionId).filter(
                            (t) => t.type === "tool" && t.status === "active",
                        );
                        if (tags.length) {
                            const t = pick(tags);
                            queuePendingOp(s.db, s.sessionId, t.tagNumber, "drop");
                            trace.push(`${i}:tooldrop#${t.tagNumber}`);
                        }
                    } else if (ev === "flush") {
                        trace.push(`${i}:flush(${s.flush().slice(0, 20)})`);
                    } else if (ev === "restart") {
                        s.restart();
                        trace.push(`${i}:restart`);
                    } else if (ev === "memory") {
                        s.editMemory(`generated directive ${seed}-${i}`);
                        trace.push(`${i}:memory`);
                    } else if (ev === "usage") {
                        const u = pick([30, 30, 30, 70, 82, 90, 92] as const);
                        s.setUsage(u);
                        trace.push(`${i}:usage${u}`);
                    } else if (ev === "forget") {
                        s.forgetLastGood();
                        trace.push(`${i}:forgetLkg`);
                    } else if (ev === "clearhead") {
                        s.clearHead();
                        trace.push(`${i}:clearHead`);
                    } else if (ev === "model") {
                        bound = !bound;
                        s.setModel(bound ? MODEL : GEN_UNBOUND);
                        trace.push(`${i}:model=${bound ? "bound" : "unbound"}`);
                    } else if (ev === "compact" && host === "opencode2") {
                        const staged = stageManualBaseline(s.db, s.sessionId, () => {
                            s.db
                                .prepare(
                                    "UPDATE session_meta SET cached_m1_bytes = ? WHERE session_id = ?",
                                )
                                .run(
                                    Buffer.from(
                                        `<session-history-since>compacted by the host ${i}</session-history-since>`,
                                    ),
                                    s.sessionId,
                                );
                            return "summary";
                        });
                        staged.commit();
                        noteHostCheckpointCommit(s.sessionId, staged.headCommit());
                        requestPendingMaterialization(s.pending, s.sessionId, "host_compaction");
                        trace.push(`${i}:compact`);
                    } else if (ev === "note") {
                        addNote(s.db, "session", {
                            sessionId: s.sessionId,
                            content: `generated note ${i}`,
                        });
                        onNoteTrigger(s.db, s.sessionId, "todos_complete" as never);
                        trace.push(`${i}:note`);
                    }
                } catch (error) {
                    trace.push(
                        `${i}:${ev}-threw(${String((error as Error).message).slice(0, 40)})`,
                    );
                }
            }
            const refusal: GenRefusal = r() < 0.3 ? pick(GEN_REFUSALS) : "none";
            const restore = genArm(s, refusal);
            passBound.set(s.passNumber + 1, bound);
            let result: Awaited<ReturnType<Session["pass"]>>;
            try {
                result = await s.pass();
            } finally {
                restore();
            }
            const owedLine = s.logs.some((l) => /saved change not yet served: rebuilding/.test(l));
            if (result.messages && owedLine && !s.logs.some((l) => /lkg_replay_served/.test(l))) {
                servedOwedRun++;
                maxServedOwedRun = Math.max(maxServedOwedRun, servedOwedRun);
                if (servedOwedRun > 1) servedOwedRepeats.push(`${seed}@${i}`);
            } else if (result.messages) servedOwedRun = 0;
            if (owedLine) {
                owedRebuilds++;
                owedRun++;
                maxOwedRun = Math.max(maxOwedRun, owedRun);
            } else if (result.messages) owedRun = 0;
            const replay = s.logs.some((l) => /lkg_replay_served/.test(l));
            if (!result.messages) refused++;
            else if (replay) replayed++;
            trace.push(
                `${i}:pass${s.passNumber}[${refusal}] ${result.messages ? (replay ? "replay" : `served bust=${result.bust}`) : "REFUSED"}${owedLine ? " owed" : ""} sigs=${result.messages ? signedSignatures(result.messages).join(",") : "-"}`,
            );
            if (!result.messages) continue;
            requests++;
            const o = r();
            if (o < 0.45) {
                sig++;
                if (!bound) unboundSigs.add(`sig-${sig}`);
                s.step(sig, pick([200, 4000, 20000] as const));
                // The host records the model that answered with the reply's usage.
                observedModel(s, bound ? MODEL : GEN_UNBOUND);
                callIds.push(`call-${sig}`);
                trace.push(`${i}:step sig-${sig}`);
            } else if (o < 0.75) {
                s.reply(`answer ${i}`);
                // The host records the model that answered with the reply's usage.
                observedModel(s, bound ? MODEL : GEN_UNBOUND);
                addUser(`follow-up ${i}: continue with the next part of the task`);
                trace.push(`${i}:reply+user`);
            }
        }
    } finally {
        resetLkgSlotsForTest();
        closeDatabase();
        for (const dir of tempDirs) cleanupTestTempDir(dir);
        tempDirs.length = 0;
    }
    const violations = s.problems.filter((p) => {
        const m = /^pass (\d+): (sig-\d+):/.exec(p);
        if (!m) return true;
        if (unboundSigs.has(m[2]!)) return false;
        return passBound.get(Number(m[1])) !== false;
    });
    if (servedOwedRepeats.length)
        console.log(`GENOWEDREPEAT ${JSON.stringify({ host, seed, servedOwedRepeats, trace })}`);
    return {
        host,
        seed,
        requests,
        refused,
        replayed,
        owedRebuilds,
        maxOwedRun,
        maxServedOwedRun,
        violations,
        trace,
    };
}

describe("generated sequences that once sent kept thinking behind a changed head (OpenCode)", () => {
    // OpenCode 1 seed 173: thinking born on a prefix-bound model, a switch to a
    // model that is not, a head change served there, and the switch back.
    for (const [host, seed] of [["opencode1", 173]] as const)
        it(`${host} seed ${seed}: no served request shows changed bytes in front of kept thinking`, async () => {
            const result = await genSequence(host, seed, 30);
            expect(result.requests).toBeGreaterThan(0);
            expect(result.violations, result.trace.join("\n")).toEqual([]);
        }, 60_000);
});

// Lets every compare-and-swap of a replay-document write lose for the
// duration of `run`, as other writers of the document winning every race would.
function withLostReplayCas<T>(db: Session["db"], run: () => T, kind: "lost" | "busy" = "lost"): T {
    const prepare = db.prepare.bind(db);
    db.prepare = ((sql: string) => {
        const statement = prepare(sql);
        if (
            !/SET trailing_blank_decisions = \? WHERE session_id = \? AND trailing_blank_decisions IS \?/.test(
                sql,
            )
        )
            return statement;
        return new Proxy(statement, {
            get: (target, key) =>
                key === "run"
                    ? () => {
                          // A store another process holds too long, as SQLite reports it.
                          if (kind === "busy")
                              throw Object.assign(new Error("database is locked"), {
                                  name: "SQLiteError",
                                  code: "SQLITE_BUSY",
                                  errno: 5,
                              });
                          return { changes: 0, lastInsertRowid: 0 };
                      }
                    : Reflect.get(target, key),
        });
    }) as typeof db.prepare;
    try {
        return run();
    } finally {
        db.prepare = prepare as typeof db.prepare;
    }
}

describe("rule T: what a pass may settle, and a raise that cannot be written (OpenCode)", () => {
    for (const host of HOSTS)
        for (const late of ["late-nolkg", "strip-nolkg"] as const)
            it(`${host}: a permission raise that loses every compare-and-swap ends the pass before any lane saves (then ${late})`, async () => {
                const s: Session = session(host, `rule-t-cas-${host}-${late}`);
                s.user("PLAIN DROP SOURCE with enough words to be tagged");
                await s.pass();
                s.step(1, 200);
                s.user("latest question");
                await s.pass();
                s.queueDrop("u1");
                s.setUsage(90);
                s.forgetLastGood();
                const original = unservedRewriteStore.raiseRewriteEpoch;
                let lostRaise = 0;
                const lost = spyOn(
                    unservedRewriteStore,
                    "raiseRewriteEpoch",
                ).mockImplementationOnce(((
                    db: Session["db"],
                    sessionId: string,
                    byPass?: boolean,
                ) => {
                    lostRaise++;
                    return withLostReplayCas(db, () => original(db, sessionId, byPass));
                }) as never);
                const restore = late === "late-nolkg" ? failLate() : failThinkingStrip();
                let refusedPass: Awaited<ReturnType<Session["pass"]>>;
                try {
                    refusedPass = await s.pass();
                } finally {
                    restore();
                    lost.mockRestore();
                }
                expect(lostRaise).toBe(1);
                expect(refusedPass.messages).toBeNull();
                // Nothing after the raise ran: the queued drop is still queued.
                expect(
                    getTagsBySession(s.db, s.sessionId).some((t) => t.status === "dropped"),
                ).toBe(false);
                s.setUsage(30);
                await s.pass();
                await s.pass();
                expect(s.problems).toEqual([]);
                resetLkgSlotsForTest();
                closeDatabase();
            }, 30_000);

    // A model whose thinking is not bound to the bytes in front of it never
    // acts on the record, so a lost raise there changes nothing: the pass goes
    // on as before, with the same request as a pass whose raise was written.
    for (const host of HOSTS)
        for (const fault of ["lost", "busy"] as const)
            for (const lkg of ["with-lkg", "no-lkg"] as const)
                it(`${host}: on a model that is not prefix-bound a ${fault} permission raise lets the pass go on (${lkg})`, async () => {
                    const unbound = { providerID: "anthropic", modelID: "claude-sonnet-4-5" };
                    const run = async (loseRaise: boolean) => {
                        const s: Session = session(host, `rule-t-cas-unbound-${host}-${lkg}`, {
                            model: unbound,
                        });
                        s.user("PLAIN DROP SOURCE with enough words to be tagged");
                        await s.pass();
                        s.step(1, 200);
                        s.user("latest question");
                        await s.pass();
                        s.queueDrop("u1");
                        s.setUsage(90);
                        if (lkg === "no-lkg") s.forgetLastGood();
                        const before = readUnservedRewrite(s.db, s.sessionId);
                        const original = unservedRewriteStore.raiseRewriteEpoch;
                        let faulted = 0;
                        const lost = loseRaise
                            ? spyOn(
                                  unservedRewriteStore,
                                  "raiseRewriteEpoch",
                              ).mockImplementationOnce(((
                                  db: Session["db"],
                                  sessionId: string,
                                  byPass?: boolean,
                              ) => {
                                  faulted++;
                                  return withLostReplayCas(
                                      db,
                                      () => original(db, sessionId, byPass),
                                      fault,
                                  );
                              }) as never)
                            : undefined;
                        let served: Awaited<ReturnType<Session["pass"]>>;
                        try {
                            served = await s.pass();
                        } finally {
                            lost?.mockRestore();
                        }
                        const result = {
                            faulted,
                            messages: JSON.stringify(served.messages),
                            dropped: getTagsBySession(s.db, s.sessionId).some(
                                (t) => t.status === "dropped",
                            ),
                            raised:
                                readUnservedRewrite(s.db, s.sessionId).rewriteEpoch >
                                before.rewriteEpoch,
                        };
                        resetLkgSlotsForTest();
                        closeDatabase();
                        return result;
                    };
                    const written = await run(false);
                    const lostRun = await run(true);
                    expect(lostRun.faulted).toBe(1);
                    expect(lostRun.messages).not.toBe("null");
                    expect(lostRun.messages).toBe(written.messages);
                    expect(lostRun.dropped).toBe(true);
                    expect(written.raised).toBe(true);
                    expect(lostRun.raised).toBe(false);
                }, 30_000);

    // Another process stores a new history head (and raises as another writer)
    // at a permitted pass's own raise. The pass strips, but it does not carry
    // that head, so it must not settle the other raise: the next pass rebuilds.
    for (const host of HOSTS)
        it(`${host}: a foreign head at the permission raise stays owed until a pass carries it`, async () => {
            const s: Session = session(host, `rule-u-foreign-head-${host}`);
            s.user("PLAIN DROP SOURCE with enough words to be tagged");
            await s.pass();
            s.step(1, 200);
            s.user("latest question");
            await s.pass();
            s.setUsage(92);
            const original = unservedRewriteStore.raiseRewriteEpoch;
            let gate = 0;
            const spy = spyOn(unservedRewriteStore, "raiseRewriteEpoch").mockImplementation(((
                ...a: Parameters<typeof original>
            ) => {
                if (gate++ === 0 && a[2] === true) {
                    s.db
                        .prepare(
                            "UPDATE session_meta SET cached_m1_bytes = CAST(COALESCE(CAST(cached_m1_bytes AS TEXT), '') || '\n<foreign-process-note/>' AS BLOB) WHERE session_id = ?",
                        )
                        .run(s.sessionId);
                    original(a[0], a[1], false);
                }
                return original(...a);
            }) as never);
            let gated: Awaited<ReturnType<Session["pass"]>>;
            try {
                gated = await s.pass();
            } finally {
                spy.mockRestore();
            }
            expect(gate).toBeGreaterThan(0);
            expect(gated.messages).not.toBeNull();
            expect(readUnservedRewrite(s.db, s.sessionId).owed).toBe(true);
            s.step(2, 200);
            s.setUsage(30);
            const next = await s.pass();
            await s.pass();
            expect(next.bust).toBe(true);
            expect(s.problems).toEqual([]);
            expect(readUnservedRewrite(s.db, s.sessionId).owed).toBe(false);
            resetLkgSlotsForTest();
            closeDatabase();
        }, 30_000);

    for (const host of HOSTS)
        for (const where of ["another process", "this process"] as const)
            it(`${host}: a /ctx-flush from ${where} that lands before the pass's permission raise is not settled by it`, async () => {
                const s: Session = session(
                    host,
                    `rule-t-flush-mid-${host}-${where.replace(" ", "-")}`,
                );
                s.user("PLAIN DROP SOURCE with enough words to be tagged");
                await s.pass();
                s.step(1, 200);
                s.user("latest question");
                const warm = await s.pass();
                expect(signedSignatures(warm.messages ?? [])).toEqual(["sig-1"]);
                const target = getTagsBySession(s.db, s.sessionId).find(
                    (row) => row.type === "message" && row.messageId.startsWith("u1:"),
                );
                if (!target) throw new Error("no tag for the first user message");
                // The pass gets permission from the force band. The flush runs at
                // the pass's own permission raise: after the pass read the
                // session's tags and counters, just before its raise is written.
                s.setUsage(92);
                const original = unservedRewriteStore.raiseRewriteEpoch;
                let gateRan = 0;
                const gate = spyOn(unservedRewriteStore, "raiseRewriteEpoch").mockImplementation(((
                    ...args: Parameters<typeof original>
                ) => {
                    if (gateRan++ === 0) {
                        queuePendingOp(s.db, s.sessionId, target.tagNumber, "drop");
                        if (where === "another process") executeFlushCounted(s.db, s.sessionId);
                        else s.flush();
                    }
                    return original(...args);
                }) as never);
                let during: Awaited<ReturnType<Session["pass"]>>;
                try {
                    during = await s.pass();
                } finally {
                    gate.mockRestore();
                }
                expect(gateRan).toBeGreaterThan(0);
                // The gated pass is the flush's owed rebuild: no kept thinking.
                expect(during.messages).not.toBeNull();
                expect(signedSignatures(during.messages ?? [])).toEqual([]);
                s.step(2, 200);
                s.setUsage(30);
                await s.pass();
                await s.pass();
                await s.pass();
                expect(s.problems).toEqual([]);
                resetLkgSlotsForTest();
                closeDatabase();
            }, 30_000);

    it("opencode2: a head raise this process remembers stops covering new heads once another process settled it", async () => {
        const s: Session = session("opencode2", "rule-t-stale-head", { memory: true });
        s.user("PLAIN DROP SOURCE with enough words to be tagged");
        await s.pass();
        s.step(1, 200);
        s.user("latest question");
        await s.pass();
        // A pass writes a new head (a memory fold) and is refused right after
        // the head write: the raise stays remembered in this process.
        s.editMemory("a directive added before the refusal");
        s.forgetLastGood();
        const atHead = spyOn(unservedRewriteStore, "peekHeadWriteRaise").mockImplementationOnce(
            () => {
                throw new Error("refused after the head write");
            },
        );
        try {
            await s.pass();
        } finally {
            atHead.mockRestore();
        }
        const remembered = unservedRewriteStore.peekHeadWriteRaise(s.sessionId);
        expect(remembered).toBeDefined();
        // Another process (nothing remembered there) serves the owed rebuild
        // and settles it.
        const take = spyOn(unservedRewriteStore, "takeHeadWriteRaise").mockImplementation(
            () => undefined,
        );
        const peek = spyOn(unservedRewriteStore, "peekHeadWriteRaise").mockImplementation(
            () => undefined,
        );
        try {
            await s.pass();
        } finally {
            take.mockRestore();
            peek.mockRestore();
        }
        expect(readUnservedRewrite(s.db, s.sessionId).owed).toBe(false);
        s.step(2, 200);
        // Back in this process: the /compact hook commits a new head.
        const staged = stageManualBaseline(s.db, s.sessionId, () => {
            s.db
                .prepare("UPDATE session_meta SET cached_m1_bytes = ? WHERE session_id = ?")
                .run(
                    Buffer.from(
                        "<session-history-since>compacted by the host</session-history-since>",
                    ),
                    s.sessionId,
                );
            return "summary";
        });
        staged.commit();
        expect(readUnservedRewrite(s.db, s.sessionId).owed).toBe(true);
        s.restart();
        await s.pass();
        expect(s.problems).toEqual([]);
        resetLkgSlotsForTest();
        closeDatabase();
    }, 30_000);
});
