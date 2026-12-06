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
	piPreparedStructureMismatch,
	preparePiDispatch,
} from "./pi-dispatch-structure";

// A reply whose stored items hold no visible output (only reasoning and
// white-space messages) and no tool call. Oh My Pi sends nothing for such a
// turn to the same model, whether the request replays stored items (warm) or
// rebuilds turns from their blocks (cold), on every version; another model gets
// the white-space message rebuilt from the block. Encoded with the hosts' real
// Responses encoders.
const { dir: root, cleanup } = createTestTempDir("mc-hidden-empty-");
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
const ITEM_ID = "msg_1067_blank";
const signed = (text: string) => ({
	type: "text",
	text,
	textSignature: JSON.stringify({ v: 1, id: ITEM_ID }),
});
const providerSummary = {
	type: "thinking",
	thinking: "Provider summary",
	thinkingSignature: '{"type":"reasoning","id":"rs_1067_blank"}',
	summary: true,
};
const reasoningItem = {
	type: "reasoning",
	id: "rs_1067_blank",
	summary: [{ type: "summary_text", text: "Provider summary" }],
};
const messageItem = (text: string) => ({
	type: "message",
	role: "assistant",
	id: ITEM_ID,
	status: "completed",
	content: [{ type: "output_text", text, annotations: [] }],
});

function assistant(content: unknown[], itemText: string, reasoning = true) {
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
			items: [...(reasoning ? [reasoningItem] : []), messageItem(itemText)],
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
		{ role: "user", content: [{ type: "text", text: "next" }], timestamp: 3 },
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
	return { input, structure: prepared.structure };
}

const assistantTexts = (input: any[]) =>
	input
		.filter((item) => item.type === "message" && item.role === "assistant")
		.map((item) => item.content.map((part: any) => part.text).join(""));

const CASES: [string, any][] = [
	[
		"a reply that is only a newline",
		assistant([providerSummary, signed("\n")], "\n"),
	],
	[
		"a reply that is only spaces, no provider reasoning",
		assistant([signed("  ")], "  ", false),
	],
];

for (const [alias, build] of encoders)
	describe(`${alias}: a same-model turn with no visible output`, () => {
		for (const [name, message] of CASES)
			test(name, () => {
				const messages = history(message);
				for (const replay of [true, false]) {
					const { input, structure } = check(build, messages, modelA, replay);
					// The host sends nothing for the turn, and the check expects no row.
					expect(assistantTexts(input)).toEqual([]);
					expect(
						piPreparedStructureMismatch({ input }, structure),
					).toBeUndefined();
				}
				const switched = check(build, messages, modelB, true);
				// Another model gets the white-space message and keeps its row.
				expect(assistantTexts(switched.input)).toContain(
					message.content.at(-1).text,
				);
				expect(
					piPreparedStructureMismatch(
						{ input: switched.input },
						switched.structure,
					),
				).toBeUndefined();
			});

		test("inline reasoning then a newline, after reasoning clearing", () => {
			const original = assistant(
				[providerSummary, { type: "thinking", thinking: R }, signed("\n")],
				`<think>${R}</think>\n`,
			);
			const snapshot = snapshotLiftedNativeItems([original]);
			const prepared = structuredClone(original);
			for (const block of prepared.content as any[])
				if (block.type === "thinking") {
					block.thinking = "";
					block.thinkingSignature = undefined;
				}
			stripEmptiedLiftedSpans([prepared], snapshot);
			expect(prepared.providerPayload.items[1]).toEqual(messageItem("\n"));
			for (const replay of [true, false]) {
				const { input, structure } = check(
					build,
					history(prepared),
					modelA,
					replay,
				);
				expect(assistantTexts(input)).toEqual([]);
				expect(
					piPreparedStructureMismatch({ input }, structure),
				).toBeUndefined();
			}
		});

		test("a request that still carries the white-space message is refused", () => {
			const [, message] = CASES[0];
			const { input, structure } = check(build, history(message), modelA, true);
			const at = input.findIndex((item: any) => item.role === "user");
			const sent = [...input];
			sent.splice(at + 1, 0, {
				type: "message",
				role: "assistant",
				content: [{ type: "output_text", text: "\n", annotations: [] }],
			});
			expect(
				piPreparedStructureMismatch({ input: sent }, structure),
			).toBeDefined();
		});

		test("a visible text block over white-space items keeps today's expectation", () => {
			// The host rebuilds the visible block; only a turn whose prepared
			// texts are all blank is expected to send nothing.
			const message = assistant([providerSummary, signed("Visible")], "\n");
			const { input, structure } = check(build, history(message), modelA, true);
			expect(assistantTexts(input)).toEqual(["Visible"]);
			expect(piPreparedStructureMismatch({ input }, structure)).toBeUndefined();
		});
	});

for (const [alias, build] of encoders)
	describe(`${alias}: the same turn on azure-openai-responses`, () => {
		test("a reply that is only a newline produces no row", () => {
			const azure = { ...modelA, api: "azure-openai-responses" };
			const message = {
				...assistant([providerSummary, signed("\n")], "\n"),
				api: azure.api,
			};
			for (const replay of [true, false]) {
				const { input, structure } = check(
					build,
					history(message),
					azure,
					replay,
				);
				expect(assistantTexts(input)).toEqual([]);
				expect(
					piPreparedStructureMismatch({ input }, structure),
				).toBeUndefined();
			}
		});
	});
