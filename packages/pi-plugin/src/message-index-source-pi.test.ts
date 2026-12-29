import { afterEach, beforeEach, expect, it, jest } from "bun:test";
import { indexMessagesAfterOrdinal } from "@magic-context/core/features/magic-context/message-index";
import {
	__resetMessageIndexAsyncForTests,
	isSessionReconciled,
	scheduleReconciliation,
} from "@magic-context/core/features/magic-context/message-index-async";
import {
	markMessagesUndone,
	removeUndoneRows,
} from "@magic-context/core/features/magic-context/message-index-undo";
import {
	BOOT_QUIET_MS,
	setBootQuietPeriodForTests,
} from "@magic-context/core/plugin/boot-quiet";
import type { Database } from "@magic-context/core/shared/sqlite";
import {
	clearContextHandlerSession,
	registerPiContextHandler,
} from "./context-handler";
import { createPiIndexSource } from "./message-index-source-pi";
import {
	convertEntriesToRawMessages,
	readPiMessagesBefore,
} from "./read-session-pi";
import {
	assistantMessage,
	createFakePi,
	createTestDb,
	fakeContext,
	userMessage,
} from "./test-utils.test";

const sessionId = "ses-pi-index-source";

beforeEach(() => {
	jest.useFakeTimers({ doNotFake: ["setImmediate", "performance"] });
	setBootQuietPeriodForTests(null);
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

const branchOf = (...ids: string[]) =>
	ids.map((id, index) => ({
		type: "message",
		id,
		message:
			index % 2 === 0
				? userMessage(`question ${id}`, index + 1)
				: assistantMessage(`answer ${id}`, index + 1),
	}));

const indexedIds = (db: Database, id = sessionId) =>
	(
		db
			.prepare(
				"SELECT message_id AS id FROM message_history_fts WHERE session_id = ? ORDER BY rowid",
			)
			.all(id) as Array<{ id: string }>
	).map((row) => row.id);

it("indexes the branch of the scheduling pass when the present one cannot be read", async () => {
	const db = createTestDb();
	try {
		scheduleReconciliation(
			db,
			sessionId,
			createPiIndexSource(
				db,
				sessionId,
				() => undefined,
				branchOf("e-1", "e-2", "e-3"),
			),
		);
		await advance(0);
		expect(isSessionReconciled(sessionId)).toBe(true);
		expect(indexedIds(db)).toEqual(["e-1", "e-2", "e-3"]);
	} finally {
		db.close();
	}
});

it("discards the saved branch after an undo until the present branch is readable", async () => {
	const db = createTestDb();
	try {
		const old = branchOf("undone-question", "undone-answer");
		let present: typeof old | undefined = old;
		const source = createPiIndexSource(db, sessionId, () => present, old);
		const getCount = source.getCount;
		let undone = false;
		source.getCount = (session) => {
			const count = getCount(session);
			if (!undone) {
				present = undefined;
				markMessagesUndone(db, sessionId, 0);
				expect(removeUndoneRows(db, sessionId).done).toBe(true);
				undone = true;
			}
			return count;
		};
		scheduleReconciliation(db, sessionId, source);
		await advance(0);
		expect(undone).toBe(true);
		expect(isSessionReconciled(sessionId)).toBe(false);
		expect(indexedIds(db)).toEqual([]);
		present = branchOf("present-question", "present-answer");
		await advance(60_000);
		await advance(0);
		expect(isSessionReconciled(sessionId)).toBe(true);
		expect(indexedIds(db)).toEqual(["present-question", "present-answer"]);
	} finally {
		db.close();
	}
});

it("changes nothing while stored positions cannot be placed on the branch", async () => {
	const db = createTestDb();
	try {
		const old = convertEntriesToRawMessages(
			branchOf("e-1", "e-2", "old-3", "old-4"),
		);
		indexMessagesAfterOrdinal(db, sessionId, old, 0);
		// The newest summary ends at a message that the present branch does not have.
		db.prepare(
			`INSERT INTO compartments
			 (session_id, sequence, start_message, end_message, start_message_id, end_message_id, title, content, created_at)
			 VALUES (?, 0, 1, 3, 'e-1', 'old-3', 'summary', 'text', 1)`,
		).run(sessionId);
		const present = branchOf("e-1", "e-2", "new-3");
		const source = createPiIndexSource(db, sessionId, () => present, present);
		expect(await source.prepare?.(sessionId)).toBe(false);
		scheduleReconciliation(db, sessionId, source);
		await advance(0);
		expect(isSessionReconciled(sessionId)).toBe(false);
		expect(indexedIds(db)).toEqual(["e-1", "e-2", "old-3", "old-4"]);

		// The summary is gone, so the positions fit again. The run is repeated after a minute.
		db.prepare("DELETE FROM compartments WHERE session_id = ?").run(sessionId);
		await advance(60_000);
		await advance(0);
		expect(indexedIds(db)).toEqual(["e-1", "e-2", "new-3"]);
	} finally {
		db.close();
	}
});

it("never files the messages of another session that the context shows by then", async () => {
	const db = createTestDb();
	try {
		// Pi has just started, so the index run of this pass waits for two minutes.
		setBootQuietPeriodForTests(Date.now());
		const fake = createFakePi();
		registerPiContextHandler(fake.pi as never, { db });
		const messages = [
			userMessage("own question", 1),
			assistantMessage("own answer", 2),
		];
		const ctx = fakeContext(
			sessionId,
			process.cwd(),
			["own-1", "own-2"],
			messages,
		);
		await fake.handlers.get("context")?.(
			{ type: "context", messages: [...messages] } as never,
			ctx as never,
		);

		// Oh My Pi keeps one session manager and lets it show the session it opens.
		ctx.sessionManager.getSessionId = () => "ses-pi-opened-later";
		ctx.sessionManager.getBranch = () =>
			branchOf("foreign-1", "foreign-2", "foreign-3");
		await advance(BOOT_QUIET_MS);
		expect(isSessionReconciled(sessionId)).toBe(true);
		expect(indexedIds(db)).toEqual(["own-1", "own-2"]);
	} finally {
		db.close();
	}
});

it("reads what is in front of a message as the whole branch folds it", () => {
	// Tool results fold into the next user message, or into one of their own in front
	// of an answer. Other entries take a position in between.
	const kinds = ["user", "assistant", "toolResult", "toolResult", "bash"];
	for (let seed = 1; seed <= 40; seed++) {
		let state = seed;
		const next = () => {
			state = (state * 48271) % 2147483647;
			return state;
		};
		const branch = Array.from({ length: 30 }, (_, index) => {
			const role = kinds[next() % kinds.length];
			const message =
				role === "user"
					? userMessage(`question ${index}`, index + 1)
					: role === "assistant"
						? assistantMessage(`answer ${index}`, index + 1)
						: role === "toolResult"
							? { role, toolCallId: `c-${index}`, content: [], timestamp: 1 }
							: { role: "bashExecution", command: "ls", timestamp: 1 };
			return { type: "message", id: `e-${index}`, message };
		});
		const offset = seed % 3 === 0 ? 4 : 0;
		const all = convertEntriesToRawMessages(branch, offset);
		for (const message of all.slice(offset))
			for (const distance of [1, 2, 5]) {
				const start = message.ordinal - distance;
				const leadIn = readPiMessagesBefore(branch, message, distance);
				if (start < offset || (start === offset && offset > 0))
					expect(leadIn).toBeNull();
				else
					expect(leadIn).toEqual({
						previousId: all[start - 1]?.id,
						between: all.slice(start, message.ordinal - 1),
					});
			}
	}
});

it("walks consecutive index pages once without changing folded or missing ordinals", async () => {
	const db = createTestDb();
	try {
		const offset = 3;
		const branch = Array.from({ length: 60 }, (_, i) => [
			{
				type: "message",
				id: `u-${i}`,
				message: userMessage(`question ${i}`, i),
			},
			{
				type: "message",
				id: `t-${i}`,
				message: {
					role: "toolResult",
					toolCallId: `call-${i}`,
					content: [{ type: "text", text: `result ${i}` }],
					timestamp: i,
				},
			},
			{
				type: "message",
				id: `b-${i}`,
				message: { role: "bashExecution", command: "ls", timestamp: i },
			},
			{
				type: "message",
				id: `a-${i}`,
				message: assistantMessage(`answer ${i}`, i),
			},
		]).flat();
		let visits = 0;
		const counted = new Proxy(branch, {
			get(target, key, receiver) {
				if (typeof key === "string" && /^\d+$/.test(key)) visits++;
				return Reflect.get(target, key, receiver);
			},
		});
		db.prepare(
			`INSERT INTO compartments
			 (session_id, sequence, start_message, end_message, start_message_id, end_message_id, title, content, created_at)
			 VALUES (?, 0, ?, ?, 'u-0', 'a-0', 'summary', 'text', 1)`,
		).run(sessionId, offset + 1, offset + 4);
		const all = convertEntriesToRawMessages(branch, offset);
		const source = createPiIndexSource(db, sessionId, () => counted);
		expect(await source.prepare?.(sessionId)).toBe(true);
		expect(source.getCount(sessionId)).toBe(all.length);
		visits = 0;
		for (let after = 0; after < all.length; ) {
			const limit = after === 0 ? offset : 5;
			const page = source.readPage(sessionId, after, limit, all.length);
			expect(page).toEqual(all.slice(after, after + limit));
			const first = page[0];
			if (!first) throw new Error("missing first row of the page");
			const leadIn = source.readBefore?.(sessionId, first, 1);
			expect(leadIn?.previousId || "").toBe(all[after - 1]?.id ?? "");
			expect(leadIn).toEqual(readPiMessagesBefore(branch, first, 1));
			after += limit;
		}
		expect(visits).toBe(branch.length);
	} finally {
		db.close();
	}
});

it("restarts the walk on a repeated page, a gap, or a refreshed branch", async () => {
	const db = createTestDb();
	try {
		let entries = branchOf("a", "b", "c", "d", "e", "f");
		const source = createPiIndexSource(db, sessionId, () => entries);
		expect(await source.prepare?.(sessionId)).toBe(true);
		const page = (after: number) => {
			const first = source.readPage(sessionId, after, 1, 6)[0];
			if (!first) throw new Error("missing first row of the page");
			return first;
		};
		expect(page(1).id).toBe("b");
		expect(page(1).id).toBe("b");
		const afterGap = page(4);
		expect(afterGap.id).toBe("e");
		expect(source.readBefore?.(sessionId, afterGap, 1)?.previousId).toBe("d");
		entries = branchOf("aa", "bb", "cc", "dd", "ee", "ff");
		source.getCount(sessionId);
		const afterRefresh = page(5);
		expect(afterRefresh.id).toBe("ff");
		expect(source.readBefore?.(sessionId, afterRefresh, 1)?.previousId).toBe(
			"ee",
		);
		expect(source.readBefore?.(sessionId, afterRefresh, 2)).toEqual({
			previousId: "dd",
			between: convertEntriesToRawMessages(entries).slice(4, 5),
		});
		expect(
			source.readBefore?.(sessionId, { ...afterRefresh, id: "f" }, 1),
		).toBeNull();
		expect(source.readPage(sessionId, 6, 1, 6)).toEqual([]);
	} finally {
		db.close();
	}
});
