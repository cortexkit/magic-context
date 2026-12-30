import { afterAll, describe, expect, test } from "bun:test";
import { mkdirSync } from "node:fs";
import { createRequire } from "node:module";
import { join } from "node:path";
import { createTestTempDir } from "@magic-context/core/shared/test-temp-dir";
import {
	exerciseOmpLoggerFiles,
	pinOmpLoggerFiles,
	reportOmpLogDescriptors,
} from "./__tests__/omp-log-files";
import { matchLiftedMessage } from "./lifted-reasoning-pi";
import {
	piNativeDropWireMismatch,
	rewriteNativeAssistantTexts,
	snapshotLiftedNativeItems,
	stripEmptiedLiftedSpans,
} from "./native-replay-pi";
import {
	piPreparedStructureMismatch,
	preparePiDispatch,
} from "./pi-dispatch-structure";
import { registerOmpAssistantMessageStrip } from "./strip-tag-prefix";

// A model behind an OpenAI Responses gateway writes its reasoning inline
// (`<thinking>…</thinking>`) and echoes Magic Context's tag notation (`§N§ `)
// in front of each visible piece. Oh My Pi lifts every span into a thinking
// block and cuts the visible text into one text block per piece. Magic
// Context's assistant-message hook then removes the notation and the white
// space around each piece, and Oh My Pi drops the signature of every block
// the hook changed. It cannot copy the cleaned texts into the stored item
// (three blocks, one output_text part), so the item keeps the model's text
// and a warm request sends it. Measured on a real Oh My Pi 19.4.4 host with
// the mock provider; here each message is built with the real hook and each
// request with the pinned host's own Responses encoder.
const { dir: root, cleanup } = createTestTempDir("mc-lifted-unsigned-");
const keys = [
	"HOME",
	"XDG_CONFIG_HOME",
	"XDG_DATA_HOME",
	"XDG_CACHE_HOME",
	"XDG_STATE_HOME",
	"XDG_RUNTIME_DIR",
	"MAGIC_CONTEXT_STORAGE_DIR",
	"PI_CODING_AGENT_DIR",
];
const previous = Object.fromEntries(keys.map((key) => [key, process.env[key]]));
for (const key of keys) {
	process.env[key] = join(root, key);
	mkdirSync(process.env[key]!, { recursive: true });
}
const alias = "omp-pi-ai-18190";
await pinOmpLoggerFiles(root, [alias]);
const require = createRequire(import.meta.url);
const aiRoot = require.resolve(`${alias}/package.json`).slice(0, -12);
const { buildResponsesInput } = await import(
	`${aiRoot}src/providers/openai-shared.ts`
);
await exerciseOmpLoggerFiles([alias]);
reportOmpLogDescriptors();
afterAll(() => {
	for (const [key, value] of Object.entries(previous)) {
		if (value === undefined) delete process.env[key];
		else process.env[key] = value;
	}
	cleanup();
});

const PROVIDER = "gateway";
const modelA = {
	api: "openai-responses",
	provider: PROVIDER,
	id: "gpt-fixture-a",
	input: ["text"],
	identity: { class: "gpt" },
	compat: {},
};
const modelB = { ...modelA, id: "gpt-fixture-b" };
/** 44 UTF-16 units, as the item id of the reply reported in issue 1067. */
const ITEM_ID = `msg_${"0123456789abcdef".repeat(3).slice(0, 40)}`;
const signature = JSON.stringify({ v: 1, id: ITEM_ID });

/** The real hook as Oh My Pi runs it, on one finished reply's text parts. */
const runHook = (() => {
	let handler:
		| ((event: unknown) => { content: unknown[] } | undefined)
		| undefined;
	registerOmpAssistantMessageStrip(
		{
			on: (_event: string, registered: typeof handler) => {
				handler = registered;
			},
		},
		() => true,
	);
	return (texts: readonly string[]): string[] => {
		const content = texts.map((text) => ({ type: "text", text }));
		const result = handler!({
			message: { role: "assistant", provider: PROVIDER, content },
		});
		return ((result?.content ?? content) as { text: string }[]).map(
			(part) => part.text,
		);
	};
})();

type Segment = { thinking: string } | { piece: string };

/**
 * The blocks Oh My Pi keeps for one stored text: each span a thinking block,
 * each visible piece a text block, run through the real hook. A block whose
 * text the hook changed loses its signature (pi-coding-agent runner.ts
 * `emitAssistantMessage`); the others keep the item's.
 */
function hostBlocks(segments: readonly Segment[]): unknown[] {
	const pieces = segments.flatMap((segment) =>
		"piece" in segment ? [segment.piece] : [],
	);
	const cleaned = runHook(pieces);
	let at = 0;
	return segments.map((segment) => {
		if ("thinking" in segment)
			return { type: "thinking", thinking: segment.thinking };
		const original = pieces[at];
		const text = cleaned[at++];
		return text === original
			? { type: "text", text, textSignature: signature }
			: { type: "text", text };
	});
}

const span = (thinking: string) => `<thinking>${thinking}</thinking>`;
const storedText = (segments: readonly Segment[]) =>
	segments
		.map((segment) =>
			"thinking" in segment ? span(segment.thinking) : segment.piece,
		)
		.join("");

function storedItems(text: string, extra: unknown[] = []) {
	return [
		{
			type: "message",
			role: "assistant",
			id: ITEM_ID,
			status: "completed",
			content: [{ type: "output_text", text, annotations: [] }],
		},
		...extra,
	];
}

/** Text of exactly `length` units, no tag strings, no white space at either end. */
function fill(length: number, word: string): string {
	const text = `${word} `.repeat(Math.ceil(length / (word.length + 1)) + 1);
	return `${text.slice(0, length - 1)}.`;
}

/** Label the visible text blocks the way tagging does. */
function label(content: unknown[], first = 1201): unknown[] {
	let next = first;
	return content.map((block) =>
		(block as { type: string }).type === "text" &&
		/\S/u.test((block as { text: string }).text)
			? {
					...(block as object),
					text: `§${next++}§ ${(block as { text: string }).text}`,
				}
			: block,
	);
}

// The reply reported in issue 1067, built to the structure its reporter gave
// (lengths and offsets, no text): three `<thinking>`
// spans opening at 0, 783 and 1214 and closing at 114, 872 and 1274, one LF
// right after the second closing tag, 1759 units in all; blocks thinking(104),
// text(651), thinking(79), text(324), thinking(50), text(467). Each visible
// piece is 7 units longer than its block: a 4-digit `§NNNN§ ` before the first
// and third, and before the second an LF plus 6 units of notation (a 3-digit
// `§NNN§ ` here; `§NNNN§` with no space would do the same), all of which the
// hook removes.
const R1 = fill(104, "reason");
const R2 = fill(79, "think");
const R3 = fill(50, "plan");
const V1 = fill(651, "visible");
const V2 = fill(324, "answer");
const V3 = fill(467, "reply");
const REPORTED: Segment[] = [
	{ thinking: R1 },
	{ piece: `§1201§ ${V1}` },
	{ thinking: R2 },
	{ piece: `\n§203§ ${V2}` },
	{ thinking: R3 },
	{ piece: `§1205§ ${V3}` },
];

describe("the reported reply", () => {
	const text = storedText(REPORTED);
	const content = hostBlocks(REPORTED);

	test("is built to the reporter's structure", () => {
		expect(ITEM_ID).toHaveLength(44);
		expect(text).toHaveLength(1759);
		expect(
			[...text.matchAll(/<thinking>/gu)].map((match) => match.index),
		).toEqual([0, 783, 1214]);
		expect(
			[...text.matchAll(/<\/thinking>/gu)].map((match) => match.index),
		).toEqual([114, 872, 1274]);
		expect(text.slice(883, 884)).toBe("\n");
		expect(text.includes("\r")).toBe(false);
		expect(
			content.map((block: any) =>
				block.type === "thinking"
					? `thinking(${block.thinking.length})`
					: `text(${block.text.length})${"textSignature" in block ? "S" : ""}`,
			),
		).toEqual([
			"thinking(104)",
			"text(651)",
			"thinking(79)",
			"text(324)",
			"thinking(50)",
			"text(467)",
		]);
		// The prepared entries of the issue's refusal diagnostic: each block with
		// a 7-unit label in front.
		expect(
			label(content)
				.filter((block: any) => block.type === "text")
				.map((block: any) => block.text.length),
		).toEqual([658, 331, 474]);
	});

	test("is read exactly: every span at the reporter's offsets", () => {
		for (const blocks of [content, label(content)]) {
			const [match, ...rest] =
				matchLiftedMessage(blocks, storedItems(text), PROVIDER) ?? [];
			expect(rest).toEqual([]);
			expect(match.itemIndex).toBe(0);
			expect(match.textBlocks).toEqual([1, 3, 5]);
			expect([...match.spans]).toEqual([
				[0, [[0, 125]]],
				[1, [[783, 883]]],
				[2, [[1214, 1285]]],
			]);
			expect(match.pieces?.map((piece) => piece.span)).toEqual([
				[125, 783],
				[883, 1214],
				[1285, 1759],
			]);
		}
	});

	test("the notation without a space after the LF fits the same numbers and is read", () => {
		const other = REPORTED.map((segment) =>
			"piece" in segment && segment.piece.startsWith("\n")
				? { piece: `\n§2034§${V2}` }
				: segment,
		);
		expect(storedText(other)).toHaveLength(1759);
		expect(
			matchLiftedMessage(
				hostBlocks(other),
				storedItems(storedText(other)),
				PROVIDER,
			),
		).toHaveLength(1);
	});

	test("an LF and a 7-unit notation would make the piece 8 units longer: not this reply", () => {
		// The hook trims the LF and the space after the notation as well, so
		// a block of 324 then comes from a piece of 332 units; the reported
		// 331 rules this form out for the second piece.
		expect(runHook([`\n§1203§ ${V2}`])).toEqual([V2]);
		expect(`\n§1203§ ${V2}`).toHaveLength(332);
	});
});

describe("one to four spans, each visible piece rewritten by the hook", () => {
	for (let count = 1; count <= 4; count++)
		test(`${count} span${count > 1 ? "s" : ""}`, () => {
			const segments: Segment[] = [];
			for (let index = 0; index < count; index++)
				segments.push(
					{ thinking: `Reasoning ${index}.` },
					{ piece: `§${300 + index}§ Visible ${index}.` },
				);
			const content = hostBlocks(segments);
			expect(content.some((block: any) => "textSignature" in block)).toBe(
				false,
			);
			const [match] =
				matchLiftedMessage(
					label(content),
					storedItems(storedText(segments)),
					PROVIDER,
				) ?? [];
			expect(match?.spans.size).toBe(count);
			expect(match?.textBlocks).toHaveLength(count);
		});
});

describe("one character changed anywhere in the stored text", () => {
	// Every position of a small reply, each replaced by another character.
	// Inside an unsigned piece the echoed notation and the white space the
	// hook trims are not compared one by one (the hook removed them from the
	// block), so a change there may still read; every other position must be
	// refused.
	const segments: Segment[] = [
		{ thinking: "Plan it." },
		{ piece: "§7§ First answer." },
		{ thinking: "Check it." },
		{ piece: "\n\n§8§ Second answer.\n" },
	];
	const text = storedText(segments);
	const content = label(hostBlocks(segments));
	const removed = new Set<number>();
	for (const notation of ["§7§ ", "\n\n§8§ ", ".\n"]) {
		const at = text.indexOf(notation);
		const start = notation === ".\n" ? at + 1 : at;
		for (let offset = start; offset < at + notation.length; offset++)
			removed.add(offset);
	}

	test("control: the unchanged reply is read", () => {
		expect(
			matchLiftedMessage(content, storedItems(text), PROVIDER),
		).toHaveLength(1);
	});

	test(`every one of ${text.length} positions outside the removed notation and white space is refused`, () => {
		let refused = 0;
		for (let at = 0; at < text.length; at++) {
			if (removed.has(at)) continue;
			for (const replacement of ["x", "§", " ", "<"]) {
				if (text[at] === replacement) continue;
				const changed = text.slice(0, at) + replacement + text.slice(at + 1);
				expect(
					matchLiftedMessage(content, storedItems(changed), PROVIDER),
				).toBeUndefined();
				refused++;
			}
		}
		expect(refused).toBeGreaterThan(200);
	});

	test("a block with one character changed is refused against the stored text", () => {
		for (const index of [1, 3]) {
			const block = content[index] as { text: string };
			for (let at = 0; at < block.text.length; at++) {
				const changed = content.slice();
				changed[index] = {
					...block,
					text:
						block.text.slice(0, at) +
						(block.text[at] === "x" ? "y" : "x") +
						block.text.slice(at + 1),
				};
				expect(
					matchLiftedMessage(changed, storedItems(text), PROVIDER),
				).toBeUndefined();
			}
		}
	});
});

describe("the reading uses the hook's own cleanup", () => {
	test.each([
		"See  433 BGB.",
		"See § 433 BGB.",
	])("accepts a lifted reply saved with either cleanup: %s", (saved) => {
		const raw = storedText([
			{ thinking: "Check the law." },
			{ piece: "§12§ See § 433 BGB." },
		]);
		const content = [
			{ type: "thinking", thinking: "Check the law." },
			{ type: "text", text: saved },
		];
		expect(
			matchLiftedMessage(content, storedItems(raw), PROVIDER)?.[0]?.pieces,
		).toEqual([
			{
				contentIndex: 1,
				span: [span("Check the law.").length, raw.length],
				text: saved,
			},
		]);
	});

	// Generated stored pieces: with and without the notation, with each kind
	// of white space the hook trims, notation inside the piece, and two
	// notations. For each, the block is what the real hook makes of it; the
	// reading must accept that block and refuse it with one character changed.
	// When the hook comes to clean something the reading does not, the first
	// expectation fails.
	const spaces = [" ", "\t", "\n", "\r\n", "\u00a0", "\u2028", "\ufeff"];
	const pieces: string[] = [];
	for (const space of spaces) {
		pieces.push(`${space}§12§ Answer.`, `§12§ Answer.${space}`);
		pieces.push(`${space}§12§${space}Answer.${space}`);
	}
	pieces.push(
		"Answer.",
		"§12§ Answer.",
		"§12§Answer.",
		"Answer §12§ here.",
		"Answer here. §12§",
		"§12§ §13§ Answer.",
		"§12§ Answer §13§ here.",
		"§12 Answer.",
		"§12§§13§Answer.",
		"Answer\u00a7.",
	);

	for (const piece of pieces)
		test(JSON.stringify(piece), () => {
			const segments: Segment[] = [
				{ thinking: "Reason." },
				{ piece },
				{ thinking: "More." },
				{ piece: "§14§ Tail." },
			];
			const content = label(hostBlocks(segments));
			const items = storedItems(storedText(segments));
			expect(matchLiftedMessage(content, items, PROVIDER)).toHaveLength(1);
			const block = content[1] as { text: string };
			const changed = content.slice();
			changed[1] = { ...block, text: `${block.text}x` };
			expect(matchLiftedMessage(changed, items, PROVIDER)).toBeUndefined();
		});
});

describe("piece boundaries", () => {
	const unsigned = (text: string) => ({ type: "text", text });
	const thinking = (text: string) => ({ type: "thinking", thinking: text });

	test("a piece that holds a listed opening tag as plain text, with one way through, is read", () => {
		// The thinking block "Z" takes no span, so the second piece may start
		// at the opening tag or before it; only one start leaves a piece the
		// hook turns into the second block.
		const content = [
			unsigned("a"),
			thinking("Z"),
			unsigned("<think>Q</think>b"),
		];
		expect(
			matchLiftedMessage(content, storedItems("a<think>Q</think>b"), PROVIDER),
		).toHaveLength(1);
	});

	test("two ways through the same stored text are refused", () => {
		// "a§1§ " and "a" both clean to "a", and "§1§ <think>Q</think>b" and
		// "<think>Q</think>b" both clean to the second block: two readings.
		const content = [
			unsigned("a"),
			thinking("Z"),
			unsigned("<think>Q</think>b"),
		];
		expect(
			matchLiftedMessage(
				content,
				storedItems("a§1§ <think>Q</think>b"),
				PROVIDER,
			),
		).toBeUndefined();
	});

	test("a reply that needs more tries than the bound is refused", () => {
		const many = "<think>".repeat(5000);
		const content = [unsigned("a"), thinking("Z"), unsigned(many)];
		expect(
			matchLiftedMessage(content, storedItems(`a${many}`), PROVIDER),
		).toBeUndefined();
		// Control: the same reply with fewer openings is read.
		const fewer = "<think>".repeat(50);
		expect(
			matchLiftedMessage(
				[unsigned("a"), thinking("Z"), unsigned(fewer)],
				storedItems(`a${fewer}`),
				PROVIDER,
			),
		).toHaveLength(1);
	});
});

describe("still refused", () => {
	const text = storedText(REPORTED);
	const content = hostBlocks(REPORTED);
	const otherItem = (id: string, value: string) => ({
		type: "message",
		role: "assistant",
		id,
		content: [{ type: "output_text", text: value, annotations: [] }],
	});

	test("unsigned blocks with two stored message items", () => {
		const first = storedText(REPORTED.slice(0, 2));
		const second = storedText(REPORTED.slice(2));
		expect(
			matchLiftedMessage(
				content,
				[otherItem(ITEM_ID, first), otherItem("msg_second", second)],
				PROVIDER,
			),
		).toBeUndefined();
	});

	test("unsigned blocks beside a second, empty message item", () => {
		expect(
			matchLiftedMessage(
				content,
				storedItems(text, [otherItem("msg_empty", "")]),
				PROVIDER,
			),
		).toBeUndefined();
	});

	test("a signed block in the same message that names another item", () => {
		const mixed = content.slice();
		mixed[3] = {
			...(mixed[3] as object),
			text: V2,
			textSignature: JSON.stringify({ v: 1, id: "msg_other" }),
		};
		expect(
			matchLiftedMessage(mixed, storedItems(text), PROVIDER),
		).toBeUndefined();
	});

	test("a signed block whose phase differs from the item's", () => {
		const segments: Segment[] = [
			{ thinking: "Plan." },
			{ piece: "§9§ One." },
			{ thinking: "Check." },
			{ piece: "Two." },
		];
		const mixed = hostBlocks(segments);
		expect("textSignature" in (mixed[3] as object)).toBe(true);
		expect(
			matchLiftedMessage(mixed, storedItems(storedText(segments)), PROVIDER),
		).toHaveLength(1);
		mixed[3] = {
			...(mixed[3] as object),
			textSignature: JSON.stringify({
				v: 1,
				id: ITEM_ID,
				phase: "final_answer",
			}),
		};
		expect(
			matchLiftedMessage(mixed, storedItems(storedText(segments)), PROVIDER),
		).toBeUndefined();
	});

	test("a gateway that sends no item id: every block signed without an id", () => {
		const blocks = content.map((block: any) =>
			block.type === "text"
				? { ...block, textSignature: JSON.stringify({ v: 1 }) }
				: block,
		);
		expect(
			matchLiftedMessage(blocks, storedItems(text), PROVIDER),
		).toBeUndefined();
	});

	test("an unsigned block that still holds the notation its piece holds", () => {
		// The hook would have removed the notation, so such a block is not its
		// output, even though block and piece are equal.
		const blocks = [
			{ type: "thinking", thinking: "Plan." },
			{ type: "text", text: "One §9§ more." },
			{ type: "thinking", thinking: "Check." },
			{ type: "text", text: "Two." },
		];
		const stored =
			"<thinking>Plan.</thinking>One §9§ more.<thinking>Check.</thinking>Two.";
		expect(
			matchLiftedMessage(blocks, storedItems(stored), PROVIDER),
		).toBeUndefined();
	});

	test("a stray </think> the host deleted from an unsigned piece", () => {
		const segments: Segment[] = [
			{ thinking: "Plan." },
			{ piece: "§9§ One." },
			{ thinking: "Check." },
			{ piece: "§10§ Two." },
		];
		const blocks = hostBlocks(segments);
		const stored = storedText(segments).replace("One.", "One.</think>");
		expect(
			matchLiftedMessage(blocks, storedItems(stored), PROVIDER),
		).toBeUndefined();
	});

	test("the stored message item is not the assistant's", () => {
		const [item] = storedItems(text);
		expect(
			matchLiftedMessage(content, [{ ...item, role: "user" }], PROVIDER),
		).toBeUndefined();
	});

	test("stored text left over after the last block", () => {
		// The last block kept its signature, so it consumes exactly its own
		// text: whatever follows it in the stored item belongs to no block.
		const segments: Segment[] = [
			{ thinking: "R1" },
			{ piece: "§1§ Unsigned" },
			{ thinking: "R2" },
			{ piece: "Signed" },
		];
		const blocks = hostBlocks(segments);
		expect("textSignature" in (blocks[3] as object)).toBe(true);
		const stored = storedText(segments);
		expect(
			matchLiftedMessage(blocks, storedItems(stored), PROVIDER),
		).toHaveLength(1);
		expect(
			matchLiftedMessage(blocks, storedItems(`${stored}TRAILING`), PROVIDER),
		).toBeUndefined();
	});

	test("a block that only starts with a drop placeholder is not one", () => {
		// Only the exact `[dropped §N§]` text is Magic Context's own and
		// compared as written; anything around it makes it model text, which
		// the hook would have cleaned.
		const segments: Segment[] = [
			{ thinking: "R" },
			{ piece: "[dropped §1§]SUFFIX" },
		];
		const blocks = hostBlocks(segments);
		expect((blocks[1] as { text: string }).text).toBe("[dropped ]SUFFIX");
		const changed = blocks.slice();
		changed[1] = { type: "text", text: "[dropped §1§]SUFFIX" };
		expect(
			matchLiftedMessage(changed, storedItems(storedText(segments)), PROVIDER),
		).toBeUndefined();
	});
});

/** The assistant turn as the host hands it to the context event. */
function hostAssistant(content: unknown[], text: string): any {
	return {
		role: "assistant",
		api: modelA.api,
		provider: modelA.provider,
		model: modelA.id,
		stopReason: "stop",
		timestamp: 2,
		content: structuredClone(content),
		providerPayload: {
			type: "openaiResponsesHistory",
			provider: modelA.provider,
			dt: true,
			items: storedItems(text),
		},
	};
}

function history(assistant: unknown): any[] {
	return [
		{
			role: "user",
			content: [{ type: "text", text: "question" }],
			timestamp: 1,
		},
		assistant,
		{ role: "user", content: [{ type: "text", text: "next" }], timestamp: 4 },
	];
}

function clear(
	assistant: any,
	which: (ordinal: number) => boolean = () => true,
) {
	let ordinal = 0;
	for (const block of assistant.content)
		if (block.type === "thinking" && which(ordinal++)) block.thinking = "";
	return assistant;
}

function check(messages: unknown[], model: typeof modelA, replay: boolean) {
	const prepared = preparePiDispatch(messages, model, true, "/work");
	const input = buildResponsesInput({
		model,
		context: { systemPrompt: ["system"], messages: prepared.messages },
		strictResponsesPairing: false,
		supportsImageDetailOriginal: false,
		nativeHistory: { replay, filterReasoning: false },
	});
	return {
		mismatch: piPreparedStructureMismatch({ input }, prepared.structure),
		// The request check's separate guard for dropped blocks: the request
		// must carry each dropped block's placeholder as a part of its own.
		nativeDrop: piNativeDropWireMismatch({ input }, prepared.nativeDrops),
		wire: input
			.filter(
				(item: any) => item.type === "message" && item.role === "assistant",
			)
			.map((item: any) =>
				item.content.map((part: any) => part.text).join(""),
			) as string[],
	};
}

function expectSent(messages: unknown[], warmWire: string[]) {
	const warm = check(messages, modelA, true);
	expect(warm.mismatch).toBeUndefined();
	expect(warm.nativeDrop).toBeUndefined();
	expect(warm.wire).toEqual(warmWire);
	for (const other of [
		check(messages, modelA, false),
		check(messages, modelB, true),
	]) {
		expect(other.mismatch).toBeUndefined();
		expect(other.nativeDrop).toBeUndefined();
	}
}

const MIXED: Segment[] = [
	{ thinking: "Plan the survey." },
	{ piece: "§41§ First, the plan." },
	{ thinking: "Then check sizes." },
	{ piece: "Then the sizes." },
];

describe("request check", () => {
	for (const [name, segments] of [
		["the reported reply", REPORTED],
		[
			"notation only in the first visible piece (one block keeps its signature)",
			MIXED,
		],
	] as const) {
		const text = storedText(segments);
		const content = hostBlocks(segments);
		const visible = content
			.filter((block: any) => block.type === "text")
			.map((block: any) => block.text);

		test(`${name}: warm, cold and switched requests are sent; the warm one replays the stored text`, () => {
			const message = hostAssistant(content, text);
			message.content = label(message.content);
			expectSent(history(message), [text]);
		});

		test(`${name}: reasoning cleared, the spans and the removed notation leave the stored copy`, () => {
			const original = hostAssistant(content, text);
			const snapshot = snapshotLiftedNativeItems([original]);
			const prepared = clear(structuredClone(original));
			prepared.content = label(prepared.content);
			const before = structuredClone(prepared);
			expect(stripEmptiedLiftedSpans([prepared], snapshot).items).toBe(1);
			expectSent(history(prepared), [visible.join("")]);
			// Without the strip the warm request still sends the reasoning the
			// prepared message no longer holds, and it is refused.
			expect(check(history(before), modelA, true).mismatch).toBeDefined();
		});

		test(`${name}: reasoning of the first block only cleared, the other spans stay`, () => {
			const original = hostAssistant(content, text);
			const snapshot = snapshotLiftedNativeItems([original]);
			const prepared = clear(
				structuredClone(original),
				(ordinal) => ordinal === 0,
			);
			prepared.content = label(prepared.content);
			stripEmptiedLiftedSpans([prepared], snapshot);
			const thinking = segments.flatMap((segment) =>
				"thinking" in segment ? [segment.thinking] : [],
			);
			const kept = visible
				.map((value, index) =>
					index === 0 ? value : span(thinking[index]) + value,
				)
				.join("");
			expectSent(history(prepared), [kept]);
		});

		for (const [edit, replace] of [
			[
				"visible text dropped",
				(_text: string, index: number) =>
					index === 0 ? "[dropped §1201§]" : undefined,
			],
			[
				// In the mixed reply this is the block that kept its signature.
				"second visible block dropped",
				(_text: string, index: number) =>
					index === 1 ? "[dropped §1202§]" : undefined,
			],
			[
				"old text compressed",
				(value: string) => `${value.slice(0, 12)} (short)`,
			],
		] as const)
			for (const cleared of ["no", "before", "in place"] as const)
				test(`${name}: ${edit}${cleared === "no" ? "" : cleared === "before" ? " and reasoning cleared" : " and reasoning cleared in place, as the host's pass clears it"}, the stored copy becomes the visible blocks`, () => {
					const original = hostAssistant(content, text);
					const snapshot = snapshotLiftedNativeItems([original]);
					const source = structuredClone(original);
					// In a real pass the prepared message is a copy of the message
					// whose thinking blocks are the same objects, and reasoning
					// clearing empties them in place: the message from before the
					// pass's text edits shows the clearing too.
					const prepared =
						cleared === "in place"
							? { ...source, content: [...source.content] }
							: structuredClone(original);
					if (cleared !== "no") clear(prepared);
					prepared.content = label(prepared.content);
					let index = 0;
					const expected: string[] = [];
					for (const block of prepared.content)
						if (block.type === "text") {
							const replaced = replace(visible[index], index);
							if (replaced !== undefined) block.text = replaced;
							expected.push(replaced ?? visible[index]);
							index++;
						}
					const rewritten = new Set<string>();
					rewriteNativeAssistantTexts(prepared, source, undefined, {
						unsignedEdits: true,
						rewritten,
					});
					// With the thinking emptied in place the message no longer reads
					// at commit time; the end of the pass writes the item instead.
					expect(rewritten.size).toBe(cleared === "in place" ? 0 : 1);
					const stripped = stripEmptiedLiftedSpans(
						[prepared],
						snapshot,
						rewritten,
					);
					expect(stripped.items).toBe(cleared === "in place" ? 1 : 0);
					// One output_text part per text block, so a drop placeholder is a
					// part of its own.
					expect(
						prepared.providerPayload.items[0].content.map(
							(part: any) => part.text,
						),
					).toEqual(expected);
					expectSent(history(prepared), [expected.join("")]);
				});
	}

	test("a text block missing from the prepared reply: the stored copy is left for the check to refuse", () => {
		// The recorded blocks and the prepared ones can no longer be paired
		// one by one, so the end of the pass does not guess which text the item
		// should now hold.
		const text = storedText(REPORTED);
		const original = hostAssistant(hostBlocks(REPORTED), text);
		const snapshot = snapshotLiftedNativeItems([original]);
		const source = structuredClone(original);
		const prepared = { ...source, content: [...source.content] };
		clear(prepared);
		const first = prepared.content.findIndex(
			(block: any) => block.type === "text",
		);
		prepared.content.splice(first, 1);
		prepared.content = label(prepared.content);
		rewriteNativeAssistantTexts(prepared, source, undefined, {
			unsignedEdits: true,
		});
		expect(stripEmptiedLiftedSpans([prepared], snapshot).skipped).toBe(1);
		expect(prepared.providerPayload.items[0].content[0].text).toBe(text);
		expect(check(history(prepared), modelA, true).mismatch).toBeDefined();
	});
});

describe("request check: the same reply ending in a tool call", () => {
	// Oh My Pi 19.4.4 with the mock provider: the stored reply is the message
	// item and a function_call item; the blocks are the lifted thinking, the
	// rewritten text and the call.
	const segments: Segment[] = REPORTED.slice(0, 4);
	const text = storedText(segments);
	const call = {
		type: "toolCall",
		id: "call_probe_1|fc_probe_1",
		name: "read",
		arguments: { path: "fixture-1.txt" },
	};
	const callItem = {
		type: "function_call",
		id: "fc_probe_1",
		call_id: "call_probe_1",
		name: "read",
		arguments: '{"path":"fixture-1.txt"}',
		status: "completed",
	};
	const assistant = () => {
		const message = hostAssistant([...hostBlocks(segments), call], text);
		message.stopReason = "toolUse";
		message.providerPayload.items = storedItems(text, [callItem]);
		return message;
	};
	const withResult = (message: unknown, callId = call.id) => [
		{
			role: "user",
			content: [{ type: "text", text: "question" }],
			timestamp: 1,
		},
		message,
		{
			role: "toolResult",
			toolCallId: callId,
			toolName: "read",
			content: [{ type: "text", text: "ok" }],
			isError: false,
			timestamp: 3,
		},
		{ role: "user", content: [{ type: "text", text: "next" }], timestamp: 4 },
	];

	test("warm, cold and switched requests are sent", () => {
		const message = assistant();
		message.content = label(message.content);
		const messages = withResult(message);
		const warm = check(messages, modelA, true);
		expect(warm.mismatch).toBeUndefined();
		expect(warm.wire).toEqual([text]);
		expect(check(messages, modelA, false).mismatch).toBeUndefined();
		expect(check(messages, modelB, true).mismatch).toBeUndefined();
	});

	test("reasoning cleared: the spans and the removed notation leave the stored copy", () => {
		const original = assistant();
		const snapshot = snapshotLiftedNativeItems([original]);
		const prepared = clear(structuredClone(original));
		prepared.content = label(prepared.content);
		stripEmptiedLiftedSpans([prepared], snapshot);
		const warm = check(withResult(prepared), modelA, true);
		expect(warm.mismatch).toBeUndefined();
		expect(warm.wire).toEqual([V1 + V2]);
	});

	test("stored call items are judged exactly as for the same reply with signed blocks", () => {
		// The call rules are not part of this reading: whatever a changed,
		// missing or extra stored call item does to the request and its check,
		// it does the same for the reply whose blocks kept their signatures
		// (no notation, so the hook left them alone), which the check read
		// before this change.
		const signedSegments: Segment[] = [
			{ thinking: R1 },
			{ piece: V1 },
			{ thinking: R2 },
			{ piece: V2 },
		];
		const judge = (segmentsOf: Segment[], items: unknown[]) => {
			const stored = storedText(segmentsOf);
			const message = hostAssistant([...hostBlocks(segmentsOf), call], stored);
			message.stopReason = "toolUse";
			message.content = label(message.content);
			message.providerPayload.items = storedItems(stored, items);
			const prepared = preparePiDispatch(
				withResult(message),
				modelA,
				true,
				"/work",
			);
			const input = buildResponsesInput({
				model: modelA,
				context: { systemPrompt: ["system"], messages: prepared.messages },
				strictResponsesPairing: false,
				supportsImageDetailOriginal: false,
				nativeHistory: { replay: true, filterReasoning: false },
			});
			return {
				refused:
					piPreparedStructureMismatch({ input }, prepared.structure) !==
					undefined,
				calls: input
					.filter((item: any) => item.type === "function_call")
					.map((item: any) => item.call_id),
			};
		};
		expect(
			hostBlocks(signedSegments).every(
				(block: any) => block.type !== "text" || "textSignature" in block,
			),
		).toBe(true);
		expect(judge(segments, [callItem])).toEqual({
			refused: false,
			calls: ["call_probe_1"],
		});
		for (const items of [
			[{ ...callItem, call_id: "call_probe_2" }],
			[],
			[callItem, { ...callItem, id: "fc_probe_3", call_id: "call_probe_3" }],
		])
			expect(judge(segments, items)).toEqual(judge(signedSegments, items));
	});
});

describe("request check: one text block the hook rewrote, its item not copied back", () => {
	// Oh My Pi 18.12 to 18.18 run the hook but do not copy its cleaned text
	// into the stored item (from 18.19.0 they do, and the item then equals the
	// block), so a single rewritten block keeps the model's text, spans and
	// notation included, in its stored item.
	const segments: Segment[] = [
		{ thinking: "Plan the survey." },
		{ piece: "§51§ Survey planned." },
	];
	const text = storedText(segments);

	test("warm, cold and switched requests are sent", () => {
		const message = hostAssistant(hostBlocks(segments), text);
		expect("textSignature" in message.content[1]).toBe(false);
		message.content = label(message.content);
		expectSent(history(message), [text]);
	});
});
