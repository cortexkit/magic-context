import { afterAll, describe, expect, test } from "bun:test";
import { mkdirSync } from "node:fs";
import { createRequire } from "node:module";
import { join } from "node:path";
import { createTestTempDir } from "@magic-context/core/shared/test-temp-dir";
import {
	call,
	F,
	ID,
	LIFTED_ROWS,
	type LiftedRow,
	lifted,
	providerSummary,
	R,
	restartedSummary,
	text,
	V,
} from "./__tests__/lifted-reasoning-rows";
import {
	exerciseOmpLoggerFiles,
	pinOmpLoggerFiles,
	reportOmpLogDescriptors,
} from "./__tests__/omp-log-files";
import {
	rewriteNativeAssistantTexts,
	snapshotLiftedNativeItems,
	stripEmptiedLiftedSpans,
} from "./native-replay-pi";
import {
	type PiResponsesTextAlternatives,
	piResponsesAssistantTexts,
} from "./pi-dispatch-responses-history";
import {
	piPreparedStructureMismatch,
	preparePiDispatch,
} from "./pi-dispatch-structure";

// The request check against Oh My Pi's real Responses encoder, for every
// relation Oh My Pi's lifting of inline reasoning produces: the warm request
// sends the stored item text, a cold one the prepared text blocks, a switch
// to another model the blocks with demoted reasoning. Each must be accepted,
// also after Magic Context clears the reasoning or drops the text.
const { dir: root, cleanup } = createTestTempDir("mc-lifted-check-");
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

const modelA = {
	api: "openai-responses",
	provider: "mock",
	id: "gpt-fixture-a",
	input: ["text"],
	identity: { class: "gpt" },
	compat: {},
};
const modelB = { ...modelA, id: "gpt-fixture-b" };

function payloadItems(itemText: string) {
	return [
		{
			type: "reasoning",
			id: "rs_1067_inline",
			summary: [{ type: "summary_text", text: "Provider summary" }],
			encrypted_content: "opaque",
		},
		{
			type: "message",
			role: "assistant",
			id: ID,
			status: "completed",
			content: [{ type: "output_text", text: itemText, annotations: [] }],
		},
		{
			type: "function_call",
			id: "fc_1",
			call_id: "call_1",
			name: "read",
			arguments: "{}",
			status: "completed",
		},
	];
}

/** The assistant turn as the host hands it to the context event. */
function hostAssistant(row: LiftedRow): any {
	return {
		role: "assistant",
		api: modelA.api,
		provider: modelA.provider,
		model: modelA.id,
		stopReason: "toolUse",
		timestamp: 2,
		content: [
			...structuredClone(row.content.filter((block) => block !== call)),
			structuredClone(call),
		],
		providerPayload: {
			type: "openaiResponsesHistory",
			provider: modelA.provider,
			dt: true,
			items: payloadItems(row.item),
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
		{
			role: "toolResult",
			toolCallId: "call_1|fc_1",
			toolName: "read",
			content: [{ type: "text", text: "ok" }],
			isError: false,
			timestamp: 3,
		},
		{ role: "user", content: [{ type: "text", text: "next" }], timestamp: 4 },
	];
}

/** Label the visible text blocks the way tagging does (whitespace-only blocks get none). */
function tag(assistant: any): any {
	let next = 2;
	for (const block of assistant.content)
		if (block.type === "text" && /\S/u.test(block.text))
			block.text = `§${next++}§ ${block.text}`;
	return assistant;
}

/** Reasoning clearing: every thinking block emptied, its signature dropped. */
function clear(assistant: any): any {
	for (const block of assistant.content)
		if (block.type === "thinking") {
			block.thinking = "";
			block.thinkingSignature = undefined;
		}
	return assistant;
}

function encode(messages: unknown[], model: typeof modelA, replay: boolean) {
	return buildResponsesInput({
		model,
		context: { systemPrompt: ["system"], messages },
		strictResponsesPairing: false,
		supportsImageDetailOriginal: false,
		nativeHistory: { replay, filterReasoning: false },
	});
}

function check(messages: unknown[], model: typeof modelA, replay: boolean) {
	const prepared = preparePiDispatch(messages, model, true, "/work");
	const input = encode(prepared.messages, model, replay);
	return {
		mismatch: piPreparedStructureMismatch({ input }, prepared.structure),
		wire: input
			.filter(
				(item: any) => item.type === "message" && item.role === "assistant",
			)
			.map((item: any) =>
				item.content.map((part: any) => part.text).join(""),
			) as string[],
	};
}

/** The item text with every span of the given thinking positions taken out. */
function without(row: LiftedRow, emptied: (ordinal: number) => boolean) {
	const snapshot = snapshotLiftedNativeItems([hostAssistant(row)]);
	const record = snapshot?.values().next().value;
	if (!record) return row.item;
	const spans = [...record.spans]
		.filter(([ordinal]) => emptied(ordinal))
		.flatMap(([, value]) => value)
		.sort((a, b) => a[0] - b[0]);
	let out = "";
	let at = 0;
	for (const [start, end] of spans) {
		out += row.item.slice(at, start);
		at = end;
	}
	return out + row.item.slice(at);
}

const singleText = (row: LiftedRow) =>
	row.content.filter((block: any) => block.type === "text").length === 1;

describe("request check: warm, cold and switched requests for lifted reasoning", () => {
	for (const row of LIFTED_ROWS) {
		test(row.name, () => {
			const messages = history(tag(hostAssistant(row)));
			const warm = check(messages, modelA, true);
			expect(warm.wire).toContain(row.item);
			expect(warm.mismatch).toBeUndefined();
			const cold = check(messages, modelA, false);
			expect(cold.wire).not.toContain(row.item);
			expect(cold.mismatch).toBeUndefined();
			const switched = check(messages, modelB, true);
			expect(switched.mismatch).toBeUndefined();
		});
	}
});

describe("request check: after reasoning clearing the stored item loses the cleared spans", () => {
	for (const row of LIFTED_ROWS) {
		test(row.name, () => {
			const original = hostAssistant(row);
			const snapshot = snapshotLiftedNativeItems([original]);
			const prepared = tag(clear(structuredClone(original)));
			// The check is built from the messages the pass returns, after the strip.
			const before = structuredClone(prepared);
			stripEmptiedLiftedSpans([prepared], snapshot);
			const messages = history(prepared);
			const warm = check(messages, modelA, true);
			const expected = without(row, () => true);
			expect(warm.wire).toContain(expected);
			expect(warm.mismatch).toBeUndefined();
			expect(check(messages, modelA, false).mismatch).toBeUndefined();
			expect(check(messages, modelB, true).mismatch).toBeUndefined();
			if (expected !== row.item) {
				// Without the strip the warm request still sends the reasoning the
				// prepared message no longer holds, and the check refuses it.
				expect(check(history(before), modelA, true).mismatch).toBeDefined();
				// A check built before the strip refuses the stripped request.
				const early = preparePiDispatch(history(before), modelA, true, "/work");
				const input = encode(messages, modelA, true);
				expect(
					piPreparedStructureMismatch({ input }, early.structure),
				).toBeDefined();
			}
		});
	}

	test("a pass that empties nothing leaves the stored item byte for byte", () => {
		for (const row of LIFTED_ROWS) {
			const original = hostAssistant(row);
			const snapshot = snapshotLiftedNativeItems([original]);
			const prepared = tag(structuredClone(original));
			const payload = prepared.providerPayload;
			expect(stripEmptiedLiftedSpans([prepared], snapshot)).toEqual({
				items: 0,
				spans: 0,
				skipped: 0,
			});
			expect(prepared.providerPayload).toBe(payload);
		}
	});

	test("thinking parts removed entirely take their spans with them", () => {
		const row = LIFTED_ROWS[1];
		const original = hostAssistant(row);
		const snapshot = snapshotLiftedNativeItems([original]);
		const prepared = tag(structuredClone(original));
		prepared.content = prepared.content.filter(
			(block: any) => block.type !== "thinking",
		);
		stripEmptiedLiftedSpans([prepared], snapshot);
		const warm = check(history(prepared), modelA, true);
		expect(warm.wire).toContain(without(row, () => true));
		expect(warm.mismatch).toBeUndefined();
	});

	test("thinking parts that no longer pair by position are left alone and counted", () => {
		const row = LIFTED_ROWS[1];
		const original = hostAssistant(row);
		const snapshot = snapshotLiftedNativeItems([original]);
		const prepared = tag(structuredClone(original));
		prepared.content = prepared.content.filter(
			(block: any, index: number) =>
				!(block.type === "thinking" && index === 0),
		);
		const payload = prepared.providerPayload;
		expect(stripEmptiedLiftedSpans([prepared], snapshot)).toEqual({
			items: 0,
			spans: 0,
			skipped: 1,
		});
		expect(prepared.providerPayload).toBe(payload);
	});

	test("a lifted block edited rather than emptied is left alone, counted, and its request refused", () => {
		// Nothing in Magic Context shortens a thinking text (clearing empties it,
		// the strips remove it); if something did, the pairing must not read the
		// block as kept or emptied.
		const row = LIFTED_ROWS[1];
		const original = hostAssistant(row);
		const snapshot = snapshotLiftedNativeItems([original]);
		const prepared = tag(structuredClone(original));
		prepared.content[1].thinking = prepared.content[1].thinking.slice(0, 5);
		const payload = prepared.providerPayload;
		expect(stripEmptiedLiftedSpans([prepared], snapshot)).toEqual({
			items: 0,
			spans: 0,
			skipped: 1,
		});
		expect(prepared.providerPayload).toBe(payload);
		expect(check(history(prepared), modelA, true).mismatch).toBeDefined();
	});

	test("a lifted block only partly cleared keeps the spans of the block that kept its text", () => {
		const row = LIFTED_ROWS.find((entry) =>
			entry.name.startsWith("two spans"),
		)!;
		const original = hostAssistant(row);
		const snapshot = snapshotLiftedNativeItems([original]);
		const prepared = tag(structuredClone(original));
		prepared.content[1].thinking = "";
		stripEmptiedLiftedSpans([prepared], snapshot);
		const warm = check(history(prepared), modelA, true);
		expect(warm.wire).toContain(without(row, (ordinal) => ordinal === 1));
		expect(warm.mismatch).toBeUndefined();
	});
});

describe("request check: drops of lifted messages", () => {
	for (const row of LIFTED_ROWS.filter(singleText)) {
		for (const cleared of [false, true])
			test(`${row.name}${cleared ? " after clearing" : ""}`, () => {
				const original = hostAssistant(row);
				const snapshot = snapshotLiftedNativeItems([original]);
				const before = tag(structuredClone(original));
				const prepared = structuredClone(before);
				if (cleared) clear(prepared);
				const block = prepared.content.find(
					(part: any) => part.type === "text",
				);
				block.text = "[dropped §2§]";
				// The drop's own write into the stored item, then the strip.
				rewriteNativeAssistantTexts(prepared, before, undefined, {
					unsignedEdits: true,
				});
				stripEmptiedLiftedSpans([prepared], snapshot);
				const warm = check(history(prepared), modelA, true);
				expect(warm.wire).toContain("[dropped §2§]");
				expect(warm.wire).not.toContain(row.item);
				expect(warm.mismatch).toBeUndefined();
				expect(
					check(history(prepared), modelA, false).mismatch,
				).toBeUndefined();
			});
	}
});

describe("request check: a span whose text no block holds exactly is refused", () => {
	// The stored item must be its blocks written back out; a span is only
	// read as a block's reasoning when the texts are equal character for
	// character. Each request below is the warm replay of such an item.
	const reasons: [string, LiftedRow][] = [
		[
			"a lifted block longer than its span",
			{
				name: "longer",
				content: [providerSummary, lifted(`${R}X`), text(V), call],
				item: `<think>${R}</think>${V}`,
			},
		],
		[
			"a span whose text differs from the lifted block",
			{
				name: "differs",
				content: [providerSummary, lifted(R), text(V), call],
				item: `<think>Other fixture reasoning</think>${V}`,
			},
		],
		[
			"a dropped text that reappears inside a span",
			{
				name: "dropped inside",
				content: [providerSummary, lifted(R), text("[dropped §2§]"), call],
				item: `<think>${V}</think>[dropped §2§]`,
			},
		],
	];
	for (const [name, row] of reasons)
		test(name, () => {
			const warm = check(history(tag(hostAssistant(row))), modelA, true);
			expect(warm.wire).toContain(row.item);
			expect(warm.mismatch).toBeDefined();
		});

	test("an unsigned block whose text the span does not begin takes nothing, so the lifted block after it takes the span", () => {
		// Oh My Pi 17.1.7 and 18.2.6 after a restart: the provider block has
		// lost its signature and has no summary key.
		const row: LiftedRow = {
			name: "restart",
			content: [restartedSummary, lifted(R), text(V), call],
			item: `<thinking>${R}</thinking>${V}`,
		};
		const warm = check(history(tag(hostAssistant(row))), modelA, true);
		expect(warm.wire).toContain(row.item);
		expect(warm.mismatch).toBeUndefined();
	});
});

describe("request check: the lifted reading is Oh My Pi only", () => {
	// Plain Pi never moves inline reasoning out of the reply and never replays
	// a stored item, so the two new acceptances that need no lifted block must
	// not reach it: the deleted stray </think>, and one stored item standing
	// for several text blocks.
	const shapes: [string, unknown[], string][] = [
		[
			"a </think> the host deleted from the visible text",
			[providerSummary, text(`§2§ ${R}${V}`), call],
			`${R}</think>${V}`,
		],
		[
			"one stored item standing for two text blocks",
			[providerSummary, text(`§2§ ${F}`), text(`§3§ ${V}`), call],
			`${F}${V}`,
		],
	];
	for (const [name, content, item] of shapes)
		test(name, () => {
			const message = {
				...hostAssistant({ name, content: [], item }),
				content: structuredClone(content),
			};
			const prepared = (message.content as any[])
				.filter((block) => block.type === "text")
				.map((block) => JSON.stringify([block.text, null]));
			const pi: PiResponsesTextAlternatives = {};
			// Plain Pi returns what it returned before this change: only the
			// prepared texts, with no other forms recorded.
			expect(piResponsesAssistantTexts(message, modelA, "pi", pi)).toEqual(
				prepared,
			);
			expect(pi).toEqual({});
			const omp: PiResponsesTextAlternatives = {};
			expect(piResponsesAssistantTexts(message, modelA, "omp", omp)).toEqual([
				JSON.stringify([item, null]),
			]);
		});
});
