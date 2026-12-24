/// <reference types="bun-types" />

import { afterAll, beforeAll, describe, expect, spyOn, test } from "bun:test";
import { mkdirSync } from "node:fs";
import { join } from "node:path";
import { DREAMER_MEMORY_MAPPER_AGENT } from "../../agents/dreamer";
import * as configLoader from "../../config";
import { MagicContextConfigSchema } from "../../config/schema/magic-context";
import { closeDatabase, openDatabase } from "../../features/magic-context/storage";
import { HiddenCompletionRefusal } from "../../hooks/magic-context/compartment-runner-types";
import { resetCtxReduceRegisteredGloballyForTest } from "../../hooks/magic-context/ctx-reduce-availability";
import * as budgets from "../../hooks/magic-context/derive-budgets";
import { LOCAL_FILES_ONLY_REFUSAL } from "../../hooks/magic-context/local-files-only";
import * as transformModule from "../../hooks/magic-context/transform";
import { _resetDreamTimerForTests } from "../../plugin/dream-timer";
import { Database } from "../../shared/sqlite";
import { cleanupTestTempDir, createTestTempDir } from "../../shared/test-temp-dir";
import { registerContext } from "./context";
import { HiddenChildHook, hiddenRemoteAddressRefusal } from "./hidden-child";
import * as storageGate from "./storage-gate";
import type { V2Context } from "./types";

const config = MagicContextConfigSchema.parse({
    historian: {
        disable: true,
        maxTokens: 2048,
        opencode: { model: "anthropic/claude-sonnet-4-5" },
    },
    dreamer: { disable: true, inject_docs: false },
    memory: { enabled: false },
    allow_home_project: true,
});
const SESSION = "ses-v2-user";
const HIDDEN = "ses-v2-hidden";
type ToolHook = (draft: Record<string, unknown>) => unknown;
const toolHooks = new Map<string, ToolHook[]>();
let dispose: (() => Promise<void>) | undefined;
let dir: string;
const restores: Array<() => void> = [];
const oldEnv = { XDG_DATA_HOME: process.env.XDG_DATA_HOME, OPENCODE_DB: process.env.OPENCODE_DB };

/** What the host's registered hooks answer to one call: the thrown error, or undefined. */
async function answer(agent: string, tool: string, input: unknown): Promise<unknown> {
    const sessionID = agent === "build" ? SESSION : HIDDEN;
    try {
        for (const hook of toolHooks.get("execute.before") ?? [])
            await hook({ tool, sessionID, agent, messageID: "msg-1", id: "call-1", input });
        return undefined;
    } catch (error) {
        return error;
    }
}

beforeAll(async () => {
    dir = createTestTempDir("mc-v2-local-files-").dir;
    process.env.XDG_DATA_HOME = dir;
    process.env.OPENCODE_DB = join(dir, "opencode", "opencode.db");
    mkdirSync(join(dir, "opencode"));
    const store = new Database(process.env.OPENCODE_DB);
    store.exec(
        "CREATE TABLE session_message (id TEXT PRIMARY KEY, session_id TEXT, type TEXT, seq INTEGER, time_created INTEGER, data TEXT, time_updated INTEGER); CREATE TABLE session_v2 (id TEXT PRIMARY KEY, directory TEXT NOT NULL);",
    );
    store.close();
    const db = openDatabase(join(dir, "context.db"));
    if (!db) throw new Error("throwaway store unavailable");
    const load = spyOn(configLoader, "loadPluginConfigDetailed").mockReturnValue({
        config,
    } as ReturnType<typeof configLoader.loadPluginConfigDetailed>);
    const probe = spyOn(storageGate, "probeV2StorageAtBoot").mockResolvedValue(db);
    const contextLimit = spyOn(budgets, "resolveKnownHistorianContextLimit").mockReturnValue(
        123456,
    );
    const fake = Object.assign(async () => {}, {
        getRustReplayParticipant: () => null,
        disposeRust: () => {},
    });
    const transform = spyOn(transformModule, "createTransform").mockImplementation(
        () => fake as unknown as ReturnType<typeof transformModule.createTransform>,
    );
    restores.push(
        () => load.mockRestore(),
        () => probe.mockRestore(),
        () => transform.mockRestore(),
        () => contextLimit.mockRestore(),
    );
    const duties = await registerContext({
        location: { directory: dir },
        agent: { transform: async () => {}, reload: async () => {} },
        model: { list: () => [] },
        storage: { get: async () => undefined, set: async () => {} },
        event: { subscribe: async function* () {} },
        tool: {
            hook: async (name: string, callback: ToolHook) => {
                toolHooks.set(name, [...(toolHooks.get(name) ?? []), callback]);
            },
        },
        session: {
            remove: async () => {},
            compact: async () => {},
            interrupt: async () => ({}),
            hook: async () => {},
            get: async () => ({ location: { directory: dir } }),
        },
    } as unknown as V2Context);
    dispose = duties?.dispose;
});

afterAll(async () => {
    await dispose?.();
    for (const restore of restores) restore();
    _resetDreamTimerForTests();
    closeDatabase();
    resetCtxReduceRegisteredGloballyForTest();
    cleanupTestTempDir(dir);
    for (const [key, value] of Object.entries(oldEnv)) {
        if (value === undefined) delete process.env[key];
        else process.env[key] = value;
    }
});

describe("OpenCode 2 execute.before for a hidden run", () => {
    const MAPPER = DREAMER_MEMORY_MAPPER_AGENT;

    test("a remote address comes back as the call's own message and does not end the run", async () => {
        const error = await answer(MAPPER, "aft_outline", { target: "https://example.com" });
        expect(error).toBeInstanceOf(Error);
        expect((error as Error).message).toBe(LOCAL_FILES_ONLY_REFUSAL);
        // This class marks a run as refused, which stops its model chain.
        expect(error).not.toBeInstanceOf(HiddenCompletionRefusal);
    });

    test("the same tool with a local path and a search for https:// run", async () => {
        expect(await answer(MAPPER, "aft_outline", { target: "src" })).toBeUndefined();
        expect(await answer(MAPPER, "grep", { pattern: "https://" })).toBeUndefined();
    });

    test("Code Mode's own tool stays refused", async () => {
        const error = await answer(MAPPER, "execute", { code: "return 1" });
        expect((error as Error).message).toContain("execute refused");
    });

    test("an ordinary session opens addresses as before", async () => {
        for (const tool of ["aft_outline", "read"])
            expect(await answer("build", tool, { path: "https://example.com" })).toBeUndefined();
    });

    test("a registered child is held to local files whatever agent the call reports", () => {
        const hook = new HiddenChildHook(() => {});
        const input = { path: "https://example.com" };
        const call = { tool: "read", sessionID: HIDDEN, agent: "build", input };
        expect(hiddenRemoteAddressRefusal(call, hook)).toBeUndefined();
        hook.registerChild(HIDDEN, MAPPER);
        expect(hiddenRemoteAddressRefusal(call, hook)).toBe(LOCAL_FILES_ONLY_REFUSAL);
    });
});
