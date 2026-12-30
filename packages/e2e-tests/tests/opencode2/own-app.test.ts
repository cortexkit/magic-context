import { expect, test } from "bun:test";
import { existsSync, mkdirSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { OpenCode } from "@opencode/client";
import { isolation, spawnOpencode2 } from "../../src/opencode2-runner/spawn";
import { cleanupE2ETempDir } from "../../src/temp-dir";
import { openTestDb } from "../../src/test-db";
import { idleAfter, observeStorage, storageWatchdog } from "./storage-observations.fixture";

test.each([
    "new_plugin",
    "moving",
    "none",
] as const)("real OpenCode 2 honors Setup ownership: %s", async (state) => {
    const fixture = isolation();
    let host: Awaited<ReturnType<typeof spawnOpencode2>> | undefined;
    try {
        if (state !== "none") {
            const configDir = join(fixture.env.XDG_CONFIG_HOME!, "opencode");
            mkdirSync(configDir, { recursive: true });
            const records = join(fixture.env.XDG_DATA_HOME!, "cortexkit", "setup", "own-apps");
            mkdirSync(records, { recursive: true });
            const now = Date.now();
            writeFileSync(
                join(records, "opencode2.json"),
                JSON.stringify({
                    schema: "ck.own-app/v1",
                    app: "opencode2",
                    state,
                    parts: ["magic-context"],
                    config_dirs: [configDir],
                    since_ms: now,
                    ...(state === "moving" && { until_ms: now + 120_000 }),
                }),
            );
        }
        host = await spawnOpencode2({
            existingIsolation: fixture,
            prepareContextDatabase: false,
            magicContextConfig: { auto_update: false, dreamer: { disable: true } },
        });
        const client = OpenCode.make({
            baseUrl: host.url,
            headers: { authorization: `Basic ${btoa(`opencode:${host.password}`)}` },
        });
        const session = await client.session.create({
            title: "Setup ownership",
            location: { directory: host.cwd },
            model: { providerID: "openai", id: "mock-model" },
        });
        const message = "OpenCode ownership round trip";
        const rows = () => {
            const db = openTestDb(
                join(fixture.env.XDG_DATA_HOME!, "opencode", fixture.env.OPENCODE_DB!),
                { readonly: true },
            );
            try {
                db.exec("PRAGMA busy_timeout = 5000");
                return (
                    db
                        .prepare(
                            "SELECT id, type, data FROM session_message WHERE session_id = ? ORDER BY seq",
                        )
                        .all(session.id) as Array<{ id: string; type: string; data: string }>
                ).map((row) => ({ ...row, data: JSON.parse(row.data) as { outcome?: string } }));
            } finally {
                db.close();
            }
        };
        const idle = await storageWatchdog(host, "ownership turn end", async (signal) => {
            const sent = await client.session.prompt(
                { sessionID: session.id, text: message },
                { signal },
            );
            return observeStorage(signal, () => idleAfter(rows(), sent.id));
        });
        if (state === "moving") {
            expect(idle.data.outcome).toBe("interrupted");
            await expect(
                client.session.generate(
                    { sessionID: session.id, prompt: "A side question during the move" },
                    { signal: AbortSignal.timeout(30_000) },
                ),
            ).rejects.toThrow();
            expect(host.mock.requests()).toEqual([]);
        } else {
            const wire = JSON.stringify(host.mock.requests());
            expect(wire).toContain(message);
            if (state === "new_plugin")
                expect(wire).not.toMatch(
                    /ctx_(reduce|memory|expand|search|note)|<session-history|<project-docs/,
                );
        }
        if (state !== "none") {
            expect(rows().filter((row) => row.type === "synthetic")).toEqual([]);
            expect(existsSync(join(host.env.MAGIC_CONTEXT_STORAGE_DIR!, "context.db"))).toBe(false);
            const notice =
                state === "moving"
                    ? "Setup is moving your data"
                    : "The new CortexKit plugin does this now";
            expect(
                host
                    .pluginLog()
                    .split("\n")
                    .filter((line) => line.includes(notice)),
            ).toHaveLength(1);
        } else {
            // Both OpenCode generations load the same default export. OpenCode 2
            // must select its setup callback, not the OpenCode 1 server callback.
            expect(host.pluginLog()).toContain("@cortexkit/opencode-magic-context v2 setup");
        }
    } finally {
        try {
            await host?.stop();
        } finally {
            cleanupE2ETempDir(fixture.root);
        }
    }
}, 120_000);
