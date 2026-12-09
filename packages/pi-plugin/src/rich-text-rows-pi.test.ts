import { describe, expect, test } from "bun:test";
import {
	flattenPiRichText,
	piPlainRichTextPartText,
	piRichTextRendersAtom,
	piUserRowFromRichText,
} from "./rich-text-parts-pi";
import {
	PI_RICH_TEXT_LEFT_REASONS,
	piRichTextPlainMismatchLine,
	piRichTextRowKept,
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

	test("a message without an entry id is found by its timestamp and list", () => {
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
		expect(reports).toEqual([PI_RICH_TEXT_LEFT_REASONS.unknown]);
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
		const snapshot = snapshotPiRichTextRows(messages, ["m0", "m1"]);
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
			snapshot,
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
				snapshotPiRichTextRows([user("b", ["b"])], ["m0"]),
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
					snapshot,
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
		expect(reports).toEqual([PI_RICH_TEXT_LEFT_REASONS.unknown]);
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
				snapshot,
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

describe("the kept-list answer survives every copy of a message", () => {
	const remaining = (
		message: Message,
		snapshot: ReturnType<typeof snapshotPiRichTextRows>,
		id: string | undefined,
	) => {
		// A row without an entry id is tagged under a fallback id of its own.
		const stableId = id ?? "pi-fallback-0";
		return withoutRichTextRenderedTargets(
			new Map([[1, { message: { info: { id: stableId } } }]]),
			[{ tagNumber: 1, type: "message" }],
			[message],
			() => stableId,
			snapshot,
		).size;
	};
	for (const form of ["array", "bare"] as const)
		test(`${form}: a shallow copy, a deep copy and a JSON copy are kept, by id and by value`, () => {
			const original: Message = {
				role: "user",
				content: [
					{
						type: "text",
						text: " DIFFERENT\n<system-reminder>OLD</system-reminder>",
					},
				],
				richText:
					form === "bare"
						? "HOST\n<system-reminder>OLD</system-reminder>"
						: ["HOST"],
				timestamp: 1,
			};
			const snapshot = snapshotPiRichTextRows([original], ["entry-1"]);
			const copies = [
				original,
				{ ...original },
				structuredClone(original),
				JSON.parse(JSON.stringify(original)) as Message,
			];
			for (const copy of copies)
				for (const id of ["entry-1", undefined, "entry-9"]) {
					expect(piRichTextRowKept(snapshot, copy, id)).toBe(true);
					expect(remaining(copy, snapshot, id)).toBe(0);
				}
		});

	test("a plain list whose content is its rendering is not kept, on any copy", () => {
		const original = user("see issue://42", ["see ", mention]);
		const snapshot = snapshotPiRichTextRows([original], ["entry-1"]);
		for (const copy of [original, structuredClone(original)]) {
			expect(piRichTextRowKept(snapshot, copy, "entry-1")).toBe(false);
			expect(piRichTextRowKept(snapshot, copy, undefined)).toBe(false);
			expect(remaining(copy, snapshot, "entry-1")).toBe(1);
		}
	});

	test("an id that names another row is not trusted: the row's own value decides", () => {
		const kept = user(" DIFFERENT", ["DIFFERENT"], { timestamp: 2 });
		const plain = user("see issue://42", ["see ", mention], { timestamp: 3 });
		const snapshot = snapshotPiRichTextRows(
			[kept, plain],
			["e-kept", "e-plain"],
		);
		// A shifted array hands each row the other's id.
		expect(piRichTextRowKept(snapshot, structuredClone(plain), "e-kept")).toBe(
			false,
		);
		expect(piRichTextRowKept(snapshot, structuredClone(kept), "e-plain")).toBe(
			true,
		);
	});

	test("two id-less rows with one value and different originals are left wholly alone", () => {
		const a = user("same", ["same"]);
		const b = user(" same", ["same"]);
		const snapshot = snapshotPiRichTextRows([a, b], [undefined, undefined]);
		if (!snapshot) throw new Error("no snapshot");
		const messages = [structuredClone(a), structuredClone(b)].map(
			(message) => ({
				...message,
				content: [{ type: "text", text: "§1§ same" }],
			}),
		);
		for (const message of messages)
			expect(piRichTextRowKept(snapshot, message, undefined)).toBe(true);
		const reports: string[] = [];
		const result = settlePiRichTextRows({
			messages,
			entryIds: [undefined, undefined],
			snapshot,
			report: (reason) => reports.push(reason),
		});
		expect(result.left).toBe(2);
		expect(reports).toEqual([
			PI_RICH_TEXT_LEFT_REASONS.sharedValue,
			PI_RICH_TEXT_LEFT_REASONS.sharedValue,
		]);
		for (const message of messages) expect(message.richText).toEqual(["same"]);
	});

	test("a rich row the pass did not begin with is left wholly alone", () => {
		const snapshot = snapshotPiRichTextRows([user("a", ["a"])], ["e0"]);
		const added = user("b", ["b"], { timestamp: 99 });
		expect(piRichTextRowKept(snapshot, added, undefined)).toBe(true);
		expect(piRichTextRowKept(undefined, added, undefined)).toBe(true);
	});

	test("the settle step says whether the bytes the host sends changed", () => {
		const plain = user("see issue://42", ["see ", mention]);
		const untagged = structuredClone(plain);
		expect(settle([untagged], [plain]).result.changed).toBe(false);
		const tagged = structuredClone(plain);
		tagged.content = [{ type: "text", text: "§1§ see issue://42" }];
		expect(settle([tagged], [plain]).result.changed).toBe(true);
		const rendered = user("see ", ["see ", image]);
		const unchanged = structuredClone(rendered);
		expect(settle([unchanged], [rendered]).result.changed).toBe(false);
		const listed = structuredClone(rendered);
		listed.content = [{ type: "text", text: "§2§ see " }];
		expect(settle([listed], [rendered]).result.changed).toBe(true);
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
