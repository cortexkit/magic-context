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
import { matchLiftedReplyWithoutText } from "./lifted-reasoning-pi";
import {
	removeNativeToolCall,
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

// A model that writes its reasoning inline and then calls a tool with nothing
// visible in between: Oh My Pi lifts the reasoning into a thinking block and
// keeps no text block, while the stored reply keeps a message item with the
// original text, which every warm request sends. Each shape below is one
// measured on real Oh My Pi 18.2.6 and 19.4.3 hosts with the mock provider;
// the requests are encoded with the hosts' real Responses encoders.
const { dir: root, cleanup } = createTestTempDir("mc-lifted-no-text-");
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
// 17.1.7 replays a white-space-only assistant message; 18.2.1 and later drop
// it. 18.19.0 also replays cold a turn whose reasoning needs no server state.
const aliases = ["omp-pi-ai-171", "omp-pi-ai-18190"];
await pinOmpLoggerFiles(root, aliases);
const require = createRequire(import.meta.url);
type Encode = (options: unknown) => any[];
const encoders: [string, Encode][] = [];
for (const alias of aliases) {
	const aiRoot = require.resolve(`${alias}/package.json`).slice(0, -12);
	const { buildResponsesInput } = await import(
		`${aiRoot}src/providers/openai-shared.ts`
	);
	encoders.push([alias, buildResponsesInput]);
}
await exerciseOmpLoggerFiles(aliases);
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
type Model = typeof modelA;

const R = "Inline fixture reasoning";
const S = "Second fixture thought";
const ITEM_ID = "msg_1067_notext";
const providerSummary = {
	type: "thinking",
	thinking: "Provider summary",
	thinkingSignature: '{"type":"reasoning","id":"rs_1067_notext"}',
	summary: true,
};
/** The provider block on 17.1.7 and 18.2.6 after a restart: no signature, no summary key. */
const restartedSummary = { type: "thinking", thinking: "Provider summary" };
const lifted = (thinking: string) => ({ type: "thinking", thinking });
const toolCall = (n: number) => ({
	type: "toolCall",
	id: `call_${n}|fc_${n}`,
	name: "read",
	arguments: {},
});

type Reasoning = "summary" | "encrypted" | "plaintext";
type Shape = {
	name: string;
	item: string;
	/** The lifted block the host made from the item text. */
	lifted: string;
	providerReasoning: boolean;
	calls: number;
	reasoning?: Reasoning;
};

const SHAPES: Shape[] = [
	{ name: "think", item: `<think>${R}</think>` },
	{ name: "thinking", item: `<thinking>${R}</thinking>` },
	{ name: "scratchpad", item: `<scratchpad>${R}</scratchpad>` },
	{ name: "fence", item: `\`\`\`thinking\n${R}\n\`\`\``, lifted: `${R}\n` },
	{ name: "gemma", item: `<|channel>thought\n${R}<channel|>` },
	{
		name: "harmony, full",
		item: `<|start|>assistant<|channel|>analysis<|message|>${R}<|end|>`,
	},
	{ name: "harmony, bare", item: `<|channel|>analysis<|message|>${R}<|end|>` },
	{
		name: "bare close, no provider reasoning",
		item: `${R}</think>`,
		providerReasoning: false,
	},
	{
		name: "think, no provider reasoning",
		item: `<think>${R}</think>`,
		providerReasoning: false,
	},
	{ name: "unclosed", item: `<think>${R}` },
	{
		name: "two adjacent spans",
		item: `<think>${R}</think><thinking>${S}</thinking>`,
		lifted: R + S,
	},
	{ name: "two calls", item: `<think>${R}</think>`, calls: 2 },
	{ name: "no call", item: `<think>${R}</think>`, calls: 0 },
	{
		name: "think, encrypted reasoning",
		item: `<think>${R}</think>`,
		reasoning: "encrypted",
	},
	{
		name: "think, plaintext reasoning (cold replayable)",
		item: `<think>${R}</think>`,
		reasoning: "plaintext",
	},
].map((shape) => ({
	lifted: R,
	providerReasoning: true,
	calls: 1,
	...shape,
}));

function reasoningItem(kind: Reasoning = "summary") {
	return {
		type: "reasoning",
		id: "rs_1067_notext",
		summary: [{ type: "summary_text", text: "Provider summary" }],
		...(kind === "encrypted" ? { encrypted_content: "opaque" } : {}),
		...(kind === "plaintext"
			? { content: [{ type: "reasoning_text", text: "Provider summary" }] }
			: {}),
	};
}

function messageItem(text: string, id = ITEM_ID) {
	return {
		type: "message",
		role: "assistant",
		id,
		status: "completed",
		content: [{ type: "output_text", text, annotations: [] }],
	};
}

function callItem(n: number) {
	return {
		type: "function_call",
		id: `fc_${n}`,
		call_id: `call_${n}`,
		name: "read",
		arguments: "{}",
		status: "completed",
	};
}

const range = (count: number) => Array.from({ length: count }, (_, n) => n + 1);

/** The assistant turn as the host hands it to the context event. */
function hostAssistant(shape: Shape): any {
	return {
		role: "assistant",
		api: modelA.api,
		provider: modelA.provider,
		model: modelA.id,
		stopReason: shape.calls > 0 ? "toolUse" : "stop",
		timestamp: 2,
		content: [
			...(shape.providerReasoning ? [structuredClone(providerSummary)] : []),
			lifted(shape.lifted),
			...range(shape.calls).map(toolCall),
		],
		providerPayload: {
			type: "openaiResponsesHistory",
			provider: modelA.provider,
			dt: true,
			items: [
				...(shape.providerReasoning ? [reasoningItem(shape.reasoning)] : []),
				messageItem(shape.item),
				...range(shape.calls).map(callItem),
			],
		},
	};
}

function history(assistant: any): any[] {
	const calls = (assistant.content as any[]).filter(
		(block) => block.type === "toolCall",
	);
	return [
		{
			role: "user",
			content: [{ type: "text", text: "question" }],
			timestamp: 1,
		},
		assistant,
		...calls.map((block, index) => ({
			role: "toolResult",
			toolCallId: block.id,
			toolName: "read",
			content: [{ type: "text", text: "ok" }],
			isError: false,
			timestamp: 3 + index,
		})),
		{ role: "user", content: [{ type: "text", text: "next" }], timestamp: 9 },
	];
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

/** The pass's end: clear (optionally), then the strip, against the entry snapshot. */
function pass(shape: Shape, edit: (assistant: any) => void = () => {}) {
	const original = hostAssistant(shape);
	const snapshot = snapshotLiftedNativeItems([original]);
	const prepared = structuredClone(original);
	edit(prepared);
	const outcome = stripEmptiedLiftedSpans([prepared], snapshot);
	return { original, prepared, outcome };
}

function encode(
	build: Encode,
	messages: unknown[],
	model: Model,
	replay: boolean,
) {
	return build({
		model,
		context: { systemPrompt: ["system"], messages },
		strictResponsesPairing: false,
		supportsImageDetailOriginal: false,
		nativeHistory: { replay, filterReasoning: false },
	});
}

function assistantTexts(input: any[]): string[] {
	return input
		.filter((item) => item.type === "message" && item.role === "assistant")
		.map((item) => item.content.map((part: any) => part.text).join(""));
}

/** Build the check from `messages`, encode `sent` (default: the same messages), and judge it. */
function check(
	build: Encode,
	messages: unknown[],
	model: Model,
	replay: boolean,
	sent?: unknown[],
) {
	const prepared = preparePiDispatch(messages, model, true, "/work");
	const input = encode(build, sent ?? prepared.messages, model, replay);
	return {
		mismatch: piPreparedStructureMismatch({ input }, prepared.structure),
		wire: assistantTexts(input),
		types: input.map((item: any) => item.type ?? item.role) as string[],
	};
}

/** Every request a session sends for this turn: warm and cold to A, and to B. */
function allRequests(build: Encode, messages: unknown[]) {
	return {
		warm: check(build, messages, modelA, true),
		cold: check(build, messages, modelA, false),
		switched: check(build, messages, modelB, true),
	};
}

for (const [alias, build] of encoders) {
	describe(`${alias}: a reply with no text block, reasoning kept`, () => {
		for (const shape of SHAPES)
			test(shape.name, () => {
				const { prepared, outcome } = pass(shape);
				expect(outcome).toEqual({ items: 0, spans: 0, skipped: 0 });
				const { warm, cold, switched } = allRequests(build, history(prepared));
				// The warm request sends the stored text; the check expects it.
				expect(warm.wire).toEqual([shape.item]);
				expect(warm.mismatch).toBeUndefined();
				// 18.12 and later also replay a turn whose reasoning needs no
				// server state on a cold request.
				if (shape.reasoning !== "plaintext")
					expect(cold.wire).not.toContain(shape.item);
				expect(cold.mismatch).toBeUndefined();
				expect(switched.wire).not.toContain(shape.item);
				expect(switched.mismatch).toBeUndefined();
			});
	});

	describe(`${alias}: a reply with no text block after reasoning clearing`, () => {
		for (const shape of SHAPES)
			test(shape.name, () => {
				const { original, prepared, outcome } = pass(shape, clear);
				expect(outcome.items).toBe(1);
				expect(outcome.skipped).toBe(0);
				// Nothing is left of the text: the item is removed, every other
				// item keeps its bytes and order.
				const kept = original.providerPayload.items.filter(
					(item: any) => item.type !== "message",
				);
				expect(prepared.providerPayload.items).toEqual(kept);
				expect(original.providerPayload.items).toHaveLength(kept.length + 1);
				const { warm, cold, switched } = allRequests(build, history(prepared));
				expect(warm.wire).toEqual([]);
				expect(warm.mismatch).toBeUndefined();
				expect(cold.mismatch).toBeUndefined();
				expect(switched.wire).toEqual([]);
				expect(switched.mismatch).toBeUndefined();
			});

		test("the request the host builds from the uncleared item is refused (the item kept on the wire after it was removed)", () => {
			for (const shape of SHAPES) {
				const { original, prepared } = pass(shape, clear);
				const stale = structuredClone(prepared);
				stale.providerPayload = structuredClone(original.providerPayload);
				const sent = check(
					build,
					history(prepared),
					modelA,
					true,
					preparePiDispatch(history(stale), modelA, true, "/work").messages,
				);
				expect(sent.wire).toEqual([shape.item]);
				expect(sent.mismatch).toBeDefined();
			}
		});

		test("without the strip the cleared turn still sends the reasoning and is refused", () => {
			for (const shape of SHAPES) {
				const prepared = clear(hostAssistant(shape));
				const warm = check(build, history(prepared), modelA, true);
				expect(warm.wire).toEqual([shape.item]);
				expect(warm.mismatch).toBeDefined();
			}
		});
	});

	describe(`${alias}: a dropped tool call`, () => {
		/** Remove the call as the transcript commit does: the part, its stored item and its result. */
		const removeCall = (assistant: any) => {
			const block = assistant.content.find(
				(part: any) => part.type === "toolCall",
			);
			assistant.content = assistant.content.filter(
				(part: any) => part !== block,
			);
			removeNativeToolCall(assistant, block.id);
		};
		const withoutResults = (messages: any[]) =>
			messages.filter((message) => message.role !== "toolResult");
		const shape = SHAPES[0];

		test("call removed, reasoning kept: the item is the turn's only output and is expected", () => {
			const { prepared } = pass(shape, removeCall);
			expect(prepared.providerPayload.items.map((i: any) => i.type)).toEqual([
				"reasoning",
				"message",
			]);
			const messages = withoutResults(history(prepared));
			const { warm, cold, switched } = allRequests(build, messages);
			expect(warm.wire).toEqual([shape.item]);
			expect(warm.types).toEqual(["user", "reasoning", "message", "user"]);
			expect(warm.mismatch).toBeUndefined();
			expect(cold.wire).toEqual([]);
			expect(cold.mismatch).toBeUndefined();
			expect(switched.mismatch).toBeUndefined();
		});

		test("call removed, reasoning cleared: the item is removed and the turn sends nothing", () => {
			const { prepared, outcome } = pass(shape, (assistant) => {
				removeCall(assistant);
				clear(assistant);
			});
			expect(outcome.items).toBe(1);
			expect(prepared.providerPayload.items.map((i: any) => i.type)).toEqual([
				"reasoning",
			]);
			const messages = withoutResults(history(prepared));
			const { warm, cold, switched } = allRequests(build, messages);
			expect(warm.types).toEqual(["user", "user"]);
			expect(warm.mismatch).toBeUndefined();
			expect(cold.types).toEqual(["user", "user"]);
			expect(cold.mismatch).toBeUndefined();
			expect(switched.mismatch).toBeUndefined();
		});

		for (const cleared of [false, true])
			test(`call kept as a skeleton${cleared ? ", reasoning cleared" : ""}`, () => {
				const { prepared } = pass(shape, cleared ? clear : () => {});
				const messages = history(prepared);
				messages[2].content = [{ type: "text", text: "[dropped §3§]" }];
				const { warm, cold, switched } = allRequests(build, messages);
				expect(warm.wire).toEqual(cleared ? [] : [shape.item]);
				expect(warm.types).toContain("function_call_output");
				expect(warm.mismatch).toBeUndefined();
				expect(cold.mismatch).toBeUndefined();
				expect(switched.mismatch).toBeUndefined();
			});
	});

	describe(`${alias}: requests the reading must not accept`, () => {
		const shape = SHAPES[0];
		/** Judge a warm request whose stored item text was replaced, prepared from the same message. */
		const warmWithItem = (assistant: any) =>
			check(build, history(assistant), modelA, true);
		const withItemText = (text: string) => {
			const assistant = hostAssistant(shape);
			assistant.providerPayload.items[1] = messageItem(text);
			return assistant;
		};

		test("one character changed inside a span", () => {
			const warm = warmWithItem(
				withItemText(`<think>${R.replace("f", "F")}</think>`),
			);
			expect(warm.mismatch).toBeDefined();
		});

		test("a span whose text no block holds", () => {
			for (const text of [
				`<think>${R}</think><think>Hidden</think>`,
				`<think>Hidden</think><think>${R}</think>`,
				`<think>${R}X</think>`,
			])
				expect(warmWithItem(withItemText(text)).mismatch).toBeDefined();
		});

		test("a dropped tool result's text placed in the item", () => {
			for (const text of [
				"ok",
				`<think>${R}</think>ok`,
				`ok<think>${R}</think>`,
			])
				expect(warmWithItem(withItemText(text)).mismatch).toBeDefined();
		});

		test("visible text outside the spans", () => {
			for (const text of [
				`<think>${R}</think>\n`,
				` <think>${R}</think>`,
				`<think>${R}</think></think>`,
			])
				expect(warmWithItem(withItemText(text)).mismatch).toBeDefined();
		});

		test("a second message item", () => {
			for (const second of [
				messageItem(`<think>${R}</think>`, "msg_other"),
				messageItem("Visible", "msg_other"),
				messageItem("", "msg_other"),
			]) {
				const assistant = hostAssistant(shape);
				assistant.providerPayload.items.splice(2, 0, second);
				expect(warmWithItem(assistant).mismatch).toBeDefined();
			}
		});

		test("the item sent after its block was cleared", () => {
			// Neither the strip nor anything else removed the item.
			const warm = warmWithItem(clear(hostAssistant(shape)));
			expect(warm.wire).toEqual([shape.item]);
			expect(warm.mismatch).toBeDefined();
		});

		test("an unsigned text block of any kind", () => {
			// A reply that has a visible text block signed with the item's id is
			// read by `matchLiftedMessage` instead, unchanged here.
			for (const block of [
				{ type: "text", text: "" },
				{ type: "text", text: "\n" },
				{ type: "text", text: R },
			]) {
				const assistant = hostAssistant(shape);
				assistant.content.splice(2, 0, block);
				expect(warmWithItem(assistant).mismatch).toBeDefined();
			}
		});

		test("a non-empty unsigned thinking block that took no span (a restarted provider block)", () => {
			const assistant = hostAssistant(shape);
			assistant.content[0] = structuredClone(restartedSummary);
			expect(warmWithItem(assistant).mismatch).toBeDefined();
		});
	});

	describe(`${alias}: after a restart on Oh My Pi 18.2.6`, () => {
		test("the provider block, now empty and unsigned, takes no span and the reply is accepted", () => {
			// 18.2.6 stores the provider's block as `thinking: ""` with a
			// signature; the session file does not keep the signature, so after a
			// restart it is an empty unsigned thinking block.
			const assistant = hostAssistant(SHAPES[0]);
			assistant.content[0] = { type: "thinking", thinking: "" };
			const { warm, cold } = allRequests(build, history(assistant));
			expect(warm.wire).toEqual([SHAPES[0].item]);
			expect(warm.mismatch).toBeUndefined();
			expect(cold.mismatch).toBeUndefined();
		});
	});
}

describe("the reading itself", () => {
	const content = [providerSummary, lifted(R), toolCall(1)];
	const items = [
		reasoningItem(),
		messageItem(`<think>${R}</think>`),
		callItem(1),
	];

	test("binds the one message item and the spans of its lifted block", () => {
		const match = matchLiftedReplyWithoutText(content, items);
		expect(match?.itemIndex).toBe(1);
		expect(match?.textBlocks).toEqual([]);
		expect([...(match?.spans ?? [])]).toEqual([
			[1, [[0, `<think>${R}</think>`.length]]],
		]);
	});

	test("requires that no text block exists", () => {
		expect(
			matchLiftedReplyWithoutText(
				[...content, { type: "text", text: "" }],
				items,
			),
		).toBeUndefined();
	});

	test("requires exactly one message item, of any role", () => {
		expect(
			matchLiftedReplyWithoutText(content, [
				...items,
				{ ...messageItem("x", "msg_user"), role: "user" },
			]),
		).toBeUndefined();
		expect(
			matchLiftedReplyWithoutText(content, [reasoningItem(), callItem(1)]),
		).toBeUndefined();
	});

	test("requires the message item to be the assistant's", () => {
		expect(
			matchLiftedReplyWithoutText(content, [
				reasoningItem(),
				{ ...messageItem(`<think>${R}</think>`), role: "user" },
				callItem(1),
			]),
		).toBeUndefined();
	});

	test("requires every non-empty unsigned thinking block to take spans", () => {
		expect(
			matchLiftedReplyWithoutText(
				[lifted(R), lifted(S), toolCall(1)],
				[messageItem(`<think>${R}</think>`), callItem(1)],
			),
		).toBeUndefined();
	});

	test("refuses an empty item text", () => {
		for (const parts of [[{ type: "output_text", text: "" }], []])
			expect(
				matchLiftedReplyWithoutText(
					[lifted(""), toolCall(1)],
					[{ ...messageItem(""), content: parts }, callItem(1)],
				),
			).toBeUndefined();
	});

	test("is Oh My Pi only: plain Pi keeps today's expectation", () => {
		const message = hostAssistant(SHAPES[0]);
		const pi: PiResponsesTextAlternatives = {};
		expect(piResponsesAssistantTexts(message, modelA, "pi", pi)).toEqual([]);
		expect(pi).toEqual({});
		const omp: PiResponsesTextAlternatives = {};
		expect(piResponsesAssistantTexts(message, modelA, "omp", omp)).toEqual([
			JSON.stringify([SHAPES[0].item, null]),
		]);
		expect(omp.fallback).toEqual([]);
		expect(omp.cold).toEqual([]);
	});
});

describe("sessions without such a message", () => {
	test("the entry snapshot records nothing and the strip leaves every payload as it is", () => {
		const plain = hostAssistant(SHAPES[0]);
		// A tool-call-only reply as the host stores it: no message item.
		plain.content = [structuredClone(providerSummary), toolCall(1)];
		plain.providerPayload.items = [reasoningItem(), callItem(1)];
		const messages = history(plain);
		expect(snapshotLiftedNativeItems(messages)).toBeUndefined();
		const payload = plain.providerPayload;
		expect(stripEmptiedLiftedSpans(messages, undefined)).toEqual({
			items: 0,
			spans: 0,
			skipped: 0,
		});
		expect(plain.providerPayload).toBe(payload);
	});

	test("a later pass from a fresh host copy gives the same bytes", () => {
		for (const shape of SHAPES) {
			const first = pass(shape, clear).prepared;
			const second = pass(shape, clear).prepared;
			expect(JSON.stringify(second)).toBe(JSON.stringify(first));
		}
	});

	test("a message with a text block keeps its stored item even when nothing of its text is left", () => {
		// The removal is for a message whose item held nothing but lifted
		// reasoning. For a message with a text block, the strip still writes the
		// remaining text into the item, even when that text is empty.
		const original = hostAssistant(SHAPES[0]);
		original.content.splice(2, 0, {
			type: "text",
			text: "",
			textSignature: JSON.stringify({ v: 1, id: ITEM_ID }),
		});
		const snapshot = snapshotLiftedNativeItems([original]);
		const prepared = clear(structuredClone(original));
		expect(stripEmptiedLiftedSpans([prepared], snapshot)).toEqual({
			items: 1,
			spans: 1,
			skipped: 0,
		});
		expect(prepared.providerPayload.items[1]).toEqual(messageItem(""));
	});
});
