// For Node, bundle this test and the shared auto-search-worker entry as sibling
// files with the Pi package's Node/ESM splitting settings, then run node --test.
import assert from "node:assert/strict";
import { join } from "node:path";
import { test } from "node:test";
import { getMessageFtsCoverageScansOnThisThreadForTest } from "@magic-context/core/features/magic-context/message-fts-session-filter";
import { ensureMessagesIndexed } from "@magic-context/core/features/magic-context/message-index";
import { runMigrations } from "@magic-context/core/features/magic-context/migrations";
import {
	createUnifiedSearchDiagnostics,
	formatSearchResults,
	unifiedSearch,
} from "@magic-context/core/features/magic-context/search";
import { initializeDatabase } from "@magic-context/core/features/magic-context/storage-db";
import {
	insertTag,
	updateTagStatus,
} from "@magic-context/core/features/magic-context/storage-tags";
import { getMessageSearchWorkerFallbacks } from "@magic-context/core/hooks/magic-context/auto-search-worker-client";
import {
	_resetHarnessForTesting,
	setHarness,
} from "@magic-context/core/shared/harness";
import { Database } from "@magic-context/core/shared/sqlite";
import { createTestTempDir } from "@magic-context/core/shared/test-temp-dir";
import { createCtxSearchTool } from "./ctx-search";

const sessionId = "search-worker-session";
const projectId = "git:search-worker";
const query = "cache_timeout";
const limit = 5;

function seed(db: Database) {
	initializeDatabase(db);
	runMigrations(db);
	for (const [session, length] of [
		[sessionId, 120],
		["other-session", 2_000],
	] as const) {
		ensureMessagesIndexed(db, session, () =>
			Array.from({ length }, (_, n) => ({
				id: `${session}-${n}`,
				ordinal: n + 1,
				role: "assistant",
				parts: [
					{ type: "text", text: `step ${n}: ${n % 3 ? query : "queue"}` },
				],
			})),
		);
	}
	db.transaction(() => {
		for (let n = 0; n < 120; n += 2) {
			insertTag(db, sessionId, `${sessionId}-${n}`, "message", 50, n + 1);
			updateTagStatus(db, sessionId, n + 1, "dropped");
		}
	})();
}

async function inProcess(db: Database): Promise<string> {
	const diagnostics = createUnifiedSearchDiagnostics();
	const results = await unifiedSearch(db, sessionId, projectId, query, {
		limit,
		sources: ["message"],
		embeddingEnabled: false,
		memoryEnabled: false,
		maxMessageOrdinal: 0,
		includeDroppedTailMessages: true,
		explicitSearch: true,
		diagnostics,
	});
	assert.equal(results.length, limit);
	return formatSearchResults(query, results, sessionId, diagnostics);
}

function invoke(db: Database, cwd: string) {
	return createCtxSearchTool({
		db,
		embeddingEnabled: false,
		memoryEnabled: false,
		resolveProjectIdentity: () => projectId,
	}).execute(
		"search-call",
		{ query, limit, sources: ["message"] },
		undefined,
		undefined,
		{
			cwd,
			sessionManager: { getSessionId: () => sessionId },
		} as never,
	);
}

for (const harness of ["pi", "omp"] as const) {
	test(`${harness} explicit message search does no coverage scans on the serving thread`, async () => {
		const { dir, cleanup } = createTestTempDir("pi-search-worker-");
		const db = new Database(join(dir, "context.db"));
		setHarness(harness);
		try {
			seed(db);
			for (let n = 1; n <= 2; n++) {
				const beforeReference = getMessageFtsCoverageScansOnThisThreadForTest();
				const expected = await inProcess(db);
				assert.equal(
					getMessageFtsCoverageScansOnThisThreadForTest() - beforeReference,
					1,
				);
				insertTag(db, "other-session", `unrelated-${n}`, "message", 10, n);
				const beforeTool = getMessageFtsCoverageScansOnThisThreadForTest();
				const actual = await invoke(db, dir);
				assert.deepEqual(actual, {
					content: [{ type: "text", text: expected }],
					details: undefined,
				});
				assert.equal(
					getMessageFtsCoverageScansOnThisThreadForTest() - beforeTool,
					0,
				);
			}
		} finally {
			db.close();
			cleanup();
			_resetHarnessForTesting();
		}
	});
}

test("Pi explicit message search falls back to the same reply when the worker cannot open the store", async () => {
	const { dir, cleanup } = createTestTempDir("pi-search-fallback-");
	const db = new Database(":memory:");
	setHarness("pi");
	try {
		seed(db);
		const expected = await inProcess(db);
		const fallbacks = getMessageSearchWorkerFallbacks();
		const before = fallbacks.get("no-file") ?? 0;
		assert.deepEqual(await invoke(db, dir), {
			content: [{ type: "text", text: expected }],
			details: undefined,
		});
		assert.equal(fallbacks.get("no-file"), before + 1);
	} finally {
		db.close();
		cleanup();
		_resetHarnessForTesting();
	}
});
