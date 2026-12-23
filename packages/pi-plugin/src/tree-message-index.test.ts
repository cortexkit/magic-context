import { afterEach, beforeEach, expect, it, jest } from "bun:test";
import {
	getDirtyIndexFloor,
	indexMessagesAfterOrdinal,
	indexSingleMessage,
} from "@magic-context/core/features/magic-context/message-index";
import {
	__resetMessageIndexAsyncForTests,
	getMessageIndexQueueHeapStats,
	isSessionReconciled,
	scheduleIncrementalIndex,
	scheduleReconciliation,
} from "@magic-context/core/features/magic-context/message-index-async";
import {
	searchMessageHistory,
	unifiedSearch,
} from "@magic-context/core/features/magic-context/search";
import {
	BOOT_QUIET_MS,
	setBootQuietPeriodForTests,
} from "@magic-context/core/plugin/boot-quiet";
import { hostTurn } from "../../plugin/src/features/magic-context/memory/embedding-worker-observer.fixture";
import {
	clearContextHandlerSession,
	registerPiContextHandler,
} from "./context-handler";
import { convertEntriesToRawMessages } from "./read-session-pi";
import {
	createFakePi,
	createTestDb,
	fakeContext,
	userMessage,
} from "./test-utils.test";

const sessionId = "ses-tree-index";
beforeEach(() => {
	jest.useFakeTimers({ doNotFake: ["setImmediate", "performance"] });
});
afterEach(() => {
	jest.useRealTimers();
	setBootQuietPeriodForTests(null);
	clearContextHandlerSession(sessionId);
	__resetMessageIndexAsyncForTests();
});

async function dispatchIndexTimers(ms: number) {
	jest.advanceTimersByTime(ms);
	// The session branch these tests build fits in one index page, so one timer
	// fire indexes all of it: the callback queues setImmediate work, and that
	// work does its synchronous SQLite write before the next host turn.
	await hostTurn();
}

function fixture() {
	setBootQuietPeriodForTests(null);
	const db = createTestDb();
	const fake = createFakePi();
	registerPiContextHandler(fake.pi as never, { db });
	const ctx = fakeContext(
		sessionId,
		process.cwd(),
		["keep", "abandoned"],
		[
			userMessage("survivorquartz legitimate archive"),
			userMessage("abandonedzephyr old branch", 2),
		],
	);
	const old = convertEntriesToRawMessages(ctx.sessionManager.getBranch());
	indexMessagesAfterOrdinal(db, sessionId, old, 0, old.length);
	const navigate = async (sameLeaf = false) => {
		const next = fakeContext(
			sessionId,
			process.cwd(),
			["keep", "replacement"],
			[
				userMessage("survivorquartz legitimate archive"),
				userMessage("replacement active branch", 3),
			],
		);
		await fake.handlers.get("session_tree")?.(
			{
				type: "session_tree",
				oldLeafId: "abandoned",
				newLeafId: sameLeaf ? "abandoned" : "replacement",
			} as never,
			next as never,
		);
		return convertEntriesToRawMessages(next.sessionManager.getBranch());
	};
	const search = (query: string) =>
		unifiedSearch(db, sessionId, process.cwd(), query, {
			sources: ["message"],
			maxMessageOrdinal: 10,
			embeddingEnabled: false,
			measurementDisabled: true,
		});
	return { db, old, navigate, search };
}

it("tree branch change clears abandoned rows and rebuilds the active path", async () => {
	const { db, old, navigate, search } = fixture();
	try {
		expect(await search("abandonedzephyr")).toHaveLength(1);
		// Old callbacks and a settled incremental snapshot must not repopulate the removed branch.
		scheduleReconciliation(db, sessionId, () => old);
		const abandonedMessage = old[1];
		if (!abandonedMessage) throw new Error("Missing abandoned fixture message");
		scheduleIncrementalIndex(
			db,
			sessionId,
			abandonedMessage.id,
			abandonedMessage,
		);
		await navigate();
		// Cross both the indexed rebuild and the stale increment's debounce.
		await dispatchIndexTimers(100);
		expect(isSessionReconciled(sessionId)).toBe(true);
		expect(await search("abandonedzephyr")).toEqual([]);
		expect(await search("survivorquartz")).toHaveLength(1);
		expect(await search("replacement")).toHaveLength(1);
		expect(
			db
				.prepare(
					"SELECT message_id FROM message_history_fts WHERE session_id = ? ORDER BY CAST(message_ordinal AS INTEGER)",
				)
				.all(sessionId),
		).toEqual([{ message_id: "keep" }, { message_id: "replacement" }]);
	} finally {
		db.close();
	}
});

it("tree branch change to equal length writes only the new branch", async () => {
	const { db, navigate, search } = fixture();
	try {
		// A rewritten row gets the current time, so this value survives only untouched.
		db.prepare(
			"UPDATE message_history_source SET updated_at = 7 WHERE session_id = ?",
		).run(sessionId);
		await navigate();
		await dispatchIndexTimers(100);
		expect(isSessionReconciled(sessionId)).toBe(true);
		expect(
			db
				.prepare(
					`SELECT message_id AS id, message_ordinal AS ordinal, updated_at = 7 AS untouched
					 FROM message_history_source WHERE session_id = ? ORDER BY message_ordinal`,
				)
				.all(sessionId),
		).toEqual([
			{ id: "keep", ordinal: 1, untouched: 1 },
			{ id: "replacement", ordinal: 2, untouched: 0 },
		]);
		expect(await search("abandonedzephyr")).toEqual([]);
	} finally {
		db.close();
	}
});

it("message search hides abandoned rows while a tree rebuild waits for boot quiet", async () => {
	const { db, navigate, search } = fixture();
	try {
		expect(await search("abandonedzephyr")).toHaveLength(1);
		setBootQuietPeriodForTests(Date.now() - BOOT_QUIET_MS + 250);
		await navigate();
		expect(getMessageIndexQueueHeapStats().queueLength).toBeGreaterThan(0);
		// The abandoned ordinal is below the search cutoff and still in FTS,
		// so only the rebuild gate can prevent this result from leaking.
		expect(
			db
				.prepare(
					"SELECT COUNT(*) AS n FROM message_history_fts WHERE session_id = ?",
				)
				.get(sessionId),
		).toEqual({ n: 2 });
		expect(await search("abandonedzephyr")).toEqual([]);
		await dispatchIndexTimers(250);
		expect(isSessionReconciled(sessionId)).toBe(true);
		expect(await search("survivorquartz")).toHaveLength(1);
	} finally {
		db.close();
	}
});

it("switching away preserves the pending authoritative clear for the return pass", async () => {
	const { db, navigate, search } = fixture();
	try {
		setBootQuietPeriodForTests(Date.now() - BOOT_QUIET_MS + 250);
		const active = await navigate();
		clearContextHandlerSession(sessionId);
		scheduleReconciliation(db, sessionId, () => active);
		const beforeClear = await search("abandonedzephyr");
		await dispatchIndexTimers(250);
		expect(beforeClear).toEqual([]);
		expect(await search("abandonedzephyr")).toEqual([]);
		expect(await search("replacement")).toHaveLength(1);
	} finally {
		db.close();
	}
});

it("same-leaf tree events leave the message index searchable", async () => {
	const { db, navigate, search } = fixture();
	try {
		await navigate(true);
		expect(await search("abandonedzephyr")).toHaveLength(1);
	} finally {
		db.close();
	}
});

it("a search begun on the old branch cannot return its delayed worker result", async () => {
	const { db, navigate } = fixture();
	try {
		const started = Promise.withResolvers<void>();
		const release = Promise.withResolvers<void>();
		const pending = unifiedSearch(
			db,
			sessionId,
			process.cwd(),
			"abandonedzephyr",
			{
				sources: ["message"],
				maxMessageOrdinal: 10,
				embeddingEnabled: false,
				measurementDisabled: true,
				searchMessageHistory: async (request) => {
					const outcome = searchMessageHistory(db, request);
					expect(outcome.results).toHaveLength(1);
					started.resolve();
					await release.promise;
					return outcome;
				},
			},
		);
		await started.promise;
		await navigate();
		await dispatchIndexTimers(0);
		expect(isSessionReconciled(sessionId)).toBe(true);
		release.resolve();
		expect(await pending).toEqual([]);
	} finally {
		db.close();
	}
});

it.each([
	["another text", "replacement words"],
	["no text", ""],
])("a repair removes the old text of every edited Pi entry: %s", async (_, text) => {
	const { db } = fixture();
	try {
		const id = "ses-pi-edits";
		// The first three ordinals belong to entries the branch no longer reaches.
		const unreachable = 3;
		const read = (edited: number[]) => {
			const numbers = Array.from({ length: 150 }, (_, i) => i + 1);
			const entries = fakeContext(
				id,
				process.cwd(),
				numbers.map((n) => `entry-${n}`),
				numbers.map((n) =>
					userMessage(edited.includes(n) ? text : `secretword${n} words`, n),
				),
			).sessionManager.getBranch();
			return {
				whole: convertEntriesToRawMessages(entries),
				cut: convertEntriesToRawMessages(
					entries.slice(unreachable),
					unreachable,
				),
			};
		};
		const before = read([]).whole;
		indexMessagesAfterOrdinal(db, id, before, 0);
		const { whole, cut } = read([5, 140]);
		const exec = db.exec.bind(db);
		for (const ordinal of [140, 5]) {
			db.exec = ((sql: string) => {
				if (sql === "BEGIN IMMEDIATE") throw new Error("database is locked");
				return exec(sql);
			}) as typeof db.exec;
			const edited = whole[ordinal - 1];
			if (!edited) throw new Error("Missing edited fixture message");
			expect(() => indexSingleMessage(db, id, edited)).toThrow("locked");
			db.exec = exec;
		}
		expect(getDirtyIndexFloor(db, id)).toBe(5);

		scheduleReconciliation(db, id, () => cut);
		for (let page = 0; page < 3; page++) await dispatchIndexTimers(0);
		expect(isSessionReconciled(id)).toBe(true);
		const texts = new Map(
			(
				db
					.prepare(
						"SELECT message_id AS id, content FROM message_history_fts WHERE session_id = ?",
					)
					.all(id) as Array<{ id: string; content: string }>
			).map((row) => [row.id, row.content]),
		);
		expect(texts.get("entry-5")).toBe(text || undefined);
		expect(texts.get("entry-140")).toBe(text || undefined);
		expect(texts.size).toBe(text ? 150 : 148);

		// A repair that starts below them passes the unreachable slots. They carry no
		// text to compare with, so the rows of those messages stay searchable.
		db.prepare(
			"UPDATE message_history_index SET last_indexed_ordinal = 0 WHERE session_id = ?",
		).run(id);
		indexMessagesAfterOrdinal(db, id, cut, 0, 150);
		expect(
			db
				.prepare(
					"SELECT COUNT(*) AS n FROM message_history_fts WHERE session_id = ? AND message_history_fts MATCH 'secretword1 OR secretword2 OR secretword3'",
				)
				.get(id),
		).toEqual({ n: 3 });
	} finally {
		clearContextHandlerSession("ses-pi-edits");
		db.close();
	}
});
