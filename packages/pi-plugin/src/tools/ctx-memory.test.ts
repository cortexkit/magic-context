import { describe, expect, it } from "bun:test";
import {
	parseCurateSafetyRefusal,
	takeCurateSafetyRefusalCount,
} from "@magic-context/core/features/magic-context/dreamer/curate-memory-safety";
import { writeTaskStateJson } from "@magic-context/core/features/magic-context/dreamer/storage-task-schedule";
import { V2_MEMORY_CATEGORIES } from "@magic-context/core/features/magic-context/memory/constants";
import {
	_resetProjectEmbeddingRegistryForTests,
	registerProjectEmbedding,
} from "@magic-context/core/features/magic-context/memory/embedding";
import { resolveProjectIdentity } from "@magic-context/core/features/magic-context/memory/project-identity";
import {
	getMemoriesByProject,
	getMemoryById,
	insertMemory,
} from "@magic-context/core/features/magic-context/memory/storage-memory";
import { loadAllEmbeddings } from "@magic-context/core/features/magic-context/memory/storage-memory-embeddings";
import { _setTestProviderFactoryForProject } from "@magic-context/core/features/magic-context/project-embedding-registry";
import { getMemoryMutationsForRender } from "@magic-context/core/features/magic-context/storage";
import { handleUntrustedLoad } from "@magic-context/core/plugin/embedding-bootstrap-helpers";
import { closeQuietly } from "@magic-context/core/shared/sqlite-helpers";
import { createCtxMemoryTools as createOpenCodeMemoryTools } from "@magic-context/core/tools/ctx-memory/tools";
import { Value } from "typebox/value";
import { createTestDb, fakeContext } from "../test-utils.test";
import { createCtxMemoryListTool, createCtxMemoryTool } from "./ctx-memory";

/**
 * A memory its project shares with the workspace, so that a refusal in a test
 * comes from the rule under test and not from the memory being private.
 */
function insertShareable(
	db: ReturnType<typeof createTestDb>,
	memory: Parameters<typeof insertMemory>[1],
): ReturnType<typeof insertMemory> {
	const inserted = insertMemory(db, memory);
	db.prepare(
		"UPDATE memories SET shareable = 1, scope = 'project' WHERE id = ?",
	).run(inserted.id);
	return inserted;
}

describe("createCtxMemoryTool", () => {
	it("does not replace a corrected memory's vector with a late embedding of its old text", async () => {
		const db = createTestDb();
		const ctx = fakeContext("ses-pi-late");
		const projectIdentity = "git:pi-delayed";
		const old = "Run the linter before review.";
		const corrected = "Run the processor benchmark instead.";
		const pending = Promise.withResolvers<Float32Array>();
		const calls: string[] = [];
		try {
			_setTestProviderFactoryForProject(() => ({
				modelId: "test",
				initialize: async () => true,
				isLoaded: () => true,
				embed: async (text) => {
					calls.push(text);
					return text === old ? pending.promise : new Float32Array([0, 1]);
				},
				embedBatch: async () => [],
				async dispose() {},
			}));
			const { modelId } = registerProjectEmbedding(
				db,
				projectIdentity,
				{ provider: "local", model: "fake-embedding-model" },
				{ memoryEnabled: true, gitCommitEnabled: false },
				ctx.cwd,
			);
			const tool = createCtxMemoryTool({
				db,
				memoryEnabled: true,
				embeddingEnabled: true,
				resolveProjectIdentity: () => projectIdentity,
			});
			const signal = new AbortController().signal;
			const written = await tool.execute(
				"write",
				{ action: "write", category: "ARCHITECTURE", content: old },
				signal,
				undefined,
				ctx as never,
			);
			const id = Number(written.content[0]?.text?.match(/ID:\s*(\d+)/)?.[1]);
			expect(Number.isInteger(id)).toBe(true);
			const vector = () =>
				Array.from(
					loadAllEmbeddings(db, projectIdentity, modelId).get(id)?.embedding ??
						[],
				);
			await tool.execute(
				"update",
				{ action: "update", ids: [id], content: corrected },
				signal,
				undefined,
				ctx as never,
			);
			await new Promise((resolve) => setImmediate(resolve));
			expect(calls).toEqual([old, corrected]);
			expect(vector()).toEqual([0, 1]);
			pending.resolve(new Float32Array([1, 0]));
			await new Promise((resolve) => setImmediate(resolve));
			expect(getMemoryById(db, id)?.content).toBe(corrected);
			expect(vector()).toEqual([0, 1]);
		} finally {
			_resetProjectEmbeddingRegistryForTests();
			_setTestProviderFactoryForProject(null);
			closeQuietly(db);
		}
	});

	it("names the invalid embedding field when an untrusted first load disables memory", async () => {
		const db = createTestDb();
		_resetProjectEmbeddingRegistryForTests();
		try {
			const ctx = fakeContext("ses-untrusted-memory");
			const identity = resolveProjectIdentity(ctx.cwd);
			handleUntrustedLoad(db, identity, ctx.cwd, {
				config: { embedding: { provider: "off" } },
				loadOutcome: "schema-recovery",
				sources: { userConfig: "ok", projectConfig: "ok" },
				substitutionFailures: [],
				recoveredTopLevelKeys: ["embedding"],
				recoveredFieldPaths: ["embedding.model", "embedding.endpoint"],
			});
			const tool = createCtxMemoryTool({
				db,
				memoryEnabled: true,
				embeddingEnabled: false,
			});
			const result = await tool.execute(
				"call-untrusted",
				{ action: "get", ids: [1] },
				new AbortController().signal,
				undefined,
				ctx as never,
			);
			expect(result.isError).toBe(true);
			expect(result.content[0]?.text).toBe(
				"Cross-session memory is off for this project because magic-context.jsonc has invalid embedding or project identity settings: embedding.endpoint, embedding.model.",
			);
		} finally {
			_resetProjectEmbeddingRegistryForTests();
			closeQuietly(db);
		}
	});
	it("advertises list only through the separate dreamer tool", async () => {
		const db = createTestDb();
		try {
			const primary = createCtxMemoryTool({
				db,
				memoryEnabled: true,
				embeddingEnabled: false,
				allowDreamerActions: false,
			});
			const dreamer = createCtxMemoryTool({
				db,
				memoryEnabled: true,
				embeddingEnabled: false,
				allowDreamerActions: true,
			});
			const list = createCtxMemoryListTool({
				db,
				memoryEnabled: true,
				embeddingEnabled: false,
			});

			expect(primary.parameters.properties).not.toHaveProperty("superseded_by");
			expect(dreamer.parameters.properties).toHaveProperty("superseded_by");
			expect(
				JSON.stringify(primary.parameters.properties.action),
			).not.toContain("list");
			expect(
				JSON.stringify(dreamer.parameters.properties.action),
			).not.toContain("list");
			expect(Object.keys(list.parameters.properties).sort()).toEqual([
				"category",
				"limit",
			]);

			const ctx = fakeContext("ses-memory") as never;
			const primaryResult = await primary.execute(
				"call-1",
				{ action: "list" },
				new AbortController().signal,
				undefined,
				ctx,
			);
			const dreamerResult = await list.execute(
				"call-2",
				{},
				new AbortController().signal,
				undefined,
				ctx,
			);

			expect(primaryResult.isError).toBe(true);
			expect(primaryResult.content[0]?.text).toBe(
				"Error: Action 'list' is not allowed in this context.",
			);
			expect(dreamerResult.isError).toBeUndefined();
			expect(dreamerResult.content[0]?.text).toBe("No active memories found.");
		} finally {
			closeQuietly(db);
		}
	});

	it("advertises limit only where the list action can run (issue 575)", () => {
		const db = createTestDb();
		try {
			const primary = createCtxMemoryTool({
				db,
				memoryEnabled: true,
				embeddingEnabled: false,
				allowDreamerActions: false,
			});
			const dreamer = createCtxMemoryTool({
				db,
				memoryEnabled: true,
				embeddingEnabled: false,
				allowDreamerActions: true,
			});
			const list = createCtxMemoryListTool({
				db,
				memoryEnabled: true,
				embeddingEnabled: false,
			});

			expect(primary.parameters.properties).not.toHaveProperty("limit");
			expect(dreamer.parameters.properties).toHaveProperty("limit");
			expect(list.parameters.properties).toHaveProperty("limit");
			// A replayed older primary call that still carries `limit` must stay
			// valid: the schema tolerates unknown fields rather than rejecting them.
			// The replayed call carries the now-required action-irrelevant filler
			// a provider would send (issue 793); `get` still ignores it.
			expect(primary.parameters.additionalProperties).toBe(true);
			expect(
				Value.Check(primary.parameters, {
					action: "get",
					ids: [1],
					content: "",
					category: "PROJECT_RULES",
					limit: 5,
				}),
			).toBe(true);
		} finally {
			closeQuietly(db);
		}
	});

	it("unwraps an imitated reduced get call", async () => {
		const db = createTestDb();
		try {
			const tool = createCtxMemoryTool({
				db,
				memoryEnabled: true,
				embeddingEnabled: false,
				allowDreamerActions: false,
			});
			const ctx = fakeContext("ses-memory") as never;
			const memory = insertMemory(db, {
				projectPath: resolveProjectIdentity((ctx as { cwd: string }).cwd),
				category: "CONSTRAINTS",
				content: "Run the focused test suite.",
			});

			const plain = await tool.execute(
				"call-plain",
				{ action: "get", ids: [memory.id] },
				new AbortController().signal,
				undefined,
				ctx,
			);
			const imitated = await tool.execute(
				"call-imitated",
				{
					reduced: true,
					summary: JSON.stringify({ action: "get", ids: [memory.id] }),
				},
				new AbortController().signal,
				undefined,
				ctx,
			);
			const decorated = await tool.execute(
				"call-decorated",
				{
					action: "get",
					ids: [memory.id],
					reduced: true,
					summary: JSON.stringify({ action: "archive", ids: [memory.id] }),
				},
				new AbortController().signal,
				undefined,
				ctx,
			);

			expect(imitated).toEqual(plain);
			expect(decorated).toEqual(plain);
		} finally {
			closeQuietly(db);
		}
	});

	it("formats list output with a header and verification column", async () => {
		const db = createTestDb();
		try {
			const ctx = fakeContext("ses-memory") as never;
			const projectIdentity = resolveProjectIdentity(
				(ctx as { cwd: string }).cwd,
			);
			insertMemory(db, {
				projectPath: projectIdentity,
				category: "CONSTRAINTS",
				content: "Use the shared formatter.",
			});
			const dreamer = createCtxMemoryListTool({
				db,
				memoryEnabled: true,
				embeddingEnabled: false,
			});

			const result = await dreamer.execute(
				"call-list",
				{},
				new AbortController().signal,
				undefined,
				ctx,
			);

			expect(result.isError).toBeUndefined();
			const text = result.content[0]?.text ?? "";
			expect(text).toContain("ID | CATEGORY");
			expect(text).toContain("VERIFY");
			expect(text).toContain("Use the shared formatter.");
		} finally {
			closeQuietly(db);
		}
	});

	it("refuses a dreamer mutation outside the persisted curate category scope", async () => {
		const db = createTestDb();
		try {
			const ctx = fakeContext("ses-curate-category-scope") as never;
			const projectIdentity = resolveProjectIdentity(
				(ctx as { cwd: string }).cwd,
			);
			insertMemory(db, {
				projectPath: projectIdentity,
				category: "PROJECT_RULES",
				content: "Keep Pi curation category-scoped.",
			});
			const architecture = insertMemory(db, {
				projectPath: projectIdentity,
				category: "ARCHITECTURE",
				content: "The Pi facade delegates to the shared task runner.",
			});
			writeTaskStateJson(
				db,
				projectIdentity,
				"curate",
				JSON.stringify({
					curate: { cursor: 0, activeCategory: "PROJECT_RULES" },
				}),
			);
			const dreamer = createCtxMemoryTool({
				db,
				memoryEnabled: true,
				embeddingEnabled: false,
				allowDreamerActions: true,
			});

			const result = await dreamer.execute(
				"call-out-of-scope",
				{
					action: "update",
					ids: [architecture.id],
					content: "The Pi facade and shared task runner rotate together.",
				},
				new AbortController().signal,
				undefined,
				ctx,
			);

			expect(result.isError).toBe(true);
			expect(result.content[0]?.text).toContain("outside the scoped category");
			expect(getMemoryById(db, architecture.id)?.content).toBe(
				"The Pi facade delegates to the shared task runner.",
			);
		} finally {
			closeQuietly(db);
		}
	});

	it("allows a primary agent to archive (no longer dreamer-only)", async () => {
		const db = createTestDb();
		try {
			const primary = createCtxMemoryTool({
				db,
				memoryEnabled: true,
				embeddingEnabled: false,
				allowDreamerActions: false,
			});
			const ctx = fakeContext("ses-memory") as never;

			// write a memory as the primary agent, then archive it as the same
			// primary agent — archive replaced the old `delete` alias and is no
			// longer gated behind allowDreamerActions.
			const written = await primary.execute(
				"call-w",
				{ action: "write", category: "ARCHITECTURE", content: "Stale fact." },
				new AbortController().signal,
				undefined,
				ctx,
			);
			expect(written.isError).toBeUndefined();
			const idMatch = written.content[0]?.text?.match(/ID:\s*(\d+)/);
			const id = idMatch ? Number(idMatch[1]) : Number.NaN;
			expect(Number.isInteger(id)).toBe(true);

			const archived = await primary.execute(
				"call-a",
				{ action: "archive", ids: [id] },
				new AbortController().signal,
				undefined,
				ctx,
			);
			expect(archived.isError).toBeUndefined();
			expect(archived.content[0]?.text).toContain("Archived memory");
		} finally {
			closeQuietly(db);
		}
	});

	it("refuses a curate user-profile archive without a surviving successor", async () => {
		const db = createTestDb();
		try {
			const dreamer = createCtxMemoryTool({
				db,
				memoryEnabled: true,
				embeddingEnabled: false,
				allowDreamerActions: true,
			});
			const ctx = fakeContext("ses-curate-safety") as never;
			const projectIdentity = resolveProjectIdentity(
				(ctx as { cwd: string }).cwd,
			);
			const memory = insertMemory(db, {
				projectPath: projectIdentity,
				category: "PROJECT_RULES",
				content:
					"Always run the cache-bust analyzer before drawing conclusions.",
			});

			const result = await dreamer.execute(
				"call-curate-archive",
				{
					action: "archive",
					ids: [memory.id],
					reason: "Redundant with global user profile directive U2.",
				},
				new AbortController().signal,
				undefined,
				ctx,
			);

			expect(result.isError).toBeUndefined();
			expect(result.content[0]?.text).toContain("Skipped archive");
			expect(getMemoryById(db, memory.id)?.status).toBe("active");
		} finally {
			closeQuietly(db);
		}
	});

	it("rejects updating a foreign workspace memory even when the category is shared", async () => {
		const db = createTestDb();
		try {
			const primary = createCtxMemoryTool({
				db,
				memoryEnabled: true,
				embeddingEnabled: false,
				allowDreamerActions: false,
			});
			const ctx = fakeContext("ses-memory") as never;
			const ownIdentity = resolveProjectIdentity((ctx as { cwd: string }).cwd);
			db.exec(`
				INSERT INTO workspaces (id, name, created_at, updated_at) VALUES (1, 'ws', 1, 1);
				INSERT INTO workspace_members (workspace_id, project_path, display_name, display_path, added_at)
				VALUES (1, '${ownIdentity}', 'Own', '${ownIdentity}', 1),
				       (1, 'git:foreign', 'Foreign', '/foreign', 1);
			`);
			const foreign = insertShareable(db, {
				projectPath: "git:foreign",
				category: "CONSTRAINTS",
				content: "Old foreign shared constraint.",
			});

			const result = await primary.execute(
				"call-u",
				{
					action: "update",
					ids: [foreign.id],
					content: "Updated foreign shared constraint.",
				},
				new AbortController().signal,
				undefined,
				ctx,
			);

			expect(result.isError).toBe(true);
			expect(result.content[0]?.text).toBe(
				`Error: Memory with ID ${foreign.id} was not found.`,
			);
			expect(getMemoryById(db, foreign.id)?.content).toBe(
				"Old foreign shared constraint.",
			);
			expect(
				getMemoryMutationsForRender(db, "git:foreign", 0, [foreign.id]),
			).toHaveLength(0);
		} finally {
			closeQuietly(db);
		}
	});

	it("rejects archiving a foreign workspace memory even when the category is shared", async () => {
		const db = createTestDb();
		try {
			const primary = createCtxMemoryTool({
				db,
				memoryEnabled: true,
				embeddingEnabled: false,
				allowDreamerActions: false,
			});
			const ctx = fakeContext("ses-memory") as never;
			const ownIdentity = resolveProjectIdentity((ctx as { cwd: string }).cwd);
			db.exec(`
				INSERT INTO workspaces (id, name, created_at, updated_at) VALUES (1, 'ws', 1, 1);
				INSERT INTO workspace_members (workspace_id, project_path, display_name, display_path, added_at)
				VALUES (1, '${ownIdentity}', 'Own', '${ownIdentity}', 1),
				       (1, 'git:foreign', 'Foreign', '/foreign', 1);
			`);
			const foreign = insertShareable(db, {
				projectPath: "git:foreign",
				category: "CONSTRAINTS",
				content: "Foreign shared constraint.",
			});

			const result = await primary.execute(
				"call-a",
				{ action: "archive", ids: [foreign.id] },
				new AbortController().signal,
				undefined,
				ctx,
			);

			expect(result.isError).toBe(true);
			expect(result.content[0]?.text).toBe(
				`Error: Memory with ID ${foreign.id} was not found.`,
			);
			expect(getMemoryById(db, foreign.id)?.status).toBe("active");
			expect(
				getMemoryMutationsForRender(db, "git:foreign", 0, [foreign.id]),
			).toHaveLength(0);
		} finally {
			closeQuietly(db);
		}
	});

	it("REFUSES to archive a foreign memory in a NON-shared category (P0 parity)", async () => {
		const db = createTestDb();
		try {
			const primary = createCtxMemoryTool({
				db,
				memoryEnabled: true,
				embeddingEnabled: false,
				allowDreamerActions: false,
			});
			const ctx = fakeContext("ses-memory") as never;
			const ownIdentity = resolveProjectIdentity((ctx as { cwd: string }).cwd);
			// Workspace shares only CONSTRAINTS; a foreign ARCHITECTURE memory is
			// invisible in the render and must not be mutable by the tool either.
			db.exec(`
				INSERT INTO workspaces (id, name, created_at, updated_at, share_categories) VALUES (1, 'ws', 1, 1, '["CONSTRAINTS"]');
				INSERT INTO workspace_members (workspace_id, project_path, display_name, display_path, added_at)
				VALUES (1, '${ownIdentity}', 'Own', '${ownIdentity}', 1),
				       (1, 'git:foreign', 'Foreign', '/foreign', 1);
			`);
			const foreignHidden = insertShareable(db, {
				projectPath: "git:foreign",
				category: "ARCHITECTURE",
				content: "Foreign architecture detail not shared.",
			});

			const result = await primary.execute(
				"call-block",
				{ action: "archive", ids: [foreignHidden.id] },
				new AbortController().signal,
				undefined,
				ctx,
			);

			expect(String(result)).not.toContain("Archived memory");
			expect(getMemoryById(db, foreignHidden.id)?.status).toBe("active");
		} finally {
			closeQuietly(db);
		}
	});

	it("rejects archiving a foreign memory in a SHARED category", async () => {
		const db = createTestDb();
		try {
			const primary = createCtxMemoryTool({
				db,
				memoryEnabled: true,
				embeddingEnabled: false,
				allowDreamerActions: false,
			});
			const ctx = fakeContext("ses-memory") as never;
			const ownIdentity = resolveProjectIdentity((ctx as { cwd: string }).cwd);
			db.exec(`
				INSERT INTO workspaces (id, name, created_at, updated_at, share_categories) VALUES (1, 'ws', 1, 1, '["CONSTRAINTS"]');
				INSERT INTO workspace_members (workspace_id, project_path, display_name, display_path, added_at)
				VALUES (1, '${ownIdentity}', 'Own', '${ownIdentity}', 1),
				       (1, 'git:foreign', 'Foreign', '/foreign', 1);
			`);
			const foreignShared = insertShareable(db, {
				projectPath: "git:foreign",
				category: "CONSTRAINTS",
				content: "Foreign constraint shared with this project.",
			});

			const result = await primary.execute(
				"call-ok",
				{ action: "archive", ids: [foreignShared.id] },
				new AbortController().signal,
				undefined,
				ctx,
			);

			expect(result.isError).toBe(true);
			expect(result.content[0]?.text).toBe(
				`Error: Memory with ID ${foreignShared.id} was not found.`,
			);
			expect(getMemoryById(db, foreignShared.id)?.status).toBe("active");
		} finally {
			closeQuietly(db);
		}
	});

	it("rejects a primary-agent merge that includes another project's memory", async () => {
		const db = createTestDb();
		try {
			const primary = createCtxMemoryTool({
				db,
				memoryEnabled: true,
				embeddingEnabled: false,
				allowDreamerActions: false,
			});
			const ctx = fakeContext("ses-memory") as never;

			// One memory in THIS project's identity (resolved from ctx.cwd) and
			// one under a foreign project path. Cross-identity merge is a
			// dreamer-only capability; a primary agent must get the same opaque
			// "not found" reply update/archive use (no existence oracle).
			const written = await primary.execute(
				"call-w",
				{
					action: "write",
					category: "CONSTRAINTS",
					content: "Use bun for scripts.",
				},
				new AbortController().signal,
				undefined,
				ctx,
			);
			expect(written.isError).toBeUndefined();
			const idMatch = written.content[0]?.text?.match(/ID:\s*(\d+)/);
			const ownId = idMatch ? Number(idMatch[1]) : Number.NaN;
			expect(Number.isInteger(ownId)).toBe(true);

			const foreign = insertMemory(db, {
				projectPath: "/repo/other-project",
				category: "CONSTRAINTS",
				content: "Use bun for build scripts.",
			});

			const result = await primary.execute(
				"call-m",
				{
					action: "merge",
					ids: [ownId, foreign.id],
					content: "Use bun for all scripts in this repository.",
				},
				new AbortController().signal,
				undefined,
				ctx,
			);

			expect(result.isError).toBe(true);
			expect(result.content[0]?.text).toBe(
				`Error: Memory with ID ${foreign.id} was not found.`,
			);
			expect(getMemoryById(db, ownId)?.status).toBe("active");
			expect(getMemoryById(db, foreign.id)?.status).toBe("active");
		} finally {
			closeQuietly(db);
		}
	});

	it("REFUSES a PRIMARY merge pulling in a foreign NON-shared-category memory (P0 parity)", async () => {
		const db = createTestDb();
		try {
			const primary = createCtxMemoryTool({
				db,
				memoryEnabled: true,
				embeddingEnabled: false,
				allowDreamerActions: false,
			});
			const ctx = fakeContext("ses-memory") as never;
			const ownIdentity = resolveProjectIdentity((ctx as { cwd: string }).cwd);
			// Workspace shares only CONSTRAINTS; a foreign ARCHITECTURE memory is
			// invisible in the render and must not be mergeable by a primary agent.
			db.exec(`
				INSERT INTO workspaces (id, name, created_at, updated_at, share_categories) VALUES (1, 'ws', 1, 1, '["CONSTRAINTS"]');
				INSERT INTO workspace_members (workspace_id, project_path, display_name, display_path, added_at)
				VALUES (1, '${ownIdentity}', 'Own', '${ownIdentity}', 1),
				       (1, 'git:foreign', 'Foreign', '/foreign', 1);
			`);
			const own = insertMemory(db, {
				projectPath: ownIdentity,
				category: "ARCHITECTURE",
				content: "Own architecture detail A.",
			});
			const foreignHidden = insertShareable(db, {
				projectPath: "git:foreign",
				category: "ARCHITECTURE", // foreign, NON-shared category
				content: "Foreign architecture not shared with this project.",
			});

			const result = await primary.execute(
				"call-block",
				{
					action: "merge",
					ids: [own.id, foreignHidden.id],
					content: "Merged architecture detail.",
					category: "ARCHITECTURE",
				},
				new AbortController().signal,
				undefined,
				ctx,
			);

			// Primary agents get the opaque "not found" reply (no existence oracle).
			expect(result.isError).toBe(true);
			expect(result.content[0]?.text).toBe(
				`Error: Memory with ID ${foreignHidden.id} was not found.`,
			);
			expect(getMemoryById(db, own.id)?.status).toBe("active");
			expect(getMemoryById(db, foreignHidden.id)?.status).toBe("active");
		} finally {
			closeQuietly(db);
		}
	});

	it("rejects a PRIMARY merge of a foreign SHARED-category memory", async () => {
		const db = createTestDb();
		try {
			const primary = createCtxMemoryTool({
				db,
				memoryEnabled: true,
				embeddingEnabled: false,
				allowDreamerActions: false,
			});
			const ctx = fakeContext("ses-memory") as never;
			const ownIdentity = resolveProjectIdentity((ctx as { cwd: string }).cwd);
			db.exec(`
				INSERT INTO workspaces (id, name, created_at, updated_at, share_categories) VALUES (1, 'ws', 1, 1, '["CONSTRAINTS"]');
				INSERT INTO workspace_members (workspace_id, project_path, display_name, display_path, added_at)
				VALUES (1, '${ownIdentity}', 'Own', '${ownIdentity}', 1),
				       (1, 'git:foreign', 'Foreign', '/foreign', 1);
			`);
			const own = insertMemory(db, {
				projectPath: ownIdentity,
				category: "CONSTRAINTS",
				content: "Own constraint A.",
			});
			const foreignShared = insertShareable(db, {
				projectPath: "git:foreign",
				category: "CONSTRAINTS", // shared
				content: "Foreign constraint shared with this project.",
			});

			const result = await primary.execute(
				"call-ok",
				{
					action: "merge",
					ids: [own.id, foreignShared.id],
					content: "Merged shared constraint.",
					category: "CONSTRAINTS",
				},
				new AbortController().signal,
				undefined,
				ctx,
			);

			expect(result.isError).toBe(true);
			expect(result.content[0]?.text).toBe(
				`Error: Memory with ID ${foreignShared.id} was not found.`,
			);
			expect(getMemoryById(db, own.id)?.status).toBe("active");
			expect(getMemoryById(db, foreignShared.id)?.status).toBe("active");
		} finally {
			closeQuietly(db);
		}
	});

	it("REFUSES a DREAMER merge of a foreign NON-shared-category memory INSIDE a workspace (D1 parity)", async () => {
		const db = createTestDb();
		try {
			const dreamer = createCtxMemoryTool({
				db,
				memoryEnabled: true,
				embeddingEnabled: false,
				allowDreamerActions: true,
			});
			const ctx = fakeContext("ses-dreamer") as never;
			const ownIdentity = resolveProjectIdentity((ctx as { cwd: string }).cwd);
			// The dreamer keeps cross-project merge OUTSIDE a workspace, but INSIDE
			// a workspace the per-category sharing policy is the user's privacy
			// boundary it must honor too.
			db.exec(`
				INSERT INTO workspaces (id, name, created_at, updated_at, share_categories) VALUES (1, 'ws', 1, 1, '["CONSTRAINTS"]');
				INSERT INTO workspace_members (workspace_id, project_path, display_name, display_path, added_at)
				VALUES (1, '${ownIdentity}', 'Own', '${ownIdentity}', 1),
				       (1, 'git:foreign', 'Foreign', '/foreign', 1);
			`);
			const own = insertMemory(db, {
				projectPath: ownIdentity,
				category: "ARCHITECTURE",
				content: "Own architecture detail D1.",
			});
			const foreignHidden = insertShareable(db, {
				projectPath: "git:foreign",
				category: "ARCHITECTURE", // foreign, NON-shared
				content: "Foreign architecture not shared with this workspace member.",
			});

			const result = await dreamer.execute(
				"call-d1-block",
				{
					action: "merge",
					ids: [own.id, foreignHidden.id],
					content: "Merged architecture detail D1.",
					category: "ARCHITECTURE",
				},
				new AbortController().signal,
				undefined,
				ctx,
			);

			expect(result.isError).toBe(true);
			expect(result.content[0]?.text).toBe(
				`Error: Memory with ID ${foreignHidden.id} is in a category not shared with this workspace member and cannot be merged.`,
			);
			expect(getMemoryById(db, own.id)?.status).toBe("active");
			expect(getMemoryById(db, foreignHidden.id)?.status).toBe("active");
		} finally {
			closeQuietly(db);
		}
	});

	it("REJECTS merging memories from DIFFERENT categories (structural guard parity)", async () => {
		const db = createTestDb();
		try {
			const dreamer = createCtxMemoryTool({
				db,
				memoryEnabled: true,
				embeddingEnabled: false,
				allowDreamerActions: true,
			});
			const ctx = fakeContext("ses-dreamer") as never;
			const ownIdentity = resolveProjectIdentity((ctx as { cwd: string }).cwd);
			const arch = insertMemory(db, {
				projectPath: ownIdentity,
				category: "ARCHITECTURE",
				content: "Execute threshold capped at 80% for headroom.",
			});
			const cfg = insertMemory(db, {
				projectPath: ownIdentity,
				category: "CONFIG_VALUES",
				content: "execute_threshold_percentage accepts 20-80 scalar or map.",
			});

			const result = await dreamer.execute(
				"call-xcat",
				{
					action: "merge",
					ids: [arch.id, cfg.id],
					content: "Execute threshold stuff.",
					category: "CONFIG_VALUES",
				},
				new AbortController().signal,
				undefined,
				ctx,
			);

			expect(result.isError).toBe(true);
			expect(result.content[0]?.text).toContain("different categories");
			expect(getMemoryById(db, arch.id)?.status).toBe("active");
			expect(getMemoryById(db, cfg.id)?.status).toBe("active");
		} finally {
			closeQuietly(db);
		}
	});

	it("REFUSES a DREAMER merge when workspace share_categories is malformed", async () => {
		const db = createTestDb();
		try {
			const dreamer = createCtxMemoryTool({
				db,
				memoryEnabled: true,
				embeddingEnabled: false,
				allowDreamerActions: true,
			});
			const ctx = fakeContext("ses-dreamer") as never;
			const ownIdentity = resolveProjectIdentity((ctx as { cwd: string }).cwd);
			db.exec(`
				INSERT INTO workspaces (id, name, created_at, updated_at, share_categories) VALUES (1, 'ws', 1, 1, 'not-json');
				INSERT INTO workspace_members (workspace_id, project_path, display_name, display_path, added_at)
				VALUES (1, '${ownIdentity}', 'Own', '${ownIdentity}', 1),
				       (1, 'git:foreign', 'Foreign', '/foreign', 1);
			`);
			const own = insertMemory(db, {
				projectPath: ownIdentity,
				category: "CONSTRAINTS",
				content: "Own constraint malformed policy.",
			});
			const foreign = insertShareable(db, {
				projectPath: "git:foreign",
				category: "CONSTRAINTS",
				content: "Foreign constraint hidden by malformed policy.",
			});

			const result = await dreamer.execute(
				"call-d1-malformed",
				{
					action: "merge",
					ids: [own.id, foreign.id],
					content: "Merged malformed policy constraint.",
					category: "CONSTRAINTS",
				},
				new AbortController().signal,
				undefined,
				ctx,
			);

			expect(result.isError).toBe(true);
			expect(result.content[0]?.text).toContain(
				"not shared with this workspace member",
			);
			expect(getMemoryById(db, own.id)?.status).toBe("active");
			expect(getMemoryById(db, foreign.id)?.status).toBe("active");
		} finally {
			closeQuietly(db);
		}
	});

	it.each([
		["ALLOWS", 1],
		["REFUSES", 0],
	])("%s a DREAMER merge of a foreign shared-category memory INSIDE a workspace when shareable is %d (D1 parity)", async (_, shareable) => {
		const db = createTestDb();
		try {
			const dreamer = createCtxMemoryTool({
				db,
				memoryEnabled: true,
				embeddingEnabled: false,
				allowDreamerActions: true,
			});
			const ctx = fakeContext("ses-dreamer") as never;
			const ownIdentity = resolveProjectIdentity((ctx as { cwd: string }).cwd);
			db.exec(`
				INSERT INTO workspaces (id, name, created_at, updated_at, share_categories) VALUES (1, 'ws', 1, 1, '["CONSTRAINTS"]');
				INSERT INTO workspace_members (workspace_id, project_path, display_name, display_path, added_at)
				VALUES (1, '${ownIdentity}', 'Own', '${ownIdentity}', 1),
				       (1, 'git:foreign', 'Foreign', '/foreign', 1);
			`);
			const own = insertMemory(db, {
				projectPath: ownIdentity,
				category: "CONSTRAINTS",
				content: "Own constraint D1.",
			});
			const foreignShared = insertShareable(db, {
				projectPath: "git:foreign",
				category: "CONSTRAINTS", // shared
				content: "Foreign constraint shared with the workspace.",
			});
			db.prepare(
				"UPDATE memories SET shareable = ?, scope = 'project' WHERE id = ?",
			).run(shareable, foreignShared.id);

			const result = await dreamer.execute(
				"call-d1-ok",
				{
					action: "merge",
					ids: [own.id, foreignShared.id],
					content: "Merged shared constraint D1.",
					category: "CONSTRAINTS",
				},
				new AbortController().signal,
				undefined,
				ctx,
			);

			// A merge inserts a fresh canonical and archives both sources.
			expect(result.isError).toBe(shareable ? undefined : true);
			const status = shareable ? "archived" : "active";
			expect(getMemoryById(db, own.id)?.status).toBe(status);
			expect(getMemoryById(db, foreignShared.id)?.status).toBe(status);
		} finally {
			closeQuietly(db);
		}
	});

	it("rejects malformed ids and duplicate merge ids for primary agents", async () => {
		const db = createTestDb();
		try {
			const primary = createCtxMemoryTool({
				db,
				memoryEnabled: true,
				embeddingEnabled: false,
				allowDreamerActions: false,
			});
			const ctx = fakeContext("ses-memory") as never;
			const projectIdentity = resolveProjectIdentity(process.cwd());
			const first = insertMemory(db, {
				projectPath: projectIdentity,
				category: "CONSTRAINTS",
				content: "Use bun for scripts.",
			});
			const second = insertMemory(db, {
				projectPath: projectIdentity,
				category: "CONSTRAINTS",
				content: "Use bun for tests.",
			});

			const malformedArchive = await primary.execute(
				"call-a",
				{ action: "archive", ids: [first.id, second.id + 0.5] },
				new AbortController().signal,
				undefined,
				ctx,
			);
			const malformedUpdate = await primary.execute(
				"call-u",
				{ action: "update", ids: [first.id + 0.5], content: "Use pnpm." },
				new AbortController().signal,
				undefined,
				ctx,
			);
			const duplicateMerge = await primary.execute(
				"call-m",
				{ action: "merge", ids: [first.id, first.id], content: "Use bun." },
				new AbortController().signal,
				undefined,
				ctx,
			);

			expect(malformedArchive.isError).toBe(true);
			expect(malformedArchive.content[0]?.text).toContain("integer memory ID");
			expect(malformedUpdate.isError).toBe(true);
			expect(malformedUpdate.content[0]?.text).toContain("integer memory ID");
			expect(duplicateMerge.isError).toBe(true);
			expect(duplicateMerge.content[0]?.text).toContain("distinct memory IDs");
			expect(getMemoryById(db, first.id)?.status).toBe("active");
			expect(getMemoryById(db, second.id)?.status).toBe("active");
		} finally {
			closeQuietly(db);
		}
	});

	it("rejects archived memories for primary update and merge", async () => {
		const db = createTestDb();
		try {
			const primary = createCtxMemoryTool({
				db,
				memoryEnabled: true,
				embeddingEnabled: false,
				allowDreamerActions: false,
			});
			const ctx = fakeContext("ses-memory") as never;
			const projectIdentity = resolveProjectIdentity(process.cwd());
			const archived = insertMemory(db, {
				projectPath: projectIdentity,
				category: "CONSTRAINTS",
				content: "Use bun for scripts.",
			});
			const active = insertMemory(db, {
				projectPath: projectIdentity,
				category: "CONSTRAINTS",
				content: "Use bun for tests.",
			});
			db.prepare("UPDATE memories SET status = 'archived' WHERE id = ?").run(
				archived.id,
			);

			const update = await primary.execute(
				"call-u",
				{ action: "update", ids: [archived.id], content: "Use pnpm." },
				new AbortController().signal,
				undefined,
				ctx,
			);
			const merge = await primary.execute(
				"call-m",
				{ action: "merge", ids: [archived.id, active.id], content: "Use bun." },
				new AbortController().signal,
				undefined,
				ctx,
			);

			expect(update.isError).toBe(true);
			expect(update.content[0]?.text).toContain("restore it before updating");
			expect(merge.isError).toBe(true);
			expect(merge.content[0]?.text).toContain("restore it before merging");
			expect(getMemoryById(db, archived.id)?.status).toBe("archived");
			expect(getMemoryById(db, active.id)?.status).toBe("active");
		} finally {
			closeQuietly(db);
		}
	});

	it("rejects archived memories for primary archive too", async () => {
		const db = createTestDb();
		try {
			const primary = createCtxMemoryTool({
				db,
				memoryEnabled: true,
				embeddingEnabled: false,
				allowDreamerActions: false,
			});
			const ctx = fakeContext("ses-memory") as never;
			const projectIdentity = resolveProjectIdentity(process.cwd());
			const archived = insertMemory(db, {
				projectPath: projectIdentity,
				category: "CONSTRAINTS",
				content: "Use bun for scripts.",
			});
			db.prepare("UPDATE memories SET status = 'archived' WHERE id = ?").run(
				archived.id,
			);

			const archivedAgain = await primary.execute(
				"call-a",
				{ action: "archive", ids: [archived.id] },
				new AbortController().signal,
				undefined,
				ctx,
			);

			expect(archivedAgain.isError).toBe(true);
			expect(archivedAgain.content[0]?.text).toContain(
				"restore it before archiving",
			);
			expect(getMemoryById(db, archived.id)?.status).toBe("archived");
		} finally {
			closeQuietly(db);
		}
	});

	it("keeps dreamer able to curate archived memories during merge", async () => {
		const db = createTestDb();
		try {
			const dreamer = createCtxMemoryTool({
				db,
				memoryEnabled: true,
				embeddingEnabled: false,
				allowDreamerActions: true,
			});
			const ctx = fakeContext("ses-dreamer") as never;
			const projectIdentity = resolveProjectIdentity(process.cwd());
			const archived = insertMemory(db, {
				projectPath: projectIdentity,
				category: "CONSTRAINTS",
				content: "Use bun for scripts.",
			});
			const active = insertMemory(db, {
				projectPath: projectIdentity,
				category: "CONSTRAINTS",
				content: "Use bun for tests.",
			});
			db.prepare("UPDATE memories SET status = 'archived' WHERE id = ?").run(
				archived.id,
			);

			const result = await dreamer.execute(
				"call-m",
				{
					action: "merge",
					ids: [archived.id, active.id],
					content: "Use bun for scripts.",
				},
				new AbortController().signal,
				undefined,
				ctx,
			);

			expect(result.isError).toBeUndefined();
			expect(result.content[0]?.text).toContain(
				`canonical memory [ID: ${archived.id}]`,
			);
			expect(getMemoryById(db, archived.id)?.status).toBe("active");
			expect(getMemoryById(db, active.id)?.status).toBe("archived");
		} finally {
			closeQuietly(db);
		}
	});

	describe("automated merge safety", () => {
		const directive = "Always check the backup before deploying.";
		const fact = "The deployment job reads the backup manifest.";
		const mergedFact =
			"The deployment job reads and validates the backup manifest.";
		function setupMerge(allowDreamerActions = true) {
			const db = createTestDb();
			const sessionId = "ses-curate-merge";
			const ctx = fakeContext(sessionId);
			const projectIdentity = resolveProjectIdentity(ctx.cwd);
			const tool = createCtxMemoryTool({
				db,
				embeddingEnabled: false,
				allowDreamerActions,
			});
			const seed = (content: string) =>
				insertMemory(db, {
					projectPath: projectIdentity,
					category: "PROJECT_RULES",
					content,
				});
			const execute = async (params: Parameters<typeof tool.execute>[1]) => {
				const result = await tool.execute(
					"call-merge-safety",
					params,
					ctx.signal,
					undefined,
					ctx as never,
				);
				expect(result.isError).toBeUndefined();
				return result.content[0]?.text ?? "";
			};
			return { db, sessionId, projectIdentity, seed, execute };
		}

		it.each([
			"first",
			"last",
			"canonical",
		] as const)("refuses automated merge with a protected source as %s", async (position) => {
			const { db, sessionId, projectIdentity, seed, execute } = setupMerge();
			try {
				const rule = seed(directive);
				const ordinary = seed(fact);
				const ids =
					position === "first"
						? [rule.id, ordinary.id]
						: [ordinary.id, rule.id];
				const result = await execute({
					action: "merge",
					ids,
					content:
						position === "canonical" ? directive.toUpperCase() : mergedFact,
				});

				expect(result).toBe(
					`Skipped merge for memory [ID: ${rule.id}]: curate safety refusal (directive-shaped-project-rule); refused=1.`,
				);
				expect(getMemoryById(db, rule.id)).toEqual(rule);
				expect(getMemoryById(db, ordinary.id)).toEqual(ordinary);
				expect(getMemoriesByProject(db, projectIdentity)).toHaveLength(2);
				expect(
					getMemoryMutationsForRender(db, projectIdentity, 0, ids),
				).toEqual([]);
				expect(takeCurateSafetyRefusalCount(sessionId)).toBe(1);
			} finally {
				closeQuietly(db);
			}
		});

		it("counts refused automated merge sources with update and archive refusals", async () => {
			const { db, sessionId, seed, execute } = setupMerge();
			try {
				const rule = seed(directive);
				const otherRule = seed("Never deploy without review.");
				const ordinary = seed(fact);
				for (const [action, refused] of [
					["update", 1],
					["archive", 2],
				] as const) {
					const result = await execute({
						action,
						ids: [rule.id],
						content: fact,
						superseded_by: ordinary.id,
					});
					expect(result).toContain(`refused=${refused}.`);
				}
				const result = await execute({
					action: "merge",
					ids: [rule.id, ordinary.id, otherRule.id],
					content: mergedFact,
				});
				expect(result).toBe(
					`Skipped merge for memory [ID: ${rule.id}, ${otherRule.id}]: curate safety refusal (directive-shaped-project-rule); refused=4.\n` +
						`Memory [ID: ${rule.id}] is left as it is for this run. Do not try it again.`,
				);
				expect(parseCurateSafetyRefusal("merge", result)).toEqual([
					"directive-shaped-project-rule",
				]);
				expect(takeCurateSafetyRefusalCount(sessionId)).toBe(4);
			} finally {
				closeQuietly(db);
			}
		});

		it.each([
			true,
			false,
		])("allows an unblocked merge with dreamer actions=%s", async (dreamer) => {
			const { db, projectIdentity, seed, execute } = setupMerge(dreamer);
			try {
				const first = seed(
					dreamer ? "The deployment job reads backups." : directive,
				);
				const second = seed(fact);
				const result = await execute({
					action: "merge",
					ids: [first.id, second.id],
					content: mergedFact,
				});

				expect(result).toContain("Merged memories");
				const [canonical] = getMemoriesByProject(db, projectIdentity);
				expect(canonical?.content).toBe(mergedFact);
				for (const memory of [first, second]) {
					expect(getMemoryById(db, memory.id)).toMatchObject({
						status: "archived",
						supersededByMemoryId: canonical?.id,
					});
				}
			} finally {
				closeQuietly(db);
			}
		});
	});

	describe("get action", () => {
		it("returns an own-project memory by id", async () => {
			const db = createTestDb();
			try {
				const ctx = fakeContext("ses-get") as never;
				const projectIdentity = resolveProjectIdentity(
					(ctx as { cwd: string }).cwd,
				);
				const memory = insertMemory(db, {
					projectPath: projectIdentity,
					category: "CONSTRAINTS",
					content: "Use the shared formatter.",
				});
				const primary = createCtxMemoryTool({
					db,
					memoryEnabled: true,
					embeddingEnabled: false,
					allowDreamerActions: false,
				});

				const result = await primary.execute(
					"call-get",
					{ action: "get", ids: [memory.id] },
					new AbortController().signal,
					undefined,
					ctx,
				);

				expect(result.isError).toBeUndefined();
				const text = result.content[0]?.text ?? "";
				expect(text).toContain(`Found 1 active memory`);
				expect(text).toContain(String(memory.id));
				expect(text).toContain("Use the shared formatter.");
			} finally {
				closeQuietly(db);
			}
		});

		it("labels archived rows with their status instead of hiding them", async () => {
			const db = createTestDb();
			try {
				const ctx = fakeContext("ses-get-archived") as never;
				const projectIdentity = resolveProjectIdentity(
					(ctx as { cwd: string }).cwd,
				);
				const memory = insertMemory(db, {
					projectPath: projectIdentity,
					category: "KNOWN_ISSUES",
					content: "Retired issue the user just referenced.",
				});
				db.prepare("UPDATE memories SET status = 'archived' WHERE id = ?").run(
					memory.id,
				);
				const primary = createCtxMemoryTool({
					db,
					memoryEnabled: true,
					embeddingEnabled: false,
					allowDreamerActions: false,
				});

				const result = await primary.execute(
					"call-get-archived",
					{ action: "get", ids: [memory.id] },
					new AbortController().signal,
					undefined,
					ctx,
				);

				const text = result.content[0]?.text ?? "";
				expect(text).toContain(String(memory.id));
				expect(text).toContain("archived");
				expect(text).toContain("Retired issue the user just referenced.");
			} finally {
				closeQuietly(db);
			}
		});

		it("reports a foreign non-shared-category memory as not visible (no existence oracle)", async () => {
			const db = createTestDb();
			try {
				const ctx = fakeContext("ses-get-foreign") as never;
				const ownIdentity = resolveProjectIdentity(
					(ctx as { cwd: string }).cwd,
				);
				// Construct a workspace that shares only CONSTRAINTS so the
				// foreign ARCHITECTURE memory is not visible from the own side.
				db.exec(`
					INSERT INTO workspaces (id, name, created_at, updated_at, share_categories)
					VALUES (1, 'ws', 1, 1, '["CONSTRAINTS"]');
					INSERT INTO workspace_members (workspace_id, project_path, display_name, display_path, added_at)
					VALUES (1, '${ownIdentity}', 'Own', '${ownIdentity}', 1),
					       (1, 'git:foreign', 'Foreign', '/foreign', 1);
				`);
				const foreign = insertShareable(db, {
					projectPath: "git:foreign",
					category: "ARCHITECTURE",
					content: "Foreign architecture hidden by the share policy.",
				});
				const primary = createCtxMemoryTool({
					db,
					memoryEnabled: true,
					embeddingEnabled: false,
					allowDreamerActions: false,
				});

				const result = await primary.execute(
					"call-get-foreign",
					{ action: "get", ids: [foreign.id] },
					new AbortController().signal,
					undefined,
					ctx,
				);

				const text = result.content[0]?.text ?? "";
				expect(text).toContain(
					`id ${foreign.id}: not found or not visible from this project`,
				);
				expect(text).not.toContain(
					"Foreign architecture hidden by the share policy.",
				);
			} finally {
				closeQuietly(db);
			}
		});

		it("shows another workspace project's memory only while it is shareable and current", async () => {
			const db = createTestDb();
			try {
				const ctx = fakeContext("ses-get-shared") as never;
				const ownIdentity = resolveProjectIdentity(
					(ctx as { cwd: string }).cwd,
				);
				db.exec(`
					INSERT INTO workspaces (id, name, created_at, updated_at, share_categories)
					VALUES (1, 'ws', 1, 1, '["CONSTRAINTS"]');
					INSERT INTO workspace_members (workspace_id, project_path, display_name, display_path, added_at)
					VALUES (1, '${ownIdentity}', 'Own', '${ownIdentity}', 1),
					       (1, 'git:foreign', 'Foreign', '/foreign', 1);
				`);
				const insert = (projectPath: string, content: string, set: string) => {
					const memory = insertMemory(db, {
						projectPath,
						category: "CONSTRAINTS",
						content,
					});
					db.prepare(`UPDATE memories SET ${set} WHERE id = ?`).run(memory.id);
					return memory;
				};
				const shared = "shareable = 1, scope = 'project'";
				const visible = [
					insert("git:foreign", "shared foreign memory", shared),
					insert(ownIdentity, "private own memory", "shareable = 0"),
				];
				const hidden = [
					insert("git:foreign", "private foreign memory", "shareable = 0"),
					insert(
						"git:foreign",
						"archived foreign memory",
						`${shared}, status = 'archived'`,
					),
					insert(
						"git:foreign",
						"expired foreign memory",
						`${shared}, expires_at = 0`,
					),
					insert(
						"git:foreign",
						"foreign memory of a scope that isn't shared",
						"shareable = 1, scope = 'session'",
					),
				];
				const primary = createCtxMemoryTool({
					db,
					memoryEnabled: true,
					embeddingEnabled: false,
					allowDreamerActions: false,
				});

				const result = await primary.execute(
					"call-get-shared",
					{ action: "get", ids: [...visible, ...hidden].map(({ id }) => id) },
					new AbortController().signal,
					undefined,
					ctx,
				);

				const text = result.content[0]?.text ?? "";
				for (const memory of visible) expect(text).toContain(memory.content);
				for (const memory of hidden) {
					expect(text).toContain(
						`id ${memory.id}: not found or not visible from this project`,
					);
					expect(text).not.toContain(memory.content);
				}
			} finally {
				closeQuietly(db);
			}
		});

		it("rejects >20 ids with a clear error", async () => {
			const db = createTestDb();
			try {
				const ctx = fakeContext("ses-get-many") as never;
				const primary = createCtxMemoryTool({
					db,
					memoryEnabled: true,
					embeddingEnabled: false,
					allowDreamerActions: false,
				});
				const ids = Array.from({ length: 21 }, (_, i) => i + 1);

				const result = await primary.execute(
					"call-get-many",
					{ action: "get", ids },
					new AbortController().signal,
					undefined,
					ctx,
				);

				expect(result.isError).toBe(true);
				expect(result.content[0]?.text).toContain("at most 20");
			} finally {
				closeQuietly(db);
			}
		});

		it("returns a per-id report mixing hits and misses in call order", async () => {
			const db = createTestDb();
			try {
				const ctx = fakeContext("ses-get-mixed") as never;
				const projectIdentity = resolveProjectIdentity(
					(ctx as { cwd: string }).cwd,
				);
				const own = insertMemory(db, {
					projectPath: projectIdentity,
					category: "CONSTRAINTS",
					content: "Own constraint present.",
				});
				const missing = 999_999;
				const primary = createCtxMemoryTool({
					db,
					memoryEnabled: true,
					embeddingEnabled: false,
					allowDreamerActions: false,
				});

				const result = await primary.execute(
					"call-get-mixed",
					{ action: "get", ids: [own.id, missing] },
					new AbortController().signal,
					undefined,
					ctx,
				);

				const text = result.content[0]?.text ?? "";
				expect(text).toContain(String(own.id));
				expect(text).toContain("Own constraint present.");
				expect(text).toContain(
					`id ${missing}: not found or not visible from this project`,
				);
			} finally {
				closeQuietly(db);
			}
		});

		it("matches OpenCode bytes for one table of several ids with misses after it", async () => {
			const db = createTestDb();
			try {
				const ctx = fakeContext("ses-get-table");
				const projectIdentity = resolveProjectIdentity(ctx.cwd);
				const first = insertMemory(db, {
					projectPath: projectIdentity,
					category: "CONSTRAINTS",
					content: "First constraint asked second.",
				});
				const second = insertMemory(db, {
					projectPath: projectIdentity,
					category: "CONSTRAINTS",
					content: "Second constraint asked first.",
				});
				db.prepare("UPDATE memories SET updated_at = ? WHERE id = ?").run(
					second.createdAt + 1000,
					second.id,
				);
				const primary = createCtxMemoryTool({
					db,
					memoryEnabled: true,
					embeddingEnabled: false,
					allowDreamerActions: false,
				});
				const openCode = createOpenCodeMemoryTools({
					db,
					resolveProjectPath: () => projectIdentity,
					memoryEnabled: true,
					embeddingEnabled: false,
				});

				const args = {
					action: "get" as const,
					ids: [second.id, 999_001, first.id, 999_002],
				};
				const result = await primary.execute(
					"call-get-table",
					args,
					new AbortController().signal,
					undefined,
					ctx as never,
				);
				const openCodeText = await openCode.ctx_memory.execute(args, {
					directory: ctx.cwd,
					sessionID: "ses-get-table",
					agent: "general",
				} as never);

				const text = result.content[0]?.text ?? "";
				expect(text).toBe(openCodeText);
				expect(text.startsWith("Found 2 active memories:\n\nID")).toBe(true);
				expect(text.split("Found ").length - 1).toBe(1);
				expect(text.split("| CREATED").length - 1).toBe(1);
				expect(text.split("| CONTENT").length - 1).toBe(1);
				expect(text.indexOf("Second constraint asked first.")).toBeLessThan(
					text.indexOf("First constraint asked second."),
				);
				expect(
					text.endsWith(
						"\n\nid 999001: not found or not visible from this project\nid 999002: not found or not visible from this project",
					),
				).toBe(true);
			} finally {
				closeQuietly(db);
			}
		});
	});

	describe("required-all filler", () => {
		const textOf = (result: { content: Array<{ text?: string }> }) =>
			result.content[0]?.text ?? "";

		const runWrite = async (args: Record<string, unknown>) => {
			const db = createTestDb();
			try {
				const tool = createCtxMemoryTool({
					db,
					memoryEnabled: true,
					embeddingEnabled: false,
					allowDreamerActions: false,
				});
				const result = await tool.execute(
					"call-write",
					args,
					new AbortController().signal,
					undefined,
					fakeContext("ses-memory") as never,
				);
				return textOf(result);
			} finally {
				closeQuietly(db);
			}
		};

		it("write ignores ids/limit/reason filler, including ids:[0]", async () => {
			const cleanArgs = {
				action: "write",
				category: "PROJECT_RULES",
				content: "Same standalone fact.",
			};
			const clean = await runWrite(cleanArgs);
			const filler = await runWrite({
				...cleanArgs,
				ids: [1],
				limit: 0,
				reason: "",
			});
			const zeroIds = await runWrite({
				...cleanArgs,
				ids: [0],
				limit: 0,
				reason: "",
			});
			expect(filler).toBe(clean);
			expect(zeroIds).toBe(clean);
			expect(clean).toContain("Saved memory [ID:");
		});

		it("archive with empty reason and unused-field filler matches a clean archive", async () => {
			const run = async (archiveArgs: Record<string, unknown>) => {
				const db = createTestDb();
				try {
					const tool = createCtxMemoryTool({
						db,
						memoryEnabled: true,
						embeddingEnabled: false,
						allowDreamerActions: false,
					});
					const ctx = fakeContext("ses-memory") as never;
					await tool.execute(
						"call-write",
						{
							action: "write",
							category: "PROJECT_RULES",
							content: "Archive this fact.",
						},
						new AbortController().signal,
						undefined,
						ctx,
					);
					const result = await tool.execute(
						"call-archive",
						archiveArgs,
						new AbortController().signal,
						undefined,
						ctx,
					);
					return textOf(result);
				} finally {
					closeQuietly(db);
				}
			};
			const clean = await run({ action: "archive", ids: [1] });
			const filler = await run({
				action: "archive",
				ids: [1],
				content: "",
				category: "PROJECT_RULES",
				limit: 0,
				reason: "",
			});
			expect(filler).toBe(clean);
			expect(clean).toContain("Archived");
		});

		it("update/get/merge ignore unused-field filler and match the clean call", async () => {
			const seed = async () => {
				const db = createTestDb();
				const tool = createCtxMemoryTool({
					db,
					memoryEnabled: true,
					embeddingEnabled: false,
					allowDreamerActions: false,
				});
				const ctx = fakeContext("ses-memory") as never;
				for (const content of ["Original fact.", "Duplicate fact to merge."]) {
					await tool.execute(
						"call-write",
						{ action: "write", category: "PROJECT_RULES", content },
						new AbortController().signal,
						undefined,
						ctx,
					);
				}
				return { db, tool, ctx };
			};
			const execute = async (
				fixture: Awaited<ReturnType<typeof seed>>,
				args: Record<string, unknown>,
			) =>
				textOf(
					await fixture.tool.execute(
						"call-filler",
						args,
						new AbortController().signal,
						undefined,
						fixture.ctx,
					),
				);

			const updateCleanDb = await seed();
			const updateFillerDb = await seed();
			const getCleanDb = await seed();
			const getFillerDb = await seed();
			const mergeCleanDb = await seed();
			const mergeFillerDb = await seed();
			try {
				const updateClean = await execute(updateCleanDb, {
					action: "update",
					ids: [1],
					content: "Updated fact.",
					category: "ARCHITECTURE",
				});
				const updateFiller = await execute(updateFillerDb, {
					action: "update",
					ids: [1],
					content: "Updated fact.",
					category: "ARCHITECTURE",
					limit: 0,
					reason: "",
				});
				const getClean = await execute(getCleanDb, { action: "get", ids: [1] });
				const getFiller = await execute(getFillerDb, {
					action: "get",
					ids: [1],
					content: "",
					category: "PROJECT_RULES",
					limit: 0,
					reason: "",
				});
				const mergeClean = await execute(mergeCleanDb, {
					action: "merge",
					ids: [1, 2],
					content: "Merged standalone fact.",
				});
				const mergeFiller = await execute(mergeFillerDb, {
					action: "merge",
					ids: [1, 2],
					content: "Merged standalone fact.",
					category: "PROJECT_RULES",
					limit: 0,
					reason: "",
				});
				const stamp = /\d{4}-\d{2}-\d{2}T[\d:.]+Z/g;
				expect(updateFiller).toBe(updateClean);
				expect(updateClean).toContain("in ARCHITECTURE");
				expect(getFiller.replace(stamp, "<ts>")).toBe(
					getClean.replace(stamp, "<ts>"),
				);
				expect(mergeFiller).toBe(mergeClean);
			} finally {
				for (const fixture of [
					updateCleanDb,
					updateFillerDb,
					getCleanDb,
					getFillerDb,
					mergeCleanDb,
					mergeFillerDb,
				]) {
					closeQuietly(fixture.db);
				}
			}
		});

		it("keeps unused ids and category filler inert under an active dreamer category scope", async () => {
			const run = async (action: "write" | "get" | "list", filler: boolean) => {
				const db = createTestDb();
				try {
					const ctx = fakeContext("ses-memory") as never;
					const projectIdentity = resolveProjectIdentity(
						(ctx as { cwd: string }).cwd,
					);
					const projectRule = insertMemory(db, {
						projectPath: projectIdentity,
						category: "PROJECT_RULES",
						content: "Different scoped fact.",
					});
					const architecture = insertMemory(db, {
						projectPath: projectIdentity,
						category: "ARCHITECTURE",
						content: "Scoped architecture fact.",
					});
					writeTaskStateJson(
						db,
						projectIdentity,
						"curate",
						JSON.stringify({
							curate: { cursor: 0, activeCategory: "ARCHITECTURE" },
						}),
					);
					const tool = createCtxMemoryTool({
						db,
						memoryEnabled: true,
						embeddingEnabled: false,
						allowDreamerActions: true,
					});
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
													superseded_by: 0,
												}
											: {}),
									};
					const result = await tool.execute(
						"call-scope-filler",
						args,
						new AbortController().signal,
						undefined,
						ctx,
					);
					return textOf(result);
				} finally {
					closeQuietly(db);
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
			const db = createTestDb();
			try {
				const projectIdentity = resolveProjectIdentity(process.cwd());
				for (const label of ["one", "two", "three"]) {
					insertMemory(db, {
						projectPath: projectIdentity,
						category: "PROJECT_RULES",
						content: `List filler ${label}.`,
					});
				}
				const dreamer = createCtxMemoryListTool({
					db,
					memoryEnabled: true,
					embeddingEnabled: false,
				});
				const primary = createCtxMemoryTool({
					db,
					memoryEnabled: true,
					embeddingEnabled: false,
					allowDreamerActions: false,
				});
				const ctx = fakeContext("ses-memory") as never;
				const clean = await dreamer.execute(
					"call-list-clean",
					{},
					new AbortController().signal,
					undefined,
					ctx,
				);
				const filler = await dreamer.execute(
					"call-list-filler",
					{
						ids: [1],
						content: "",
						category: "PROJECT_RULES",
						limit: 0,
						reason: "",
						superseded_by: 0,
					} as never,
					new AbortController().signal,
					undefined,
					ctx,
				);
				const primaryFiller = await primary.execute(
					"call-list-primary",
					{
						action: "list",
						ids: [1],
						content: "",
						category: "PROJECT_RULES",
						limit: 0,
						reason: "",
						superseded_by: 0,
					},
					new AbortController().signal,
					undefined,
					ctx,
				);
				expect(textOf(filler)).toBe(textOf(clean));
				expect(textOf(clean)).toContain("Found 3 active memories");
				expect(primaryFiller.isError).toBe(true);
				expect(textOf(primaryFiller)).toBe(
					"Error: Action 'list' is not allowed in this context.",
				);
			} finally {
				closeQuietly(db);
			}
		});
	});
	describe("issue 793 required provider schema", () => {
		const textOf793 = (result: { content: Array<{ text?: string }> }) =>
			result.content[0]?.text ?? "";

		const requiredOf = (allowDreamerActions: boolean): string[] => {
			const db = createTestDb();
			try {
				const tool = createCtxMemoryTool({
					db,
					memoryEnabled: true,
					embeddingEnabled: false,
					allowDreamerActions,
				});
				const schema = tool.parameters as unknown as { required?: string[] };
				return [...(schema.required ?? [])].sort();
			} finally {
				closeQuietly(db);
			}
		};

		it("advertises action, content, category and ids as required", () => {
			// Argument-dropping providers (InferenceNet via OpenRouter) only
			// emit required properties, so the key arguments must be required
			// for the calls to arrive complete. `reason` stays optional.
			expect(requiredOf(false)).toEqual([
				"action",
				"category",
				"content",
				"ids",
			]);
			expect(requiredOf(true)).toEqual([
				"action",
				"category",
				"content",
				"ids",
			]);
		});

		it("accepts an empty ids list at the provider-schema level", () => {
			// ctx_memory ids carries no minimum: a model that correctly sends
			// ids: [] on write must pass host schema validation.
			const db = createTestDb();
			try {
				const tool = createCtxMemoryTool({
					db,
					memoryEnabled: true,
					embeddingEnabled: false,
					allowDreamerActions: false,
				});
				expect(
					Value.Check(tool.parameters, {
						action: "write",
						content: "x",
						category: "PROJECT_RULES",
						ids: [],
					}),
				).toBe(true);
			} finally {
				closeQuietly(db);
			}
		});

		it.each(
			V2_MEMORY_CATEGORIES,
		)("archive with empty content and category %s validates and archives", async (category) => {
			const db = createTestDb();
			try {
				const tool = createCtxMemoryTool({
					db,
					memoryEnabled: true,
					embeddingEnabled: false,
					allowDreamerActions: false,
				});
				const ctx = fakeContext("ses-memory") as never;
				const signal = new AbortController().signal;
				await tool.execute(
					"call-seed",
					{
						action: "write",
						category: "PROJECT_RULES",
						content: "Archivable filler fact.",
					},
					signal,
					undefined,
					ctx,
				);
				const params = {
					action: "archive",
					ids: [1],
					content: "",
					category,
				};
				expect(Value.Check(tool.parameters, params)).toBe(true);
				const archived = textOf793(
					await tool.execute(
						"call-archive-filler",
						params,
						signal,
						undefined,
						ctx,
					),
				);
				expect(archived).toContain("Archived memory [ID: 1]");
				expect(getMemoryById(db, 1)).toMatchObject({
					content: "Archivable filler fact.",
					category: "PROJECT_RULES",
					status: "archived",
				});
			} finally {
				closeQuietly(db);
			}
		});

		it("write succeeds with an empty ids list and still rejects empty content", async () => {
			const db = createTestDb();
			try {
				const tool = createCtxMemoryTool({
					db,
					memoryEnabled: true,
					embeddingEnabled: false,
					allowDreamerActions: false,
				});
				const ctx = fakeContext("ses-memory") as never;
				const signal = new AbortController().signal;
				const written = textOf793(
					await tool.execute(
						"call-write-filler",
						{
							action: "write",
							category: "PROJECT_RULES",
							content: "Filler ids fact.",
							ids: [],
						},
						signal,
						undefined,
						ctx,
					),
				);
				expect(written).toContain("Saved memory [ID:");
				const empty = textOf793(
					await tool.execute(
						"call-write-empty",
						{
							action: "write",
							category: "PROJECT_RULES",
							content: "",
							ids: [],
						},
						signal,
						undefined,
						ctx,
					),
				);
				expect(empty).toBe(
					"Error: 'content' is required when action is 'write'.",
				);
			} finally {
				closeQuietly(db);
			}
		});

		it.each(
			V2_MEMORY_CATEGORIES,
		)("get succeeds with empty content and category %s and still rejects empty ids", async (category) => {
			const db = createTestDb();
			try {
				const tool = createCtxMemoryTool({
					db,
					memoryEnabled: true,
					embeddingEnabled: false,
					allowDreamerActions: false,
				});
				const ctx = fakeContext("ses-memory") as never;
				const signal = new AbortController().signal;
				await tool.execute(
					"call-seed",
					{ action: "write", category: "PROJECT_RULES", content: "Seed fact." },
					signal,
					undefined,
					ctx,
				);
				const filler = textOf793(
					await tool.execute(
						"call-get-filler",
						{ action: "get", ids: [1], content: "", category },
						signal,
						undefined,
						ctx,
					),
				);
				expect(filler).toContain("Seed fact.");
				expect(filler).toContain("PROJECT_RULES");
				const empty = textOf793(
					await tool.execute(
						"call-get-empty",
						{ action: "get", ids: [], content: "", category: "PROJECT_RULES" },
						signal,
						undefined,
						ctx,
					),
				);
				expect(empty).toBe(
					"Error: 'ids' must contain at least one integer memory ID when action is 'get'.",
				);
			} finally {
				closeQuietly(db);
			}
		});

		it("archive succeeds with content/category filler", async () => {
			const db = createTestDb();
			try {
				const tool = createCtxMemoryTool({
					db,
					memoryEnabled: true,
					embeddingEnabled: false,
					allowDreamerActions: false,
				});
				const ctx = fakeContext("ses-memory") as never;
				const signal = new AbortController().signal;
				await tool.execute(
					"call-seed",
					{ action: "write", category: "PROJECT_RULES", content: "Seed fact." },
					signal,
					undefined,
					ctx,
				);
				const filler = textOf793(
					await tool.execute(
						"call-archive-filler",
						{
							action: "archive",
							ids: [1],
							content: "",
							category: "PROJECT_RULES",
						},
						signal,
						undefined,
						ctx,
					),
				);
				expect(filler).toContain("Archived memory [ID: 1]");
			} finally {
				closeQuietly(db);
			}
		});

		it("update keeps the category callers send back and changes it when they send another", async () => {
			const db = createTestDb();
			try {
				const tool = createCtxMemoryTool({
					db,
					memoryEnabled: true,
					embeddingEnabled: false,
					allowDreamerActions: false,
				});
				const ctx = fakeContext("ses-memory") as never;
				const signal = new AbortController().signal;
				await tool.execute(
					"call-seed",
					{
						action: "write",
						category: "PROJECT_RULES",
						content: "Recategorizable fact.",
					},
					signal,
					undefined,
					ctx,
				);
				const call = async (args: Parameters<typeof tool.execute>[1]) =>
					textOf793(
						await tool.execute("call-793-update", args, signal, undefined, ctx),
					);
				expect(
					await call({
						action: "update",
						ids: [1],
						category: "PROJECT_RULES",
						content: "Same category fact.",
					}),
				).toContain("in PROJECT_RULES");
				expect(getMemoryById(db, 1)?.category).toBe("PROJECT_RULES");
				expect(
					await call({
						action: "update",
						ids: [1],
						category: "CONSTRAINTS",
						content: "Moved category fact.",
					}),
				).toContain("in CONSTRAINTS");
				expect(getMemoryById(db, 1)?.category).toBe("CONSTRAINTS");
				expect(
					await call({
						action: "update",
						ids: [1],
						category: "CONSTRAINTS",
						content: "",
					}),
				).toBe("Error: 'content' is required when action is 'update'.");
			} finally {
				closeQuietly(db);
			}
		});

		it("merge keeps the sent source category and still rejects empty content", async () => {
			const db = createTestDb();
			try {
				const tool = createCtxMemoryTool({
					db,
					memoryEnabled: true,
					embeddingEnabled: false,
					allowDreamerActions: false,
				});
				const ctx = fakeContext("ses-memory") as never;
				const signal = new AbortController().signal;
				for (const content of ["First merge fact.", "Second merge fact."]) {
					await tool.execute(
						"call-seed",
						{ action: "write", category: "PROJECT_RULES", content },
						signal,
						undefined,
						ctx,
					);
				}
				const merged = textOf793(
					await tool.execute(
						"call-merge-filler",
						{
							action: "merge",
							ids: [1, 2],
							category: "PROJECT_RULES",
							content: "Merged filler fact.",
						},
						signal,
						undefined,
						ctx,
					),
				);
				expect(merged).toContain("in PROJECT_RULES");
				const empty = textOf793(
					await tool.execute(
						"call-merge-empty",
						{
							action: "merge",
							ids: [1, 2],
							category: "PROJECT_RULES",
							content: "",
						},
						signal,
						undefined,
						ctx,
					),
				);
				expect(empty).toBe(
					"Error: 'content' is required when action is 'merge'.",
				);
			} finally {
				closeQuietly(db);
			}
		});
	});

	// pi validates with @earendil-works/pi-schema, which coerces these raw
	// shapes before validation: null content becomes the string "null" and a
	// null ids array becomes [0]. prepareArguments runs first, so the tool
	// rejects them before a memory is written with either.
	describe("prepareArguments rejects arguments that schema coercion would mangle", () => {
		it("throws when content is null", () => {
			const db = createTestDb();
			try {
				const tool = createCtxMemoryTool({ db });
				expect(() =>
					tool.prepareArguments?.({
						action: "write",
						category: "PROJECT_RULES",
						content: null,
						ids: [],
					}),
				).toThrow("Error: 'content' must be a string.");
			} finally {
				closeQuietly(db);
			}
		});

		it('passes the literal string "null" through unchanged', () => {
			const db = createTestDb();
			try {
				const tool = createCtxMemoryTool({ db });
				const args = {
					action: "write",
					category: "PROJECT_RULES",
					content: "null",
					ids: [],
				};
				expect(tool.prepareArguments?.(args)).toBe(args);
			} finally {
				closeQuietly(db);
			}
		});

		it("throws when ids is null", () => {
			const db = createTestDb();
			try {
				const tool = createCtxMemoryTool({ db });
				expect(() =>
					tool.prepareArguments?.({
						action: "get",
						category: "PROJECT_RULES",
						content: "",
						ids: null,
					}),
				).toThrow("Error: 'ids' must be an array of positive memory IDs.");
			} finally {
				closeQuietly(db);
			}
		});

		it("throws when ids is a bare string", () => {
			const db = createTestDb();
			try {
				const tool = createCtxMemoryTool({ db });
				expect(() =>
					tool.prepareArguments?.({
						action: "get",
						category: "PROJECT_RULES",
						content: "",
						ids: "1",
					}),
				).toThrow("Error: 'ids' must be an array of positive memory IDs.");
			} finally {
				closeQuietly(db);
			}
		});

		it("passes a well-formed ids list through unchanged", () => {
			const db = createTestDb();
			try {
				const tool = createCtxMemoryTool({ db });
				const args = {
					action: "get",
					category: "PROJECT_RULES",
					content: "",
					ids: [1],
				};
				expect(tool.prepareArguments?.(args)).toBe(args);
			} finally {
				closeQuietly(db);
			}
		});

		it("rejects non-string content and preserves omitted or string content", () => {
			const db = createTestDb();
			try {
				const tool = createCtxMemoryTool({ db });
				for (const content of [null, 1, false, [], {}]) {
					expect(() => tool.prepareArguments?.({ content })).toThrow(
						"Error: 'content' must be a string.",
					);
				}
				for (const args of [
					{},
					{ content: undefined },
					{ content: "null" },
					{ content: "正文" },
				]) {
					expect(tool.prepareArguments?.(args)).toBe(args);
				}
			} finally {
				closeQuietly(db);
			}
		});

		it("rejects invalid raw reasons before conversion without archiving", async () => {
			for (const allowDreamerActions of [false, true]) {
				const db = createTestDb();
				try {
					const tool = createCtxMemoryTool({
						db,
						memoryEnabled: true,
						embeddingEnabled: false,
						allowDreamerActions,
					});
					const prepareArguments = tool.prepareArguments;
					if (!prepareArguments) throw new Error("prepareArguments is missing");
					const ctx = fakeContext("ses-reason-memory");
					const projectPath = resolveProjectIdentity(ctx.cwd);
					const successor = insertMemory(db, {
						projectPath,
						category: "PROJECT_RULES",
						content: "A surviving project fact.",
					});
					const target = insertMemory(db, {
						projectPath,
						category: "PROJECT_RULES",
						content: "A redundant project fact.",
					});
					db.prepare("UPDATE memories SET metadata_json = ? WHERE id = ?").run(
						JSON.stringify({ archive_reason: "existing reason" }),
						target.id,
					);
					const base = {
						action: "archive" as const,
						category: "PROJECT_RULES" as const,
						content: "",
						ids: [target.id],
						...(allowDreamerActions ? { superseded_by: successor.id } : {}),
					};
					const before = db
						.prepare("SELECT * FROM memories WHERE id = ?")
						.get(target.id);
					const mutations = db
						.prepare("SELECT * FROM memory_mutation_log ORDER BY id")
						.all();
					let converted = false;
					const invoke = async (raw: unknown) => {
						const prepared = prepareArguments(raw);
						converted = true;
						const args = Value.Convert(
							tool.parameters,
							prepared,
						) as typeof prepared;
						return tool.execute(
							"archive-reason",
							args,
							new AbortController().signal,
							undefined,
							ctx as never,
						);
					};
					for (const reason of [null, 42, false, [], {}]) {
						await expect(invoke({ ...base, reason })).rejects.toThrow(
							"Error: 'reason' must be a string.",
						);
						expect(converted).toBe(false);
						expect(getMemoryById(db, target.id)?.status).toBe("active");
						expect(
							db.prepare("SELECT * FROM memories WHERE id = ?").get(target.id),
						).toEqual(before);
						expect(
							db.prepare("SELECT * FROM memory_mutation_log ORDER BY id").all(),
						).toEqual(mutations);
					}
					const validReasons: Array<{ reason?: string }> = [
						{},
						{ reason: undefined },
						{ reason: "" },
						{ reason: "example" },
						{ reason: "null" },
					];
					for (const [index, extra] of validReasons.entries()) {
						const memory = insertMemory(db, {
							projectPath,
							category: "PROJECT_RULES",
							content: `A redundant fact number ${index}.`,
						});
						const args = { ...base, ids: [memory.id], ...extra };
						expect(prepareArguments(args)).toBe(args);
						const result = await invoke(args);
						expect(result.content[0]?.text).toContain("Archived memory");
						expect(getMemoryById(db, memory.id)?.status).toBe("archived");
						const row = db
							.prepare("SELECT metadata_json FROM memories WHERE id = ?")
							.get(memory.id) as { metadata_json: string | null };
						const metadata = row.metadata_json
							? JSON.parse(row.metadata_json)
							: {};
						expect(metadata.archive_reason).toBe(extra.reason || undefined);
						expect(
							db.prepare("SELECT * FROM memory_mutation_log ORDER BY id").all(),
						).toHaveLength(mutations.length + index + 1);
					}
				} finally {
					closeQuietly(db);
				}
			}
		});

		it("rejects invalid raw IDs before conversion without changing memories or mutations", async () => {
			for (const allowDreamerActions of [false, true]) {
				const db = createTestDb();
				try {
					const tool = createCtxMemoryTool({
						db,
						memoryEnabled: true,
						embeddingEnabled: false,
						allowDreamerActions,
					});
					const prepareArguments = tool.prepareArguments;
					if (!prepareArguments) throw new Error("prepareArguments is missing");
					const ctx = fakeContext("ses-fraction-memory") as never;
					const signal = new AbortController().signal;
					for (const content of ["原有记忆一", "原有记忆二"]) {
						const result = await tool.execute(
							"seed",
							{ action: "write", category: "PROJECT_RULES", content, ids: [] },
							signal,
							undefined,
							ctx,
						);
						expect(result.isError).not.toBe(true);
					}
					const before = [getMemoryById(db, 1), getMemoryById(db, 2)];
					expect(before[0]).not.toBeNull();
					const mutations = db
						.prepare("SELECT * FROM memory_mutation_log ORDER BY id")
						.all();
					for (const action of [
						"write",
						"get",
						"update",
						"archive",
						"merge",
					] as const) {
						for (const ids of [
							null,
							"3",
							[null],
							["3"],
							[1.5],
							["1.5"],
							[0],
							[-3],
							[1e20],
							[Number.MAX_SAFE_INTEGER + 1],
						]) {
							const raw = {
								action,
								category: "PROJECT_RULES",
								content: "修改内容",
								ids,
							};
							let converted = false;
							expect(() => {
								const prepared = prepareArguments(raw);
								converted = true;
								Value.Convert(tool.parameters, prepared);
							}).toThrow(
								"Error: 'ids' must be an array of positive memory IDs.",
							);
							expect(converted).toBe(false);
							expect([getMemoryById(db, 1), getMemoryById(db, 2)]).toEqual(
								before,
							);
							expect(
								db
									.prepare("SELECT * FROM memory_mutation_log ORDER BY id")
									.all(),
							).toEqual(mutations);
						}
					}
					for (const ids of [[], [1], [Number.MAX_SAFE_INTEGER], undefined]) {
						const args = {
							action: "write",
							category: "PROJECT_RULES",
							content: "null",
							ids,
						};
						expect(prepareArguments(args)).toBe(args);
					}
					const missing = {
						action: "write",
						category: "PROJECT_RULES",
						content: "null",
					};
					expect(prepareArguments(missing)).toBe(missing);
					const get = await tool.execute(
						"get-valid",
						prepareArguments({
							action: "get",
							category: "PROJECT_RULES",
							content: "",
							ids: [1],
						}),
						signal,
						undefined,
						ctx,
					);
					expect(get.isError).not.toBe(true);
					const write = await tool.execute(
						"write-null",
						prepareArguments({ ...missing, ids: [] }),
						signal,
						undefined,
						ctx,
					);
					expect(write.isError).not.toBe(true);
					expect(getMemoryById(db, 3)?.content).toBe("null");
				} finally {
					closeQuietly(db);
				}
			}
		});

		it("keeps the provider schema unchanged for memory IDs", () => {
			const db = createTestDb();
			try {
				const tool = createCtxMemoryTool({ db });
				const prepareArguments = tool.prepareArguments;
				if (!prepareArguments) throw new Error("prepareArguments is missing");
				const base = {
					action: "get",
					category: "PROJECT_RULES",
					content: "",
				};
				expect(Value.Check(tool.parameters, { ...base, ids: [0] })).toBe(true);
				expect(() => prepareArguments({ ...base, ids: [0] })).toThrow();
				expect(Value.Check(tool.parameters, { ...base, ids: [1] })).toBe(true);
				expect(Value.Check(tool.parameters, { ...base, ids: [] })).toBe(true);
				expect(
					Value.Check(tool.parameters, {
						...base,
						ids: [],
						content: undefined,
					}),
				).toBe(false);
				const { content: _content, ...missingContent } = base;
				expect(
					Value.Check(tool.parameters, { ...missingContent, ids: [] }),
				).toBe(false);
			} finally {
				closeQuietly(db);
			}
		});
	});

	describe("merge expiration date preservation (#1153)", () => {
		const EARLIER_EXPIRY = 2_100_000_000_000;
		const LATER_EXPIRY = 2_200_000_000_000;

		const cases: Array<{
			name: string;
			expiries: [number | null, number | null];
			expected: number | null;
		}> = [
			{
				name: "same explicit expiry",
				expiries: [EARLIER_EXPIRY, EARLIER_EXPIRY],
				expected: EARLIER_EXPIRY,
			},
			{
				name: "different expiry dates keeps the latest",
				expiries: [EARLIER_EXPIRY, LATER_EXPIRY],
				expected: LATER_EXPIRY,
			},
			{
				name: "expiring + non-expiring clears expiry",
				expiries: [EARLIER_EXPIRY, null],
				expected: null,
			},
		];

		for (const allowDreamerActions of [false, true]) {
			const pathLabel = allowDreamerActions ? "dreamer" : "primary";
			for (const reuseSourceText of [false, true]) {
				const modeLabel = reuseSourceText ? "reuse source text" : "new text";
				for (const testCase of cases) {
					it(`${pathLabel} / ${modeLabel} / ${testCase.name}`, async () => {
						const db = createTestDb();
						try {
							const ctx = fakeContext("ses-merge-expiry");
							const identity = resolveProjectIdentity(ctx.cwd);
							const firstContent = "Synthetic maintenance window 10";
							const secondContent =
								"Synthetic maintenance window 10 (same time)";
							const first = insertMemory(db, {
								projectPath: identity,
								category: "ARCHITECTURE",
								content: firstContent,
								expiresAt: testCase.expiries[0],
							});
							const second = insertMemory(db, {
								projectPath: identity,
								category: "ARCHITECTURE",
								content: secondContent,
								expiresAt: testCase.expiries[1],
							});
							const tool = createCtxMemoryTool({
								db,
								embeddingEnabled: false,
								allowDreamerActions,
							});
							const result = await tool.execute(
								"call-merge-expiry",
								{
									action: "merge",
									ids: [first.id, second.id],
									category: "ARCHITECTURE",
									content: reuseSourceText
										? firstContent
										: "Synthetic maintenance window 10 (confirmed)",
								},
								new AbortController().signal,
								undefined,
								ctx,
							);
							expect(result.isError).not.toBe(true);
							const active = getMemoriesByProject(db, identity, ["active"]);
							expect(active).toHaveLength(1);
							expect(active[0]?.expiresAt).toBe(testCase.expected);
						} finally {
							closeQuietly(db);
						}
					});
				}
			}
		}
	});
});
