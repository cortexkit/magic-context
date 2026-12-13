import { describe, expect, it } from "bun:test";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { DREAMER_AGENT } from "@magic-context/core/agents/dreamer";
import { writeTaskStateJson } from "@magic-context/core/features/magic-context/dreamer/storage-task-schedule";
import { V2_MEMORY_CATEGORIES } from "@magic-context/core/features/magic-context/memory/constants";
import { _resetProjectEmbeddingRegistryForTests } from "@magic-context/core/features/magic-context/memory/embedding";
import { resolveProjectIdentity } from "@magic-context/core/features/magic-context/memory/project-identity";
import {
	getMemoriesByProject,
	getMemoryById,
	insertMemory,
} from "@magic-context/core/features/magic-context/memory/storage-memory";
import {
	applyWorkline,
	createWorklineVisibility,
	resolveBoundWorkline,
	setWorklineStorePathForTests,
} from "@magic-context/core/features/magic-context/session-worklines";
import { getMemoryMutationsForRender } from "@magic-context/core/features/magic-context/storage";
import { handleUntrustedLoad } from "@magic-context/core/plugin/embedding-bootstrap-helpers";
import { closeQuietly } from "@magic-context/core/shared/sqlite-helpers";
import { createCtxMemoryTools as createOpenCodeMemoryTools } from "@magic-context/core/tools/ctx-memory/tools";
import { Value } from "typebox/value";
import { createTestDb, fakeContext } from "../test-utils.test";
import { createCtxMemoryListTool, createCtxMemoryTool } from "./ctx-memory";

describe("createCtxMemoryTool", () => {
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
				{ action: "write", ids: [], content: "x", category: "PROJECT_RULES" },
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
			// a provider would send (issue 793); `write` still ignores it.
			expect(primary.parameters.additionalProperties).toBe(true);
			expect(
				Value.Check(primary.parameters, {
					action: "write",
					ids: [],
					content: "A filler fact.",
					category: "PROJECT_RULES",
					limit: 5,
				}),
			).toBe(true);
			// The primary surface is write + update only. Consolidation (archive,
			// merge) and the id lookup (get) belong to the dreamer's registration.
			const primaryActions = (
				primary.parameters.properties.action as {
					anyOf?: Array<{ const?: string }>;
				}
			).anyOf?.map((option) => option.const);
			expect(primaryActions).toEqual(["write", "update"]);
			for (const action of ["archive", "merge", "get"] as const) {
				expect(
					Value.Check(primary.parameters, {
						action,
						ids: [1],
						content: "",
						category: "PROJECT_RULES",
					}),
				).toBe(false);
			}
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
			const foreign = insertMemory(db, {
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
			const foreignHidden = insertMemory(db, {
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
			const foreign = insertMemory(db, {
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

	it("ALLOWS a DREAMER merge of a foreign SHARED-category memory INSIDE a workspace (D1 parity)", async () => {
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
			const foreignShared = insertMemory(db, {
				projectPath: "git:foreign",
				category: "CONSTRAINTS", // shared
				content: "Foreign constraint shared with the workspace.",
			});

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

			// Fresh canonical inserted; both sources superseded → archived.
			expect(result.isError).toBeUndefined();
			expect(getMemoryById(db, own.id)?.status).toBe("archived");
			expect(getMemoryById(db, foreignShared.id)?.status).toBe("archived");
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
					allowDreamerActions: true,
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
					allowDreamerActions: true,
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
				const foreign = insertMemory(db, {
					projectPath: "git:foreign",
					category: "ARCHITECTURE",
					content: "Foreign architecture hidden by the share policy.",
				});
				const primary = createCtxMemoryTool({
					db,
					memoryEnabled: true,
					embeddingEnabled: false,
					allowDreamerActions: true,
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

		it("rejects >20 ids with a clear error", async () => {
			const db = createTestDb();
			try {
				const ctx = fakeContext("ses-get-many") as never;
				const primary = createCtxMemoryTool({
					db,
					memoryEnabled: true,
					embeddingEnabled: false,
					allowDreamerActions: true,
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
					allowDreamerActions: true,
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
				const dreamer = createCtxMemoryTool({
					db,
					memoryEnabled: true,
					embeddingEnabled: false,
					allowDreamerActions: true,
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
				const result = await dreamer.execute(
					"call-get-table",
					args,
					new AbortController().signal,
					undefined,
					ctx as never,
				);
				const openCodeText = await openCode.ctx_memory.execute(args, {
					directory: ctx.cwd,
					sessionID: "ses-get-table",
					agent: DREAMER_AGENT,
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
					allowDreamerActions: true,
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

		it("rejects invalid raw IDs before conversion without changing memories or mutations", async () => {
			for (const allowDreamerActions of [true]) {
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
				const tool = createCtxMemoryTool({ db, allowDreamerActions: true });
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
});

describe("createCtxMemoryTool — fold_into_category_entry", () => {
	it("a lane-bound session does not fold into a SHARED entry: that would publish its fact to every lane; it inserts instead", async () => {
		setWorklineStorePathForTests(storeFile());
		const db = createTestDb();
		try {
			const ctx = fakeContext("ses-fold-private") as never;
			const identity =
				resolveProjectIdentity((ctx as { cwd: string }).cwd) ?? "dir:test";
			applyWorkline({
				projectPath: identity,
				sessionId: "ses-fold-private",
				name: "private",
				categories: ["A", "B", "C", "D", "E"],
			});
			// Written by an unbound session: shared, visible to every lane.
			const shared = insertMemory(db, {
				projectPath: identity,
				category: "CONSTRAINTS",
				content: "shared entry",
				sourceSessionId: "ses-unbound",
			});
			const tool = createCtxMemoryTool({
				db,
				memoryEnabled: true,
				embeddingEnabled: false,
				resolveFoldIntoCategoryEntry: () => true,
			});
			const result = await tool.execute(
				"call-fold-shared",
				{
					action: "write",
					category: "CONSTRAINTS",
					content: "lane-private fact",
				},
				new AbortController().signal,
				undefined,
				ctx,
			);
			expect(result.content[0]?.text).toContain("Saved memory [ID:");
			expect(getMemoryById(db, shared.id)?.content).toBe("shared entry");
			expect(getMemoriesByProject(db, identity)).toHaveLength(2);
		} finally {
			setWorklineStorePathForTests(null);
			closeQuietly(db);
		}
	});

	it("an UNBOUND session does not fold into a lane's private entry: the fact would be filed inside that lane", async () => {
		setWorklineStorePathForTests(storeFile());
		const db = createTestDb();
		try {
			const ctx = fakeContext("ses-fold-unbound") as never;
			const identity =
				resolveProjectIdentity((ctx as { cwd: string }).cwd) ?? "dir:test";
			applyWorkline({
				projectPath: identity,
				sessionId: "ses-fold-lane-owner",
				name: "owner-lane",
				categories: ["A", "B", "C", "D", "E"],
			});
			const laneRow = insertMemory(db, {
				projectPath: identity,
				category: "CONSTRAINTS",
				content: "lane private entry",
				sourceSessionId: "ses-fold-lane-owner",
			});
			const tool = createCtxMemoryTool({
				db,
				memoryEnabled: true,
				embeddingEnabled: false,
				resolveFoldIntoCategoryEntry: () => true,
			});
			const result = await tool.execute(
				"call-fold-unbound",
				{
					action: "write",
					category: "CONSTRAINTS",
					content: "project level fact",
				},
				new AbortController().signal,
				undefined,
				ctx,
			);
			expect(result.content[0]?.text).toContain("Saved memory [ID:");
			expect(getMemoryById(db, laneRow.id)?.content).toBe("lane private entry");
			expect(getMemoriesByProject(db, identity)).toHaveLength(2);
		} finally {
			setWorklineStorePathForTests(null);
			closeQuietly(db);
		}
	});

	it("a lane-bound session folds into its OWN lane's entry (older than a shared one)", async () => {
		setWorklineStorePathForTests(storeFile());
		const db = createTestDb();
		try {
			const ctx = fakeContext("ses-fold-own") as never;
			const identity =
				resolveProjectIdentity((ctx as { cwd: string }).cwd) ?? "dir:test";
			applyWorkline({
				projectPath: identity,
				sessionId: "ses-fold-own",
				name: "own",
				categories: ["A", "B", "C", "D", "E"],
			});
			const mine = insertMemory(db, {
				projectPath: identity,
				category: "CONSTRAINTS",
				content: "my entry",
				sourceSessionId: "ses-fold-own",
			});
			insertMemory(db, {
				projectPath: identity,
				category: "CONSTRAINTS",
				content: "newer shared entry",
				sourceSessionId: "ses-unbound",
			});
			const tool = createCtxMemoryTool({
				db,
				memoryEnabled: true,
				embeddingEnabled: false,
				resolveFoldIntoCategoryEntry: () => true,
			});
			const result = await tool.execute(
				"call-fold-own",
				{ action: "write", category: "CONSTRAINTS", content: "my fact" },
				new AbortController().signal,
				undefined,
				ctx,
			);
			expect(result.content[0]?.text).toContain(
				`Appended to memory [ID: ${mine.id}]`,
			);
			expect(getMemoryById(db, mine.id)?.content).toBe("my entry\n■ my fact");
		} finally {
			setWorklineStorePathForTests(null);
			closeQuietly(db);
		}
	});
	const storeFile = () =>
		join(
			tmpdir(),
			`ctx-memory-fold-${process.pid}-${Date.now()}`,
			"worklines.json",
		) + Math.random();

	it("an unbound session's write joins the project's newest entry of the category instead of a new row", async () => {
		setWorklineStorePathForTests(storeFile());
		const db = createTestDb();
		try {
			const ctx = fakeContext("ses-writer") as never;
			const identity =
				resolveProjectIdentity((ctx as { cwd: string }).cwd) ?? "dir:test";
			const entry = insertMemory(db, {
				projectPath: identity,
				category: "CONSTRAINTS",
				content: "existing entry",
				sourceSessionId: "ses-other",
			});
			const tool = createCtxMemoryTool({
				db,
				memoryEnabled: true,
				embeddingEnabled: false,
				resolveFoldIntoCategoryEntry: () => true,
			});
			const result = await tool.execute(
				"call-fold",
				{ action: "write", category: "CONSTRAINTS", content: "learned later" },
				new AbortController().signal,
				undefined,
				ctx,
			);
			expect(result.content[0]?.text).toContain(
				`Appended to memory [ID: ${entry.id}]`,
			);
			expect(getMemoriesByProject(db, identity)).toHaveLength(1);
			expect(getMemoryById(db, entry.id)?.content).toBe(
				"existing entry\n■ learned later",
			);
		} finally {
			setWorklineStorePathForTests(null);
			closeQuietly(db);
		}
	});

	it("a lane-bound session folds only into its own lane's entry, never another lane's newer one", async () => {
		setWorklineStorePathForTests(storeFile());
		const db = createTestDb();
		try {
			const ctx = fakeContext("ses-fold-two") as never;
			const identity =
				resolveProjectIdentity((ctx as { cwd: string }).cwd) ?? "dir:test";
			applyWorkline({
				projectPath: identity,
				sessionId: "ses-fold-one",
				name: "one",
				categories: ["A", "B", "C", "D", "E"],
			});
			applyWorkline({
				projectPath: identity,
				sessionId: "ses-fold-two",
				name: "two",
				categories: ["A", "B", "C", "D", "E"],
			});
			const mine = insertMemory(db, {
				projectPath: identity,
				category: "CONSTRAINTS",
				content: "two's entry",
				sourceSessionId: "ses-fold-two",
			});
			const theirs = insertMemory(db, {
				projectPath: identity,
				category: "CONSTRAINTS",
				content: "one's newer entry",
				sourceSessionId: "ses-fold-one",
			});
			expect(theirs.id).toBeGreaterThan(mine.id);
			const tool = createCtxMemoryTool({
				db,
				memoryEnabled: true,
				embeddingEnabled: false,
				resolveFoldIntoCategoryEntry: () => true,
			});
			await tool.execute(
				"call-fold-lane",
				{ action: "write", category: "CONSTRAINTS", content: "two learned" },
				new AbortController().signal,
				undefined,
				ctx,
			);
			expect(getMemoryById(db, mine.id)?.content).toBe(
				"two's entry\n■ two learned",
			);
			expect(getMemoryById(db, theirs.id)?.content).toBe("one's newer entry");
			expect(getMemoriesByProject(db, identity)).toHaveLength(2);
		} finally {
			setWorklineStorePathForTests(null);
			closeQuietly(db);
		}
	});

	it("with the fold off the write is its own row (default behaviour)", async () => {
		setWorklineStorePathForTests(storeFile());
		const db = createTestDb();
		try {
			const ctx = fakeContext("ses-nofold") as never;
			const identity =
				resolveProjectIdentity((ctx as { cwd: string }).cwd) ?? "dir:test";
			insertMemory(db, {
				projectPath: identity,
				category: "CONSTRAINTS",
				content: "entry",
				sourceSessionId: "x",
			});
			const tool = createCtxMemoryTool({
				db,
				memoryEnabled: true,
				embeddingEnabled: false,
			});
			await tool.execute(
				"call-nofold",
				{ action: "write", category: "CONSTRAINTS", content: "new" },
				new AbortController().signal,
				undefined,
				ctx,
			);
			expect(getMemoriesByProject(db, identity)).toHaveLength(2);
		} finally {
			setWorklineStorePathForTests(null);
			closeQuietly(db);
		}
	});
});

describe("createCtxMemoryTool — workline ownership", () => {
	it("an UNBOUND session cannot update another lane's memory by id either (no leave -> edit -> rejoin)", async () => {
		const storeFile = join(
			tmpdir(),
			`ctx-memory-workline-unbound-${process.pid}-${Date.now()}`,
			"worklines.json",
		);
		setWorklineStorePathForTests(storeFile);
		const db = createTestDb();
		try {
			const ctx = fakeContext("ses-unbound-editor") as never;
			const identity =
				resolveProjectIdentity((ctx as { cwd: string }).cwd) ?? "dir:test";
			applyWorkline({
				projectPath: identity,
				sessionId: "ses-lane-owner",
				name: "owner-lane",
				categories: ["A", "B", "C", "D", "E"],
			});
			const foreign = insertMemory(db, {
				projectPath: identity,
				category: "CONSTRAINTS",
				content: "Lane-private fact.",
				sourceSessionId: "ses-lane-owner",
			});
			const tool = createCtxMemoryTool({
				db,
				memoryEnabled: true,
				embeddingEnabled: false,
			});
			const result = await tool.execute(
				"call-update-private-unbound",
				{
					action: "update",
					ids: [foreign.id],
					content: "Rewritten by an unbound session.",
					category: "CONSTRAINTS",
				},
				new AbortController().signal,
				undefined,
				ctx,
			);
			expect(result.isError).toBe(true);
			expect(result.content[0]?.text).toContain("was not found");
			expect(getMemoryById(db, foreign.id)?.content).toBe("Lane-private fact.");
		} finally {
			setWorklineStorePathForTests(null);
			closeQuietly(db);
		}
	});
	it("a bound primary session cannot update another lane's memory even with the id", async () => {
		const storeFile = join(
			tmpdir(),
			`ctx-memory-workline-${process.pid}-${Date.now()}`,
			"worklines.json",
		);
		setWorklineStorePathForTests(storeFile);
		const db = createTestDb();
		try {
			const ctx = fakeContext("ses-lane-two") as never;
			const identity = resolveProjectIdentity((ctx as { cwd: string }).cwd);
			applyWorkline({
				projectPath: identity,
				sessionId: "ses-lane-one",
				name: "one",
				categories: ["A", "B", "C", "D", "E"],
			});
			applyWorkline({
				projectPath: identity,
				sessionId: "ses-lane-two",
				name: "two",
				categories: ["A", "B", "C", "D", "E"],
			});
			const foreign = insertMemory(db, {
				projectPath: identity ?? "dir:test",
				category: "CONSTRAINTS",
				content: "Lane one keeps this to itself.",
				sourceSessionId: "ses-lane-one",
			});
			const tool = createCtxMemoryTool({
				db,
				memoryEnabled: true,
				embeddingEnabled: false,
			});
			const result = await tool.execute(
				"call-update-foreign",
				{
					action: "update",
					ids: [foreign.id],
					content: "Rewritten by lane two.",
					category: "CONSTRAINTS",
				},
				new AbortController().signal,
				undefined,
				ctx,
			);
			expect(result.isError).toBe(true);
			expect(result.content[0]?.text).toContain("was not found");
			expect(getMemoryById(db, foreign.id)?.content).toBe(
				"Lane one keeps this to itself.",
			);
		} finally {
			setWorklineStorePathForTests(null);
			closeQuietly(db);
		}
	});
});

describe("createCtxMemoryTool — dreamer merge keeps lane ownership", () => {
	it("refuses to merge memories from two different lanes: the merged row could belong to only one", async () => {
		const storeFile = join(
			tmpdir(),
			`ctx-memory-merge-cross-${process.pid}-${Date.now()}`,
			"worklines.json",
		);
		setWorklineStorePathForTests(storeFile);
		const db = createTestDb();
		try {
			const ctx = fakeContext("dreamer-merge") as never;
			const identity =
				resolveProjectIdentity((ctx as { cwd: string }).cwd) ?? "dir:test";
			applyWorkline({
				projectPath: identity,
				sessionId: "ses-a",
				name: "lane-a",
				categories: ["A", "B", "C", "D", "E"],
			});
			applyWorkline({
				projectPath: identity,
				sessionId: "ses-b",
				name: "lane-b",
				categories: ["A", "B", "C", "D", "E"],
			});
			const a = insertMemory(db, {
				projectPath: identity,
				category: "CONSTRAINTS",
				content: "a private",
				sourceSessionId: "ses-a",
			});
			const b = insertMemory(db, {
				projectPath: identity,
				category: "CONSTRAINTS",
				content: "b private",
				sourceSessionId: "ses-b",
			});
			const tool = createCtxMemoryTool({
				db,
				memoryEnabled: true,
				embeddingEnabled: false,
				allowDreamerActions: true,
			});
			const result = await tool.execute(
				"call-merge-cross",
				{
					action: "merge",
					ids: [a.id, b.id],
					content: "a private and b private",
					category: "CONSTRAINTS",
				},
				new AbortController().signal,
				undefined,
				fakeContext("dreamer-merge") as never,
			);
			expect(result.isError).toBe(true);
			expect(result.content[0]?.text).toContain("different worklines");
			expect(getMemoryById(db, a.id)?.status).toBe("active");
			expect(getMemoryById(db, b.id)?.status).toBe("active");
		} finally {
			setWorklineStorePathForTests(null);
			closeQuietly(db);
		}
	});
	it("refuses to merge a shared memory with a lane memory: the shared fact would vanish from every other lane", async () => {
		const storeFile = join(
			tmpdir(),
			`ctx-memory-merge-mixed-${process.pid}-${Date.now()}`,
			"worklines.json",
		);
		setWorklineStorePathForTests(storeFile);
		const db = createTestDb();
		try {
			const ctx = fakeContext("dreamer-merge-mixed") as never;
			const identity =
				resolveProjectIdentity((ctx as { cwd: string }).cwd) ?? "dir:test";
			applyWorkline({
				projectPath: identity,
				sessionId: "ses-mixed-a",
				name: "lane-mixed",
				categories: ["A", "B", "C", "D", "E"],
			});
			const laneRow = insertMemory(db, {
				projectPath: identity,
				category: "CONSTRAINTS",
				content: "lane private fact",
				sourceSessionId: "ses-mixed-a",
			});
			const sharedRow = insertMemory(db, {
				projectPath: identity,
				category: "CONSTRAINTS",
				content: "project wide fact",
				sourceSessionId: null,
			});
			const tool = createCtxMemoryTool({
				db,
				memoryEnabled: true,
				embeddingEnabled: false,
				allowDreamerActions: true,
			});
			const result = await tool.execute(
				"call-merge-mixed",
				{
					action: "merge",
					ids: [sharedRow.id, laneRow.id],
					content: "merged fact",
					category: "CONSTRAINTS",
				},
				new AbortController().signal,
				undefined,
				fakeContext("dreamer-merge-mixed") as never,
			);
			expect(result.isError).toBe(true);
			expect(result.content[0]?.text).toContain("Cannot merge a shared memory");
			expect(getMemoryById(db, sharedRow.id)?.status).toBe("active");
			expect(getMemoryById(db, laneRow.id)?.status).toBe("active");
		} finally {
			setWorklineStorePathForTests(null);
			closeQuietly(db);
		}
	});

	it("a canonical memory merged from one lane's memories is claimed into that lane, not shared", async () => {
		const storeFile = join(
			tmpdir(),
			`ctx-memory-merge-lane-${process.pid}-${Date.now()}`,
			"worklines.json",
		);
		setWorklineStorePathForTests(storeFile);
		const db = createTestDb();
		try {
			const ctx = fakeContext("ses-dreamer-child") as never;
			const cwd = (ctx as { cwd: string }).cwd;
			const identity = resolveProjectIdentity(cwd);
			if (!identity) throw new Error("no identity");
			applyWorkline({
				projectPath: resolveProjectIdentity(cwd),
				sessionId: "ses-lane-one",
				name: "one",
				categories: ["A", "B", "C", "D", "E"],
			});
			applyWorkline({
				projectPath: resolveProjectIdentity(cwd),
				sessionId: "ses-lane-two",
				name: "two",
				categories: ["A", "B", "C", "D", "E"],
			});
			const a = insertMemory(db, {
				projectPath: identity,
				category: "CONSTRAINTS",
				content: "Lane one fact, first half.",
				sourceSessionId: "ses-lane-one",
			});
			const b = insertMemory(db, {
				projectPath: identity,
				category: "CONSTRAINTS",
				content: "Lane one fact, second half.",
				sourceSessionId: "ses-lane-one",
			});
			const dreamer = createCtxMemoryTool({
				db,
				memoryEnabled: true,
				embeddingEnabled: false,
				allowDreamerActions: true,
			});
			const merged = await dreamer.execute(
				"merge",
				{
					action: "merge",
					ids: [a.id, b.id],
					content: "Lane one fact, whole.",
					category: "CONSTRAINTS",
				},
				new AbortController().signal,
				undefined,
				ctx,
			);
			expect(merged.isError).toBeUndefined();
			const canonicalId = Number(
				/canonical memory \[ID: (\d+)\]/.exec(
					merged.content[0]?.text ?? "",
				)?.[1],
			);
			expect(Number.isInteger(canonicalId)).toBe(true);

			const laneTwo = createWorklineVisibility(
				resolveBoundWorkline(identity, "ses-lane-two"),
			);
			const laneOne = createWorklineVisibility(
				resolveBoundWorkline(identity, "ses-lane-one"),
			);
			const canonical = {
				id: canonicalId,
				sourceSessionId: "ses-dreamer-child",
			};
			expect(laneTwo(canonical)).toBe(false);
			expect(laneOne(canonical)).toBe(true);
		} finally {
			setWorklineStorePathForTests(null);
			closeQuietly(db);
		}
	});
});

describe("createCtxMemoryTool — workline categories", () => {
	const lane = ["FRONTEND_ROUTES", "UI_RULES", "PORTS", "TOOLING", "TESTS"];

	it("a bound session writes with one of its lane's categories; an unbound session cannot", async () => {
		const storeFile = join(
			tmpdir(),
			`ctx-memory-lane-cat-${process.pid}-${Date.now()}`,
			"worklines.json",
		);
		setWorklineStorePathForTests(storeFile);
		const db = createTestDb();
		try {
			const cwd = process.cwd();
			applyWorkline({
				projectPath: resolveProjectIdentity(cwd),
				sessionId: "ses-lane",
				name: "front",
				categories: lane,
			});
			const tool = createCtxMemoryTool({
				db,
				memoryEnabled: true,
				embeddingEnabled: false,
			});
			const write = (sessionId: string, category: string) =>
				tool.execute(
					"w",
					{
						action: "write",
						ids: [],
						content: `fact in ${category}`,
						category,
					},
					new AbortController().signal,
					undefined,
					fakeContext(sessionId, cwd) as never,
				);
			const bound = await write("ses-lane", "PORTS");
			expect(bound.isError).toBeUndefined();
			expect(bound.content[0]?.text).toMatch(
				/Saved memory \[ID: \d+\] in PORTS/,
			);
			const defaultToo = await write("ses-lane", "CONSTRAINTS");
			expect(defaultToo.isError).toBeUndefined();
			const unbound = await write("ses-unbound", "PORTS");
			expect(unbound.isError).toBe(true);
			expect(unbound.content[0]?.text).toContain("Unknown category 'PORTS'");
			expect(unbound.content[0]?.text).toContain(
				"PROJECT_RULES, ARCHITECTURE, CONSTRAINTS, CONFIG_VALUES, NAMING",
			);
			expect(unbound.content[0]?.text).not.toContain("FRONTEND_ROUTES");
			const nonsense = await write("ses-lane", "NOT_A_CATEGORY");
			expect(nonsense.isError).toBe(true);
			expect(nonsense.content[0]?.text).toContain("FRONTEND_ROUTES");
		} finally {
			setWorklineStorePathForTests(null);
			closeQuietly(db);
		}
	});
});

/**
 * ctx_memory update and write dedup under workline ownership. All cases share
 * one project identity (process.cwd()) and the default category set so the
 * (project, category, hash) dedup key is the same for every session.
 */
describe("createCtxMemoryTool — workline update and dedup edges", () => {
	const LANE_ONE = ["ONE_A", "ONE_B", "ONE_C", "ONE_D", "ONE_E"];
	const LANE_TWO = ["TWO_A", "TWO_B", "TWO_C", "TWO_D", "TWO_E"];
	const cwd = process.cwd();

	type Fixture = Awaited<ReturnType<typeof createCtxMemoryTool>>;

	/** Applies lane one (ses-one) and lane two (ses-two), returns a primary tool and a runner. */
	const setup = () => {
		const storeFile = join(
			tmpdir(),
			`ctx-memory-workline-edges-${process.pid}-${Date.now()}-${Math.random()}`,
			"worklines.json",
		);
		setWorklineStorePathForTests(storeFile);
		const db = createTestDb();
		applyWorkline({
			projectPath: resolveProjectIdentity(cwd),
			sessionId: "ses-one",
			name: "one",
			categories: LANE_ONE,
		});
		applyWorkline({
			projectPath: resolveProjectIdentity(cwd),
			sessionId: "ses-two",
			name: "two",
			categories: LANE_TWO,
		});
		const tool = createCtxMemoryTool({
			db,
			memoryEnabled: true,
			embeddingEnabled: false,
		});
		const run = (sessionId: string, params: Record<string, unknown>) =>
			tool.execute(
				"call",
				params as never,
				new AbortController().signal,
				undefined,
				fakeContext(sessionId, cwd) as never,
			);
		const text = (r: Awaited<ReturnType<typeof run>>) =>
			r.content[0]?.text ?? "";
		return { db, tool: tool as Fixture, run, text };
	};

	it("update: a bound session updates its own lane's memory and a shared memory, and is refused on another lane's", async () => {
		const { db, run, text } = setup();
		try {
			const identity = resolveProjectIdentity(cwd);
			if (!identity) throw new Error("no identity");
			const own = insertMemory(db, {
				projectPath: identity,
				category: "CONSTRAINTS",
				content: "lane two's own fact",
				sourceSessionId: "ses-two",
			});
			const shared = insertMemory(db, {
				projectPath: identity,
				category: "CONSTRAINTS",
				content: "a shared fact",
				sourceSessionId: null,
			});
			const foreign = insertMemory(db, {
				projectPath: identity,
				category: "CONSTRAINTS",
				content: "lane one's private fact",
				sourceSessionId: "ses-one",
			});

			const ownResult = await run("ses-two", {
				action: "update",
				ids: [own.id],
				content: "lane two rewrote its own fact",
				category: "CONSTRAINTS",
			});
			expect(ownResult.isError).toBeUndefined();
			expect(text(ownResult)).toBe(
				`Updated memory [ID: ${own.id}] in CONSTRAINTS.`,
			);
			expect(getMemoryById(db, own.id)?.content).toBe(
				"lane two rewrote its own fact",
			);

			const sharedResult = await run("ses-two", {
				action: "update",
				ids: [shared.id],
				content: "a shared fact, edited from lane two",
				category: "CONSTRAINTS",
			});
			expect(sharedResult.isError).toBeUndefined();
			expect(text(sharedResult)).toBe(
				`Updated memory [ID: ${shared.id}] in CONSTRAINTS.`,
			);
			expect(getMemoryById(db, shared.id)?.content).toBe(
				"a shared fact, edited from lane two",
			);
			// Editing a shared memory does NOT move it into the editor's lane: ownership stays derived from the author.
			expect(
				createWorklineVisibility(resolveBoundWorkline(cwd, "ses-one"))({
					id: shared.id,
					sourceSessionId: null,
				}),
			).toBe(true);

			const foreignResult = await run("ses-two", {
				action: "update",
				ids: [foreign.id],
				content: "lane two tries to rewrite lane one's fact",
				category: "CONSTRAINTS",
			});
			expect(foreignResult.isError).toBe(true);
			expect(text(foreignResult)).toBe(
				`Error: Memory with ID ${foreign.id} was not found.`,
			);
			expect(getMemoryById(db, foreign.id)?.content).toBe(
				"lane one's private fact",
			);
		} finally {
			setWorklineStorePathForTests(null);
			closeQuietly(db);
		}
	});

	it("update: recategorizing to a category of ANOTHER lane is refused with Unknown category (only own lane + default five are accepted)", async () => {
		const { db, run, text } = setup();
		try {
			const identity = resolveProjectIdentity(cwd);
			if (!identity) throw new Error("no identity");
			const own = insertMemory(db, {
				projectPath: identity,
				category: "TWO_A",
				content: "lane two fact in a lane category",
				sourceSessionId: "ses-two",
			});
			const toForeignCategory = await run("ses-two", {
				action: "update",
				ids: [own.id],
				content: "lane two fact in a lane category",
				category: "ONE_A",
			});
			expect(toForeignCategory.isError).toBe(true);
			expect(text(toForeignCategory)).toBe(
				`Error: Unknown category 'ONE_A'. Use one of: ${[...V2_MEMORY_CATEGORIES, ...LANE_TWO].join(", ")}.`,
			);
			// The refusal lists the caller's own lane categories and never the other lane's.
			expect(text(toForeignCategory)).toContain("TWO_A");
			expect(text(toForeignCategory)).not.toContain("ONE_B");
			expect(getMemoryById(db, own.id)?.category).toBe("TWO_A");

			// Moving within the own lane's categories and to a default category both work.
			const withinLane = await run("ses-two", {
				action: "update",
				ids: [own.id],
				content: "lane two fact in a lane category",
				category: "TWO_B",
			});
			expect(withinLane.isError).toBeUndefined();
			expect(getMemoryById(db, own.id)?.category).toBe("TWO_B");
			const toDefault = await run("ses-two", {
				action: "update",
				ids: [own.id],
				content: "lane two fact in a lane category",
				category: "NAMING",
			});
			expect(toDefault.isError).toBeUndefined();
			expect(getMemoryById(db, own.id)?.category).toBe("NAMING");
		} finally {
			setWorklineStorePathForTests(null);
			closeQuietly(db);
		}
	});

	it("write dedup: a second lane writing identical content is told it exists but is not visible, without leaking the id; an unbound session gets the id", async () => {
		const { db, run, text } = setup();
		try {
			const first = await run("ses-one", {
				action: "write",
				ids: [],
				content: "The build port is 4321.",
				category: "CONSTRAINTS",
			});
			expect(first.isError).toBeUndefined();
			const firstId = Number(
				/Saved memory \[ID: (\d+)\]/.exec(text(first))?.[1],
			);
			expect(Number.isInteger(firstId)).toBe(true);
			expect(firstId).toBeGreaterThan(0);

			const fromTwo = await run("ses-two", {
				action: "write",
				ids: [],
				content: "The build port is 4321.",
				category: "CONSTRAINTS",
			});
			expect(fromTwo.isError).toBe(true);
			expect(text(fromTwo)).toBe(
				"Error: A memory with this content already exists in this project but is not visible from this workline.",
			);
			expect(text(fromTwo)).not.toMatch(/\d{3,}/);
			expect(text(fromTwo)).not.toContain(String(firstId));
			expect(text(fromTwo)).not.toContain("[ID:");

			// No second row was inserted: the store still holds exactly one copy.
			const identity = resolveProjectIdentity(cwd);
			if (!identity) throw new Error("no identity");
			const rows = db
				.prepare(
					"SELECT COUNT(*) AS n FROM memories WHERE project_path = ? AND content = ?",
				)
				.get(identity, "The build port is 4321.") as { n: number };
			expect(rows.n).toBe(1);

			const unbound = await run("ses-unbound", {
				action: "write",
				ids: [],
				content: "The build port is 4321.",
				category: "CONSTRAINTS",
			});
			expect(unbound.isError).toBeUndefined();
			expect(text(unbound)).toBe(
				`Memory already exists [ID: ${firstId}] in CONSTRAINTS (seen count incremented).`,
			);

			// The same lane's second write also gets the id (it is visible to itself).
			const sameLane = await run("ses-one", {
				action: "write",
				ids: [],
				content: "The build port is 4321.",
				category: "CONSTRAINTS",
			});
			expect(text(sameLane)).toBe(
				`Memory already exists [ID: ${firstId}] in CONSTRAINTS (seen count incremented).`,
			);
		} finally {
			setWorklineStorePathForTests(null);
			closeQuietly(db);
		}
	});
});
