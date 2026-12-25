import { afterEach, expect, test } from "bun:test";
import { rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import {
    appendCompartments,
    replaceAllCompartments,
} from "../../features/magic-context/compartment-storage";
import { closeDatabase, openDatabase } from "../../features/magic-context/storage";
import { createTagger } from "../../features/magic-context/tagger";
import type { ContextUsage } from "../../features/magic-context/types";
import { createMessagesTransformHandler } from "../../plugin/messages-transform";
import { createTestTempDirFromPath } from "../../shared/test-temp-dir";
import { drainLastGoodSaves } from "../../v2/hooks/__tests__/oc2-context.fixture";
import { resetLkgSlotsForTest } from "./lkg-slot";
import { createTransform } from "./transform";

// OpenCode 1: a request replayed after a database error, in the middle of a turn
// whose summary ends behind the newest user message.

type Message = { info: Record<string, unknown>; parts: Array<Record<string, unknown>> };
type Output = Parameters<ReturnType<typeof createMessagesTransformHandler>>[1];
const MODEL = { providerID: "openai", modelID: "gpt-4.1" };
const sessionID = "ses-lkg-covered-rows";
const dirs: string[] = [];
const originalDataHome = process.env.XDG_DATA_HOME;

afterEach(async () => {
    resetLkgSlotsForTest();
    await closeDatabase();
    if (originalDataHome === undefined) delete process.env.XDG_DATA_HOME;
    else process.env.XDG_DATA_HOME = originalDataHome;
    for (const dir of dirs.splice(0)) rmSync(dir, { recursive: true, force: true });
});

/** The host's array: an old exchange, the prompt and `steps` finished tool steps. */
function hostArray(steps: number, finish: string): Message[] {
    const text = (value: string) => [{ type: "text", text: value }];
    const user = (id: string, created: number): Message => ({
        info: { id, role: "user", sessionID, time: { created }, model: MODEL },
        parts: text(id),
    });
    return [
        user("base", 1),
        {
            info: {
                id: "reply",
                role: "assistant",
                sessionID,
                time: { created: 2 },
                finish: "stop",
                ...MODEL,
            },
            parts: text("reply"),
        },
        user("question", 3),
        ...Array.from({ length: steps }, (_, index) => ({
            info: {
                id: `step-${index + 1}`,
                role: "assistant",
                sessionID,
                time: { created: index + 4 },
                finish,
                ...MODEL,
            },
            parts: [
                ...text(`Step ${index + 1}`),
                {
                    type: "tool",
                    tool: "read",
                    callID: `read-${index + 1}`,
                    state: {
                        status: "completed",
                        input: { path: `${index + 1}.ts` },
                        output: "Contents",
                    },
                },
            ],
        })),
    ];
}

function setup(finish: string) {
    const directory = createTestTempDirFromPath(join(tmpdir(), "lkg-covered-rows-"));
    dirs.push(directory);
    process.env.XDG_DATA_HOME = directory;
    const db = openDatabase();
    if (!db) throw new Error("isolated database unavailable");
    const summary = (sequence: number, start: number, end: number) => {
        const rows = hostArray(9, finish);
        return {
            sequence,
            startMessage: start,
            endMessage: end,
            startMessageId: String(rows[start - 1]!.info.id),
            endMessageId: String(rows[end - 1]!.info.id),
            title: `History ${sequence}`,
            content: `Summary ${sequence}`,
        };
    };
    replaceAllCompartments(db, sessionID, [summary(0, 1, 1)]);
    const historyRefreshSessions = new Set<string>();
    let decision: "execute" | "defer" = "defer";
    const transform = createTransform({
        db,
        tagger: createTagger(),
        scheduler: { shouldExecute: () => decision },
        contextUsageMap: new Map<string, { usage: ContextUsage; updatedAt: number }>([
            [sessionID, { usage: { percentage: 30, inputTokens: 60_000 }, updatedAt: Date.now() }],
        ]),
        liveModelBySession: new Map([[sessionID, MODEL]]),
        directory,
        injectDocs: false,
        memoryConfig: { enabled: false, injectionBudgetTokens: 0, autoPromote: false },
        historyRefreshSessions,
        deferredHistoryRefreshSessions: new Set(),
        pendingMaterializationSessions: new Set(),
        lastHeuristicsTurnId: new Map(),
        clearReasoningAge: 1000,
        protectedTokens: 4000,
        historianRunnable: false,
    });
    let fail = false;
    let replays = 0;
    const handler = createMessagesTransformHandler({
        magicContext: {
            "experimental.chat.messages.transform": async (input, output) => {
                if (fail)
                    throw Object.assign(new Error("database is locked"), { code: "SQLITE_BUSY" });
                await transform(input, output as never);
            },
        },
        onLkgReplay: () => void replays++,
    });
    return {
        async serve(steps: number) {
            const output = { messages: hostArray(steps, finish) } as unknown as Output;
            await handler({}, output);
            await drainLastGoodSaves();
            decision = "defer";
            return (output.messages as unknown as Message[]).map((message) =>
                JSON.stringify(message),
            );
        },
        /** The next request renders a summary of the rows from the second through `end`. */
        publish(end: number) {
            appendCompartments(db, sessionID, [summary(1, 2, end)]);
            historyRefreshSessions.add(sessionID);
            decision = "execute";
        },
        failWith: (value: boolean) => {
            fail = value;
        },
        replays: () => replays,
    };
}

// The copy is saved in the middle of a turn only when the newest answer does not
// say "tool-calls": some providers end a step that called a tool with "stop".
test("a replay after a database error sends no row the summary covers", async () => {
    const session = setup("stop");
    await session.serve(0);
    await session.serve(2);
    session.publish(4);
    await session.serve(3);
    const before = await session.serve(4);
    session.failWith(true);
    const after = await session.serve(5);
    expect(session.replays()).toBe(1);
    const ids = (messages: string[]) =>
        messages.flatMap((message) => (JSON.parse(message) as Message).info.id ?? []);
    expect(ids(before)).toEqual(["step-2", "step-3", "step-4"]);
    expect(ids(after)).toEqual(["step-2", "step-3", "step-4", "step-5"]);
    // The history head is repeated byte for byte.
    expect(after.slice(0, 2)).toEqual(before.slice(0, 2));
});
