import { expect, test } from "bun:test";
import { execFileSync } from "node:child_process";
import { join } from "node:path";
import { OpenCode } from "@opencode/client";
import { resolveProjectIdentityForSession } from "../../../plugin/src/features/magic-context/memory/project-identity";
import { insertMemory } from "../../../plugin/src/features/magic-context/memory/storage-memory";
import { Database } from "../../../plugin/src/shared/sqlite";
import { spawnOpencode2, waitForPluginActive } from "../../src/opencode2-runner/spawn";
import {
    assertCurateTools,
    captureChildTools,
    capturePrimaryTools,
    CATEGORY,
    CURATE_TOOL,
    curateOnly,
    isCurateRequest,
    PRIMARY_MARKER,
    successorSchema,
} from "../dreamer-curate-support";

test("OpenCode 2 Curate names a survivor using the advertised dreamer tool", async () => {
    const host = await spawnOpencode2({
        magicContextPlugin: process.env.MC_E2E_CURATE_OC2_PLUGIN,
        compactionAuto: false,
        magicContextConfig: { embedding: { provider: "off" }, dreamer: curateOnly },
    });
    let db: Database | undefined;
    function assertIsolatedStores(): void {
        const opened = execFileSync("lsof", ["-Fn", "-p", String(host.pid)], { encoding: "utf8" });
        const paths = opened
            .split("\n")
            .filter((line) => /^n.*\.db(?:-wal|-shm)?$/.test(line))
            .map((line) => line.slice(1));
        expect(paths.length).toBeGreaterThan(0);
        expect(paths.every((path) => path.startsWith(`${host.root}/`))).toBe(true);
        console.log(`[isolation] host pid ${host.pid} db files: ${[...new Set(paths)].join(", ")}`);
    }
    try {
        const client = OpenCode.make({
            baseUrl: host.url,
            headers: { authorization: `Basic ${btoa(`opencode:${host.password}`)}` },
        });
        await waitForPluginActive(client, host.cwd);
        assertIsolatedStores();
        const session = await client.session.create({
            title: "Curate fixture",
            location: { directory: host.cwd },
            model: { providerID: "openai", id: "mock-model" },
        });
        await client.session.prompt({ sessionID: session.id, text: PRIMARY_MARKER });
        await client.session.wait(
            { sessionID: session.id },
            { signal: AbortSignal.timeout(20_000) },
        );
        capturePrimaryTools(host.mock.requests());

        db = new Database(join(host.env.MAGIC_CONTEXT_STORAGE_DIR!, "context.db"));
        db.exec("PRAGMA busy_timeout=10000");
        const projectPath = resolveProjectIdentityForSession(host.cwd)!;
        const source = insertMemory(db, {
            projectPath,
            category: CATEGORY,
            content: "The loader starts the registry.",
        });
        const survivor = insertMemory(db, {
            projectPath,
            category: CATEGORY,
            content: "The loader validates and starts the registry.",
        });
        let sent = false;
        host.mock.addMatcher((body) => {
            if (!isCurateRequest(body)) return null;
            const usage = { input_tokens: 100, output_tokens: 10 };
            if (sent || !successorSchema(body)?.properties?.superseded_by)
                return { text: "Curate inspection complete.", usage };
            sent = true;
            return {
                openaiOutput: [
                    {
                        type: "function_call",
                        id: "fc_curate_archive",
                        call_id: "call_curate_archive",
                        name: CURATE_TOOL,
                        arguments: JSON.stringify({
                            action: "archive",
                            ids: [source.id],
                            content: "",
                            category: CATEGORY,
                            superseded_by: survivor.id,
                        }),
                    },
                ],
                usage,
            };
        });
        await client.session.command({ sessionID: session.id, name: "ctx-dream", text: "curate" });
        const query = db.prepare(
            "SELECT tasks_json FROM dream_runs WHERE project_path = ? ORDER BY id DESC LIMIT 1",
        );
        const deadline = Date.now() + 20_000;
        let run: { tasks_json: string } | null;
        while (
            !(run = query.get(projectPath) as { tasks_json: string } | null) &&
            Date.now() < deadline
        )
            await Bun.sleep(25);
        assertIsolatedStores();
        captureChildTools(host.mock.requests());
        assertCurateTools(host.mock.requests());
        expect(
            db
                .prepare("SELECT status, superseded_by_memory_id FROM memories WHERE id = ?")
                .get(source.id),
        ).toEqual({
            status: "archived",
            superseded_by_memory_id: survivor.id,
        });
        expect(JSON.parse(run?.tasks_json ?? "[]")).toEqual(
            expect.arrayContaining([
                expect.objectContaining({
                    name: "curate",
                    status: "completed",
                    progress: expect.stringContaining("1 memory operation applied (archive)"),
                }),
            ]),
        );
    } finally {
        db?.close();
        await host.stop();
    }
}, 60_000);
