import { expect, test } from "bun:test";
import { mkdirSync, readFileSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { createTestTempDir } from "@magic-context/core/shared/test-temp-dir";
import { readCliOwnAppState, reportOwnAppState } from "./own-app-state";

test("doctor reports one read-only ownership line for an installed app with a valid record", () => {
    const root = createTestTempDir("own-app-doctor-");
    const keys = ["OPENCODE_CONFIG_DIR", "PI_CODING_AGENT_DIR", "XDG_DATA_HOME"] as const;
    const previous = keys.map((key) => process.env[key]);
    try {
        for (const key of keys) {
            const dir = join(root.dir, key);
            mkdirSync(dir);
            process.env[key] = dir;
        }
        const records = join(process.env.XDG_DATA_HOME!, "cortexkit", "setup", "own-apps");
        mkdirSync(records, { recursive: true });
        const lines: string[] = [];
        const info = (message: string) => lines.push(message);
        const now = Date.now();
        const piRecord = JSON.stringify({
            schema: "ck.own-app/v1",
            app: "pi",
            state: "moving",
            parts: ["magic-context"],
            config_dirs: [process.env.PI_CODING_AGENT_DIR],
            since_ms: now,
            until_ms: now + 60_000,
        });
        const openCodeRecord = JSON.stringify({
            schema: "ck.own-app/v1",
            app: "opencode2",
            state: "new_plugin",
            parts: ["magic-context"],
            config_dirs: [process.env.OPENCODE_CONFIG_DIR],
            since_ms: now,
        });
        const piPath = join(records, "pi.json");
        const openCodePath = join(records, "opencode2.json");
        reportOwnAppState("opencode2", readCliOwnAppState("opencode2"), info);
        writeFileSync(piPath, piRecord);
        writeFileSync(openCodePath, openCodeRecord);
        reportOwnAppState("pi", readCliOwnAppState("pi"), info);
        reportOwnAppState("opencode2", readCliOwnAppState("opencode2"), info);
        expect(lines).toEqual([
            "Pi CortexKit Setup state: moving",
            "OpenCode 2 CortexKit Setup state: new_plugin",
        ]);
        expect(readFileSync(piPath, "utf8")).toBe(piRecord);
        expect(readFileSync(openCodePath, "utf8")).toBe(openCodeRecord);
    } finally {
        for (const [i, key] of keys.entries()) {
            const value = previous[i];
            if (value === undefined) delete process.env[key];
            else process.env[key] = value;
        }
        root.cleanup();
    }
});
