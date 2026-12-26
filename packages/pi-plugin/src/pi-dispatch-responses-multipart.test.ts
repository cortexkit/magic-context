import { expect, test } from "bun:test";
import { IssuePrivacy } from "../../cli/src/lib/issue-privacy";
import {
	piNativeDropWireMismatch,
	rewriteNativeAssistantTexts,
} from "./native-replay-pi";
import { logPiDispatchMismatch } from "./pi-dispatch-diagnostic";
import {
	piPreparedStructureMismatch,
	preparePiDispatch,
} from "./pi-dispatch-structure";

const model = { api: "openai-responses", provider: "mock", id: "mock-model" };
const base = {
	role: "assistant",
	api: model.api,
	provider: model.provider,
	model: model.id,
	stopReason: "stop",
	timestamp: 2,
};
const block = (text: string, id = "msg_1", phase = "commentary") => ({
	type: "text",
	text,
	textSignature: JSON.stringify({ v: 1, id, phase }),
});
const item = (texts: string[], phase = "commentary", id = "msg_1") => ({
	type: "message",
	role: "assistant",
	id,
	phase,
	status: "completed",
	content: texts.map((text) => ({
		type: "output_text",
		text,
		annotations: [],
	})),
});
type Item = ReturnType<typeof item>;
const prompt = (suffix: string) => `1067 minimal ${suffix}`;
const preparedUser = (suffix: string) => ({
	role: "user",
	content: prompt(suffix),
	timestamp: 1,
});
const wireUser = (suffix: string) => ({
	role: "user",
	content: [{ type: "input_text", text: prompt(suffix) }],
});
const wire = (...items: (Omit<Item, "phase"> & { phase?: string })[]) => ({
	input: [wireUser("first"), ...items, wireUser("second")],
});
const prepared = (assistant: typeof base & { content: unknown[] }) =>
	preparePiDispatch(
		[preparedUser("first"), assistant, preparedUser("second")],
		model,
		true,
	);
const check = (texts: string[], ...items: Item[]) =>
	piPreparedStructureMismatch(
		wire(...items),
		prepared({
			...base,
			content: texts.map((text, i) => block(text, `msg_${i + 1}`)),
		}).structure,
	);

test("Responses accepts one item with two output_text parts as one typed block", () => {
	expect(check(["firstsecond"], item(["first", "second"]))).toBeUndefined();
});

test("Responses accepts one item with three output_text parts as one typed block", () => {
	expect(
		check(["firstsecondthird"], item(["first", "second", "third"])),
	).toBeUndefined();
});

test("Responses refuses a multipart item's different phase", () => {
	expect(
		check(["firstsecond"], item(["first", "second"], "final_answer")),
	).toContain("comparison=assistant text");
});

test("Responses refuses a character edit in the second part", () => {
	expect(check(["firstsecond"], item(["first", "seconD"]))).toContain(
		"comparison=assistant text",
	);
});

test("Responses refuses swapped message items in the same assistant row", () => {
	expect(
		check(
			["firstsecond", "third"],
			item(["third"], "commentary", "msg_2"),
			item(["first", "second"]),
		),
	).toContain("comparison=assistant text");
});

test("Responses refuses redistributing the same text across message items", () => {
	expect(
		check(
			["firstsecond"],
			item(["first"]),
			item(["second"], "commentary", "msg_2"),
		),
	).toContain("comparison=assistant text");
});

test("dispatch accepts an unlabelled multipart item when the prepared native copy is unlabelled", () => {
	const native = item(["first", "second"]);
	const message = {
		...base,
		content: [block("§2§ firstsecond")],
		providerPayload: {
			type: "openaiResponsesHistory",
			dt: true,
			items: [native],
		},
	};
	expect(
		piPreparedStructureMismatch(wire(native), prepared(message).structure),
	).toBeUndefined();
});

for (const signed of [true, false]) {
	test(`multipart Responses native binding rewrites ${signed ? "a signed" : "an unsigned"} drop as one part`, () => {
		const native = item(["first", "second"]);
		const first = {
			...native.content[0],
			logprobs: [],
			annotations: [{ type: "url_citation" }],
		};
		const original = { ...native, content: [first, native.content[1]] };
		const text = signed
			? block("firstsecond")
			: { type: "text", text: "firstsecond" };
		const previous = {
			...base,
			content: [text],
			providerPayload: {
				type: "openaiResponsesHistory",
				dt: true,
				items: [original],
			},
		};
		const placeholder = "[dropped §2§]";
		const edited = { ...previous, content: [{ ...text, text: placeholder }] };
		rewriteNativeAssistantTexts(edited, previous, undefined, {
			unsignedEdits: true,
		});
		const receipt = prepared(edited);
		const body = wire(...edited.providerPayload.items);
		expect(piNativeDropWireMismatch(body, receipt.nativeDrops)).toBeUndefined();
		expect(
			piPreparedStructureMismatch(body, receipt.structure),
		).toBeUndefined();
		expect(edited.providerPayload.items).toEqual([
			{ ...original, content: [{ ...first, text: placeholder }] },
		]);
		expect(
			previous.providerPayload.items[0].content.map((part) => part.text),
		).toEqual(["first", "second"]);
	});
}

const splitNative = item(["first", "second"]);
const refusalPart = { type: "refusal", refusal: "no" };

function rewriteSplitDrop(
	text: { type: string; text: string },
	parts: unknown[],
	{ omp = true, replacement = "[dropped §2§]" } = {},
) {
	const previous = {
		...base,
		content: [text],
		providerPayload: {
			type: "openaiResponsesHistory",
			dt: true,
			items: [{ ...splitNative, content: parts }],
		},
	};
	const edited = { ...previous, content: [{ ...text, text: replacement }] };
	rewriteNativeAssistantTexts(edited, previous, undefined, {
		unsignedEdits: omp,
	});
	return { edited, previous };
}

test("a signed multipart item with a refusal part is not collapsed", () => {
	const parts = [...splitNative.content, refusalPart];
	const { edited } = rewriteSplitDrop(block("firstsecondno"), parts);
	expect(edited.providerPayload.items[0].content).toEqual(parts);
});

test("a signed multipart item with a refusal part stays intact even if its output texts match", () => {
	const parts = [...splitNative.content, refusalPart];
	const { edited } = rewriteSplitDrop(block("firstsecond"), parts);
	expect(edited.providerPayload.items[0].content).toEqual(parts);
});

test("a signed multipart item whose parts do not join to the block is not collapsed", () => {
	const { edited } = rewriteSplitDrop(
		block("firstsecondX"),
		splitNative.content,
	);
	expect(edited.providerPayload.items[0].content).toEqual(splitNative.content);
});

test("plain Pi never collapses a signed multipart item", () => {
	const { edited } = rewriteSplitDrop(
		block("firstsecond"),
		splitNative.content,
		{ omp: false },
	);
	expect(edited.providerPayload.items[0].content).toEqual(splitNative.content);
});

test("an unsigned multipart item with a refusal part is not rewritten", () => {
	const parts = [...splitNative.content, refusalPart];
	const { edited } = rewriteSplitDrop(
		{ type: "text", text: "firstsecondno" },
		parts,
	);
	expect(edited.providerPayload.items[0].content).toEqual(parts);
});

test("an unchanged multipart text is not rewritten", () => {
	const { edited, previous } = rewriteSplitDrop(
		block("firstsecond"),
		splitNative.content,
		{ replacement: "firstsecond" },
	);
	expect(edited.providerPayload).toBe(previous.providerPayload);
});

test("a wire item with no parts adds no assistant text entry", () => {
	expect(
		check(["firstsecond"], item([], "commentary", "msg_empty"), splitNative),
	).toBeUndefined();
});

test("a prepared native item with no parts does not consume the next signed block", () => {
	const turn = signedTurn({
		item: splitNative,
		preparedText: "§2§ firstsecond",
	});
	turn.providerPayload.items.unshift(item([], "commentary", "msg_empty"));
	expect(
		piPreparedStructureMismatch(wire(splitNative), prepared(turn).structure),
	).toBeUndefined();
});

for (const staleParts of [["firstsecond"], ["first", "second"]]) {
	test(`native-drop check rejects stale text in ${staleParts.length} part(s) even if an unmodeled request quotes the placeholder`, () => {
		const native = item(staleParts);
		const placeholder = "[dropped §2§]";
		const search = { type: "web_search_call", id: "ws_1", status: "completed" };
		const dropped = signedTurn({ item: native, preparedText: placeholder });
		const quoted = item([placeholder], "commentary", "msg_copy");
		const receipt = preparePiDispatch(
			[
				preparedUser("first"),
				{
					...dropped,
					providerPayload: {
						...dropped.providerPayload,
						items: [search, native],
					},
				},
				preparedUser("second"),
				signedTurn({ item: quoted, preparedText: `I saw ${placeholder}` }),
				preparedUser("third"),
			],
			model,
			true,
		);
		const body = {
			input: [
				wireUser("first"),
				search,
				native,
				wireUser("second"),
				quoted,
				wireUser("third"),
			],
		};
		expect(receipt.structure?.structuralSkipReason).toBeDefined();
		expect(piNativeDropWireMismatch(body, receipt.nativeDrops)).toBe(
			"message=1 comparison=native_drop",
		);
	});
}

test("the native-drop check still requires the placeholder in a single part", () => {
	const native = item(["[dropped ", "§2§]"]);
	expect(
		piNativeDropWireMismatch(wire(native), [
			{ message: 1, placeholder: "[dropped §2§]" },
		]),
	).toBe("message=1 comparison=native_drop");
});

const privateText = "private😀firstsecond";
const changedText = "private😀firstseconD";
function diagnose(...items: Item[]): string[] {
	const receipt = prepared({
		...base,
		content: [block(privateText), block("tail", "msg_2")],
	});
	const body = wire(...items);
	const mismatch = piPreparedStructureMismatch(body, receipt.structure);
	const lines: string[] = [];
	if (mismatch)
		logPiDispatchMismatch(body, receipt.structure, mismatch, (line) =>
			lines.push(line),
		);
	return lines;
}

test("Responses phase-only diagnostic reports matching hashes, different phases and real row counts", () => {
	const [row, entries] = diagnose(
		item(["private😀first", "second"], "final_answer"),
		item(["tail"], "commentary", "msg_2"),
	);
	expect(row).toContain(
		"expectedCurrent role=assistant parts=2 kinds=1 chars=24",
	);
	expect(row).toContain(
		"actualCurrent role=assistant parts=2 kinds=1 chars=24",
	);
	expect(row).toContain("comparison=assistant text");
	expect(entries).toContain(
		"firstEntry=0 difference=phase expectedCount=2 actualCount=2",
	);
	expect(entries).toContain(
		"expectedEntries[utf16/phase/sha256-8]=20/commentary/21374087,4/commentary/0c62f876",
	);
	expect(entries).toContain(
		"actualEntries[utf16/phase/sha256-8]=20/final_answer/21374087,4/commentary/0c62f876",
	);
});

test("Responses text-change diagnostic reports different hashes but never the input text", () => {
	const lines = diagnose(
		item([changedText]),
		item(["tail"], "commentary", "msg_2"),
	);
	const diagnostic = lines.join("\n");
	expect(diagnostic).toContain(
		"firstEntry=0 difference=text expectedCount=2 actualCount=2",
	);
	expect(diagnostic).toContain("20/commentary/21374087");
	expect(diagnostic).toContain("20/commentary/6c1ace5f");
	expect(diagnostic).not.toContain(privateText);
	expect(diagnostic).not.toContain(changedText);
	const report = new IssuePrivacy({}).logLine(
		`[2026-11-10T20:00:00.000Z] ${lines[1]}`,
	);
	expect(report).toContain("difference=text");
	expect(report).not.toContain("21374087");
	expect(report).not.toContain("6c1ace5f");
});

test("Responses text-count diagnostic points to the first missing item", () => {
	const [, entries] = diagnose(item([privateText]));
	expect(entries).toContain(
		"firstEntry=1 difference=count expectedCount=2 actualCount=1",
	);
});

function signedTurn(...items: { item: Item; preparedText: string }[]) {
	return {
		...base,
		content: items.map(({ item: native, preparedText }) =>
			block(preparedText, native.id, native.phase),
		),
		providerPayload: {
			type: "openaiResponsesHistory",
			dt: true,
			items: items.map(({ item: native }) => native),
		},
	};
}

test("signed text choices stay in the native slots after a whitespace-only item is omitted", () => {
	const a = item(["a"], "commentary", "msg_a");
	const b = item(["b"], "commentary", "msg_b");
	const aTyped = item(["§2§ a"], "commentary", a.id);
	const bTyped = item(["§3§ b"], "commentary", b.id);
	const receipt = prepared(
		signedTurn(
			{ item: item([" "], "commentary", "msg_blank"), preparedText: " " },
			{ item: a, preparedText: "§2§ a" },
			{ item: b, preparedText: "§3§ b" },
		),
	).structure;
	expect(
		piPreparedStructureMismatch(wire(a, { ...aTyped, id: b.id }), receipt) ??
			"accepted unexpectedly",
	).toContain("comparison=assistant text");
	for (const pair of [
		[a, b],
		[aTyped, bTyped],
		[a, bTyped],
	]) {
		expect(piPreparedStructureMismatch(wire(...pair), receipt)).toBeUndefined();
	}
});

test("adjacent signed messages keep their own text choice when they merge into one row", () => {
	const a = item(["a"], "commentary", "msg_a");
	const b = item(["b"], "commentary", "msg_b");
	const bTyped = item(["§2§ b"], "commentary", b.id);
	for (const firstText of ["§1§ a", "a"]) {
		const receipt = preparePiDispatch(
			[
				preparedUser("first"),
				signedTurn({ item: a, preparedText: firstText }),
				{ ...signedTurn({ item: b, preparedText: "§2§ b" }), timestamp: 3 },
				preparedUser("second"),
			],
			model,
			true,
		).structure;
		expect(
			piPreparedStructureMismatch(wire({ ...bTyped, id: a.id }, b), receipt) ??
				"accepted unexpectedly",
		).toContain("comparison=assistant text");
		for (const pair of [
			[a, b],
			[item([firstText], "commentary", a.id), bTyped],
			[a, bTyped],
		]) {
			expect(
				piPreparedStructureMismatch(wire(...pair), receipt),
			).toBeUndefined();
		}
	}
});

test("a matching native payload without a message provider gets no signed typed alternative", () => {
	const native = item(["short"]);
	const turn = signedTurn({ item: native, preparedText: "§2§ short" });
	const receipt = prepared({
		...turn,
		provider: undefined,
		providerPayload: { ...turn.providerPayload, provider: model.provider },
	}).structure;
	const { phase: _phase, ...phaseLess } = item(["§2§ short"]);
	expect(piPreparedStructureMismatch(wire(native), receipt)).toBeUndefined();
	expect(
		piPreparedStructureMismatch(wire(phaseLess), receipt) ??
			"accepted unexpectedly",
	).toContain("comparison=assistant text");
});

const signedNative = item(["visible"]);
const signedTyped = "§2§ visible";
const signedReceipt = () =>
	prepared(signedTurn({ item: signedNative, preparedText: signedTyped }));

test("signed Responses accepts the exact unlabelled native pair", () => {
	expect(
		piPreparedStructureMismatch(wire(signedNative), signedReceipt().structure),
	).toBeUndefined();
});

test("signed Responses accepts the exact prepared typed pair", () => {
	const receipt = signedReceipt().structure;
	expect(
		piPreparedStructureMismatch(wire(item([signedTyped])), receipt),
	).toBeUndefined();
});

test("signed multipart Responses accepts native parts or the exact prepared typed pair", () => {
	const native = item(["first", "second"]);
	const typed = "§2§ firstsecond";
	const receipt = prepared(signedTurn({ item: native, preparedText: typed }));
	expect(
		piPreparedStructureMismatch(wire(native), receipt.structure),
	).toBeUndefined();
	expect(
		piPreparedStructureMismatch(wire(item([typed])), receipt.structure),
	).toBeUndefined();
});

test("signed text choices do not create a request plan or relax the call ID check", () => {
	const turn = signedTurn({ item: signedNative, preparedText: signedTyped });
	const id = "call_visible|fc_visible";
	const typedCall = {
		type: "toolCall",
		id,
		name: "read",
		arguments: { path: "test" },
	};
	const nativeCall = {
		type: "function_call",
		id: "fc_visible",
		call_id: "call_visible",
		name: "read",
		arguments: '{"path":"test"}',
	};
	const receipt = preparePiDispatch(
		[
			preparedUser("first"),
			{
				...turn,
				content: [...turn.content, typedCall],
				providerPayload: {
					...turn.providerPayload,
					items: [signedNative, nativeCall],
				},
			},
			{
				role: "toolResult",
				toolCallId: id,
				toolName: "read",
				timestamp: 3,
				content: [{ type: "text", text: "result" }],
			},
			preparedUser("second"),
		],
		model,
		true,
	);
	const body = {
		input: [
			wireUser("first"),
			item([signedTyped]),
			nativeCall,
			{
				type: "function_call_output",
				call_id: "call_visible",
				output: "result",
			},
			wireUser("second"),
		],
	};
	expect(receipt.structure?.responsesAlternatives).toBeUndefined();
	expect(piPreparedStructureMismatch(body, receipt.structure)).toBeUndefined();
	expect(
		piPreparedStructureMismatch(
			{
				input: body.input.map((row) =>
					row === nativeCall ? { ...nativeCall, call_id: "unprepared" } : row,
				),
			},
			receipt.structure,
		),
	).toContain("comparison=call id");
});

test("signed Responses accepts the prepared typed placeholder but refuses the old text", () => {
	const typed = "§2§ [dropped §2§]";
	const receipt = prepared(
		signedTurn({ item: item(["[dropped §2§]"]), preparedText: typed }),
	);
	expect(
		piPreparedStructureMismatch(wire(item([typed])), receipt.structure),
	).toBeUndefined();
	expect(
		piPreparedStructureMismatch(wire(item([signedTyped])), receipt.structure) ??
			"accepted unexpectedly",
	).toContain("comparison=assistant text");
});

for (const [label, text, phase] of [
	["missing the closing label mark", "§2 visible", "commentary"],
	["missing the opening label mark", "2§ visible", "commentary"],
	["using the wrong label number", "§3§ visible", "commentary"],
	["changing a text character", "§2§ visiblE", "commentary"],
	["using the wrong phase", signedTyped, "final_answer"],
] as const) {
	test(`signed Responses refuses typed text ${label}`, () => {
		expect(
			piPreparedStructureMismatch(
				wire(item([text], phase)),
				signedReceipt().structure,
			) ?? "accepted unexpectedly",
		).toContain("comparison=assistant text");
	});
}

test("signed Responses accepts typed and native pairs from separate turns in the same request", () => {
	const second = item(["retained"], "final_answer", "msg_2");
	const receipt = preparePiDispatch(
		[
			preparedUser("first"),
			signedTurn({ item: signedNative, preparedText: signedTyped }),
			preparedUser("second"),
			signedTurn({ item: second, preparedText: "§4§ retained" }),
			preparedUser("third"),
		],
		model,
		true,
	);
	const body = {
		input: [
			wireUser("first"),
			item([signedTyped]),
			wireUser("second"),
			second,
			wireUser("third"),
		],
	};
	expect(piPreparedStructureMismatch(body, receipt.structure)).toBeUndefined();
});

test("signed Responses diagnostic shows both forms and skips an earlier entry matching only its alternate", () => {
	const second = item([privateText], "final_answer", "msg_2");
	const typed = `§4§ ${privateText}`;
	const receipt = prepared(
		signedTurn(
			{ item: signedNative, preparedText: signedTyped },
			{ item: second, preparedText: typed },
		),
	);
	const body = wire(
		item([signedTyped]),
		item([changedText], "final_answer", "msg_2"),
	);
	const mismatch = piPreparedStructureMismatch(body, receipt.structure);
	expect(mismatch).toContain("comparison=assistant text");
	const lines: string[] = [];
	if (!mismatch)
		throw new Error("Expected the changed assistant text to refuse");
	logPiDispatchMismatch(body, receipt.structure, mismatch, (line) =>
		lines.push(line),
	);
	expect(lines[0]).toContain(
		"expectedCurrent role=assistant parts=2 kinds=1 chars=31",
	);
	const line = lines[1];
	expect(line).toContain(
		"firstEntry=1 difference=text expectedCount=2 actualCount=2",
	);
	expect(line).toMatch(
		/ expectedEntries\[utf16\/phase\/sha256-8\]=7\/commentary\/[0-9a-f]{8},20\/final_answer\/21374087/u,
	);
	expect(line).toMatch(
		/ alternateExpectedEntries\[utf16\/phase\/sha256-8\]=11\/commentary\/[0-9a-f]{8},24\/final_answer\/[0-9a-f]{8}/u,
	);
	expect(line).not.toContain(privateText);
	expect(line).not.toContain(typed);
	expect(line).not.toContain(changedText);
	const issue = new IssuePrivacy({}).logLine(
		`[2026-11-10T20:00:00.000Z] ${line}`,
	);
	expect(issue).toContain("alternateExpectedEntries");
	expect(issue).not.toMatch(/[0-9a-f]{8},24\/final_answer/u);
});

const partialNative = item(["visible"], "partial_answer");
const partialTyped = "§2§ visible";
const partialReceipt = () =>
	prepared(signedTurn({ item: partialNative, preparedText: partialTyped }));

test("Responses accepts a native partial_answer pair with its exact phase", () => {
	expect(
		piPreparedStructureMismatch(
			wire(partialNative),
			partialReceipt().structure,
		),
	).toBeUndefined();
});

test("Responses refuses a different phase on the native partial_answer pair", () => {
	const { phase: _phase, ...phaseLess } = partialNative;
	const receipt = partialReceipt().structure;
	// An older host may omit the phase only on the exact prepared typed text,
	// not on the unlabelled text carried by the native replay.
	expect(piPreparedStructureMismatch(wire(phaseLess), receipt)).toContain(
		"comparison=assistant text",
	);
	expect(
		piPreparedStructureMismatch(wire(item(["visible"], "commentary")), receipt),
	).toContain("comparison=assistant text");
});

test("a partial_answer signature admits the exact typed pair with or without phase", () => {
	const typed = item([partialTyped], "partial_answer");
	const { phase: _phase, ...phaseLess } = typed;
	const receipt = partialReceipt().structure;
	expect(piPreparedStructureMismatch(wire(typed), receipt)).toBeUndefined();
	expect(piPreparedStructureMismatch(wire(phaseLess), receipt)).toBeUndefined();
	expect(
		piPreparedStructureMismatch(
			wire(item([partialTyped], "final_answer")),
			receipt,
		),
	).toContain("comparison=assistant text");
});

test("a typed partial_answer block without native history also supports the older phase-less wire form", () => {
	const receipt = prepared({
		...base,
		content: [block(partialTyped, "msg_1", "partial_answer")],
	});
	const typed = item([partialTyped], "partial_answer");
	const { phase: _phase, ...phaseLess } = typed;
	expect(
		piPreparedStructureMismatch(wire(typed), receipt.structure),
	).toBeUndefined();
	expect(
		piPreparedStructureMismatch(wire(phaseLess), receipt.structure),
	).toBeUndefined();
});

function rebuiltTurnWithUnsignedDrop(...items: Parameters<typeof signedTurn>) {
	const placeholder = "[dropped §2§]";
	const nativeDrop = item([placeholder], "commentary", "msg_unsigned");
	const signed = signedTurn(...items);
	const receipt = prepared({
		...signed,
		content: [{ type: "text", text: placeholder }, ...signed.content],
		providerPayload: {
			...signed.providerPayload,
			items: [nativeDrop, ...signed.providerPayload.items],
		},
	}).structure;
	expect(receipt?.structuralSkipReason).toBeUndefined();
	expect(receipt?.responsesAlternatives).toBeDefined();
	// An older host's typed conversion uses no phase for the unsigned drop
	// or for partial_answer, so the drop selects the rebuilt request plan.
	const rebuilt = [
		{ ...nativeDrop, phase: undefined },
		...items.map(({ item: native, preparedText }) => ({
			...item([preparedText], native.phase, native.id),
			phase: undefined,
		})),
	];
	return piPreparedStructureMismatch(wire(...rebuilt), receipt);
}

test("the rebuilt plan accepts an unsigned drop beside unlabelled phase-less partial_answer text", () => {
	expect(
		rebuiltTurnWithUnsignedDrop({
			item: item(["b"], "partial_answer", "msg_b"),
			preparedText: "b",
		}),
	).toBeUndefined();
});

test("the rebuilt plan accepts an unsigned drop beside labelled phase-less partial_answer text", () => {
	expect(
		rebuiltTurnWithUnsignedDrop({
			item: item(["b"], "partial_answer", "msg_b"),
			preparedText: "§3§ b",
		}),
	).toBeUndefined();
});

test("the rebuilt plan keeps other phase-less partial_answer choices when adding a labelled choice", () => {
	expect(
		rebuiltTurnWithUnsignedDrop(
			{ item: item(["b"], "partial_answer", "msg_b"), preparedText: "b" },
			{ item: item(["c"], "partial_answer", "msg_c"), preparedText: "§4§ c" },
		),
	).toBeUndefined();
});

test("an unrecognized fourth Responses phase is still unreadable", () => {
	expect(
		piPreparedStructureMismatch(
			wire(item(["visible"], "new_phase")),
			partialReceipt().structure,
		),
	).toContain("actualRows=unreadable");
});

test("an unknown prepared signature phase does not become an absent phase", () => {
	const native = item(["visible"], "new_phase");
	const receipt = prepared(
		signedTurn({ item: native, preparedText: "§2§ visible" }),
	).structure;
	const { phase: _phase, ...phaseLess } = native;
	expect(receipt?.structuralSkipReason).toBeUndefined();
	expect(receipt?.responsesMessages).toBeDefined();
	expect(piPreparedStructureMismatch(wire(phaseLess), receipt)).toContain(
		"expectedRows=unreadable actualRows=3",
	);
});

test("an unknown typed signature stays unreadable without native history", () => {
	const receipt = prepared({
		...base,
		content: [block("visible", "msg_1", "new_phase")],
	}).structure;
	const { phase: _phase, ...phaseLess } = item(["visible"]);
	expect(piPreparedStructureMismatch(wire(phaseLess), receipt)).toContain(
		"expectedRows=unreadable actualRows=3",
	);
});

test("an unknown stored native phase cannot be hidden by a phase-less typed signature", () => {
	const native = item(["visible"], "new_phase");
	const turn = signedTurn({ item: native, preparedText: "§2§ visible" });
	turn.content[0].textSignature = JSON.stringify({ v: 1, id: native.id });
	const receipt = prepared(turn).structure;
	const { phase: _phase, ...phaseLess } = item(["§2§ visible"]);
	expect(receipt?.structuralSkipReason).toBeUndefined();
	expect(receipt?.responsesMessages).toBeDefined();
	expect(piPreparedStructureMismatch(wire(phaseLess), receipt)).toContain(
		"expectedRows=unreadable actualRows=3",
	);
});

test("a partial_answer native text rewrite preserves the phase and discards stale text", () => {
	const previous = signedTurn({
		item: partialNative,
		preparedText: partialTyped,
	});
	const placeholder = "[dropped §2§]";
	const edited = {
		...previous,
		content: [{ ...previous.content[0], text: placeholder }],
	};
	rewriteNativeAssistantTexts(edited, previous, undefined, {
		unsignedEdits: true,
	});
	expect(edited.providerPayload.items).toEqual([
		item([placeholder], "partial_answer"),
	]);
	const receipt = prepared(edited);
	expect(
		piNativeDropWireMismatch(
			wire(...edited.providerPayload.items),
			receipt.nativeDrops,
		),
	).toBeUndefined();
	expect(
		piPreparedStructureMismatch(wire(partialNative), receipt.structure),
	).toContain("comparison=assistant text");
});

test("a partial_answer refusal diagnostic shows both typed phases without exposing their text", () => {
	const receipt = partialReceipt().structure;
	const body = wire(item([partialTyped], "commentary"));
	const mismatch = piPreparedStructureMismatch(body, receipt);
	if (!mismatch) throw new Error("Expected the wrong phase to refuse");
	const lines: string[] = [];
	logPiDispatchMismatch(body, receipt, mismatch, (line) => lines.push(line));
	const line = lines[1];
	expect(line).toContain("firstEntry=0 difference=phase");
	expect(line).toMatch(
		/ alternateExpectedEntries\[utf16\/phase\/sha256-8\]=11\/partial_answer\/[0-9a-f]{8}/u,
	);
	expect(line).toMatch(
		/ secondAlternateExpectedEntries\[utf16\/phase\/sha256-8\]=11\/none\/[0-9a-f]{8}/u,
	);
	expect(line).not.toContain(partialTyped);
	const issue = new IssuePrivacy({}).logLine(
		`[2026-11-10T20:00:00.000Z] ${line}`,
	);
	expect(issue).toContain("secondAlternateExpectedEntries");
	expect(issue).not.toMatch(/11\/none\/[0-9a-f]{8}/u);
});
