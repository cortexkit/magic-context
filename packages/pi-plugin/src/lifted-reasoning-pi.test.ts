import { describe, expect, test } from "bun:test";

import {
	call,
	F,
	items,
	LIFTED_ROWS,
	lifted,
	providerSummary,
	R,
	restartedSummary,
	text,
	V,
} from "./__tests__/lifted-reasoning-rows";
import {
	isUnsignedThinking,
	matchLiftedItem,
	matchLiftedMessage,
} from "./lifted-reasoning-pi";

const label = (content: unknown[]) => {
	let tag = 2;
	return content.map((block) =>
		(block as { type: string }).type === "text" &&
		/\S/u.test((block as { text: string }).text)
			? {
					...(block as object),
					text: `§${tag++}§ ${(block as { text: string }).text}`,
				}
			: block,
	);
};

describe("lifted reasoning: every host relation matches its blocks", () => {
	for (const row of LIFTED_ROWS) {
		test(row.name, () => {
			const host = matchLiftedMessage(row.content, items(row.item));
			expect(host).toHaveLength(1);
			// The prepared message carries the §N§ labels tagging adds.
			const prepared = matchLiftedMessage(label(row.content), items(row.item));
			expect(prepared).toEqual(host);
			// Every character is either a listed tag or a block's own character:
			// taking out every span leaves exactly the visible text blocks.
			const [match] = host ?? [];
			const spans = [...match.spans.values()]
				.flat()
				.sort((a, b) => a[0] - b[0]);
			let rest = "";
			let at = 0;
			for (const [start, end] of spans) {
				rest += row.item.slice(at, start);
				at = end;
			}
			rest += row.item.slice(at);
			const visible = row.content
				.filter((block) => (block as { type: string }).type === "text")
				.map((block) => (block as { text: string }).text)
				.join("");
			expect(rest.replace("</think>", "")).toBe(visible);
		});
	}

	test("the spans name each lifted block by its thinking position", () => {
		const row = LIFTED_ROWS.find((entry) => entry.name.startsWith("two spans"));
		const [match] = matchLiftedMessage(row!.content, items(row!.item)) ?? [];
		expect([...match.spans.keys()]).toEqual([1, 2]);
		expect(match.spans.get(1)).toEqual([
			[0, `<thinking>${R}</thinking>`.length],
		]);
		expect(match.textBlocks).toEqual([2, 4]);
	});

	test("two adjacent spans both belong to the one lifted block", () => {
		const row = LIFTED_ROWS.find((entry) =>
			entry.name.startsWith("two adjacent"),
		);
		const [match] = matchLiftedMessage(row!.content, items(row!.item)) ?? [];
		expect(match.spans.get(1)).toHaveLength(2);
	});
});

describe("lifted reasoning: shapes the host leaves as text still match", () => {
	for (const [name, visible] of [
		["upper-case tags", `<THINKING>${R}</THINKING>${V}`],
		["attributed tag", `<thinking signature="x">${R}</thinking>${V}`],
		["span inside an inline code span", `\`<thinking>${R}</thinking>\`${V}`],
		["a literal </think> inside code", `\`</think>\`${V}`],
	] as const)
		test(name, () => {
			const [match] =
				matchLiftedMessage([providerSummary, text(visible)], items(visible)) ??
				[];
			expect(match.spans.size).toBe(0);
		});
});

describe("lifted reasoning: still refused", () => {
	const reporter = [providerSummary, lifted(R), text(V), call];
	for (const [name, content, item] of [
		["a tag not in the table", reporter, `<reasoning>${R}</reasoning>${V}`],
		["a listed tag in another case", reporter, `<Thinking>${R}</Thinking>${V}`],
		[
			"a lifted text that differs by one character",
			[providerSummary, lifted(`${R.slice(0, -1)}G`), text(V)],
			`<thinking>${R}</thinking>${V}`,
		],
		[
			"text before the tag that no block holds",
			reporter,
			`x<thinking>${R}</thinking>${V}`,
		],
		[
			"text between the closing and the visible text that no block holds",
			reporter,
			`<thinking>${R}</thinking>x${V}`,
		],
		[
			"a span whose block carries a signature",
			[providerSummary, { ...lifted(R), thinkingSignature: "sig" }, text(V)],
			`<thinking>${R}</thinking>${V}`,
		],
		[
			"a span whose block has a summary key",
			[providerSummary, { ...lifted(R), summary: false }, text(V)],
			`<thinking>${R}</thinking>${V}`,
		],
		[
			"visible text that differs",
			[providerSummary, lifted(R), text("Visible fixture answer")],
			`<thinking>${R}</thinking>${V}`,
		],
		[
			"a dropped text block with the original item text",
			[providerSummary, lifted(R), text("[dropped §2§]")],
			`<thinking>${R}</thinking>${V}`,
		],
		[
			"an emptied lifted block whose span is still in the item",
			[providerSummary, lifted(""), text(V)],
			`<thinking>${R}</thinking>${V}`,
		],
		[
			"an unclosed span before the last block",
			[providerSummary, lifted(R), text(V)],
			`<thinking>${R}${V}`,
		],
		[
			"a bare </think> lift that is not the item's first block",
			[providerSummary, text(F), lifted(R), text(V)],
			`${F}${R}</think>${V}`,
		],
		// Shapes the host produces that this reading does not cover.
		[
			"host shape: an empty span (the host makes no block and drops the tags)",
			[providerSummary, text(V)],
			`<think></think>${V}`,
		],
		[
			"host shape: a fence closer indented on its own line",
			[providerSummary, lifted(`${R}\n`), text(`\n${V}`)],
			`\`\`\`thinking\n${R}\n  \`\`\`\n${V}`,
		],
		[
			"host shape: a fence closer of four backticks",
			[providerSummary, lifted(`${R}\n`), text(`\n${V}`)],
			`\`\`\`thinking\n${R}\n\`\`\`\`\n${V}`,
		],
	] as const)
		test(name, () => {
			expect(
				matchLiftedMessage(content as unknown[], items(item)),
			).toBeUndefined();
		});

	test("a message whose only text is a stray </think> after a span has no text block to match", () => {
		expect(
			matchLiftedMessage(
				[providerSummary, lifted(R)],
				items(`<thinking>${R}</thinking></think>`),
			),
		).toBeUndefined();
	});
});

describe("lifted reasoning: unsigned blocks that hold no lifted reasoning", () => {
	test("17.1.7/18.2.6 after a restart without lifting: the summary block takes nothing", () => {
		const [match] =
			matchLiftedMessage([restartedSummary, text(V), call], items(V)) ?? [];
		expect(match.spans.size).toBe(0);
	});

	test("the same shape with a lifted block after it: only the lifted block takes the span", () => {
		const [match] =
			matchLiftedMessage(
				[restartedSummary, lifted(R), text(V), call],
				items(`<thinking>${R}</thinking>${V}`),
			) ?? [];
		expect([...match.spans.keys()]).toEqual([1]);
	});

	test("limit: an unsigned summary block whose text starts with the span's text takes it and is refused", () => {
		expect(
			matchLiftedMessage(
				[{ type: "thinking", thinking: `${R} and more` }, lifted(R), text(V)],
				items(`<thinking>${R}</thinking>${V}`),
			),
		).toBeUndefined();
	});

	test("an item without the reasoning a block still holds is accepted (the host rewrote the item)", () => {
		const [match] =
			matchLiftedMessage([providerSummary, lifted(R), text(V)], items(V)) ?? [];
		expect(match.spans.size).toBe(0);
	});
});

describe("lifted reasoning: item grouping", () => {
	test("a phase label travels with the item and its blocks", () => {
		const [match] =
			matchLiftedMessage(
				[providerSummary, lifted(R), text(V, "final_answer")],
				items(`<thinking>${R}</thinking>${V}`, "final_answer"),
			) ?? [];
		expect(match.spans.get(1)).toHaveLength(1);
		expect(
			matchLiftedMessage(
				[providerSummary, lifted(R), text(V, "final_answer")],
				items(`<thinking>${R}</thinking>${V}`, "commentary"),
			),
		).toBeUndefined();
	});

	const twoItems = (first: string, second: string) => [
		{
			type: "message",
			role: "assistant",
			id: "msg_a",
			content: [{ type: "output_text", text: first }],
		},
		{
			type: "message",
			role: "assistant",
			id: "msg_b",
			content: [{ type: "output_text", text: second }],
		},
	];
	const textOf = (id: string, value: string) => ({
		type: "text",
		text: value,
		textSignature: JSON.stringify({ v: 1, id }),
	});
	const between = [textOf("msg_a", "A"), lifted(R), textOf("msg_b", "B")];

	test("a lifted block between two items goes to the item whose text holds its span", () => {
		const toFirst = matchLiftedMessage(
			between,
			twoItems(`A<thinking>${R}</thinking>`, "B"),
		);
		expect(toFirst?.map((match) => match.spans.size)).toEqual([1, 0]);
		const toSecond = matchLiftedMessage(
			between,
			twoItems("A", `<thinking>${R}</thinking>B`),
		);
		expect(toSecond?.map((match) => match.spans.size)).toEqual([0, 1]);
	});

	test("no assignment matches both items: refused", () => {
		expect(
			matchLiftedMessage(
				between,
				twoItems(`A<thinking>${R}</thinking>`, `<thinking>${R}</thinking>B`),
			),
		).toBeUndefined();
	});

	test("an unsigned text block is read only against a reply with one stored message item", () => {
		// Oh My Pi's assistant-message hook removes the signature of a text
		// block whose text it changed; such a block is read against the one
		// stored message item (lifted-reasoning-unsigned.test.ts), and with
		// two stored message items there is no telling which one it came from.
		const unsigned = [providerSummary, lifted(R), { type: "text", text: V }];
		expect(
			matchLiftedMessage(unsigned, items(`<thinking>${R}</thinking>${V}`)),
		).toHaveLength(1);
		expect(
			matchLiftedMessage(unsigned, twoItems(`<thinking>${R}</thinking>`, V)),
		).toBeUndefined();
	});
});

describe("lifted reasoning: determinism", () => {
	test("a </think> the block also holds is read as its own characters", () => {
		expect(
			matchLiftedItem("a</think>b", [{ kind: "text", text: "a</think>b" }]),
		).toEqual(new Map());
		expect(
			matchLiftedItem("a</think><b", [{ kind: "text", text: "a<b" }]),
		).toEqual(new Map());
	});

	test("a lifted block stops as soon as its spans join to its text", () => {
		expect(
			matchLiftedItem(`<think>${R}</think><think></think>`, [
				{ kind: "thinking", text: R, ordinal: 0 },
			]),
		).toBeUndefined();
	});

	test("an empty block takes nothing", () => {
		expect(
			matchLiftedItem(`<think></think>${V}`, [
				{ kind: "thinking", text: "", ordinal: 0 },
				{ kind: "text", text: V },
			]),
		).toBeUndefined();
	});

	test("classification follows the live message", () => {
		expect(isUnsignedThinking(providerSummary)).toBe(false);
		expect(isUnsignedThinking(lifted(R))).toBe(true);
		expect(isUnsignedThinking({ ...lifted(R), duration: 0 })).toBe(true);
		// Our reasoning clearing leaves the key with an undefined value.
		expect(
			isUnsignedThinking({ ...lifted(""), thinkingSignature: undefined }),
		).toBe(true);
		expect(
			isUnsignedThinking({ ...providerSummary, thinkingSignature: "" }),
		).toBe(false);
		expect(isUnsignedThinking({ ...lifted(R), redacted: true })).toBe(false);
	});
});
