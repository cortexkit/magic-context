import { afterEach, describe, expect, spyOn, test } from "bun:test";
import {
	readPiRichTextRowsSettledAt,
	recordPiRichTextRowsSettledAt,
} from "@magic-context/core/features/magic-context/pi-rich-text-settled-at";
import {
	getTagsBySession,
	queuePendingOp,
} from "@magic-context/core/features/magic-context/storage";
import * as persisted from "@magic-context/core/features/magic-context/storage-meta-persisted";
import {
	addMergedReasoningStrippedIds,
	getMergedReasoningStrippedIds,
} from "@magic-context/core/features/magic-context/storage-meta-persisted";
import {
	arc,
	codex,
	fixture,
	type Message,
	type Model,
	opus,
	runCleanups,
} from "./__tests__/kept-call-fixture";
import { __test as contextInternals } from "./context-handler";
import * as recovery from "./provider-error-recovery-pi";
import * as settleTime from "./rich-text-settle-time-pi";
import { assistantMessage, heavyReasoningUsage } from "./test-utils.test";

// Oh My Pi 19.4.2 and later builds a user row from `richText` when the field
// is present. These tests run Magic Context's real Pi pipeline over user
// messages that carry it and check what the pass returns: the field the host
// reads must hold Magic Context's edits.

afterEach(runCleanups);

const png = { type: "image", mimeType: "image/png", data: "AAAA" };
const imageAtom = { type: "image", n: 1, ref: 1, dims: { w: 640, h: 480 } };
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
const imageRich = (time: number): Message => ({
	role: "user",
	content: [{ type: "text", text: `LOOK${time} at  please` }, png],
	richText: [`LOOK${time} at `, imageAtom, " please"],
	timestamp: time,
});
const reply = (time: number, model: Model = codex, thinking = false): Message =>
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
// The messages of an Oh My Pi side turn: the session's messages, then the
// host's side-channel notice and the side question.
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
// The pass's own synthetic head rows (project docs, history) start with an
// element; the rows these tests build never do.
const users = (messages: Message[]) =>
	messages.filter(
		(message) => message.role === "user" && !textOf(message).startsWith("<"),
	);
const textOf = (message: Message) =>
	typeof message.content === "string"
		? message.content
		: (message.content as { type: string; text?: string }[])
				.filter((part) => part.type === "text")
				.map((part) => part.text)
				.join("");
const thinkingOf = (messages: Message[]) =>
	messages.flatMap((message) =>
		message.role === "assistant"
			? (message.content as { type: string; thinking?: string }[])
					.filter((part) => part.type === "thinking")
					.map((part) => part.thinking)
			: [],
	);

describe("rich-text user rows through the Pi pipeline", () => {
	test("plain rich rows lose the field; their tags are in content as without it", async () => {
		const messages = [plainRich(1), reply(2), plainRich(3)];
		const rich = await fixture("rich-plain", messages, codex, {}, true).pass();
		const control = await fixture(
			"rich-plain-control",
			withoutRichText(messages),
			codex,
			{},
			true,
		).pass();
		expect(users(rich).every((message) => !("richText" in message))).toBe(true);
		expect(users(rich).map(textOf)).toEqual(users(control).map(textOf));
		expect(textOf(users(rich)[0])).toMatch(/^§\d+§ ASK1 see issue:\/\/1 now$/);
	});

	test("a rendered atom keeps the list with the tag in front", async () => {
		const messages = [imageRich(1), reply(2), plainRich(3)];
		const out = await fixture("rich-image", messages, codex, {}, true).pass();
		const [image] = users(out);
		const tag = /^(§\d+§ )/.exec(textOf(image))?.[1];
		expect(tag).toBeDefined();
		expect(image.richText).toEqual([tag, "LOOK1 at ", imageAtom, " please"]);
		expect((image.content as unknown[]).at(-1)).toEqual(png);
	});

	test("a drop of a rich row is sent from content, with or without an atom", async () => {
		const messages = [
			plainRich(1),
			reply(2),
			imageRich(3),
			reply(4),
			plainRich(5),
		];
		const f = fixture("rich-drop", messages, codex, {}, true);
		await f.pass();
		const tags = getTagsBySession(f.db, "rich-drop").filter(
			(tag) =>
				tag.messageId.startsWith("entry-1:") ||
				tag.messageId.startsWith("entry-3:"),
		);
		expect(tags.length).toBe(2);
		for (const tag of tags)
			queuePendingOp(f.db, "rich-drop", tag.tagNumber, "drop");
		await f.flush();
		const out = await f.pass(90);
		const [first, image] = users(out);
		expect(textOf(first)).toMatch(/^\[dropped §\d+§\]$/);
		expect(textOf(image)).toMatch(/^\[dropped §\d+§\]$/);
		expect("richText" in first).toBe(false);
		expect("richText" in image).toBe(false);
	});
});

describe("release of thinking produced before rich rows were settled", () => {
	const anthropic: Model = { ...opus, id: "claude-opus-4-6" };
	// Realistic host timestamps: the rule compares them with the moment (T) the
	// first pass that settled a rich row began.
	const OLD = Date.now() - 3_600_000;
	const at = (offset: number) => OLD + offset;
	const settledAt = (f: ReturnType<typeof fixture>, session: string) =>
		readPiRichTextRowsSettledAt(f.db, session);
	const releases = (order: ReturnType<typeof spyOn>) =>
		order.mock.calls.map(
			(call) =>
				(call[0] as { releasesAllThinking?: boolean }).releasesAllThinking ===
				true,
		);
	const plain = (time: number): Message => ({
		role: "user",
		content: [{ type: "text", text: `PLAIN${time}` }],
		timestamp: time,
	});

	test("a session begun under an older build releases once, and keeps thinking produced after T", async () => {
		const messages = [
			plainRich(at(1)),
			reply(at(2), opus, true),
			plainRich(at(3)),
			reply(at(4), opus, true),
			plainRich(at(5)),
		];
		const f = fixture("rich-release", messages, opus, {}, true);
		// An older build served these rows as if they had no rich text.
		await f.pass(0, withoutRichText(messages.slice(0, 3)));
		expect(thinkingOf(await f.pass(0, withoutRichText(messages)))).toEqual([
			`THINK${at(4)}`,
		]);
		const order = spyOn(recovery, "resolvePiBindingStripOrder");
		try {
			const first = await f.pass();
			expect(thinkingOf(first)).toEqual([]);
			const time = settledAt(f, "rich-release");
			expect(time).toBeDefined();
			const later = Date.now() + 1_000;
			const next = [
				...messages,
				reply(later, opus, true),
				plainRich(later + 1),
			];
			expect(thinkingOf(await f.pass(0, next))).toEqual([`THINK${later}`]);
			expect(releases(order)).toEqual([true, false]);
			expect(settledAt(f, "rich-release")).toBe(time);
		} finally {
			order.mockRestore();
		}
		// The feature never writes to the thinking-strip ledger beyond the strip itself.
		expect(
			[...getMergedReasoningStrippedIds(f.db, "rich-release")].every((id) =>
				id.startsWith("binding_mismatch"),
			),
		).toBe(true);
	});

	test("an existing strip decision plus the first settled pass: nothing throws and the pass is served", async () => {
		const messages = [
			plainRich(at(1)),
			reply(at(2), opus, true),
			plainRich(at(3)),
			reply(at(4), opus, true),
			plainRich(at(5)),
		];
		const f = fixture("rich-ledger", messages, opus, {}, true);
		await f.pass(0, withoutRichText(messages));
		addMergedReasoningStrippedIds(f.db, "rich-ledger", [
			`binding_mismatch:entry-${at(2)}`,
		]);
		const out = await f.pass();
		// An entry of this feature in that ledger would read as a strip decision
		// for a message that does not exist and block the latest-turn restore.
		expect(
			[...getMergedReasoningStrippedIds(f.db, "rich-ledger")].filter(
				(id) => !/^binding_mismatch(?:_order)?:/.test(id),
			),
		).toEqual([]);
		expect(users(out).length).toBeGreaterThan(0);
		expect(settledAt(f, "rich-ledger")).toBeDefined();
	});

	test("a release pass records the end strip order once it was served; a pass that does not release does not", async () => {
		// The strip a release persists normally writes the end-order marker
		// itself; this record covers a release whose strip froze no new block
		// (its thinking already left the request), so a session that still
		// strips at the start of the pass switches with the release.
		const messages = [
			plainRich(at(1)),
			reply(at(2), opus, true),
			plainRich(at(3)),
			reply(at(4), opus, true),
			plainRich(at(5)),
		];
		const session = "rich-order";
		const f = fixture(session, messages, opus, {}, true);
		await f.pass(0, withoutRichText(messages.slice(0, 3)));
		await f.pass(0, withoutRichText(messages));
		const record = spyOn(recovery, "recordPiBindingStripEndOrder");
		try {
			expect(thinkingOf(await f.pass())).toEqual([]);
			expect(record.mock.calls.map((call) => call[1])).toEqual([session]);
			await f.pass();
			expect(record.mock.calls.length).toBe(1);
		} finally {
			record.mockRestore();
		}
	});

	test("two branches each release once, on their own first pass", async () => {
		const root = plainRich(at(1));
		const branchA = [root, reply(at(2), opus, true), plainRich(at(3))];
		const branchB = [root, reply(at(4), opus, true), plainRich(at(5))];
		const f = fixture("rich-branches", branchA, opus, {}, true);
		// An older build served both branches with their thinking (the first
		// render holds no thinking yet).
		await f.pass(0, withoutRichText([root]));
		expect(thinkingOf(await f.pass(0, withoutRichText(branchA)))).toEqual([
			`THINK${at(2)}`,
		]);
		expect(thinkingOf(await f.pass(0, withoutRichText(branchB)))).toEqual([
			`THINK${at(4)}`,
		]);
		const order = spyOn(recovery, "resolvePiBindingStripOrder");
		try {
			expect(thinkingOf(await f.pass(0, branchA))).toEqual([]);
			expect(thinkingOf(await f.pass(0, branchB))).toEqual([]);
			expect(thinkingOf(await f.pass(0, branchA))).toEqual([]);
			expect(thinkingOf(await f.pass(0, branchB))).toEqual([]);
			expect(releases(order)).toEqual([true, true, false, false]);
		} finally {
			order.mockRestore();
		}
	});

	test("a session begun under this build releases nothing", async () => {
		const start = Date.now();
		const messages = [
			plain(start),
			reply(start + 1, opus, true),
			plain(start + 2),
			reply(start + 3, opus, true),
			plainRich(start + 4),
		];
		const f = fixture("rich-new", messages, opus, {}, true);
		await f.pass(0, messages.slice(0, 3));
		expect(thinkingOf(await f.pass())).toEqual([`THINK${start + 3}`]);
		expect(settledAt(f, "rich-new")).toBeDefined();
		const later = Date.now() + 1_000;
		const next = [...messages, reply(later, opus, true), plainRich(later + 1)];
		expect(thinkingOf(await f.pass(0, next))).toEqual([
			`THINK${start + 3}`,
			`THINK${later}`,
		]);
	});

	test("an assistant message without a timestamp counts as earlier than T", async () => {
		const start = Date.now();
		const f = fixture("rich-no-stamp", [plainRich(start)], opus, {}, true);
		await f.pass();
		expect(settledAt(f, "rich-no-stamp")).toBeDefined();
		const unstamped = {
			...reply(start + 5_000, opus, true),
			timestamp: undefined,
		};
		const order = spyOn(recovery, "resolvePiBindingStripOrder");
		try {
			await f.pass(0, [plainRich(start), unstamped, plainRich(start + 6_000)]);
			await f.pass(0, [
				plainRich(start),
				reply(start + 5_000, opus, true),
				plainRich(start + 6_000),
			]);
			expect(releases(order)).toEqual([true, false]);
		} finally {
			order.mockRestore();
		}
	});

	test("keeps thinking on a model whose thinking is not bound to the bytes before it", async () => {
		const messages = [
			plainRich(at(1)),
			reply(at(2), anthropic, true),
			plainRich(at(3)),
		];
		const f = fixture("rich-keep", messages, anthropic, {}, true);
		await f.pass(0, withoutRichText(messages));
		const order = spyOn(recovery, "resolvePiBindingStripOrder");
		try {
			expect(thinkingOf(await f.pass())).toEqual([`THINK${at(2)}`]);
			expect(releases(order).some(Boolean)).toBe(false);
		} finally {
			order.mockRestore();
		}
		expect(settledAt(f, "rich-keep")).toBeDefined();
	});

	test("a session without rich text gets no T", async () => {
		const messages = withoutRichText([
			plainRich(at(1)),
			reply(at(2), opus, true),
			plainRich(at(3)),
		]);
		const f = fixture("rich-none", messages, opus, {}, true);
		await f.pass();
		await f.pass();
		expect(settledAt(f, "rich-none")).toBeUndefined();
	});

	test("the release pass lifts the signed-thinking hold in the middle of a turn", async () => {
		// The turn is still running: its newest step is a tool call made with
		// heavy signed reasoning, which a pass normally holds.
		const messages = [
			plainRich(at(1)),
			reply(at(2), opus, true),
			plainRich(at(3)),
			...arc({ model: opus, time: at(4) }),
		];
		const f = fixture("rich-hold", messages, opus, {}, true);
		const held: boolean[] = [];
		const restore = contextInternals.setThinkingFitInputObserverForTests(
			(observation) => {
				held.push(observation.held);
			},
		);
		try {
			await f.pass(0, withoutRichText(messages.slice(0, 3)));
			await f.pass(0, withoutRichText(messages));
			const out = await f.pass();
			expect(thinkingOf(out)).toEqual([]);
			expect(held.slice(-2)).toEqual([true, false]);
		} finally {
			restore();
		}
	});

	test("a release whose strip cannot be persisted fails the pass after T was stored; the next pass settles and releases", async () => {
		// T is stored before anything is settled, so it is durable before the
		// strip write fails. The failed pass serves a replay of the last good
		// request or nothing; the next pass settles the rows and releases the
		// thinking produced while they were sent in the host's form.
		const messages = [
			plainRich(at(1)),
			reply(at(2), opus, true),
			plainRich(at(3)),
			reply(at(4), opus, true),
			plainRich(at(5)),
		];
		const f = fixture("rich-unpersisted", messages, opus, {}, true);
		await f.pass(0, withoutRichText(messages.slice(0, 3)));
		await f.pass(0, withoutRichText(messages));
		const write = spyOn(
			persisted,
			"addMergedReasoningStrippedIds",
		).mockImplementation(() => false);
		try {
			const out = await f.pass().catch(() => undefined);
			expect(out === undefined || thinkingOf(out).length === 0).toBe(true);
		} finally {
			write.mockRestore();
		}
		expect(settledAt(f, "rich-unpersisted")).toBeDefined();
		const next = await f.pass();
		expect(thinkingOf(next)).toEqual([]);
		const row = next.find((message) => message.timestamp === at(1));
		expect(row && "richText" in row).toBe(false);
		expect(textOf(row as Message)).toMatch(/^§\d+§ ASK/);
	});

	test("a pass with compaction off writes no T", async () => {
		const messages = [plainRich(at(1)), reply(at(2)), plainRich(at(3))];
		const f = fixture(
			"rich-compaction-off",
			messages,
			codex,
			{ compactionOff: true },
			true,
		);
		await f.pass();
		await f.pass();
		expect(settledAt(f, "rich-compaction-off")).toBeUndefined();
	});

	test("an Oh My Pi side turn writes no T", async () => {
		const messages = [plainRich(at(1)), reply(at(2)), plainRich(at(3))];
		const f = fixture("rich-side-turn", messages, codex, {}, true);
		await f.pass(0, withSideTurn(messages, at(4)));
		expect(settledAt(f, "rich-side-turn")).toBeUndefined();
		await f.pass();
		expect(settledAt(f, "rich-side-turn")).toBeDefined();
	});

	test("a side turn before T leaves every rich field as the host holds it and keeps the thinking", async () => {
		const messages = [
			plainRich(at(1)),
			reply(at(2), opus, true),
			imageRich(at(3)),
			reply(at(4), opus, true),
			plainRich(at(5)),
		];
		const f = fixture("rich-side-before", messages, opus, {}, true);
		// An older build served these rows as Oh My Pi holds them.
		await olderBuildPass(f, messages.slice(0, 3));
		const last = await olderBuildPass(f, messages);
		const side = await f.pass(0, withSideTurn(messages, at(6)));
		for (const time of [at(1), at(3), at(5)]) {
			const input = messages.find((message) => message.timestamp === time);
			const output = side.find((message) => message.timestamp === time);
			expect(JSON.stringify(output?.richText)).toBe(
				JSON.stringify(input?.richText),
			);
		}
		// Nothing in front of the thinking changed, so the thinking the session
		// last sent is kept.
		expect(thinkingOf(last)).toContain(`THINK${at(4)}`);
		expect(thinkingOf(side)).toEqual(thinkingOf(last));
		expect(settledAt(f, "rich-side-before")).toBeUndefined();
	});

	describe("a side turn after T settles and releases like a main pass", () => {
		// A main pass, on a branch of its own, has settled a rich row and
		// written T (the time rich rows were first settled).
		const withT = async (session: string, model: Model) => {
			const f = fixture(session, [plainRich(Date.now())], model, {}, true);
			await f.pass();
			const time = settledAt(f, session);
			expect(time).toBeDefined();
			return { f, time: time as number };
		};

		test("on a prefix-bound model, thinking stamped before T behind a changed row is released", async () => {
			const { f, time } = await withT("rich-side-old", opus);
			const messages = [
				plainRich(at(1)),
				reply(at(2), opus, true),
				plainRich(at(3)),
			];
			const order = spyOn(recovery, "resolvePiBindingStripOrder");
			try {
				const side = await f.pass(0, withSideTurn(messages, at(4)));
				expect(thinkingOf(side)).toEqual([]);
				expect(releases(order)).toEqual([true]);
				const row = side.find((message) => message.timestamp === at(1));
				expect(row && "richText" in row).toBe(false);
				// No main pass has numbered this row, and a side turn numbers nothing.
				expect(textOf(row as Message)).toMatch(/^ASK/);
			} finally {
				order.mockRestore();
			}
			expect(settledAt(f, "rich-side-old")).toBe(time);
		});

		test("on a prefix-bound model, thinking stamped after T is kept", async () => {
			const { f, time } = await withT("rich-side-new", opus);
			const later = time + 1_000;
			const messages = [
				plainRich(at(1)),
				reply(later, opus, true),
				plainRich(later + 1),
			];
			const order = spyOn(recovery, "resolvePiBindingStripOrder");
			try {
				const side = await f.pass(0, withSideTurn(messages, later + 2));
				expect(thinkingOf(side)).toEqual([`THINK${later}`]);
				expect(releases(order)).toEqual([false]);
				const row = side.find((message) => message.timestamp === at(1));
				expect(row && "richText" in row).toBe(false);
			} finally {
				order.mockRestore();
			}
			expect(settledAt(f, "rich-side-new")).toBe(time);
		});

		test("on a model that is not prefix-bound nothing is released", async () => {
			const { f, time } = await withT("rich-side-keep", anthropic);
			const messages = [
				plainRich(at(1)),
				reply(at(2), anthropic, true),
				plainRich(at(3)),
			];
			const order = spyOn(recovery, "resolvePiBindingStripOrder");
			try {
				const side = await f.pass(0, withSideTurn(messages, at(4)));
				expect(thinkingOf(side)).toEqual([`THINK${at(2)}`]);
				expect(releases(order).some(Boolean)).toBe(false);
			} finally {
				order.mockRestore();
			}
			expect(settledAt(f, "rich-side-keep")).toBe(time);
		});
	});

	test("a failed pass stored T before it failed; the next pass settles the rows", async () => {
		// T is stored at the start of the first settling pass, so a failure
		// later in that pass leaves it stored. The failed pass serves a replay of
		// the last good request or nothing; the next pass settles.
		const messages = [plainRich(at(1)), reply(at(2)), plainRich(at(3))];
		const f = fixture("rich-failed", messages, codex, {}, true);
		f.failNextAfterPipeline();
		await f.pass().catch(() => undefined);
		expect(settledAt(f, "rich-failed")).toBeDefined();
		const next = await f.pass();
		for (const row of users(next)) {
			expect("richText" in row).toBe(false);
			expect(textOf(row)).toMatch(/^§\d+§ ASK/);
		}
		expect(settledAt(f, "rich-failed")).toBeDefined();
	});
});

// T is the wall clock when the first settling pass began. Two ways it can be
// wrong are stated limits, not engineered around; these tests pin both.
describe("the wall-clock limits of the release", () => {
	const plainAt = plainRich;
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

	test("a block stamped later than T behind a changed row is kept; the provider's rejection then releases it on the next pass", async () => {
		// The clock was set back: this old branch's thinking carries a stamp an
		// hour later than the T another branch wrote just now.
		const future = Date.now() + 3_600_000;
		const messages = [
			plainAt(future - 2),
			reply(future, opus, true),
			plainAt(future + 2),
		];
		const session = "rich-clock-back";
		const f = fixture(session, messages, opus, {}, true);
		await f.pass(0, [plainAt(1)]);
		const time = readPiRichTextRowsSettledAt(f.db, session) as number;
		expect(time).toBeLessThan(future);
		const kept = await f.pass();
		const row = kept.find((message) => message.timestamp === future - 2);
		expect(row && "richText" in row).toBe(false);
		expect(textOf(row as Message)).toMatch(/^§\d+§ ASK/);
		// The stated limit: the row changed and the thinking behind it is kept.
		expect(thinkingOf(kept)).toEqual([`THINK${future}`]);
		// Nothing else releases it on a later pass.
		expect(thinkingOf(await f.pass())).toEqual([`THINK${future}`]);
		// The provider rejects that request; the existing recovery lane arms...
		expect(
			recovery.handlePiProviderFailure({
				db: f.db,
				sessionId: session,
				message: bindingRejection,
			}),
		).toEqual({ kind: "thinking_binding", armed: true });
		// ...and the next pass releases the thinking, for good.
		expect(thinkingOf(await f.pass())).toEqual([]);
		expect(thinkingOf(await f.pass())).toEqual([]);
		expect(readPiRichTextRowsSettledAt(f.db, session)).toBe(time);
	});

	test("with T later than the present, new thinking is released on each pass until its stamps pass T", async () => {
		// The clock was set back after T was written.
		const now = Date.now();
		const session = "rich-clock-ahead";
		const f = fixture(session, [plainAt(now)], opus, {}, true);
		const settled = now + 3_600_000;
		expect(recordPiRichTextRowsSettledAt(f.db, session, settled)).toBe(true);
		const order = spyOn(recovery, "resolvePiBindingStripOrder");
		try {
			let messages: Message[] = [plainAt(now)];
			const turn = async (stamp: number) => {
				messages = [...messages, reply(stamp, opus, true), plainAt(stamp + 1)];
				return thinkingOf(await f.pass(0, messages));
			};
			expect(await turn(now + 10)).toEqual([]);
			expect(await turn(now + 20)).toEqual([]);
			// Once the host's stamps are past T the new thinking is kept.
			expect(await turn(settled + 10)).toEqual([`THINK${settled + 10}`]);
			expect(releases(order)).toEqual([true, true, false]);
		} finally {
			order.mockRestore();
		}
		expect(readPiRichTextRowsSettledAt(f.db, session)).toBe(settled);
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
