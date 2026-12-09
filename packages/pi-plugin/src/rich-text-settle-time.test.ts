import { Database as NativeDatabase } from "bun:sqlite";
import { afterEach, describe, expect, spyOn, test } from "bun:test";
import { mkdirSync } from "node:fs";
import { join } from "node:path";
import * as settledStore from "@magic-context/core/features/magic-context/pi-rich-text-settled-at";
import {
	clearPersistedLkgSlot,
	loadPersistedLkgSlot,
} from "@magic-context/core/hooks/magic-context/lkg-persist";
import { dropSlot } from "@magic-context/core/hooks/magic-context/lkg-slot";
import { observeSqliteBusy } from "@magic-context/core/shared/sqlite-busy-test-support";
import { createTestTempDir } from "@magic-context/core/shared/test-temp-dir";
import {
	codex,
	fixture,
	type Message,
	type Model,
	opus,
	runCleanups,
} from "./__tests__/kept-call-fixture";
import * as nativeReplay from "./native-replay-pi";
import * as servedIdentities from "./pi-served-identities";
import * as recovery from "./provider-error-recovery-pi";
import {
	piRichTextFirstUnvouched,
	releasePiRichTextFirstPass,
} from "./rich-text-first-pass-pi";
import { finishPiRichTextRows } from "./rich-text-release-pi";
import { snapshotPiRichTextRows } from "./rich-text-rows-pi";
import {
	piRichTextRowBytesKeys,
	piRichTextRowDigest,
} from "./rich-text-sent-bytes-pi";
import * as settleTime from "./rich-text-settle-time-pi";
import {
	forgetPiRichTextSettleStateForTests,
	notePiRichTextRowBytes,
	piRichTextReplayMarked,
	piRichTextRowBytesChanged,
	piRichTextSettleWriteFailureLine,
} from "./rich-text-settle-time-pi";
import { getPiLastServedArray } from "./served-array-ledger";
import { assistantMessage, heavyReasoningUsage } from "./test-utils.test";

// When a pass settles rich-text user rows and the session's settle time T
// (rich-text-settle-time-pi.ts): T is stored before the first settle, a replay
// moves it, and the pass that first settles after unsettled requests reports
// that the bytes it sends changed.

afterEach(runCleanups);

const OLD = Date.now() - 3_600_000;
const at = (offset: number) => OLD + offset;
const mention = (n: number) => ({
	type: "mention",
	url: `issue://${n}`,
	category: "vcs",
	label: `#${n}`,
});
const png = { type: "image", mimeType: "image/png", data: "AAAA" };
const imageAtom = { type: "image", n: 1, ref: 1, dims: { w: 640, h: 480 } };
const plainRich = (time: number): Message => ({
	role: "user",
	content: [{ type: "text", text: `ASK${time} see issue://${time} now` }],
	richText: [`ASK${time} see `, mention(time), " now"],
	timestamp: time,
});
const reply = (time: number, model: Model = opus, thinking = true): Message =>
	assistantMessage(`ANSWER${time}`, time, {
		api: model.api,
		provider: model.provider,
		model: model.id,
		...(thinking
			? {
					usage: heavyReasoningUsage(),
					content: [
						{
							type: "thinking",
							thinking: `THINK${time}`,
							thinkingSignature: `sig${time}`,
						},
						{ type: "text", text: `ANSWER${time}` },
					],
				}
			: {}),
	}) as Message;
const withoutRichText = (messages: Message[]) =>
	messages.map(({ richText: _richText, ...rest }) => rest);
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
const rowAt = (messages: Message[], timestamp: number) => {
	const row = messages.find((message) => message.timestamp === timestamp);
	if (!row) throw new Error(`missing row ${timestamp}`);
	return row;
};
const textOf = (message: Message) =>
	typeof message.content === "string"
		? message.content
		: (message.content as { type: string; text?: string }[])
				.filter((part) => part.type === "text")
				.map((part) => part.text)
				.join("");
const thinkingOf = (messages: Message[]) =>
	messages.flatMap((message) =>
		message.role === "assistant" && Array.isArray(message.content)
			? (message.content as { type: string; thinking?: string }[])
					.filter((part) => part.type === "thinking")
					.map((part) => part.thinking)
			: [],
	);
const settledAt = (f: ReturnType<typeof fixture>, session: string) =>
	settledStore.readPiRichTextRowsSettledAt(f.db, session);
const releases = (order: ReturnType<typeof spyOn>) =>
	order.mock.calls.map(
		(call) =>
			(call[0] as { releasesAllThinking?: boolean }).releasesAllThinking ===
			true,
	);
const bindingRejection = {
	role: "assistant",
	provider: opus.provider,
	model: opus.id,
	errorMessage:
		'400 invalid_request_error: messages.1.content.0: Invalid `signature` in `thinking` block. The block is bound to a different conversation. Remove the block, or set `thinking.block_binding.prefix_mismatch_behavior` to "drop_block". Content before this block differs from when it was created, first at `messages.0.content.0`.',
};
const isHostForm = (row: Message, time: number) =>
	JSON.stringify(row.richText) === JSON.stringify(plainRich(time).richText);
const isSettled = (row: Message) =>
	!("richText" in row) && /^§\d+§ ASK/.test(textOf(row));

// A session whose T is stored at at(10), with one served turn behind settled
// rows (its thinking, at(20), is kept), then a pass that fails and serves a
// replay: the replay's newest row goes out in the host's form, and the turn
// answered behind it carries thinking stamped at(40), after T.
async function replayAfterT(session: string) {
	const f = fixture(session, [plainRich(at(1))], opus, {}, true);
	expect(
		settledStore.recordPiRichTextRowsSettledAt(f.db, session, at(10)),
	).toBe(true);
	await f.pass(0, [plainRich(at(1))]);
	let messages = [plainRich(at(1)), reply(at(20)), plainRich(at(21))];
	const served = await f.pass(0, messages);
	expect(thinkingOf(served)).toEqual([`THINK${at(20)}`]);
	expect(isSettled(rowAt(served, at(21)))).toBe(true);
	messages = [...messages, reply(at(30)), plainRich(at(31))];
	f.failNextAfterPipeline();
	const replayed = await f.pass(0, messages);
	expect(isHostForm(rowAt(replayed, at(31)), at(31))).toBe(true);
	expect(piRichTextReplayMarked(f.db, session)).toBe(true);
	messages = [...messages, reply(at(40)), plainRich(at(41))];
	return { f, messages };
}

describe("T is stored before the first settle (a failed write settles nothing)", () => {
	// The main pass's T write fails. The main pass now
	// leaves every rich row as the host holds it, so the side pass that follows
	// (no T) sends the same rows and the new signature stands behind the bytes
	// it was made for.
	const scenario = async (session: string, restart: boolean) => {
		const messages = [plainRich(at(1)), reply(at(2)), plainRich(at(3))];
		const f = fixture(session, messages, opus, {}, true);
		await f.pass(0, withoutRichText(messages.slice(0, 1)));
		await f.pass(0, withoutRichText(messages));
		const write = spyOn(
			settledStore,
			"recordPiRichTextRowsSettledAt",
		).mockImplementation(() => false);
		try {
			const main = await f.pass(0, messages);
			expect(isHostForm(rowAt(main, at(1)), at(1))).toBe(true);
			expect(settledAt(f, session)).toBeUndefined();
			const newStamp = Date.now() + 1_000;
			const next = [...messages, reply(newStamp), plainRich(newStamp + 1)];
			if (restart) {
				f.restart();
				forgetPiRichTextSettleStateForTests(f.db);
			}
			const side = await f.pass(0, withSideTurn(next, newStamp + 2));
			expect(thinkingOf(side)).toContain(`THINK${newStamp}`);
			expect(rowAt(side, at(1))).toEqual(rowAt(main, at(1)));
		} finally {
			write.mockRestore();
		}
	};

	test("a side pass after a failed T write does not revert rows in front of new signed thinking", async () => {
		await scenario("rich-t-fail-side", false);
	});

	test("the same with a restart between the main and the side pass", async () => {
		await scenario("rich-t-fail-side-restart", true);
	});

	test("a store locked by another connection: the pass leaves the rows and releases nothing; the next pass stores T, settles and releases", async () => {
		const { dir, cleanup } = createTestTempDir("mc-rich-t-lock-");
		const path = join(dir, "context.db");
		mkdirSync(dir, { recursive: true });
		let armed = false;
		let holder: NativeDatabase | undefined;
		const busy: string[] = [];
		// The T write meets a real lock: when it is attempted, another
		// connection takes the write lock; the write gets SQLITE_BUSY and the
		// lock is released again.
		const spy = observeSqliteBusy(
			(sql, method) =>
				armed &&
				method === "run" &&
				sql.includes("schema_migrations_meta") &&
				sql.includes("DO NOTHING") &&
				// Only the settle-time write; other writes of the pass go through.
				(new Error().stack ?? "").includes("decidePiRichTextSettle"),
			() => {
				holder = new NativeDatabase(path);
				holder.exec("BEGIN IMMEDIATE");
			},
			(_timeout, sql) => {
				busy.push(sql);
				holder?.exec("ROLLBACK");
				holder?.close();
				holder = undefined;
			},
		);
		try {
			const session = "rich-t-locked";
			const messages = [plainRich(at(1)), reply(at(2)), plainRich(at(3))];
			const f = fixture(session, messages, opus, {}, true, path);
			await olderBuildPass(f, messages.slice(0, 1));
			expect(thinkingOf(await olderBuildPass(f, messages))).toEqual([
				`THINK${at(2)}`,
			]);
			armed = true;
			const locked = await f.pass(0, messages);
			armed = false;
			// The store's writer routing retries a busy write before it gives up,
			// so the one T write can meet the lock more than once.
			expect(busy.length).toBeGreaterThanOrEqual(1);
			expect(settledAt(f, session)).toBeUndefined();
			// The warning was written for this session (once).
			expect(piRichTextSettleWriteFailureLine(session, "x")).toBeUndefined();
			for (const time of [at(1), at(3)])
				expect(isHostForm(rowAt(locked, time), time)).toBe(true);
			expect(thinkingOf(locked)).toEqual([`THINK${at(2)}`]);
			const next = await f.pass(0, messages);
			expect(settledAt(f, session)).toBeDefined();
			expect(isSettled(rowAt(next, at(1)))).toBe(true);
			expect(thinkingOf(next)).toEqual([]);
		} finally {
			armed = false;
			spy.restore();
			holder?.close();
			cleanup();
		}
	});
});

describe("a replay moves T", () => {
	test("the next main pass moves T and releases the replayed turn's thinking; the request check accepts", async () => {
		const session = "rich-replay-move";
		const { f, messages } = await replayAfterT(session);
		const order = spyOn(recovery, "resolvePiBindingStripOrder");
		try {
			const next = await f.pass(0, messages);
			expect(settledAt(f, session)).toBeGreaterThan(at(10));
			expect(piRichTextReplayMarked(f.db, session)).toBe(false);
			expect(thinkingOf(next)).toEqual([]);
			expect(releases(order)).toEqual([true]);
			expect(isSettled(rowAt(next, at(31)))).toBe(true);
			expect(await f.check(next)).toBeDefined();
		} finally {
			order.mockRestore();
		}
	});

	test("a failed move settles and releases as if T were now, writes nothing and keeps the mark; a later move clears it", async () => {
		const session = "rich-replay-move-fails";
		const { f, messages } = await replayAfterT(session);
		const move = spyOn(
			settledStore,
			"movePiRichTextRowsSettledAt",
		).mockImplementation(() => false);
		let turn = messages;
		try {
			for (const offset of [50, 60]) {
				const out = await f.pass(0, turn);
				expect(settledAt(f, session)).toBe(at(10));
				expect(piRichTextReplayMarked(f.db, session)).toBe(true);
				expect(thinkingOf(out)).toEqual([]);
				for (const time of [at(1), at(21), at(31), at(41)])
					expect(isSettled(rowAt(out, time))).toBe(true);
				expect(await f.check(out)).toBeDefined();
				turn = [...turn, reply(at(offset)), plainRich(at(offset + 1))];
			}
		} finally {
			move.mockRestore();
		}
		await f.pass(0, turn);
		const moved = settledAt(f, session) as number;
		expect(moved).toBeGreaterThan(at(10));
		expect(piRichTextReplayMarked(f.db, session)).toBe(false);
		const later = moved + 1_000;
		const after = await f.pass(0, [
			...turn,
			reply(later),
			plainRich(later + 1),
		]);
		expect(thinkingOf(after)).toEqual([`THINK${later}`]);
	});

	test("two replays in a row: each pass that settles moves T again", async () => {
		const session = "rich-replay-twice";
		const { f, messages } = await replayAfterT(session);
		// This pass moves T at its start, then fails and serves another replay.
		f.failNextAfterPipeline();
		const second = await f.pass(0, messages);
		expect(isHostForm(rowAt(second, at(41)), at(41))).toBe(true);
		const firstMove = settledAt(f, session) as number;
		expect(firstMove).toBeGreaterThan(at(10));
		expect(piRichTextReplayMarked(f.db, session)).toBe(true);
		const next = await f.pass(0, [
			...messages,
			reply(at(50)),
			plainRich(at(51)),
		]);
		expect(settledAt(f, session)).toBeGreaterThanOrEqual(firstMove);
		expect(piRichTextReplayMarked(f.db, session)).toBe(false);
		expect(thinkingOf(next)).toEqual([]);
		expect(await f.check(next)).toBeDefined();
	});

	test("a replay before any T has nothing to move: the first settle writes T", async () => {
		const session = "rich-replay-before-t";
		const messages = [plainRich(at(1)), reply(at(2)), plainRich(at(3))];
		const f = fixture(session, messages, opus, {}, true);
		const write = spyOn(
			settledStore,
			"recordPiRichTextRowsSettledAt",
		).mockImplementation(() => false);
		try {
			await f.pass(0, messages.slice(0, 1));
			await f.pass(0, messages);
			f.failNextAfterPipeline();
			const replayed = await f.pass(0, messages);
			expect(isHostForm(rowAt(replayed, at(3)), at(3))).toBe(true);
		} finally {
			write.mockRestore();
		}
		expect(settledAt(f, session)).toBeUndefined();
		expect(piRichTextReplayMarked(f.db, session)).toBe(true);
		const move = spyOn(settledStore, "movePiRichTextRowsSettledAt");
		try {
			const next = await f.pass(0, messages);
			expect(move).not.toHaveBeenCalled();
			expect(settledAt(f, session)).toBeDefined();
			expect(piRichTextReplayMarked(f.db, session)).toBe(false);
			expect(isSettled(rowAt(next, at(1)))).toBe(true);
			expect(thinkingOf(next)).toEqual([]);
		} finally {
			move.mockRestore();
		}
	});

	test("a side pass with the mark set settles and releases as the move will, writes nothing; the main pass then moves T", async () => {
		const session = "rich-replay-side";
		const { f, messages } = await replayAfterT(session);
		const side = await f.pass(0, withSideTurn(messages, at(42)));
		expect(settledAt(f, session)).toBe(at(10));
		expect(piRichTextReplayMarked(f.db, session)).toBe(true);
		expect(thinkingOf(side)).toEqual([]);
		for (const time of [at(1), at(21), at(31), at(41)])
			expect("richText" in rowAt(side, time)).toBe(false);
		const main = await f.pass(0, messages);
		expect(settledAt(f, session)).toBeGreaterThan(at(10));
		expect(piRichTextReplayMarked(f.db, session)).toBe(false);
		// The thinking produced behind the replay's unsettled row is gone; the
		// earlier turns' thinking, signed behind rows that stayed settled, may be
		// sent again as the session last sent it.
		expect(thinkingOf(main)).not.toContain(`THINK${at(40)}`);
		expect("richText" in rowAt(main, at(31))).toBe(false);
		expect(await f.check(main)).toBeDefined();
	});
});

// A restart loses the replay mark and the record of sent bytes. The first
// pass after it, main or side, has no record of its own and compares the
// request it is about to send with the saved request: the replayed turn's
// reply was produced behind a resent request that was not captured, so its
// thinking is not vouched for and is removed in that pass.
describe("the replay mark across a restart", () => {
	test("main pass: T is not moved, and the first pass after the restart keeps no old signed thinking", async () => {
		const session = "rich-replay-restart";
		const { f, messages } = await replayAfterT(session);
		f.restart();
		forgetPiRichTextSettleStateForTests(f.db);
		const out = await f.pass(0, messages);
		expect(settledAt(f, session)).toBe(at(10));
		expect(isSettled(rowAt(out, at(31)))).toBe(true);
		expect(thinkingOf(out)).toEqual([]);
		expect(await f.check(out)).toBeDefined();
	});

	// This sequence was a stated limit (the side pass kept the thinking and
	// the provider could reject that one request) until the first pass of a
	// process compared with the saved request; the limit is withdrawn.
	test("a side pass first after the restart removes the replayed turn's thinking for its own request", async () => {
		const session = "rich-replay-restart-side";
		const { f, messages } = await replayAfterT(session);
		f.restart();
		forgetPiRichTextSettleStateForTests(f.db);
		const side = await f.pass(0, withSideTurn(messages, at(42)));
		expect(settledAt(f, session)).toBe(at(10));
		expect("richText" in rowAt(side, at(31))).toBe(false);
		expect(thinkingOf(side)).not.toContain(`THINK${at(40)}`);
		const main = await f.pass(0, messages);
		expect(thinkingOf(main)).not.toContain(`THINK${at(40)}`);
		expect(await f.check(main)).toBeDefined();
	});
});

describe("a pass that changes only rich rows changes bytes", () => {
	test("a main pass that changes only rich rows reports a cache bust", async () => {
		const session = "rich-only-bust";
		const messages = [plainRich(1), reply(2, codex, false), plainRich(3)];
		const f = fixture(session, messages, codex, {}, true);
		await f.pass(0, withSideTurn(messages, 4));
		expect(settledAt(f, session)).toBeUndefined();
		const main = await f.pass(0, messages);
		const result = f.results.at(-1) as unknown as { bustedThisPass: boolean };
		expect(getPiLastServedArray(session)).toBe(JSON.stringify(main));
		expect(loadPersistedLkgSlot(f.db, session)?.jsonPrefix).toBe(
			JSON.stringify(main),
		);
		expect(isSettled(rowAt(main, 1))).toBe(true);
		expect(result.bustedThisPass).toBe(true);
		// The next pass sends the same settled rows: no change.
		await f.pass(0, messages);
		expect(
			(f.results.at(-1) as unknown as { bustedThisPass: boolean })
				.bustedThisPass,
		).toBe(false);
	});

	test("when the new capture fails after a rich-only change, the older request is not replayed", async () => {
		const session = "rich-only-capture-fails";
		const messages = [plainRich(1), reply(2, codex, false), plainRich(3)];
		const f = fixture(session, messages, codex, {}, true);
		// A request captured while the rows went out in the host's form (an
		// older build, which wrote no T).
		await f.pass(0, withoutRichText(messages.slice(0, 2)));
		const write = spyOn(
			settledStore,
			"recordPiRichTextRowsSettledAt",
		).mockImplementation(() => false);
		try {
			const unsettled = await f.pass(0, messages);
			expect(isHostForm(rowAt(unsettled, 1), 1)).toBe(true);
		} finally {
			write.mockRestore();
		}
		const publish = spyOn(
			servedIdentities,
			"publishPiServedNumbers",
		).mockImplementation(() => {
			throw new Error("capture failed");
		});
		try {
			const main = await f.pass(0, messages).catch(() => undefined);
			if (main) expect(isSettled(rowAt(main, 1))).toBe(true);
		} finally {
			publish.mockRestore();
		}
		f.failNextAfterPipeline();
		const after = await f.pass(0, messages).catch(() => undefined);
		if (after) expect(isHostForm(rowAt(after, 1), 1)).toBe(false);
	});
});

// Two rich rows without an entry id that share one timestamp and rich text
// but differ in content cannot be told apart, so the pass leaves both as the
// host made them. When a later pass can tell them apart (their ids align) it
// settles them in front of thinking produced behind their host form, stamped
// after T: that thinking is kept, the provider can reject that one request,
// and the thinking-binding recovery releases it on the next pass.
test("rows left alone for a shared value and settled later release the thinking made behind them", async () => {
	const session = "rich-shared-value";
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
	const next = [...first, reply(at(30)), plainRich(at(31))];
	const kept = await f.pass(0, next, opus, undefined, { idOf });
	const settledRows = kept.filter((message) => message.timestamp === at(21));
	expect(settledRows.some((row) => !("richText" in row))).toBe(true);
	// The rows changed form since the request that produced the thinking (the
	// session remembers they were sent as the host made them), so the thinking
	// is released in the same pass; no provider rejection is needed.
	expect(thinkingOf(kept)).not.toContain(`THINK${at(30)}`);
});

describe("the side-release end-order record", () => {
	test("a side pass that releases records the end strip order", async () => {
		const session = "rich-side-release-order";
		const f = fixture(session, [plainRich(Date.now())], opus, {}, true);
		await f.pass();
		expect(settledAt(f, session)).toBeDefined();
		const messages = [plainRich(at(1)), reply(at(2)), plainRich(at(3))];
		const record = spyOn(recovery, "recordPiBindingStripEndOrder");
		try {
			const side = await f.pass(0, withSideTurn(messages, at(4)));
			expect(thinkingOf(side)).toEqual([]);
			expect(record.mock.calls.map((call) => call[1])).toEqual([session]);
		} finally {
			record.mockRestore();
		}
	});
});

describe("compaction off", () => {
	const imageRich = (time: number): Message => ({
		role: "user",
		content: [{ type: "text", text: `LOOK${time} at  please` }, png],
		richText: [`LOOK${time} at `, imageAtom, " please"],
		timestamp: time,
	});
	const forms = (time: number): Message[] => [
		plainRich(time),
		imageRich(time + 1),
		{
			role: "user",
			content: [{ type: "text", text: `PASTE${time} body` }],
			richText: [
				`PASTE${time} `,
				{ type: "paste", ref: 2, wrapped: true, text: "body" },
			],
			timestamp: time + 2,
		},
		{
			role: "user",
			content: [{ type: "text", text: ` MISMATCH${time}` }],
			richText: `MISMATCH${time}`,
			timestamp: time + 3,
			steering: true,
		},
		{
			role: "user",
			content: [{ type: "text", text: `SECRET${time} name` }],
			richText: [`SECRET${time} `, { type: "secret", id: "made-up-name" }],
			timestamp: time + 4,
		},
	];

	test("no lane changes a user message: rows go out exactly as the host holds them, main and side, and no T", async () => {
		const session = "rich-compaction-off-identity";
		const messages = [
			...forms(at(1)),
			reply(at(10), opus, true),
			...forms(at(20)),
		];
		const f = fixture(session, messages, opus, { compactionOff: true }, true);
		const users = (out: Message[]) =>
			out.filter(
				(message) =>
					message.role === "user" &&
					messages.some((input) => input.timestamp === message.timestamp),
			);
		const inputs = messages.filter((message) => message.role === "user");
		for (const input of [messages, withSideTurn(messages, at(30)), messages]) {
			const out = await f.pass(0, input);
			expect(JSON.stringify(users(out))).toBe(JSON.stringify(inputs));
		}
		expect(settledAt(f, session)).toBeUndefined();
	});
});

describe("the record of the bytes each rich row was last sent with", () => {
	test("the record of sent bytes counts content and attachments", () => {
		const db = {} as never;
		const session = "rich-bytes-record";
		const row = (data: string, dims: number): Message => ({
			role: "user",
			timestamp: at(1),
			content: [
				{ type: "text", text: "look" },
				{ type: "image", data },
			],
			richText: ["look", { ...imageAtom, dims: { w: dims, h: dims } }],
		});
		const bytes = (message: Message) => [
			{
				key: piRichTextRowBytesKeys([message]).get(0) as string,
				digest: piRichTextRowDigest(message),
			},
		];
		// No record yet: the first pass of a process compares with the saved
		// request instead, so nothing counts as changed here.
		expect(piRichTextRowBytesChanged(db, session, bytes(row("A", 1)))).toBe(
			false,
		);
		notePiRichTextRowBytes(db, session, bytes(row("A", 1)));
		expect(piRichTextRowBytesChanged(db, session, bytes(row("A", 1)))).toBe(
			false,
		);
		// An attachment's data and an element's attribute are bytes too.
		expect(piRichTextRowBytesChanged(db, session, bytes(row("B", 1)))).toBe(
			true,
		);
		expect(piRichTextRowBytesChanged(db, session, bytes(row("A", 2)))).toBe(
			true,
		);
		forgetPiRichTextSettleStateForTests(db);
	});

	test("a pass that fails after its end step records nothing, so the next pass compares with what was sent", async () => {
		const session = "rich-bytes-unserved";
		const original: Message = {
			role: "user",
			timestamp: at(1),
			content: [{ type: "text", text: "HOST FORM ONE" }],
			richText: ["HOST FORM ONE"],
		};
		const f = fixture(session, [original], opus, {}, true);
		expect(settledStore.recordPiRichTextRowsSettledAt(f.db, session, 1)).toBe(
			true,
		);
		// Another writer changes the row's list after the pass's snapshot, so
		// each pass sends the list as it found it.
		let live: Message | undefined;
		let list: unknown[] = ["HOST FORM ONE", ""];
		const resolveOrder = recovery.resolvePiBindingStripOrder;
		const order = spyOn(
			recovery,
			"resolvePiBindingStripOrder",
		).mockImplementation((args) => {
			if (live) live.richText = list;
			return resolveOrder(args);
		});
		const layout = {
			idOf: (message: Message) => {
				if (message.timestamp === at(1)) live = message;
				return `entry-${message.timestamp}`;
			},
		};
		const messages = [
			original,
			reply(Date.now() - 1_000),
			{
				role: "user",
				timestamp: Date.now() - 900,
				content: [{ type: "text", text: "next" }],
			},
		];
		try {
			await f.pass(0, [original], opus, undefined, layout);
			// The second pass sends TWO but fails after its end step, with no
			// saved request to fall back on: nothing is sent.
			list = ["HOST FORM TWO"];
			dropSlot(session);
			const strip = spyOn(
				nativeReplay,
				"stripEmptiedLiftedSpans",
			).mockImplementation(() => {
				throw new Error("a failure after the end step");
			});
			try {
				await expect(
					f.pass(0, messages, opus, undefined, layout),
				).rejects.toThrow();
			} finally {
				strip.mockRestore();
			}
			const third = await f.pass(0, messages, opus, undefined, layout);
			// The last request sent carried ONE, so the thinking produced behind
			// it does not stand behind TWO.
			expect(JSON.stringify(rowAt(third, at(1)).richText)).toContain("TWO");
			expect(thinkingOf(third)).toEqual([]);
		} finally {
			order.mockRestore();
		}
	});
});

// A pass of a build before the settle step: the rows go out as Oh My Pi holds
// them (rich copy included) and nothing is settled.
async function olderBuildPass(
	f: ReturnType<typeof fixture>,
	messages: Message[],
): Promise<Message[]> {
	const older = spyOn(settleTime, "decidePiRichTextSettle").mockImplementation(
		() => ({ settle: false, settledAt: undefined, firstAfterUnsettled: false }),
	);
	try {
		return await f.pass(0, messages);
	} finally {
		older.mockRestore();
	}
}

describe("the record of sent bytes, around the end step", () => {
	// A row another writer changes during one pass is sent as found; the
	// helper runs a pass with that change applied to the row at `time`.
	async function passWithList(
		f: ReturnType<typeof fixture>,
		messages: Message[],
		time: number,
		list: unknown[] | undefined,
		extra: Message[] = [],
	): Promise<Message[]> {
		let live: Message | undefined;
		const resolveOrder = recovery.resolvePiBindingStripOrder;
		const order = spyOn(
			recovery,
			"resolvePiBindingStripOrder",
		).mockImplementation((args) => {
			if (live && list) live.richText = list;
			return resolveOrder(args);
		});
		try {
			return await f.pass(0, [...messages, ...extra], codex, undefined, {
				idOf: (message: Message) => {
					if (message.timestamp === time) live = message;
					return `entry-${message.timestamp}`;
				},
			});
		} finally {
			order.mockRestore();
		}
	}
	const busted = (f: ReturnType<typeof fixture>) =>
		(f.results.at(-1) as unknown as { bustedThisPass: boolean }).bustedThisPass;

	test("a pass that fails after its end step leaves the record of the last request sent, so the next pass reports the change", async () => {
		const session = "rich-bytes-unserved-bust";
		const messages = [plainRich(at(1)), reply(at(2), codex, false)];
		const f = fixture(session, messages, codex, {}, true);
		expect(settledStore.recordPiRichTextRowsSettledAt(f.db, session, 1)).toBe(
			true,
		);
		await passWithList(f, messages, at(1), [textOf(plainRich(at(1))), ""]);
		await passWithList(f, messages, at(1), [textOf(plainRich(at(1))), ""]);
		expect(busted(f)).toBe(false);
		// The next pass would send other bytes but fails after its end step,
		// with no saved request to fall back on: nothing is sent.
		dropSlot(session);
		const strip = spyOn(
			nativeReplay,
			"stripEmptiedLiftedSpans",
		).mockImplementation(() => {
			throw new Error("a failure after the end step");
		});
		try {
			await expect(
				passWithList(f, messages, at(1), ["CHANGED"]),
			).rejects.toThrow();
		} finally {
			strip.mockRestore();
		}
		const next = await passWithList(f, messages, at(1), ["CHANGED"]);
		expect(JSON.stringify(rowAt(next, at(1)).richText)).toContain("CHANGED");
		expect(busted(f)).toBe(true);
	});

	test("a side pass leaves the record of the last main request", async () => {
		const session = "rich-bytes-side-no-record";
		const messages = [plainRich(at(1)), reply(at(2), codex, false)];
		const f = fixture(session, messages, codex, {}, true);
		expect(settledStore.recordPiRichTextRowsSettledAt(f.db, session, 1)).toBe(
			true,
		);
		const list = [textOf(plainRich(at(1))), ""];
		await passWithList(f, messages, at(1), list);
		await passWithList(f, messages, at(1), list);
		// A side pass sends the row with other bytes; it is not the session's
		// request, so the next main pass compares with the last main one.
		const side = await passWithList(
			f,
			messages,
			at(1),
			["SIDE ONLY"],
			withSideTurn([], at(3)),
		);
		expect(JSON.stringify(rowAt(side, at(1)).richText)).toContain("SIDE ONLY");
		await passWithList(f, messages, at(1), list);
		expect(busted(f)).toBe(false);
	});

	test("a rich row that lost its field before the end step is in the record of sent bytes", () => {
		const session = "rich-bytes-without-field";
		const db = { name: session } as never;
		const original = plainRich(at(1));
		const snapshot = snapshotPiRichTextRows([original], ["entry-1"]);
		if (!snapshot) throw new Error("no snapshot");
		const finish = (text: string) => {
			// The row reaches the end step without its rich copy (a resent
			// request's raw tail, kept as served).
			const row = { ...original, content: [{ type: "text", text }] };
			delete (row as { richText?: unknown }).richText;
			return finishPiRichTextRows({
				db,
				sessionId: session,
				sideTurn: false,
				provider: codex.provider,
				model: codex.id,
				messages: [row],
				entryIds: ["entry-1"],
				snapshot,
				decision: undefined,
				now: at(5),
				log: () => {},
				savedRequest: () => undefined,
			});
		};
		finish(textOf(original)).record();
		expect(finish(textOf(original)).busted).toBe(false);
		expect(finish(`§1§ ${textOf(original)}`).busted).toBe(true);
		forgetPiRichTextSettleStateForTests(db);
	});
});

describe("what a saved request vouches for on a process's first pass", () => {
	const user = (text: string) => ({ role: "user", content: text });
	const answer = (signature: string, stopReason = "stop") => ({
		role: "assistant",
		stopReason,
		content: [
			{ type: "thinking", thinking: "t", thinkingSignature: signature },
		],
	});
	const saved = [user("a"), answer("s1"), user("b")];

	test("everything in front of the first differing message, and the reply to the saved request", () => {
		expect(
			piRichTextFirstUnvouched([...saved, answer("s2"), user("c")], saved)
				.index,
		).toBe(4);
		expect(
			piRichTextFirstUnvouched(
				[user("a"), answer("s1"), user("B"), answer("s2"), user("c")],
				saved,
			).index,
		).toBe(2);
	});

	test("a saved request that never got a successful reply vouches for nothing", () => {
		for (const ending of [[], [answer("s2", "error"), user("c")]])
			expect(piRichTextFirstUnvouched([...saved, ...ending], saved).index).toBe(
				0,
			);
		expect(
			piRichTextFirstUnvouched([...saved, answer("s2")], undefined).index,
		).toBe(0);
	});

	test("a turn answered after the reply to the saved request was sent by a request not captured, and counts as a rewrite", () => {
		const first = (messages: unknown[]) =>
			releasePiRichTextFirstPass({
				db: {} as never,
				sessionId: "rich-first-pass-uncaptured",
				sideTurn: false,
				provider: codex.provider,
				model: codex.id,
				messages,
				entryIds: [],
				saved,
				sentBefore: true,
				report: () => {},
			}).differs;
		expect(first([...saved, answer("s2"), user("c")])).toBe(false);
		// A resent request (not captured) carried "c" and got "s3".
		expect(
			first([...saved, answer("s2"), user("c"), answer("s3"), user("d")]),
		).toBe(true);
	});

	// The reply to the saved request vouches only when the provider accepted
	// that request: a block in it can only come from the provider's stream.
	test("an aborted reply vouches only when it holds a block the provider sent", () => {
		const aborted = (content: unknown[]) => ({
			role: "assistant",
			stopReason: "aborted",
			content,
		});
		const streamed = aborted([
			{ type: "thinking", thinking: "t", thinkingSignature: "s2" },
		]);
		expect(
			piRichTextFirstUnvouched([...saved, streamed, user("c")], saved).index,
		).toBe(4);
		expect(
			piRichTextFirstUnvouched([...saved, aborted([]), user("c")], saved).index,
		).toBe(0);
		// An error reply vouches for nothing, whatever it holds.
		expect(
			piRichTextFirstUnvouched(
				[...saved, { ...streamed, stopReason: "error" }, user("c")],
				saved,
			).index,
		).toBe(0);
	});

	// Oh My Pi keeps fields on a reply that its conversion never sends, and
	// not always both in memory and in the session file: a successful reply
	// holds `errorId: 0` in memory only, so after a restart the same reply
	// lacks it. Such fields do not count; every other byte does.
	test("fields the request never carries do not count, one changed byte does", () => {
		const inMemory = {
			...answer("s1"),
			errorId: 0,
			usage: { input: 100, output: 8 },
			duration: 62.02,
			ttft: 57.01,
			completedAt: 1_796_575_918_481,
			contextSnapshot: { promptTokens: 100 },
		};
		const savedInMemory = [user("a"), inMemory, user("b")];
		const reread = {
			...answer("s1"),
			usage: { input: 100, output: 9 },
			duration: 61,
			completedAt: 1_796_575_918_482,
		};
		const afterRestart = [
			user("a"),
			reread,
			user("b"),
			answer("s2"),
			user("c"),
		];
		expect(piRichTextFirstUnvouched(afterRestart, savedInMemory).index).toBe(4);
		// One byte of what the request carries differs: nothing from there on.
		const changed = [
			user("a"),
			{
				...reread,
				content: [{ type: "thinking", thinking: "T", thinkingSignature: "s1" }],
			},
			user("b"),
			answer("s2"),
			user("c"),
		];
		expect(piRichTextFirstUnvouched(changed, savedInMemory).index).toBe(1);
		// An error id that sets a flag is compared.
		expect(
			piRichTextFirstUnvouched(
				[user("a"), { ...reread, errorId: 400 }, user("b"), answer("s2")],
				savedInMemory,
			).index,
		).toBe(1);
		// A field the plugin does not know still counts.
		expect(
			piRichTextFirstUnvouched(
				[user("a"), { ...reread, newHostField: 1 }, user("b"), answer("s2")],
				savedInMemory,
			).index,
		).toBe(1);
	});

	test("a plain rich list compares as its plain copy", () => {
		const plain = {
			role: "user",
			content: [{ type: "text", text: "see issue://1" }],
		};
		const rich = {
			...plain,
			richText: ["see ", { type: "mention", url: "issue://1" }],
		};
		expect(piRichTextFirstUnvouched([rich, answer("s1")], [plain]).index).toBe(
			2,
		);
	});
});

test("a new process whose session has no saved request any more reports the rewrite of rows settled before", async () => {
	const session = "rich-first-pass-no-slot";
	const messages = [
		plainRich(at(1)),
		reply(at(2), codex, false),
		plainRich(at(3)),
	];
	const f = fixture(session, messages, codex, {}, true);
	await f.pass(0, messages);
	expect(settledAt(f, session)).toBeDefined();
	// Some process cleared the saved request; this one restarts.
	dropSlot(session);
	clearPersistedLkgSlot(f.db, session);
	f.restart();
	forgetPiRichTextSettleStateForTests(f.db);
	await f.pass(0, messages);
	expect(
		(f.results.at(-1) as unknown as { bustedThisPass: boolean }).bustedThisPass,
	).toBe(true);
});
