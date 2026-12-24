import { afterEach, expect, test } from "bun:test";
import { getOrCreateSessionMeta } from "../../features/magic-context/storage";
import { initializeDatabase } from "../../features/magic-context/storage-db";
import { createTagger } from "../../features/magic-context/tagger";
import { createMessagesTransformHandler } from "../../plugin/messages-transform";
import { Database } from "../../shared/sqlite";
import {
    clearCtxReduceAvailability,
    resolveCtxReduceAvailabilityFromMessages,
} from "./ctx-reduce-availability";
import { EmergencyFailClosedError } from "./emergency-fail-closed";
import {
    abandonUnfinishedSystemDateMessages,
    beginSystemDateRequest,
    bindSystemDateRequest,
    finishSystemDateRefresh,
    registerSystemDateRefresh,
    systemDateRequestForOutput,
} from "./system-date-refresh";
import { createSystemPromptHashHandler } from "./system-prompt-hash";
import { createTransform } from "./transform";

const FRIDAY = "Fri Oct 02 2026";
const SATURDAY = "Sat Oct 03 2026";
const TURN = "u1";
let cleanups: (() => void)[] = [];
afterEach(() => {
    for (const cleanup of cleanups.reverse()) cleanup();
    cleanups = [];
});

/**
 * A session whose first prompt went out on Friday, and whose next prompts arrive on
 * Saturday with a refresh queued. The host gives neither stage a request identity, as
 * on OpenCode 1, so the two stages find each other by the user's turn alone.
 */
async function saturday(sessionId: string, messagesFirst: boolean) {
    const db = new Database(":memory:");
    initializeDatabase(db);
    getOrCreateSessionMeta(db, sessionId);
    resolveCtxReduceAvailabilityFromMessages(sessionId, [
        { info: { id: TURN, role: "user" }, parts: [{ type: "text", text: "hello" }] },
    ] as never);
    const history = new Set<string>();
    const refresh = new Set<string>();
    const { handler, clearSession } = createSystemPromptHashHandler({
        db,
        dreamerEnabled: false,
        resolveModel: () => ({ providerID: "openai", modelID: "gpt-4.1" }),
        historyRefreshSessions: history,
        systemPromptRefreshSessions: refresh,
        pendingMaterializationSessions: new Set(),
        lastHeuristicsTurnId: new Map(),
        consumeMessagesPrepared: () => messagesFirst,
        resolveDateTurnId: () => TURN,
    });
    cleanups.push(() => {
        clearSession(sessionId);
        clearCtxReduceAvailability(sessionId);
        db.close();
    });
    const system = async (date: string) => {
        const output = { system: [`Base\nToday's date: ${date}`] };
        await handler({ sessionID: sessionId }, output);
        return {
            output,
            date: () => /Today's date: ([^\n]+)/.exec(output.system.join("\n"))?.[1],
        };
    };
    await system(FRIDAY);
    registerSystemDateRefresh(history);
    refresh.add(sessionId);
    const messages = () => {
        const output = {};
        const request = beginSystemDateRequest(history, sessionId, "messages", TURN);
        bindSystemDateRequest(output, request);
        return {
            output,
            rebuilds: () => finishSystemDateRefresh(history, request, true, false),
            defers: () => finishSystemDateRefresh(history, request, false, false),
            endsUndecided: () => abandonUnfinishedSystemDateMessages(history, output),
        };
    };
    return { system: () => system(SATURDAY), messages, history, refresh };
}

test("after a messages pass that decided nothing, the next system prompt takes the permission of its own pass", async () => {
    const s = await saturday("date-replayed-first", true);
    const replayed = s.messages();
    replayed.endsUndecided();
    const first = await s.system();
    expect(first.date()).toBe(FRIDAY);

    s.messages().rebuilds();
    expect((await s.system()).date()).toBe(SATURDAY);
    expect(s.refresh.size).toBe(0);
    // Both stages of the first request ran, so nothing of it is kept.
    expect(systemDateRequestForOutput(s.history, replayed.output)).toBeUndefined();
    expect(systemDateRequestForOutput(s.history, first.output)).toBeUndefined();
});

test("a system prompt whose messages pass decided nothing cannot use the rebuild of an overlapping request", async () => {
    const s = await saturday("date-overlap", true);
    s.messages().endsUndecided();
    s.messages().rebuilds();
    expect((await s.system()).date()).toBe(FRIDAY);
    expect(s.refresh.size).toBe(1);
});

test("a refused request does not hold the date of later requests", async () => {
    const s = await saturday("date-refused", true);
    const host = createMessagesTransformHandler({
        magicContext: {
            "experimental.chat.messages.transform": async (_input, output) => {
                const pass = s.messages();
                bindSystemDateRequest(output, systemDateRequestForOutput(s.history, pass.output));
                pass.endsUndecided();
                throw new EmergencyFailClosedError("over the window");
            },
        },
    });
    await expect(host({}, { messages: [] })).rejects.toThrow("over the window");

    s.messages().rebuilds();
    expect((await s.system()).date()).toBe(SATURDAY);
});

test("a date update that waits for a messages pass without a decision moves with the next rebuild", async () => {
    const s = await saturday("date-waiting", false);
    const first = await s.system();
    s.messages().endsUndecided();
    expect(first.date()).toBe(FRIDAY);
    expect(s.refresh.size).toBe(1);

    const second = await s.system();
    expect(second.date()).toBe(FRIDAY);
    s.messages().rebuilds();
    expect(second.date()).toBe(SATURDAY);
    expect(first.date()).toBe(FRIDAY);
    expect(s.refresh.size).toBe(0);
});

test.each([
    ["messages first", true],
    ["system prompt first", false],
])("a queued date does not go out on a pass that may not rebuild (%s)", async (_name, messagesFirst) => {
    const s = await saturday(`date-defer-${messagesFirst}`, messagesFirst);
    if (messagesFirst) s.messages().defers();
    const prompt = await s.system();
    if (!messagesFirst) s.messages().defers();
    expect(prompt.date()).toBe(FRIDAY);
    expect(s.refresh.size).toBe(1);
});

test("the TypeScript transform releases a request that it leaves without a decision", async () => {
    const sessionId = "date-transform-exit";
    const db = new Database(":memory:");
    initializeDatabase(db);
    cleanups.push(() => db.close());
    const history = new Set<string>();
    const transform = createTransform({
        db,
        tagger: createTagger(),
        scheduler: { shouldExecute: () => "defer" } as never,
        contextUsageMap: new Map(),
        historyRefreshSessions: history,
        pendingMaterializationSessions: new Set(),
        lastHeuristicsTurnId: new Map(),
        // Such a session goes out as the host built it.
        internalChildSessions: new Set([sessionId]),
    } as never);
    const prompt = {};
    bindSystemDateRequest(prompt, beginSystemDateRequest(history, sessionId, "system", TURN));
    expect(systemDateRequestForOutput(history, prompt)).toBeDefined();
    await transform({}, {
        messages: [
            {
                info: { id: TURN, role: "user", sessionID: sessionId },
                parts: [{ type: "text", text: "hello" }],
            },
        ],
    } as never);
    expect(systemDateRequestForOutput(history, prompt)).toBeUndefined();
});
