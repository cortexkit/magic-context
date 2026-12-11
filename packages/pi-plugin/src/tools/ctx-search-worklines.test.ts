import { describe, expect, it } from "bun:test";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { insertMemory } from "@magic-context/core/features/magic-context/memory";
import {
	applyWorkline,
	setWorklineStorePathForTests,
} from "@magic-context/core/features/magic-context/session-worklines";
import { closeQuietly } from "@magic-context/core/shared/sqlite-helpers";
import { createTestDb, fakeContext } from "../test-utils.test";
import { createCtxSearchTool } from "./ctx-search";

const FIVE = ["ALPHA", "BETA", "GAMMA", "DELTA", "EPSILON"];
const IDENTITY = "git:workline-search";

/**
 * ctx_search is a second read path into the memory store. A workline-bound
 * session must not pull another lane's memory through it,
 * and the withheld ids are named in the output instead of silently dropped.
 */
describe("ctx_search — workline filtering", () => {
	const storeFile = join(
		tmpdir(),
		`ctx-search-worklines-${process.pid}-${Date.now()}`,
		"worklines.json",
	);

	const seed = (db: ReturnType<typeof createTestDb>) => {
		const shared = insertMemory(db, {
			projectPath: IDENTITY,
			category: "CONSTRAINTS",
			content: "quokka deployment uses blue-green rollover",
			sourceSessionId: null,
		});
		const foreign = insertMemory(db, {
			projectPath: IDENTITY,
			category: "CONSTRAINTS",
			content: "quokka secrets rotate every midnight",
			sourceSessionId: "ses-lane-one",
		});
		return { shared, foreign };
	};

	const deps = (db: ReturnType<typeof createTestDb>) => ({
		db,
		resolveProjectIdentity: () => IDENTITY,
		embeddingEnabled: false,
		memoryEnabled: true,
	});

	const search = (
		db: ReturnType<typeof createTestDb>,
		sessionId: string,
		params: Record<string, unknown>,
	) =>
		createCtxSearchTool(deps(db)).execute(
			"call",
			params as never,
			new AbortController().signal,
			undefined,
			fakeContext(sessionId, process.cwd()) as never,
		);

	it("a bound session searching by text does not get another lane's memory, and is told it was withheld", async () => {
		setWorklineStorePathForTests(storeFile);
		const db = createTestDb();
		try {
			const { shared, foreign } = seed(db);
			applyWorkline({
				directory: process.cwd(),
				sessionId: "ses-lane-one",
				name: "one",
				categories: FIVE,
			});
			applyWorkline({
				directory: process.cwd(),
				sessionId: "ses-bound",
				name: "two",
				categories: FIVE,
			});

			const text =
				(await search(db, "ses-bound", { query: "quokka", limit: 10 }))
					.content[0]?.text ?? "";
			expect(text).toContain("quokka deployment uses blue-green rollover");
			expect(text).not.toContain("quokka secrets rotate every midnight");
			expect(text).toContain("belongs to another workline");
			expect(text).toContain(`ids ${foreign.id}`);

			// The id-shaped lane is filtered too.
			const byId =
				(
					await search(db, "ses-bound", {
						query: String(foreign.id),
						limit: 10,
					})
				).content[0]?.text ?? "";
			expect(byId).not.toContain("quokka secrets rotate every midnight");
			expect(byId).toContain(`ids ${foreign.id}`);
			const ownById =
				(await search(db, "ses-bound", { query: String(shared.id), limit: 10 }))
					.content[0]?.text ?? "";
			expect(ownById).toContain("quokka deployment uses blue-green rollover");

			// An unbound session still sees everything.
			const unbound =
				(await search(db, "ses-unbound", { query: "quokka", limit: 10 }))
					.content[0]?.text ?? "";
			expect(unbound).toContain("quokka secrets rotate every midnight");
			expect(unbound).not.toContain("another workline");
		} finally {
			setWorklineStorePathForTests(null);
			closeQuietly(db);
		}
	});
});

/**
 * The id-shaped short-circuit: a bound session asking for a foreign memory by
 * id gets the withheld diagnostic, not the content; a shared id is returned
 * normally; an id that does not exist falls through to the ordinary "no
 * results" path and is never reported as withheld.
 */
describe("ctx_search — workline filtering on the id-shaped lane", () => {
	const FIVE_2 = ["ALPHA", "BETA", "GAMMA", "DELTA", "EPSILON"];
	const IDENTITY_2 = "git:workline-search-by-id";

	const setup = () => {
		const storeFile = join(
			tmpdir(),
			`ctx-search-worklines-by-id-${process.pid}-${Date.now()}`,
			"worklines.json",
		);
		setWorklineStorePathForTests(storeFile);
		const db = createTestDb();
		const shared = insertMemory(db, {
			projectPath: IDENTITY_2,
			category: "CONSTRAINTS",
			content: "shared fact reachable by id",
			sourceSessionId: null,
		});
		const foreign = insertMemory(db, {
			projectPath: IDENTITY_2,
			category: "CONSTRAINTS",
			content: "foreign fact hidden by id",
			sourceSessionId: "ses-lane-one",
		});
		applyWorkline({
			directory: process.cwd(),
			sessionId: "ses-lane-one",
			name: "one",
			categories: FIVE_2,
		});
		applyWorkline({
			directory: process.cwd(),
			sessionId: "ses-bound-two",
			name: "two",
			categories: FIVE_2,
		});
		const tool = createCtxSearchTool({
			db,
			resolveProjectIdentity: () => IDENTITY_2,
			embeddingEnabled: false,
			memoryEnabled: true,
		});
		const search = (sessionId: string, query: string) =>
			tool
				.execute(
					"call",
					{ query, limit: 10 } as never,
					new AbortController().signal,
					undefined,
					fakeContext(sessionId, process.cwd()) as never,
				)
				.then((r) => r.content[0]?.text ?? "");
		return { db, search, shared, foreign };
	};

	it("searching a foreign lane's memory by id returns the withheld diagnostic without the content", async () => {
		const { db, search, foreign } = setup();
		try {
			const text = await search("ses-bound-two", String(foreign.id));
			expect(text).not.toContain("foreign fact hidden by id");
			expect(text).toContain("No hidden results found");
			expect(text).toContain(
				`1 match belongs to another workline and is withheld from this session (ids ${foreign.id}).`,
			);
			// No result table row at all for the withheld id.
			expect(text).not.toMatch(/^\s*\d+\.\s/m);
		} finally {
			setWorklineStorePathForTests(null);
			closeQuietly(db);
		}
	});

	it("searching a shared memory by id returns its content and no withheld line", async () => {
		const { db, search, shared } = setup();
		try {
			const text = await search("ses-bound-two", String(shared.id));
			expect(text).toContain("shared fact reachable by id");
			expect(text).not.toContain("another workline");
			expect(text).not.toContain("No hidden results");
		} finally {
			setWorklineStorePathForTests(null);
			closeQuietly(db);
		}
	});

	it("searching an id that does not exist gives the ordinary no-results text, not a withheld diagnostic", async () => {
		const { db, search } = setup();
		try {
			const text = await search("ses-bound-two", "999999");
			expect(text).toBe(
				'No results found for "999999" across notes, memories, primers, git commits, or message history.',
			);
			expect(text).not.toContain("withheld");
			expect(text).not.toContain("another workline");
		} finally {
			setWorklineStorePathForTests(null);
			closeQuietly(db);
		}
	});

	it("a mixed id query returns the shared id and withholds the foreign one in a single line", async () => {
		const { db, search, shared, foreign } = setup();
		try {
			const text = await search("ses-bound-two", `${shared.id},${foreign.id}`);
			expect(text).toContain("shared fact reachable by id");
			expect(text).not.toContain("foreign fact hidden by id");
			expect(text).toContain(
				`1 match belongs to another workline and is withheld from this session (ids ${foreign.id}).`,
			);
		} finally {
			setWorklineStorePathForTests(null);
			closeQuietly(db);
		}
	});

	it("an unbound session searching the foreign id by id gets the content, no diagnostic", async () => {
		const { db, search, foreign } = setup();
		try {
			const text = await search("ses-unbound", String(foreign.id));
			expect(text).toContain("foreign fact hidden by id");
			expect(text).not.toContain("withheld");
		} finally {
			setWorklineStorePathForTests(null);
			closeQuietly(db);
		}
	});
});
