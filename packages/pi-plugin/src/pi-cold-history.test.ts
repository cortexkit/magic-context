/**
 * Oh My Pi moves the bodies of messages before the newest compaction to disk.
 * Reading one loads it into memory for good, and the next compaction serializes
 * it again, so on a session of hundreds of megabytes every body we read without
 * need froze the host for seconds. These tests replace old bodies with counting
 * getters: a reader that needs positions only must give the same answer as one
 * that reads everything, without touching them.
 */
import { afterEach, describe, expect, test } from "bun:test";
import {
	insertTag,
	updateTagStatus,
} from "@magic-context/core/features/magic-context/storage";
import { prepareCompartmentDrops } from "@magic-context/core/hooks/magic-context/compartment-runner-drop-queue";
import {
	getRawSessionTagKeysThrough,
	readRawSessionMessageIdOrdinalsForRange,
	readRawSessionMessageOrdinalById,
	withRawMessageProvider,
} from "@magic-context/core/hooks/magic-context/read-session-chunk";
import { closeQuietly } from "@magic-context/core/shared/sqlite-helpers";
import {
	clearPiContextReceipt,
	piBlockedDispatches,
	registerPiGuardedContext,
} from "./__tests__/dispatch-probe";
import { __test as injectTest } from "./inject-compartments-pi";
import { readPiCompartmentTagKeys } from "./pi-compartment-tag-keys";
import { __setPiHarnessKindForTesting } from "./pi-harness-kind";
import { planPiHistoryCut, resolvePiMarkerKeptEntry } from "./pi-history-cut";
import {
	convertEntriesToRawMessagePage,
	convertEntriesToRawMessages,
	outlineEntriesAsRawMessages,
} from "./read-session-pi";
import {
	assistantMessage,
	createTestDb,
	fakeContext,
	userMessage,
} from "./test-utils.test";

type Message = Record<string, unknown>;
type Entry = { type: string; id: string; message?: Message } & Record<
	string,
	unknown
>;

afterEach(() => __setPiHarnessKindForTesting(undefined));

function random(seed: number): (below: number) => number {
	let state = seed >>> 0;
	return (below) => {
		state = (Math.imul(state, 1_103_515_245) + 12_345) >>> 0;
		return (state >>> 8) % below;
	};
}

/** A branch with every entry shape either host writes, well-formed or not. */
function generateBranch(seed: number, size: number): Entry[] {
	const next = random(seed);
	const entries: Entry[] = [];
	let open: string[] = [];
	const push = (entry: Omit<Entry, "id">) => {
		entries.push({
			id: `e${entries.length}`,
			timestamp: new Date(
				1_700_000_000_000 + entries.length * 1000,
			).toISOString(),
			...entry,
		} as Entry);
	};
	const message = (body: Message) => push({ type: "message", message: body });
	while (entries.length < size) {
		const kind = next(16);
		if (kind < 4)
			message({
				role: "user",
				content:
					next(3) === 0
						? `prompt ${entries.length}`
						: next(3) === 0
							? []
							: [
									{ type: "text", text: `prompt ${entries.length}` },
									{ type: "image", data: "aa", mimeType: "image/png" },
								],
			});
		else if (kind < 9) {
			// Few distinct call ids, so many are used again by later turns.
			const calls = Array.from({ length: next(4) }, () => `call-${next(size)}`);
			open.push(...calls);
			message({
				role: "assistant",
				stopReason: next(6) === 0 ? "error" : "stop",
				content: [
					{ type: "thinking", thinking: "hm" },
					...(next(2)
						? [{ type: "text", text: `reply ${entries.length}` }]
						: []),
					...calls.map((id) => ({
						type: "toolCall",
						id,
						name: "read",
						arguments: { path: id },
					})),
				],
			});
		} else if (kind < 13) {
			const answered = open.length > 0 && next(8) > 0;
			message({
				role: "toolResult",
				toolCallId: answered
					? open.shift()
					: next(4) === 0
						? undefined
						: `call-${next(size)}`,
				toolName: "read",
				content: [{ type: "text", text: `result ${entries.length}` }],
			});
			if (next(10) === 0) open = [];
		} else if (kind === 13)
			message(
				next(2)
					? { role: "system", content: "instructions" }
					: { role: "bashExecution", command: "ls", output: "x" },
			);
		else if (kind === 14)
			push(
				next(2)
					? { type: "custom_message", customType: "note", content: "n" }
					: { type: "branch_summary", summary: next(2) ? "s" : "" },
			);
		else
			push(
				next(2)
					? { type: "model_change", provider: "p", modelId: "m" }
					: { type: "message", message: null as never },
			);
	}
	return entries;
}

/** A copy whose bodies before `end` count every read instead of being plain data. */
function withDiskBodies(entries: readonly Entry[], end = entries.length) {
	const reads: string[] = [];
	const copy = entries.map((entry, index) => {
		if (index < end && entry.type === "custom_message") {
			const { content, ...rest } = entry;
			return Object.defineProperty(rest, "content", {
				enumerable: true,
				configurable: true,
				get: () => {
					reads.push(entry.id);
					return content;
				},
			}) as Entry;
		}
		if (index >= end || !entry.message || !("content" in entry.message))
			return entry;
		const { content, ...rest } = entry.message;
		return {
			...entry,
			message: Object.defineProperty(rest, "content", {
				enumerable: true,
				configurable: true,
				get: () => {
					reads.push(entry.id);
					return content;
				},
			}) as Message,
		};
	});
	return { entries: copy, reads };
}

function rawProvider(entries: readonly Entry[]) {
	return {
		readMessages: () => convertEntriesToRawMessages(entries),
		readMessageOutline: () => outlineEntriesAsRawMessages(entries),
		readMessagePage: (after: number, limit: number, watermark: number) =>
			convertEntriesToRawMessagePage(entries, after, limit, watermark),
	};
}

describe("branch outline", () => {
	test("lists the same ids, roles, order and times as the full conversion, without reading a body", () => {
		for (let seed = 1; seed <= 400; seed++) {
			const branch = generateBranch(seed, 3 + (seed % 60));
			for (const offset of [0, 7]) {
				const full = convertEntriesToRawMessages(branch, offset);
				const disk = withDiskBodies(branch);
				const outline = outlineEntriesAsRawMessages(disk.entries, offset);
				expect(disk.reads).toEqual([]);
				const facts = (rows: readonly (typeof outline)[number][]) =>
					rows.map(({ ordinal, id, role, createdAt }) => ({
						ordinal,
						id,
						role,
						createdAt,
					}));
				expect(facts(outline)).toEqual(facts(full));
				// The results folded into each carrier, by call id.
				expect(
					outline
						.filter((row) => row.role === "user")
						.map((row) => row.resultCallIds ?? []),
				).toEqual(
					full
						.filter((row) => row.role === "user")
						.map((row) =>
							row.parts.flatMap((part) => {
								const { type, callID } = part as {
									type: string;
									callID: string;
								};
								return type === "tool" ? [callID] : [];
							}),
						),
				);
			}
		}
	});

	test("id and ordinal lookups answer from it", () => {
		for (let seed = 1; seed <= 60; seed++) {
			const branch = generateBranch(seed, 40);
			const disk = withDiskBodies(branch);
			const { readMessages } = rawProvider(branch);
			const look = (provider: Parameters<typeof withRawMessageProvider>[1]) =>
				withRawMessageProvider("lookups", provider, () => ({
					range: [...readRawSessionMessageIdOrdinalsForRange("lookups", 5, 20)],
					ordinals: branch.map(({ id }) =>
						readRawSessionMessageOrdinalById("lookups", id),
					),
				}));
			expect(look(rawProvider(disk.entries))).toEqual(look({ readMessages }));
			expect(disk.reads).toEqual([]);
		}
	});

	test("a cut placed by branch position reads no body", () => {
		const branch = Array.from({ length: 40 }, (_, index) => ({
			type: "message",
			id: `e${index}`,
			message: (index % 2
				? assistantMessage(`reply ${index}`, index)
				: userMessage(`prompt ${index}`, index)) as unknown as Message,
		}));
		const disk = withDiskBodies(branch, 30);
		// The boundary is hidden from the request, so only the branch places it.
		const live = branch.slice(28).filter(({ id }) => id !== "e31");
		const messages = live.map(({ message }) => message) as never[];
		const ids = live.map(({ id }) => id);
		const removed = withRawMessageProvider(
			"cut-position",
			rawProvider(disk.entries),
			() =>
				injectTest.trimPiMessagesToBoundary(
					messages,
					ids,
					"e31",
					true,
					"cut-position",
				),
		);
		expect(removed).toBe(3);
		expect(ids[0]).toBe("e32");
		expect(disk.reads).toEqual([]);
	});
});

/** The cut's rule stated directly: sweep split pairs until nothing changes. */
function sweepUntilStable(messages: readonly Message[], cutoff: number) {
	const calls = (index: number) =>
		messages[index]?.role === "assistant"
			? (messages[index].content as { type: string; id: string }[])
					.filter((part) => part.type === "toolCall")
					.map((part) => part.id)
			: [];
	const owner = (index: number): number | undefined => {
		const id = messages[index]?.toolCallId;
		if (messages[index]?.role !== "toolResult" || !id) return undefined;
		for (let i = index - 1; i >= 0; i--)
			if (calls(i).includes(id as string)) return i;
		for (let i = index + 1; i < messages.length; i++)
			if (calls(i).includes(id as string)) return i;
		return undefined;
	};
	const removed = new Set<number>();
	for (let i = 0; i <= cutoff; i++)
		if (messages[i]?.role !== "system") removed.add(i);
	for (let size = -1; size !== removed.size; ) {
		size = removed.size;
		messages.forEach((_, index) => {
			const by = owner(index);
			if (by === undefined) return;
			if (removed.has(by)) removed.add(index);
			if (removed.has(index)) removed.add(by);
		});
	}
	return removed;
}

describe("history cut", () => {
	test("removes the same messages as sweeping every split pair", () => {
		let splits = 0;
		for (let seed = 1; seed <= 500; seed++) {
			const messages = generateBranch(seed, 30).flatMap((entry) =>
				entry.message ? [entry.message] : [],
			);
			for (let cutoff = 0; cutoff < messages.length; cutoff += 3) {
				const expected = sweepUntilStable(messages, cutoff);
				const actual = planPiHistoryCut(messages, cutoff);
				const kept = [...expected].filter((index) => !actual.has(index));
				// The cut then takes at most one prompt back out.
				expect(kept.length).toBeLessThanOrEqual(1);
				for (const index of kept) expect(messages[index]?.role).toBe("user");
				expect([...actual].filter((index) => !expected.has(index))).toEqual([]);
				if ([...expected].some((index) => index > cutoff)) splits++;
			}
		}
		expect(splits).toBeGreaterThan(100);
	});

	test("places a marker without reading the bodies it leaves behind", () => {
		const branch: Entry[] = Array.from({ length: 80 }, (_, index) => {
			const turn = Math.floor(index / 4);
			const body = [
				{ role: "user", content: `prompt ${index}` },
				{
					role: "assistant",
					stopReason: "toolUse",
					content: [{ type: "toolCall", id: `c${turn}`, name: "read" }],
				},
				{
					role: "toolResult",
					toolCallId: `c${turn}`,
					content: [{ type: "text", text: "out" }],
				},
				{
					role: "assistant",
					stopReason: "stop",
					content: [{ type: "text", text: "done" }],
				},
			][index % 4] as Message;
			return { type: "message", id: `e${index}`, message: body };
		});
		const disk = withDiskBodies(branch, 60);
		expect(resolvePiMarkerKeptEntry(disk.entries, "e67")).toEqual({
			kind: "resolved",
			entryId: "e68",
		});
		expect(disk.reads).toEqual([]);
	});
});

/** The active tags selected by reading everything and by reading only what is needed. */
async function compareTagKeys(
	db: ReturnType<typeof createTestDb>,
	branch: readonly Entry[],
	addTags: (
		add: (id: string, owner: string | null, status?: "dropped") => void,
	) => void,
	from: number,
	through: number,
) {
	const session = `tag-keys-${crypto.randomUUID()}`;
	let number = 0;
	const added = new Set<string>();
	addTags((id, owner, status) => {
		if (added.has(`${id} ${owner}`)) return;
		added.add(`${id} ${owner}`);
		insertTag(
			db,
			session,
			id,
			owner === null && id.includes(":p") ? "message" : "tool",
			10,
			++number,
			0,
			null,
			0,
			owner,
		);
		if (status) updateTagStatus(db, session, number, status);
	});
	const disk = withDiskBodies(branch);
	const select = async (
		provider: ReturnType<typeof rawProvider>,
		read: () => ReturnType<typeof getRawSessionTagKeysThrough>,
	) =>
		withRawMessageProvider(session, provider, async () =>
			prepareCompartmentDrops(
				db,
				session,
				through,
				await read(),
			).candidates.map((tag) => tag.tagNumber),
		);
	const all = await select(rawProvider(branch), () =>
		getRawSessionTagKeysThrough(session, through, { db }),
	);
	const reduced = await select(rawProvider(disk.entries), () =>
		readPiCompartmentTagKeys(
			db,
			session,
			outlineEntriesAsRawMessages(disk.entries),
			from,
			through,
		),
	);
	return { all, reduced, reads: new Set(disk.reads) };
}

describe("tags a new summary drops", () => {
	test("selects the same tags as reading the whole branch", async () => {
		const db = createTestDb();
		let selected = 0;
		for (let seed = 1; seed <= 60; seed++) {
			const next = random(seed * 31);
			const branch = generateBranch(seed, 50);
			const raw = convertEntriesToRawMessages(branch);
			const through = 5 + next(Math.max(1, raw.length - 5));
			const from = 1 + next(through);
			const { all, reduced } = await compareTagKeys(
				db,
				branch,
				(add) => {
					for (const message of raw)
						message.parts.forEach((part, index) => {
							const { type, callID } = part as { type: string; callID: string };
							if (next(3) === 0) return;
							if (type === "text") add(`${message.id}:p${index}`, null);
							// Tags name the calling message, or the result's when the
							// call was not in the request that tagged it.
							else if (message.role === "assistant" || next(6) === 0)
								add(callID, next(200) === 0 ? null : message.id);
						});
				},
				from,
				through,
			);
			expect(reduced).toEqual(all);
			selected += all.length;
		}
		expect(selected).toBeGreaterThan(300);
		closeQuietly(db);
	});

	test("reads only the new messages and older ones that still own an active tag", async () => {
		const db = createTestDb();
		const branch: Entry[] = Array.from({ length: 200 }, (_, index) => ({
			type: "message",
			id: `e${index}`,
			message: (index % 2
				? assistantMessage(`reply ${index}`, index)
				: userMessage(`prompt ${index}`, index)) as unknown as Message,
		}));
		const { all, reduced, reads } = await compareTagKeys(
			db,
			branch,
			(add) => {
				for (const index of [12, 180, 185, 195]) add(`e${index}:p0`, null);
			},
			181,
			190,
		);
		expect(reduced).toEqual(all);
		closeQuietly(db);
		// Ordinal n is entry n-1: the new range is e180-e189, and e12 is older.
		expect([...reads].sort()).toEqual(
			["e12", ...Array.from({ length: 10 }, (_, i) => `e${180 + i}`)].sort(),
		);
	});
});

describe("older tool tags a new summary drops", () => {
	const text = (index: number): Message => ({
		role: index % 2 ? "assistant" : "user",
		content: [{ type: "text", text: `text ${index}` }],
	});
	const call = (id: string): Message => ({
		role: "assistant",
		stopReason: "toolUse",
		content: [{ type: "toolCall", id, name: "read", arguments: {} }],
	});
	const result = (id: string): Message => ({
		role: "toolResult",
		toolCallId: id,
		toolName: "read",
		content: [{ type: "text", text: "out" }],
	});

	/** `older` between plain messages, then a summary of the last two messages. */
	async function select(
		older: readonly Message[],
		addTags: Parameters<typeof compareTagKeys>[2],
	) {
		const messages = [
			...[0, 1, 2, 3].map(text),
			...older,
			...[4, 5, 6, 7].map(text),
		];
		const branch: Entry[] = messages.map((message, index) => ({
			type: "message",
			id: `e${index}`,
			// Owners of a reused call id are told apart by time.
			timestamp: new Date(1_700_000_000_000 + index * 1000).toISOString(),
			message,
		}));
		const last = convertEntriesToRawMessages(branch).length;
		const db = createTestDb();
		try {
			const { all, reduced, reads } = await compareTagKeys(
				db,
				branch,
				addTags,
				last - 1,
				last,
			);
			const summarized = branch.slice(-2).map(({ id }) => id);
			return {
				all,
				reduced,
				olderReads: [...reads].filter((id) => !summarized.includes(id)).sort(),
			};
		} finally {
			closeQuietly(db);
		}
	}

	test("a tag that names no owner is found by its call id", async () => {
		const run = await select([call("c0"), result("c0")], (add) =>
			add("c0", null),
		);
		expect(run.all).toEqual([1]);
		expect(run.reduced).toEqual([1]);
	});

	test("the later call of a reused id is placed by its result alone", async () => {
		// e4 and e6 make the same call; e5 and e7 answer it. e4 is dropped already.
		const run = await select(
			[call("c0"), result("c0"), call("c0"), result("c0")],
			(add) => {
				add("c0", "e4", "dropped");
				add("c0", "e6");
			},
		);
		expect(run.all).toEqual([2]);
		expect(run.reduced).toEqual([2]);
		// The result is folded into the next prompt, e8.
		expect(run.olderReads).toEqual(["e6", "e7", "e8"]);
	});

	test("a reused call that was never answered is found by reading everything", async () => {
		// e6 was aborted without a result. Only the next call, e7, points back at
		// it, and e7 is dropped already, so nothing asks for its content.
		const run = await select(
			[call("c0"), result("c0"), call("c0"), call("c0"), result("c0")],
			(add) => {
				add("c0", "e4", "dropped");
				add("c0", "e6");
				add("c0", "e7", "dropped");
			},
		);
		expect(run.all).toEqual([2]);
		expect(run.reduced).toEqual([2]);
	});
});

describe("attributing the end of a run", () => {
	const session = "cold-run-end";
	const prompt = (index: number) => userMessage(`prompt ${index}`, index);
	const reply = (index: number) => assistantMessage(`reply ${index}`, index);
	const failed = assistantMessage("", 999, { stopReason: "error" });
	const note = {
		role: "custom",
		customType: "note",
		content: "a note",
		display: false,
		timestamp: 6,
	};
	const history: unknown[] = Array.from({ length: 41 }, (_, index) =>
		index === note.timestamp ? note : index % 2 ? reply(index) : prompt(index),
	);

	/** A pass over `kept` onward or everything, sent, then a late failed end. */
	async function lateEnd(options: {
		input: readonly unknown[];
		keptIndex?: number;
		change?: (branch: Entry[]) => void;
	}) {
		__setPiHarnessKindForTesting("omp");
		const entries: Entry[] = history.map((message, index) =>
			message === note
				? {
						...note,
						type: "custom_message",
						id: `e${index}`,
						timestamp: new Date(note.timestamp).toISOString(),
					}
				: { type: "message", id: `e${index}`, message: message as Message },
		);
		const disk = withDiskBodies(entries, options.keptIndex ?? 0);
		const branch = disk.entries;
		if (options.keptIndex !== undefined)
			branch.push({
				type: "compaction",
				id: "marker",
				firstKeptEntryId: `e${options.keptIndex}`,
			});
		const handlers = new Map<
			string,
			(event: unknown, ctx: unknown) => unknown
		>();
		const ctx = {
			...fakeContext(session),
			isIdle: () => false,
			sessionManager: { getSessionId: () => session, getBranch: () => branch },
			abort: () => {},
		};
		let managed: unknown[] = [];
		registerPiGuardedContext(
			{
				on: (name: string, handler: never) => handlers.set(name, handler),
				appendEntry() {},
			} as never,
			async (event) => {
				managed = structuredClone(event.messages);
				return { messages: event.messages };
			},
		);
		const emit = (name: string, event: unknown = {}) =>
			handlers.get(name)?.(event, ctx);
		const send = () =>
			emit("before_provider_request", {
				payload: { messages: structuredClone(managed) },
			});
		try {
			emit("agent_start");
			await emit("context", { messages: structuredClone(options.input) });
			send();
			options.change?.(branch);
			emit("agent_end", {
				messages: structuredClone([...options.input, failed]),
				willContinue: true,
			});
			send();
			return { resendBlocked: piBlockedDispatches(ctx), reads: disk.reads };
		} finally {
			clearPiContextReceipt(session);
		}
	}

	test("a request without the older messages reads none of them", async () => {
		const run = await lateEnd({ input: history.slice(30), keptIndex: 30 });
		expect(run.reads).toEqual([]);
		expect(run.resendBlocked).toBe(1);
	});

	test("a request that still holds them compares them by entry id, not content", async () => {
		const run = await lateEnd({ input: history, keptIndex: 30 });
		expect(run.resendBlocked).toBe(0);
		expect(run.reads).toEqual([]);
	});

	test("a different older entry or a changed kept message is still noticed", async () => {
		const replaced = await lateEnd({
			input: history,
			keptIndex: 30,
			change: (branch) => {
				branch[3] = { ...(branch[3] as Entry), id: "other" };
			},
		});
		expect(replaced.resendBlocked).toBe(1);
		const edited = await lateEnd({
			input: history,
			keptIndex: 30,
			change: (branch) => {
				branch[35] = {
					...(branch[35] as Entry),
					message: assistantMessage("edited", 35) as unknown as Message,
				};
			},
		});
		expect(edited.resendBlocked).toBe(1);
	});

	test("without a compaction every message is compared by content", async () => {
		const edited = await lateEnd({
			input: history,
			change: (branch) => {
				branch[3] = {
					...(branch[3] as Entry),
					message: assistantMessage("edited", 3) as unknown as Message,
				};
			},
		});
		expect(edited.resendBlocked).toBe(1);
		expect((await lateEnd({ input: history })).resendBlocked).toBe(0);
	});
});
