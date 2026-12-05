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
import {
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

// A reply whose only text is white space, followed by a tool call (blank lines
// before the call, or inline reasoning then a newline once its reasoning is
// cleared). A warm request on Oh My Pi 18.2.1 and later drops the white-space
// item; a cold request rebuilds the block as a message item. Encoded with the
// hosts' real Responses encoders.
const { dir: root, cleanup } = createTestTempDir("mc-blank-before-call-");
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
const ITEM_ID = "msg_1067_blank_call";
const signed = (text: string) => ({
	type: "text",
	text,
	textSignature: JSON.stringify({ v: 1, id: ITEM_ID }),
});
const providerSummary = {
	type: "thinking",
	thinking: "Provider summary",
	thinkingSignature: '{"type":"reasoning","id":"rs_1067_blank_call"}',
	summary: true,
};
const toolCall = {
	type: "toolCall",
	id: "call_1|fc_1",
	name: "read",
	arguments: {},
};
const items = (text: string) => [
	{
		type: "reasoning",
		id: "rs_1067_blank_call",
		summary: [{ type: "summary_text", text: "Provider summary" }],
	},
	{
		type: "message",
		role: "assistant",
		id: ITEM_ID,
		status: "completed",
		content: [{ type: "output_text", text, annotations: [] }],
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

function assistant(content: unknown[], itemText: string): any {
	return {
		role: "assistant",
		api: modelA.api,
		provider: modelA.provider,
		model: modelA.id,
		stopReason: "toolUse",
		timestamp: 2,
		content: structuredClone([...content, toolCall]),
		providerPayload: {
			type: "openaiResponsesHistory",
			provider: modelA.provider,
			dt: true,
			items: items(itemText),
		},
	};
}

function history(message: unknown): any[] {
	return [
		{
			role: "user",
			content: [{ type: "text", text: "question" }],
			timestamp: 1,
		},
		message,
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

function check(
	build: Encode,
	messages: unknown[],
	model: Model,
	replay: boolean,
) {
	const prepared = preparePiDispatch(messages, model, true, "/work");
	const input = build({
		model,
		context: { systemPrompt: ["system"], messages: prepared.messages },
		strictResponsesPairing: false,
		supportsImageDetailOriginal: false,
		nativeHistory: { replay, filterReasoning: false },
	});
	return {
		input,
		structure: prepared.structure,
		mismatch: piPreparedStructureMismatch({ input }, prepared.structure),
		wire: input
			.filter(
				(item: any) => item.type === "message" && item.role === "assistant",
			)
			.map((item: any) => item.content.map((part: any) => part.text).join("")),
	};
}

/** Inline reasoning then blank lines, with its reasoning cleared and its spans stripped. */
function clearedInline() {
	const original = assistant(
		[providerSummary, { type: "thinking", thinking: R }, signed("\n\n")],
		`<think>${R}</think>\n\n`,
	);
	const snapshot = snapshotLiftedNativeItems([original]);
	const prepared = structuredClone(original);
	for (const block of prepared.content)
		if (block.type === "thinking") {
			block.thinking = "";
			block.thinkingSignature = undefined;
		}
	stripEmptiedLiftedSpans([prepared], snapshot);
	expect(prepared.providerPayload.items[1].content[0].text).toBe("\n\n");
	return prepared;
}

const CASES: [string, () => any, string][] = [
	[
		"blank lines before a call",
		() => assistant([providerSummary, signed("\n\n")], "\n\n"),
		"\n\n",
	],
	["inline reasoning, then a newline, cleared", clearedInline, "\n\n"],
];

for (const [alias, build] of encoders)
	describe(`${alias}: a white-space-only text before a tool call`, () => {
		for (const [name, make, blank] of CASES) {
			test(`${name}: the cold request rebuilds the white-space message and is accepted`, () => {
				const cold = check(build, history(make()), modelA, false);
				expect(cold.wire).toEqual([blank]);
				expect(cold.mismatch).toBeUndefined();
			});

			test(`${name}: another model is accepted as before`, () => {
				expect(
					check(build, history(make()), modelB, true).mismatch,
				).toBeUndefined();
			});

			test(`${name}: a cold request with other white space is refused`, () => {
				const cold = check(build, history(make()), modelA, false);
				const sent = cold.input.map((item: any) =>
					item.type === "message" && item.role === "assistant"
						? {
								...item,
								content: [{ ...item.content[0], text: `${blank} ` }],
							}
						: item,
				);
				expect(
					piPreparedStructureMismatch({ input: sent }, cold.structure),
				).toBeDefined();
			});
		}
	});

describe("a warm request", () => {
	const [, build171] = encoders[0];
	const [, build18] = encoders[1];
	for (const [name, make] of CASES)
		test(`${name}: 18.2.1 and later drop the white-space item, accepted as before`, () => {
			const warm = check(build18, history(make()), modelA, true);
			expect(warm.wire).toEqual([]);
			expect(warm.mismatch).toBeUndefined();
		});

	for (const [name, make, blank] of CASES) {
		test(`${name}: 17.1.7 keeps the white-space item, and the whole request equals the rebuilt plan`, () => {
			const warm = check(build171, history(make()), modelA, true);
			expect(warm.wire).toEqual([blank]);
			expect(warm.mismatch).toBeUndefined();
		});

		test(`${name}: a 17.1.7 warm request with one white-space character changed matches no plan`, () => {
			const warm = check(build171, history(make()), modelA, true);
			const sent = warm.input.map((item: any) =>
				item.type === "message" && item.role === "assistant"
					? { ...item, content: [{ ...item.content[0], text: blank.slice(1) }] }
					: item,
			);
			expect(
				piPreparedStructureMismatch({ input: sent }, warm.structure),
			).toBeDefined();
		});
	}

	/**
	 * A later turn whose reply held inline reasoning between two visible texts:
	 * its stored item stands for two text blocks, so a warm request sends one
	 * row where the rebuilt plan has two.
	 */
	const severalBlocks = () => ({
		role: "assistant",
		api: modelA.api,
		provider: modelA.provider,
		model: modelA.id,
		stopReason: "stop",
		timestamp: 6,
		content: [
			{
				type: "text",
				text: "First ",
				textSignature: JSON.stringify({ v: 1, id: "msg_later" }),
			},
			{ type: "thinking", thinking: R },
			{
				type: "text",
				text: "answer",
				textSignature: JSON.stringify({ v: 1, id: "msg_later" }),
			},
		],
		providerPayload: {
			type: "openaiResponsesHistory",
			provider: modelA.provider,
			dt: true,
			items: [
				{
					type: "message",
					role: "assistant",
					id: "msg_later",
					status: "completed",
					content: [
						{
							type: "output_text",
							text: `First <think>${R}</think>answer`,
							annotations: [],
						},
					],
				},
			],
		},
	});
	const mixed = (make: () => any) => [
		...history(make()).slice(0, 3),
		{ role: "user", content: [{ type: "text", text: "more" }], timestamp: 5 },
		severalBlocks(),
		{ role: "user", content: [{ type: "text", text: "next" }], timestamp: 7 },
	];

	for (const [name, make, blank] of CASES) {
		test(`${name}: a 17.1.7 warm request that also replays a several-block item matches no plan and stays stopped`, () => {
			// Stated limit: the native plan has no row for the white-space item,
			// and the rebuilt plan has two rows for the later item.
			const warm = check(build171, mixed(make), modelA, true);
			expect(warm.wire).toEqual([blank, `First <think>${R}</think>answer`]);
			expect(warm.mismatch).toBeDefined();
		});

		test(`${name}: the same session is accepted warm on 18.2.1 and later and cold`, () => {
			expect(
				check(build18, mixed(make), modelA, true).mismatch,
			).toBeUndefined();
			expect(
				check(build171, mixed(make), modelA, false).mismatch,
			).toBeUndefined();
		});
	}
});

describe("outside Oh My Pi's Responses lanes", () => {
	test("plain Pi gets no extra plan for white space before a call, as before this rule", () => {
		// The rebuilt plans model Oh My Pi's warm replay dropping the white-space
		// item; plain Pi keeps the base result: the native replay alone.
		const message = assistant([providerSummary, signed("\n\n")], "\n\n");
		const pi: PiResponsesTextAlternatives = {};
		expect(piResponsesAssistantTexts(message, modelA, "pi", pi)).toEqual([]);
		expect(pi.fallback).toBeUndefined();
		expect(pi.cold).toBeUndefined();
		const omp: PiResponsesTextAlternatives = {};
		expect(piResponsesAssistantTexts(message, modelA, "omp", omp)).toEqual([]);
		expect(omp.fallback).toEqual([JSON.stringify(["\n\n", null])]);
	});
});
