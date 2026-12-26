import {
	afterEach,
	beforeAll,
	beforeEach,
	describe,
	expect,
	it,
	spyOn,
} from "bun:test";
import { join } from "node:path";
import {
	copySessionStateForClone,
	getOrCreateSessionMeta,
	openDatabase,
	updateSessionMeta,
} from "@magic-context/core/features/magic-context/storage";
import * as replayDocument from "@magic-context/core/features/magic-context/storage-replay-document";
import { resetLkgSlotsForTest } from "@magic-context/core/hooks/magic-context/lkg-slot";
import {
	clearWrittenRepliesForTest,
	KEEP_UNNUMBERED_REPLIES_KEY,
	openUnnumberedReplies,
} from "@magic-context/core/hooks/magic-context/unnumbered-replies";
import { __setAsyncProcessProbeForTests } from "@magic-context/core/shared/rpc-utils";
import { Database } from "@magic-context/core/shared/sqlite";
import { beginTestWriterLock } from "@magic-context/core/shared/sqlite-writer-lock-test-support";
import {
	cleanupTestTempDir,
	createTestTempDir,
} from "@magic-context/core/shared/test-temp-dir";
import { __test as cloneInternals } from "./clone-inheritance";
import {
	clearContextHandlerSession,
	registerPiContextHandler,
} from "./context-handler";
import magicContextPiExtension from "./index";
import {
	notePiWrittenReply,
	registerOmpAssistantMessageStrip,
	stripTagPrefixFromAssistantMessage,
} from "./strip-tag-prefix";
import {
	assistantMessage,
	createFakePi,
	createTestDb,
	fakeContext,
	type PiMessage,
	textOf,
	toolResultMessage,
	userMessage,
} from "./test-utils.test";

type Db = ReturnType<typeof createTestDb>;
type Entry = { id: string; message: PiMessage };

function keepReplies(db: Db, on: boolean): void {
	db.prepare(
		"INSERT OR REPLACE INTO schema_migrations_meta (key, value) VALUES (?, ?)",
	).run(KEEP_UNNUMBERED_REPLIES_KEY, on ? "1" : "0");
}

/** A reply that says `text` and calls a tool, as the host has it when the stream ends. */
function finished(text: string, timestamp: number, callId?: string): PiMessage {
	return assistantMessage(text, timestamp, {
		provider: "anthropic",
		content: [
			{ type: "text", text },
			...(callId
				? [{ type: "toolCall", id: callId, name: "read", arguments: {} }]
				: []),
		],
	});
}

const question: Entry = { id: "u1", message: userMessage("question", 1) };
const fileResult: Entry = {
	id: "r1",
	message: toolResultMessage("call-1", "file", 3),
};

function branchContext(sessionId: string, dir: string, entries: Entry[]) {
	return {
		...fakeContext(
			sessionId,
			dir,
			entries.map((entry) => entry.id),
			entries.map((entry) => entry.message),
		),
		model: {
			provider: "anthropic",
			id: "test-model",
			contextWindow: 200_000,
			maxTokens: 8_000,
		},
		getSystemPrompt: () => "System prompt.",
		ui: { notify: () => undefined, setStatus: () => undefined },
	};
}

describe("a Pi reply that the model wrote without its number", () => {
	let sessionId = "";
	let count = 0;
	let dir = "";
	let db: Db;
	let handler: (event: unknown, ctx: unknown) => Promise<unknown>;

	beforeEach(() => {
		({ dir } = createTestTempDir("pi-unnumbered-"));
		db = createTestDb(join(dir, "context.db"));
		sessionId = `pi-unnumbered-${++count}`;
		keepReplies(db, true);
		getOrCreateSessionMeta(db, sessionId);
		updateSessionMeta(db, sessionId, {
			piStableIdScheme: 1,
			systemPromptHash: "sys-v1",
		});
		const fake = createFakePi();
		// The last good request is replayed only when the size of the tools is known.
		Object.assign(fake.pi, { getAllTools: () => [] });
		registerPiContextHandler(fake.pi as never, {
			db,
			protectedTags: 0,
			injection: { injectionBudgetTokens: 10_000 },
			scheduler: { executeThresholdPercentage: 80 },
		});
		handler = fake.handlers.get("context") as never;
	});

	afterEach(() => {
		clearContextHandlerSession(sessionId);
		clearWrittenRepliesForTest();
		resetLkgSlotsForTest();
		db.close();
		cleanupTestTempDir(dir);
	});

	/** message_end as Pi runs it: the saved entry holds what the strip leaves. */
	function end(message: PiMessage): PiMessage {
		notePiWrittenReply(branchContext(sessionId, dir, []), message);
		stripTagPrefixFromAssistantMessage(message as never);
		return message;
	}

	async function request(
		entries: Entry[],
		branch: Entry[] = entries,
	): Promise<PiMessage[]> {
		const messages = entries.map((entry) => entry.message);
		const result = (await handler(
			{ messages: structuredClone(messages) },
			branchContext(sessionId, dir, branch),
		)) as { messages: PiMessage[] } | undefined;
		return result?.messages ?? [];
	}

	/** The texts that the request carries for these entries, found by their times. */
	async function serve(entries: Entry[], branch?: Entry[]): Promise<string[]> {
		const messages = await request(entries, branch);
		return entries.map(({ message }) =>
			textOf(
				messages.find(
					(sent) =>
						sent.role === message.role && sent.timestamp === message.timestamp,
				),
			),
		);
	}

	it("goes back as it was written, on each later request, after a restart and with the switch off", async () => {
		await serve([question]);
		const first = {
			id: "a1",
			message: end(finished("Reading both files.", 2, "call-1")),
		};
		const entries = [question, first, fileResult];
		const expected = ["§1§ question", "Reading both files.", "§3§ file"];
		expect(await serve(entries)).toEqual(expected);
		expect(await serve(entries)).toEqual(expected);

		clearContextHandlerSession(sessionId);
		clearWrittenRepliesForTest();
		keepReplies(db, false);
		const second = { id: "a2", message: end(finished("Done.", 4)) };
		const thanks = { id: "u2", message: userMessage("thanks", 5) };
		expect(await serve([...entries, second, thanks])).toEqual([
			...expected,
			"§4§ Done.",
			"§5§ thanks",
		]);
	});

	for (const [name, wrote, stored] of [
		["the model wrote one", "§9§ Reading both files.", "Reading both files."],
		[
			"our clean-up changed the text",
			"Reading both files.\n\n",
			"Reading both files.",
		],
	] as const) {
		it(`gets its number when ${name}`, async () => {
			const message = end(finished(wrote, 2));
			expect(textOf(message)).toBe(stored);
			expect((await serve([question, { id: "a1", message }]))[1]).toBe(
				"§2§ Reading both files.",
			);
		});
	}

	it("gets its number when another extension changed the text after our handler", async () => {
		const message = end(finished("Reading both files.", 2));
		(message as { content: { text: string }[] }).content[0].text = "Changed.";
		expect((await serve([question, { id: "a1", message }]))[1]).toBe(
			"§2§ Changed.",
		);
	});

	it("gets its number when the process did not see the model's text", async () => {
		const message = finished("Reading both files.", 2);
		expect((await serve([question, { id: "a1", message }]))[1]).toBe(
			"§2§ Reading both files.",
		);
	});

	it("keeps the number that an earlier request had", async () => {
		keepReplies(db, false);
		const first = { id: "a1", message: end(finished("Plain.", 2)) };
		expect((await serve([question, first]))[1]).toBe("§2§ Plain.");
		keepReplies(db, true);
		expect((await serve([question, first]))[1]).toBe("§2§ Plain.");
	});

	it("keeps the number of a request that did not know the entry id yet", async () => {
		const first = { id: "a1", message: end(finished("Plain.", 2)) };
		expect((await serve([question, first], [question]))[1]).toBe("§2§ Plain.");
		expect((await serve([question, first]))[1]).toMatch(/^§\d+§ Plain\.$/);
	});

	it("gets its number, for good, when a busy database does not take the choice", async () => {
		await serve([question]);
		const first = { id: "a1", message: end(finished("Plain.", 2)) };
		const update = replayDocument.updateReplayDocument;
		let refused = 0;
		const write = spyOn(
			replayDocument,
			"updateReplayDocument",
		).mockImplementation((database, session, mutate) =>
			update(database, session, (doc) => {
				const changed = mutate(doc);
				if (doc.unnumberedTexts === undefined) return changed;
				refused++;
				throw Object.assign(new Error("database is locked"), {
					code: "SQLITE_BUSY",
				});
			}),
		);
		try {
			expect((await serve([question, first]))[1]).toBe("§2§ Plain.");
			expect(refused).toBe(1);
		} finally {
			write.mockRestore();
		}
		expect((await serve([question, first]))[1]).toBe("§2§ Plain.");
	});

	it("has the same bytes when the last good request is replayed", async () => {
		const first = {
			id: "a1",
			message: end(finished("Reading both files.", 2, "call-1")),
		};
		const entries = [question, first, fileResult];
		const good = await request(entries);
		expect(JSON.stringify(good)).toContain('"text":"Reading both files."');
		await new Promise((resolve) => setImmediate(resolve));
		updateSessionMeta(db, sessionId, {
			lastResponseTime: Date.now(),
			cacheTtl: "59m",
			lastContextPercentage: 4,
			lastInputTokens: 4_000,
		});
		const next = { id: "u2", message: userMessage("next", 4) };
		const locker = new Database(join(dir, "context.db"));
		db.exec("PRAGMA busy_timeout=0");
		await beginTestWriterLock(locker);
		try {
			expect(JSON.stringify(await request([...entries, next]))).toBe(
				JSON.stringify([...good, next.message]),
			);
		} finally {
			locker.exec("ROLLBACK");
			locker.close();
		}
		const healthy = await request([...entries, next]);
		expect(JSON.stringify(healthy.slice(0, good.length))).toBe(
			JSON.stringify(good),
		);
	});

	it("stays without its number in a fork", async () => {
		const first = { id: "a1", message: end(finished("Plain.", 2)) };
		await serve([question, first]);
		// A reply after the point of the fork.
		openUnnumberedReplies(db, sessionId).keep("a2", [0]);
		const source = sessionId;
		const fork = `${source}-fork`;
		copySessionStateForClone(
			db,
			source,
			fork,
			cloneInternals.createCloneFilter(
				[question, first].map((entry) => ({ type: "message", ...entry })),
			),
		);
		expect(
			replayDocument.readReplayEnvelope(db, source).unnumberedTexts,
		).toEqual({ a1: [0], a2: [0] });
		expect(replayDocument.readReplayEnvelope(db, fork).unnumberedTexts).toEqual(
			{ a1: [0] },
		);
		sessionId = fork;
		expect((await serve([question, first]))[1]).toBe("Plain.");
		clearContextHandlerSession(source);
	});

	it("is decided from the text before Oh My Pi's own hook, not from message_end after it", async () => {
		const handlers = new Map<
			string,
			(event: unknown, ctx: unknown) => { content: unknown[] } | undefined
		>();
		registerOmpAssistantMessageStrip(
			{ on: (name: string, on: never) => handlers.set(name, on) },
			() => true,
		);
		// Oh My Pi saves the hook's content and shows message_end a copy of that.
		const endOmp = (message: PiMessage): PiMessage => {
			const result = handlers.get("assistant_message")?.(
				{ message: structuredClone(message) },
				branchContext(sessionId, dir, []),
			);
			const saved = { ...message, ...result } as PiMessage;
			end(structuredClone(saved));
			return saved;
		};
		const first = { id: "a1", message: endOmp(finished("Reading.\n", 2)) };
		expect((await serve([question, first]))[1]).toBe("Reading.\n");
		const second = { id: "a2", message: endOmp(finished("§9§ Done.", 4)) };
		expect((await serve([question, first, second])).slice(1)).toEqual([
			"Reading.\n",
			"§3§ Done.",
		]);
	});
});

describe("the message_end handler of the Pi extension", () => {
	const handlers = new Map<
		string,
		Array<(event: unknown, ctx: unknown) => unknown>
	>();
	const tools: { name: string }[] = [];
	const emit = async (name: string, event: unknown, ctx: unknown) => {
		let result: unknown;
		for (const handler of handlers.get(name) ?? [])
			result = (await handler(event, ctx)) ?? result;
		return result;
	};

	beforeAll(async () => {
		// The migration guard refuses to boot beside any running Pi, so its process
		// scan sees only this process.
		__setAsyncProcessProbeForTests(async () => {
			const [day, month, date, year, time] = new Date(
				Date.now() - process.uptime() * 1000,
			)
				.toString()
				.split(" ");
			return `${process.pid} ${process.ppid} ${day} ${month} ${date} ${time} ${year} bun test\n`;
		});
		try {
			await magicContextPiExtension({
				events: { on: () => () => undefined },
				on: (name: string, handler: never) => {
					handlers.set(name, [...(handlers.get(name) ?? []), handler]);
				},
				registerTool: (tool: { name: string }) => tools.push(tool),
				getAllTools: () => tools,
				getActiveTools: () => tools.map((tool) => tool.name),
				setActiveTools: () => undefined,
				registerFlag: () => undefined,
				registerCommand: () => undefined,
				registerEntryRenderer: () => undefined,
				appendEntry: () => undefined,
				sendMessage: () => undefined,
				sendUserMessage: () => undefined,
			} as never);
		} finally {
			__setAsyncProcessProbeForTests();
		}
	}, 30_000);

	it("tells the tagging of the next request which texts had no number", async () => {
		const db = openDatabase();
		const { dir } = createTestTempDir("pi-unnumbered-extension-");
		const sessionId = "pi-unnumbered-extension";
		keepReplies(db, true);
		try {
			const entries = [question];
			for (const [id, wrote, timestamp] of [
				["a1", "Reading both files.", 2],
				["a2", "§3§ Done.", 3],
			] as const) {
				const message = finished(wrote, timestamp);
				await emit(
					"message_end",
					{ message },
					branchContext(sessionId, dir, entries),
				);
				entries.push({ id, message });
				const sent = (await emit(
					"context",
					{ messages: structuredClone(entries.map((entry) => entry.message)) },
					branchContext(sessionId, dir, entries),
				)) as { messages: PiMessage[] };
				expect(textOf(sent.messages.at(-1))).toBe(wrote);
			}
		} finally {
			keepReplies(db, false);
			await emit("session_shutdown", {}, branchContext(sessionId, dir, []));
			cleanupTestTempDir(dir);
		}
	}, 30_000);
});
