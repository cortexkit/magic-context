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

// A reply whose reasoning the model wrote inline, and whose visible pieces
// each lost their signature to Oh My Pi's assistant-message hook (issue 1067):
// three text blocks stand for one stored output_text. When Magic Context
// drops one of those blocks, the request must carry the drop placeholder as a
// part of its own (the request check's native-drop guard) and must not carry
// the dropped text, a reasoning span or the notation the model copied.
// Each message is built with the real hook and each request with the pinned
// host's own Responses encoder.
const { dir: root, cleanup } = createTestTempDir("mc-native-drop-");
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
const model = {
	api: "openai-responses",
	provider: PROVIDER,
	id: "gpt-native-drop",
	input: ["text"],
	identity: { class: "gpt" },
	compat: {},
};
const ITEM_ID = "msg_native_drop_check";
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

const SEGMENTS: Segment[] = [
	{ thinking: "reason one" },
	{ piece: "§11§ visible one" },
	{ thinking: "reason two" },
	{ piece: "§12§ visible two" },
	{ thinking: "reason three" },
	{ piece: "§13§ visible three" },
];
const VISIBLE = ["visible one", "visible two", "visible three"];
const span = (thinking: string) => `<thinking>${thinking}</thinking>`;
const storedText = SEGMENTS.map((segment) =>
	"thinking" in segment ? span(segment.thinking) : segment.piece,
).join("");

/**
 * The reply as Oh My Pi hands it to the context event: each span a thinking
 * block, each visible piece a text block run through the real hook (a block
 * the hook changed has no signature), one stored message item.
 */
function hostAssistant(): any {
	const pieces = SEGMENTS.flatMap((segment) =>
		"piece" in segment ? [segment.piece] : [],
	);
	const cleaned = runHook(pieces);
	let at = 0;
	const content = SEGMENTS.map((segment) => {
		if ("thinking" in segment)
			return { type: "thinking", thinking: segment.thinking };
		const original = pieces[at];
		const text = cleaned[at++];
		return text === original
			? { type: "text", text, textSignature: signature }
			: { type: "text", text };
	});
	return {
		role: "assistant",
		api: model.api,
		provider: model.provider,
		model: model.id,
		stopReason: "stop",
		timestamp: 2,
		content,
		providerPayload: {
			type: "openaiResponsesHistory",
			provider: model.provider,
			dt: true,
			items: [
				{
					type: "message",
					role: "assistant",
					id: ITEM_ID,
					status: "completed",
					content: [{ type: "output_text", text: storedText, annotations: [] }],
				},
			],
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

/**
 * One pass over the reply: the first visible block dropped, the others
 * labelled as tagging labels them, then the commit-time mirroring and the
 * end-of-pass strip. With `clearedInPlace`, reasoning clearing has emptied the
 * thinking blocks first, on the objects the message from before the pass's
 * text edits shares, as the host's pass does.
 */
function dropFirstBlock(clearedInPlace: boolean): any {
	const source = hostAssistant();
	const snapshot = snapshotLiftedNativeItems([source]);
	const prepared = { ...source, content: [...source.content] };
	if (clearedInPlace)
		for (const block of prepared.content)
			if (block.type === "thinking") block.thinking = "";
	let label = 701;
	prepared.content = prepared.content.map((block: any) =>
		block.type === "text"
			? { ...block, text: `§${label++}§ ${block.text}` }
			: block,
	);
	prepared.content[1] = { ...prepared.content[1], text: "[dropped §11§]" };
	const rewritten = new Set<string>();
	rewriteNativeAssistantTexts(prepared, source, undefined, {
		unsignedEdits: true,
		rewritten,
	});
	stripEmptiedLiftedSpans([prepared], snapshot, rewritten);
	return prepared;
}

/** The whole request check on the request the pinned encoder builds. */
function check(
	input: unknown[],
	prepared: ReturnType<typeof preparePiDispatch>,
) {
	return (
		piNativeDropWireMismatch({ input }, prepared.nativeDrops) ??
		piPreparedStructureMismatch({ input }, prepared.structure)
	);
}

function encode(messages: unknown[], replay = true) {
	const prepared = preparePiDispatch(messages, model, true, "/work");
	const input = buildResponsesInput({
		model,
		context: { systemPrompt: ["system"], messages: prepared.messages },
		strictResponsesPairing: false,
		supportsImageDetailOriginal: false,
		nativeHistory: { replay, filterReasoning: false },
	}) as any[];
	return { prepared, input };
}

const assistantParts = (input: any[]): string[][] =>
	input
		.filter((item) => item.type === "message" && item.role === "assistant")
		.map((item) => item.content.map((part: any) => part.text));

describe("a dropped visible block of a reply the hook rewrote", () => {
	for (const clearedInPlace of [false, true])
		test(`remains a standalone placeholder part in native replay${clearedInPlace ? ", with reasoning cleared in place" : ""}`, () => {
			const prepared = dropFirstBlock(clearedInPlace);
			const warm = encode(history(prepared));
			expect(assistantParts(warm.input)).toEqual([
				["[dropped §11§]", "visible two", "visible three"],
			]);
			expect(warm.prepared.nativeDrops).toHaveLength(1);
			expect(check(warm.input, warm.prepared)).toBeUndefined();
			// Rebuilt from the blocks (cold), the same request is sent too.
			const cold = encode(history(prepared), false);
			expect(check(cold.input, cold.prepared)).toBeUndefined();
		});

	test("the stored copy still holding the dropped text is refused", () => {
		// Before the end-of-pass write read the message from the snapshot, a
		// pass that cleared reasoning in place left the item's old pieces in
		// it: the dropped text went out with no placeholder.
		const prepared = dropFirstBlock(true);
		prepared.providerPayload.items[0].content = [
			{
				type: "output_text",
				text: VISIBLE.join(""),
				annotations: [],
			},
		];
		const warm = encode(history(prepared));
		expect(check(warm.input, warm.prepared)).toBe(
			"message=1 comparison=native_drop",
		);
	});

	for (const clearedInPlace of [false, true])
		test(`a request with the placeholder missing, merged or carrying removed text is refused${clearedInPlace ? " (reasoning cleared in place)" : ""}`, () => {
			const prepared = dropFirstBlock(clearedInPlace);
			const warm = encode(history(prepared));
			const index = warm.input.findIndex(
				(item) => item.type === "message" && item.role === "assistant",
			);
			const tamper = (parts: string[]) => {
				const input = structuredClone(warm.input);
				input[index].content = parts.map((text) => ({
					...warm.input[index].content[0],
					text,
				}));
				return check(input, warm.prepared);
			};
			const [placeholder, two, three] = [
				"[dropped §11§]",
				"visible two",
				"visible three",
			];
			expect(tamper([placeholder, two, three])).toBeUndefined();
			const refused: Record<string, string[]> = {
				placeholderMissing: [two, three],
				placeholderMerged: [`${placeholder}${two}`, three],
				placeholderAffixed: [`${placeholder}x`, two, three],
				droppedTextBack: [placeholder, VISIBLE[0], two, three],
				droppedTextAppended: [placeholder, `${two}${VISIBLE[0]}`, three],
				reasoningSpan: [placeholder, span("reason two"), two, three],
				reasoningInline: [placeholder, `${span("reason two")}${two}`, three],
				copiedNotation: [placeholder, `§12§ ${two}`, three],
				notationPart: [placeholder, "§12§ ", two, three],
				trailingText: [placeholder, two, three, "x"],
			};
			for (const [name, parts] of Object.entries(refused))
				expect(tamper(parts), name).toBeDefined();
		});
});
