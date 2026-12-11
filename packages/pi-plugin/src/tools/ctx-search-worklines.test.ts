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
