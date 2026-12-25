import { afterEach, expect, it, spyOn } from "bun:test";
import { tmpdir } from "node:os";
import { join } from "node:path";
import {
    insertMemory,
    setMemoryClassification,
} from "../../features/magic-context/memory/storage-memory";
import { closeDatabase, openDatabase } from "../../features/magic-context/storage-db";
import { _resetHarnessForTesting, setHarness } from "../../shared/harness";
import type { Database } from "../../shared/sqlite";
import { cleanupTestTempDir, createTestTempDirFromPath } from "../../shared/test-temp-dir";
import {
    createHistorianMemoryFence,
    readHistorianStartInputs,
    waitForHistorianStartInputs,
} from "./historian-start-inputs";
import { renderHistorianMemoryBlock } from "./inject-compartments";
import * as warmup from "./raw-ordinal-warmup";

const SESSION = "ses-start-inputs";
const SHARED = "Deploys wait for the release manager.";
const restore: Array<() => void> = [];
let folder = "";

afterEach(async () => {
    for (const undo of restore.splice(0)) undo();
    await closeDatabase();
    cleanupTestTempDir(folder);
    _resetHarnessForTesting();
});

/** A workspace of two projects: "git:peer" shares its constraints with "git:own". */
async function workspace(): Promise<Database> {
    await closeDatabase();
    _resetHarnessForTesting();
    setHarness("opencode");
    folder = createTestTempDirFromPath(join(tmpdir(), "mc-start-inputs-"));
    const db = openDatabase(join(folder, "context.db"));
    if (!db) throw new Error("no database");
    db.exec(`INSERT INTO workspaces (id, name, share_categories, created_at, updated_at)
        VALUES (1, 'team', '["CONSTRAINTS"]', 1, 1);
        INSERT INTO workspace_members (workspace_id, project_path, display_name, display_path, added_at)
        VALUES (1, 'git:own', 'Own', '/own', 1), (1, 'git:peer', 'Peer', '/peer', 1);`);
    return db;
}

it("holds a withdrawn memory against a model only if that model has seen it", async () => {
    const db = await workspace();
    const memory = insertMemory(db, {
        projectPath: "git:peer",
        category: "CONSTRAINTS",
        content: SHARED,
    });
    setMemoryClassification(db, memory.id, { shareable: true, importance: 90 });
    const inputs = readHistorianStartInputs(db, SESSION, { projectPath: "git:own" });
    const block = renderHistorianMemoryBlock(inputs.memories) ?? "";
    const prepare = createHistorianMemoryFence(
        db,
        "git:own",
        inputs,
        inputs.memories.length,
        block,
    );
    if (!prepare) throw new Error("no check for a peer memory");
    expect(prepare()).toContain(SHARED);

    db.prepare("UPDATE memories SET shareable = 0 WHERE id = ?").run(memory.id);
    // The child that was sent the memory may not go on.
    expect(() => prepare(true)).toThrow("visibility changed");
    // A fallback model's new child starts without it, and may be retried.
    expect(prepare(false)).not.toContain(SHARED);
    expect(prepare(true)).not.toContain(SHARED);
});

it("tells a worker that never answered from a wait that somebody ended", async () => {
    const db = await workspace();
    const worker = spyOn(warmup, "runSessionWarmupWorker").mockImplementation(
        () => new Promise(() => {}),
    );
    const never = new AbortController();
    const timeout = spyOn(AbortSignal, "timeout").mockReturnValue(never.signal);
    restore.push(
        () => worker.mockRestore(),
        () => timeout.mockRestore(),
    );
    const query = { projectPath: "git:own" };

    const somebody = new AbortController();
    const ended = waitForHistorianStartInputs(db, SESSION, query, somebody.signal);
    somebody.abort();
    expect(await ended).toEqual({ failure: "stopped" });

    const late = waitForHistorianStartInputs(db, SESSION, query);
    never.abort(new DOMException("too late", "TimeoutError"));
    expect(await late).toEqual({ failure: "no-result" });
});
