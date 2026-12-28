import { expect, test } from "bun:test";
import { mkdirSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { openTestDatabase } from "../../../shared/test-db";
import { createTestTempDir } from "../../../shared/test-temp-dir";
import { resolveProjectIdentity } from "./project-identity";
import { getMemoryById, insertMemory } from "./storage-memory";

test("the standalone backfill skips an edited memory and saves the unchanged batch member", async () => {
    const root = createTestTempDir("backfill-script-");
    const home = join(root.dir, "home");
    const config = join(root.dir, "config");
    const project = join(root.dir, "project");
    const data = join(root.dir, "data");
    const storage = join(data, "cortexkit", "magic-context");
    for (const dir of [home, join(config, "cortexkit"), storage, project])
        mkdirSync(dir, { recursive: true });
    writeFileSync(
        join(config, "cortexkit", "magic-context.jsonc"),
        JSON.stringify({ embedding: { provider: "local" }, memory: { enabled: true } }),
    );
    const dbPath = join(storage, "context.db");
    const db = await openTestDatabase(dbPath);
    try {
        const projectPath = resolveProjectIdentity(project);
        const changed = insertMemory(db, {
            projectPath,
            category: "ARCHITECTURE_DECISIONS",
            content: "Keep the old parser.",
        });
        const unchanged = insertMemory(db, {
            projectPath,
            category: "ARCHITECTURE_DECISIONS",
            content: "The terminal uses ANSI colors.",
        });
        const module = (relative: string) =>
            JSON.stringify(new URL(relative, import.meta.url).href);
        const corrected = "Use the replacement parser.";
        const childScript = `
            import { _setTestProviderFactoryForProject } from ${module("../project-embedding-registry.ts")};
            import { Database } from ${module("../../../shared/sqlite.ts")};
            import { computeNormalizedHash } from ${module("./normalize-hash.ts")};
            import { updateMemoryContent } from ${module("./storage-memory.ts")};
            _setTestProviderFactoryForProject(() => ({
                modelId: "fixture", initialize: async () => true, isLoaded: () => true,
                embed: async () => null, dispose: async () => {},
                embedBatch: async (texts) => {
                    if (!texts.includes(${JSON.stringify(changed.content)})) throw Error("Missing old input");
                    const editor = new Database(${JSON.stringify(dbPath)});
                    try {
                        const content = ${JSON.stringify(corrected)};
                        updateMemoryContent(editor, ${changed.id}, content, computeNormalizedHash(content));
                    } finally { editor.close(); }
                    return texts.map(() => new Float32Array([0, 1]));
                },
            }));
            await import(${module("../../../../scripts/backfill-embeddings.ts")});
        `;
        const child = Bun.spawn([process.execPath, "-e", childScript], {
            cwd: project,
            env: {
                PATH: process.env.PATH,
                HOME: home,
                USERPROFILE: home,
                XDG_CONFIG_HOME: config,
                XDG_DATA_HOME: data,
                MAGIC_CONTEXT_TEST_DATA_DIR: data,
                MAGIC_CONTEXT_LOG_PATH: join(root.dir, "plugin.log"),
            },
            stdout: "pipe",
            stderr: "pipe",
            windowsHide: true,
        });
        const [status, stdout, stderr] = await Promise.all([
            child.exited,
            new Response(child.stdout).text(),
            new Response(child.stderr).text(),
        ]);
        expect(status).toBe(0);
        expect(getMemoryById(db, changed.id)?.content).toBe(corrected);
        expect(db.prepare("SELECT memory_id FROM memory_embeddings").all()).toEqual([
            { memory_id: unchanged.id },
        ]);
        expect(stdout).toContain("1 embeddings saved, 1 failures");
        expect(stderr).toContain(`Skipped memory ${changed.id}: content changed while embedding`);
    } finally {
        db.close();
        root.cleanup();
    }
});
