import { describe, expect, it } from "bun:test";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { resolveProjectIdentity } from "@magic-context/core/features/magic-context/memory/project-identity";
import { insertMemory } from "@magic-context/core/features/magic-context/memory/storage-memory";
import {
	applyWorkline,
	boundSessionIds,
	claimMemories,
	setWorklineStorePathForTests,
} from "@magic-context/core/features/magic-context/session-worklines";
import { closeQuietly } from "@magic-context/core/shared/sqlite-helpers";
import {
	clearM0M1PiCache,
	injectM0M1Pi,
	renderM0Pi,
} from "./inject-compartments-pi";
import { forgetSubagentParent, rememberSubagentParent } from "./subagent-scope";
import { createTestDb, textOf, userMessage } from "./test-utils.test";

const FIVE = ["ALPHA", "BETA", "GAMMA", "DELTA", "EPSILON"];
const PROJECT = "/repo/worklines";

/**
 * Workline filtering on the m[0] wire: a session bound to one lane sees that
 * lane's memories and the shared ones, never another lane's, and receives the
 * addendum that names its lane. An unbound session sees the whole project.
 */
describe("renderM0Pi workline filtering", () => {
	const storeFile = join(
		tmpdir(),
		`m0-worklines-${process.pid}-${Date.now()}`,
		"worklines.json",
	);

	const setup = () => {
		setWorklineStorePathForTests(storeFile);
		const db = createTestDb();
		const identity = "dir:worklines";
		const shared = insertMemory(db, {
			projectPath: identity,
			category: "CONSTRAINTS",
			content: "shared fact for everyone",
			sourceSessionId: null,
		});
		const foreign = insertMemory(db, {
			projectPath: identity,
			category: "CONSTRAINTS",
			content: "fact owned by lane one",
			sourceSessionId: "ses-one",
		});
		const own = insertMemory(db, {
			projectPath: identity,
			category: "CONSTRAINTS",
			content: "fact owned by lane two",
			sourceSessionId: "ses-two",
		});
		const claimed = insertMemory(db, {
			projectPath: identity,
			category: "NAMING",
			content: "fact claimed into lane one",
			sourceSessionId: null,
		});
		applyWorkline({
			projectPath: identity,
			sessionId: "ses-one",
			name: "one",
			categories: FIVE,
		});
		applyWorkline({
			projectPath: identity,
			sessionId: "ses-two",
			name: "two",
			categories: FIVE,
		});
		claimMemories({
			projectPath: identity,
			sessionId: "ses-one",
			ids: [claimed.id],
		});
		const render = (sessionId: string) =>
			renderM0Pi(
				{ sessionId, projectIdentity: identity, projectDirectory: PROJECT },
				db,
				"",
			);
		return { db, render, ids: { shared, foreign, own, claimed } };
	};

	const teardown = (db: ReturnType<typeof createTestDb>) => {
		setWorklineStorePathForTests(null);
		closeQuietly(db);
	};

	it("a session bound to lane two sees shared and lane-two memories, not lane one's, and gets the addendum", () => {
		const { db, render, ids } = setup();
		try {
			const m0 = render("ses-two");
			expect(m0).toContain("shared fact for everyone");
			expect(m0).toContain("fact owned by lane two");
			expect(m0).not.toContain("fact owned by lane one");
			expect(m0).not.toContain("fact claimed into lane one");
			// The NAMING group emptied out, so its tags must not survive either.
			expect(m0).not.toContain("<NAMING>");
			expect(m0).toContain("<memory-workline>");
			expect(m0).toContain("workline 'two'");
			expect(m0).toContain(
				`2 memories belong to other worklines and are not shown`,
			);
			expect(m0).toContain(FIVE.join(", "));
			expect(m0).not.toContain(`#${ids.foreign.id}:`);
		} finally {
			teardown(db);
		}
	});

	it("a session bound to lane one sees its own and the claimed memory, not lane two's", () => {
		const { db, render } = setup();
		try {
			const m0 = render("ses-one");
			expect(m0).toContain("fact owned by lane one");
			expect(m0).toContain("fact claimed into lane one");
			expect(m0).toContain("shared fact for everyone");
			expect(m0).not.toContain("fact owned by lane two");
			expect(m0).toContain(
				"1 memory belongs to other worklines and is not shown",
			);
		} finally {
			teardown(db);
		}
	});

	it("an unbound session sees every memory and gets no addendum", () => {
		const { db, render } = setup();
		try {
			const m0 = render("ses-unbound");
			expect(m0).toContain("shared fact for everyone");
			expect(m0).toContain("fact owned by lane one");
			expect(m0).toContain("fact owned by lane two");
			expect(m0).toContain("fact claimed into lane one");
			expect(m0).not.toContain("<memory-workline>");
		} finally {
			teardown(db);
		}
	});

	it("a session started in a subdirectory shares the project identity and is bound through it", () => {
		const { db, render } = setup();
		try {
			const db2 = db;
			setWorklineStorePathForTests(storeFile);
			applyWorkline({
				projectPath: "dir:worklines",
				sessionId: "ses-sub",
				name: "three",
				categories: FIVE,
			});
			const m0 = renderM0Pi(
				{
					sessionId: "ses-sub",
					projectIdentity: "dir:worklines",
					projectDirectory: join(PROJECT, "packages", "app"),
				},
				db2,
				"",
			);
			expect(m0).toContain("<memory-workline>");
			expect(m0).toContain("workline 'three'");
			expect(m0).not.toContain("fact owned by lane one");
		} finally {
			teardown(db);
		}
	});

	it("a subagent renders its parent's lane, not the whole project board", () => {
		const { db, render } = setup();
		try {
			// ses-two's subagent: the child id has no binding of its own.
			rememberSubagentParent("ses-two-child", {
				sessionManager: {
					getEntries: () => [
						{
							type: "custom",
							customType: "pi-subagents:parent",
							data: { parentSessionId: "ses-two" },
						},
					],
				},
			});
			try {
				const child = render("ses-two-child");
				expect(child).toContain("<memory-workline>");
				expect(child).toContain("workline 'two'");
				expect(child).toContain("fact owned by lane two");
				expect(child).not.toContain("fact owned by lane one");
			} finally {
				forgetSubagentParent("ses-two-child");
			}
		} finally {
			teardown(db);
		}
	});
});

/**
 * The filter must hold on the CACHE path too. A session
 * caches m[0] on its first pass; a later `apply` must drop that cache, or every
 * following pass replays the unfiltered block.
 */
describe("workline filtering on the cached m[0] path", () => {
	it("after apply the next pass re-renders a filtered block with the addendum instead of replaying the cached one", () => {
		const storeFile = join(
			tmpdir(),
			`m0-worklines-cache-${process.pid}-${Date.now()}`,
			"worklines.json",
		);
		setWorklineStorePathForTests(storeFile);
		const db = createTestDb();
		try {
			const cwd = join(tmpdir(), "pi-worklines-cache-");
			const identity = resolveProjectIdentity(cwd);
			if (!identity) throw new Error("test directory has no project identity");
			const shared = insertMemory(db, {
				projectPath: identity,
				category: "CONSTRAINTS",
				content: "shared fact stays visible",
				sourceSessionId: null,
			});
			const foreign = insertMemory(db, {
				projectPath: identity,
				category: "CONSTRAINTS",
				content: "lane one private fact",
				sourceSessionId: "ses-lane-one",
			});
			const sessionId = "ses-cache-bound";
			const state = {
				sessionId,
				projectIdentity: identity,
				projectDirectory: cwd,
				injectionBudgetTokens: 10_000,
			};

			// Pass 1: unbound, caches the full block.
			const first = [userMessage("first", 1)];
			injectM0M1Pi(state, db, first as never);
			const m0First = textOf(first[0] as never);
			expect(m0First).toContain("shared fact stays visible");
			expect(m0First).toContain("lane one private fact");
			expect(m0First).not.toContain("<memory-workline>");

			// Bind this session to its own lane and drop the caches as the tool does.
			applyWorkline({
				projectPath: identity,
				sessionId: "ses-lane-one",
				name: "one",
				categories: FIVE,
			});
			applyWorkline({
				projectPath: identity,
				sessionId,
				name: "two",
				categories: FIVE,
			});
			for (const bound of boundSessionIds(identity))
				clearM0M1PiCache(db, bound, "workline changed");

			// Pass 2: a fresh render, filtered, with the addendum.
			const second = [userMessage("second", 2)];
			const result = injectM0M1Pi(state, db, second as never);
			const m0Second = textOf(second[0] as never);
			expect(result.m0Materialized).toBe(true);
			expect(m0Second).toContain("shared fact stays visible");
			expect(m0Second).toContain("workline 'two'");
			expect(m0Second).not.toContain("lane one private fact");
			expect(m0Second).not.toContain(`#${foreign.id}:`);
			expect(m0Second).toContain(`#${shared.id}:`);
			expect(m0Second).toContain(
				"1 memory belongs to other worklines and is not shown",
			);
		} finally {
			setWorklineStorePathForTests(null);
			closeQuietly(db);
		}
	});
});

/**
 * Empty-board edges for the addendum. When the workline filter leaves nothing
 * at all, <project-memory> is omitted entirely but the <memory-workline>
 * addendum must still be rendered (with the right hidden count) so the model
 * knows why the board is empty. With nothing hidden, the count line reads 0.
 */
describe("renderM0Pi workline addendum on an empty board", () => {
	const PROJECT_EMPTY = "/repo/worklines-empty";
	const storeFile = join(
		tmpdir(),
		`m0-worklines-empty-${process.pid}-${Date.now()}`,
		"worklines.json",
	);
	const identity = "dir:worklines-empty";

	const teardown = (db: ReturnType<typeof createTestDb>) => {
		setWorklineStorePathForTests(null);
		closeQuietly(db);
	};

	it("when every memory belongs to another lane, <project-memory> is absent but <memory-workline> still names the lane and the hidden count", () => {
		setWorklineStorePathForTests(storeFile);
		const db = createTestDb();
		try {
			insertMemory(db, {
				projectPath: identity,
				category: "CONSTRAINTS",
				content: "only fact, owned by lane one",
				sourceSessionId: "ses-one",
			});
			insertMemory(db, {
				projectPath: identity,
				category: "NAMING",
				content: "second fact, also lane one",
				sourceSessionId: "ses-one",
			});
			applyWorkline({
				projectPath: identity,
				sessionId: "ses-one",
				name: "one",
				categories: FIVE,
			});
			applyWorkline({
				projectPath: identity,
				sessionId: "ses-two",
				name: "two",
				categories: FIVE,
			});
			const m0 = renderM0Pi(
				{
					sessionId: "ses-two",
					projectIdentity: identity,
					projectDirectory: PROJECT_EMPTY,
				},
				db,
				"",
			);
			expect(m0).not.toContain("<project-memory>");
			expect(m0).not.toContain("</project-memory>");
			expect(m0).not.toContain("only fact, owned by lane one");
			expect(m0).not.toContain("second fact, also lane one");
			expect(m0).not.toContain("<CONSTRAINTS>");
			expect(m0).not.toContain("<NAMING>");
			expect(m0).toContain("<memory-workline>");
			expect(m0).toContain("workline 'two'");
			expect(m0).toContain(
				"2 memories belong to other worklines and are not shown",
			);
			expect(m0).toContain(FIVE.join(", "));
			// The addendum is the last section.
			expect(m0.trim().endsWith("</memory-workline>")).toBe(true);
		} finally {
			teardown(db);
		}
	});

	it("when the project has no memories at all, a bound session still gets the addendum with a hidden count of 0 and no <project-memory>", () => {
		setWorklineStorePathForTests(storeFile);
		const db = createTestDb();
		try {
			applyWorkline({
				projectPath: identity,
				sessionId: "ses-one",
				name: "one",
				categories: FIVE,
			});
			const m0 = renderM0Pi(
				{
					sessionId: "ses-one",
					projectIdentity: identity,
					projectDirectory: PROJECT_EMPTY,
				},
				db,
				"",
			);
			expect(m0).not.toContain("<project-memory>");
			expect(m0).toContain("<memory-workline>");
			expect(m0).toContain("workline 'one'");
			expect(m0).toContain(
				"0 memories belong to other worklines and are not shown",
			);
		} finally {
			teardown(db);
		}
	});

	it("when nothing is hidden the addendum reports 0 hidden memories (no plural mismatch) and <project-memory> is present", () => {
		setWorklineStorePathForTests(storeFile);
		const db = createTestDb();
		try {
			insertMemory(db, {
				projectPath: identity,
				category: "CONSTRAINTS",
				content: "a shared fact with nothing hidden",
				sourceSessionId: null,
			});
			insertMemory(db, {
				projectPath: identity,
				category: "CONSTRAINTS",
				content: "lane two's own fact with nothing hidden",
				sourceSessionId: "ses-two",
			});
			applyWorkline({
				projectPath: identity,
				sessionId: "ses-one",
				name: "one",
				categories: FIVE,
			});
			applyWorkline({
				projectPath: identity,
				sessionId: "ses-two",
				name: "two",
				categories: FIVE,
			});
			const m0 = renderM0Pi(
				{
					sessionId: "ses-two",
					projectIdentity: identity,
					projectDirectory: PROJECT_EMPTY,
				},
				db,
				"",
			);
			expect(m0).toContain("<project-memory>");
			expect(m0).toContain("a shared fact with nothing hidden");
			expect(m0).toContain("lane two's own fact with nothing hidden");
			expect(m0).toContain(
				"0 memories belong to other worklines and are not shown",
			);
			expect(m0).not.toContain("1 memory belongs");
		} finally {
			teardown(db);
		}
	});

	it("when exactly one memory is hidden and one is shown, <project-memory> is present and the addendum uses the singular", () => {
		setWorklineStorePathForTests(storeFile);
		const db = createTestDb();
		try {
			insertMemory(db, {
				projectPath: identity,
				category: "CONSTRAINTS",
				content: "shared fact beside one hidden",
				sourceSessionId: null,
			});
			insertMemory(db, {
				projectPath: identity,
				category: "CONSTRAINTS",
				content: "the one hidden fact",
				sourceSessionId: "ses-one",
			});
			applyWorkline({
				projectPath: identity,
				sessionId: "ses-one",
				name: "one",
				categories: FIVE,
			});
			applyWorkline({
				projectPath: identity,
				sessionId: "ses-two",
				name: "two",
				categories: FIVE,
			});
			const m0 = renderM0Pi(
				{
					sessionId: "ses-two",
					projectIdentity: identity,
					projectDirectory: PROJECT_EMPTY,
				},
				db,
				"",
			);
			expect(m0).toContain("<project-memory>");
			expect(m0).toContain("shared fact beside one hidden");
			expect(m0).not.toContain("the one hidden fact");
			expect(m0).toContain(
				"1 memory belongs to other worklines and is not shown",
			);
		} finally {
			teardown(db);
		}
	});
});
