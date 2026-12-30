import { afterEach, beforeEach, expect, mock, spyOn, test } from "bun:test";
import { existsSync, mkdirSync, rmSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import packageMetadata from "../../package.json";
import { _resetHarnessForTesting, getHarness } from "../shared/harness";
import { createTestTempDir } from "../shared/test-temp-dir";
import type { V2Context } from "./hooks/types";
import { setup } from "./server";

const markerSymbol = Symbol.for("cortexkit.standalone-plugins");
const stepsAsideSymbol = Symbol.for("cortexkit.steps-aside/v1");
const globals = globalThis as typeof globalThis & Record<symbol, unknown>;
let originalMarker: unknown;
let temp: ReturnType<typeof createTestTempDir>;
const keys = [
    "OPENCODE_CONFIG_DIR",
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
    "MAGIC_CONTEXT_STORAGE_DIR",
] as const;
let originalEnv: Array<string | undefined>;
let configDir: string;
let recordPath: string;

beforeEach(() => {
    originalMarker = globals[markerSymbol];
    originalEnv = keys.map((key) => process.env[key]);
    temp = createTestTempDir("own-app-opencode2-");
    [
        process.env.OPENCODE_CONFIG_DIR,
        process.env.XDG_CONFIG_HOME,
        process.env.XDG_DATA_HOME,
        process.env.MAGIC_CONTEXT_STORAGE_DIR,
    ] = keys.map((key) => join(temp.dir, key));
    configDir = process.env.OPENCODE_CONFIG_DIR!;
    const records = join(process.env.XDG_DATA_HOME!, "cortexkit", "setup", "own-apps");
    mkdirSync(records, { recursive: true });
    mkdirSync(configDir);
    recordPath = join(records, "opencode2.json");
});

afterEach(() => {
    _resetHarnessForTesting();
    for (const [i, key] of keys.entries()) {
        const value = originalEnv[i];
        if (value === undefined) delete process.env[key];
        else process.env[key] = value;
    }
    temp.cleanup();
    if (originalMarker === undefined) delete globals[markerSymbol];
    else globals[markerSymbol] = originalMarker;
    delete globals[stepsAsideSymbol];
});

function writeRecord(state: "moving" | "new_plugin") {
    const now = Date.now();
    writeFileSync(
        recordPath,
        JSON.stringify({
            schema: "ck.own-app/v1",
            app: "opencode2",
            state,
            parts: ["magic-context"],
            config_dirs: [configDir],
            since_ms: now,
            ...(state === "moving" && { until_ms: now + 60_000 }),
        }),
    );
}

function fakeHost() {
    const hooks = new Map<
        string,
        (draft: { sessionID: string; result?: unknown }) => Promise<void>
    >();
    const interrupt = mock(async () => ({ interrupted: true }));
    const tools = mock(() => {
        throw new Error("inactive plugin must not register tools");
    });
    const context = {
        location: { directory: temp.dir },
        session: {
            hook: async (name: string, handler: never) => hooks.set(name, handler),
            interrupt,
        },
        tool: { transform: tools },
    } as unknown as V2Context;
    return { context, hooks, interrupt, tools };
}

test("OpenCode 2 without a record keeps the runtime marker and does not install a Setup refusal", async () => {
    const registry = new Map<string, unknown>([["aft", { version: "1.2.3" }]]);
    globals[markerSymbol] = registry;

    const configHome = join(process.env.XDG_CONFIG_HOME!, "cortexkit");
    mkdirSync(configHome, { recursive: true });
    writeFileSync(join(configHome, "magic-context.jsonc"), '{"enabled":false,"auto_update":false}');
    const { context, hooks, interrupt } = fakeHost();
    await (await setup(context))();

    expect(globals[markerSymbol]).toBe(registry);
    expect(registry.get("aft")).toEqual({ version: "1.2.3" });
    expect(registry.get("magic-context")).toEqual({
        version: packageMetadata.version,
    });
    expect(hooks.size).toBe(0);
    expect(interrupt).not.toHaveBeenCalled();
});

test.each([
    ["new_plugin", true],
    ["moving", true],
    ["moving", false],
] as const)("OpenCode 2 %s with compaction=%s starts no runtime", async (state, compaction) => {
    const registry = new Map<string, unknown>();
    globals[markerSymbol] = registry;
    writeRecord(state);
    const configHome = join(process.env.XDG_CONFIG_HOME!, "cortexkit");
    mkdirSync(configHome, { recursive: true });
    writeFileSync(
        join(configHome, "magic-context.jsonc"),
        JSON.stringify({ compaction: { enabled: compaction }, fail_closed_blocking: false }),
    );
    const { context, hooks, interrupt, tools } = fakeHost();
    const timeout = spyOn(globalThis, "setTimeout");
    const interval = spyOn(globalThis, "setInterval");
    try {
        await (await setup(context))();
        expect(timeout).not.toHaveBeenCalled();
        expect(interval).not.toHaveBeenCalled();
    } finally {
        timeout.mockRestore();
        interval.mockRestore();
    }
    expect(tools).not.toHaveBeenCalled();
    expect(registry.has("magic-context")).toBe(false);
    expect(existsSync(join(process.env.MAGIC_CONTEXT_STORAGE_DIR!, "context.db"))).toBe(false);
    if (state === "moving" && compaction) {
        expect([...hooks.keys()]).toEqual(["context", "compaction", "generate"]);
        await expect(hooks.get("generate")?.({ sessionID: "conversation" })).rejects.toThrow(
            "Setup is moving your data",
        );
        expect(interrupt).not.toHaveBeenCalled();
        await hooks.get("context")?.({ sessionID: "conversation" });
        expect(interrupt).toHaveBeenCalledWith({ sessionID: "conversation" });
        const manualCompact = { sessionID: "conversation" };
        await expect(hooks.get("compaction")?.(manualCompact)).rejects.toThrow(
            "Setup is moving your data",
        );
        expect(manualCompact).not.toHaveProperty("result");
    } else {
        expect([...hooks.keys()]).toEqual([]);
    }
    // A second location in the same process does not reopen storage when Setup deletes the file.
    rmSync(recordPath);
    const next = fakeHost();
    await (await setup(next.context))();
    // Only a plugin that is replaced tells the new one so, never one that waits.
    const note = (directory: string) => `@cortexkit/opencode-magic-context\n${directory}`;
    const notes = () => [...((globals[stepsAsideSymbol] as Set<string> | undefined) ?? [])];
    const first = await setup(fakeHost().context);
    const other = fakeHost().context;
    other.location.directory = join(temp.dir, "Other");
    const second = await setup(other);
    expect(notes()).toEqual(
        state === "new_plugin" ? [note(temp.dir), note(join(temp.dir, "Other"))] : [],
    );
    // The same folder a second time, as with a workspace: the last start takes the note back.
    const again = await setup(fakeHost().context);
    await first();
    expect(notes().includes(note(temp.dir))).toBe(state === "new_plugin");
    await again();
    expect(notes()).toEqual(state === "new_plugin" ? [note(join(temp.dir, "Other"))] : []);
    await second();
    expect(notes()).toEqual([]);
    expect([...next.hooks.keys()]).toEqual([...hooks.keys()]);
    expect(registry.has("magic-context")).toBe(false);
});

test("OpenCode 2 holds nothing back during the move for a plugin that is switched off", async () => {
    writeRecord("moving");
    const configHome = join(process.env.XDG_CONFIG_HOME!, "cortexkit");
    mkdirSync(configHome, { recursive: true });
    writeFileSync(join(configHome, "magic-context.jsonc"), '{"enabled":false}');
    const { context, hooks } = fakeHost();
    await (await setup(context))();
    expect([...hooks.keys()]).toEqual([]);
});

test("the OpenCode 1 compatibility callback does not consult the record", async () => {
    writeRecord("moving");
    await (await setup({} as V2Context))();
    expect(getHarness()).toBe("opencode");
    // If the v1 compatibility call read and cached moving, this would not start
    // the v2 marker after removal of the file.
    rmSync(recordPath);
    const configHome = join(process.env.XDG_CONFIG_HOME!, "cortexkit");
    mkdirSync(configHome, { recursive: true });
    writeFileSync(join(configHome, "magic-context.jsonc"), '{"enabled":false,"auto_update":false}');
    globals[markerSymbol] = new Map();
    await (await setup(fakeHost().context))();
    expect(globals[markerSymbol]).toEqual(
        new Map([["magic-context", { version: packageMetadata.version }]]),
    );
});
