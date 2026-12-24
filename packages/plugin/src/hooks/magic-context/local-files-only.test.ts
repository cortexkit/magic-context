/// <reference types="bun-types" />

import { afterEach, describe, expect, test } from "bun:test";
import { rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { acquireLease } from "../../features/magic-context/dreamer/lease";
import { MAP_BATCH_FLOOR_MS, mapMemories } from "../../features/magic-context/dreamer/map-memories";
import { insertMemory } from "../../features/magic-context/memory";
import { runMigrations } from "../../features/magic-context/migrations";
import { initializeDatabase } from "../../features/magic-context/storage-db";
import type { PluginContext } from "../../plugin/types";
import { teardownChildSession } from "../../shared/child-session-teardown";
import { hiddenModelCooldowns } from "../../shared/hidden-model-cooldown";
import {
    forgetHiddenSession,
    isHiddenSession,
    rememberHiddenSession,
} from "../../shared/hidden-zen-read";
import type { PromptArgs } from "../../shared/model-suggestion-retry";
import { Database } from "../../shared/sqlite";
import { closeQuietly } from "../../shared/sqlite-helpers";
import { createTestTempDirFromPath } from "../../shared/test-temp-dir";
import {
    createV1HiddenCompletionExecutor,
    runValidatedHistorianPass,
} from "./compartment-runner-historian";
import { createDroppedInputToolExecuteBeforeHook } from "./dropped-input-guard";
import { createEventHook } from "./hook-handlers";
import { LOCAL_FILES_ONLY_REFUSAL, remoteAddressRefusal } from "./local-files-only";

const REMOTE = [
    "https://example.com/a",
    "http://example.com",
    "HTTPS://EXAMPLE.COM",
    "  \n https://example.com",
    "ht\ntps://example.com",
    "issue://12",
    "ISSUE://12",
    "pr://12",
    "skill://name",
    "ftp://host/a",
    "git+ssh://host/a",
    "file:///etc/hosts",
    "https:example.com",
    "http:/example.com",
    "http:",
    "data:text/plain,a",
    "javascript:alert(1)",
    "urn:example:document",
    "www.example.com",
    "WWW.example.com/x",
    "  www.example.com",
    '"https://example.com"',
    "@https://example.com",
    "//host/share",
    "\\\\server\\share",
    ":\\\\server\\share",
    "\\\\?\\UNC\\server\\share",
    "\\\\.\\pipe\\name",
];

const LOCAL = [
    "C:\\x",
    "C:/x",
    "c://x",
    "\\\\?\\C:\\x",
    "/x",
    "./x",
    "../x",
    "src/a.ts",
    "a:b",
    "src/a.ts:12",
    "src/a.ts:12-40",
    "www.conf",
    "www/a.ts",
    "src/www.example.com.md",
    "docs/https/a.md",
    "[id].tsx",
    "",
];

function nested(depth: number, value: unknown): unknown {
    return depth === 0 ? value : { inner: nested(depth - 1, value) };
}

describe("remoteAddressRefusal", () => {
    for (const address of REMOTE) {
        test(`refuses ${JSON.stringify(address)}`, () => {
            expect(remoteAddressRefusal("aft_outline", { target: address })).toBe(
                LOCAL_FILES_ONLY_REFUSAL,
            );
            for (const name of ["path", "filePath", "file_path"])
                expect(remoteAddressRefusal("read", { [name]: address })).toBe(
                    LOCAL_FILES_ONLY_REFUSAL,
                );
            for (const tool of ["aft_search", "grep", "glob", "find", "ls"])
                expect(remoteAddressRefusal(tool, { path: address })).toBe(
                    LOCAL_FILES_ONLY_REFUSAL,
                );
        });
    }

    for (const path of LOCAL) {
        test(`lets ${JSON.stringify(path)} run`, () => {
            expect(remoteAddressRefusal("aft_outline", { target: path })).toBeUndefined();
            expect(remoteAddressRefusal("aft_zoom", { batch: [{ target: path }] })).toBeUndefined();
            expect(remoteAddressRefusal("read", { path })).toBeUndefined();
            expect(remoteAddressRefusal("grep", { pattern: "x", path })).toBeUndefined();
        });
    }

    test("looks at every string of aft_outline and aft_zoom, wherever it sits", () => {
        const address = "https://example.com";
        for (const args of [
            { target: ["src/a.ts", address] },
            { target: "src", url: address },
            {
                batch: [
                    { target: "src/a.ts", symbols: "run" },
                    { target: address, symbols: "A" },
                ],
            },
            { targets: [{ filePath: address, symbol: "run" }] },
            { batch: JSON.stringify([{ target: address, symbols: "A" }]) },
            JSON.stringify({ target: address }),
        ]) {
            expect(remoteAddressRefusal("aft_outline", args)).toBe(LOCAL_FILES_ONLY_REFUSAL);
            expect(remoteAddressRefusal("aft_zoom", args)).toBe(LOCAL_FILES_ONLY_REFUSAL);
        }
    });

    test("counts arguments nested past the bound as remote", () => {
        expect(remoteAddressRefusal("aft_zoom", nested(8, "src/a.ts"))).toBeUndefined();
        expect(remoteAddressRefusal("aft_zoom", nested(9, "src/a.ts"))).toBe(
            LOCAL_FILES_ONLY_REFUSAL,
        );
    });

    test("looks at each part of a path argument that Oh My Pi reads as a list", () => {
        for (const path of [
            "src; issue://12",
            "src/a.ts,https://example.com",
            "src/a.ts https://example.com",
            "src/a.ts\nhttps://example.com",
        ])
            expect(remoteAddressRefusal("read", { path })).toBe(LOCAL_FILES_ONLY_REFUSAL);
        expect(remoteAddressRefusal("read", { path: "src/a.ts; My Docs/b.md" })).toBeUndefined();
    });

    test("ignores text to search for and other arguments", () => {
        expect(remoteAddressRefusal("grep", { pattern: "https?://", path: "src" })).toBeUndefined();
        expect(remoteAddressRefusal("grep", { pattern: "https://" })).toBeUndefined();
        expect(remoteAddressRefusal("glob", { pattern: "//x/**" })).toBeUndefined();
        expect(
            remoteAddressRefusal("aft_search", { query: "https://example.com", pattern: "http:" }),
        ).toBeUndefined();
        expect(remoteAddressRefusal("read", { path: "a.ts", note: "https://x" })).toBeUndefined();
    });

    test("ignores missing arguments and tools without a rule", () => {
        for (const args of [undefined, null, {}, "", { path: undefined }, { path: null }]) {
            expect(remoteAddressRefusal("read", args)).toBeUndefined();
            expect(remoteAddressRefusal("aft_outline", args)).toBeUndefined();
        }
        expect(remoteAddressRefusal("webfetch", { url: "https://example.com" })).toBeUndefined();
        expect(remoteAddressRefusal("toString", { path: "https://example.com" })).toBeUndefined();
    });
});

const opened: Database[] = [];
const directories: string[] = [];
afterEach(() => {
    for (const db of opened.splice(0)) closeQuietly(db);
    for (const directory of directories.splice(0))
        rmSync(directory, { recursive: true, force: true, maxRetries: 10, retryDelay: 100 });
});

function freshDb(): Database {
    const db = new Database(":memory:");
    initializeDatabase(db);
    runMigrations(db);
    opened.push(db);
    return db;
}

function tempProject(): string {
    const directory = createTestTempDirFromPath(join(tmpdir(), "mc-local-files-"));
    directories.push(directory);
    return directory;
}

/** What the OpenCode 1 hook answers to one call: the refusal text, or undefined when it may run. */
async function call(sessionID: string, tool: string, args: unknown): Promise<string | undefined> {
    try {
        await createDroppedInputToolExecuteBeforeHook()(
            { tool, sessionID, callID: "call" },
            { args },
        );
        return undefined;
    } catch (error) {
        return (error as Error).message;
    }
}

/** A host whose first model fails and whose second answers; `during` sees each attempt's session. */
function failingThenAnswering(
    prefix: string,
    answer: (prompt: string) => string,
    during: (sessionID: string, model: string) => Promise<void>,
) {
    let children = 0;
    const messages = new Map<string, unknown[]>();
    const deleted: string[] = [];
    const client = {
        session: {
            create: async () => ({ data: { id: `${prefix}-${++children}` } }),
            prompt: async (request: PromptArgs) => {
                const model = request.body.model?.modelID ?? "";
                await during(request.path.id, model);
                if (model === "primary") throw new Error("provider unavailable");
                const text = (request.body.parts as Array<{ text: string }>)[0]?.text ?? "";
                messages.set(request.path.id, [
                    {
                        info: {
                            id: "answer",
                            role: "assistant",
                            time: { created: 1, completed: 2 },
                            finish: "stop",
                        },
                        parts: [{ type: "text", text: answer(text) }],
                    },
                ]);
                return {};
            },
            messages: async (args: { path: { id: string } }) => ({
                data: messages.get(args.path.id) ?? [],
            }),
            abort: async () => ({}),
            update: async () => ({}),
            delete: async (args: { path: { id: string } }) => {
                deleted.push(args.path.id);
                return {};
            },
        },
    } as unknown as NonNullable<PluginContext["client"]>;
    return { client, deleted };
}

describe("OpenCode 1 tool.execute.before", () => {
    test("a memory-mapping run is held to local files on its first model and on the fallback", async () => {
        const db = freshDb();
        const projectIdentity = "git:local-files-map";
        for (let index = 0; index < 3; index++)
            insertMemory(db, {
                projectPath: projectIdentity,
                category: "ARCHITECTURE",
                content: `Local files fact ${index}.`,
                sourceSessionId: "ses",
            });
        expect(acquireLease(db, "holder", "local-files")).toBe(true);
        const seen: unknown[] = [];
        const host = failingThenAnswering(
            "map-child",
            (prompt) =>
                `<mappings>${[...prompt.matchAll(/^\[(\d+)\]/gm)]
                    .map((match) => `<memory id="${match[1]}" independent="true"/>`)
                    .join("")}</mappings>`,
            async (sessionID, model) => {
                seen.push([
                    model,
                    await call(sessionID, "aft_outline", { target: "https://example.com" }),
                    await call(sessionID, "aft_outline", { target: "src" }),
                    await call(sessionID, "grep", { pattern: "https://", path: "src" }),
                ]);
            },
        );
        try {
            const result = await mapMemories({
                db,
                client: host.client as never,
                projectIdentity,
                parentSessionId: "ses-parent",
                sessionDirectory: tempProject(),
                holderId: "holder",
                leaseKey: "local-files",
                deadline: Date.now() + MAP_BATCH_FLOOR_MS + 60_000,
                model: "local-files-map/primary",
                fallbackModels: ["local-files-map/fallback"],
            });
            expect(result.complete).toBe(true);
        } finally {
            hiddenModelCooldowns.succeeded("local-files-map/primary");
        }
        expect(seen).toEqual([
            ["primary", LOCAL_FILES_ONLY_REFUSAL, undefined, undefined],
            ["fallback", LOCAL_FILES_ONLY_REFUSAL, undefined, undefined],
        ]);
        // The run's session is deleted when it closes, and is forgotten with it.
        expect(host.deleted).toEqual(["map-child-1"]);
        expect(isHiddenSession("map-child-1")).toBe(false);
    }, 20_000);

    test("a fallback model's own new session is known before its first tool call", async () => {
        const db = freshDb();
        const directory = tempProject();
        const seen: unknown[] = [];
        const host = failingThenAnswering(
            "history-child",
            () =>
                '<output><compartment start="1" end="1" title="History"><p1>Keep the decision.</p1></compartment></output>',
            async (sessionID, model) => {
                seen.push([
                    sessionID,
                    model,
                    await call(sessionID, "read", { filePath: "issue://12" }),
                ]);
            },
        );
        try {
            const result = await runValidatedHistorianPass({
                client: host.client,
                hiddenCompletionExecutor: createV1HiddenCompletionExecutor(
                    host.client,
                    db,
                    directory,
                ),
                db,
                parentSessionId: "ses-parent",
                sessionDirectory: directory,
                prompt: "Messages 1-1: keep the decision",
                model: "local-files-history/primary",
                fallbackModels: ["local-files-history/fallback"],
                timeoutMs: 5_000,
                chunk: {
                    startIndex: 1,
                    endIndex: 1,
                    lines: [{ ordinal: 1, messageId: "message-1" }],
                },
                priorCompartments: [],
                sequenceOffset: 0,
                dumpLabelBase: "local-files",
            });
            expect(result.ok).toBe(true);
        } finally {
            hiddenModelCooldowns.succeeded("local-files-history/primary");
        }
        expect(seen).toEqual([
            ["history-child-1", "primary", LOCAL_FILES_ONLY_REFUSAL],
            ["history-child-2", "fallback", LOCAL_FILES_ONLY_REFUSAL],
        ]);
    }, 20_000);

    test("an ordinary session opens addresses as before", async () => {
        expect(await call("ses-user", "aft_outline", { target: "https://x.dev" })).toBeUndefined();
        expect(await call("ses-user", "read", { filePath: "issue://12" })).toBeUndefined();
    });

    test("only the newest sessions are remembered", () => {
        const ids = Array.from({ length: 4097 }, (_, index) => `many-${index}`);
        for (const id of ids) rememberHiddenSession(id);
        expect(isHiddenSession("many-0")).toBe(false);
        expect(isHiddenSession("many-1")).toBe(true);
        expect(isHiddenSession("many-4096")).toBe(true);
        for (const id of ids) forgetHiddenSession(id);
    });

    test("a stopped run stays held to local files until its session is deleted", async () => {
        const client = { session: { delete: async () => ({}), update: async () => ({}) } };
        const close = (sessionId: string, promptSettled: boolean) =>
            teardownChildSession({
                client,
                sessionId,
                promptSettled,
                privacySensitive: false,
                context: "test",
                log: () => {},
            });
        rememberHiddenSession("stopped-child");
        await close("stopped-child", false);
        expect(isHiddenSession("stopped-child")).toBe(true);
        await createEventHook({
            eventHandler: async () => {},
            contextUsageMap: new Map(),
            db: freshDb(),
            liveModelBySession: new Map(),
            variantBySession: new Map(),
            agentBySession: new Map(),
            sessionDirectoryBySession: new Map(),
            historyRefreshSessions: new Set(),
            deferredHistoryRefreshSessions: new Set(),
            systemPromptRefreshSessions: new Set(),
            pendingMaterializationSessions: new Set(),
            deferredMaterializationSessions: new Set(),
            lastHeuristicsTurnId: new Map(),
            client: undefined as never,
        })({
            event: { type: "session.deleted", properties: { info: { id: "stopped-child" } } },
        } as never);
        expect(isHiddenSession("stopped-child")).toBe(false);
        forgetHiddenSession("stopped-child");
    });
});
