import { expect } from "bun:test";
import { hostTest } from "../src/host-test";
import { insertMemory } from "../../plugin/src/features/magic-context/memory/storage-memory";
import { Database } from "../../plugin/src/shared/sqlite";
import { TestHarness } from "../src/harness";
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
} from "./dreamer-curate-support";
import {
    assertIsolatedStores,
    MOCK_USAGE,
    projectIdentity,
    startDream,
} from "./dreamer-timeout-support";

async function witness(agentAllowsAll: boolean): Promise<void> {
    const h = await TestHarness.create({
        magicContextConfig: { embedding: { provider: "off" }, dreamer: curateOnly },
        ...(agentAllowsAll
            ? { openCodeConfigExtra: { agent: { build: { permission: { "*": "allow" } } } } }
            : {}),
    });
    let db: Database | undefined;
    try {
        assertIsolatedStores(h);
        const session = await h.createSession();
        await h.sendPrompt(session, PRIMARY_MARKER);
        // The build agent's allow-all still exposes the older list tool.
        capturePrimaryTools(h.requests(), agentAllowsAll);

        const projectPath = projectIdentity(h);
        db = new Database(h.contextDbPath());
        db.exec("PRAGMA busy_timeout=10000");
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
        h.mock.addMatcher((body) => {
            if (!isCurateRequest(body)) return null;
            if (sent || !successorSchema(body)?.properties?.superseded_by) {
                return { text: "Curate inspection complete.", usage: MOCK_USAGE };
            }
            sent = true;
            return {
                content: [
                    {
                        type: "tool_use",
                        id: "toolu_curate_archive",
                        name: CURATE_TOOL,
                        input: {
                            action: "archive",
                            ids: [source.id],
                            content: "",
                            category: CATEGORY,
                            superseded_by: survivor.id,
                        },
                    },
                ],
                stop_reason: "tool_use",
                usage: MOCK_USAGE,
            };
        });
        await startDream(h, session, "curate");
        assertIsolatedStores(h);
        captureChildTools(h.requests());
        assertCurateTools(h.requests());
        expect(
            db
                .prepare("SELECT status, superseded_by_memory_id FROM memories WHERE id = ?")
                .get(source.id),
        ).toEqual({
            status: "archived",
            superseded_by_memory_id: survivor.id,
        });
        const run = db
            .prepare(
                "SELECT tasks_json FROM dream_runs WHERE project_path = ? ORDER BY id DESC LIMIT 1",
            )
            .get(projectPath) as { tasks_json: string };
        expect(JSON.parse(run.tasks_json)).toEqual(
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
        await h.dispose();
    }
}

hostTest(
    "OpenCode 1 Curate names a survivor using the advertised dreamer tool",
    () => witness(false),
    60_000,
);
hostTest(
    "OpenCode 1 keeps Curate private when the build agent allows all tools",
    () => witness(true),
    60_000,
);
