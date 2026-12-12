import { describe, expect, it } from "bun:test";
import { readFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import {
	resolveProjectIdentity,
	resolveProjectIdentityForSession,
} from "@magic-context/core/features/magic-context/memory/project-identity";
import { insertMemory } from "@magic-context/core/features/magic-context/memory/storage-memory";
import {
	setWorklineStorePathForTests,
	worklineProjectKey,
} from "@magic-context/core/features/magic-context/session-worklines";
import { closeQuietly } from "@magic-context/core/shared/sqlite-helpers";
import { Value } from "typebox/value";
import { createTestDb, fakeContext } from "../test-utils.test";
import { createCtxWorklineTool } from "./ctx-workline";

const FIVE = ["ALPHA", "BETA", "GAMMA", "DELTA", "EPSILON"];

function textOf(result: { content: Array<{ type: string; text?: string }> }) {
	return result.content.map((part) => part.text ?? "").join("\n");
}

describe("ctx_workline", () => {
	const invalidated: string[][] = [];
	const tool = createCtxWorklineTool({
		db: undefined as never,
		invalidateSessions: (ids) => invalidated.push(ids),
		resolveProjectPath: resolveProjectIdentityForSession,
	});
	const run = (
		params: Record<string, unknown>,
		ctx = fakeContext("ses-workline", "/repo/project"),
	) =>
		tool.execute(
			"call",
			params as never,
			new AbortController().signal,
			undefined,
			ctx as never,
		);

	it("advertises every action, and name/categories/ids as required so argument-dropping hosts send them", () => {
		const props = tool.parameters.properties as Record<
			string,
			{ anyOf?: Array<{ const?: string }> }
		>;
		expect(props.action.anyOf?.map((option) => option.const)).toEqual([
			"apply",
			"join",
			"leave",
			"list",
			"claim",
			"release",
		]);
		expect(
			Value.Check(tool.parameters, {
				action: "list",
				name: "",
				categories: [],
				ids: [],
			}),
		).toBe(true);
		expect(Value.Check(tool.parameters, { action: "list" })).toBe(false);
	});

	it("prepareArguments rejects malformed ids, name and categories before the host can coerce them", () => {
		expect(() => tool.prepareArguments?.({ ids: [1.5] } as never)).toThrow(
			"positive memory IDs",
		);
		expect(() => tool.prepareArguments?.({ ids: ["1"] } as never)).toThrow(
			"positive memory IDs",
		);
		expect(() => tool.prepareArguments?.({ name: 7 } as never)).toThrow(
			"'name' must be a string",
		);
		expect(() =>
			tool.prepareArguments?.({ categories: ["a", 1] } as never),
		).toThrow("array of strings");
		expect(tool.prepareArguments?.({ ids: [1, 2] } as never)).toEqual({
			ids: [1, 2],
		});
	});

	it("apply requires a name and exactly five distinct categories", async () => {
		expect(
			textOf(
				await run({ action: "apply", name: "  ", categories: FIVE, ids: [] }),
			),
		).toContain("must not be empty");
		expect(invalidated).toEqual([]);
		expect(
			textOf(
				await run({
					action: "apply",
					name: "lane",
					categories: FIVE.slice(0, 4),
					ids: [],
				}),
			),
		).toContain("exactly 5");
		expect(
			textOf(
				await run({
					action: "apply",
					name: "lane",
					categories: ["A", "A", "B", "C", "D"],
					ids: [],
				}),
			),
		).toContain("repeated");
	});

	it("apply binds the calling session; list shows the lane as this session's", async () => {
		const file = join(
			tmpdir(),
			`ctx-workline-${process.pid}-${Date.now()}`,
			"worklines.json",
		);
		setWorklineStorePathForTests(file);
		try {
			expect(
				textOf(
					await run({
						action: "apply",
						name: "lane",
						categories: FIVE,
						ids: [],
					}),
				),
			).toContain("Created and bound workline 'lane'");
			const listed = textOf(
				await run({ action: "list", name: "", categories: [], ids: [] }),
			);
			expect(listed).toContain("Worklines in this project (1), project dir:");
			expect(listed).toContain(
				`- lane: ${FIVE.join(" / ")} (0 claimed)  <- this session`,
			);
			// Another session on the same directory is unbound until it joins.
			const other = textOf(
				await run(
					{ action: "list", name: "", categories: [], ids: [] },
					fakeContext("ses-other", "/repo/project"),
				),
			);
			expect(other).toContain("not bound to a workline");
			expect(
				textOf(
					await run(
						{ action: "join", name: "lane", ids: [], categories: [] },
						fakeContext("ses-other", "/repo/project"),
					),
				),
			).toContain("Bound this session to workline 'lane'");
			expect(
				textOf(
					await run({ action: "leave", name: "", categories: [], ids: [] }),
				),
			).toContain("Left workline 'lane'");
			expect(
				textOf(
					await run({ action: "leave", name: "", categories: [], ids: [] }),
				),
			).toContain("not bound to a workline");
		} finally {
			setWorklineStorePathForTests(null);
		}
	});

	it("claim needs a bound session and reports ids that are not in the store", async () => {
		const db = createTestDb();
		const file = join(
			tmpdir(),
			`ctx-workline-claim-${process.pid}-${Date.now()}`,
			"worklines.json",
		);
		setWorklineStorePathForTests(file);
		try {
			const ctx = fakeContext("ses-claim", "/repo/project");
			const bound = createCtxWorklineTool({
				db,
				invalidateSessions: () => {},
				resolveProjectPath: resolveProjectIdentityForSession,
			});
			const call = (params: Record<string, unknown>) =>
				bound.execute(
					"call",
					params as never,
					new AbortController().signal,
					undefined,
					ctx as never,
				);
			expect(
				textOf(
					await call({ action: "claim", ids: [1], name: "", categories: [] }),
				),
			).toContain("not bound");
			const memory = insertMemory(db, {
				projectPath: resolveProjectIdentity("/repo/project") ?? "/repo/project",
				category: "CONSTRAINTS",
				content: "A fact to claim.",
			});
			await call({ action: "apply", name: "lane", categories: FIVE, ids: [] });
			expect(
				textOf(
					await call({ action: "claim", ids: [], name: "", categories: [] }),
				),
			).toContain("Error: 'ids' must list");
			const claimed = textOf(
				await call({
					action: "claim",
					ids: [memory.id, 999_001],
					name: "",
					categories: [],
				}),
			);
			// A missing id refuses the whole call: no partial claim, no record for
			// an id that does not exist.
			expect(claimed).toContain(
				"999001 is not in the memory store; nothing was claimed",
			);
			expect(
				textOf(
					await call({
						action: "claim",
						ids: [memory.id],
						name: "",
						categories: [],
					}),
				),
			).toContain(`Assigned 1 memor`);
			expect(
				textOf(
					await call({
						action: "release",
						ids: [memory.id],
						name: "",
						categories: [],
					}),
				),
			).toContain("Released 1 of 1");
		} finally {
			setWorklineStorePathForTests(null);
			closeQuietly(db);
		}
	});

	it("an unknown action is an error, not a silent no-op", async () => {
		const result = await run({
			action: "teleport",
			name: "",
			categories: [],
			ids: [],
		});
		expect(result.isError).toBe(true);
		expect(textOf(result)).toContain("Unknown action 'teleport'");
	});
});

describe("ctx_workline — cache invalidation", () => {
	it("a successful apply/join/leave/claim/release drops the cached block of every bound session of the project; a refused call does not", async () => {
		const file = join(
			tmpdir(),
			`ctx-workline-invalidate-${process.pid}-${Date.now()}`,
			"worklines.json",
		);
		setWorklineStorePathForTests(file);
		try {
			const db = createTestDb();
			const invalidated: Array<{
				ids: string[];
				projectPath: string;
				reason: string;
			}> = [];
			const tool = createCtxWorklineTool({
				db,
				invalidateSessions: (ids, projectPath, reason) =>
					invalidated.push({ ids: [...ids], projectPath, reason }),
				resolveProjectPath: resolveProjectIdentityForSession,
			});
			const call = (params: Record<string, unknown>, sessionId: string) =>
				tool.execute(
					"call",
					params as never,
					new AbortController().signal,
					undefined,
					fakeContext(sessionId, "/repo/project") as never,
				);
			const ids = () => invalidated.map((entry) => entry.ids);
			const projectPaths = () => [
				...new Set(invalidated.map((entry) => entry.projectPath)),
			];

			await call(
				{ action: "apply", name: "one", categories: FIVE, ids: [] },
				"s1",
			);
			expect(ids()).toEqual([["s1"]]);
			await call(
				{ action: "apply", name: "one", categories: FIVE, ids: [] },
				"s2",
			);
			// Refused: duplicate name → nothing invalidated.
			expect(ids()).toEqual([["s1"]]);
			await call({ action: "join", name: "one", ids: [] }, "s2");
			expect(ids()).toEqual([["s1"], ["s1", "s2"]]);
			// Every invalidation names the project identity, so a host sharing the
			// DB can mark the project changed for its other processes.
			expect(projectPaths()).toEqual([resolveProjectIdentity("/repo/project")]);
			await call({ action: "leave", name: "", categories: [], ids: [] }, "s1");
			expect(ids()).toEqual([["s1"], ["s1", "s2"], ["s2"]]);
			const memory = insertMemory(db, {
				projectPath: resolveProjectIdentity("/repo/project") ?? "/repo/project",
				category: "CONSTRAINTS",
				content: "A fact.",
			});
			await call(
				{ action: "claim", ids: [memory.id], name: "", categories: [] },
				"s2",
			);
			expect(ids()).toEqual([["s1"], ["s1", "s2"], ["s2"], ["s2"]]);
			await call(
				{ action: "release", ids: [memory.id], name: "", categories: [] },
				"s2",
			);
			expect(ids()).toEqual([["s1"], ["s1", "s2"], ["s2"], ["s2"], ["s2"]]);
			// Refused: empty ids → nothing invalidated.
			await call(
				{ action: "release", ids: [], name: "", categories: [] },
				"s2",
			);
			expect(invalidated).toHaveLength(5);
			expect(
				invalidated.every((entry) => entry.reason === "workline changed"),
			).toBe(true);
			closeQuietly(db);
		} finally {
			setWorklineStorePathForTests(null);
		}
	});
});

/**
 * Adversarial argument cases on the tool surface: the exact refusal text for
 * every kind of bad name / category list, unknown-lane join, and leave on an
 * unbound session. Each case gets its own store file so the process-wide
 * pointer never leaks between them.
 */
describe("ctx_workline — validation refusals", () => {
	const FIVE = ["ALPHA", "BETA", "GAMMA", "DELTA", "EPSILON"];
	let caseIndex = 0;
	const fresh = () =>
		join(
			tmpdir(),
			`ctx-workline-validation-${process.pid}-${Date.now()}`,
			String(++caseIndex),
			"worklines.json",
		);
	const textOf = (r: { content: Array<{ type: string; text?: string }> }) =>
		r.content.map((p) => p.text ?? "").join("\n");
	const apply = (
		tool: ReturnType<typeof createCtxWorklineTool>,
		categories: unknown,
	) =>
		tool.execute(
			"call",
			{ action: "apply", name: "lane", categories, ids: [] } as never,
			new AbortController().signal,
			undefined,
			fakeContext("ses-validate", "/repo/project") as never,
		);

	it("apply refuses a lower-case category name and quotes it with the UPPER_SNAKE_CASE rule", async () => {
		setWorklineStorePathForTests(fresh());
		try {
			const tool = createCtxWorklineTool({
				db: undefined as never,
				invalidateSessions: () => {},
				resolveProjectPath: resolveProjectIdentityForSession,
			});
			const result = await apply(tool, [
				"frontend_routes",
				"UI_RULES",
				"PORTS",
				"TOOLING",
				"TESTS",
			]);
			expect(result.isError).toBe(true);
			expect(textOf(result)).toBe(
				"Error: category name 'frontend_routes' must be UPPER_SNAKE_CASE (letters, digits, underscores), like the default categories.",
			);
		} finally {
			setWorklineStorePathForTests(null);
		}
	});

	it("apply refuses a category name containing a space", async () => {
		setWorklineStorePathForTests(fresh());
		try {
			const tool = createCtxWorklineTool({
				db: undefined as never,
				invalidateSessions: () => {},
				resolveProjectPath: resolveProjectIdentityForSession,
			});
			const result = await apply(tool, [
				"FRONTEND ROUTES",
				"UI_RULES",
				"PORTS",
				"TOOLING",
				"TESTS",
			]);
			expect(result.isError).toBe(true);
			expect(textOf(result)).toBe(
				"Error: category name 'FRONTEND ROUTES' must be UPPER_SNAKE_CASE (letters, digits, underscores), like the default categories.",
			);
		} finally {
			setWorklineStorePathForTests(null);
		}
	});

	it("apply refuses a non-ASCII (Chinese) category name", async () => {
		setWorklineStorePathForTests(fresh());
		try {
			const tool = createCtxWorklineTool({
				db: undefined as never,
				invalidateSessions: () => {},
				resolveProjectPath: resolveProjectIdentityForSession,
			});
			const result = await apply(tool, [
				"前端路由",
				"UI_RULES",
				"PORTS",
				"TOOLING",
				"TESTS",
			]);
			expect(result.isError).toBe(true);
			expect(textOf(result)).toBe(
				"Error: category name '前端路由' must be UPPER_SNAKE_CASE (letters, digits, underscores), like the default categories.",
			);
		} finally {
			setWorklineStorePathForTests(null);
		}
	});

	it("apply refuses a category name longer than 48 characters and accepts exactly 48", async () => {
		const file = fresh();
		setWorklineStorePathForTests(file);
		try {
			const tool = createCtxWorklineTool({
				db: undefined as never,
				invalidateSessions: () => {},
				resolveProjectPath: resolveProjectIdentityForSession,
			});
			const tooLong = await apply(tool, [
				"A".repeat(49),
				"UI_RULES",
				"PORTS",
				"TOOLING",
				"TESTS",
			]);
			expect(tooLong.isError).toBe(true);
			expect(textOf(tooLong)).toBe(
				"Error: category names must be at most 48 characters.",
			);
			const justFits = await apply(tool, [
				"A".repeat(48),
				"UI_RULES",
				"PORTS",
				"TOOLING",
				"TESTS",
			]);
			expect(justFits.isError).toBeUndefined();
			expect(textOf(justFits)).toContain(
				`Its categories: ${"A".repeat(48)} / UI_RULES / PORTS / TOOLING / TESTS`,
			);
		} finally {
			setWorklineStorePathForTests(null);
		}
	});

	it("apply refuses a repeated category name", async () => {
		setWorklineStorePathForTests(fresh());
		try {
			const tool = createCtxWorklineTool({
				db: undefined as never,
				invalidateSessions: () => {},
				resolveProjectPath: resolveProjectIdentityForSession,
			});
			const result = await apply(tool, [
				"PORTS",
				"UI_RULES",
				"PORTS",
				"TOOLING",
				"TESTS",
			]);
			expect(result.isError).toBe(true);
			expect(textOf(result)).toBe("Error: category name 'PORTS' is repeated.");
		} finally {
			setWorklineStorePathForTests(null);
		}
	});

	it("apply refuses four and six category names with the exact count", async () => {
		setWorklineStorePathForTests(fresh());
		try {
			const tool = createCtxWorklineTool({
				db: undefined as never,
				invalidateSessions: () => {},
				resolveProjectPath: resolveProjectIdentityForSession,
			});
			const four = await apply(tool, FIVE.slice(0, 4));
			expect(four.isError).toBe(true);
			expect(textOf(four)).toBe(
				"Error: 'categories' must list exactly 5 names.",
			);
			const six = await apply(tool, [...FIVE, "SIX"]);
			expect(six.isError).toBe(true);
			expect(textOf(six)).toBe(
				"Error: 'categories' must list exactly 5 names.",
			);
		} finally {
			setWorklineStorePathForTests(null);
		}
	});

	it("apply refuses a name longer than 64 characters, whitespace-only, and non-string", async () => {
		setWorklineStorePathForTests(fresh());
		try {
			const tool = createCtxWorklineTool({
				db: undefined as never,
				invalidateSessions: () => {},
				resolveProjectPath: resolveProjectIdentityForSession,
			});
			const run = (name: unknown) =>
				tool.execute(
					"call",
					{ action: "apply", name, categories: FIVE, ids: [] } as never,
					new AbortController().signal,
					undefined,
					fakeContext("ses-validate", "/repo/project") as never,
				);
			const tooLong = await run("x".repeat(65));
			expect(tooLong.isError).toBe(true);
			expect(textOf(tooLong)).toBe(
				"Error: 'name' must be at most 64 characters.",
			);
			const blank = await run("   ");
			expect(blank.isError).toBe(true);
			expect(textOf(blank)).toBe("Error: 'name' must not be empty.");
			// Non-string names are stopped in prepareArguments, before execute runs.
			expect(() =>
				tool.prepareArguments?.({
					name: 7,
					categories: FIVE,
					ids: [],
				} as never),
			).toThrow("Error: 'name' must be a string.");
			expect(() =>
				tool.prepareArguments?.({
					name: null,
					categories: FIVE,
					ids: [],
				} as never),
			).toThrow("Error: 'name' must be a string.");
		} finally {
			setWorklineStorePathForTests(null);
		}
	});

	it("join of a lane that does not exist is refused, names the lane, and points at list; a later join marks the session in list", async () => {
		const file = fresh();
		setWorklineStorePathForTests(file);
		try {
			const tool = createCtxWorklineTool({
				db: undefined as never,
				invalidateSessions: () => {},
				resolveProjectPath: resolveProjectIdentityForSession,
			});
			const call = (sessionId: string, params: Record<string, unknown>) =>
				tool.execute(
					"call",
					params as never,
					new AbortController().signal,
					undefined,
					fakeContext(sessionId, "/repo/project") as never,
				);
			await call("s1", {
				action: "apply",
				name: "one",
				categories: FIVE,
				ids: [],
			});
			await call("s2", {
				action: "apply",
				name: "two",
				categories: FIVE,
				ids: [],
			});
			const missing = await call("s3", {
				action: "join",
				name: "three",
				categories: [],
				ids: [],
			});
			expect(missing.isError).toBe(true);
			expect(textOf(missing)).toBe(
				"Error: no workline named 'three' in this project. Use action=\"list\" to see the lanes.",
			);
			// Not bound by the refused join.
			expect(
				textOf(
					await call("s3", {
						action: "list",
						name: "",
						categories: [],
						ids: [],
					}),
				),
			).toContain(
				"This session is not bound to a workline and sees every memory.",
			);
			// The refusal names the lane that WAS asked for; list names the ones that exist.
			expect(
				textOf(
					await call("s3", {
						action: "list",
						name: "",
						categories: [],
						ids: [],
					}),
				),
			).toContain("- one: ALPHA / BETA / GAMMA / DELTA / EPSILON (0 claimed)");
			expect(
				textOf(
					await call("s3", {
						action: "list",
						name: "",
						categories: [],
						ids: [],
					}),
				),
			).toContain("- two: ALPHA / BETA / GAMMA / DELTA / EPSILON (0 claimed)");
			const joined = await call("s3", {
				action: "join",
				name: "two",
				categories: [],
				ids: [],
			});
			expect(textOf(joined)).toBe("Bound this session to workline 'two'.");
			const listed = textOf(
				await call("s3", { action: "list", name: "", categories: [], ids: [] }),
			);
			expect(listed).toContain(
				"- two: ALPHA / BETA / GAMMA / DELTA / EPSILON (0 claimed)  <- this session",
			);
			expect(listed).not.toContain(
				"- one: ALPHA / BETA / GAMMA / DELTA / EPSILON (0 claimed)  <- this session",
			);
			expect(listed).not.toContain("not bound to a workline");
		} finally {
			setWorklineStorePathForTests(null);
		}
	});

	it("leave on an unbound session is a clear message (not an Error), leaves the lanes intact, and a real leave removes only that binding", async () => {
		const file = fresh();
		setWorklineStorePathForTests(file);
		try {
			const tool = createCtxWorklineTool({
				db: undefined as never,
				invalidateSessions: () => {},
				resolveProjectPath: resolveProjectIdentityForSession,
			});
			const call = (sessionId: string, params: Record<string, unknown>) =>
				tool.execute(
					"call",
					params as never,
					new AbortController().signal,
					undefined,
					fakeContext(sessionId, "/repo/project") as never,
				);
			await call("s1", {
				action: "apply",
				name: "one",
				categories: FIVE,
				ids: [],
			});
			await call("s2", {
				action: "apply",
				name: "two",
				categories: FIVE,
				ids: [],
			});
			const unbound = await call("s3", {
				action: "leave",
				name: "",
				categories: [],
				ids: [],
			});
			// Not an isError: leaving when unbound is a no-op with an explanation.
			expect(unbound.isError).toBeUndefined();
			expect(textOf(unbound)).toBe("This session is not bound to a workline.");
			const left = await call("s1", {
				action: "leave",
				name: "",
				categories: [],
				ids: [],
			});
			expect(textOf(left)).toBe(
				"Left workline 'one'. This session sees every memory in the project again.",
			);
			const saved = JSON.parse(readFileSync(file, "utf8"));
			// The tool keys lanes by the project identity it resolves from cwd.
			const entry = Object.values(saved.projects).find(
				(e) => e.bindings && e.bindings.s2,
			);
			expect(entry.bindings).toEqual({ s2: "two" });
			expect(Object.keys(entry.worklines).sort()).toEqual(["one", "two"]);
			expect(entry.worklines.one.categories).toEqual(FIVE);
			// A second leave is back to the "not bound" message.
			expect(
				textOf(
					await call("s1", {
						action: "leave",
						name: "",
						categories: [],
						ids: [],
					}),
				),
			).toBe("This session is not bound to a workline.");
		} finally {
			setWorklineStorePathForTests(null);
		}
	});
});

describe("ctx_workline — claim refuses archived ids", () => {
	it("a claim naming an archived memory is refused as a whole and records nothing", async () => {
		const db = createTestDb();
		setWorklineStorePathForTests(
			join(
				tmpdir(),
				`ctx-workline-archived-${process.pid}-${Date.now()}`,
				"worklines.json",
			),
		);
		try {
			const ctx = fakeContext("ses-archived", "/repo/project");
			const bound = createCtxWorklineTool({
				db,
				invalidateSessions: () => {},
				resolveProjectPath: resolveProjectIdentityForSession,
			});
			const call = (params: Record<string, unknown>) =>
				bound.execute(
					"call",
					params as never,
					new AbortController().signal,
					undefined,
					ctx as never,
				);
			await call({ action: "apply", name: "lane", categories: FIVE, ids: [] });
			const projectPath =
				resolveProjectIdentity("/repo/project") ?? "/repo/project";
			const live = insertMemory(db, {
				projectPath,
				category: "CONSTRAINTS",
				content: "Live.",
			});
			const gone = insertMemory(db, {
				projectPath,
				category: "CONSTRAINTS",
				content: "Gone.",
			});
			db.prepare("UPDATE memories SET status = 'archived' WHERE id = ?").run(
				gone.id,
			);
			const refused = textOf(
				await call({
					action: "claim",
					ids: [live.id, gone.id],
					name: "",
					categories: [],
				}),
			);
			expect(refused).toContain(`${gone.id} is archived; nothing was claimed`);
			const listed = textOf(
				await call({ action: "list", name: "", categories: [], ids: [] }),
			);
			expect(listed).toContain("(0 claimed)");
		} finally {
			setWorklineStorePathForTests(null);
			closeQuietly(db);
		}
	});
});
