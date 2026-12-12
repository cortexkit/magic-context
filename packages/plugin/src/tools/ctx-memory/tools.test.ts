import { afterEach, beforeEach, describe, expect, it, spyOn } from "bun:test";
import { readFileSync, rmSync } from "node:fs";
import { homedir, tmpdir } from "node:os";
import { join } from "node:path";
import { tool } from "@opencode-ai/plugin";
import { DREAMER_AGENT } from "../../agents/dreamer";
import {
    computeNormalizedHash,
    getMemoriesByProject,
    getMemoryById,
    getMemoryMutationsForRender,
    getMemoryVerifications,
    getProjectState,
    getUnclassifiedMemoryIds,
    insertMemory,
    insertMemoryIdempotent,
    normalizeStoredProjectPath,
    recordMemoryMapping,
    setMemoryClassification,
} from "../../features/magic-context";
import {
    parseCurateSafetyRefusal,
    takeCurateSafetyRefusalCount,
} from "../../features/magic-context/dreamer/curate-memory-safety";
import { writeTaskStateJson } from "../../features/magic-context/dreamer/storage-task-schedule";
import { V2_MEMORY_CATEGORIES } from "../../features/magic-context/memory/constants";
import {
    _resetProjectEmbeddingRegistryForTests,
    _setTestProviderFactoryForProject,
    type ProjectEmbeddingRegistrationSnapshot,
    registerProjectEmbedding,
} from "../../features/magic-context/memory/embedding";
import type {
    EmbeddingProvider,
    EmbeddingPurpose,
} from "../../features/magic-context/memory/embedding-provider";
import { resolveProjectIdentityForSession } from "../../features/magic-context/memory/project-identity";
import { getMemoriesForList } from "../../features/magic-context/memory/storage-memory";
import * as memoryEmbeddings from "../../features/magic-context/memory/storage-memory-embeddings";
import { unifiedSearch } from "../../features/magic-context/search";
import {
    applyWorkline,
    applyWorkline,
    createWorklineVisibility,
    resolveBoundWorkline,
    setWorklineStorePathForTests,
    setWorklineStorePathForTests,
} from "../../features/magic-context/session-worklines";
import { handleUntrustedLoad } from "../../plugin/embedding-bootstrap-helpers";
import { Database } from "../../shared/sqlite";
import { closeQuietly } from "../../shared/sqlite-helpers";
import { createTestTempDirFromPath } from "../../shared/test-temp-dir";

const { createCtxMemoryListTools, createCtxMemoryTools, createDreamerMemoryTools } = await import(
    "./tools"
);

function createTestDb(dbPath = ":memory:"): Database {
    const db = new Database(dbPath);
    db.exec(`
        CREATE TABLE IF NOT EXISTS authority_managed (
            project_path TEXT PRIMARY KEY,
            context_store_uuid TEXT NOT NULL,
            marked_at INTEGER NOT NULL
        );

        CREATE TABLE IF NOT EXISTS memories
        (
            id                      INTEGER PRIMARY KEY AUTOINCREMENT,
            project_path            TEXT    NOT NULL,
            category                TEXT    NOT NULL,
            content                 TEXT    NOT NULL,
            normalized_hash         TEXT    NOT NULL,
            importance              INTEGER NOT NULL DEFAULT 50,
            scope                   TEXT    NOT NULL DEFAULT 'project',
            shareable               INTEGER NOT NULL DEFAULT 0,
            source_session_id       TEXT,
            source_type             TEXT    DEFAULT 'historian',
            seen_count              INTEGER DEFAULT 1,
            retrieval_count         INTEGER DEFAULT 0,
            first_seen_at           INTEGER NOT NULL,
            created_at              INTEGER NOT NULL,
            updated_at              INTEGER NOT NULL,
            last_seen_at            INTEGER NOT NULL,
            last_retrieved_at       INTEGER,
            status                  TEXT    DEFAULT 'active',
            expires_at              INTEGER,
            verification_status     TEXT    DEFAULT 'unverified',
            verified_at             INTEGER,
            classified_at           INTEGER,
            superseded_by_memory_id INTEGER,
            merged_from             TEXT,
            metadata_json           TEXT,
            UNIQUE (project_path, category, normalized_hash)
        );

        CREATE TABLE IF NOT EXISTS memory_embeddings
        (
            memory_id INTEGER NOT NULL REFERENCES memories (id) ON DELETE CASCADE,
            embedding BLOB NOT NULL,
            model_id  TEXT NOT NULL,
            PRIMARY KEY (memory_id, model_id)
        );

        CREATE TABLE IF NOT EXISTS embedding_identity_active (
            project_path   TEXT NOT NULL,
            scope          TEXT NOT NULL,
            model_id       TEXT NOT NULL,
            last_active_at INTEGER NOT NULL,
            PRIMARY KEY (project_path, scope, model_id)
        );

        CREATE TABLE IF NOT EXISTS session_projects (
            session_id   TEXT NOT NULL,
            harness      TEXT NOT NULL DEFAULT 'opencode',
            project_path TEXT NOT NULL,
            updated_at   INTEGER NOT NULL,
            PRIMARY KEY (session_id, harness)
        );

        CREATE TABLE IF NOT EXISTS compartment_chunk_embeddings (
            id             INTEGER PRIMARY KEY AUTOINCREMENT,
            compartment_id INTEGER NOT NULL,
            session_id     TEXT NOT NULL,
            project_path   TEXT NOT NULL,
            harness        TEXT NOT NULL DEFAULT 'opencode',
            window_index   INTEGER NOT NULL DEFAULT 0,
            start_ordinal  INTEGER NOT NULL DEFAULT 0,
            end_ordinal    INTEGER NOT NULL DEFAULT 0,
            chunk_hash     TEXT NOT NULL DEFAULT '',
            model_id       TEXT NOT NULL DEFAULT '',
            dims           INTEGER NOT NULL DEFAULT 0,
            vector         BLOB NOT NULL DEFAULT X'',
            created_at     INTEGER NOT NULL DEFAULT 0
        );

        CREATE TABLE IF NOT EXISTS memory_verifications (
            memory_id INTEGER NOT NULL REFERENCES memories(id) ON DELETE CASCADE,
            file_path TEXT NOT NULL,
            verified_at INTEGER NOT NULL,
            mapped_at INTEGER NOT NULL DEFAULT 0,
            mapping_origin TEXT NOT NULL DEFAULT 'mapper',
            PRIMARY KEY (memory_id, file_path)
        );
        CREATE INDEX IF NOT EXISTS idx_memory_verifications_memory ON memory_verifications(memory_id);

        CREATE TABLE IF NOT EXISTS task_schedule_state (
            project_path TEXT NOT NULL,
            task TEXT NOT NULL,
            last_run_at INTEGER,
            next_due_at INTEGER,
            schedule TEXT,
            last_status TEXT,
            last_error TEXT,
            retry_count INTEGER NOT NULL DEFAULT 0,
            last_checked_commit TEXT,
            last_broad_run_at INTEGER,
            retrospective_watermark_ms INTEGER,
            PRIMARY KEY(project_path, task)
        );

        CREATE TABLE IF NOT EXISTS project_state
        (
            project_path                 TEXT PRIMARY KEY,
            project_memory_epoch         INTEGER NOT NULL DEFAULT 0,
            project_user_profile_version INTEGER NOT NULL DEFAULT 0,
            updated_at                   INTEGER NOT NULL
        );

        CREATE TABLE IF NOT EXISTS memory_mutation_log
        (
            id               INTEGER PRIMARY KEY AUTOINCREMENT,
            project_path     TEXT NOT NULL,
            mutation_type    TEXT NOT NULL,
            target_memory_id INTEGER NOT NULL,
            superseded_by_id INTEGER,
            category         TEXT,
            new_content      TEXT,
            queued_at        INTEGER NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_memory_mutation_log_project
            ON memory_mutation_log(project_path, id);

        CREATE TABLE IF NOT EXISTS workspaces (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            name TEXT NOT NULL UNIQUE,
            created_at INTEGER NOT NULL,
            updated_at INTEGER NOT NULL,
            share_categories TEXT
        );

        CREATE TABLE IF NOT EXISTS workspace_members (
            workspace_id INTEGER NOT NULL REFERENCES workspaces(id) ON DELETE CASCADE,
            project_path TEXT NOT NULL,
            display_name TEXT NOT NULL,
            display_path TEXT NOT NULL,
            added_at INTEGER NOT NULL,
            PRIMARY KEY (workspace_id, project_path)
        );
        CREATE UNIQUE INDEX IF NOT EXISTS idx_workspace_member_unique ON workspace_members(project_path);
        CREATE UNIQUE INDEX IF NOT EXISTS idx_workspace_member_name ON workspace_members(workspace_id, display_name);

        CREATE TABLE IF NOT EXISTS v22_identity_rekey_map (
            old_project_path TEXT PRIMARY KEY,
            new_project_path TEXT NOT NULL,
            rekeyed_at INTEGER NOT NULL
        );

        CREATE TABLE IF NOT EXISTS mirror_identity (
            domain TEXT NOT NULL,
            module_project TEXT NOT NULL,
            module_row_id INTEGER NOT NULL,
            context_row_id INTEGER NOT NULL,
            PRIMARY KEY (domain, module_project, module_row_id)
        );

        CREATE
        VIRTUAL
        TABLE IF
        NOT EXISTS memories_fts USING fts5(
      content,
      category,
      content='memories',
      content_rowid='id',
      tokenize='porter unicode61'
    );

        CREATE TRIGGER IF NOT EXISTS memories_ai AFTER INSERT ON memories BEGIN
        INSERT INTO memories_fts(rowid, content, category)
        VALUES (new.id, new.content, new.category);
        END;

        CREATE TRIGGER IF NOT EXISTS memories_ad AFTER DELETE ON memories BEGIN
        INSERT INTO memories_fts(memories_fts, rowid, content, category)
        VALUES ('delete', old.id, old.content, old.category);
        END;

        CREATE TRIGGER IF NOT EXISTS memories_au AFTER UPDATE ON memories BEGIN
        INSERT INTO memories_fts(memories_fts, rowid, content, category)
        VALUES ('delete', old.id, old.content, old.category);
        INSERT INTO memories_fts(rowid, content, category)
        VALUES (new.id, new.content, new.category);
        END;
    `);
    return db;
}

it("bounded memory lists preserve full-reader ordering, legacy categories and invalid-row filtering", () => {
    const db = createTestDb();
    try {
        for (let i = 0; i < 30; i++)
            insertMemory(db, {
                projectPath: "list-project",
                category: i % 2 ? "ARCHITECTURE_DECISIONS" : "ARCHITECTURE",
                content: `claim ${i}`,
            });
        const bad = insertMemory(db, {
            projectPath: "list-project",
            category: "ARCHITECTURE",
            content: "invalid first row",
        });
        db.prepare("UPDATE memories SET source_type = 'unknown', updated_at = ? WHERE id = ?").run(
            Date.now() + 10000,
            bad.id,
        );
        for (const categories of [
            null,
            ["ARCHITECTURE"],
            ["ARCHITECTURE", "ARCHITECTURE_DECISIONS"],
            ["missing"],
        ]) {
            const expected = getMemoriesByProject(db, "list-project")
                .filter((m) => categories === null || categories.includes(m.category))
                .slice(0, 10);
            expect(getMemoriesForList(db, "list-project", categories, 10)).toEqual(expected);
        }
    } finally {
        db.close();
    }
});

const toolContext = (sessionID = "ses-memory", agent = "general") =>
    ({ sessionID, agent, directory: "/repo/project" }) as never;

const dreamerToolContext = (directory: string, sessionID = "ses-dream") =>
    ({ sessionID, agent: DREAMER_AGENT, directory }) as never;

function observeEmbeddingWrite(db: Database) {
    const finished = Promise.withResolvers<boolean>();
    const save = memoryEmbeddings.saveEmbeddingIfHashMatches;
    const spy = spyOn(memoryEmbeddings, "saveEmbeddingIfHashMatches").mockImplementation(
        (...args) => {
            const saved = save(...args);
            if (args[0] === db) finished.resolve(saved);
            return saved;
        },
    );
    return { finished: finished.promise, stop: () => spy.mockRestore() };
}

function getProjectMemoryEpoch(db: Database, projectPath: string): number {
    return getProjectState(db, normalizeStoredProjectPath(projectPath))?.projectMemoryEpoch ?? 0;
}

function getMutationRows(db: Database, projectPath: string, renderedMemoryIds: number[]) {
    return getMemoryMutationsForRender(
        db,
        normalizeStoredProjectPath(projectPath),
        0,
        renderedMemoryIds,
    );
}

function installTestEmbeddingProvider(
    embedImpl: (text: string) => Promise<Float32Array | null>,
): void {
    _setTestProviderFactoryForProject(
        () =>
            ({
                modelId: "test-provider-model",
                initialize: async () => true,
                embed: async (text: string, _signal?: AbortSignal, _purpose?: EmbeddingPurpose) => {
                    const vector = await embedImpl(text);
                    return vector ?? new Float32Array();
                },
                embedBatch: async (
                    texts: string[],
                    _signal?: AbortSignal,
                    _purpose?: EmbeddingPurpose,
                ) => {
                    const vectors: Float32Array[] = [];
                    for (const text of texts) {
                        vectors.push((await embedImpl(text)) ?? new Float32Array());
                    }
                    return vectors;
                },
                dispose: async () => {},
                isLoaded: () => true,
            }) satisfies EmbeddingProvider,
    );
}

/**
 * Record the host<->module row mapping the Rust mirror would have written.
 *
 * Under module authority the facade only forwards ids it can address, so a
 * fixture that wants a module round trip has to look mirrored.
 */
function _mirrorMemoryId(
    db: Database,
    hostId: number,
    moduleRowId: number,
    projectPath = "/repo/project",
): number {
    db.prepare(
        "INSERT INTO mirror_identity(domain, module_project, module_row_id, context_row_id) VALUES ('memories', ?, ?, ?)",
    ).run(projectPath, moduleRowId, hostId);
    return hostId;
}

function registerMemoryEmbeddingsForProject(
    db: Database,
    projectPath = "/repo/project",
): ProjectEmbeddingRegistrationSnapshot {
    const snapshot = registerProjectEmbedding(
        db,
        projectPath,
        { provider: "local", model: "mock-model" },
        { memoryEnabled: true, gitCommitEnabled: false },
        projectPath,
    );
    const normalizedProjectPath = normalizeStoredProjectPath(projectPath);
    if (normalizedProjectPath !== projectPath) {
        registerProjectEmbedding(
            db,
            normalizedProjectPath,
            { provider: "local", model: "mock-model" },
            { memoryEnabled: true, gitCommitEnabled: false },
            projectPath,
        );
    }
    return snapshot;
}

describe("createCtxMemoryTools", () => {
    let db: Database;
    let tools: ReturnType<typeof createCtxMemoryTools>;
    let listTools: ReturnType<typeof createCtxMemoryListTools>;

    beforeEach(() => {
        _resetProjectEmbeddingRegistryForTests();
        _setTestProviderFactoryForProject(null);
        db = createTestDb();
        const deps = {
            db,
            resolveProjectPath: () => "/repo/project",
            memoryEnabled: true,
            embeddingEnabled: false,
        };
        tools = createCtxMemoryTools(deps);
        listTools = createCtxMemoryListTools(deps);
    });

    afterEach(() => {
        closeQuietly(db);
        _setTestProviderFactoryForProject(null);
        _resetProjectEmbeddingRegistryForTests();
    });

    it("names the invalid embedding field when an untrusted first load disables memory", async () => {
        handleUntrustedLoad(db, "/repo/project", "/repo/project", {
            config: { embedding: { provider: "off" } },
            loadOutcome: "schema-recovery",
            sources: { userConfig: "ok", projectConfig: "ok" },
            substitutionFailures: [],
            recoveredTopLevelKeys: ["embedding"],
            recoveredFieldPaths: ["embedding.model", "embedding.endpoint"],
        });
        const result = await tools.ctx_memory.execute(
            { action: "get", ids: [1] },
            toolContext("ses-dream", DREAMER_AGENT),
        );
        expect(result).toBe(
            "Cross-session memory is off for this project because magic-context.jsonc has invalid embedding or project identity settings: embedding.endpoint, embedding.model.",
        );
    });

    it("writes and reads a memory through an opted-in home session identity", async () => {
        const homeIdentity = resolveProjectIdentityForSession(homedir(), true);
        expect(homeIdentity).toBeDefined();
        const homeTools = createCtxMemoryTools({
            db,
            resolveProjectPath: (directory) => resolveProjectIdentityForSession(directory, true),
            memoryEnabled: true,
            embeddingEnabled: false,
        });
        const homeContext = { ...toolContext(), directory: homedir() } as never;
        const homeDreamerContext = dreamerToolContext(homedir());

        const write = await homeTools.ctx_memory.execute(
            {
                action: "write",
                category: "USER_DIRECTIVES",
                content: "Retain global troubleshooting context.",
            },
            homeContext,
        );
        expect(write).toContain("Saved memory [ID:");

        const [memory] = getMemoriesByProject(db, homeIdentity as string);
        if (!memory) throw new Error("expected home-session memory");
        expect(memory.content).toBe("Retain global troubleshooting context.");
        const read = await homeTools.ctx_memory.execute(
            { action: "get", ids: [memory.id] },
            homeDreamerContext,
        );
        expect(read).toContain("Retain global troubleshooting context.");
    });

    it("refuses unmigrated memory writes with MC-C14 and otherwise writes the shared store", async () => {
        let moduleCalls = 0;
        const localTools = createCtxMemoryTools({
            db,
            resolveProjectPath: () => "/repo/project",
            memoryEnabled: true,
            embeddingEnabled: false,
            rustToolBackends: {
                memory: async () => {
                    moduleCalls++;
                    throw new Error("module memory route must not be called");
                },
            },
        });
        db.prepare("INSERT INTO authority_managed VALUES (?, 'old-store', 1)").run("/repo/project");
        const reply = await localTools.ctx_memory.execute(
            { action: "write", category: "CONSTRAINTS", content: "blocked" },
            toolContext(),
        );
        expect(reply).toBe(
            "Magic Context's Rust mode needs a one-time migration of its store. Quit OpenCode and every ck-mc process, then run `magic-context doctor single-store migrate`. (MC-C14)",
        );
        expect(getMemoriesByProject(db, "/repo/project")).toHaveLength(0);
        db.exec("DELETE FROM authority_managed");
        expect(
            await localTools.ctx_memory.execute(
                { action: "write", category: "CONSTRAINTS", content: "shared" },
                toolContext(),
            ),
        ).toContain("Saved memory");
        expect(getMemoriesByProject(db, "/repo/project").map((row) => row.content)).toEqual([
            "shared",
        ]);
        expect(moduleCalls).toBe(0);
    });

    describe("#given write action", () => {
        it("triggers one rust memory sync after a write while keeping the TS write authority", async () => {
            const syncSessions: string[] = [];
            const rustTools = createCtxMemoryTools({
                db,
                resolveProjectPath: () => "/repo/project",
                memoryEnabled: true,
                embeddingEnabled: false,
                rustToolBackends: {
                    memorySync: (sessionId) => syncSessions.push(sessionId),
                },
            });

            const result = await rustTools.ctx_memory.execute(
                {
                    action: "write",
                    category: "USER_DIRECTIVES",
                    content: "Keep the context database authoritative.",
                },
                toolContext(),
            );

            expect(result).toContain("Saved memory [ID:");
            expect(getMemoriesByProject(db, "/repo/project")).toHaveLength(1);
            expect(syncSessions).toEqual(["ses-memory"]);

            const tsTools = createCtxMemoryTools({
                db,
                resolveProjectPath: () => "/repo/project",
                memoryEnabled: true,
                embeddingEnabled: false,
            });
            await tsTools.ctx_memory.execute(
                {
                    action: "write",
                    category: "USER_DIRECTIVES",
                    content: "TS mode has no module sync trigger.",
                },
                toolContext(),
            );
            expect(syncSessions).toEqual(["ses-memory"]);
        });

        it("creates a new memory with agent source type", async () => {
            const result = await tools.ctx_memory.execute(
                {
                    action: "write",
                    category: "USER_DIRECTIVES",
                    content: "Always run bun test before shipping.",
                },
                toolContext(),
            );

            const memories = getMemoriesByProject(db, "/repo/project");

            expect(result).toContain("Saved memory [ID:");
            expect(memories).toHaveLength(1);
            expect(memories[0]?.sourceType).toBe("agent");
            expect(memories[0]?.sourceSessionId).toBe("ses-memory");
            expect(memories[0]?.category).toBe("USER_DIRECTIVES");
        });

        it("does not bump project memory epoch for additive writes", async () => {
            const identity = normalizeStoredProjectPath("/repo/project");

            const result = await tools.ctx_memory.execute(
                {
                    action: "write",
                    category: "USER_DIRECTIVES",
                    content: "Prefer compact diffs.",
                },
                toolContext(),
            );

            expect(result).toContain("Saved memory");
            expect(getProjectState(db, identity)).toBeNull();
        });

        it("returns error when content is missing", async () => {
            const result = await tools.ctx_memory.execute(
                {
                    action: "write",
                    category: "USER_DIRECTIVES",
                },
                toolContext(),
            );

            expect(result).toContain("Error");
            expect(result).toContain("'content' is required");
        });

        it("returns error when category is missing", async () => {
            const result = await tools.ctx_memory.execute(
                {
                    action: "write",
                    content: "Remember this.",
                },
                toolContext(),
            );

            expect(result).toContain("Error");
            expect(result).toContain("'category' is required");
        });

        it("returns error for unknown category", async () => {
            const result = await tools.ctx_memory.execute(
                {
                    action: "write",
                    category: "UNKNOWN_CATEGORY",
                    content: "Remember this.",
                },
                toolContext(),
            );

            expect(result).toContain("Error");
            expect(result).toContain("Unknown memory category");
        });

        it("always uses project scope for writes", async () => {
            await tools.ctx_memory.execute(
                {
                    action: "write",
                    category: "USER_PREFERENCES",
                    content: "Keep answers dense.",
                },
                toolContext(),
            );

            const memories = getMemoriesByProject(db, "/repo/project");

            expect(memories).toHaveLength(1);
            expect(memories[0]?.projectPath).toBe("/repo/project");
        });

        it("stores a fresh embedding when the memory content stays unchanged", async () => {
            const snapshot = registerMemoryEmbeddingsForProject(db);
            let release: (() => void) | undefined;
            const started = new Promise<void>((resolve) => {
                installTestEmbeddingProvider(async () => {
                    resolve();
                    await new Promise<void>((resume) => {
                        release = resume;
                    });
                    return new Float32Array([1, 2]);
                });
            });

            const result = await tools.ctx_memory.execute(
                {
                    action: "write",
                    category: "USER_DIRECTIVES",
                    content: "Keep the fresh embedding.",
                },
                toolContext(),
            );
            const memory = getMemoriesByProject(db, "/repo/project")[0];

            expect(result).toContain("Saved memory [ID:");
            expect(memory).toBeDefined();
            await started;
            const write = observeEmbeddingWrite(db);
            try {
                release?.();
                expect(await write.finished).toBe(true);
            } finally {
                write.stop();
            }

            const row = db
                .prepare(
                    "SELECT COUNT(*) AS count FROM memory_embeddings WHERE memory_id = ? AND model_id = ?",
                )
                .get(memory?.id, snapshot.modelId) as { count?: number } | null;
            expect(row?.count).toBe(1);
        });

        it("returns an exact-dedup response when another writer wins after the pre-check", async () => {
            const tempDir = createTestTempDirFromPath(join(tmpdir(), "ctx-memory-race-"));
            const dbPath = join(tempDir, "context.db");
            const db1 = createTestDb(dbPath);
            const db2 = createTestDb(dbPath);
            const tools1 = createCtxMemoryTools({
                db: db1,
                resolveProjectPath: () => "/repo/project",
                memoryEnabled: true,
                embeddingEnabled: false,
            });
            const originalPrepare = db1.prepare.bind(db1);
            let injected = false;
            let winnerInsert: ReturnType<typeof insertMemoryIdempotent> | null = null;
            (db1 as unknown as { prepare: typeof db1.prepare }).prepare = ((sql: string) => {
                const stmt = originalPrepare(sql);
                if (sql.startsWith("INSERT INTO memories")) {
                    const run = stmt.run.bind(stmt);
                    (stmt as unknown as { run: typeof stmt.run }).run = ((...args: unknown[]) => {
                        if (!injected) {
                            injected = true;
                            winnerInsert = insertMemoryIdempotent(db2, {
                                projectPath: "/repo/project",
                                category: "USER_DIRECTIVES",
                                content: "Race-safe exact dedup",
                                sourceSessionId: "ses-memory-2",
                                sourceType: "agent",
                            });
                        }
                        return run(...(args as Parameters<typeof stmt.run>));
                    }) as typeof stmt.run;
                }
                return stmt;
            }) as typeof db1.prepare;

            try {
                const loserResult = await tools1.ctx_memory.execute(
                    {
                        action: "write",
                        category: "USER_DIRECTIVES",
                        content: "Race-safe exact dedup",
                    },
                    toolContext("ses-memory-1"),
                );
                expect(winnerInsert).not.toBeNull();
                const memories = getMemoriesByProject(db1, "/repo/project");

                expect(winnerInsert?.inserted).toBe(true);
                expect(loserResult).toContain("Memory already exists");
                expect(memories).toHaveLength(1);
                expect(memories[0]?.seenCount).toBe(2);
            } finally {
                closeQuietly(db1);
                closeQuietly(db2);
                rmSync(tempDir, { recursive: true, force: true });
            }
        });
    });

    describe("#given archive action by a DREAMER agent", () => {
        // archive is a dreamer-only consolidation action, and the dreamer's
        // curate preflight only passes an archive that names an active
        // same-category survivor (superseded_by). A primary agent is refused
        // with "not allowed" (see #given restricted actions).
        const survivorFor = (category: string, content: string) =>
            insertMemory(db, { projectPath: "/repo/project", category, content });

        it("archives the memory by ID and chains it to the named survivor", async () => {
            const survivor = survivorFor("KNOWN_ISSUES", "Parser handles malformed XML now.");
            const memory = insertMemory(db, {
                projectPath: "/repo/project",
                category: "KNOWN_ISSUES",
                content: "Legacy parser fails on malformed XML.",
            });

            const result = await tools.ctx_memory.execute(
                { action: "archive", ids: [memory.id], superseded_by: survivor.id },
                dreamerToolContext("/repo/project"),
            );
            const updated = getMemoryById(db, memory.id);

            expect(result).toContain("Archived memory");
            expect(updated?.status).toBe("archived");
            expect(updated?.supersededByMemoryId).toBe(survivor.id);
            expect(getProjectMemoryEpoch(db, "/repo/project")).toBe(0);
            expect(getMutationRows(db, "/repo/project", [memory.id])).toMatchObject([
                {
                    mutationType: "superseded",
                    targetMemoryId: memory.id,
                    supersededById: survivor.id,
                },
            ]);
            // The get header must not call an archived row "active"; the STATUS column tells the truth.
            const fetched = await tools.ctx_memory.execute(
                { action: "get", ids: [memory.id] },
                dreamerToolContext("/repo/project"),
            );
            expect(fetched).toContain("Found 1 memory:");
            expect(fetched).not.toContain("active memory");
            expect(fetched).toContain("archived");
        });

        it("archives a batch of memories in one call, all-or-nothing", async () => {
            const survivor = survivorFor("KNOWN_ISSUES", "Current issue tracker entry.");
            const first = insertMemory(db, {
                projectPath: "/repo/project",
                category: "KNOWN_ISSUES",
                content: "Stale issue one.",
            });
            const second = insertMemory(db, {
                projectPath: "/repo/project",
                category: "KNOWN_ISSUES",
                content: "Stale issue two.",
            });

            // One survivor serves the whole batch.
            const batch = await tools.ctx_memory.execute(
                {
                    action: "archive",
                    ids: [first.id, second.id],
                    reason: "obsolete",
                    superseded_by: survivor.id,
                },
                dreamerToolContext("/repo/project"),
            );
            expect(batch).toContain(`Archived memories [ID: ${first.id}, ${second.id}]`);
            expect(getMemoryById(db, first.id)).toMatchObject({
                status: "archived",
                supersededByMemoryId: survivor.id,
            });
            expect(getMemoryById(db, second.id)).toMatchObject({
                status: "archived",
                supersededByMemoryId: survivor.id,
            });

            // A bad id anywhere in the batch must archive NOTHING.
            const third = insertMemory(db, {
                projectPath: "/repo/project",
                category: "KNOWN_ISSUES",
                content: "Still active.",
            });
            const failed = await tools.ctx_memory.execute(
                { action: "archive", ids: [third.id, 99_999], superseded_by: survivor.id },
                dreamerToolContext("/repo/project"),
            );
            expect(failed).toContain("Error");
            expect(getMemoryById(db, third.id)).toMatchObject({
                status: "active",
                supersededByMemoryId: null,
            });
        });

        it("keeps an already archived memory archived without queuing a second mutation", async () => {
            const survivor = survivorFor("KNOWN_ISSUES", "Current curated entry.");
            const archived = insertMemory(db, {
                projectPath: "/repo/project",
                category: "KNOWN_ISSUES",
                content: "Already curated away.",
            });
            db.prepare("UPDATE memories SET status = 'archived' WHERE id = ?").run(archived.id);

            const result = await tools.ctx_memory.execute(
                { action: "archive", ids: [archived.id], superseded_by: survivor.id },
                dreamerToolContext("/repo/project"),
            );

            expect(result).toContain("Archived memory");
            expect(getMemoryById(db, archived.id)?.status).toBe("archived");
            expect(getMutationRows(db, "/repo/project", [archived.id])).toHaveLength(1);
        });

        it("refuses a bare archive that names no survivor (curate preflight)", async () => {
            const memory = insertMemory(db, {
                projectPath: "/repo/project",
                category: "KNOWN_ISSUES",
                content: "Bare archive must be refused by the dreamer preflight.",
            });

            const result = await tools.ctx_memory.execute(
                { action: "archive", ids: [memory.id] },
                dreamerToolContext("/repo/project", "ses-bare-archive"),
            );

            expect(result).toContain(
                "curate safety refusal (missing-active-same-category-successor)",
            );
            expect(result).toContain("Use ctx_memory_curate to name the survivor");
            expect(getMemoryById(db, memory.id)).toMatchObject({
                status: "active",
                supersededByMemoryId: null,
            });
            expect(getMutationRows(db, "/repo/project", [memory.id])).toHaveLength(0);
        });

        it("rejects a non-integer archive id without mutating", async () => {
            const memory = insertMemory(db, {
                projectPath: "/repo/project",
                category: "KNOWN_ISSUES",
                content: "Still active.",
            });

            const result = await tools.ctx_memory.execute(
                { action: "archive", ids: [memory.id, memory.id + 0.5] },
                dreamerToolContext("/repo/project"),
            );

            expect(result).toContain("integer memory ID");
            expect(getMemoryById(db, memory.id)?.status).toBe("active");
        });

        it("rejects malformed archive ids without mutating", async () => {
            const memory = insertMemory(db, {
                projectPath: "/repo/project",
                category: "KNOWN_ISSUES",
                content: "Malformed id should not archive this.",
            });

            const result = await tools.ctx_memory.execute(
                { action: "archive", ids: [memory.id, memory.id + 0.5] },
                dreamerToolContext("/repo/project"),
            );

            expect(result).toContain("integer memory ID");
            expect(getMemoryById(db, memory.id)?.status).toBe("active");
        });

        it("returns error when ID is missing", async () => {
            const result = await tools.ctx_memory.execute(
                { action: "archive" },
                dreamerToolContext("/repo/project"),
            );

            expect(result).toContain("Error");
            expect(result).toContain("'ids' must contain at least one integer memory ID");
        });

        it("returns error when memory not found", async () => {
            const result = await tools.ctx_memory.execute(
                { action: "archive", ids: [999] },
                dreamerToolContext("/repo/project"),
            );

            expect(result).toContain("Error");
            expect(result).toContain("was not found");
        });
    });

    describe("#given list action", () => {
        it("returns a formatted memory table", async () => {
            insertMemory(db, {
                projectPath: "/repo/project",
                category: "USER_DIRECTIVES",
                content: "Always run bun test before shipping.",
            });
            insertMemory(db, {
                projectPath: "/repo/project",
                category: "CONSTRAINTS",
                content: "Do not use npm in this repo.",
            });

            const result = await tools.ctx_memory.execute(
                { action: "list", limit: 10 },
                toolContext("ses-dreamer", DREAMER_AGENT),
            );

            expect(result).toContain("Found 2 active memories");
            expect(result).toContain("CATEGORY");
            expect(result).toContain("Always run bun test before shipping.");
            expect(result).toContain("Do not use npm in this repo.");
        });
    });

    it("rejects archiving a foreign workspace memory even when the category is shared", async () => {
        db.exec(`
                INSERT INTO workspaces (id, name, created_at, updated_at) VALUES (1, 'ws', 1, 1);
                INSERT INTO workspace_members (workspace_id, project_path, display_name, display_path, added_at)
                VALUES (1, '/repo/project', 'Own', '/repo/project', 1),
                       (1, '/repo/foreign', 'Foreign', '/repo/foreign', 1);
            `);
        const memory = insertMemory(db, {
            projectPath: "/repo/foreign",
            category: "CONSTRAINTS",
            content: "Foreign shared constraint is readable but not mutable.",
        });

        // The dreamer can read a foreign shared-category memory, but the curate
        // preflight never finds a same-project survivor for it: no archive.
        const result = await tools.ctx_memory.execute(
            { action: "archive", ids: [memory.id] },
            dreamerToolContext("/repo/project", "ses-foreign-shared"),
        );

        expect(result).toContain("curate safety refusal (missing-active-same-category-successor)");
        expect(getMemoryById(db, memory.id)).toMatchObject({
            status: "active",
            supersededByMemoryId: null,
        });
        expect(getMemoryMutationsForRender(db, "/repo/foreign", 0, [memory.id])).toHaveLength(0);
    });

    it("REFUSES to archive a foreign memory in a NON-shared category", async () => {
        // Workspace shares only CONSTRAINTS. A foreign member's ARCHITECTURE
        // memory is invisible in the render — the tool must not mutate it either.
        db.exec(`
                INSERT INTO workspaces (id, name, created_at, updated_at, share_categories)
                VALUES (1, 'ws', 1, 1, '["CONSTRAINTS"]');
                INSERT INTO workspace_members (workspace_id, project_path, display_name, display_path, added_at)
                VALUES (1, '/repo/project', 'Own', '/repo/project', 1),
                       (1, '/repo/foreign', 'Foreign', '/repo/foreign', 1);
            `);
        const foreignHidden = insertMemory(db, {
            projectPath: "/repo/foreign",
            category: "ARCHITECTURE",
            content: "Foreign architecture detail not shared with this project.",
        });

        const result = await tools.ctx_memory.execute(
            { action: "archive", ids: [foreignHidden.id] },
            dreamerToolContext("/repo/project", "ses-foreign-hidden"),
        );

        expect(result).not.toContain("Archived memory");
        expect(getMemoryById(db, foreignHidden.id)?.status).toBe("active");
    });

    it("rejects archiving a foreign memory in a SHARED category", async () => {
        db.exec(`
                INSERT INTO workspaces (id, name, created_at, updated_at, share_categories)
                VALUES (1, 'ws', 1, 1, '["CONSTRAINTS"]');
                INSERT INTO workspace_members (workspace_id, project_path, display_name, display_path, added_at)
                VALUES (1, '/repo/project', 'Own', '/repo/project', 1),
                       (1, '/repo/foreign', 'Foreign', '/repo/foreign', 1);
            `);
        const foreignShared = insertMemory(db, {
            projectPath: "/repo/foreign",
            category: "CONSTRAINTS",
            content: "Foreign constraint shared with this project.",
        });

        const result = await tools.ctx_memory.execute(
            { action: "archive", ids: [foreignShared.id] },
            dreamerToolContext("/repo/project", "ses-foreign-shared-2"),
        );

        expect(result).not.toContain("Archived memory");
        expect(getMemoryById(db, foreignShared.id)).toMatchObject({
            status: "active",
            supersededByMemoryId: null,
        });
    });

    it("always allows mutating OWN-project memory regardless of share categories", async () => {
        db.exec(`
                INSERT INTO workspaces (id, name, created_at, updated_at, share_categories)
                VALUES (1, 'ws', 1, 1, '["CONSTRAINTS"]');
                INSERT INTO workspace_members (workspace_id, project_path, display_name, display_path, added_at)
                VALUES (1, '/repo/project', 'Own', '/repo/project', 1),
                       (1, '/repo/foreign', 'Foreign', '/repo/foreign', 1);
            `);
        const own = insertMemory(db, {
            projectPath: "/repo/project",
            category: "ARCHITECTURE", // own project, non-shared category — still mutable
            content: "Own architecture detail.",
        });
        const survivor = insertMemory(db, {
            projectPath: "/repo/project",
            category: "ARCHITECTURE",
            content: "Own architecture detail, kept current.",
        });

        const result = await tools.ctx_memory.execute(
            { action: "archive", ids: [own.id], superseded_by: survivor.id },
            dreamerToolContext("/repo/project"),
        );

        expect(result).toContain("Archived memory");
        expect(getMemoryById(db, own.id)).toMatchObject({
            status: "archived",
            supersededByMemoryId: survivor.id,
        });
    });

    it("REFUSES a DREAMER merge that pulls in a foreign memory in a NON-shared category", async () => {
        // Mutations require ownership, not workspace visibility. A shared
        // workspace may make foreign memories readable, but the caller may only
        // update, archive, or merge memories from its own project identity set.
        db.exec(`
                INSERT INTO workspaces (id, name, created_at, updated_at, share_categories)
                VALUES (1, 'ws', 1, 1, '["CONSTRAINTS"]');
                INSERT INTO workspace_members (workspace_id, project_path, display_name, display_path, added_at)
                VALUES (1, '/repo/project', 'Own', '/repo/project', 1),
                       (1, '/repo/foreign', 'Foreign', '/repo/foreign', 1);
            `);
        const own = insertMemory(db, {
            projectPath: "/repo/project",
            category: "ARCHITECTURE",
            content: "Own architecture detail A.",
        });
        const foreignHidden = insertMemory(db, {
            projectPath: "/repo/foreign",
            category: "ARCHITECTURE",
            content: "Foreign architecture detail not shared with this project.",
        });

        const result = await tools.ctx_memory.execute(
            {
                action: "merge",
                ids: [own.id, foreignHidden.id],
                content: "Merged architecture detail.",
                category: "ARCHITECTURE",
            },
            dreamerToolContext("/repo/project"),
        );

        expect(result).toBe(
            `Error: Memory with ID ${foreignHidden.id} is in a category not shared with this workspace member and cannot be merged.`,
        );
        expect(getMemoryById(db, own.id)?.status).toBe("active");
        expect(getMemoryById(db, foreignHidden.id)?.status).toBe("active");
    });

    it("rejects a DREAMER merge of a foreign memory in a SHARED category", async () => {
        db.exec(`
                INSERT INTO workspaces (id, name, created_at, updated_at, share_categories)
                VALUES (1, 'ws', 1, 1, '["CONSTRAINTS"]');
                INSERT INTO workspace_members (workspace_id, project_path, display_name, display_path, added_at)
                VALUES (1, '/repo/project', 'Own', '/repo/project', 1),
                       (1, '/repo/foreign', 'Foreign', '/repo/foreign', 1);
            `);
        const own = insertMemory(db, {
            projectPath: "/repo/project",
            category: "CONSTRAINTS",
            content: "Own constraint A.",
        });
        const foreignShared = insertMemory(db, {
            projectPath: "/repo/foreign",
            category: "CONSTRAINTS",
            content: "Foreign constraint shared with this project.",
        });

        const result = await tools.ctx_memory.execute(
            {
                action: "merge",
                ids: [own.id, foreignShared.id],
                content: "Merged shared constraint.",
                category: "CONSTRAINTS",
            },
            dreamerToolContext("/repo/project"),
        );

        expect(result).toBe(
            `Error: Memory with ID ${foreignShared.id} is in a category not shared with this workspace member and cannot be merged.`,
        );
        expect(getMemoryById(db, own.id)?.status).toBe("active");
        expect(getMemoryById(db, foreignShared.id)?.status).toBe("active");
    });

    it("refuses a dreamer mutation outside the persisted curate category scope", async () => {
        const projectRule = insertMemory(db, {
            projectPath: "/repo/project",
            category: "PROJECT_RULES",
            content: "Keep category-scoped curation deterministic.",
        });
        const architecture = insertMemory(db, {
            projectPath: "/repo/project",
            category: "ARCHITECTURE",
            content: "The scheduler owns the dreamer task registry.",
        });
        writeTaskStateJson(
            db,
            "/repo/project",
            "curate",
            JSON.stringify({ curate: { cursor: 0, activeCategory: "PROJECT_RULES" } }),
        );

        const result = await tools.ctx_memory.execute(
            {
                action: "update",
                ids: [architecture.id],
                content: "The shared scheduler owns the dreamer task registry.",
            },
            dreamerToolContext("/repo/project"),
        );

        expect(result).toContain("memory ID");
        expect(result).toContain("outside the scoped category");
        expect(getMemoryById(db, architecture.id)?.content).toBe(
            "The scheduler owns the dreamer task registry.",
        );
        expect(getMemoryById(db, projectRule.id)?.status).toBe("active");
    });

    it("REJECTS merging memories from DIFFERENT categories (structural guard)", async () => {
        const arch = insertMemory(db, {
            projectPath: "/repo/project",
            category: "ARCHITECTURE",
            content: "Execute threshold is capped at 80% for safety headroom.",
        });
        const cfg = insertMemory(db, {
            projectPath: "/repo/project",
            category: "CONFIG_VALUES",
            content: "execute_threshold_percentage accepts 20-80 as scalar or map.",
        });

        const result = await tools.ctx_memory.execute(
            {
                action: "merge",
                ids: [arch.id, cfg.id],
                content: "Execute threshold stuff.",
                category: "CONFIG_VALUES",
            },
            dreamerToolContext("/repo/project"),
        );

        expect(result).toContain("different categories");
        // both sources remain untouched — no destructive collapse
        expect(getMemoryById(db, arch.id)?.status).toBe("active");
        expect(getMemoryById(db, cfg.id)?.status).toBe("active");
    });

    it("REFUSES a DREAMER merge of a foreign NON-shared-category memory INSIDE a workspace (D1)", async () => {
        // The dreamer keeps cross-project merge OUTSIDE a workspace (#5971), but
        // INSIDE a workspace the per-category sharing policy is the user's explicit
        // privacy boundary the dreamer must honor too.
        db.exec(`
                INSERT INTO workspaces (id, name, created_at, updated_at, share_categories)
                VALUES (1, 'ws', 1, 1, '["CONSTRAINTS"]');
                INSERT INTO workspace_members (workspace_id, project_path, display_name, display_path, added_at)
                VALUES (1, '/repo/project', 'Own', '/repo/project', 1),
                       (1, '/repo/foreign', 'Foreign', '/repo/foreign', 1);
            `);
        const own = insertMemory(db, {
            projectPath: "/repo/project",
            category: "ARCHITECTURE",
            content: "Own architecture detail D1.",
        });
        const foreignHidden = insertMemory(db, {
            projectPath: "/repo/foreign",
            category: "ARCHITECTURE", // foreign, NON-shared category
            content: "Foreign architecture not shared with this workspace member.",
        });

        const result = await tools.ctx_memory.execute(
            {
                action: "merge",
                ids: [own.id, foreignHidden.id],
                content: "Merged architecture detail D1.",
                category: "ARCHITECTURE",
            },
            toolContext("ses-dreamer", DREAMER_AGENT),
        );

        expect(result).toContain("not shared with this workspace member");
        expect(getMemoryById(db, own.id)?.status).toBe("active");
        expect(getMemoryById(db, foreignHidden.id)?.status).toBe("active");
    });

    it("REFUSES a DREAMER merge when workspace share_categories is malformed", async () => {
        db.exec(`
                INSERT INTO workspaces (id, name, created_at, updated_at, share_categories)
                VALUES (1, 'ws', 1, 1, 'not-json');
                INSERT INTO workspace_members (workspace_id, project_path, display_name, display_path, added_at)
                VALUES (1, '/repo/project', 'Own', '/repo/project', 1),
                       (1, '/repo/foreign', 'Foreign', '/repo/foreign', 1);
            `);
        const own = insertMemory(db, {
            projectPath: "/repo/project",
            category: "CONSTRAINTS",
            content: "Own constraint malformed policy.",
        });
        const foreign = insertMemory(db, {
            projectPath: "/repo/foreign",
            category: "CONSTRAINTS",
            content: "Foreign constraint hidden by malformed policy.",
        });

        const result = await tools.ctx_memory.execute(
            {
                action: "merge",
                ids: [own.id, foreign.id],
                content: "Merged constraint under malformed policy.",
                category: "CONSTRAINTS",
            },
            toolContext("ses-dreamer", DREAMER_AGENT),
        );

        expect(result).toContain("not shared with this workspace member");
        expect(getMemoryById(db, own.id)?.status).toBe("active");
        expect(getMemoryById(db, foreign.id)?.status).toBe("active");
    });

    it("ALLOWS a DREAMER merge of a foreign SHARED-category memory INSIDE a workspace (D1)", async () => {
        db.exec(`
                INSERT INTO workspaces (id, name, created_at, updated_at, share_categories)
                VALUES (1, 'ws', 1, 1, '["CONSTRAINTS"]');
                INSERT INTO workspace_members (workspace_id, project_path, display_name, display_path, added_at)
                VALUES (1, '/repo/project', 'Own', '/repo/project', 1),
                       (1, '/repo/foreign', 'Foreign', '/repo/foreign', 1);
            `);
        const own = insertMemory(db, {
            projectPath: "/repo/project",
            category: "CONSTRAINTS",
            content: "Own constraint D1.",
        });
        const foreignShared = insertMemory(db, {
            projectPath: "/repo/foreign",
            category: "CONSTRAINTS", // shared
            content: "Foreign constraint shared with the workspace.",
        });
        db.prepare("UPDATE memories SET shareable = 1, scope = 'project' WHERE id = ?").run(
            foreignShared.id,
        );

        const result = await tools.ctx_memory.execute(
            {
                action: "merge",
                ids: [own.id, foreignShared.id],
                content: "Merged shared constraint D1.",
                category: "CONSTRAINTS",
            },
            toolContext("ses-dreamer", DREAMER_AGENT),
        );

        expect(result).not.toContain("not shared");
        expect(getMemoryById(db, own.id)?.status).toBe("archived");
        expect(getMemoryById(db, foreignShared.id)?.status).toBe("archived");
    });

    describe("#given curate safety gates", () => {
        it("REFUSES the #14125 user-profile redundancy archive specimen", async () => {
            const content =
                "CACHE-BUST TRIAGE FLOW (Ufuk directive, 2026-08-15 — use the tool FIRST, never reason from screenshots/log vibes): when told to check a cache bust: (1) resolve the session id (session_projects for a project name, peer roster for peer sessions); (2) run `bun packages/plugin/scripts/analyze-cache-busts.ts <sessionIdPrefix> --show-diff` (supports --since/--until/--limit/--all-busts) — it identifies the bust passes and the causing region; (3) read the req-vs-req diff it produces to name the exact diverging bytes. This is the purpose-built instrument; hand-theorizing mechanisms before running it wastes the primary's turns and was called out explicitly. Investigation masons for busts must be briefed to run this script as step 1.";
            const memory = insertMemory(db, {
                projectPath: "/repo/project",
                category: "PROJECT_RULES",
                content,
                importance: 75,
            });

            const result = await tools.ctx_memory.execute(
                {
                    action: "archive",
                    ids: [memory.id],
                    reason: "Redundant with global user profile directives (U2, U3, U4, U11, U23, U24, U26) or superseded by canonical memory entries.",
                },
                dreamerToolContext("/repo/project", "ses-curate-14125"),
            );

            expect(result).toContain("Skipped archive");
            expect(result).toContain("refused=1");
            expect(result).not.toContain("Error:");
            expect(takeCurateSafetyRefusalCount("ses-curate-14125")).toBe(1);
            expect(getMemoryById(db, memory.id)?.status).toBe("active");
            expect(getMutationRows(db, "/repo/project", [memory.id])).toHaveLength(0);
        });

        it("allows an archive consolidation only with a named active same-category successor", async () => {
            const source = insertMemory(db, {
                projectPath: "/repo/project",
                category: "ARCHITECTURE",
                content: "The legacy loader initializes the project registry.",
            });
            const successor = insertMemory(db, {
                projectPath: "/repo/project",
                category: "ARCHITECTURE",
                content: "The project loader initializes and validates the project registry.",
            });

            const result = await tools.ctx_memory.execute(
                {
                    action: "archive",
                    ids: [source.id],
                    superseded_by: successor.id,
                    reason: `Consolidated into memory ${successor.id}.`,
                },
                dreamerToolContext("/repo/project"),
            );

            expect(result).toContain("Archived memory");
            expect(getMemoryById(db, source.id)).toMatchObject({
                status: "archived",
                supersededByMemoryId: successor.id,
            });
            expect(getMutationRows(db, "/repo/project", [source.id])).toMatchObject([
                {
                    mutationType: "superseded",
                    targetMemoryId: source.id,
                    supersededById: successor.id,
                },
            ]);
        });

        it("archives into the named survivor through ctx_memory_curate and syncs in Rust mode", async () => {
            const projectPath = "/repo/project";
            const category = "ARCHITECTURE";
            const source = insertMemory(db, {
                projectPath,
                category,
                content: "The loader starts the registry.",
            });
            const survivor = insertMemory(db, {
                projectPath,
                category,
                content: "The loader validates and starts the registry.",
            });
            const synced: string[] = [];
            const { ctx_memory_curate: curate } = createDreamerMemoryTools({
                db,
                resolveProjectPath: () => projectPath,
                rustToolBackends: { memorySync: (id) => synced.push(id) },
            });
            const args = { action: "archive", ids: [source.id], content: "", category };
            const context = dreamerToolContext(projectPath, "ses-curate-archive");
            for (const agent of ["build", "explore"]) {
                expect(
                    await curate.execute(
                        { ...args, superseded_by: survivor.id },
                        { ...context, agent },
                    ),
                ).toBe("Error: ctx_memory_curate is only available to the dreamer agent.");
            }
            expect(await curate.execute(args, context)).toBe(
                `Skipped archive for memory [ID: ${source.id}]: curate safety refusal (missing-active-same-category-successor); refused=1.`,
            );
            expect(getMemoryById(db, source.id)?.status).toBe("active");
            expect(synced).toEqual([]);
            expect(await curate.execute({ ...args, superseded_by: survivor.id }, context)).toBe(
                `Archived memory [ID: ${source.id}].`,
            );
            expect(getMemoryById(db, source.id)).toMatchObject({
                status: "archived",
                supersededByMemoryId: survivor.id,
            });
            expect(synced).toEqual([context.sessionID]);
            expect(takeCurateSafetyRefusalCount(context.sessionID)).toBe(1);
        });

        it("steers legacy dreamer calls that omit the required survivor to ctx_memory_curate", async () => {
            const projectPath = "/repo/project";
            const category = "ARCHITECTURE";
            const memory = insertMemory(db, {
                projectPath,
                category,
                content: "The project registry validates entries before starting.",
            });
            const context = dreamerToolContext(projectPath, "ses-curate-steer");
            for (const [action, reason] of [
                ["archive", "missing-active-same-category-successor"],
                ["update", "content-loss"],
            ] as const) {
                const result = await tools.ctx_memory.execute(
                    { action, ids: [memory.id], content: "Short.", category },
                    context,
                );
                expect(result).toContain(
                    "Use ctx_memory_curate to name the survivor with superseded_by.",
                );
                expect(parseCurateSafetyRefusal(action, String(result))).toEqual([reason]);
            }
            expect(takeCurateSafetyRefusalCount(context.sessionID)).toBe(2);
            expect(getMemoryById(db, memory.id)).toMatchObject({
                status: "active",
                content: memory.content,
            });
        });

        it("tells Curate to leave a memory alone at its third refusal, even across different verdicts", async () => {
            const projectPath = "/repo/project";
            const category = "ARCHITECTURE";
            const seed = (content: string) => insertMemory(db, { projectPath, category, content });
            const source = seed("The project registry validates entries before starting.");
            const other = seed("The project registry reports configuration problems.");
            const context = dreamerToolContext(projectPath, "ses-curate-repeat");
            // A supplied but unusable successor continues to give just the safety verdict on the first two attempts.
            const refuse = async (id: number, action: "update" | "archive") =>
                String(
                    await tools.ctx_memory.execute(
                        { action, ids: [id], content: "Short.", category, superseded_by: id },
                        context,
                    ),
                );
            const archive = (id: number, count: number) =>
                `Skipped archive for memory [ID: ${id}]: curate safety refusal (missing-active-same-category-successor); refused=${count}.`;
            expect(await refuse(source.id, "update")).toBe(
                `Skipped update for memory [ID: ${source.id}]: curate safety refusal (content-loss); refused=1.`,
            );
            expect(await refuse(source.id, "archive")).toBe(archive(source.id, 2));
            const third = await refuse(source.id, "archive");
            expect(third).toBe(
                `${archive(source.id, 3)}\nMemory [ID: ${source.id}] is left as it is for this run. Do not try it again.`,
            );
            expect(parseCurateSafetyRefusal("archive", third)).toEqual([
                "missing-active-same-category-successor",
            ]);
            expect(await refuse(other.id, "archive")).toBe(archive(other.id, 4));
            expect(takeCurateSafetyRefusalCount(context.sessionID)).toBe(4);
            expect(await refuse(source.id, "archive")).toBe(archive(source.id, 1));
            expect(takeCurateSafetyRefusalCount(context.sessionID)).toBe(1);
        });

        it("allows a user-profile reason for a legacy user category when consolidation is valid", async () => {
            const source = insertMemory(db, {
                projectPath: "/repo/project",
                category: "USER_PREFERENCES",
                content: "The user prefers concise summaries.",
            });
            const successor = insertMemory(db, {
                projectPath: "/repo/project",
                category: "USER_PREFERENCES",
                content: "The user prefers concise summaries with exact verification commands.",
            });

            const result = await tools.ctx_memory.execute(
                {
                    action: "archive",
                    ids: [source.id],
                    superseded_by: successor.id,
                    reason: "Redundant with the global user profile preference U2.",
                },
                dreamerToolContext("/repo/project"),
            );

            expect(result).toContain("Archived memory");
            expect(getMemoryById(db, source.id)?.supersededByMemoryId).toBe(successor.id);
        });

        it("REFUSES a user-profile archive reason for a project-scoped category", async () => {
            const source = insertMemory(db, {
                projectPath: "/repo/project",
                category: "ARCHITECTURE",
                content: "The project uses a generated registry for deterministic startup.",
            });
            const successor = insertMemory(db, {
                projectPath: "/repo/project",
                category: "ARCHITECTURE",
                content: "The project registry is generated to make startup deterministic.",
            });

            const result = await tools.ctx_memory.execute(
                {
                    action: "archive",
                    ids: [source.id],
                    superseded_by: successor.id,
                    reason: "Redundant with user preferences in directive U7.",
                },
                dreamerToolContext("/repo/project"),
            );

            expect(result).toContain("Skipped archive");
            expect(getMemoryById(db, source.id)?.status).toBe("active");
        });

        it("REFUSES directive-shaped PROJECT_RULES archives despite a valid successor", async () => {
            const source = insertMemory(db, {
                projectPath: "/repo/project",
                category: "PROJECT_RULES",
                content: "Always run the release checklist before publishing.",
            });
            const successor = insertMemory(db, {
                projectPath: "/repo/project",
                category: "PROJECT_RULES",
                content: "The release checklist lives at docs/release.md.",
            });

            const result = await tools.ctx_memory.execute(
                {
                    action: "archive",
                    ids: [source.id],
                    superseded_by: successor.id,
                    reason: "Consolidated into the release checklist location memory.",
                },
                dreamerToolContext("/repo/project"),
            );

            expect(result).toContain("Skipped archive");
            expect(getMemoryById(db, source.id)?.status).toBe("active");
        });

        it("REFUSES rewrites that lose more than half the content without a consolidation target", async () => {
            const source = insertMemory(db, {
                projectPath: "/repo/project",
                category: "ARCHITECTURE",
                content:
                    "The project registry loader validates every generated entry before startup so malformed configuration cannot enter the runtime.",
            });

            const result = await tools.ctx_memory.execute(
                { action: "update", ids: [source.id], content: "The registry loads." },
                dreamerToolContext("/repo/project"),
            );

            expect(result).toContain("Skipped update");
            expect(getMemoryById(db, source.id)?.content).toBe(source.content);
        });

        it("allows a content-loss rewrite when it names a valid consolidation target", async () => {
            const source = insertMemory(db, {
                projectPath: "/repo/project",
                category: "ARCHITECTURE",
                content:
                    "The project registry loader validates every generated entry before startup so malformed configuration cannot enter the runtime.",
            });
            const successor = insertMemory(db, {
                projectPath: "/repo/project",
                category: "ARCHITECTURE",
                content: "The validator details live in the canonical registry memory.",
            });

            const result = await tools.ctx_memory.execute(
                {
                    action: "update",
                    ids: [source.id],
                    content: "The registry loads.",
                    superseded_by: successor.id,
                },
                dreamerToolContext("/repo/project"),
            );

            expect(result).toContain("Updated memory");
            expect(getMemoryById(db, source.id)?.content).toBe("The registry loads.");
        });
    });

    describe("#given update action", () => {
        it("rejects updating a foreign workspace memory even when the category is shared", async () => {
            db.exec(`
                INSERT INTO workspaces (id, name, created_at, updated_at) VALUES (1, 'ws', 1, 1);
                INSERT INTO workspace_members (workspace_id, project_path, display_name, display_path, added_at)
                VALUES (1, '/repo/project', 'Own', '/repo/project', 1),
                       (1, '/repo/foreign', 'Foreign', '/repo/foreign', 1);
            `);
            const foreign = insertMemory(db, {
                projectPath: "/repo/foreign",
                category: "CONSTRAINTS",
                content: "Old foreign shared constraint.",
            });

            const result = await tools.ctx_memory.execute(
                {
                    action: "update",
                    ids: [foreign.id],
                    content: "Updated foreign shared constraint.",
                },
                toolContext(),
            );

            expect(result).toBe(`Error: Memory with ID ${foreign.id} was not found.`);
            expect(getMemoryById(db, foreign.id)?.content).toBe("Old foreign shared constraint.");
            expect(getMemoryMutationsForRender(db, "/repo/foreign", 0, [foreign.id])).toHaveLength(
                0,
            );
        });

        it("updates memory content and invalidates stale embeddings", async () => {
            const memory = insertMemory(db, {
                projectPath: "/repo/project",
                category: "CONFIG_DEFAULTS",
                content: "cache_ttl=5m",
            });
            recordMemoryMapping(db, memory.id, [], 1_000, "host_rejected_fallback");

            const result = await tools.ctx_memory.execute(
                {
                    action: "update",
                    ids: [memory.id],
                    content: "cache_ttl=10m",
                },
                toolContext("ses-dreamer", DREAMER_AGENT),
            );

            expect(result).toContain(`Updated memory [ID: ${memory.id}]`);
            expect(getMemoryById(db, memory.id)?.content).toBe("cache_ttl=10m");
            expect(getMemoryVerifications(db, [memory.id]).has(memory.id)).toBe(false);
            expect(getProjectMemoryEpoch(db, "/repo/project")).toBe(0);
            expect(getMutationRows(db, "/repo/project", [memory.id])).toMatchObject([
                {
                    mutationType: "update",
                    targetMemoryId: memory.id,
                    category: "CONFIG_DEFAULTS",
                    newContent: "cache_ttl=10m",
                },
            ]);
        });

        it("skips saving an embedding when the memory content changes before the provider returns", async () => {
            registerMemoryEmbeddingsForProject(db);
            let release: (() => void) | undefined;
            const started = new Promise<void>((resolve) => {
                installTestEmbeddingProvider(async () => {
                    resolve();
                    await new Promise<void>((resume) => {
                        release = resume;
                    });
                    return new Float32Array([3, 4]);
                });
            });
            const memory = insertMemory(db, {
                projectPath: "/repo/project",
                category: "CONFIG_DEFAULTS",
                content: "cache_ttl=5m",
            });

            const result = await tools.ctx_memory.execute(
                {
                    action: "update",
                    ids: [memory.id],
                    content: "cache_ttl=10m",
                },
                toolContext("ses-dreamer", DREAMER_AGENT),
            );

            expect(result).toContain(`Updated memory [ID: ${memory.id}]`);
            await started;
            db.prepare(
                "UPDATE memories SET content = ?, normalized_hash = ?, updated_at = ? WHERE id = ?",
            ).run("cache_ttl=30m", computeNormalizedHash("cache_ttl=30m"), Date.now(), memory.id);
            const write = observeEmbeddingWrite(db);
            try {
                release?.();
                expect(await write.finished).toBe(false);
            } finally {
                write.stop();
            }

            const row = db
                .prepare("SELECT COUNT(*) AS count FROM memory_embeddings WHERE memory_id = ?")
                .get(memory.id) as { count?: number } | null;
            expect(row?.count).toBe(0);
        });

        it("normalizes legacy raw project paths before queueing the mutation", async () => {
            const rawProjectPath = "/legacy/raw-project";
            const projectIdentity = normalizeStoredProjectPath(rawProjectPath);
            const legacyTools = createCtxMemoryTools({
                db,
                resolveProjectPath: () => projectIdentity,
                memoryEnabled: true,
                embeddingEnabled: false,
            });
            const memory = insertMemory(db, {
                projectPath: rawProjectPath,
                category: "CONFIG_DEFAULTS",
                content: "timeout=5s",
            });

            const result = await legacyTools.ctx_memory.execute(
                {
                    action: "update",
                    ids: [memory.id],
                    content: "timeout=10s",
                },
                toolContext("ses-dreamer", DREAMER_AGENT),
            );

            expect(result).toContain(`Updated memory [ID: ${memory.id}]`);
            expect(getProjectState(db, projectIdentity)).toBeNull();
            expect(getProjectState(db, rawProjectPath)).toBeNull();
            expect(getMutationRows(db, projectIdentity, [memory.id])).toMatchObject([
                { mutationType: "update", targetMemoryId: memory.id, newContent: "timeout=10s" },
            ]);
        });

        it("rejects malformed update ids without mutating", async () => {
            const memory = insertMemory(db, {
                projectPath: "/repo/project",
                category: "CONFIG_DEFAULTS",
                content: "cache_ttl=5m",
            });

            const result = await tools.ctx_memory.execute(
                {
                    action: "update",
                    ids: [memory.id + 0.5],
                    content: "cache_ttl=10m",
                },
                toolContext("ses-primary", "general"),
            );

            expect(result).toContain("integer memory ID");
            expect(getMemoryById(db, memory.id)?.content).toBe("cache_ttl=5m");
        });

        it("rejects archived or superseded memories for primary-agent update", async () => {
            const memory = insertMemory(db, {
                projectPath: "/repo/project",
                category: "CONFIG_DEFAULTS",
                content: "cache_ttl=5m",
            });
            db.prepare("UPDATE memories SET status = 'archived' WHERE id = ?").run(memory.id);

            const result = await tools.ctx_memory.execute(
                {
                    action: "update",
                    ids: [memory.id],
                    content: "cache_ttl=10m",
                },
                toolContext("ses-primary", "general"),
            );

            expect(result).toBe(
                `Error: Memory with ID ${memory.id} is archived or superseded; restore it before updating.`,
            );
            expect(getMemoryById(db, memory.id)?.content).toBe("cache_ttl=5m");
            expect(getMemoryById(db, memory.id)?.status).toBe("archived");
        });

        it("rejects recategorizing a legacy raw-path memory onto an existing duplicate", async () => {
            const rawProjectPath = "/legacy/raw-project";
            const projectIdentity = normalizeStoredProjectPath(rawProjectPath);
            const legacyTools = createCtxMemoryTools({
                db,
                resolveProjectPath: () => projectIdentity,
                memoryEnabled: true,
                embeddingEnabled: false,
            });
            const existing = insertMemory(db, {
                projectPath: rawProjectPath,
                category: "CONSTRAINTS",
                content: "timeout=5s",
            });
            const memory = insertMemory(db, {
                projectPath: rawProjectPath,
                category: "CONFIG_DEFAULTS",
                content: "timeout=5s",
            });

            const result = await legacyTools.ctx_memory.execute(
                {
                    action: "update",
                    ids: [memory.id],
                    category: "CONSTRAINTS",
                    content: "timeout=5s",
                },
                toolContext("ses-primary", "general"),
            );

            expect(result).toBe(
                `Error: Memory content already exists as ID ${existing.id}; merge or archive duplicates instead.`,
            );
            expect(getMemoryById(db, memory.id)).toMatchObject({
                category: "CONFIG_DEFAULTS",
                content: "timeout=5s",
                projectPath: rawProjectPath,
            });
        });

        it("recategorizes a legacy raw-path memory when no duplicate exists under the stored path", async () => {
            const rawProjectPath = "/legacy/raw-project";
            const projectIdentity = normalizeStoredProjectPath(rawProjectPath);
            const legacyTools = createCtxMemoryTools({
                db,
                resolveProjectPath: () => projectIdentity,
                memoryEnabled: true,
                embeddingEnabled: false,
            });
            const memory = insertMemory(db, {
                projectPath: rawProjectPath,
                category: "CONFIG_DEFAULTS",
                content: "timeout=5s",
            });

            const result = await legacyTools.ctx_memory.execute(
                {
                    action: "update",
                    ids: [memory.id],
                    category: "CONSTRAINTS",
                    content: "timeout=5s",
                },
                toolContext("ses-primary", "general"),
            );

            expect(result).toBe(`Updated memory [ID: ${memory.id}] in CONSTRAINTS.`);
            expect(getMemoryById(db, memory.id)).toMatchObject({
                category: "CONSTRAINTS",
                content: "timeout=5s",
                projectPath: rawProjectPath,
            });
        });

        it("persists a valid category change on update", async () => {
            const memory = insertMemory(db, {
                projectPath: "/repo/project",
                category: "CONFIG_VALUES",
                content: "cache_ttl=5m",
            });

            const result = await tools.ctx_memory.execute(
                {
                    action: "update",
                    ids: [memory.id],
                    category: "CONSTRAINTS",
                    content: "cache_ttl=10m",
                },
                toolContext("ses-primary", "general"),
            );

            expect(result).toBe(`Updated memory [ID: ${memory.id}] in CONSTRAINTS.`);
            expect(getMemoryById(db, memory.id)).toMatchObject({
                category: "CONSTRAINTS",
                content: "cache_ttl=10m",
            });
            expect(getMutationRows(db, "/repo/project", [memory.id])).toMatchObject([
                {
                    mutationType: "update",
                    targetMemoryId: memory.id,
                    category: "CONSTRAINTS",
                    newContent: "cache_ttl=10m",
                },
            ]);
        });

        it("keeps the current category when update omits category", async () => {
            const memory = insertMemory(db, {
                projectPath: "/repo/project",
                category: "CONFIG_VALUES",
                content: "cache_ttl=5m",
            });

            const result = await tools.ctx_memory.execute(
                {
                    action: "update",
                    ids: [memory.id],
                    content: "cache_ttl=10m",
                },
                toolContext("ses-primary", "general"),
            );

            expect(result).toBe(`Updated memory [ID: ${memory.id}] in CONFIG_VALUES.`);
            expect(getMemoryById(db, memory.id)?.category).toBe("CONFIG_VALUES");
            expect(getMutationRows(db, "/repo/project", [memory.id])).toMatchObject([
                { mutationType: "update", category: "CONFIG_VALUES" },
            ]);
        });

        it("refuses an update that names a category the caller may not use, leaving the memory untouched", async () => {
            const memory = insertMemory(db, {
                projectPath: "/repo/project",
                category: "CONFIG_VALUES",
                content: "cache_ttl=5m",
            });

            const result = await tools.ctx_memory.execute(
                {
                    action: "update",
                    ids: [memory.id],
                    category: "NOT_A_CATEGORY",
                    content: "cache_ttl=10m",
                },
                toolContext("ses-primary", "general"),
            );

            expect(result).toContain(
                "Error: Unknown memory category 'NOT_A_CATEGORY'. Use one of: PROJECT_RULES",
            );
            // A request that names a category the caller may not use is refused
            // as a whole: the content is not written under the old category either,
            // because the caller meant it for the category it named.
            expect(getMemoryById(db, memory.id)).toMatchObject({
                category: "CONFIG_VALUES",
                content: "cache_ttl=5m",
            });
            expect(getMutationRows(db, "/repo/project", [memory.id])).toEqual([]);
        });

        it("still rewrites content when recategorizing or omitting category", async () => {
            const recategorized = insertMemory(db, {
                projectPath: "/repo/project",
                category: "CONFIG_VALUES",
                content: "old recategorize content",
            });
            const omitted = insertMemory(db, {
                projectPath: "/repo/project",
                category: "NAMING",
                content: "old omitted-category content",
            });

            const recategorizeResult = await tools.ctx_memory.execute(
                {
                    action: "update",
                    ids: [recategorized.id],
                    category: "PROJECT_RULES",
                    content: "new recategorize content",
                },
                toolContext("ses-primary", "general"),
            );
            const omitResult = await tools.ctx_memory.execute(
                {
                    action: "update",
                    ids: [omitted.id],
                    content: "new omitted-category content",
                },
                toolContext("ses-primary", "general"),
            );

            expect(recategorizeResult).toContain("in PROJECT_RULES");
            expect(omitResult).toContain("in NAMING");
            expect(getMemoryById(db, recategorized.id)).toMatchObject({
                category: "PROJECT_RULES",
                content: "new recategorize content",
            });
            expect(getMemoryById(db, omitted.id)).toMatchObject({
                category: "NAMING",
                content: "new omitted-category content",
            });
        });

        it("rejects recategorizing onto an existing duplicate without throwing a constraint", async () => {
            const existing = insertMemory(db, {
                projectPath: "/repo/project",
                category: "CONSTRAINTS",
                content: "timeout=5s",
            });
            const memory = insertMemory(db, {
                projectPath: "/repo/project",
                category: "CONFIG_VALUES",
                content: "timeout=5s",
            });

            const result = await tools.ctx_memory.execute(
                {
                    action: "update",
                    ids: [memory.id],
                    category: "CONSTRAINTS",
                    content: "timeout=5s",
                },
                toolContext("ses-primary", "general"),
            );

            expect(result).toBe(
                `Error: Memory content already exists as ID ${existing.id}; merge or archive duplicates instead.`,
            );
            expect(String(result)).not.toContain("UNIQUE constraint failed");
            expect(getMemoryById(db, memory.id)).toMatchObject({
                category: "CONFIG_VALUES",
                content: "timeout=5s",
            });
        });

        it("returns a friendly duplicate error after a unique-constraint fallback", async () => {
            const originalPrepare = db.prepare.bind(db);
            const originalExec = db.exec.bind(db);
            let inTx = false;
            (db as { exec: (sql: string) => unknown }).exec = (sql: string) => {
                const text = String(sql);
                if (/\bBEGIN\b/i.test(text)) inTx = true;
                try {
                    return originalExec(sql);
                } catch (error) {
                    inTx = false;
                    throw error;
                } finally {
                    if (/\bCOMMIT\b/i.test(text) || /\bROLLBACK\b/i.test(text)) inTx = false;
                }
            };
            (db as { prepare: (sql: string) => unknown }).prepare = (sql: string) => {
                const stmt = originalPrepare(sql);
                if (
                    sql.includes(
                        "FROM memories WHERE project_path = ? AND category = ? AND normalized_hash = ?",
                    )
                ) {
                    const originalGet = stmt.get.bind(stmt);
                    stmt.get = (...args: unknown[]) => (inTx ? undefined : originalGet(...args));
                }
                return stmt;
            };

            try {
                const existing = insertMemory(db, {
                    projectPath: "/repo/project",
                    category: "CONSTRAINTS",
                    content: "timeout=5s",
                });
                const memory = insertMemory(db, {
                    projectPath: "/repo/project",
                    category: "CONFIG_VALUES",
                    content: "cache_ttl=5m",
                });
                const result = await tools.ctx_memory.execute(
                    {
                        action: "update",
                        ids: [memory.id],
                        category: "CONSTRAINTS",
                        content: "timeout=5s",
                    },
                    toolContext("ses-primary", "general"),
                );

                expect(result).toBe(
                    `Error: Memory content already exists as ID ${existing.id}; merge or archive duplicates instead.`,
                );
                expect(String(result)).not.toContain("UNIQUE constraint failed");
                expect(getMemoryById(db, memory.id)).toMatchObject({
                    category: "CONFIG_VALUES",
                    content: "cache_ttl=5m",
                });
            } finally {
                (db as { prepare: typeof originalPrepare }).prepare = originalPrepare;
                (db as { exec: typeof originalExec }).exec = originalExec;
            }
        });

        it("returns a friendly duplicate error when the constraint code is remapped but the message matches", async () => {
            const originalPrepare = db.prepare.bind(db);
            const originalExec = db.exec.bind(db);
            let inTx = false;
            (db as { exec: (sql: string) => unknown }).exec = (sql: string) => {
                const text = String(sql);
                if (/\bBEGIN\b/i.test(text)) inTx = true;
                try {
                    return originalExec(sql);
                } catch (error) {
                    inTx = false;
                    throw error;
                } finally {
                    if (/\bCOMMIT\b/i.test(text) || /\bROLLBACK\b/i.test(text)) inTx = false;
                }
            };
            (db as { prepare: (sql: string) => unknown }).prepare = (sql: string) => {
                const stmt = originalPrepare(sql);
                if (
                    sql.includes(
                        "FROM memories WHERE project_path = ? AND category = ? AND normalized_hash = ?",
                    )
                ) {
                    const originalGet = stmt.get.bind(stmt);
                    stmt.get = (...args: unknown[]) => (inTx ? undefined : originalGet(...args));
                }
                if (sql.includes("UPDATE memories SET content = ?")) {
                    return {
                        run: () => {
                            const error = new Error(
                                "UNIQUE constraint failed: memories.project_path, memories.category, memories.normalized_hash",
                            ) as Error & { code?: string };
                            error.code = "SQLITE_ERROR";
                            throw error;
                        },
                    };
                }
                return stmt;
            };

            try {
                const existing = insertMemory(db, {
                    projectPath: "/repo/project",
                    category: "CONSTRAINTS",
                    content: "timeout=5s",
                });
                const memory = insertMemory(db, {
                    projectPath: "/repo/project",
                    category: "CONFIG_VALUES",
                    content: "cache_ttl=5m",
                });
                const result = await tools.ctx_memory.execute(
                    {
                        action: "update",
                        ids: [memory.id],
                        category: "CONSTRAINTS",
                        content: "timeout=5s",
                    },
                    toolContext("ses-primary", "general"),
                );

                expect(result).toBe(
                    `Error: Memory content already exists as ID ${existing.id}; merge or archive duplicates instead.`,
                );
                expect(String(result)).not.toContain("UNIQUE constraint failed");
                expect(getMemoryById(db, memory.id)).toMatchObject({
                    category: "CONFIG_VALUES",
                    content: "cache_ttl=5m",
                });
            } finally {
                (db as { prepare: typeof originalPrepare }).prepare = originalPrepare;
                (db as { exec: typeof originalExec }).exec = originalExec;
            }
        });

        it("rethrows authority errors instead of treating them as duplicates", async () => {
            const originalPrepare = db.prepare.bind(db);
            const memory = insertMemory(db, {
                projectPath: "/repo/project",
                category: "CONFIG_VALUES",
                content: "cache_ttl=5m",
            });
            (db as { prepare: (sql: string) => unknown }).prepare = (sql: string) => {
                const stmt = originalPrepare(sql);
                if (sql.includes("UPDATE memories SET content = ?")) {
                    return {
                        run: () => {
                            const error = new Error("authority is draining") as Error & {
                                code: string;
                            };
                            error.code = "authority_draining";
                            throw error;
                        },
                    };
                }
                return stmt;
            };

            let thrown: unknown;
            try {
                await tools.ctx_memory.execute(
                    {
                        action: "update",
                        ids: [memory.id],
                        content: "cache_ttl=10m",
                    },
                    toolContext("ses-primary", "general"),
                );
            } catch (error) {
                thrown = error;
            } finally {
                (db as { prepare: typeof originalPrepare }).prepare = originalPrepare;
            }

            expect(thrown).toBeInstanceOf(Error);
            expect(String(thrown)).toContain("authority is draining");
            expect(String(thrown)).not.toContain("already exists as ID");
            expect(getMemoryById(db, memory.id)).toMatchObject({
                category: "CONFIG_VALUES",
                content: "cache_ttl=5m",
            });
        });

        it("rolls back content updates when queueing the mutation fails", async () => {
            const memory = insertMemory(db, {
                projectPath: "/repo/project",
                category: "CONFIG_DEFAULTS",
                content: "cache_ttl=5m",
            });
            db.exec("DROP TABLE memory_mutation_log");

            let thrown: unknown;
            try {
                await tools.ctx_memory.execute(
                    {
                        action: "update",
                        ids: [memory.id],
                        content: "cache_ttl=10m",
                    },
                    toolContext("ses-dreamer", DREAMER_AGENT),
                );
            } catch (error) {
                thrown = error;
            }

            expect(String(thrown)).toContain("memory_mutation_log");
            expect(getMemoryById(db, memory.id)?.content).toBe("cache_ttl=5m");
        });
    });

    describe("#given merge action", () => {
        it("creates a canonical merged memory and archives source memories", async () => {
            const first = insertMemory(db, {
                projectPath: "/repo/project",
                category: "CONSTRAINTS",
                content: "Use bun for scripts",
            });
            const second = insertMemory(db, {
                projectPath: "/repo/project",
                category: "CONSTRAINTS",
                content: "Use bun for all scripts in this repo",
            });

            const result = await tools.ctx_memory.execute(
                {
                    action: "merge",
                    ids: [first.id, second.id],
                    content: "Use bun for all scripts in this repository.",
                },
                toolContext("ses-dreamer", DREAMER_AGENT),
            );

            expect(result).toContain("Merged memories");
            const activeMemories = getMemoriesByProject(db, "/repo/project");
            expect(activeMemories).toHaveLength(1);
            expect(activeMemories[0]?.content).toBe("Use bun for all scripts in this repository.");
            expect(getMemoryById(db, first.id)?.status).toBe("archived");
            expect(getMemoryById(db, second.id)?.status).toBe("archived");
            expect(getProjectMemoryEpoch(db, "/repo/project")).toBe(0);
            expect(getMutationRows(db, "/repo/project", [first.id, second.id])).toMatchObject([
                {
                    mutationType: "superseded",
                    targetMemoryId: first.id,
                    supersededById: activeMemories[0]?.id,
                },
                {
                    mutationType: "superseded",
                    targetMemoryId: second.id,
                    supersededById: activeMemories[0]?.id,
                },
            ]);
            const canonical = activeMemories[0];
            db.prepare("UPDATE memories SET updated_at = ? WHERE id = ?").run(
                canonical.createdAt + 1000,
                canonical.id,
            );
            const fetched = await tools.ctx_memory.execute(
                { action: "get", ids: [canonical.id] },
                toolContext("ses-dreamer", DREAMER_AGENT),
            );
            expect(fetched).toContain(
                `${new Date(canonical.createdAt).toISOString()} | ${canonical.content}`,
            );
        });

        it("queues an update row when an existing canonical memory content changes", async () => {
            const canonical = insertMemory(db, {
                projectPath: "/repo/project",
                category: "CONSTRAINTS",
                content: "Use bun for scripts",
            });
            const duplicate = insertMemory(db, {
                projectPath: "/repo/project",
                category: "CONSTRAINTS",
                content: "Use bun for all scripts",
            });

            const result = await tools.ctx_memory.execute(
                {
                    action: "merge",
                    ids: [canonical.id, duplicate.id],
                    content: "USE BUN FOR SCRIPTS",
                },
                toolContext("ses-dreamer", DREAMER_AGENT),
            );

            expect(result).toContain(`canonical memory [ID: ${canonical.id}]`);
            expect(getMemoryById(db, canonical.id)?.content).toBe("USE BUN FOR SCRIPTS");
            expect(
                getMutationRows(db, "/repo/project", [canonical.id, duplicate.id]),
            ).toMatchObject([
                {
                    mutationType: "superseded",
                    targetMemoryId: duplicate.id,
                    supersededById: canonical.id,
                },
                {
                    mutationType: "update",
                    targetMemoryId: canonical.id,
                    newContent: "USE BUN FOR SCRIPTS",
                },
            ]);
        });

        it("rejects a PRIMARY-agent merge that includes another project's memory", async () => {
            const own = insertMemory(db, {
                projectPath: "/repo/project",
                category: "CONSTRAINTS",
                content: "Use bun for scripts",
            });
            const foreign = insertMemory(db, {
                projectPath: "/repo/other-project",
                category: "CONSTRAINTS",
                content: "Use bun for build scripts",
            });

            const result = await tools.ctx_memory.execute(
                {
                    action: "merge",
                    ids: [own.id, foreign.id],
                    content: "Use bun for all scripts in this repository.",
                },
                toolContext("ses-primary", "general"),
            );

            // Cross-identity consolidation is the dreamer's job; a primary agent
            // is refused before any id is inspected (no existence oracle).
            expect(result).toBe("Error: Action 'merge' is not allowed in this context.");
            expect(getMemoryById(db, own.id)?.status).toBe("active");
            expect(getMemoryById(db, foreign.id)?.status).toBe("active");
            expect(getMutationRows(db, "/repo/other-project", [foreign.id])).toHaveLength(0);
        });

        it("rejects archived or superseded memories for primary-agent merge", async () => {
            const archived = insertMemory(db, {
                projectPath: "/repo/project",
                category: "CONSTRAINTS",
                content: "Use bun for scripts",
            });
            const active = insertMemory(db, {
                projectPath: "/repo/project",
                category: "CONSTRAINTS",
                content: "Use bun for test scripts",
            });
            db.prepare("UPDATE memories SET status = 'archived' WHERE id = ?").run(archived.id);

            const result = await tools.ctx_memory.execute(
                {
                    action: "merge",
                    ids: [archived.id, active.id],
                    content: "Use bun for scripts",
                },
                toolContext("ses-primary", "general"),
            );

            expect(result).toBe("Error: Action 'merge' is not allowed in this context.");
            expect(getMemoryById(db, archived.id)?.status).toBe("archived");
            expect(getMemoryById(db, active.id)?.status).toBe("active");
        });

        it("keeps dreamer able to curate archived memories during merge", async () => {
            const archived = insertMemory(db, {
                projectPath: "/repo/project",
                category: "CONSTRAINTS",
                content: "Use bun for scripts",
            });
            const active = insertMemory(db, {
                projectPath: "/repo/project",
                category: "CONSTRAINTS",
                content: "Use bun for test scripts",
            });
            db.prepare("UPDATE memories SET status = 'archived' WHERE id = ?").run(archived.id);

            const result = await tools.ctx_memory.execute(
                {
                    action: "merge",
                    ids: [archived.id, active.id],
                    content: "Use bun for scripts",
                },
                toolContext("ses-dreamer", DREAMER_AGENT),
            );

            expect(result).toContain(`canonical memory [ID: ${archived.id}]`);
            expect(getMemoryById(db, archived.id)?.status).toBe("active");
            expect(getMemoryById(db, active.id)?.status).toBe("archived");
        });

        it("rejects malformed or duplicate merge ids", async () => {
            const first = insertMemory(db, {
                projectPath: "/repo/project",
                category: "CONSTRAINTS",
                content: "Use bun for scripts",
            });
            const second = insertMemory(db, {
                projectPath: "/repo/project",
                category: "CONSTRAINTS",
                content: "Use bun for tests",
            });

            const malformed = await tools.ctx_memory.execute(
                {
                    action: "merge",
                    ids: [first.id, second.id + 0.5],
                    content: "Use bun for all scripts.",
                },
                toolContext("ses-dreamer", DREAMER_AGENT),
            );
            const duplicate = await tools.ctx_memory.execute(
                {
                    action: "merge",
                    ids: [first.id, first.id],
                    content: "Use bun for scripts.",
                },
                toolContext("ses-dreamer", DREAMER_AGENT),
            );

            expect(malformed).toContain("integer memory IDs");
            expect(duplicate).toContain("distinct memory IDs");
            expect(getMemoryById(db, first.id)?.status).toBe("active");
            expect(getMemoryById(db, second.id)?.status).toBe("active");
        });

        it("queues superseded rows under each affected project identity when merging across identities", async () => {
            const first = insertMemory(db, {
                projectPath: "/repo/project-a",
                category: "CONSTRAINTS",
                content: "Use bun for scripts",
            });
            const second = insertMemory(db, {
                projectPath: "/repo/project-a",
                category: "CONSTRAINTS",
                content: "Use bun for test scripts",
            });
            const third = insertMemory(db, {
                projectPath: "/repo/project-b",
                category: "CONSTRAINTS",
                content: "Use bun for build scripts",
            });

            const result = await tools.ctx_memory.execute(
                {
                    action: "merge",
                    ids: [first.id, second.id, third.id],
                    content: "Use bun for all scripts in this repository.",
                },
                toolContext("ses-dreamer", DREAMER_AGENT),
            );

            expect(result).toContain("Merged memories");
            expect(getProjectMemoryEpoch(db, "/repo/project-a")).toBe(0);
            expect(getProjectMemoryEpoch(db, "/repo/project-b")).toBe(0);
            expect(getMutationRows(db, "/repo/project-a", [first.id, second.id])).toMatchObject([
                { mutationType: "superseded", targetMemoryId: first.id },
                { mutationType: "superseded", targetMemoryId: second.id },
            ]);
            expect(getMutationRows(db, "/repo/project-b", [third.id])).toMatchObject([
                { mutationType: "superseded", targetMemoryId: third.id },
            ]);
        });
    });

    describe("#given archive action", () => {
        it("lets the dreamer archive a memory and stores the reason in metadata", async () => {
            const survivor = insertMemory(db, {
                projectPath: "/repo/project",
                category: "KNOWN_ISSUES",
                content: "Current issue entry",
            });
            const memory = insertMemory(db, {
                projectPath: "/repo/project",
                category: "KNOWN_ISSUES",
                content: "Old issue entry",
            });

            const result = await tools.ctx_memory.execute(
                {
                    action: "archive",
                    ids: [memory.id],
                    reason: "Removed subsystem no longer exists",
                    superseded_by: survivor.id,
                },
                toolContext("ses-dreamer", DREAMER_AGENT),
            );

            expect(result).toContain("Archived memory");
            expect(getMemoryById(db, memory.id)?.metadataJson).toContain(
                "Removed subsystem no longer exists",
            );
            expect(getMemoryById(db, memory.id)?.supersededByMemoryId).toBe(survivor.id);
            expect(getProjectMemoryEpoch(db, "/repo/project")).toBe(0);
            expect(getMutationRows(db, "/repo/project", [memory.id])).toMatchObject([
                {
                    mutationType: "superseded",
                    targetMemoryId: memory.id,
                    supersededById: survivor.id,
                },
            ]);
        });
    });

    describe("#given disabled memory", () => {
        const disabledDeps = () => ({
            db,
            resolveProjectPath: () => "/repo/project",
            memoryEnabled: false,
            embeddingEnabled: false,
        });

        it("returns disabled message for all primary actions (write + update)", async () => {
            const disabledTools = createCtxMemoryTools(disabledDeps());

            const results = await Promise.all([
                disabledTools.ctx_memory.execute(
                    { action: "write", category: "USER_DIRECTIVES", content: "x" },
                    toolContext(),
                ),
                disabledTools.ctx_memory.execute(
                    { action: "update", ids: [1], content: "x" },
                    toolContext(),
                ),
            ]);

            expect(results).toEqual([
                "Cross-session memory is disabled for this project.",
                "Cross-session memory is disabled for this project.",
            ]);
        });

        it("returns disabled message for all dreamer actions (archive + merge + get)", async () => {
            const disabledTools = createCtxMemoryTools(disabledDeps());

            const results = await Promise.all([
                disabledTools.ctx_memory.execute(
                    { action: "archive", ids: [1] },
                    toolContext("ses-dream", DREAMER_AGENT),
                ),
                disabledTools.ctx_memory.execute(
                    { action: "merge", ids: [1, 2], content: "x" },
                    toolContext("ses-dream", DREAMER_AGENT),
                ),
                disabledTools.ctx_memory.execute(
                    { action: "get", ids: [1] },
                    toolContext("ses-dream", DREAMER_AGENT),
                ),
            ]);

            expect(results).toEqual([
                "Cross-session memory is disabled for this project.",
                "Cross-session memory is disabled for this project.",
                "Cross-session memory is disabled for this project.",
            ]);
        });
    });

    describe("#given restricted actions", () => {
        // Primary set = write/update. archive/merge/get/list are dreamer-only.
        const PRIMARY_ACTIONS = ["write", "update"] as const;

        it("keeps the dreamer-only `list` action in the schema so OpenCode can deliver it to execute", () => {
            const primaryTools = createCtxMemoryTools({
                db,
                resolveProjectPath: () => "/repo/project",
                memoryEnabled: true,
                embeddingEnabled: false,
                allowedActions: [...PRIMARY_ACTIONS],
            });

            const actionSchema = primaryTools.ctx_memory.args.action as unknown as {
                safeParse: (value: unknown) => { success: boolean };
            };

            expect(actionSchema.safeParse("list").success).toBe(false);
            expect(actionSchema.safeParse("archive").success).toBe(false);
            expect(actionSchema.safeParse("merge").success).toBe(false);
            expect(actionSchema.safeParse("get").success).toBe(false);
            expect(actionSchema.safeParse("write").success).toBe(true);
            expect(actionSchema.safeParse("update").success).toBe(true);
            // verified/classify are no longer tool actions (host-applied tasks).
            expect(actionSchema.safeParse("classify").success).toBe(false);
            expect(actionSchema.safeParse("verified").success).toBe(false);
        });

        it("rejects the dreamer-only `list` action for primary-agent tool instances", async () => {
            const primaryTools = createCtxMemoryTools({
                db,
                resolveProjectPath: () => "/repo/project",
                memoryEnabled: true,
                embeddingEnabled: false,
                allowedActions: [...PRIMARY_ACTIONS],
            });

            const result = await primaryTools.ctx_memory.execute({ action: "list" }, toolContext());

            expect(result).toContain("not allowed");
        });

        it.each([
            "archive",
            "merge",
            "get",
        ] as const)("rejects %s for a PRIMARY agent (write + update only)", async (action) => {
            const memory = insertMemory(db, {
                projectPath: "/repo/project",
                category: "KNOWN_ISSUES",
                content: "Stale fact the agent spotted mid-session.",
            });
            const primaryTools = createCtxMemoryTools({
                db,
                resolveProjectPath: () => "/repo/project",
                memoryEnabled: true,
                embeddingEnabled: false,
                allowedActions: [...PRIMARY_ACTIONS],
            });

            const result = await primaryTools.ctx_memory.execute(
                { action, ids: [memory.id], content: "x" },
                toolContext(),
            );

            expect(result).toContain("not allowed");
            expect(getMemoryById(db, memory.id)?.status).toBe("active");
        });

        it("allows dreamer sessions to use the dreamer-only `list` action on the shared tool", async () => {
            insertMemory(db, {
                projectPath: "/repo/project",
                category: "USER_DIRECTIVES",
                content: "Keep replies concise.",
            });
            const primaryTools = createCtxMemoryTools({
                db,
                resolveProjectPath: () => "/repo/project",
                memoryEnabled: true,
                embeddingEnabled: false,
                allowedActions: [...PRIMARY_ACTIONS],
            });

            const result = await primaryTools.ctx_memory.execute(
                { action: "list" },
                toolContext("ses-dream", "dreamer"),
            );

            expect(result).toContain("Found 1 active memory");
        });
    });

    describe("#given limit is advertised only on the dreamer list tool (issue 575)", () => {
        it("omits limit from the primary ctx_memory schema and keeps it on ctx_memory_list", () => {
            expect(Object.keys(tools.ctx_memory.args)).not.toContain("limit");
            expect(Object.keys(listTools.ctx_memory_list.args)).toContain("limit");
        });

        it("still validates and runs an older primary call that carries limit, and the list tool still applies it", async () => {
            const first = insertMemory(db, {
                projectPath: "/repo/project",
                category: "CONSTRAINTS",
                content: "First durable constraint.",
            });
            insertMemory(db, {
                projectPath: "/repo/project",
                category: "CONSTRAINTS",
                content: "Second durable constraint.",
            });

            // OpenCode wraps plugin args in a non-strict object schema, so an
            // unknown `limit` from a replayed call must not fail validation. The
            // replayed call carries the now-required action-irrelevant filler a
            // provider would send (issue 793); `write` still ignores limit.
            const hostSchema = tool.schema.object(tools.ctx_memory.args);
            expect(
                hostSchema.safeParse({
                    action: "write",
                    ids: [],
                    content: "Replayed durable constraint.",
                    category: "CONSTRAINTS",
                    limit: 5,
                }).success,
            ).toBe(true);
            const replayed = await tools.ctx_memory.execute(
                {
                    action: "write",
                    ids: [],
                    content: "Replayed durable constraint.",
                    category: "CONSTRAINTS",
                    limit: 5,
                },
                toolContext(),
            );
            expect(replayed).toContain("Saved memory [ID: 3] in CONSTRAINTS.");

            const listed = await listTools.ctx_memory_list.execute(
                { limit: 1 },
                dreamerToolContext("/repo/project"),
            );
            expect(listed).toContain("Found 1 active memory");
        });
    });

    describe("#given content update invalidates classification", () => {
        it("an `update` to content RESETS a prior shareable=1 and clears classified_at (fail closed on re-edit)", async () => {
            const memory = insertMemory(db, {
                projectPath: "/repo/project",
                category: "PROJECT_RULES",
                content: "Historian runs as a hidden subagent.",
            });
            // The classify task (host-side) had marked it shareable + classified.
            setMemoryClassification(db, memory.id, { shareable: true, importance: 70 });
            expect(getMemoryById(db, memory.id)).toMatchObject({ shareable: 1 });
            expect(getUnclassifiedMemoryIds(db, [memory.id])).toEqual([]); // classified

            // A later content edit (primary agent) must invalidate the stale flag
            // AND clear classified_at so the changed fact is re-scored.
            const res = await tools.ctx_memory.execute(
                {
                    action: "update",
                    ids: [memory.id],
                    content: "Historian runs as a hidden subagent at endpoint 192.168.1.9.",
                },
                toolContext("ses-primary"),
            );
            expect(res).not.toContain("Error");
            expect(getMemoryById(db, memory.id)).toMatchObject({ shareable: 0 });
            expect(getUnclassifiedMemoryIds(db, [memory.id])).toEqual([memory.id]); // re-scorable
        });
    });

    describe("#given get action", () => {
        it("keeps the creation timestamp after a search hit touches the memory", async () => {
            const created = "2025-01-02T03:04:05.000Z";
            const retrieved = "2025-04-05T06:07:08.000Z";
            const clock = spyOn(Date, "now").mockReturnValue(Date.parse(created));
            try {
                const memory = insertMemory(db, {
                    projectPath: "/repo/project",
                    category: "CONSTRAINTS",
                    content: "Keep the lantern switch accessible.",
                });
                const get = () =>
                    tools.ctx_memory.execute(
                        { action: "get", ids: [memory.id] },
                        toolContext("ses-dream", DREAMER_AGENT),
                    );
                const before = await get();

                clock.mockReturnValue(Date.parse(retrieved));
                expect(
                    await unifiedSearch(db, "ses-search", "/repo/project", "lantern", {
                        sources: ["memory"],
                        embeddingEnabled: false,
                        measurementDisabled: true,
                    }),
                ).toMatchObject([{ source: "memory", memoryId: memory.id }]);
                expect(getMemoryById(db, memory.id)).toMatchObject({
                    retrievalCount: 1,
                    updatedAt: Date.parse(retrieved),
                });

                expect(await get()).toBe(before);
                const lines = String(before).split("\n");
                const columns = (line: string) => line.split("|").map((column) => column.trim());
                expect(lines[0]).toBe("Found 1 active memory:");
                expect(columns(lines[2])).toEqual([
                    "ID",
                    "CATEGORY",
                    "STATUS",
                    "VERIFY",
                    "CREATED",
                    "CONTENT",
                ]);
                expect(columns(lines[4])).toEqual([
                    String(memory.id),
                    "CONSTRAINTS",
                    "active",
                    "unverified",
                    created,
                    memory.content,
                ]);

                const listed = await listTools.ctx_memory_list.execute(
                    {},
                    dreamerToolContext("/repo/project"),
                );
                expect(listed).toContain("| UPDATED");
                expect(listed).toContain(`${retrieved} | ${memory.content}`);
            } finally {
                clock.mockRestore();
            }
        });

        it("returns an own-project memory by id", async () => {
            const memory = insertMemory(db, {
                projectPath: "/repo/project",
                category: "CONSTRAINTS",
                content: "Always run bun before shipping.",
            });
            const result = await tools.ctx_memory.execute(
                { action: "get", ids: [memory.id] },
                toolContext("ses-dream", DREAMER_AGENT),
            );
            expect(result).toContain(`Found 1 active memory`);
            expect(result).toContain(String(memory.id));
            expect(result).toContain("Always run bun before shipping.");
        });

        it("unwraps imitated reduced get calls without overriding real arguments", async () => {
            const memory = insertMemory(db, {
                projectPath: "/repo/project",
                category: "CONSTRAINTS",
                content: "Run the focused test suite.",
            });
            const plain = await tools.ctx_memory.execute(
                { action: "get", ids: [memory.id] },
                toolContext("ses-dream", DREAMER_AGENT),
            );
            const imitated = await tools.ctx_memory.execute(
                {
                    reduced: true,
                    summary: JSON.stringify({ action: "get", ids: [memory.id] }),
                },
                toolContext("ses-dream", DREAMER_AGENT),
            );
            const malformed = await tools.ctx_memory.execute(
                { reduced: true, summary: "not JSON" },
                toolContext("ses-dream", DREAMER_AGENT),
            );
            const realArguments = await tools.ctx_memory.execute(
                {
                    action: "get",
                    ids: [memory.id],
                    reduced: true,
                    summary: JSON.stringify({ action: "archive", ids: [memory.id] }),
                },
                toolContext("ses-dream", DREAMER_AGENT),
            );

            expect(imitated).toBe(plain);
            expect(malformed).toBe("Error: Action 'undefined' is not allowed in this context.");
            expect(realArguments).toBe(plain);
            expect(getMemoryById(db, memory.id)?.status).toBe("active");
        });

        it("labels archived rows with their status instead of hiding them", async () => {
            const memory = insertMemory(db, {
                projectPath: "/repo/project",
                category: "KNOWN_ISSUES",
                content: "Retired issue entry the user just referenced.",
            });
            db.prepare("UPDATE memories SET status = 'archived' WHERE id = ?").run(memory.id);

            const result = await tools.ctx_memory.execute(
                { action: "get", ids: [memory.id] },
                toolContext("ses-dream", DREAMER_AGENT),
            );
            expect(result).toContain(String(memory.id));
            expect(result).toContain("archived");
            expect(result).toContain("Retired issue entry the user just referenced.");
        });

        it("surfaces a foreign shared-category memory (workspace visibility)", async () => {
            db.exec(`
                INSERT INTO workspaces (id, name, created_at, updated_at, share_categories)
                VALUES (1, 'ws', 1, 1, '["CONSTRAINTS"]');
                INSERT INTO workspace_members (workspace_id, project_path, display_name, display_path, added_at)
                VALUES (1, '/repo/project', 'Own', '/repo/project', 1),
                       (1, '/repo/foreign', 'Foreign', '/repo/foreign', 1);
            `);
            const foreign = insertMemory(db, {
                projectPath: "/repo/foreign",
                category: "CONSTRAINTS",
                content: "Foreign shared constraint.",
            });

            db.prepare("UPDATE memories SET shareable = 1, scope = 'project' WHERE id = ?").run(
                foreign.id,
            );
            const result = await tools.ctx_memory.execute(
                { action: "get", ids: [foreign.id] },
                toolContext("ses-dream", DREAMER_AGENT),
            );
            expect(result).toContain(String(foreign.id));
            expect(result).toContain("Foreign shared constraint.");
        });

        it("hides foreign private, archived, and expired rows in a shared category", async () => {
            db.exec(`
                INSERT INTO workspaces (id, name, created_at, updated_at, share_categories)
                VALUES (1, 'ws', 1, 1, '["CONSTRAINTS"]');
                INSERT INTO workspace_members (workspace_id, project_path, display_name, display_path, added_at)
                VALUES (1, '/repo/project', 'Own', '/repo/project', 1),
                       (1, '/repo/foreign', 'Foreign', '/repo/foreign', 1);
            `);
            const privateMemory = insertMemory(db, {
                projectPath: "/repo/foreign",
                category: "CONSTRAINTS",
                content: "private foreign memory",
            });
            const archived = insertMemory(db, {
                projectPath: "/repo/foreign",
                category: "CONSTRAINTS",
                content: "archived foreign memory",
            });
            const expired = insertMemory(db, {
                projectPath: "/repo/foreign",
                category: "CONSTRAINTS",
                content: "expired foreign memory",
            });
            db.prepare(
                "UPDATE memories SET shareable = 1, scope = 'project', status = 'archived' WHERE id = ?",
            ).run(archived.id);
            db.prepare(
                "UPDATE memories SET shareable = 1, scope = 'project', expires_at = 0 WHERE id = ?",
            ).run(expired.id);
            const result = await tools.ctx_memory.execute(
                { action: "get", ids: [privateMemory.id, archived.id, expired.id] },
                toolContext("ses-dream", DREAMER_AGENT),
            );
            for (const memory of [privateMemory, archived, expired]) {
                expect(result).toContain(
                    `id ${memory.id}: not found or not visible from this project`,
                );
                expect(result).not.toContain(memory.content);
            }
        });

        it("reports a foreign non-shared-category memory as not visible (no existence oracle)", async () => {
            db.exec(`
                INSERT INTO workspaces (id, name, created_at, updated_at, share_categories)
                VALUES (1, 'ws', 1, 1, '["CONSTRAINTS"]');
                INSERT INTO workspace_members (workspace_id, project_path, display_name, display_path, added_at)
                VALUES (1, '/repo/project', 'Own', '/repo/project', 1),
                       (1, '/repo/foreign', 'Foreign', '/repo/foreign', 1);
            `);
            const foreign = insertMemory(db, {
                projectPath: "/repo/foreign",
                category: "ARCHITECTURE",
                content: "Foreign architecture hidden by the share policy.",
            });

            const result = await tools.ctx_memory.execute(
                { action: "get", ids: [foreign.id] },
                toolContext("ses-dream", DREAMER_AGENT),
            );
            // The id must be reported as not visible, NOT as a normal hit.
            expect(result).toContain(
                `id ${foreign.id}: not found or not visible from this project`,
            );
            expect(result).not.toContain("Foreign architecture hidden by the share policy.");
        });

        it("rejects >20 ids with a clear error and emits nothing", async () => {
            const ids = Array.from({ length: 21 }, (_, i) => i + 1);
            const result = await tools.ctx_memory.execute(
                { action: "get", ids },
                toolContext("ses-dream", DREAMER_AGENT),
            );
            expect(result).toContain("at most 20");
        });

        it("returns a per-id report mixing hits and misses in call order", async () => {
            const own = insertMemory(db, {
                projectPath: "/repo/project",
                category: "CONSTRAINTS",
                content: "Own constraint present.",
            });
            const missing = 999_999;

            const result = await tools.ctx_memory.execute(
                { action: "get", ids: [own.id, missing] },
                toolContext("ses-dream", DREAMER_AGENT),
            );
            expect(result).toContain(String(own.id));
            expect(result).toContain("Own constraint present.");
            expect(result).toContain(`id ${missing}: not found or not visible from this project`);
        });

        it("answers several ids with one table, in call order, and the misses after it", async () => {
            const first = insertMemory(db, {
                projectPath: "/repo/project",
                category: "CONSTRAINTS",
                content: "First constraint asked second.",
            });
            const second = insertMemory(db, {
                projectPath: "/repo/project",
                category: "CONSTRAINTS",
                content: "Second constraint asked first.",
            });

            const result = String(
                await tools.ctx_memory.execute(
                    { action: "get", ids: [second.id, 999_001, first.id, 999_002] },
                    toolContext("ses-dream", DREAMER_AGENT),
                ),
            );
            expect(result.startsWith("Found 2 active memories:\n\nID")).toBe(true);
            expect(result.split("Found ").length - 1).toBe(1);
            expect(result.split("| CREATED").length - 1).toBe(1);
            expect(result.split("| CONTENT").length - 1).toBe(1);
            expect(result.indexOf("Second constraint asked first.")).toBeLessThan(
                result.indexOf("First constraint asked second."),
            );
            expect(
                result.endsWith(
                    "\n\nid 999001: not found or not visible from this project\nid 999002: not found or not visible from this project",
                ),
            ).toBe(true);
        });
    });

    describe("required-all filler", () => {
        const isolatedWrite = async (args: Record<string, unknown>) => {
            const isolated = createTestDb();
            try {
                const isolatedTools = createCtxMemoryTools({
                    db: isolated,
                    resolveProjectPath: () => "/repo/project",
                    memoryEnabled: true,
                    embeddingEnabled: false,
                });
                return await isolatedTools.ctx_memory.execute(args, toolContext());
            } finally {
                closeQuietly(isolated);
            }
        };

        it("write ignores ids/limit/reason filler, including ids:[0]", async () => {
            const clean = await isolatedWrite({
                action: "write",
                category: "PROJECT_RULES",
                content: "Same standalone fact.",
            });
            const filler = await isolatedWrite({
                action: "write",
                category: "PROJECT_RULES",
                content: "Same standalone fact.",
                ids: [1],
                limit: 0,
                reason: "",
            });
            const zeroIds = await isolatedWrite({
                action: "write",
                category: "PROJECT_RULES",
                content: "Same standalone fact.",
                ids: [0],
                limit: 0,
                reason: "",
            });
            expect(filler).toBe(clean);
            expect(zeroIds).toBe(clean);
            expect(clean).toContain("Saved memory [ID: 1] in PROJECT_RULES.");
        });

        it("archive with empty reason and unused-field filler matches a clean dreamer archive", async () => {
            const run = async (archiveArgs: Record<string, unknown>) => {
                const isolated = createTestDb();
                try {
                    const isolatedTools = createCtxMemoryTools({
                        db: isolated,
                        resolveProjectPath: () => "/repo/project",
                        memoryEnabled: true,
                        embeddingEnabled: false,
                    });
                    const created = await isolatedTools.ctx_memory.execute(
                        {
                            action: "write",
                            category: "PROJECT_RULES",
                            content: "Archive this fact.",
                        },
                        toolContext(),
                    );
                    expect(created).toContain("Saved memory [ID: 1]");
                    // The dreamer's archive needs a same-category survivor (id 2).
                    await isolatedTools.ctx_memory.execute(
                        { action: "write", category: "PROJECT_RULES", content: "Survivor fact." },
                        toolContext(),
                    );
                    return await isolatedTools.ctx_memory.execute(
                        archiveArgs,
                        toolContext("ses-dream", DREAMER_AGENT),
                    );
                } finally {
                    closeQuietly(isolated);
                }
            };
            const clean = await run({ action: "archive", ids: [1], superseded_by: 2 });
            const filler = await run({
                action: "archive",
                ids: [1],
                content: "",
                category: "PROJECT_RULES",
                limit: 0,
                reason: "",
                superseded_by: 2,
            });
            expect(filler).toBe(clean);
            expect(clean).toContain("Archived memory [ID: 1]");
        });

        it("update/get/merge ignore unused-field filler and match the clean call", async () => {
            const seed = async () => {
                const isolated = createTestDb();
                const isolatedTools = createCtxMemoryTools({
                    db: isolated,
                    resolveProjectPath: () => "/repo/project",
                    memoryEnabled: true,
                    embeddingEnabled: false,
                });
                await isolatedTools.ctx_memory.execute(
                    {
                        action: "write",
                        category: "PROJECT_RULES",
                        content: "Original fact.",
                    },
                    toolContext(),
                );
                await isolatedTools.ctx_memory.execute(
                    {
                        action: "write",
                        category: "PROJECT_RULES",
                        content: "Duplicate fact to merge.",
                    },
                    toolContext(),
                );
                return { isolated, isolatedTools };
            };

            const updateCleanDb = await seed();
            const updateFillerDb = await seed();
            const getCleanDb = await seed();
            const getFillerDb = await seed();
            const mergeCleanDb = await seed();
            const mergeFillerDb = await seed();
            try {
                const updateClean = await updateCleanDb.isolatedTools.ctx_memory.execute(
                    { action: "update", ids: [1], content: "Updated fact." },
                    toolContext(),
                );
                const updateFiller = await updateFillerDb.isolatedTools.ctx_memory.execute(
                    {
                        action: "update",
                        ids: [1],
                        content: "Updated fact.",
                        category: "PROJECT_RULES",
                        limit: 0,
                        reason: "",
                    },
                    toolContext(),
                );
                const getClean = await getCleanDb.isolatedTools.ctx_memory.execute(
                    { action: "get", ids: [1] },
                    toolContext("ses-dream", DREAMER_AGENT),
                );
                const getFiller = await getFillerDb.isolatedTools.ctx_memory.execute(
                    {
                        action: "get",
                        ids: [1],
                        content: "",
                        category: "PROJECT_RULES",
                        limit: 0,
                        reason: "",
                    },
                    toolContext("ses-dream", DREAMER_AGENT),
                );
                const mergeClean = await mergeCleanDb.isolatedTools.ctx_memory.execute(
                    {
                        action: "merge",
                        ids: [1, 2],
                        content: "Merged standalone fact.",
                    },
                    toolContext("ses-dream", DREAMER_AGENT),
                );
                const mergeFiller = await mergeFillerDb.isolatedTools.ctx_memory.execute(
                    {
                        action: "merge",
                        ids: [1, 2],
                        content: "Merged standalone fact.",
                        category: "PROJECT_RULES",
                        limit: 0,
                        reason: "",
                    },
                    toolContext("ses-dream", DREAMER_AGENT),
                );
                const stamp = /\d{4}-\d{2}-\d{2}T[\d:.]+Z/g;
                expect(updateFiller).toBe(updateClean);
                expect(getFiller.replace(stamp, "<ts>")).toBe(getClean.replace(stamp, "<ts>"));
                expect(mergeFiller).toBe(mergeClean);
            } finally {
                closeQuietly(updateCleanDb.isolated);
                closeQuietly(updateFillerDb.isolated);
                closeQuietly(getCleanDb.isolated);
                closeQuietly(getFillerDb.isolated);
                closeQuietly(mergeCleanDb.isolated);
                closeQuietly(mergeFillerDb.isolated);
            }
        });

        it("keeps unused ids and category filler inert under an active dreamer category scope", async () => {
            const run = async (action: "write" | "get" | "list", filler: boolean) => {
                const isolated = createTestDb();
                try {
                    const projectRule = insertMemory(isolated, {
                        projectPath: "/repo/project",
                        category: "PROJECT_RULES",
                        content: "Different scoped fact.",
                    });
                    const architecture = insertMemory(isolated, {
                        projectPath: "/repo/project",
                        category: "ARCHITECTURE",
                        content: "Scoped architecture fact.",
                    });
                    writeTaskStateJson(
                        isolated,
                        "/repo/project",
                        "curate",
                        JSON.stringify({ curate: { cursor: 0, activeCategory: "ARCHITECTURE" } }),
                    );
                    const isolatedDeps = {
                        db: isolated,
                        resolveProjectPath: () => "/repo/project",
                        memoryEnabled: true,
                        embeddingEnabled: false,
                    };
                    const isolatedTools = createCtxMemoryTools(isolatedDeps);
                    const isolatedListTools = createCtxMemoryListTools(isolatedDeps);
                    const args =
                        action === "write"
                            ? {
                                  action,
                                  category: "ARCHITECTURE",
                                  content: "New scoped architecture fact.",
                                  ...(filler
                                      ? { ids: [projectRule.id], limit: 0, reason: "" }
                                      : {}),
                              }
                            : action === "get"
                              ? {
                                    action,
                                    ids: [architecture.id],
                                    ...(filler
                                        ? {
                                              content: "",
                                              category: "PROJECT_RULES",
                                              limit: 0,
                                              reason: "",
                                          }
                                        : {}),
                                }
                              : {
                                    action,
                                    category: "ARCHITECTURE",
                                    ...(filler
                                        ? {
                                              ids: [projectRule.id],
                                              content: "",
                                              limit: 0,
                                              reason: "",
                                          }
                                        : {}),
                                };
                    const context = toolContext("ses-dreamer", DREAMER_AGENT);
                    return action === "list"
                        ? await isolatedListTools.ctx_memory_list.execute(args as never, context)
                        : await isolatedTools.ctx_memory.execute(args, context);
                } finally {
                    closeQuietly(isolated);
                }
            };
            const stamp = /\d{4}-\d{2}-\d{2}T[\d:.]+Z/g;
            const clean = {
                write: await run("write", false),
                get: (await run("get", false)).replace(stamp, "<ts>"),
                list: (await run("list", false)).replace(stamp, "<ts>"),
            };
            const filler = {
                write: await run("write", true),
                get: (await run("get", true)).replace(stamp, "<ts>"),
                list: (await run("list", true)).replace(stamp, "<ts>"),
            };

            expect(filler).toEqual(clean);
            expect(clean.write).toContain("Saved memory");
            expect(clean.get).toContain("Scoped architecture fact");
            expect(clean.list).toContain("Scoped architecture fact");
        });

        it("list treats limit 0 as the default and filler ids do not bypass the dreamer-only gate", async () => {
            for (const label of ["one", "two", "three"]) {
                insertMemory(db, {
                    projectPath: "/repo/project",
                    category: "PROJECT_RULES",
                    content: `List filler ${label}.`,
                });
            }
            const dreamer = toolContext("ses-dreamer", DREAMER_AGENT);
            const clean = await listTools.ctx_memory_list.execute({}, dreamer);
            const filler = await listTools.ctx_memory_list.execute(
                {
                    ids: [1],
                    content: "",
                    category: "PROJECT_RULES",
                    limit: 0,
                    reason: "",
                } as never,
                dreamer,
            );
            const primaryFiller = await listTools.ctx_memory_list.execute(
                {
                    ids: [1],
                    content: "",
                    category: "PROJECT_RULES",
                    limit: 0,
                    reason: "",
                } as never,
                toolContext(),
            );
            expect(filler).toBe(clean);
            expect(clean).toContain("Found 3 active memories");
            expect(primaryFiller).toBe(
                "Error: ctx_memory_list is only available to the dreamer agent.",
            );
        });
    });

    describe("issue 793 required provider schema", () => {
        it("advertises action, content, category and ids as required", () => {
            // Argument-dropping providers (InferenceNet via OpenRouter) only
            // emit required properties, so the key arguments must be required
            // for the calls to arrive complete. `reason` stays optional.
            const jsonSchema = tool.schema.toJSONSchema(
                tool.schema.object(tools.ctx_memory.args ?? {}),
            ) as { required?: string[] };
            expect(jsonSchema.required?.sort()).toEqual(["action", "category", "content", "ids"]);
        });

        it("describes the portable filler for action-inapplicable arguments", () => {
            const jsonSchema = tool.schema.toJSONSchema(
                tool.schema.object(tools.ctx_memory.args ?? {}),
            ) as { properties?: Record<string, { description?: string }> };
            for (const field of ["content", "category", "ids"]) {
                expect(jsonSchema.properties?.[field]?.description).toContain("Send on every call");
            }
            // write|update are the only advertised actions, so the content
            // description names them and `ids` documents the write empty list.
            expect(jsonSchema.properties?.content?.description).toContain("write and update");
            expect(jsonSchema.properties?.ids?.description).toContain("empty list");
        });

        it("accepts an empty ids list at the provider-schema level", () => {
            // ctx_memory ids carries no minimum: a model that correctly sends
            // ids: [] on write must pass host schema validation.
            const hostSchema = tool.schema.object(tools.ctx_memory.args ?? {});
            expect(
                hostSchema.safeParse({
                    action: "write",
                    content: "x",
                    category: "PROJECT_RULES",
                    ids: [],
                }).success,
            ).toBe(true);
        });

        it.each(
            V2_MEMORY_CATEGORIES,
        )("archive with empty content and category %s validates and archives (dreamer)", async (category) => {
            await tools.ctx_memory.execute(
                {
                    action: "write",
                    category,
                    content: "Archivable filler fact.",
                },
                toolContext(),
            );
            // Same-category survivor the dreamer's archive must name.
            await tools.ctx_memory.execute(
                { action: "write", category, content: "Survivor filler fact." },
                toolContext(),
            );
            const params: {
                action: "archive";
                ids: number[];
                content: string;
                category: string;
                superseded_by: number;
            } = { action: "archive", ids: [1], content: "", category, superseded_by: 2 };
            // archive is only in the dreamer's curate schema; the primary one
            // no longer parses it.
            const primarySchema = tool.schema.object(tools.ctx_memory.args);
            expect(primarySchema.safeParse(params).success).toBe(false);
            const { ctx_memory_curate } = createDreamerMemoryTools({
                db,
                resolveProjectPath: () => "/repo/project",
                memoryEnabled: true,
                embeddingEnabled: false,
            });
            const curateSchema = tool.schema.object(ctx_memory_curate.args ?? {});
            expect(curateSchema.safeParse(params).success).toBe(true);
            const result = await tools.ctx_memory.execute(
                params,
                toolContext("ses-dream", DREAMER_AGENT),
            );
            expect(result).toContain("Archived memory [ID: 1]");
            expect(getMemoryById(db, 1)).toMatchObject({
                content: "Archivable filler fact.",
                category,
                status: "archived",
                supersededByMemoryId: 2,
            });
        });

        it("write succeeds with an empty ids list and still rejects an empty content", async () => {
            const written = await tools.ctx_memory.execute(
                {
                    action: "write",
                    category: "PROJECT_RULES",
                    content: "Filler ids fact.",
                    ids: [],
                },
                toolContext(),
            );
            expect(written).toContain("Saved memory [ID: 1]");
            const emptyContent = await tools.ctx_memory.execute(
                {
                    action: "write",
                    category: "PROJECT_RULES",
                    content: "",
                    ids: [],
                },
                toolContext(),
            );
            expect(emptyContent).toBe("Error: 'content' is required when action is 'write'.");
        });

        it.each(
            V2_MEMORY_CATEGORIES,
        )("get succeeds with empty content and category %s and still rejects empty ids (dreamer)", async (category) => {
            await tools.ctx_memory.execute(
                {
                    action: "write",
                    category: "PROJECT_RULES",
                    content: "Gettable fact.",
                },
                toolContext(),
            );
            const filler = await tools.ctx_memory.execute(
                { action: "get", ids: [1], content: "", category },
                toolContext("ses-dream", DREAMER_AGENT),
            );
            expect(filler).toContain("Gettable fact.");
            expect(filler).toContain("PROJECT_RULES");
            const emptyIds = await tools.ctx_memory.execute(
                { action: "get", ids: [], content: "", category: "PROJECT_RULES" },
                toolContext("ses-dream", DREAMER_AGENT),
            );
            expect(emptyIds).toBe(
                "Error: 'ids' must contain at least one integer memory ID when action is 'get'.",
            );
        });

        it("archive succeeds with content/category filler and still rejects empty ids (dreamer)", async () => {
            await tools.ctx_memory.execute(
                {
                    action: "write",
                    category: "PROJECT_RULES",
                    content: "Archivable fact.",
                },
                toolContext(),
            );
            await tools.ctx_memory.execute(
                { action: "write", category: "PROJECT_RULES", content: "Survivor fact." },
                toolContext(),
            );
            // The sent category is filler: it must not relabel the memory.
            const filler = await tools.ctx_memory.execute(
                {
                    action: "archive",
                    ids: [1],
                    content: "",
                    category: "CONSTRAINTS",
                    superseded_by: 2,
                },
                toolContext("ses-dream", DREAMER_AGENT),
            );
            expect(filler).toContain("Archived memory [ID: 1]");
            expect(getMemoryById(db, 1)?.category).toBe("PROJECT_RULES");
            const emptyIds = await tools.ctx_memory.execute(
                { action: "archive", ids: [], content: "", category: "PROJECT_RULES" },
                toolContext("ses-dream", DREAMER_AGENT),
            );
            expect(emptyIds).toBe(
                "Error: 'ids' must contain at least one integer memory ID when action is 'archive'.",
            );
        });

        it("update keeps the category callers send back and changes it when they send another", async () => {
            await tools.ctx_memory.execute(
                {
                    action: "write",
                    category: "PROJECT_RULES",
                    content: "Recategorizable fact.",
                },
                toolContext(),
            );
            const kept = await tools.ctx_memory.execute(
                {
                    action: "update",
                    ids: [1],
                    category: "PROJECT_RULES",
                    content: "Same category fact.",
                },
                toolContext(),
            );
            expect(kept).toContain("in PROJECT_RULES");
            expect(getMemoryById(db, 1)?.category).toBe("PROJECT_RULES");
            const changed = await tools.ctx_memory.execute(
                {
                    action: "update",
                    ids: [1],
                    category: "CONSTRAINTS",
                    content: "Moved category fact.",
                },
                toolContext(),
            );
            expect(changed).toContain("in CONSTRAINTS");
            expect(getMemoryById(db, 1)?.category).toBe("CONSTRAINTS");
            const emptyContent = await tools.ctx_memory.execute(
                { action: "update", ids: [1], category: "CONSTRAINTS", content: "" },
                toolContext(),
            );
            expect(emptyContent).toBe("Error: 'content' is required when action is 'update'.");
        });

        it("merge keeps the sent source category and still rejects empty filler (dreamer)", async () => {
            await tools.ctx_memory.execute(
                {
                    action: "write",
                    category: "PROJECT_RULES",
                    content: "First merge fact.",
                },
                toolContext(),
            );
            await tools.ctx_memory.execute(
                {
                    action: "write",
                    category: "PROJECT_RULES",
                    content: "Second merge fact.",
                },
                toolContext(),
            );
            const merged = await tools.ctx_memory.execute(
                {
                    action: "merge",
                    ids: [1, 2],
                    category: "PROJECT_RULES",
                    content: "Merged filler fact.",
                },
                toolContext("ses-dream", DREAMER_AGENT),
            );
            expect(merged).toContain("in PROJECT_RULES");
            const emptyContent = await tools.ctx_memory.execute(
                {
                    action: "merge",
                    ids: [1, 2],
                    category: "PROJECT_RULES",
                    content: "",
                },
                toolContext("ses-dream", DREAMER_AGENT),
            );
            expect(emptyContent).toBe("Error: 'content' is required when action is 'merge'.");
        });
    });
});

describe("createCtxMemoryTools — workline ownership on the OpenCode host", () => {
    const FIVE_A = ["FRONTEND_ROUTES", "UI_RULES", "PORTS", "TOOLING", "TESTS"];
    const FIVE_B = ["ROUTES_2", "UI_2", "PORTS_2", "TOOLING_2", "TESTS_2"];
    const setup = (name: string) => {
        _resetProjectEmbeddingRegistryForTests();
        const db = createTestDb();
        const storeFile = join(
            tmpdir(),
            `opencode-lane-own-${name}-${process.pid}-${Date.now()}`,
            "worklines.json",
        );
        setWorklineFile = storeFile;
        setWorklineStorePathForTests(storeFile);
        applyWorkline({
            projectPath: "/repo/project",
            sessionId: "ses-a",
            name: "front",
            categories: FIVE_A,
        });
        applyWorkline({
            projectPath: "/repo/project",
            sessionId: "ses-b",
            name: "api",
            categories: FIVE_B,
        });
        const tools = createCtxMemoryTools({
            db,
            resolveProjectPath: () => "/repo/project",
            memoryEnabled: true,
            embeddingEnabled: false,
        });
        const ctx = (sessionID: string, agent = "general") =>
            ({ sessionID, agent, directory: "/repo/project" }) as never;
        return { db, tools, ctx };
    };
    let setWorklineFile = "";
    const teardown = (db: ReturnType<typeof createTestDb>) => {
        setWorklineStorePathForTests(null);
        closeQuietly(db);
    };

    it("a bound lane cannot update another lane's memory by id; its own and shared ones it can", async () => {
        const { db, tools, ctx } = setup("update");
        try {
            const own = insertMemory(db, {
                projectPath: "/repo/project",
                category: "CONSTRAINTS",
                content: "front's own fact",
                sourceSessionId: "ses-a",
            });
            const foreign = insertMemory(db, {
                projectPath: "/repo/project",
                category: "CONSTRAINTS",
                content: "api's fact",
                sourceSessionId: "ses-b",
            });
            const shared = insertMemory(db, {
                projectPath: "/repo/project",
                category: "CONSTRAINTS",
                content: "everyone's fact",
            });
            const update = (id: number, content: string) =>
                tools.ctx_memory.execute(
                    { action: "update", ids: [id], content, category: "CONSTRAINTS" },
                    ctx("ses-a"),
                );
            expect(await update(foreign.id, "rewritten foreign")).toBe(
                `Error: Memory with ID ${foreign.id} was not found.`,
            );
            expect(getMemoryById(db, foreign.id)?.content).toBe("api's fact");
            expect(await update(own.id, "rewritten own")).toContain("Updated memory");
            expect(await update(shared.id, "rewritten shared")).toContain("Updated memory");
        } finally {
            teardown(db);
        }
    });

    it("a dreamer merge of one lane's memories keeps the canonical memory in that lane", async () => {
        const { db, tools, ctx } = setup("merge");
        try {
            const a1 = insertMemory(db, {
                projectPath: "/repo/project",
                category: "CONSTRAINTS",
                content: "dup fact one",
                sourceSessionId: "ses-a",
            });
            const a2 = insertMemory(db, {
                projectPath: "/repo/project",
                category: "CONSTRAINTS",
                content: "dup fact two",
                sourceSessionId: "ses-a",
            });
            const merged = await tools.ctx_memory.execute(
                {
                    action: "merge",
                    ids: [a1.id, a2.id],
                    content: "merged fact",
                    category: "CONSTRAINTS",
                },
                ctx("ses-dreamer-child", DREAMER_AGENT),
            );
            expect(merged).toContain("canonical memory");
            const idTag = merged.indexOf("[ID: ");
            const canonicalId = Number(merged.slice(idTag + 5, merged.indexOf("]", idTag)));
            const canonical = { id: canonicalId, sourceSessionId: "ses-dreamer-child" };
            expect(
                createWorklineVisibility(resolveBoundWorkline("/repo/project", "ses-b"))(canonical),
            ).toBe(false);
            expect(
                createWorklineVisibility(resolveBoundWorkline("/repo/project", "ses-a"))(canonical),
            ).toBe(true);
        } finally {
            teardown(db);
        }
    });
});

describe("createCtxMemoryTools — workline categories", () => {
    it("a bound session writes with a category of its lane; an unbound session is refused and told what it may use", async () => {
        _resetProjectEmbeddingRegistryForTests();
        const db = createTestDb();
        const storeFile = join(
            tmpdir(),
            `opencode-lane-category-${process.pid}-${Date.now()}`,
            "worklines.json",
        );
        setWorklineStorePathForTests(storeFile);
        try {
            applyWorkline({
                projectPath: "/repo/project",
                sessionId: "ses-lane",
                name: "front",
                categories: ["FRONTEND_ROUTES", "UI_RULES", "PORTS", "TOOLING", "TESTS"],
            });
            const tools = createCtxMemoryTools({
                db,
                resolveProjectPath: () => "/repo/project",
                memoryEnabled: true,
                embeddingEnabled: false,
            });
            const write = (sessionID: string, category: string) =>
                tools.ctx_memory.execute(
                    { action: "write", ids: [], content: `fact about ${category}`, category },
                    { sessionID, agent: "general", directory: "/repo/project" } as never,
                );
            expect(await write("ses-lane", "PORTS")).toContain("Saved memory");
            expect(await write("ses-lane", "CONSTRAINTS")).toContain("Saved memory");
            // Ownership is pinned at write time: the lane survives a later leave.
            const saved = JSON.parse(readFileSync(storeFile, "utf8"));
            expect(saved.projects["/repo/project"].authorLanes["ses-lane"]).toBe("front");
            // A second lane cannot learn the first lane's memory id through the
            // duplicate probe; it is told the fact is not visible, nothing more.
            applyWorkline({
                projectPath: "/repo/project",
                sessionId: "ses-other",
                name: "api",
                categories: ["ROUTES", "HANDLERS", "SCHEMA", "AUTH", "TESTS"],
            });
            // Same content, same (default) category, from the other lane: the
            // duplicate probe must refuse without naming the hidden memory.
            const dup = await tools.ctx_memory.execute(
                {
                    action: "write",
                    ids: [],
                    content: "fact about CONSTRAINTS",
                    category: "CONSTRAINTS",
                },
                { sessionID: "ses-other", agent: "general", directory: "/repo/project" } as never,
            );
            expect(dup).toContain("is not visible to workline 'api'");
            expect(dup).not.toContain("[ID:");
            const unbound = await write("ses-unbound", "PORTS");
            expect(unbound).toContain("Unknown memory category 'PORTS'. Use one of:");
            expect(unbound).toContain("CONSTRAINTS");
            expect(unbound).not.toContain("FRONTEND_ROUTES");
        } finally {
            setWorklineStorePathForTests(null);
            closeQuietly(db);
        }
    });
});

describe("createCtxMemoryTools — update into a workline category", () => {
    it("a bound session recategorizes into its lane's category; an unbound session is refused", async () => {
        _resetProjectEmbeddingRegistryForTests();
        const db = createTestDb();
        setWorklineStorePathForTests(
            join(tmpdir(), `opencode-lane-update-${process.pid}-${Date.now()}`, "worklines.json"),
        );
        try {
            applyWorkline({
                projectPath: "/repo/project",
                sessionId: "ses-lane",
                name: "front",
                categories: ["FRONTEND_ROUTES", "UI_RULES", "PORTS", "TOOLING", "TESTS"],
            });
            const memory = insertMemory(db, {
                projectPath: "/repo/project",
                category: "CONSTRAINTS",
                content: "The dev server proxies /api.",
            });
            const tools = createCtxMemoryTools({
                db,
                resolveProjectPath: () => "/repo/project",
                memoryEnabled: true,
                embeddingEnabled: false,
            });
            const update = (sessionID: string, category: string) =>
                tools.ctx_memory.execute(
                    {
                        action: "update",
                        ids: [memory.id],
                        content: "The dev server proxies /api.",
                        category,
                    },
                    { sessionID, agent: "general", directory: "/repo/project" } as never,
                );
            const refused = await update("ses-unbound", "PORTS");
            expect(refused).toContain("Error: Unknown memory category 'PORTS'. Use one of:");
            expect(getMemoryById(db, memory.id)?.category).toBe("CONSTRAINTS");
            expect(await update("ses-lane", "PORTS")).toBe(
                `Updated memory [ID: ${memory.id}] in PORTS.`,
            );
            expect(getMemoryById(db, memory.id)?.category).toBe("PORTS");
        } finally {
            setWorklineStorePathForTests(null);
            closeQuietly(db);
        }
    });
});
