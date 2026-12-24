import { afterEach, beforeEach, expect, it, jest, spyOn } from "bun:test";
import { indexMessagesAfterOrdinal } from "@magic-context/core/features/magic-context/message-index";
import {
	__resetMessageIndexAsyncForTests,
	isMessageIndexSearchable,
	scheduleClearAndReindex,
} from "@magic-context/core/features/magic-context/message-index-async";
import { searchMessageHistory } from "@magic-context/core/features/magic-context/search";
import {
	BOOT_QUIET_MS,
	setBootQuietPeriodForTests,
} from "@magic-context/core/plugin/boot-quiet";
import type { Database } from "@magic-context/core/shared/sqlite";
import { clearContextHandlerSession } from "./context-handler";
import { createPiIndexSource } from "./message-index-source-pi";
import { convertEntriesToRawMessages } from "./read-session-pi";
import { assistantMessage, createTestDb, userMessage } from "./test-utils.test";

const sessionId = "ses-pi-second-check";

beforeEach(() => {
	jest.useFakeTimers({ doNotFake: ["setImmediate", "performance"] });
});
afterEach(() => {
	jest.useRealTimers();
	setBootQuietPeriodForTests(null);
	clearContextHandlerSession(sessionId);
	__resetMessageIndexAsyncForTests();
});

async function advance(ms: number): Promise<void> {
	jest.advanceTimersByTime(ms);
	for (let turn = 0; turn < 20; turn++)
		await new Promise<void>((resolve) => setImmediate(resolve));
}

const entry = (id: string, message: unknown) => ({
	type: "message",
	id,
	message,
});
const kept = [
	entry("e-1", userMessage("keptquestion", 1)),
	entry("e-2", assistantMessage("keptanswer", 2)),
];
const left = [
	entry("old-3", userMessage("leftquestion", 3)),
	entry("old-4", assistantMessage("leftanswer", 4)),
];
/** `/tree` went back to the first answer, and the chat goes on from there. */
const present = [...kept, entry("new-3", userMessage("nextquestion", 5))];

const found = (db: Database, query: string) =>
	searchMessageHistory(db, {
		sessionId,
		query,
		probes: [],
		limit: 10,
		collectDiagnostics: false,
		dateRange: null,
	}).results.map((hit) => hit.messageId);

function indexOldBranch(db: Database): void {
	indexMessagesAfterOrdinal(
		db,
		sessionId,
		convertEntriesToRawMessages([...kept, ...left]),
		0,
	);
}

it("a branch change hides no common message when the session was switched before it was recorded", async () => {
	const db = createTestDb();
	try {
		indexOldBranch(db);
		// Pi has just started, so a record that fails is tried again after two minutes.
		setBootQuietPeriodForTests(Date.now());
		let branch: readonly unknown[] | undefined = present;
		const transaction = spyOn(db, "transaction").mockImplementation((() => {
			throw new Error("database is locked");
		}) as never);
		scheduleClearAndReindex(
			db,
			sessionId,
			createPiIndexSource(db, sessionId, () => branch),
		);
		await advance(0);
		expect(transaction).toHaveBeenCalled();
		transaction.mockRestore();
		expect(isMessageIndexSearchable(sessionId)).toBe(false);

		// The user opens another session, so this one's branch cannot be read any more.
		branch = undefined;
		await advance(BOOT_QUIET_MS);
		expect(isMessageIndexSearchable(sessionId)).toBe(true);
		expect(found(db, "keptquestion")).toEqual(["e-1"]);
	} finally {
		db.close();
	}
});

it("a branch change to a point in front of the last summary keeps the common messages findable", async () => {
	const db = createTestDb();
	try {
		indexOldBranch(db);
		// The newest summary ends at a message that only the old branch has, so stored
		// positions cannot be placed on the new branch until that summary is repaired.
		db.prepare(
			`INSERT INTO compartments
			 (session_id, sequence, start_message, end_message, start_message_id, end_message_id, title, content, created_at)
			 VALUES (?, 0, 1, 3, 'e-1', 'old-3', 'summary', 'text', 1)`,
		).run(sessionId);
		setBootQuietPeriodForTests(null);
		scheduleClearAndReindex(
			db,
			sessionId,
			createPiIndexSource(db, sessionId, () => present),
		);
		await advance(0);
		expect(isMessageIndexSearchable(sessionId)).toBe(true);
		expect(found(db, "leftanswer")).toEqual([]);
		expect(found(db, "keptquestion")).toEqual(["e-1"]);
	} finally {
		db.close();
	}
});
