import { describe, expect, test } from "bun:test";
import { piExpandChainedRequest, piPreparedHistory } from "./pi-dispatch-chain";
import { piEncodeChainTail } from "./pi-dispatch-chain-tail";
import { PI_OMP_STEERING_TEMPLATE } from "./pi-dispatch-omp-user";
import {
	matchPiRichTextRow,
	PI_CHAIN_DELTA_DIFFERS,
	PiRichTextRowText,
	piChainDeltaMismatch,
	piRichTextRowPattern,
	piRichTextTailRefusal,
} from "./pi-dispatch-rich-text-row";
import {
	settlePiRichTextRows,
	snapshotPiRichTextRows,
} from "./rich-text-rows-pi";

const image = { type: "image", n: 1, ref: 1, dims: { w: 640, h: 480 } };
const image2 = { type: "image", n: 2, ref: 2 };
const paste = { type: "paste", n: 1, ref: 3, wrapped: true, content: "P" };
const model = { type: "model", selector: "a/b", agent: "m2", name: "B" };
const secret = { type: "secret", id: "made-up-key" };
const mention = {
	type: "mention",
	url: "issue://42",
	category: "vcs",
	label: "#42",
};
const head = PI_OMP_STEERING_TEMPLATE.slice(
	0,
	PI_OMP_STEERING_TEMPLATE.indexOf("{{message}}"),
);

const user = (richText: unknown, extra: Record<string, unknown> = {}) => ({
	role: "user",
	content: [{ type: "text", text: "unused" }],
	richText,
	...extra,
});
const tokens = (richText: unknown, extra?: Record<string, unknown>) => {
	const pattern = piRichTextRowPattern(user(richText, extra));
	if ("refusal" in pattern) throw new Error(pattern.refusal);
	return pattern.tokens;
};

describe("rich row pattern", () => {
	test("strings and plain atoms are exact; each rendered atom is its element's outline", () => {
		expect(
			tokens(["§3§ ", "see ", mention, " and ", image, paste, model, " now"]),
		).toEqual([
			{ exact: "§3§ see issue://42 and " },
			{ open: '<IMG id="1"', selfClosing: true },
			{ open: '<ATT id="3">\n', close: "\n</ATT>" },
			{ open: '<MDL id="2" agent="m2"', selfClosing: true },
			{ exact: " now" },
		]);
	});

	test("secret mentions, inlined pastes and unknown kinds have no plan", () => {
		for (const atom of [
			secret,
			{ ...paste, wrapped: false },
			{ type: "future-kind" },
		])
			expect("refusal" in piRichTextRowPattern(user(["a ", atom]))).toBe(true);
	});

	test("a steered row puts the interjection notice in front", () => {
		expect(tokens(["§3§ a ", image, " b"], { steering: true })[0]).toEqual({
			exact: `${head}§3§ a `,
		});
		expect(tokens([image], { steering: true })[0]).toEqual({ exact: head });
	});

	test("a steered row loses blank lines at the edges of its text, as the host's notice template drops them", () => {
		expect(tokens(["\n a", image, "b"], { steering: true })[0]).toEqual({
			exact: `${head} a`,
		});
		expect(tokens(["a", image, "b\n "], { steering: true }).at(-1)).toEqual({
			exact: "b",
		});
		expect(tokens([" \n\n", image, "\n \n"], { steering: true })).toEqual([
			{ exact: head },
			{ open: '<IMG id="1"', selfClosing: true },
		]);
		// A blank-looking start that is not a whole line stays.
		expect(tokens(["  ", image], { steering: true })[0]).toEqual({
			exact: `${head}  `,
		});
	});
});

describe("rich row matching", () => {
	const pattern = tokens(["§3§ see ", image, " and ", image2, paste, " now"]);
	const host =
		'§3§ see <IMG id="1" size="640x480"/> and <IMG id="2"/><ATT id="3">\nbody\n</ATT> now';

	test("the host's text for the returned list matches", () => {
		expect(matchPiRichTextRow(pattern, host)).toBeUndefined();
	});

	test("a missing or changed string fails, also next to an element", () => {
		for (const changed of [
			host.slice(4),
			host.replace("§3§", "§4§"),
			`${host}\n\nhint`,
			host.replace(" and ", " or "),
			host.replace("see <IMG", "seex<IMG"),
			host.replace("/> and", "/>x and"),
			host.replace("</ATT> now", "</ATT>x now"),
		])
			expect(matchPiRichTextRow(pattern, changed)).toBeDefined();
	});

	test("an element's id is pinned and its free part holds no '>'", () => {
		expect(
			matchPiRichTextRow(pattern, host.replace('id="2"', 'id="9"')),
		).toContain("does not open");
		expect(
			matchPiRichTextRow(pattern, host.replace('size="640x480"', 'size="6>0"')),
		).toBeDefined();
		expect(
			matchPiRichTextRow(pattern, host.replace('<IMG id="2"/>', "")),
		).toBeDefined();
	});

	test("only a paste's body is free", () => {
		expect(
			matchPiRichTextRow(pattern, host.replace("body", "other body")),
		).toBeUndefined();
	});
});

describe("a wrapped paste's body, the only free text", () => {
	const paste = (n: number) => ({
		type: "paste",
		n,
		ref: n,
		wrapped: true,
		content: "x",
	});
	test("a body that contains its own closing line still matches", () => {
		const pattern = tokens(["§3§ see ", paste(1), " end"]);
		expect(
			matchPiRichTextRow(
				pattern,
				'§3§ see <ATT id="1">\nline\n</ATT>\nmore\n</ATT> end',
			),
		).toBeUndefined();
	});
	test("ambiguous: a body holding a whole fake closer and the following string is accepted, since the paste body is the only free text", () => {
		// Safe: the reading differs from the host's true row only inside the
		// paste, and the host puts text there only when its own list holds it
		// there; the plugin never changes text inside a kept list, so no edit of
		// the plugin can hide in such a reading (see matchPiRichTextRow).
		const pattern = tokens(["a ", paste(1), " end"]);
		expect(
			matchPiRichTextRow(
				pattern,
				'a <ATT id="1">\nbody\n</ATT> end and more\n</ATT> end',
			),
		).toBeUndefined();
		expect(
			matchPiRichTextRow(
				pattern,
				'a <ATT id="1">\nbody\n</ATT> end and more\n</ATT> END',
			),
		).toBeDefined();
	});
	test("a lost front or back addition is refused, even when the body holds a closing line and the lost text", () => {
		const pattern = tokens(["§3§ ", "a ", paste(1), " end", "\n\nHINT"]);
		const body = "x\n</ATT> end\n\nHINT\n§3§ a ";
		const row = (front: string, back: string) =>
			`${front}a <ATT id="1">\n${body}\n</ATT> end${back}`;
		expect(
			matchPiRichTextRow(pattern, row("§3§ ", "\n\nHINT")),
		).toBeUndefined();
		expect(matchPiRichTextRow(pattern, row("", "\n\nHINT"))).toContain(
			"part 1 of 3",
		);
		expect(matchPiRichTextRow(pattern, row("§3§ ", ""))).toBeDefined();
	});
	test("two pastes each find their own closer", () => {
		const pattern = tokens(["a ", paste(1), " mid ", paste(2), " end"]);
		expect(
			matchPiRichTextRow(
				pattern,
				'a <ATT id="1">\none\n</ATT> x\n</ATT> mid <ATT id="2">\ntwo\n</ATT> mid \n</ATT> end',
			),
		).toBeUndefined();
		expect(
			matchPiRichTextRow(
				pattern,
				'a <ATT id="1">\none\n</ATT> mid <ATT id="3">\ntwo\n</ATT> end',
			),
		).toContain("part 4 of 5");
	});
	test("over the bound the row has no plan, and a 1 MB paste with 1,000 closing lines is decided in milliseconds", () => {
		const pattern = tokens(["a ", paste(1), " end"]);
		const closers = (count: number) =>
			Array.from({ length: count }, () => "\n</ATT>").join("");
		expect(
			matchPiRichTextRow(pattern, `a <ATT id="1">\n${closers(63)}\n</ATT> end`),
		).toBeUndefined();
		expect(
			matchPiRichTextRow(pattern, `a <ATT id="1">\n${closers(64)}\n</ATT> end`),
		).toContain("more than 64 closing candidates");
		const body = Array.from(
			{ length: 1000 },
			(_, line) => `${"p".repeat(1040)}${line}\n</ATT>`,
		).join("\n");
		const text = `a <ATT id="1">\n${body}\n</ATT> end`;
		expect(text.length).toBeGreaterThan(1_000_000);
		const started = performance.now();
		expect(matchPiRichTextRow(pattern, text)).toContain("exceeds its bound");
		const elapsed = performance.now() - started;
		console.info(
			`1 MB paste with 1,000 closing lines: ${elapsed.toFixed(2)} ms`,
		);
		// Three pastes, each with 16 closers that lead on to the next one and a
		// text that fails at its very end: 16 x 16 x 16 readings exceed the steps.
		const three = tokens([paste(1), " ", paste(2), " ", paste(3)]);
		const repeat = (part: string) =>
			Array.from({ length: 16 }, () => part).join("");
		const nested = `<ATT id="1">\n${repeat('\n</ATT> <ATT id="2">\n')}${repeat('\n</ATT> <ATT id="3">\n')}${repeat("\n</ATT>")}!`;
		expect(matchPiRichTextRow(three, nested)).toContain(
			"more than 4096 matching steps",
		);
		// A bound reached on one reading stops the row, even though another
		// reading (the first paste closing one line later) would match.
		const two = tokens([paste(1), " mid ", paste(2), " end"]);
		const late = `<ATT id="1">\nA\n</ATT> mid <ATT id="2">\nB\n</ATT> mid <ATT id="2">\n${closers(64)} end`;
		expect(matchPiRichTextRow(two, late)).toContain(
			"more than 64 closing candidates",
		);
	});
});

describe("a model whose escaping a gap could split", () => {
	test("a rich row in a gpt-oss tail has no plan", () => {
		const row = user(["see ", image, " now"]);
		expect(piRichTextTailRefusal([row], true, "19.4.3")).toContain("escaping");
		expect(piRichTextTailRefusal([row], false, "19.4.3")).toBeUndefined();
		expect(
			piEncodeChainTail(
				[row],
				{ role: "assistant", content: [] },
				[],
				{
					api: "openai-codex-responses",
					provider: "openai-codex",
					id: "gpt-oss",
					identity: { class: "gpt-oss" },
					input: ["text"],
				} as never,
				"19.4.3",
			),
		).toBeUndefined();
	});
});

describe("a self-closing element", () => {
	test("must end with /> at its first >", () => {
		const pattern = tokens(["a ", image, " b"]);
		expect(
			matchPiRichTextRow(pattern, 'a <IMG id="1" size="1x1"/> b'),
		).toBeUndefined();
		expect(matchPiRichTextRow(pattern, 'a <IMG id="1"> b')).toContain(
			"does not close",
		);
		expect(matchPiRichTextRow(pattern, 'a <IMG id="1" x="y>z"/> b')).toContain(
			"does not close",
		);
	});
});

describe("continued request comparison", () => {
	test("a tail without rich rows is compared exactly as before", () => {
		const delta = [
			{ role: "user", content: [{ type: "input_text", text: "a" }] },
		];
		expect(piChainDeltaMismatch(delta, structuredClone(delta))).toBeUndefined();
		expect(
			piChainDeltaMismatch(delta, [
				{ role: "user", content: [{ type: "input_text", text: "b" }] },
			]),
		).toBe(PI_CHAIN_DELTA_DIFFERS);
	});

	test("a rich row matches by its strings and names where it failed", () => {
		const expected = [
			{
				role: "user",
				content: [
					{
						type: "input_text",
						text: new PiRichTextRowText([
							{ exact: "§3§ a " },
							{ open: '<IMG id="1"', selfClosing: true },
						]),
					},
					{
						type: "input_image",
						detail: "auto",
						image_url: "data:image/png;base64,AAAA",
					},
				],
			},
		];
		const actual = (text: string, extra: Record<string, unknown> = {}) => [
			{
				role: "user",
				content: [
					{ type: "input_text", text, ...extra },
					{
						type: "input_image",
						detail: "auto",
						image_url: "data:image/png;base64,AAAA",
					},
				],
			},
		];
		expect(
			piChainDeltaMismatch(expected, actual('§3§ a <IMG id="1"/>')),
		).toBeUndefined();
		expect(piChainDeltaMismatch(expected, actual('a <IMG id="1"/>'))).toBe(
			"rich-text user row at tail item 0 does not match: part 1 of 2 (a string of length 6) does not match at offset 0 of a text of length 15",
		);
		expect(
			piChainDeltaMismatch(
				expected,
				actual('§3§ a <IMG id="1"/>', { extra: 1 }),
			),
		).toBe(PI_CHAIN_DELTA_DIFFERS);
	});

	test("a tail whose rich row has no anchor is refused with a plain reason", () => {
		const model = {
			api: "openai-codex-responses",
			provider: "openai-codex",
			id: "gpt",
			input: ["text", "image"],
		};
		const assistant = {
			role: "assistant",
			content: [{ type: "text", text: "ok" }],
			stopReason: "stop",
			responseId: "resp_1",
			providerPayload: { type: "openaiResponsesHistory", dt: true, items: [] },
		};
		const first = { role: "user", content: [{ type: "text", text: "§1§ hi" }] };
		const before = piPreparedHistory([first], model as never);
		const prepared = piPreparedHistory(
			[first, assistant, user(["a ", secret])],
			model as never,
		);
		expect(prepared?.continuation).toBeUndefined();
		expect(prepared?.continuationRefusal).toContain("secret mention");
		const expanded = piExpandChainedRequest(
			{ input: [] },
			{ previousResponseId: "resp_1", delta: [] },
			{
				responseId: "resp_1",
				responseItems: [],
				input: [],
				prepared: before,
			} as never,
			prepared,
			{ current: undefined, resend: false },
		);
		expect(expanded).toEqual({
			refusal:
				"the user message at tail position 0 is sent from rich text and it holds a secret mention, whose text depends on the session's obfuscator",
		});
	});
});

// The cases of a contributed fix that expected the untagged row in the tail.
// With the settle step the tag reaches the wire, so the tail carries it.
describe("continued requests after the settle step", () => {
	const model = {
		api: "openai-codex-responses",
		provider: "openai-codex",
		id: "gpt-5",
		input: ["text", "image"],
	};
	const assistant = {
		role: "assistant",
		content: [{ type: "text", text: "ok" }],
	};
	const settled = (
		message: Record<string, unknown>,
		original: Record<string, unknown>,
	) => {
		const snapshot = snapshotPiRichTextRows([original], ["entry-0"]);
		if (!snapshot) throw new Error("no snapshot");
		settlePiRichTextRows({
			messages: [message],
			entryIds: ["entry-0"],
			snapshot,
			report: () => {},
		});
		return message;
	};
	const steered = () => ({
		role: "user",
		steering: true,
		attribution: "user",
		content: [{ type: "text", text: "change direction" }],
		richText: ["change direction"],
	});

	test("a tagged steered rich message carries its tag in the tail on 19.4.3 and on 19.4.1", () => {
		const message = settled(
			{
				...steered(),
				content: [{ type: "text", text: "§1§ change direction" }],
			},
			steered(),
		);
		expect("richText" in message).toBe(false);
		for (const version of ["19.4.3", "19.4.1"])
			expect(
				piEncodeChainTail([message], assistant, [], model, version),
			).toEqual([
				{
					role: "user",
					content: [
						{ type: "input_text", text: `${head}§1§ change direction` },
					],
				},
			]);
	});

	test("a host before 19.4.2 ignores a rich field: the row comes from content", () => {
		const message = {
			...steered(),
			content: [{ type: "text", text: "§1§ change direction" }],
		};
		expect(
			piEncodeChainTail([message], assistant, [], model, "19.4.1"),
		).toEqual([
			{
				role: "user",
				content: [{ type: "input_text", text: `${head}§1§ change direction` }],
			},
		]);
	});

	test("an ordinary typed rich message is encoded from its tagged content", () => {
		const original = {
			role: "user",
			content: [{ type: "text", text: "plain" }],
			richText: [{ type: "md", data: "plain" }],
		};
		const message = settled(
			{ ...original, content: [{ type: "text", text: "§1§ plain" }] },
			original,
		);
		expect(
			piEncodeChainTail([message], assistant, [], model, "19.4.3"),
		).toEqual([
			{ role: "user", content: [{ type: "input_text", text: "§1§ plain" }] },
		]);
	});

	test("a message with an image the host renders is matched by its strings and outline", () => {
		const original = {
			role: "user",
			content: [{ type: "text", text: "look " }],
			richText: ["look ", image],
		};
		const message = settled(
			{ ...original, content: [{ type: "text", text: "§1§ look " }] },
			original,
		);
		expect(message.richText).toEqual(["§1§ ", "look ", image]);
		const expected = piEncodeChainTail(
			[message],
			assistant,
			[],
			model,
			"19.4.3",
		);
		if (!expected) throw new Error("no tail");
		const wire = (text: string) => [
			{ role: "user", content: [{ type: "input_text", text }] },
		];
		expect(
			piChainDeltaMismatch(
				expected,
				wire('§1§ look <IMG id="1" size="640x480"/>'),
			),
		).toBeUndefined();
		expect(
			piChainDeltaMismatch(expected, wire('look <IMG id="1" size="640x480"/>')),
		).toContain("part 1 of 2");
	});

	test("an image-strip mark added as its own part follows a line break, in the list and in the tail model", () => {
		const png = { type: "image", mimeType: "image/png", data: "AAAA" };
		const original = {
			role: "user",
			content: [{ type: "text", text: "look  please" }, png],
			richText: ["look ", image, " please"],
		};
		const message = settled(
			{
				...original,
				content: [
					{ type: "text", text: "§1§ look  please" },
					{ type: "text", text: "[image stripped]" },
				],
			},
			original,
		);
		expect(message.richText).toEqual([
			"§1§ ",
			"look ",
			image,
			" please",
			"\n[image stripped]",
		]);
		const expected = piEncodeChainTail(
			[message],
			assistant,
			[],
			model,
			"19.4.3",
		);
		if (!expected) throw new Error("no tail");
		const wire = (text: string) => [
			{ role: "user", content: [{ type: "input_text", text }] },
		];
		expect(
			piChainDeltaMismatch(
				expected,
				wire('§1§ look <IMG id="1" size="640x480"/> please\n[image stripped]'),
			),
		).toBeUndefined();
		expect(
			piChainDeltaMismatch(
				expected,
				wire('§1§ look <IMG id="1" size="640x480"/> please[image stripped]'),
			),
		).toBeDefined();
	});

	test("a message with a secret mention has no plan in a continued request", () => {
		const original = {
			role: "user",
			content: [{ type: "text", text: "@s:s1" }],
			richText: [{ type: "secret", id: "s1" }],
		};
		const message = settled(
			{ ...original, content: [{ type: "text", text: "§1§ @s:s1" }] },
			original,
		);
		expect(message.richText).toEqual(["§1§ ", { type: "secret", id: "s1" }]);
		expect(
			piEncodeChainTail([message], assistant, [], model, "19.4.3"),
		).toBeUndefined();
	});
});
