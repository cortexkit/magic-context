import { afterEach, describe, expect, spyOn, test } from "bun:test";
import {
	getTagsBySession,
	queuePendingOp,
} from "@magic-context/core/features/magic-context/storage";
import { getMergedReasoningStrippedIds } from "@magic-context/core/features/magic-context/storage-meta-persisted";
import {
	codex,
	fixture,
	type Message,
	type Model,
	opus,
	runCleanups,
} from "./__tests__/kept-call-fixture";
import * as recovery from "./provider-error-recovery-pi";
import { PI_RICH_TEXT_ROWS_SETTLED_MARKER } from "./rich-text-rows-pi";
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
const users = (messages: Message[]) =>
	messages.filter(
		(message) =>
			message.role === "user" &&
			!textOf(message).startsWith("<session-history"),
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

describe("the first pass that settles rich rows already sent", () => {
	const anthropic: Model = { ...opus, id: "claude-opus-4-6" };
	const ledger = (f: ReturnType<typeof fixture>, session: string) =>
		getMergedReasoningStrippedIds(f.db, session);

	test("releases kept signed thinking on a prefix-bound model, once", async () => {
		const messages = [
			plainRich(1),
			reply(2, opus, true),
			plainRich(3),
			reply(4, opus, true),
			plainRich(5),
		];
		const f = fixture("rich-release", messages, opus, {}, true);
		// An older build served these rows as if they had no rich text.
		await f.pass(0, withoutRichText(messages.slice(0, 3)));
		expect(thinkingOf(await f.pass(0, withoutRichText(messages)))).toEqual([
			"THINK4",
		]);
		// The release pass also serves a session whose strips predate the end
		// order in the end order, as a tools release does.
		const order = spyOn(recovery, "resolvePiBindingStripOrder");
		const first = await f.pass();
		expect(order.mock.calls.at(-1)?.[0].releasesAllThinking).toBe(true);
		order.mockRestore();
		expect(thinkingOf(first)).toEqual([]);
		expect(
			ledger(f, "rich-release").has(PI_RICH_TEXT_ROWS_SETTLED_MARKER),
		).toBe(true);
		const later = [...messages, reply(6, opus, true), plainRich(7)];
		const second = await f.pass(0, later);
		expect(thinkingOf(second)).toEqual(["THINK6"]);
	});

	test("keeps thinking on a model whose thinking is not bound to the bytes before it", async () => {
		const messages = [plainRich(1), reply(2, anthropic, true), plainRich(3)];
		const f = fixture("rich-keep", messages, anthropic, {}, true);
		await f.pass(0, withoutRichText(messages));
		expect(thinkingOf(await f.pass())).toEqual(["THINK2"]);
		expect(ledger(f, "rich-keep").has(PI_RICH_TEXT_ROWS_SETTLED_MARKER)).toBe(
			true,
		);
	});

	test("a session that begins with the step strips nothing", async () => {
		const plain = (time: number): Message => ({
			role: "user",
			content: [{ type: "text", text: `PLAIN${time}` }],
			timestamp: time,
		});
		const messages = [
			plain(1),
			reply(2, opus, true),
			plain(3),
			reply(4, opus, true),
			plainRich(5),
		];
		const f = fixture("rich-new", messages, opus, {}, true);
		await f.pass(0, messages.slice(0, 3));
		const out = await f.pass();
		expect(thinkingOf(out)).toEqual(["THINK4"]);
		expect(ledger(f, "rich-new").has(PI_RICH_TEXT_ROWS_SETTLED_MARKER)).toBe(
			true,
		);
	});

	test("a session without rich text gets no mark", async () => {
		const messages = withoutRichText([
			plainRich(1),
			reply(2, opus, true),
			plainRich(3),
		]);
		const f = fixture("rich-none", messages, opus, {}, true);
		await f.pass();
		await f.pass();
		expect(ledger(f, "rich-none").has(PI_RICH_TEXT_ROWS_SETTLED_MARKER)).toBe(
			false,
		);
	});
});
