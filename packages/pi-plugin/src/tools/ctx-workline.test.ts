import { describe, expect, it } from "bun:test";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { resolveProjectIdentity } from "@magic-context/core/features/magic-context/memory/project-identity";
import { insertMemory } from "@magic-context/core/features/magic-context/memory/storage-memory";
import { setWorklineStorePathForTests } from "@magic-context/core/features/magic-context/session-worklines";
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
			expect(listed).toContain("Worklines in this project (1):");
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
			const bound = createCtxWorklineTool({ db, invalidateSessions: () => {} });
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
			expect(claimed).toContain(`Assigned 2 memories to workline 'lane'`);
			expect(claimed).toContain("999001 is not in the memory store");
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
			const invalidated: Array<{ ids: string[]; reason: string }> = [];
			const tool = createCtxWorklineTool({
				db,
				invalidateSessions: (ids, reason) =>
					invalidated.push({ ids: [...ids], reason }),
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
