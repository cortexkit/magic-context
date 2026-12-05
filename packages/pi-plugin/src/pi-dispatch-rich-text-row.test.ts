import { describe, expect, test } from "bun:test";
import { piExpandChainedRequest, piPreparedHistory } from "./pi-dispatch-chain";
import { PI_OMP_STEERING_TEMPLATE } from "./pi-dispatch-omp-user";
import {
	matchPiRichTextRow,
	PI_CHAIN_DELTA_DIFFERS,
	PiRichTextRowText,
	piChainDeltaMismatch,
	piRichTextRowPattern,
} from "./pi-dispatch-rich-text-row";

const image = { type: "image", n: 1, ref: 1, dims: { w: 640, h: 480 } };
const secret = { type: "secret", id: "made-up-key" };
const mention = { type: "mention", url: "issue://42", category: "vcs", label: "#42" };
const head = PI_OMP_STEERING_TEMPLATE.slice(0, PI_OMP_STEERING_TEMPLATE.indexOf("{{message}}"));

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
	test("strings and plain atoms are exact; neighbouring rendered atoms share one gap", () => {
		expect(tokens(["§3§ ", "see ", mention, " and ", image, secret, " now"])).toEqual([
			{ exact: "§3§ see issue://42 and " },
			{ gap: true },
			{ exact: " now" },
		]);
	});

	test("a list of atoms only has no anchor", () => {
		expect(piRichTextRowPattern(user([image, secret]))).toEqual({
			refusal: "it holds only atoms, so no string anchors it",
		});
	});

	test("a steered row puts the interjection notice in front", () => {
		expect(tokens(["§3§ a ", image, " b"], { steering: true })).toEqual([
			{ exact: `${head}§3§ a ` },
			{ gap: true },
			{ exact: " b" },
		]);
	});

	test("a steered row with an atom or a blank line at an edge has no plan", () => {
		for (const list of [[image, " b"], ["a ", image], ["\n a", image, "b"], ["a", image, "b\n "]])
			expect("refusal" in piRichTextRowPattern(user(list, { steering: true }))).toBe(true);
	});
});

describe("rich row matching", () => {
	const pattern = tokens(["§3§ see ", image, " and ", image, " now"]);
	const host = `§3§ see <IMG id="1" size="640x480"/> and <IMG id="2"/> now`;

	test("the host's text for the returned list matches", () => {
		expect(matchPiRichTextRow(pattern, host)).toBeUndefined();
	});

	test("a missing or changed plugin string fails", () => {
		expect(matchPiRichTextRow(pattern, host.slice(4))).toContain("string 1 of 3");
		expect(matchPiRichTextRow(pattern, host.replace("§3§", "§4§"))).toContain("string 1 of 3");
		expect(matchPiRichTextRow(pattern, `${host}\n\nhint`)).toContain("string 3 of 3");
		expect(matchPiRichTextRow(pattern, host.replace(" and ", " or "))).toContain("string 2 of 3");
	});

	test("a gap must hold text", () => {
		expect(matchPiRichTextRow(pattern, "§3§ see  and <IMG/> now")).toContain("string 2 of 3");
		expect(matchPiRichTextRow(tokens(["a", image]), "a")).toContain("trailing atom");
		expect(matchPiRichTextRow(tokens(["a", image]), "a<IMG/>")).toBeUndefined();
	});

	test("the last string is anchored at the end and the first at the start", () => {
		const twice = tokens(["x", image, "y"]);
		expect(matchPiRichTextRow(twice, "x<A>y<B>y")).toBeUndefined();
		expect(matchPiRichTextRow(twice, "x<A>y<B>")).toContain("string 2 of 2");
		expect(matchPiRichTextRow(twice, " x<A>y")).toContain("string 1 of 2");
	});
});

describe("continued request comparison", () => {
	test("a tail without rich rows is compared exactly as before", () => {
		const delta = [{ role: "user", content: [{ type: "input_text", text: "a" }] }];
		expect(piChainDeltaMismatch(delta, structuredClone(delta))).toBeUndefined();
		expect(
			piChainDeltaMismatch(delta, [{ role: "user", content: [{ type: "input_text", text: "b" }] }]),
		).toBe(PI_CHAIN_DELTA_DIFFERS);
	});

	test("a rich row matches by its strings and names where it failed", () => {
		const expected = [
			{
				role: "user",
				content: [
					{ type: "input_text", text: new PiRichTextRowText([{ exact: "§3§ a " }, { gap: true }]) },
					{ type: "input_image", detail: "auto", image_url: "data:image/png;base64,AAAA" },
				],
			},
		];
		const actual = (text: string, extra: Record<string, unknown> = {}) => [
			{
				role: "user",
				content: [
					{ type: "input_text", text, ...extra },
					{ type: "input_image", detail: "auto", image_url: "data:image/png;base64,AAAA" },
				],
			},
		];
		expect(piChainDeltaMismatch(expected, actual('§3§ a <IMG id="1"/>'))).toBeUndefined();
		expect(piChainDeltaMismatch(expected, actual("a <IMG/>"))).toBe(
			"rich-text user row at tail item 0 does not match: string 1 of 1 (length 6) not found at offset 0 of a text of length 8",
		);
		expect(piChainDeltaMismatch(expected, actual("§3§ a <IMG/>", { extra: 1 }))).toBe(
			PI_CHAIN_DELTA_DIFFERS,
		);
	});

	test("a tail whose rich row has no anchor is refused with a plain reason", () => {
		const model = { api: "openai-codex-responses", provider: "openai-codex", id: "gpt", input: ["text", "image"] };
		const assistant = {
			role: "assistant",
			content: [{ type: "text", text: "ok" }],
			stopReason: "stop",
			responseId: "resp_1",
			providerPayload: { type: "openaiResponsesHistory", dt: true, items: [] },
		};
		const first = { role: "user", content: [{ type: "text", text: "§1§ hi" }] };
		const before = piPreparedHistory([first], model as never);
		const prepared = piPreparedHistory([first, assistant, user([image])], model as never);
		expect(prepared?.continuation).toBeUndefined();
		expect(prepared?.continuationRefusal).toContain("holds only atoms");
		const expanded = piExpandChainedRequest(
			{ input: [] },
			{ previousResponseId: "resp_1", delta: [] },
			{ responseId: "resp_1", responseItems: [], input: [], prepared: before } as never,
			prepared,
			{ current: undefined, resend: false },
		);
		expect(expanded).toEqual({
			refusal:
				"the user message at tail position 0 is sent from rich text and it holds only atoms, so no string anchors it",
		});
	});
});
