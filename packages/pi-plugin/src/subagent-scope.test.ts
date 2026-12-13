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
	subagentParentOf,
} from "./subagent-scope";
import { createTestDb, fakeContext } from "./test-utils.test";
import { createCtxMemoryTool } from "./tools/ctx-memory";
import { createCtxNoteTool } from "./tools/ctx-note";
import { createCtxSearchTool } from "./tools/ctx-search";
import { createCtxWorklineTool } from "./tools/ctx-workline";

const PARENT = "ses-parent-1";
const CHILD = "ses-child-1";

function subagentCtx(parentSessionId = PARENT, sessionId = CHILD) {
	const entries = [
		{ type: "session", id: "h" },
		{
			type: "custom",
			id: "e1",
			parentId: "h",
			customType: "pi-subagents:parent",
			data: { parentSessionId },
		},
	];
	const ctx = fakeContext(
		sessionId,
		process.cwd(),
		["entry-1"],
		undefined,
		entries,
	);
	// The marker sits on the ACTIVE branch: that is what the reader scopes to.
	(
		ctx as { sessionManager: { getBranch: () => unknown } }
	).sessionManager.getBranch = () => entries;
	return ctx as never;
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

	it("a grandchild resolves the same board as its grandparent", () => {
		rememberSubagentParent("ses-child-a", subagentCtx(PARENT, "ses-child-a"));
		const grandchild = rememberSubagentParent(
			"ses-grandchild",
			subagentCtx("ses-child-a", "ses-grandchild"),
		);
		expect(grandchild).toBe(PARENT);
		expect(memoryScopeSessionId("ses-grandchild")).toBe(PARENT);
		// Direct parent is still reported for diagnostics.
		expect(subagentParentOf("ses-grandchild")).toBe("ses-child-a");
		forgetSubagentParent("ses-child-a");
		forgetSubagentParent("ses-grandchild");
	});

	it("ignores a marker left on an abandoned branch (fork that moved on)", () => {
		const forkedBranch = fakeContext(
			"ses-fork-branch",
			process.cwd(),
			["entry-1"],
			undefined,
			[
				{
					type: "custom",
					id: "e1",
					customType: "pi-subagents:parent",
					data: { parentSessionId: PARENT },
				},
			],
		) as never;
		// getBranch() is the ACTIVE branch and carries no marker.
		(
			forkedBranch as { sessionManager: { getBranch: () => unknown } }
		).sessionManager.getBranch = () => [
			{ type: "message", id: "m1", message: { role: "user", content: [] } },
		];
		expect(
			rememberSubagentParent("ses-fork-branch", forkedBranch),
		).toBeUndefined();
		expect(memoryScopeSessionId("ses-fork-branch")).toBe("ses-fork-branch");
	});

	it("re-derives the link after the cache forgot it (eviction is not authority)", () => {
		const ctx = subagentCtx();
		expect(rememberSubagentParent(CHILD, ctx)).toBe(PARENT);
		forgetSubagentParent(CHILD);
		expect(memoryScopeSessionId(CHILD)).toBe(CHILD);
		// The context pass calls rememberSubagentParent again; it must recover.
		expect(rememberSubagentParent(CHILD, ctx)).toBe(PARENT);
		expect(memoryScopeSessionId(CHILD)).toBe(PARENT);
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
					denySubagentSessions: true,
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

	// Magic Context's own worker children (dreamer, historian) run the lean
	// subagent-entry.ts registration, which never sets denySubagentSessions: they
	// must keep writing memories even though pi-subagents marks them too.
	it("a lean-registered ctx_memory keeps working in a marked child session", async () => {
		const db = createTestDb();
		try {
			const tool = createCtxMemoryTool({
				db,
				allowDreamerActions: true,
				memoryEnabled: true,
				embeddingEnabled: false,
			} as never);
			const result = await tool.execute(
				"call-dreamer-child",
				// biome-ignore lint/suspicious/noExplicitAny: test-only loose args
				{
					action: "write",
					category: "CONSTRAINTS",
					content: "dreamer fact",
				} as never,
				new AbortController().signal,
				undefined,
				subagentCtx(),
			);
			expect(result.content[0]?.text ?? "").not.toContain(
				"not available in a subagent session",
			);
		} finally {
			closeQuietly(db);
		}
	});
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
