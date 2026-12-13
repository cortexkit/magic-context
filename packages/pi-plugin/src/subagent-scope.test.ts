import { afterEach, describe, expect, it } from "bun:test";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { insertMemory } from "@magic-context/core/features/magic-context/memory";
import { resolveProjectIdentity } from "@magic-context/core/features/magic-context/memory/project-identity";
import {
	applyWorkline,
	joinWorkline,
	setWorklineStorePathForTests,
} from "@magic-context/core/features/magic-context/session-worklines";
import { closeQuietly } from "@magic-context/core/shared/sqlite-helpers";
import {
	forgetSubagentParent,
	memoryScopeSessionId,
	rememberSubagentParent,
} from "./subagent-scope";
import { createTestDb, fakeContext } from "./test-utils.test";
import { createCtxMemoryTool } from "./tools/ctx-memory";
import { createCtxNoteTool } from "./tools/ctx-note";
import { createCtxSearchTool } from "./tools/ctx-search";
import { createCtxWorklineTool } from "./tools/ctx-workline";

const PARENT = "ses-parent-1";
const CHILD = "ses-child-1";

function subagentCtx(parentSessionId = PARENT, sessionId = CHILD) {
	return fakeContext(sessionId, process.cwd(), ["entry-1"], undefined, [
		{ type: "session", id: "h" },
		{
			type: "custom",
			id: "e1",
			parentId: "h",
			customType: "pi-subagents:parent",
			data: { parentSessionId },
		},
	]) as never;
}

function primaryCtx(sessionId = PARENT) {
	return fakeContext(sessionId) as never;
}

let storePath: string | null = null;

afterEach(() => {
	if (storePath) {
		setWorklineStorePathForTests(null);
		storePath = null;
	}
	forgetSubagentParent(CHILD);
	forgetSubagentParent(PARENT);
});

describe("subagent scope — identification", () => {
	it("reads the parent from pi-subagents' marker entry", () => {
		expect(rememberSubagentParent(CHILD, subagentCtx())).toBe(PARENT);
		expect(memoryScopeSessionId(CHILD)).toBe(PARENT);
	});

	it("a session without the marker stays primary and keeps its own scope", () => {
		expect(rememberSubagentParent(PARENT, primaryCtx())).toBeUndefined();
		expect(memoryScopeSessionId(PARENT)).toBe(PARENT);
	});

	it("a fork/clone session has a parentSession header but no marker: still primary", () => {
		const forkCtx = fakeContext(
			"ses-fork",
			process.cwd(),
			["entry-1"],
			undefined,
			[
				{ type: "session", id: "h", parentSession: "/sessions/parent.jsonl" },
				{ type: "message", id: "e1", message: { role: "user", content: [] } },
			],
		) as never;
		expect(rememberSubagentParent("ses-fork", forkCtx)).toBeUndefined();
		expect(memoryScopeSessionId("ses-fork")).toBe("ses-fork");
		forgetSubagentParent("ses-fork");
	});
});

describe("subagent scope — no memory-board tools", () => {
	const tools = [
		["ctx_memory", (deps: never) => createCtxMemoryTool(deps)],
		["ctx_workline", (deps: never) => createCtxWorklineTool(deps)],
		["ctx_search", (deps: never) => createCtxSearchTool(deps)],
		["ctx_note", (deps: never) => createCtxNoteTool(deps)],
	] as const;

	for (const [name, make] of tools) {
		it(`${name} refuses a subagent session and allows the parent`, async () => {
			const db = createTestDb();
			try {
				const deps = {
					db,
					memoryEnabled: true,
					embeddingEnabled: false,
					smartNotesEnabled: true,
					dreamerEnabled: false,
				} as never;
				const tool = make(deps);
				const args =
					name === "ctx_workline"
						? { action: "list" }
						: name === "ctx_search"
							? { query: "anything" }
							: { action: "write", category: "CONSTRAINTS", content: "x" };
				const refused = await tool.execute(
					"call-child",
					args as never,
					new AbortController().signal,
					undefined,
					subagentCtx(),
				);
				expect(refused.isError).toBe(true);
				expect(refused.content[0]?.text).toContain(
					"not available in a subagent session",
				);
				// The parent (no marker) is not refused by the subagent guard.
				const allowed = await tool.execute(
					"call-parent",
					args as never,
					new AbortController().signal,
					undefined,
					primaryCtx("ses-parent-allowed"),
				);
				expect(allowed.content[0]?.text ?? "").not.toContain(
					"not available in a subagent session",
				);
				forgetSubagentParent("ses-parent-allowed");
			} finally {
				closeQuietly(db);
			}
		});
	}
});

describe("subagent scope — shares the parent's memory board", () => {
	it("resolves the parent's workline binding for a child session", async () => {
		storePath = join(
			tmpdir(),
			`subagent-scope-${process.pid}-${Date.now()}`,
			"worklines.json",
		);
		setWorklineStorePathForTests(storePath);
		const db = createTestDb();
		try {
			const ctx = primaryCtx();
			const identity =
				resolveProjectIdentity((ctx as { cwd: string }).cwd) ?? "dir:test";
			applyWorkline({
				projectPath: identity,
				sessionId: PARENT,
				name: "lane-parent",
				categories: ["A", "B", "C", "D", "E"],
			});
			const own = insertMemory(db, {
				projectPath: identity,
				category: "CONSTRAINTS",
				content: "parent lane fact",
				sourceSessionId: PARENT,
			});
			// A second lane owns its own memory, so the child must not see it.
			applyWorkline({
				projectPath: identity,
				sessionId: "ses-other-lane",
				name: "lane-other",
				categories: ["A", "B", "C", "D", "E"],
			});
			const other = insertMemory(db, {
				projectPath: identity,
				category: "CONSTRAINTS",
				content: "another lane fact",
				sourceSessionId: "ses-other-lane",
			});
			const { createWorklineVisibility, resolveBoundWorkline } = await import(
				"@magic-context/core/features/magic-context/session-worklines"
			);
			// What the child resolves after rememberSubagentParent ran.
			rememberSubagentParent(CHILD, subagentCtx());
			const bound = resolveBoundWorkline(identity, memoryScopeSessionId(CHILD));
			expect(bound?.name).toBe("lane-parent");
			const visible = createWorklineVisibility(bound);
			expect(visible(own)).toBe(true);
			expect(visible(other)).toBe(false);
			// Without the scope mapping the child would be unbound and see both.
			expect(resolveBoundWorkline(identity, CHILD)).toBeNull();
		} finally {
			closeQuietly(db);
		}
	});
});
