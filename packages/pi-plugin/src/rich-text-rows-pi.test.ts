import { describe, expect, test } from "bun:test";
import {
	flattenPiRichText,
	piPlainRichTextPartText,
	piRichTextRendersAtom,
	piUserRowFromRichText,
} from "./rich-text-parts-pi";
import {
	piRichTextPlainMismatchLine,
	piRichTextRowLeftLine,
	piRichTextRowsNeedRelease,
	settlePiRichTextRows,
	snapshotPiRichTextRows,
	withoutRichTextRenderedTargets,
} from "./rich-text-rows-pi";

const mention = {
	type: "mention",
	url: "issue://42",
	category: "vcs",
	label: "#42",
};
const image = { type: "image", n: 1, ref: 1, dims: { w: 640, h: 480 } };
const png = { type: "image", mimeType: "image/png", data: "AAAA" };

type Message = Record<string, unknown>;
const user = (
	text: string,
	richText: unknown,
	extra: Message = {},
): Message => ({
	role: "user",
	content: [{ type: "text", text }],
	richText,
	timestamp: 1,
	...extra,
});

function settle(
	messages: Message[],
	original: Message[] = messages,
	ids?: string[],
) {
	const entryIds = ids ?? messages.map((_, index) => `entry-${index}`);
	const snapshot = snapshotPiRichTextRows(structuredClone(original), entryIds);
	if (!snapshot) throw new Error("no snapshot");
	const reports: string[] = [];
	const result = settlePiRichTextRows({
		messages,
		entryIds,
		snapshot,
		report: (reason) => reports.push(reason),
	});
	return { result, reports };
}

describe("rich text parts", () => {
	test("flattening reads lists the way the host does", () => {
		expect(
			flattenPiRichText(["a", ["b", "", ["c"]], mention, "", "d"]),
		).toEqual(["abc", mention, "d"]);
		expect(flattenPiRichText("BARE")).toEqual(["BARE"]);
		expect(flattenPiRichText([])).toEqual([]);
	});

	test("plain parts are those whose model text equals their plain copy", () => {
		expect(piPlainRichTextPartText("x")).toBe("x");
		expect(piPlainRichTextPartText({ type: "md", data: "**d**" })).toBe(
			"**d**",
		);
		expect(piPlainRichTextPartText(mention)).toBe("issue://42");
		expect(
			piPlainRichTextPartText({ ...mention, url: "agent://r", agent: "r" }),
		).toBe("agent://r");
		expect(piPlainRichTextPartText({ type: "skill", name: "probe" })).toBe(
			"/skill:probe",
		);
		expect(
			piPlainRichTextPartText({ type: "model", selector: "a/b", name: "B" }),
		).toBe("^a/b");
		for (const rendered of [
			{ type: "model", selector: "a/b", name: "B", agent: "m1" },
			{ type: "secret", id: "made-up-key" },
			{ type: "secret", id: "", n: 1, ephemeral: true },
			image,
			{ type: "video", n: 1 },
			{ type: "paste", n: 1, ref: 1, wrapped: true, content: "x" },
			{ type: "paste", n: 1, content: "x" },
			{ type: "future-kind" },
		])
			expect(piPlainRichTextPartText(rendered)).toBeUndefined();
	});

	test("a model mention without a selector renders as nothing, as the host's plain copy does", () => {
		expect(
			piPlainRichTextPartText({ type: "model", selector: "", name: "B" }),
		).toBe("");
		expect(piPlainRichTextPartText({ type: "model", name: "B" })).toBe("");
	});

	test("the host reads the field only when it is truthy", () => {
		expect(piUserRowFromRichText(user("a", ["a"]))).toBe(true);
		expect(piUserRowFromRichText(user("a", []))).toBe(true);
		expect(piUserRowFromRichText(user("a", ""))).toBe(false);
		expect(
			piUserRowFromRichText({ ...user("a", ["a"]), role: "developer" }),
		).toBe(false);
		expect(piRichTextRendersAtom(user("a ", ["a ", image]))).toBe(true);
		expect(piRichTextRendersAtom(user("a issue://42", ["a ", mention]))).toBe(
			false,
		);
	});
});

describe("settling rich user rows", () => {
	test("a list of plain parts loses the field and keeps the plugin's content", () => {
		const message = user("§3§ a issue://42 b", ["a ", mention, " b"]);
		const { result } = settle(
			[message],
			[user("a issue://42 b", ["a ", mention, " b"])],
		);
		expect(result.deleted).toBe(1);
		expect("richText" in message).toBe(false);
		expect(message.content).toEqual([
			{ type: "text", text: "§3§ a issue://42 b" },
		]);
	});

	test("an empty or nested plain list is deleted, never returned empty", () => {
		const empty = user("x", []);
		const nested = user("§1§ ab", [["a", ["b"]]]);
		settle([empty, nested], [user("x", []), user("ab", [["a", ["b"]]])]);
		expect("richText" in empty).toBe(false);
		expect("richText" in nested).toBe(false);
	});

	test("a rendered atom keeps the list; front and back additions go around it", () => {
		const original = user("see  now", ["see ", image, " now"], {
			content: [{ type: "text", text: "see  now" }, png],
		});
		const message = structuredClone(original);
		message.content = [
			{
				type: "text",
				text: "§5§ <!-- +2h -->\nsee  now\n\n<ctx-search-hint>H</ctx-search-hint>",
			},
			{ type: "text", text: "[image stripped]" },
		];
		const { result } = settle([message], [original]);
		expect(result.listed).toBe(1);
		expect(message.richText).toEqual([
			"§5§ <!-- +2h -->\n",
			"see ",
			image,
			" now",
			"\n\n<ctx-search-hint>H</ctx-search-hint>\n[image stripped]",
		]);
	});

	test("text the user typed that looks like a tag stays part of the original", () => {
		const original = user("§9§ typed ", ["§9§ typed ", image]);
		const message = structuredClone(original);
		message.content = [{ type: "text", text: "§4§ §9§ typed " }];
		settle([message], [original]);
		expect(message.richText).toEqual(["§4§ ", "§9§ typed ", image]);
	});

	test("an empty original takes every front addition in front", () => {
		const original = user("", [image]);
		const message = structuredClone(original);
		message.content = [{ type: "text", text: "§2§ <!-- +3h -->" }];
		settle([message], [original]);
		expect(message.richText).toEqual(["§2§ <!-- +3h -->", image]);
	});

	test("a dropped message with a rendered atom loses the field", () => {
		const original = user("see ", ["see ", image]);
		const message = structuredClone(original);
		message.content = [{ type: "text", text: "[dropped §7§]" }];
		const { result } = settle([message], [original]);
		expect(result.deleted).toBe(1);
		expect("richText" in message).toBe(false);
	});

	test("an inner change leaves the list as the host made it and is reported", () => {
		const original = user("alpha beta ", ["alpha beta ", image]);
		const message = structuredClone(original);
		message.content = [{ type: "text", text: "§3§ alpha b " }];
		const { result, reports } = settle([message], [original]);
		expect(result.left).toBe(1);
		expect(reports).toEqual(["its text was changed inside"]);
		expect(message.richText).toEqual(original.richText);
	});

	test("an unchanged message keeps its list as it is", () => {
		const original = user("see ", ["see ", image]);
		const message = structuredClone(original);
		const before = message.richText;
		settle([message], [original]);
		expect(message.richText).toBe(before);
	});

	test("a message without an entry id is found by its list", () => {
		const original = user("see ", ["see ", image]);
		const snapshot = snapshotPiRichTextRows([original], [undefined]);
		if (!snapshot) throw new Error("no snapshot");
		const message = {
			...original,
			content: [{ type: "text", text: "§1§ see " }],
		};
		settlePiRichTextRows({
			messages: [message],
			entryIds: [undefined],
			snapshot,
			report: () => {},
		});
		expect(message.richText).toEqual(["§1§ ", "see ", image]);
	});

	test("a list that is no longer the host's own is served as saved", () => {
		const original = user("see ", ["see ", image]);
		const saved = {
			...structuredClone(original),
			richText: ["§1§ ", "see ", image],
		};
		saved.content = [{ type: "text", text: "§1§ see " }];
		settle([saved], [original]);
		expect(saved.richText).toEqual(["§1§ ", "see ", image]);
	});

	test("a rendered message whose original is unknown is reported and left alone", () => {
		const message = user("§1§ see ", ["see ", image]);
		const snapshot = snapshotPiRichTextRows(
			[user("other", ["other"])],
			["entry-x"],
		);
		if (!snapshot) throw new Error("no snapshot");
		const reports: string[] = [];
		settlePiRichTextRows({
			messages: [message],
			entryIds: ["entry-y"],
			snapshot,
			report: (r) => reports.push(r),
		});
		expect(reports).toEqual(["the message's original is unknown"]);
		expect(message.richText).toEqual(["see ", image]);
	});

	test("messages without richText are not touched and leave no snapshot", () => {
		const plain = {
			role: "user",
			content: [{ type: "text", text: "x" }],
			timestamp: 1,
		};
		expect(snapshotPiRichTextRows([plain], ["entry-0"])).toBeUndefined();
	});

	test("the left-alone line is written once per session", () => {
		expect(piRichTextRowLeftLine("rich-once", "r")).toContain(
			"left as the host made it",
		);
		expect(piRichTextRowLeftLine("rich-once", "r")).toBeUndefined();
	});
});

describe("inner edits skip rendered rich messages", () => {
	const target = (id: string) => ({ message: { info: { id } } });
	test("only message tags of rendered rich user messages are removed", () => {
		const messages = [user("a ", ["a ", image]), user("b", ["b"])];
		const targets = new Map([
			[1, target("m0")],
			[2, target("m0")],
			[3, target("m1")],
		]);
		const filtered = withoutRichTextRenderedTargets(
			targets,
			[
				{ tagNumber: 1, type: "message" },
				{ tagNumber: 2, type: "tool" },
				{ tagNumber: 3, type: "message" },
			],
			messages,
			(_, index) => `m${index}`,
		);
		expect([...filtered.keys()]).toEqual([2, 3]);
	});

	test("the same map comes back when no message renders an atom", () => {
		const targets = new Map([[1, target("m0")]]);
		expect(
			withoutRichTextRenderedTargets(
				targets,
				[{ tagNumber: 1, type: "message" }],
				[user("b", ["b"])],
				() => "m0",
			),
		).toBe(targets);
	});
});

describe("plain lists whose content is not their rendering (R2a)", () => {
	const list = [
		"see ",
		{ type: "mention", url: "issue://42", category: "vcs", label: "#42" },
		" now",
	];
	const rendering = "see issue://42 now";
	const variants: [string, unknown[]][] = [
		["leading white space", [{ type: "text", text: ` ${rendering}` }]],
		["trailing white space", [{ type: "text", text: `${rendering}\n` }]],
		[
			"one character inside",
			[{ type: "text", text: rendering.replace("42", "43") }],
		],
		[
			"an extra text part",
			[
				{ type: "text", text: rendering },
				{ type: "text", text: "EXTRA" },
			],
		],
	];
	for (const [name, content] of variants)
		test(`${name}: the list is kept, the tag goes in front, inner edits skip it`, () => {
			const original = { role: "user", content, richText: list, timestamp: 1 };
			const snapshot = snapshotPiRichTextRows([original], ["e0"]);
			if (!snapshot) throw new Error("no snapshot");
			expect(snapshot.plainMismatches.length).toBe(1);
			const message = structuredClone(original) as Message;
			message.richText = original.richText;
			const texts = (content as { text: string }[]).map((part) => part.text);
			message.content = [
				{ type: "text", text: `§3§ ${texts[0]}` },
				...texts.slice(1).map((text) => ({ type: "text", text })),
			];
			const targets = new Map([[1, { message: { info: { id: "m0" } } }]]);
			expect(
				withoutRichTextRenderedTargets(
					targets,
					[{ tagNumber: 1, type: "message" }],
					[message],
					() => "m0",
				).size,
			).toBe(0);
			settlePiRichTextRows({
				messages: [message],
				entryIds: ["e0"],
				snapshot,
				report: () => {},
			});
			expect(message.richText).toEqual(["§3§ ", ...list]);
		});

	test("equal content stays on the delete path and leaves no mismatch", () => {
		const original = {
			role: "user",
			content: [{ type: "text", text: rendering }],
			richText: list,
			timestamp: 1,
		};
		const snapshot = snapshotPiRichTextRows([original], ["e0"]);
		if (!snapshot) throw new Error("no snapshot");
		expect(snapshot.plainMismatches).toEqual([]);
		const message = {
			...structuredClone(original),
			richText: original.richText,
			content: [{ type: "text", text: `§3§ ${rendering}` }],
		};
		settlePiRichTextRows({
			messages: [message],
			entryIds: ["e0"],
			snapshot,
			report: () => {},
		});
		expect("richText" in message).toBe(false);
	});

	test("a plain list without a known original is left as the host made it", () => {
		const message = user("§1§ a", ["a"]);
		const snapshot = snapshotPiRichTextRows([user("b", ["b"])], ["other"]);
		if (!snapshot) throw new Error("no snapshot");
		const reports: string[] = [];
		settlePiRichTextRows({
			messages: [message],
			entryIds: ["e9"],
			snapshot,
			report: (r) => reports.push(r),
		});
		expect(message.richText).toEqual(["a"]);
		expect(reports).toEqual(["the message's original is unknown"]);
	});

	test("only a non-empty list of plain parts is counted for the mismatch line", () => {
		// A rendered list and an empty list are not plain lists whose content
		// differed (the first is kept anyway, the second always deleted).
		const snapshot = snapshotPiRichTextRows(
			[user("other", ["see ", image]), user("other", [])],
			["e0", "e1"],
		);
		expect(snapshot?.plainMismatches).toEqual([]);
	});

	test("a bare-string list whose content differs is kept in every respect: inner edits skip it", () => {
		const message: Message = {
			role: "user",
			content: [{ type: "text", text: "DIFFERENT" }],
			richText: "HOST_LIST",
			timestamp: 1,
		};
		const snapshot = snapshotPiRichTextRows([message], ["e0"]);
		if (!snapshot) throw new Error("no snapshot");
		expect(snapshot.plainMismatches.length).toBe(1);
		const targets = new Map([[1, { message: { info: { id: "e0" } } }]]);
		expect(
			withoutRichTextRenderedTargets(
				targets,
				[{ tagNumber: 1, type: "message" }],
				[message],
				() => "e0",
			).size,
		).toBe(0);
		message.content = [{ type: "text", text: "§1§ DIFFERENT" }];
		settlePiRichTextRows({
			messages: [message],
			entryIds: ["e0"],
			snapshot,
			report: () => {},
		});
		expect(message.richText).toEqual(["§1§ ", "HOST_LIST"]);
	});

	test("an empty list with content is deleted and content is sent (a named exception: the host would send no row)", () => {
		const original = user("NONEMPTY", []);
		const message = structuredClone(original);
		message.content = [{ type: "text", text: "§1§ NONEMPTY" }];
		const { result } = settle([message], [original]);
		expect(result.deleted).toBe(1);
		expect("richText" in message).toBe(false);
		expect(message.content).toEqual([{ type: "text", text: "§1§ NONEMPTY" }]);
	});

	test("the mismatch line names lengths only, once per session", () => {
		const line = piRichTextPlainMismatchLine("rich-mismatch", [
			{ content: 19, rendering: 18 },
		]);
		expect(line).toContain("content=19 rendering=18");
		expect(
			piRichTextPlainMismatchLine("rich-mismatch", [
				{ content: 19, rendering: 18 },
			]),
		).toBeUndefined();
	});
});

describe("the release rule", () => {
	const thinking = (timestamp?: number) => ({
		role: "assistant",
		content: [{ type: "thinking", thinking: "t" }],
		...(timestamp === undefined ? {} : { timestamp }),
	});
	const rule = (
		messages: unknown[],
		settledAt: number | undefined,
		stripped: string[] = [],
	) =>
		piRichTextRowsNeedRelease({
			messages,
			entryIds: messages.map((_, index) => `e${index}`),
			stripped: new Set(stripped),
			settledAt,
		});
	test("a rich row in front of thinking stamped before T releases; at or after T it does not", () => {
		expect(rule([user("a", ["a"]), thinking(5)], 10)).toBe(true);
		expect(rule([user("a", ["a"]), thinking(10)], 10)).toBe(false);
		expect(rule([user("a", ["a"]), thinking(11)], 10)).toBe(false);
	});
	test("without T every thinking behind a rich row counts", () => {
		expect(rule([user("a", ["a"]), thinking(50)], undefined)).toBe(true);
		// Positive infinity too: no stamp is kept while no T is stored.
		expect(
			rule([user("a", ["a"]), thinking(Number.POSITIVE_INFINITY)], undefined),
		).toBe(true);
	});
	test("thinking in front of the rich row, or with no rich row, does not count", () => {
		expect(rule([thinking(5), user("a", ["a"])], 10)).toBe(false);
		expect(rule([{ role: "user", content: "a" }, thinking(5)], 10)).toBe(false);
	});
	test("thinking a persisted strip already removed does not count", () => {
		expect(rule([user("a", ["a"]), thinking(5)], 10, ["e1"])).toBe(false);
	});
	test("a message without a timestamp counts as earlier than T", () => {
		expect(rule([user("a", ["a"]), thinking()], 10)).toBe(true);
		// Only a number counts as a stamp: a numeric string does not.
		expect(
			rule(
				[user("a", ["a"]), { ...thinking(), timestamp: "99999999999999" }],
				10,
			),
		).toBe(true);
	});
});
