import { describe, expect, it, jest } from "bun:test";
import { backfillMessageFtsRowidMapBatch } from "@magic-context/core/features/magic-context/message-fts-rowid-map";
import {
	getLastIndexedOrdinal,
	indexMessagesAfterOrdinal,
} from "@magic-context/core/features/magic-context/message-index";
import {
	__resetMessageIndexAsyncForTests,
	isSessionReconciled,
	scheduleIncrementalIndex,
	scheduleReconciliation,
} from "@magic-context/core/features/magic-context/message-index-async";
import type { RawMessage } from "@magic-context/core/hooks/magic-context/read-session-raw";
import { setBootQuietPeriodForTests } from "@magic-context/core/plugin/boot-quiet";
import { clearContextHandlerSession } from "./context-handler";
import { schedulePiAssistantIndexOnMessageEnd } from "./message-end-index-pi";
import { createPiIndexSource } from "./message-index-source-pi";
import {
	convertEntriesToRawMessages,
	convertPiAssistantEntryById,
} from "./read-session-pi";
import { createTestDb } from "./test-utils.test";

type Source =
	| RawMessage
	| ((sessionId: string, messageId: string) => RawMessage | null);

function harness() {
	const entries: Array<{ type: string; id: string; message: unknown }> = [
		{
			type: "message",
			id: "entry-user",
			message: { role: "user", content: "question", timestamp: 1 },
		},
	];
	const scheduled: Array<{ messageId: string; source: Source }> = [];
	const schedule = ((
		_db: unknown,
		_sessionId: string,
		messageId: string,
		source: Source,
	) => {
		scheduled.push({ messageId, source });
	}) as never;
	const session = {
		readBranch: () => entries,
		readMessages: () => convertEntriesToRawMessages(entries),
	};
	const resolve = (item: { messageId: string; source: Source }) =>
		typeof item.source === "function"
			? item.source("ses", item.messageId)
			: item.source;
	return { entries, scheduled, schedule, session, resolve };
}

describe("schedulePiAssistantIndexOnMessageEnd", () => {
	it("releases a pending assistant message when leaving its session", async () => {
		const db = createTestDb();
		const sessionId = "ses-closed-before-index";
		const leave = () => {
			const answer = {
				role: "assistant",
				content: [{ type: "text", text: "answer" }],
				timestamp: 2,
			};
			const ref = new WeakRef(answer);
			schedulePiAssistantIndexOnMessageEnd(db, sessionId, answer, {
				readBranch: () => [],
			});
			clearContextHandlerSession(sessionId);
			return ref;
		};
		try {
			const ref = leave();
			for (let i = 0; i < 5; i++) {
				await new Promise((resolve) => setImmediate(resolve));
				Bun.gc(true);
			}
			expect(ref.deref()).toBeUndefined();
		} finally {
			__resetMessageIndexAsyncForTests();
			db.close();
		}
	});

	it.each([
		"boot quiet",
		"prepare retry",
	])("releases message readers waiting for %s when leaving its session", async (kind) => {
		const db = createTestDb();
		const sessionId = "ses-closed-with-delayed-index";
		jest.useFakeTimers({ doNotFake: ["setImmediate"] });
		setBootQuietPeriodForTests(kind === "boot quiet" ? Date.now() : null);
		const schedule = () => {
			const answer: RawMessage = {
				id: "answer",
				ordinal: 1,
				role: "assistant",
				parts: [{ type: "text", text: "answer in a delayed reader" }],
				version: null,
			};
			const ref = new WeakRef(answer);
			if (kind === "boot quiet") {
				scheduleReconciliation(db, sessionId, () => [answer]);
			} else {
				scheduleIncrementalIndex(
					db,
					sessionId,
					answer.id,
					Object.assign(() => answer, { prepare: async () => false }),
				);
			}
			return ref;
		};
		try {
			const ref = schedule();
			if (kind === "prepare retry") {
				jest.advanceTimersByTime(100);
				await new Promise((resolve) => setImmediate(resolve));
			}
			clearContextHandlerSession(sessionId);
			for (let i = 0; i < 5; i++) {
				await new Promise((resolve) => setImmediate(resolve));
				Bun.gc(true);
			}
			expect(ref.deref()).toBeUndefined();
		} finally {
			jest.useRealTimers();
			setBootQuietPeriodForTests(null);
			__resetMessageIndexAsyncForTests();
			db.close();
		}
	});

	it.each([
		["stored answer", 1, 3],
		["legacy answer without a source row", 1, 3],
		["answer known only by its predecessor", 0, 3],
		[
			"answer known only by its predecessor after its live reader found nothing",
			0,
			3,
		],
		["not yet persisted append", 3, 4],
		["not yet persisted append sharing an earlier timestamp", 2, 3],
		[
			"not yet persisted append after a new user turn at the same timestamp",
			3,
			4,
		],
	])("resumes from fresh history when leaving with a pending %s", async (kind, start, end) => {
		const db = createTestDb();
		const sessionId = "ses-edited-before-leaving";
		const { entries } = harness();
		const append = kind.startsWith("not yet persisted append");
		const sameTimeAppend = kind.endsWith("earlier timestamp");
		const assistant = (text: string) => ({
			role: "assistant",
			content: [{ type: "text", text }],
			timestamp: 2,
		});
		entries.push({
			type: "message",
			id: "answer",
			message: {
				...assistant("old text"),
				responseId: sameTimeAppend ? "previous-response" : undefined,
			},
		});
		if (!sameTimeAppend)
			entries.push({
				type: "message",
				id: "later",
				message: { role: "user", content: "later question", timestamp: 3 },
			});
		jest.useFakeTimers({ doNotFake: ["setImmediate"] });
		setBootQuietPeriodForTests(null);
		try {
			indexMessagesAfterOrdinal(
				db,
				sessionId,
				convertEntriesToRawMessages(entries),
				0,
			);
			if (kind === "legacy answer without a source row") {
				expect(backfillMessageFtsRowidMapBatch(db).completed).toBe(true);
				db.prepare(
					"DELETE FROM message_history_source WHERE session_id = ? AND message_id = 'answer'",
				).run(sessionId);
			}
			const edited = {
				...assistant("just edited"),
				timestamp: append && !kind.includes("timestamp") ? 4 : 2,
				responseId: sameTimeAppend
					? "next-response"
					: kind.endsWith("reader found nothing")
						? "continued-response"
						: undefined,
			};
			if (!append)
				entries[1] = { type: "message", id: "answer", message: edited };
			schedulePiAssistantIndexOnMessageEnd(db, sessionId, edited, {
				readBranch: () =>
					kind.startsWith("answer known only by its predecessor")
						? [
								entries[0],
								{
									type: "message",
									id: "",
									message: {
										...edited,
										timestamp: edited.responseId ? 1 : edited.timestamp,
									},
								},
							]
						: entries,
			});
			if (kind.endsWith("reader found nothing")) {
				jest.advanceTimersByTime(100);
				for (let i = 0; i < 10; i++)
					await new Promise((resolve) => setImmediate(resolve));
			}
			clearContextHandlerSession(sessionId);
			const id = append ? "appended" : "answer";
			entries[append ? entries.length : 1] = {
				type: "message",
				id,
				message: {
					...edited,
					content: [{ type: "text", text: "text from the reopened chat" }],
				},
			};
			const source = createPiIndexSource(db, sessionId, () => entries);
			const readPage = source.readPage;
			const catchupStarts: number[] = [];
			source.readPage = (...args) => {
				if (args[2] === 100) catchupStarts.push(args[1]);
				return readPage(...args);
			};
			scheduleReconciliation(db, sessionId, source);
			jest.advanceTimersByTime(0);
			for (let i = 0; i < 20; i++)
				await new Promise((resolve) => setImmediate(resolve));
			expect(isSessionReconciled(sessionId)).toBe(true);
			expect(catchupStarts).toEqual([start]);
			expect(getLastIndexedOrdinal(db, sessionId)).toBe(end);
			expect(
				db
					.prepare(
						"SELECT content FROM message_history_fts WHERE session_id = ? AND message_id = ?",
					)
					.get(sessionId, id),
			).toEqual({ content: "text from the reopened chat" });
		} finally {
			jest.useRealTimers();
			__resetMessageIndexAsyncForTests();
			db.close();
		}
	});

	it("converts only the ended assistant and preserves its folded ordinal and metadata", () => {
		const ended = {
			role: "assistant",
			content: [{ type: "text", text: "answer" }],
			timestamp: 4,
		};
		const entries = [
			{
				type: "message",
				id: "user",
				message: { role: "user", content: "question", timestamp: 1 },
			},
			{
				type: "message",
				id: "tool",
				message: {
					role: "toolResult",
					toolCallId: "call",
					content: [{ type: "text", text: "result" }],
					timestamp: 2,
				},
			},
			{
				type: "message",
				id: "protocol",
				message: { role: "bashExecution", content: "ignored", timestamp: 3 },
			},
			{
				type: "message",
				id: "assistant",
				message: ended,
				timestamp: "2026-01-01T00:00:00.000Z",
			},
		];
		const expected = convertEntriesToRawMessages(entries).find(
			(message) => message.id === "assistant",
		);
		let historicalReads = 0;
		Object.defineProperty(entries[0].message, "content", {
			get() {
				historicalReads++;
				return "question";
			},
		});
		expect(convertPiAssistantEntryById(entries, "assistant")).toEqual(expected);
		expect(historicalReads).toBe(0);
		expect(convertPiAssistantEntryById(entries, "absent")).toBeNull();
	});
	it("indexes a Pi assistant message, which carries no id of its own", () => {
		const { entries, scheduled, schedule, session, resolve } = harness();
		// Pi's AssistantMessage has no `id`; the session entry id is assigned
		// when Pi persists the message, after extension message_end handlers
		// have run (agent-session.js: _emitExtensionEvent, then appendMessage).
		const ended = {
			role: "assistant",
			content: [{ type: "text", text: "the answer" }],
			stopReason: "stop",
			timestamp: 2,
		};

		schedulePiAssistantIndexOnMessageEnd(
			createTestDb(),
			"ses",
			ended,
			session,
			{ schedule },
		);
		entries.push({ type: "message", id: "entry-assistant", message: ended });

		expect(scheduled).toHaveLength(1);
		const raw = resolve(scheduled[0]);
		expect(raw?.id).toBe("entry-assistant");
		expect(raw?.role).toBe("assistant");
		expect(raw?.parts).toEqual([{ type: "text", text: "the answer" }]);
	});

	it("uses the entry id directly when the host persisted the message first", () => {
		const { entries, scheduled, schedule, session, resolve } = harness();
		const ended = {
			role: "assistant",
			content: [{ type: "text", text: "already stored" }],
			stopReason: "stop",
			timestamp: 2,
		};
		entries.push({ type: "message", id: "entry-assistant", message: ended });

		schedulePiAssistantIndexOnMessageEnd(
			createTestDb(),
			"ses",
			ended,
			session,
			{ schedule },
		);

		expect(scheduled.map((item) => item.messageId)).toEqual([
			"entry-assistant",
		]);
		expect(resolve(scheduled[0])?.id).toBe("entry-assistant");
	});

	it("ignores non-assistant messages", () => {
		const { scheduled, schedule, session } = harness();

		schedulePiAssistantIndexOnMessageEnd(
			createTestDb(),
			"ses",
			{ role: "toolResult", toolCallId: "c1", content: [] },
			session,
			{ schedule },
		);

		expect(scheduled).toHaveLength(0);
	});
});
