import { expect, spyOn, test } from "bun:test";
import { resolveProjectIdentityForSession } from "../../features/magic-context/memory/project-identity";
import { insertMemory } from "../../features/magic-context/memory/storage-memory";
import { getVisibleMemoryIds } from "../../hooks/magic-context/inject-compartments";
import * as models from "../../shared/models-dev-cache";
import { drainLastGoodSaves, oc2ContextFixture } from "./__tests__/oc2-context.fixture";

test("a memory counts as visible only when the request carries it", async () => {
    const f = await oc2ContextFixture(17200, {
        area: "visible-memory-ids",
        temporal: false,
        cacheTtl: "never",
        configOverrides: { memory: { enabled: true, git_commit_indexing: { enabled: false } } },
    });
    let window = 1_000_000;
    const limit = spyOn(models, "getSdkContextLimit").mockImplementation(() => window);
    const visible = () => [...(getVisibleMemoryIds(f.db, f.session) ?? [])];
    try {
        const { directory } = f.raw
            .prepare("SELECT directory FROM session_v2 WHERE id = ?")
            .get(f.session) as { directory: string };
        const projectPath = resolveProjectIdentityForSession(directory);
        if (!projectPath) throw new Error("the fixture has no project identity");

        // The project has no memory yet, so the first request renders no block.
        await f.pass();
        expect(visible()).toEqual([]);
        await drainLastGoodSaves();
        const memory = insertMemory(f.db, {
            projectPath,
            category: "PROJECT_RULES",
            content: "The boat is blue.",
        });

        // A pass that must not rewrite the request keeps the memory out of it.
        // ctx_search hides visible memories, so it would hide this text too.
        for (const restart of [false, true]) {
            if (restart) await f.restart();
            f.respond();
            f.user("Which color has the boat?", 500);
            const held = await f.pass();
            expect(held.logs.join("\n")).toContain("rewrite permission: allowed=false");
            expect(held.bytes).not.toContain("The boat is blue.");
            expect(visible()).toEqual([]);
            await drainLastGoodSaves();
        }

        // The smaller window folds the history, and the new block has the memory.
        window = 500_000;
        const folded = await f.pass();
        expect(folded.bytes).toContain("The boat is blue.");
        expect(visible()).toEqual([memory.id]);
    } finally {
        limit.mockRestore();
        await f.cleanup();
    }
}, 60000);
