import { afterEach, beforeEach, expect, test } from "bun:test";
import { mkdirSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import packageMetadata from "../package.json";
import { _resetHarnessForTesting, setHarness } from "./shared/harness";
import { createTestTempDir } from "./shared/test-temp-dir";

const markerSymbol = Symbol.for("cortexkit.standalone-plugins");
const globals = globalThis as typeof globalThis & Record<symbol, unknown>;
let originalMarker: unknown;

beforeEach(() => {
    originalMarker = globals[markerSymbol];
});

afterEach(() => {
    _resetHarnessForTesting();
    if (originalMarker === undefined) delete globals[markerSymbol];
    else globals[markerSymbol] = originalMarker;
});

test("starting the OpenCode 1 server still registers Magic Context beside a valid OpenCode 2 record", async () => {
    const registry = new Map<string, unknown>([["aft", { version: "1.2.3" }]]);
    globals[markerSymbol] = registry;

    const root = createTestTempDir("own-app-opencode1-");
    const oldData = process.env.XDG_DATA_HOME;
    const oldConfig = process.env.OPENCODE_CONFIG_DIR;
    try {
        const config = join(root.dir, "config");
        const records = join(root.dir, "cortexkit", "setup", "own-apps");
        mkdirSync(config);
        mkdirSync(records, { recursive: true });
        writeFileSync(
            join(records, "opencode2.json"),
            JSON.stringify({
                schema: "ck.own-app/v1",
                app: "opencode2",
                state: "new_plugin",
                parts: ["magic-context"],
                config_dirs: [config],
                since_ms: Date.now(),
            }),
        );
        process.env.XDG_DATA_HOME = root.dir;
        process.env.OPENCODE_CONFIG_DIR = config;
        const { default: plugin } = await import("./index");
        // Stop startup before normal runtime work. Only the v1 callback, not the
        // shared entry's import or the v2 callback, can have supplied the marker.
        expect(registry.has("magic-context")).toBe(false);
        setHarness("opencode2");
        await expect(plugin.server({} as never)).rejects.toThrow("harness already locked");
    } finally {
        if (oldData === undefined) delete process.env.XDG_DATA_HOME;
        else process.env.XDG_DATA_HOME = oldData;
        if (oldConfig === undefined) delete process.env.OPENCODE_CONFIG_DIR;
        else process.env.OPENCODE_CONFIG_DIR = oldConfig;
        root.cleanup();
    }

    expect(globals[markerSymbol]).toBe(registry);
    expect(registry.get("aft")).toEqual({ version: "1.2.3" });
    expect(registry.get("magic-context")).toEqual({
        version: packageMetadata.version,
    });
});
