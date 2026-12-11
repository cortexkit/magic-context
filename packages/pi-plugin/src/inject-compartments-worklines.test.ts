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
			directory: PROJECT,
			sessionId: "ses-one",
			name: "one",
			categories: FIVE,
		});
		applyWorkline({
			directory: PROJECT,
			sessionId: "ses-two",
			name: "two",
			categories: FIVE,
		});
		claimMemories({
			directory: PROJECT,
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

	it("a session in a subdirectory is bound through its project directory", () => {
		const { db, render } = setup();
		try {
			const db2 = db;
			setWorklineStorePathForTests(storeFile);
			applyWorkline({
				directory: join(PROJECT, "packages", "app"),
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
				directory: cwd,
				sessionId: "ses-lane-one",
				name: "one",
				categories: FIVE,
			});
			applyWorkline({
				directory: cwd,
				sessionId,
				name: "two",
				categories: FIVE,
			});
			for (const bound of boundSessionIds(cwd))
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
