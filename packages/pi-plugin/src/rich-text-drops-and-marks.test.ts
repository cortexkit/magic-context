import { afterEach, expect, spyOn, test } from "bun:test";
import * as settledStore from "@magic-context/core/features/magic-context/pi-rich-text-settled-at";
import {
	getTagsBySession,
	queuePendingOp,
} from "@magic-context/core/features/magic-context/storage";
import {
	fixture,
	type Message,
	opus,
	runCleanups,
} from "./__tests__/kept-call-fixture";
import {
	contentText,
	hostText,
	hostView,
	type RichMessage,
} from "./__tests__/rich-text-host-view";
import { PI_RICH_TEXT_STATED_LIMITS } from "./__tests__/rich-text-stated-limits";
import * as recovery from "./provider-error-recovery-pi";
import {
	deletePiRichTextOfDroppedRows,
	settlePiRichTextRows,
	snapshotPiRichTextRows,
} from "./rich-text-rows-pi";
import {
	forgetPiRichTextSettleStateForTests,
	piRichTextReplayMarked,
} from "./rich-text-settle-time-pi";
import { assistantMessage, heavyReasoningUsage } from "./test-utils.test";

// Dropped rich rows, the marks that a request went out unsettled, and the
// limits that remain: each sequence through the real handler and the real
// request check (over the rows as Oh My Pi builds them from `richText`).

afterEach(runCleanups);

const OLD = Date.now() - 3_600_000;
const at = (offset: number) => OLD + offset;
const mention = (n: number) => ({
	type: "mention",
	url: `issue://${n}`,
	category: "vcs",
	label: `#${n}`,
});
const plainRich = (time: number): Message => ({
	role: "user",
	content: [{ type: "text", text: `ASK${time} see issue://${time} now` }],
	richText: [`ASK${time} see `, mention(time), " now"],
	timestamp: time,
});
const user = (time: number, text: string): Message => ({
	role: "user",
	content: [{ type: "text", text }],
	timestamp: time,
});
const reply = (time: number): Message =>
	assistantMessage(`ANSWER${time}`, time, {
		api: opus.api,
		provider: opus.provider,
		model: opus.id,
		usage: heavyReasoningUsage(),
		content: [
			{
				type: "thinking",
				thinking: `THINK${time}`,
				thinkingSignature: `sig${time}`,
			},
			{ type: "text", text: `ANSWER${time}` },
		],
	}) as Message;
const rowAt = (messages: Message[], timestamp: number) => {
	const row = messages.find((message) => message.timestamp === timestamp);
	if (!row) throw new Error(`missing row ${timestamp}`);
	return row as RichMessage;
};
const thinkingOf = (messages: Message[]) =>
	messages.flatMap((message) =>
		message.role === "assistant" && Array.isArray(message.content)
			? (message.content as { type: string; thinking?: string }[])
					.filter((part) => part.type === "thinking")
					.map((part) => part.thinking)
			: [],
	);
const withSideTurn = (messages: Message[], time: number): Message[] => [
	...messages,
	{
		role: "developer",
		attribution: "agent",
		timestamp: time,
		content:
			"<system-reminder>\nEphemeral side-channel turn; reuses current conversation context.\nTool catalog attached only to keep prompt cache warm; tools NOT available this turn.\nDo NOT emit tool calls; reply plain text only. Tool calls discarded without execution.\n</system-reminder>",
	},
	{
		role: "user",
		content: "side q",
		attribution: "agent",
		timestamp: time + 1,
	},
];
const bindingRejection = {
	role: "assistant",
	provider: opus.provider,
	model: opus.id,
	errorMessage:
		'400 invalid_request_error: messages.1.content.0: Invalid `signature` in `thinking` block. The block is bound to a different conversation. Remove the block, or set `thinking.block_binding.prefix_mismatch_behavior` to "drop_block". Content before this block differs from when it was created, first at `messages.0.content.0`.',
};
/** The request check's verdict on the request Oh My Pi would build from `out`. */
const accepted = async (f: ReturnType<typeof fixture>, out: Message[]) =>
	(await f.check(hostView(out))) !== undefined;
const dropAllMessageTags = async (
	f: ReturnType<typeof fixture>,
	session: string,
) => {
	for (const tag of getTagsBySession(f.db, session).filter(
		(row) => row.type === "message",
	))
		queuePendingOp(f.db, session, tag.tagNumber, "drop");
	await f.flush();
};
/** The row is sent as its placeholder: no rich copy, placeholder text. */
const sentAsPlaceholder = (row: RichMessage) => {
	expect(row.richText).toBeUndefined();
	expect(hostText(row)).toMatch(/^(?:§\d+§ )?\[dropped §\d+§\]/);
};

test("a rich list another writer changes after the pass snapshot cannot restore a dropped row", async () => {
	const session = "drops-midpass-rich-change";
	const original = [
		user(at(1), "DROP ME"),
		reply(at(2)),
		user(at(3), "LATEST"),
	];
	const f = fixture(session, original, opus, {}, true);
	await f.pass(0, original);
	await dropAllMessageTags(f, session);
	await f.pass(90, original);
	let live: Message | undefined;
	const resolveOrder = recovery.resolvePiBindingStripOrder;
	const order = spyOn(
		recovery,
		"resolvePiBindingStripOrder",
	).mockImplementation((args) => {
		// Another writer changes only the field the host reads, after the
		// snapshot and before the settle step: the row is then "saved".
		if (live && Array.isArray(live.richText))
			live.richText = [...live.richText, ""];
		return resolveOrder(args);
	});
	try {
		const rich = original.map((message, index) =>
			index === 0 ? { ...message, richText: ["DROP ME"] } : message,
		);
		const out = await f.pass(0, rich, opus, undefined, {
			idOf: (message) => {
				if (message.timestamp === at(1)) live = message;
				return `entry-${message.timestamp}`;
			},
		});
		sentAsPlaceholder(rowAt(out, at(1)));
		expect(JSON.stringify(hostView(out))).not.toContain("DROP ME");
		expect(await accepted(f, out)).toBe(true);
	} finally {
		order.mockRestore();
	}
});

test("ambiguous id-less rich rows do not restore text after a persisted drop", async () => {
	const session = "drops-shared-value";
	const duplicate = (text: string): Message => ({
		role: "user",
		content: [{ type: "text", text }],
		richText: ["DUPLICATED SECRET"],
		timestamp: at(21),
	});
	const messages = [
		plainRich(at(1)),
		reply(at(20)),
		duplicate("DUPLICATED SECRET"),
		duplicate(" DUPLICATED SECRET"),
		plainRich(at(31)),
	];
	const f = fixture(session, messages, opus, {}, true);
	const layout = {
		onBranch: (message: Message) => message.timestamp !== at(21),
	};
	await f.pass(0, messages, opus, undefined, layout);
	await dropAllMessageTags(f, session);
	const out = await f.pass(90, messages, opus, undefined, layout);
	const rows = out.filter((message) => message.timestamp === at(21));
	expect(rows).toHaveLength(2);
	for (const row of rows) sentAsPlaceholder(row as RichMessage);
	expect(JSON.stringify(hostView(out))).not.toContain("DUPLICATED SECRET");
	expect(await accepted(f, out)).toBe(true);
});

test("a failed first settle-time write sends a persisted drop as its placeholder, releases the thinking behind it and stores nothing", async () => {
	const session = "drops-failed-first-write";
	const original = [
		user(at(1), "DROP BEFORE T"),
		reply(at(2)),
		user(at(3), "LATEST"),
	];
	const f = fixture(session, original, opus, {}, true);
	await f.pass(0, original);
	await dropAllMessageTags(f, session);
	await f.pass(90, original);
	const write = spyOn(
		settledStore,
		"recordPiRichTextRowsSettledAt",
	).mockImplementation(() => false);
	try {
		const rich = original.map((message, index) =>
			index === 0 ? { ...message, richText: ["DROP BEFORE T"] } : message,
		);
		const out = await f.pass(0, rich);
		sentAsPlaceholder(rowAt(out, at(1)));
		// No T, and a row sent in another form than the host holds it: every
		// kept signed block is released, and the pass reports the rewrite.
		expect(thinkingOf(out)).toEqual([]);
		expect(
			settledStore.readPiRichTextRowsSettledAt(f.db, session),
		).toBeUndefined();
		expect(
			(f.results.at(-1) as unknown as { bustedThisPass: boolean })
				.bustedThisPass,
		).toBe(true);
		expect(await accepted(f, out)).toBe(true);
	} finally {
		write.mockRestore();
	}
});

test("an image message with no text of its own, once dropped, is sent as its placeholder", async () => {
	const session = "drops-empty-first-text";
	const png = { type: "image", mimeType: "image/png", data: "AAAA" };
	const image: Message = {
		role: "user",
		content: [{ type: "text", text: "" }, png],
		richText: [{ type: "image", n: 2, ref: 2, dims: { w: 1, h: 1 } }],
		timestamp: at(1),
	};
	const messages = [image, reply(at(2)), plainRich(at(3))];
	const f = fixture(session, messages, opus, {}, true);
	await f.pass(0, messages);
	const tag = getTagsBySession(f.db, session).find((row) =>
		row.messageId.startsWith(`entry-${at(1)}`),
	);
	expect(tag).toBeDefined();
	queuePendingOp(f.db, session, tag?.tagNumber as number, "drop");
	await f.flush();
	const out = await f.pass(90, messages);
	const row = rowAt(out, at(1));
	sentAsPlaceholder(row);
	expect(hostText(row)).not.toContain("<IMG");
	expect(await accepted(f, out)).toBe(true);
});

test("a first settle-time write whose confirmation read fails: the next side pass releases the thinking made behind the unsettled request", async () => {
	const session = "marks-unconfirmed-write";
	// The clock is the test's: T is the first pass's time, the answer is
	// stamped after it, and the side pass runs after the answer.
	let clock = Date.now();
	const now = spyOn(Date, "now").mockImplementation(() => clock);
	try {
		const f = fixture(session, [plainRich(at(1))], opus, {}, true);
		const prepare = f.db.prepare.bind(f.db);
		let inserted = false;
		const write = spyOn(f.db, "prepare").mockImplementation(((sql: string) => {
			const inRecord = (new Error().stack ?? "").includes(
				"recordPiRichTextRowsSettledAt",
			);
			if (inRecord && sql.includes("INSERT INTO schema_migrations_meta"))
				inserted = true;
			else if (
				inRecord &&
				inserted &&
				sql.includes("SELECT value FROM schema_migrations_meta")
			) {
				inserted = false;
				return {
					get: () => {
						throw new Error("confirmation read failed after the write");
					},
				};
			}
			return prepare(sql);
		}) as never);
		try {
			const main = await f.pass(0, [plainRich(at(1))]);
			expect(rowAt(main, at(1)).richText).toEqual(plainRich(at(1)).richText);
		} finally {
			write.mockRestore();
		}
		// The write did commit; the pass could not know.
		expect(settledStore.readPiRichTextRowsSettledAt(f.db, session)).toBe(clock);
		expect(piRichTextReplayMarked(f.db, session)).toBe(true);
		const stamp = clock + 500;
		clock += 1_000;
		const next = [plainRich(at(1)), reply(stamp), plainRich(stamp + 1)];
		const side = await f.pass(0, withSideTurn(next, stamp + 2));
		expect(thinkingOf(side)).not.toContain(`THINK${stamp}`);
		expect(await accepted(f, side)).toBe(true);
		// The next main pass moves T and releases it too.
		clock += 1_000;
		const after = await f.pass(0, next);
		expect(thinkingOf(after)).not.toContain(`THINK${stamp}`);
		expect(piRichTextReplayMarked(f.db, session)).toBe(false);
		expect(await accepted(f, after)).toBe(true);
	} finally {
		now.mockRestore();
	}
});

test("a rich-only late settlement of rows a pass could not tell apart reports changed bytes and releases the thinking made behind them", async () => {
	const session = "marks-late-settlement";
	const f = fixture(session, [plainRich(at(1))], opus, {}, true);
	expect(
		settledStore.recordPiRichTextRowsSettledAt(f.db, session, at(10)),
	).toBe(true);
	await f.pass(0, [plainRich(at(1))]);
	const dup = (text: string): Message => ({
		role: "user",
		content: [{ type: "text", text }],
		richText: ["DUP"],
		timestamp: at(21),
	});
	const idOf = (message: Message, index: number) =>
		message.timestamp === at(21)
			? `entry-dup-${index}`
			: `entry-${message.timestamp}`;
	const first = [plainRich(at(1)), reply(at(20)), dup("DUP"), dup(" DUP")];
	const left = await f.pass(0, first, opus, undefined, {
		onBranch: (message) => message.timestamp !== at(21),
		idOf,
	});
	for (const row of left.filter((message) => message.timestamp === at(21)))
		expect(row.richText).toEqual(["DUP"]);
	// The answer to that request was produced behind the rows as Oh My Pi
	// held them; the host now gives them entry ids, and they settle.
	const next = [...first, reply(at(30)), plainRich(at(31))];
	const settled = await f.pass(0, next, opus, undefined, { idOf });
	expect(
		settled
			.filter((message) => message.timestamp === at(21))
			.some((row) => !("richText" in row)),
	).toBe(true);
	expect(
		(f.results.at(-1) as unknown as { bustedThisPass: boolean }).bustedThisPass,
	).toBe(true);
	expect(thinkingOf(settled)).not.toContain(`THINK${at(30)}`);
	expect(await accepted(f, settled)).toBe(true);
});

// The consequence of each stated limit, as the person meets it: one request
// the provider rejects, then the next request goes out without the thinking.
async function rejectedOnceThenSent(
	f: ReturnType<typeof fixture>,
	session: string,
	messages: Message[],
	block: string,
	first: Message[],
) {
	expect(thinkingOf(first)).toContain(block);
	expect(
		recovery.handlePiProviderFailure({
			db: f.db,
			sessionId: session,
			message: bindingRejection,
		}),
	).toEqual({ kind: "thinking_binding", armed: true });
	const next = await f.pass(0, messages);
	expect(thinkingOf(next)).not.toContain(block);
	expect(await accepted(f, next)).toBe(true);
}

// A row another writer changes during the pass is sent as found, in the
// host's form; the answer's thinking is produced behind that form. Then the
// process changes (a restart, or another process already warm on the session)
// and the record of that form is gone: the next main pass settles the row and
// keeps the thinking.
async function hostFormThenNewProcess(session: string, restart: boolean) {
	const f = fixture(session, [plainRich(at(1))], opus, {}, true);
	let live: Message | undefined;
	const resolveOrder = recovery.resolvePiBindingStripOrder;
	const order = spyOn(
		recovery,
		"resolvePiBindingStripOrder",
	).mockImplementation((args) => {
		if (live && Array.isArray(live.richText))
			live.richText = [...live.richText, ""];
		return resolveOrder(args);
	});
	let first: Message[];
	try {
		first = await f.pass(0, [plainRich(at(1))], opus, undefined, {
			idOf: (message) => {
				if (message.timestamp === at(1)) live = message;
				return `entry-${message.timestamp}`;
			},
		});
	} finally {
		order.mockRestore();
	}
	expect(hostText(rowAt(first, at(1)))).not.toMatch(/^§\d+§ /);
	const stamp = Date.now() + 1_000;
	const messages = [plainRich(at(1)), reply(stamp), plainRich(stamp + 1)];
	if (restart) f.restart();
	forgetPiRichTextSettleStateForTests(f.db);
	const out = await f.pass(0, messages);
	expect(hostText(rowAt(out, at(1)))).toMatch(/^§\d+§ /);
	await rejectedOnceThenSent(f, session, messages, `THINK${stamp}`, out);
}

test(`stated limit (${PI_RICH_TEXT_STATED_LIMITS.warmProcess.name}): a row sent as the host holds it, then one rejected request in the other process, then the next goes out`, async () => {
	await hostFormThenNewProcess("limit-warm-process", false);
});

test(`stated limit (${PI_RICH_TEXT_STATED_LIMITS.restart.name}): a row sent as the host holds it before a restart, then one rejected request, then the next goes out`, async () => {
	await hostFormThenNewProcess("limit-restart", true);
});

test("a second warm process after a replay releases the replay's thinking on its first pass", async () => {
	const session = "warm-process-after-replay";
	const f = fixture(session, [plainRich(at(1))], opus, {}, true);
	expect(
		settledStore.recordPiRichTextRowsSettledAt(f.db, session, at(10)),
	).toBe(true);
	await f.pass(0, [plainRich(at(1))]);
	let messages = [plainRich(at(1)), reply(at(20)), plainRich(at(21))];
	await f.pass(0, messages);
	messages = [...messages, reply(at(30)), plainRich(at(31))];
	f.failNextAfterPipeline();
	const replay = await f.pass(0, messages);
	expect(rowAt(replay, at(31)).richText).toEqual(plainRich(at(31)).richText);
	messages = [...messages, reply(at(40)), plainRich(at(41))];
	// The other process has the stored settle time but not the replay mark. It
	// sends the replayed row as the replay did (unchanged), and with no record
	// of forms yet that counts as a change, so the thinking goes.
	forgetPiRichTextSettleStateForTests(f.db);
	const out = await f.pass(0, messages);
	expect(thinkingOf(out)).not.toContain(`THINK${at(40)}`);
	expect(await accepted(f, out)).toBe(true);
});

test("a replayed request sends a dropped rich row as its placeholder", async () => {
	const session = "drops-in-replay";
	const original = [
		user(at(1), "DROP IN REPLAY"),
		reply(at(2)),
		user(at(3), "LATEST"),
	];
	const rich = original.map((message) =>
		message.role === "user"
			? { ...message, richText: [contentText(message)] }
			: message,
	);
	const f = fixture(session, rich, opus, {}, true);
	// No settle time can be stored, so the saved request holds the rows as the
	// host made them.
	const write = spyOn(
		settledStore,
		"recordPiRichTextRowsSettledAt",
	).mockImplementation(() => false);
	try {
		const first = await f.pass(0, rich);
		expect(rowAt(first, at(1)).richText).toEqual(["DROP IN REPLAY"]);
		await dropAllMessageTags(f, session);
		// The pass fails after the drop was stored; the saved request is sent
		// again with the stored drop applied.
		f.failNextAfterPipeline();
		const replay = await f.pass(90, rich);
		sentAsPlaceholder(rowAt(replay, at(1)));
		expect(JSON.stringify(hostView(replay))).not.toContain("DROP IN REPLAY");
	} finally {
		write.mockRestore();
	}
});

test("the first settle after a pass that stored the settle time but was refused still reports the rewrite", async () => {
	const session = "marks-refused-first-settle";
	const messages = [plainRich(at(1)), reply(at(2)), plainRich(at(3))];
	const f = fixture(session, messages, opus, {}, true);
	// With no saved request yet, a failed pass is refused: nothing is sent.
	f.failNextAfterPipeline();
	await expect(f.pass(0, messages)).rejects.toThrow();
	expect(settledStore.readPiRichTextRowsSettledAt(f.db, session)).toBeDefined();
	await f.pass(0, messages);
	expect(
		(f.results.at(-1) as unknown as { bustedThisPass: boolean }).bustedThisPass,
	).toBe(true);
});

// --- A row that goes back to the host's form ------------------------------

async function rowBackToHostForm(session: string, restart: boolean) {
	const f = fixture(session, [plainRich(at(1))], opus, {}, true);
	expect(
		settledStore.recordPiRichTextRowsSettledAt(f.db, session, at(10)),
	).toBe(true);
	const messages = [plainRich(at(1)), reply(at(20)), plainRich(at(21))];
	await f.pass(0, [plainRich(at(1))]);
	const settled = await f.pass(0, messages);
	// The answer's thinking (at(20), after the stored settle time at(10))
	// stands behind the settled row.
	expect(thinkingOf(settled)).toEqual([`THINK${at(20)}`]);
	expect(hostText(rowAt(settled, at(1)))).toMatch(/^§\d+§ /);
	if (restart) {
		f.restart();
		forgetPiRichTextSettleStateForTests(f.db);
	}
	let live: Message | undefined;
	const resolveOrder = recovery.resolvePiBindingStripOrder;
	const order = spyOn(
		recovery,
		"resolvePiBindingStripOrder",
	).mockImplementation((args) => {
		if (live && Array.isArray(live.richText))
			live.richText = [...live.richText, ""];
		return resolveOrder(args);
	});
	try {
		const out = await f.pass(0, messages, opus, undefined, {
			idOf: (message) => {
				if (message.timestamp === at(1)) live = message;
				return `entry-${message.timestamp}`;
			},
		});
		// Another writer changed the row during the pass: it goes out as found,
		// in the host's form, so the thinking made behind its settled form goes.
		expect(hostText(rowAt(out, at(1)))).not.toMatch(/^§\d+§ /);
		expect(thinkingOf(out)).toEqual([]);
		expect(
			(f.results.at(-1) as unknown as { bustedThisPass: boolean })
				.bustedThisPass,
		).toBe(true);
		expect(await accepted(f, out)).toBe(true);
	} finally {
		order.mockRestore();
	}
}

test("a settled row sent back in the host's form releases the thinking made behind it", async () => {
	await rowBackToHostForm("forms-back-to-host", false);
});

test("the same on the first pass after a restart, with no record of the rows' forms", async () => {
	await rowBackToHostForm("forms-back-to-host-restart", true);
});

// --- The settle step's own answers ----------------------------------------

const settleOnce = (
	snapshotMessages: Message[],
	messages: Message[],
	ids: (string | undefined)[],
) => {
	const snapshot = snapshotPiRichTextRows(snapshotMessages, ids);
	if (!snapshot) throw new Error("no rich rows");
	const reasons: string[] = [];
	const result = settlePiRichTextRows({
		messages,
		entryIds: ids,
		snapshot,
		report: (reason) => reasons.push(reason),
	});
	return { result, reasons };
};

test("a list another writer changed during the pass is sent as found, counted with the rows sent as the host made them, and not logged as left", () => {
	const row = plainRich(at(1));
	const changed = {
		...structuredClone(row),
		richText: [...(row.richText as unknown[]), ""],
	};
	const { result, reasons } = settleOnce([row], [changed], ["entry-1"]);
	expect(changed.richText).toEqual([...(row.richText as unknown[]), ""]);
	expect(reasons).toEqual([]);
	expect(result.left).toBe(0);
	expect(result.leftKeys).toContain("entry-1");
	expect(result.changed).toBe(false);
});

test("an empty list with content is deleted and reported as a change of the row the host sends", () => {
	const row: Message = {
		role: "user",
		content: [{ type: "text", text: "TEXT" }],
		richText: [],
		timestamp: at(1),
	};
	const { result } = settleOnce([row], [structuredClone(row)], ["entry-1"]);
	expect(result.changed).toBe(true);
	expect(result.changedKeys).toContain("entry-1");
});

test("a dropped rich row is named among the changed rows, by entry id and by its value", () => {
	const row: Message = {
		...plainRich(at(1)),
		content: [{ type: "text", text: "§1§ [dropped §1§]" }],
	};
	const keys = deletePiRichTextOfDroppedRows([row], ["entry-1"]).keys;
	expect(row.richText).toBeUndefined();
	expect(keys[0]).toBe("entry-1");
	expect(keys).toHaveLength(2);
	// A plain copy that only quotes a placeholder inside longer text is not a
	// drop: the row is dropped only when its plain copy is the placeholder.
	const typed: Message = {
		role: "user",
		content: [{ type: "text", text: "[dropped §1§] is what I saw" }],
		richText: ["[dropped §1§] is what I saw"],
		timestamp: at(2),
	};
	expect(deletePiRichTextOfDroppedRows([typed])).toEqual({ rows: 0, keys: [] });
	expect(typed.richText).toBeDefined();
	// The settle step reports the same change when it meets the drop itself.
	const dropped: Message = {
		...plainRich(at(3)),
		content: [{ type: "text", text: "§3§ [dropped §3§]" }],
	};
	const { result } = settleOnce([plainRich(at(3))], [dropped], ["entry-3"]);
	expect(result.changed).toBe(true);
	expect(result.changedKeys).toContain("entry-3");
	expect(dropped.richText).toBeUndefined();
});

test("two id-less rows with one value and the same text are both settled", () => {
	const row = (): Message => ({
		role: "user",
		content: [{ type: "text", text: "SAME issue://9" }],
		richText: ["SAME ", mention(9)],
		timestamp: at(1),
	});
	const input = [row(), row()];
	const out = input.map((message) => {
		const copy = structuredClone(message);
		(copy.content as { text: string }[])[0].text = `§1§ ${contentText(copy)}`;
		return copy;
	});
	const { result, reasons } = settleOnce(input, out, [undefined, undefined]);
	expect(reasons).toEqual([]);
	expect(result.deleted).toBe(2);
	for (const message of out) expect("richText" in message).toBe(false);
});

test("a row is dropped only when its plain copy is the placeholder for its own tag number", () => {
	const row = (text: string): Message => ({
		role: "user",
		content: [
			{ type: "text", text },
			{ type: "image", data: "AAAA" },
		],
		richText: [text, { type: "image", n: 1, ref: 1 }],
		timestamp: at(9),
	});
	const dropped = (message: Message, own?: number[]) =>
		deletePiRichTextOfDroppedRows(
			[message],
			[],
			own ? () => new Set(own) : undefined,
		).rows === 1;
	// The tag label names the row's own number.
	expect(dropped(row("§3§ [dropped §3§]"))).toBe(true);
	expect(dropped(row("§3§ [dropped §5§]"))).toBe(false);
	// Without a label, the store's tags of the row name it when known.
	expect(dropped(row("[dropped §5§]"), [7])).toBe(false);
	expect(dropped(row("[dropped §5§]"), [5])).toBe(true);
	expect(dropped(row("[dropped §5§]"))).toBe(true);
	// A placeholder quoted inside longer text, or followed by more, is not one.
	expect(dropped(row("Example: [dropped §5§], then more"))).toBe(false);
	expect(dropped(row("§5§ [dropped §5§] and more"))).toBe(false);
});
