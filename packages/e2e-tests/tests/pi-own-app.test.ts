import { expect, test } from "bun:test";
import { existsSync, mkdirSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { MockProvider } from "../src/mock-provider/server";
import { PiRpcClient } from "../src/pi-runner/rpc-client";
import { createPiIsolatedEnv } from "../src/pi-runner/spawn";
import { cleanupE2ETempDir } from "../src/temp-dir";

test.each([
    "new_plugin",
    "moving",
    "none",
] as const)("real Pi honors Setup ownership: %s", async (state) => {
    const env = createPiIsolatedEnv(undefined, "pi");
    const mock = new MockProvider();
    let rpc: PiRpcClient | undefined;
    try {
        if (state !== "none") {
            const records = join(env.dataDir, "cortexkit", "setup", "own-apps");
            mkdirSync(records, { recursive: true });
            const now = Date.now();
            writeFileSync(
                join(records, "pi.json"),
                JSON.stringify({
                    schema: "ck.own-app/v1",
                    app: "pi",
                    state,
                    parts: ["magic-context"],
                    config_dirs: [env.agentDir],
                    since_ms: now,
                    ...(state === "moving" && { until_ms: now + 120_000 }),
                }),
            );
        }
        const provider = await mock.start();
        mock.setDefault({
            text: "Pi provider replied",
            usage: { input_tokens: 100, output_tokens: 10 },
        });
        rpc = new PiRpcClient({ env, host: "pi", mockProviderURL: provider.baseURL });
        await rpc.start();
        const message = "Pi ownership round trip";
        const [end, prompt] = await Promise.all([
            rpc.waitForEvent((event) => event.type === "agent_end", {
                label: "ownership turn end",
            }),
            rpc.sendCommand("prompt", { message }),
        ]);
        expect(prompt.success).toBe(true);
        expect(rpc.getExtensionErrors()).toEqual([]);
        if (state === "moving") {
            expect(mock.requests()).toEqual([]);
            expect(JSON.stringify(end)).not.toContain("Pi provider replied");
        } else {
            const wire = JSON.stringify(mock.requests());
            expect(wire).toContain(message);
            expect(JSON.stringify(end)).toContain("Pi provider replied");
            if (state === "new_plugin")
                expect(wire).not.toMatch(
                    /ctx_(reduce|memory|expand|search|note)|<session-history|<project-docs/,
                );
        }
        if (state !== "none") {
            expect(existsSync(join(env.dataDir, "cortexkit", "magic-context", "context.db"))).toBe(
                false,
            );
        }
    } finally {
        try {
            await rpc?.shutdown();
        } finally {
            try {
                await mock.stop();
            } finally {
                cleanupE2ETempDir(env.baseDir);
            }
        }
    }
}, 60_000);
