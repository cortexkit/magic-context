import { afterAll, describe, expect, test } from "bun:test";
import { mkdirSync } from "node:fs";
import { createRequire } from "node:module";
import { join } from "node:path";
import { createTestTempDir } from "@magic-context/core/shared/test-temp-dir";
import {
	callItem,
	diskForm,
	hostReply,
	loadOmpHost,
	MODEL_A,
	messageItem,
	type OmpHost,
	type OutputItem,
	type ReasoningDone,
	reasoningItem,
	type SummaryMode,
} from "./__tests__/omp-host-reply";
import {
	exerciseOmpLoggerFiles,
	pinOmpLoggerFiles,
	reportOmpLogDescriptors,
} from "./__tests__/omp-log-files";
import {
	matchLiftedMessage,
	matchLiftedReplyWithoutText,
	matchLiftedSpanAcrossItems,
} from "./lifted-reasoning-pi";
import {
	removeNativeToolCall,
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

// A model behind an OpenAI Responses gateway opens an inline reasoning tag in
// one stored message item and does not close it there. Oh My Pi keeps the
// span open into the next item, and a provider reasoning item streamed while
// it is open has its summary appended to the open block. Every shape below is
// one measured on real Oh My Pi hosts (18.2.6, 18.9.0, 19.4.3, 19.4.4) with
// the mock provider; here each message is built by the pinned hosts' own
// stream code and healer (`processResponsesStream`, `wrapLeakedThinkingStream`)
// and each request by their own Responses encoder.
const { dir: root, cleanup } = createTestTempDir("mc-lifted-across-");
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
// 17.1.7: the oldest pinned healer; 18.8.9: two blocks, no `summary` key (as
// 18.2.6); 18.19.0: `summary: true` on the merged block (as 19.4.x).
const aliases = ["omp-pi-ai-171", "omp-pi-ai-1889", "omp-pi-ai-18190"];
await pinOmpLoggerFiles(root, aliases);
const require = createRequire(import.meta.url);
const hosts: OmpHost[] = [];
for (const alias of aliases) {
	const aiRoot = require.resolve(`${alias}/package.json`).slice(0, -12);
	hosts.push(await loadOmpHost(alias, aiRoot));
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

const modelA = MODEL_A;
const modelB = { ...MODEL_A, id: "gpt-fixture-b", name: "gpt-fixture-b" };
type Model = typeof modelA;

// The real-host probe's texts.
const A = "Plan: list the fixture files, then pick the largest one.";
const S = "Summary: listing fixtures first.";
const B = "Next: read four fixtures to compare their sizes.";
const C = "Third item: still inside the open span.";
const X = " Then compare sizes.";
const V = "Visible reply after the span.";
const A140 =
	"First, list every fixture file in the work folder.\n\nThen read four of them in parallel.\n\nFinally compare their sizes and report the largest.";
const S40 = "Summary: plan a fixture survey, then go.";
const C128 =
	"Reading four fixtures now; the first two are small, the last two may be larger, so I will compare all of them before I answer it";
const RS60 = `rs_${"0123456789abcdef".repeat(4).slice(0, 57)}`;

type Shape = {
	name: string;
	/** Message texts and reasoning summaries, in stored order. */
	items: ({ msg: string } | { rs: readonly string[] })[];
	mode: SummaryMode;
	done?: ReasoningDone;
	rsId?: string;
	enc?: string;
	calls?: number;
};
const unclosed = (open: string, name: string): Shape => ({
	name,
	items: [{ msg: open + A }, { rs: [S] }, { msg: B }],
	mode: "full",
});

/**
 * Every variation measured on real hosts (summary streamed in full, as deltas
 * or only in the done item; the reporter's stored reasoning item; a done event
 * the host cannot match; the tag forms; a span closed in the second item, with
 * and without visible text; three items; white space at the borders), plus
 * several summary parts, one message item, visible text before the span, and
 * visible text between a carried-in part and a new span.
 */
const SHAPES: Shape[] = [
	{
		name: "reported-full",
		items: [{ msg: `<thinking>${A140}` }, { rs: [S40] }, { msg: C128 }],
		mode: "full",
	},
	{
		name: "reported-full-enc-empty",
		items: [{ msg: `<thinking>${A140}` }, { rs: [S40] }, { msg: C128 }],
		mode: "full",
		rsId: RS60,
		enc: "",
	},
	{
		name: "reported-full-enc-blob",
		items: [{ msg: `<thinking>${A140}` }, { rs: [S40] }, { msg: C128 }],
		mode: "full",
		rsId: RS60,
		enc: "gAAAA-made-up-opaque-blob",
	},
	{
		name: "reported-full-noid-added",
		items: [{ msg: `<thinking>${A140}` }, { rs: [S40] }, { msg: C128 }],
		mode: "full",
		done: "noid-added",
	},
	{
		name: "reported-full-newid",
		items: [{ msg: `<thinking>${A140}` }, { rs: [S40] }, { msg: C128 }],
		mode: "full",
		done: "newid",
	},
	{
		name: "reported-deltas-noid-added",
		items: [{ msg: `<thinking>${A140}` }, { rs: [S40] }, { msg: C128 }],
		mode: "deltas",
		done: "noid-added",
	},
	{
		name: "unrelated-full",
		items: [{ msg: `<thinking>${A}` }, { rs: [S] }, { msg: B }],
		mode: "full",
	},
	{
		name: "unrelated-deltas",
		items: [{ msg: `<thinking>${A}` }, { rs: [S] }, { msg: B }],
		mode: "deltas",
	},
	{
		name: "unrelated-done",
		items: [{ msg: `<thinking>${A}` }, { rs: [S] }, { msg: B }],
		mode: "done",
	},
	{
		name: "s-eq-a",
		items: [{ msg: `<thinking>${A}` }, { rs: [A] }, { msg: B }],
		mode: "full",
	},
	{
		name: "s-a-plus",
		items: [{ msg: `<thinking>${A}` }, { rs: [A + X] }, { msg: B }],
		mode: "full",
	},
	{
		name: "no-reasoning",
		items: [{ msg: `<thinking>${A}` }, { msg: B }],
		mode: "full",
	},
	{
		name: "closed-in-b",
		items: [{ msg: `<thinking>${A}` }, { rs: [S] }, { msg: `${B}</thinking>` }],
		mode: "full",
	},
	{
		name: "closed-in-b-visible",
		items: [
			{ msg: `<thinking>${A}` },
			{ rs: [S] },
			{ msg: `${B}</thinking>${V}` },
		],
		mode: "full",
	},
	unclosed("<think>", "think"),
	unclosed("<scratchpad>", "scratchpad"),
	unclosed("```thinking\n", "fence"),
	unclosed("<|channel>thought\n", "gemma"),
	unclosed("<|start|>assistant<|channel|>analysis<|message|>", "harmony-full"),
	unclosed("<|channel|>analysis<|message|>", "harmony-bare"),
	{
		name: "three-items",
		items: [{ msg: `<thinking>${A}` }, { rs: [S] }, { msg: B }, { msg: C }],
		mode: "full",
	},
	{
		name: "ws-borders",
		items: [{ msg: `<thinking>\n${A}\n` }, { rs: [S] }, { msg: `\n${B}\n\n` }],
		mode: "full",
	},
	{
		name: "two-parts-full",
		items: [{ msg: `<thinking>${A}` }, { rs: [S, X.trim()] }, { msg: B }],
		mode: "full",
	},
	{
		name: "two-parts-deltas",
		items: [{ msg: `<thinking>${A}` }, { rs: [S, X.trim()] }, { msg: B }],
		mode: "deltas",
	},
	{
		name: "one-item-full",
		items: [{ msg: `<thinking>${A}` }, { rs: [S] }],
		mode: "full",
	},
	{
		name: "one-item-deltas",
		items: [{ msg: `<thinking>${A}` }, { rs: [S] }],
		mode: "deltas",
	},
	{
		name: "visible-first",
		items: [{ msg: `${V}<thinking>${A}` }, { rs: [S] }, { msg: B }],
		mode: "full",
	},
	{
		// The summary arrives only in the done item, so the provider's reasoning
		// block stands apart and the second item holds only the rest of the span.
		name: "visible-first-done",
		items: [{ msg: `${V}<thinking>${A}` }, { rs: [S] }, { msg: B }],
		mode: "done",
	},
	{
		name: "middle-visible",
		items: [
			{ msg: `<thinking>${A}` },
			{ rs: [S] },
			{ msg: `${B}</thinking>${V}<thinking>${X}` },
			{ msg: C },
		],
		mode: "full",
	},
];

function outputOf(shape: Shape): OutputItem[] {
	let messages = 0;
	const output = shape.items.map((entry) =>
		"msg" in entry
			? messageItem(`msg_probe_${messages++}`, entry.msg)
			: reasoningItem(shape.rsId ?? "rs_probe_0", entry.rs, {
					...(shape.enc !== undefined ? { encrypted_content: shape.enc } : {}),
				}),
	);
	for (let n = 0; n < (shape.calls ?? 1); n++) output.push(callItem(n));
	return output;
}

/** The message as the context event sees it: the live process or the session file. */
async function build(host: OmpHost, shape: Shape, form: "live" | "disk") {
	const live = await hostReply(host, outputOf(shape), shape.mode, {
		reasoningDone: shape.done,
	});
	return form === "live" ? live : diskForm(live);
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

/** The pass's end: an edit (optionally), then the strip, against the entry snapshot. */
function pass(
	original: any,
	edit: (assistant: any) => void = () => {},
	rewritten?: Set<string>,
) {
	const snapshot = snapshotLiftedNativeItems([original]);
	const prepared = structuredClone(original);
	edit(prepared);
	const outcome = stripEmptiedLiftedSpans([prepared], snapshot, rewritten);
	return { prepared, outcome, snapshot };
}

function encode(
	host: OmpHost,
	messages: unknown[],
	model: Model,
	replay: boolean,
) {
	return host.encode({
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
	host: OmpHost,
	messages: unknown[],
	model: Model,
	replay: boolean,
	sent?: unknown[],
) {
	const prepared = preparePiDispatch(messages, model, true, "/work");
	const input = encode(host, sent ?? prepared.messages, model, replay);
	return {
		mismatch: piPreparedStructureMismatch({ input }, prepared.structure),
		wire: assistantTexts(input),
	};
}

function allRequests(host: OmpHost, messages: unknown[]) {
	return {
		warm: check(host, messages, modelA, true),
		cold: check(host, messages, modelA, false),
		switched: check(host, messages, modelB, true),
	};
}

const storedTexts = (message: any): string[] =>
	message.providerPayload.items
		.filter((item: any) => item.type === "message")
		.map((item: any) => item.content.map((part: any) => part.text).join(""));

/** Every piece of inline reasoning the stored items held, as the blocks read it. */
function reasoningPieces(message: any): string[] {
	const reading = matchLiftedSpanAcrossItems(
		message.content,
		message.providerPayload.items,
	);
	if (!reading) throw new Error("not read");
	return reading.matches.flatMap((match) =>
		[...match.spans.values()]
			.flat()
			.map(([start, end]) => match.itemText.slice(start, end)),
	);
}

const FORMS = ["live", "disk"] as const;

for (const host of hosts)
	for (const form of FORMS)
		describe(`${host.name}, ${form}: a span left open across stored items`, () => {
			for (const shape of SHAPES)
				test(`${shape.name}: read exactly, sent warm, cleared without its reasoning`, async () => {
					const message = await build(host, shape, form);
					const items = message.providerPayload.items;
					const reply = matchLiftedReplyWithoutText(message.content, items);
					if (shape.name.startsWith("one-item") && reply) {
						// 17.1.7 does not merge a summary streamed as deltas: the block
						// holds the span alone, and the reading without text reads it.
						expect(host.name).toBe("omp-pi-ai-171");
						expect(shape.mode).toBe("deltas");
						expect(
							matchLiftedSpanAcrossItems(message.content, items),
						).toBeUndefined();
						return;
					}
					// Neither existing reading reads every stored message item; the third
					// one does. (`matchLiftedMessage` binds only items a text block names.)
					const bound = matchLiftedMessage(message.content, items);
					expect(bound?.length ?? 0).toBeLessThan(storedTexts(message).length);
					expect(reply).toBeUndefined();
					const reading = matchLiftedSpanAcrossItems(message.content, items);
					expect(reading).toBeDefined();
					expect(reading!.matches.map((match) => match.itemText)).toEqual(
						storedTexts(message),
					);

					// Kept: the warm request sends every stored message item and is
					// accepted; a cold request and another model are accepted too.
					const kept = pass(message);
					expect(kept.outcome).toEqual({ items: 0, spans: 0, skipped: 0 });
					const before = allRequests(host, history(kept.prepared));
					expect(before.warm.wire).toEqual(storedTexts(message));
					expect(before.warm.mismatch).toBeUndefined();
					expect(before.cold.mismatch).toBeUndefined();
					expect(before.switched.mismatch).toBeUndefined();

					// Cleared: the strip takes every piece out, leaves visible text,
					// removes an item with nothing left; the warm request no longer
					// carries any reasoning and is accepted.
					const pieces = reasoningPieces(message);
					const cleared = pass(message, clear);
					expect(cleared.outcome.items).toBeGreaterThan(0);
					expect(cleared.outcome.skipped).toBe(0);
					const after = allRequests(host, history(cleared.prepared));
					expect(after.warm.mismatch).toBeUndefined();
					expect(after.cold.mismatch).toBeUndefined();
					expect(after.switched.mismatch).toBeUndefined();
					for (const text of after.warm.wire) {
						for (const piece of pieces) expect(text).not.toContain(piece);
						expect(text.length).toBeGreaterThan(0);
					}
					const visible = message.content
						.filter((block: any) => block.type === "text")
						.map((block: any) => block.text);
					expect(after.warm.wire.join("")).toBe(visible.join(""));
					// The reasoning item stays.
					expect(
						cleared.prepared.providerPayload.items.filter(
							(item: any) => item.type === "reasoning",
						),
					).toEqual(items.filter((item: any) => item.type === "reasoning"));
					// A cleared turn after the strip is read by the existing check:
					// the third reading no longer applies to it.
					expect(
						matchLiftedSpanAcrossItems(
							cleared.prepared.content,
							cleared.prepared.providerPayload.items,
						),
					).toBeUndefined();

					// Without the strip the cleared turn still sends its reasoning
					// and is refused; so is the stored copy put back after it.
					const unstripped = clear(structuredClone(message));
					expect(
						check(host, history(unstripped), modelA, true).mismatch,
					).toBeDefined();
					const stale = structuredClone(cleared.prepared);
					stale.providerPayload = structuredClone(message.providerPayload);
					const sent = check(
						host,
						history(cleared.prepared),
						modelA,
						true,
						preparePiDispatch(history(stale), modelA, true, "/work").messages,
					);
					expect(sent.wire).toEqual(storedTexts(message));
					expect(sent.mismatch).toBeDefined();
				});
		});

const shapeNamed = (name: string) => {
	const shape = SHAPES.find((entry) => entry.name === name);
	if (!shape) throw new Error(name);
	return shape;
};
const itemsOf = (message: any) => message.providerPayload.items as any[];
const messageItemsOf = (message: any) =>
	itemsOf(message).filter((item) => item.type === "message");
const setText = (item: any, text: string) => {
	item.content = [{ ...item.content[0], text }];
};
const thinkingBlocks = (message: any) =>
	message.content.filter((block: any) => block.type === "thinking");
const read = (message: any) =>
	matchLiftedSpanAcrossItems(message.content, itemsOf(message));

/** The warm request built from `message` itself: refused unless a reading accepts it. */
const warmRefused = (host: OmpHost, message: any) =>
	check(host, history(message), modelA, true).mismatch !== undefined;

const summaryHost = hosts[hosts.length - 1];
const plainHost = hosts[1];

// Visible text before a span left open in the first item, a provider
// reasoning item whose summary arrives only in its done item (so the host
// keeps the provider's block apart), the rest of the span in the second
// item, then a tool call. The first reading binds the first item by its
// text block, which leaves the second item with no text block of its own;
// the request check must also try `matchLiftedSpanAcrossItems` there.
describe("visible text first, the summary only in the done item", () => {
	const VD = "Visible before the open span.";
	const AD = "Reasoning opened in the first item.";
	const BD = "Reasoning continued in the second item.";
	const SD = "Summary present only in the done item.";
	for (const host of [plainHost, summaryHost])
		for (const form of FORMS)
			test(`${host.name}, ${form}: read exactly and sent warm`, async () => {
				const live = await hostReply(
					host,
					[
						messageItem("defect_msg_0", `${VD}<thinking>${AD}`),
						reasoningItem("defect_rs", [SD]),
						messageItem("defect_msg_1", BD),
						callItem(0),
					],
					"done",
				);
				const message = form === "live" ? live : diskForm(live);
				const items = message.providerPayload.items;
				// `matchLiftedMessage` binds only the first item.
				expect(
					matchLiftedMessage(message.content, items)?.map(
						(match) => match.itemIndex,
					),
				).toEqual([0]);
				const reading = matchLiftedSpanAcrossItems(message.content, items);
				expect(reading?.matches.map((match) => match.itemText)).toEqual([
					`${VD}<thinking>${AD}`,
					BD,
				]);
				const requests = allRequests(host, history(message));
				expect(requests.warm.wire).toEqual([`${VD}<thinking>${AD}`, BD]);
				expect(requests.warm.mismatch).toBeUndefined();
				expect(requests.cold.mismatch).toBeUndefined();
				expect(requests.switched.mismatch).toBeUndefined();
			});
});

describe("what the reading refuses", () => {
	for (const host of [plainHost, summaryHost])
		for (const form of FORMS) {
			const label = `${host.name}, ${form}`;
			const refuses = async (
				name: string,
				edit: (message: any) => void,
				shape = "unrelated-full",
			) => {
				const message = await build(host, shapeNamed(shape), form);
				expect(read(message)).toBeDefined();
				edit(message);
				expect(read(message)).toBeUndefined();
				expect(warmRefused(host, message)).toBe(true);
				return name;
			};
			test(`${label}: one character changed in the first item`, () =>
				refuses("first", (m) => {
					const item = messageItemsOf(m)[0];
					setText(item, item.content[0].text.replace("Plan", "plan"));
				}));
			test(`${label}: one character changed in the second item`, () =>
				refuses("second", (m) => {
					const item = messageItemsOf(m)[1];
					setText(item, item.content[0].text.replace("Next", "next"));
				}));
			test(`${label}: the merged block's tail changed`, async () => {
				const message = await build(host, shapeNamed("unrelated-full"), form);
				const block = thinkingBlocks(message)[0];
				expect(block.thinking).toBe(`${A}${S}\n\n`);
				block.thinking = `${A}${S}\n`;
				expect(read(message)).toBeUndefined();
				expect(warmRefused(host, message)).toBe(true);
			});
			test(`${label}: the stored summary differs from the merged tail`, () =>
				refuses("summary", (m) => {
					const reasoning = itemsOf(m).find(
						(item) => item.type === "reasoning",
					);
					reasoning.summary = [{ type: "summary_text", text: `${S}!` }];
				}));
			test(`${label}: a tail that belongs to another reasoning item`, () =>
				refuses("other reasoning", (m) => {
					const reasoning = itemsOf(m).find(
						(item) => item.type === "reasoning",
					);
					// The tail's summary sits in a reasoning item that is not the one
					// directly after the open item.
					itemsOf(m).unshift({ ...structuredClone(reasoning), id: "rs_other" });
					reasoning.summary = [{ type: "summary_text", text: "Other." }];
				}));
			test(`${label}: the second item's text as a text block`, () =>
				refuses("text block", (m) => {
					const block = thinkingBlocks(m)[1];
					delete block.thinking;
					block.type = "text";
					block.text = B;
					block.textSignature = JSON.stringify({ v: 1, id: "msg_probe_1" });
				}));
			test(`${label}: visible text placed in the carried-in part`, () =>
				refuses(
					"visible in span",
					(m) => {
						const item = messageItemsOf(m)[1];
						setText(item, `${V}</thinking>${V}`);
					},
					"closed-in-b-visible",
				));
			test(`${label}: the two message items swapped`, () =>
				refuses("swapped", (m) => {
					const items = itemsOf(m);
					const first = items.findIndex((item) => item.type === "message");
					const second = items.findIndex(
						(item, index) => index > first && item.type === "message",
					);
					[items[first], items[second]] = [items[second], items[first]];
				}));
			test(`${label}: an extra message item at the end`, () =>
				refuses("extra", (m) => {
					const items = itemsOf(m);
					items.splice(
						items.findIndex((item) => item.type === "function_call"),
						0,
						messageItem("msg_extra", "Extra."),
					);
				}));
			test(`${label}: an extra message item between the two`, () =>
				refuses("extra between", (m) => {
					const items = itemsOf(m);
					items.splice(
						items.findIndex((item) => item.type === "reasoning") + 1,
						0,
						messageItem("msg_extra", "<thinking>Extra."),
					);
				}));
			test(`${label}: a call between the two message items`, () =>
				refuses("call between", (m) => {
					const items = itemsOf(m);
					const call = items.find((item) => item.type === "function_call");
					items.splice(items.indexOf(call), 1);
					items.splice(
						items.findIndex((item) => item.type === "reasoning") + 1,
						0,
						call,
					);
				}));
			test(`${label}: two reasoning items after the open item`, () =>
				refuses("two reasoning", (m) => {
					const items = itemsOf(m);
					const reasoning = items.find((item) => item.type === "reasoning");
					items.splice(items.indexOf(reasoning) + 1, 0, {
						type: "reasoning",
						id: "rs_second",
						summary: [],
					});
				}));
			test(`${label}: an empty carried-in part`, () =>
				refuses(
					"empty carried part",
					(m) => {
						const item = messageItemsOf(m)[1];
						setText(item, `</thinking>${item.content[0].text}`);
					},
					"closed-in-b",
				));
			test(`${label}: a fenced span does not carry into the next item`, () =>
				refuses("fence carry", (m) => {
					const item = messageItemsOf(m)[0];
					setText(item, `\`\`\`thinking\n${A}`);
				}));
			test(`${label}: a non-empty unsigned block that took no text`, () =>
				refuses("stray block", (m) => {
					const calls = m.content.findIndex((b: any) => b.type === "toolCall");
					m.content.splice(calls, 0, { type: "thinking", thinking: "Stray." });
				}));
			test(`${label}: an unconsumed text block`, () =>
				refuses("stray text", (m) => {
					m.content.push({
						type: "text",
						text: "Stray.",
						textSignature: JSON.stringify({ v: 1, id: "msg_probe_1" }),
					});
				}));
		}

	test("a signature that names another reasoning item", async () => {
		for (const [shape, signature] of [
			["unrelated-full", '{"type":"reasoning","id":"rs_other"}'],
			[
				"reported-full-enc-blob",
				`{"type":"reasoning","id":"${RS60}","encrypted_content":"other-blob"}`,
			],
			["unrelated-full", '{"type":"message","id":"rs_probe_0"}'],
			["unrelated-full", "not json"],
		] as const) {
			const message = await build(summaryHost, shapeNamed(shape), "live");
			expect(read(message)).toBeDefined();
			thinkingBlocks(message)[0].thinkingSignature = signature;
			expect(read(message)).toBeUndefined();
			expect(warmRefused(summaryHost, message)).toBe(true);
		}
	});

	test("a signature that names the reasoning item by encrypted content or by id is read", async () => {
		const blob = await build(
			summaryHost,
			shapeNamed("reported-full-enc-blob"),
			"live",
		);
		const signature = JSON.parse(thinkingBlocks(blob)[0].thinkingSignature);
		expect(signature.encrypted_content).toBe("gAAAA-made-up-opaque-blob");
		expect(read(blob)).toBeDefined();
		// With encrypted content the id does not decide.
		thinkingBlocks(blob)[0].thinkingSignature = JSON.stringify({
			...signature,
			id: "rs_other",
		});
		expect(read(blob)).toBeDefined();
		const empty = await build(
			summaryHost,
			shapeNamed("reported-full-enc-empty"),
			"live",
		);
		expect(
			JSON.parse(thinkingBlocks(empty)[0].thinkingSignature).encrypted_content,
		).toBe("");
		expect(read(empty)).toBeDefined();
	});

	test("the merged block must be the only marked block that takes text", async () => {
		for (const edit of [
			(block: any) => {
				block.summary = false;
			},
			(block: any) => {
				block.redacted = true;
			},
		]) {
			const message = await build(
				summaryHost,
				shapeNamed("unrelated-full"),
				"live",
			);
			edit(thinkingBlocks(message)[0]);
			expect(read(message)).toBeUndefined();
		}
		// A marked block holding only the span (no tail) is the provider's own
		// and cannot read it.
		const message = await build(
			summaryHost,
			shapeNamed("unrelated-full"),
			"live",
		);
		thinkingBlocks(message)[0].thinking = A;
		expect(read(message)).toBeUndefined();
	});

	test("one message item without a summary tail is left to the reading without text", async () => {
		const message = await build(
			summaryHost,
			shapeNamed("one-item-full"),
			"disk",
		);
		const block = thinkingBlocks(message)[0];
		block.thinking = A;
		delete block.summary;
		expect(read(message)).toBeUndefined();
		expect(
			matchLiftedReplyWithoutText(message.content, itemsOf(message)),
		).toBeDefined();
	});
});

describe("what the reading refuses, on hand-built replies", () => {
	const lifted = (thinking: string) => ({ type: "thinking", thinking });
	const call = {
		type: "toolCall",
		id: "call_probe_0|fc_probe_0",
		name: "read",
		arguments: {},
	};
	const reply = (content: any[], items: any[]) => ({
		role: "assistant",
		api: modelA.api,
		provider: modelA.provider,
		model: modelA.id,
		stopReason: "toolUse",
		timestamp: 2,
		content: [...content, call],
		providerPayload: {
			type: "openaiResponsesHistory",
			provider: modelA.provider,
			dt: true,
			items: [...items, callItem(0)],
		},
	});

	test("control: a span carried from one item into the next is read", () => {
		const message = reply(
			[lifted(A), lifted(B)],
			[
				messageItem("msg_probe_0", `<thinking>${A}`),
				messageItem("msg_probe_1", B),
			],
		);
		expect(read(message)).toBeDefined();
		expect(warmRefused(summaryHost, message)).toBe(false);
	});

	test("two message items that each close their own span are not read (the second does not follow an open span)", () => {
		const message = reply(
			[lifted(A), lifted(B)],
			[
				messageItem("msg_probe_0", `<thinking>${A}</thinking>`),
				messageItem("msg_probe_1", `<thinking>${B}</thinking>`),
			],
		);
		expect(read(message)).toBeUndefined();
		expect(warmRefused(summaryHost, message)).toBe(true);
	});

	test("a carried-in part must be the whole text of its block", () => {
		const message = reply(
			[lifted(A), lifted(`${B}x`)],
			[
				messageItem("msg_probe_0", `<thinking>${A}`),
				messageItem("msg_probe_1", `${B}</thinking>`),
			],
		);
		expect(read(message)).toBeUndefined();
		expect(warmRefused(summaryHost, message)).toBe(true);
	});

	test("a visible text block signed with another item's id is not read in this item", () => {
		const message = reply(
			[
				lifted(A),
				lifted(B),
				{
					type: "text",
					text: V,
					textSignature: JSON.stringify({ v: 1, id: "msg_probe_0" }),
				},
			],
			[
				messageItem("msg_probe_0", `<thinking>${A}`),
				messageItem("msg_probe_1", `${B}</thinking>${V}`),
			],
		);
		expect(read(message)).toBeUndefined();
		expect(warmRefused(summaryHost, message)).toBe(true);
	});

	test("a carried-in item that is only white space stays stopped", () => {
		const message = reply(
			[lifted(A), lifted("\n\n")],
			[
				messageItem("msg_probe_0", `<thinking>${A}`),
				messageItem("msg_probe_1", "\n\n"),
			],
		);
		expect(read(message)).toBeUndefined();
	});
});

describe("clearing empties every thinking block of a message at once", () => {
	test("clearOldReasoningPi and its replay leave no block of a span uncleared", async () => {
		const { clearOldReasoningPi } = await import("./reasoning-replay-pi");
		for (const name of [
			"three-items",
			"closed-in-b-visible",
			"unrelated-done",
		]) {
			const message = await build(summaryHost, shapeNamed(name), "live");
			const messages = [structuredClone(message)];
			clearOldReasoningPi({
				messages,
				messageIdToMaxTag: new Map([["m", 1]]),
				piMessageStableId: () => "m",
				maxCutoff: 10,
			});
			const blocks = thinkingBlocks(messages[0]);
			expect(blocks.length).toBeGreaterThan(1);
			for (const block of blocks) {
				expect(block.thinking).toBe("");
				expect(block.thinkingSignature).toBeUndefined();
			}
		}
	});
});

describe("drops", () => {
	const PLACEHOLDER = "[dropped §5§]";
	const COMPRESSED = "Visible reply.";

	/** Remove every call as the transcript commit does: the part and its stored item. */
	const removeCalls = (assistant: any) => {
		for (const block of assistant.content.filter(
			(part: any) => part.type === "toolCall",
		)) {
			assistant.content = assistant.content.filter(
				(part: any) => part !== block,
			);
			removeNativeToolCall(assistant, block.id);
		}
	};
	const withoutResults = (messages: any[]) =>
		messages.filter((message) => message.role !== "toolResult");

	for (const form of FORMS)
		test(`${form}: dropped calls leave the reading as it is; with the clear the items go`, async () => {
			const message = await build(
				summaryHost,
				shapeNamed("reported-full"),
				form,
			);
			const kept = pass(message, removeCalls);
			expect(kept.outcome.items).toBe(0);
			const warm = check(
				summaryHost,
				withoutResults(history(kept.prepared)),
				modelA,
				true,
			);
			expect(warm.wire).toEqual(storedTexts(message));
			expect(warm.mismatch).toBeUndefined();
			const cleared = pass(message, (assistant) => {
				removeCalls(assistant);
				clear(assistant);
			});
			expect(itemsOf(cleared.prepared).map((item) => item.type)).toEqual([
				"reasoning",
			]);
			const after = allRequests(
				summaryHost,
				withoutResults(history(cleared.prepared)),
			);
			expect(after.warm.wire).toEqual([]);
			expect(after.warm.mismatch).toBeUndefined();
			expect(after.cold.mismatch).toBeUndefined();
		});

	/**
	 * Rewrite the visible text block `index` to `text` as the transcript commit
	 * does, then run the strip; returns the prepared message.
	 */
	const rewriteVisible = (
		message: any,
		index: number,
		text: string,
		edit: (assistant: any) => void = () => {},
	) => {
		const rewritten = new Set<string>();
		const result = pass(
			message,
			(assistant) => {
				const previous = structuredClone(assistant);
				assistant.content.filter((b: any) => b.type === "text")[index].text =
					text;
				edit(assistant);
				rewriteNativeAssistantTexts(assistant, previous, undefined, {
					unsignedEdits: true,
					rewritten,
				});
			},
			rewritten,
		);
		return result;
	};

	const cases = [
		{ shape: "closed-in-b-visible", index: 0, where: "the last item" },
		{ shape: "visible-first", index: 0, where: "the first item" },
		{ shape: "middle-visible", index: 0, where: "the middle item" },
	];
	for (const form of FORMS)
		for (const { shape, index, where } of cases)
			for (const [kind, text] of [
				["a drop placeholder", PLACEHOLDER],
				["compressed text", COMPRESSED],
			] as const)
				test(`${form}, ${shape}: ${kind} written over ${where} takes every piece of the span out`, async () => {
					const message = await build(summaryHost, shapeNamed(shape), form);
					const pieces = reasoningPieces(message);
					const { prepared, outcome } = rewriteVisible(message, index, text);
					expect(outcome.skipped).toBe(0);
					const { warm, cold, switched } = allRequests(
						summaryHost,
						history(prepared),
					);
					expect(warm.mismatch).toBeUndefined();
					expect(cold.mismatch).toBeUndefined();
					expect(switched.mismatch).toBeUndefined();
					// Only the rewritten text goes out; nothing of the span, nothing of
					// the replaced text.
					expect(warm.wire).toEqual([text]);
					for (const piece of pieces)
						expect(warm.wire.join("")).not.toContain(piece);
					expect(warm.wire.join("")).not.toContain(V);
					// The reasoning item stays.
					expect(
						itemsOf(prepared).filter((item) => item.type === "reasoning"),
					).toHaveLength(1);
					// A later clear finds nothing left to take out.
					const later = rewriteVisible(message, index, text, clear);
					expect(itemsOf(later.prepared)).toEqual(itemsOf(prepared));
					// A request that still carries any removed item is refused.
					for (const original of messageItemsOf(message)) {
						if (
							itemsOf(prepared).some(
								(item) => JSON.stringify(item) === JSON.stringify(original),
							)
						)
							continue;
						const stale = structuredClone(prepared);
						const items = itemsOf(stale);
						items.splice(
							items.findIndex((item) => item.type === "function_call"),
							0,
							structuredClone(original),
						);
						const sent = check(
							summaryHost,
							history(prepared),
							modelA,
							true,
							preparePiDispatch(history(stale), modelA, true, "/work").messages,
						);
						expect(sent.mismatch).toBeDefined();
					}
				});

	test("without the record of the rewrite the span stays and the request is refused", async () => {
		const message = await build(
			summaryHost,
			shapeNamed("closed-in-b-visible"),
			"disk",
		);
		const { prepared } = pass(message, (assistant) => {
			const previous = structuredClone(assistant);
			assistant.content.find((b: any) => b.type === "text").text = PLACEHOLDER;
			rewriteNativeAssistantTexts(assistant, previous, undefined, {
				unsignedEdits: true,
			});
		});
		expect(storedTexts(prepared)).toEqual([`<thinking>${A}`, PLACEHOLDER]);
		expect(warmRefused(summaryHost, prepared)).toBe(true);
	});

	test("the label replay never touches an item that holds a piece of a span", async () => {
		const { applyNativeResponseTagReplayPi } = await import(
			"./native-replay-tags-pi"
		);
		const { createTestDb } = await import("./test-utils.test");
		for (const name of ["closed-in-b-visible", "visible-first", "fence"]) {
			const message = await build(summaryHost, shapeNamed(name), "live");
			const reading = read(message);
			expect(reading).toBeDefined();
			const pieceItems = new Set(
				reading!.matches
					.filter((match) => match.spans.size > 0)
					.map((match) => match.itemIndex),
			);
			// Every message item and every text block carries a leading label, so
			// discovery is tried on each item.
			const labelled = structuredClone(message);
			for (const item of messageItemsOf(labelled))
				setText(item, `§3§ ${item.content[0].text}`);
			for (const block of labelled.content)
				if (block.type === "text") block.text = `§3§ ${block.text}`;
			const db = createTestDb();
			const messages = [structuredClone(labelled)];
			try {
				applyNativeResponseTagReplayPi({
					db,
					sessionId: `labels-${name}`,
					messages,
					canApply: true,
				});
			} finally {
				db.close();
			}
			itemsOf(messages[0]).forEach((item, itemIndex) => {
				if (pieceItems.has(itemIndex))
					expect(item).toEqual(itemsOf(labelled)[itemIndex]);
			});
			if (name === "fence") {
				// The item after a fence is all visible text: its label goes, and
				// nothing else in the reply changes.
				const [first, second] = messageItemsOf(messages[0]);
				expect(first).toEqual(messageItemsOf(labelled)[0]);
				expect(second.content[0].text).toBe(B);
			}
		}
	});
});

describe("conditions the request check and the clearing record rely on", () => {
	const VISIBLE = "Visible reply.";

	/** Give the reply's tool call other ids, so two copies can share a request. */
	const renameCalls = (message: any, suffix: string) => {
		for (const block of message.content)
			if (block.type === "toolCall")
				block.id = `call_probe_0_${suffix}|fc_probe_0_${suffix}`;
		for (const item of itemsOf(message))
			if (item.type === "function_call") {
				item.id = `fc_probe_0_${suffix}`;
				item.call_id = `call_probe_0_${suffix}`;
			}
	};
	/** Rewrite each text block's signature, as the host would have signed it. */
	const resign = (
		message: any,
		change: (signature: Record<string, unknown>) => void,
	) => {
		for (const block of message.content)
			if (block.type === "text" && block.textSignature) {
				const signature = JSON.parse(block.textSignature);
				change(signature);
				block.textSignature = JSON.stringify(signature);
			}
	};
	/** Another id for the stored message items (only the first with `firstOnly`). */
	const rekey = (message: any, suffix: string, firstOnly = false) => {
		const items = messageItemsOf(message);
		for (const item of firstOnly ? items.slice(0, 1) : items) {
			const id = item.id;
			item.id = `${id}${suffix}`;
			resign(message, (signature) => {
				if (signature.id === id) signature.id = item.id;
			});
		}
	};
	const rephase = (message: any, phase: string) => {
		for (const item of messageItemsOf(message)) item.phase = phase;
		resign(message, (signature) => {
			signature.phase = phase;
		});
	};
	/** One request history holding several replies, each followed by its results. */
	const historyOf = (assistants: any[]) => [
		{
			role: "user",
			content: [{ type: "text", text: "question" }],
			timestamp: 1,
		},
		...assistants.flatMap((assistant, index) => [
			assistant,
			...assistant.content
				.filter((block: any) => block.type === "toolCall")
				.map((block: any) => ({
					role: "toolResult",
					toolCallId: block.id,
					toolName: "read",
					content: [{ type: "text", text: "ok" }],
					isError: false,
					timestamp: 3 + index,
				})),
		]),
		{ role: "user", content: [{ type: "text", text: "next" }], timestamp: 9 },
	];
	const warmOf = (assistants: any[]) =>
		check(summaryHost, historyOf(assistants), modelA, true);
	/** One pass that clears the reasoning of every reply: one snapshot, then the strip. */
	const clearAll = (originals: any[]) => {
		const snapshot = snapshotLiftedNativeItems(originals);
		const prepared = structuredClone(originals);
		for (const message of prepared) clear(message);
		return {
			prepared,
			outcome: stripEmptiedLiftedSpans(prepared, snapshot),
		};
	};
	const closedVisible = () =>
		build(summaryHost, shapeNamed("closed-in-b-visible"), "disk");

	for (const name of ["closed-in-b-visible", "visible-first-done"])
		test(`${name}: only Oh My Pi's check reads the stored items`, async () => {
			const message = await build(summaryHost, shapeNamed(name), "disk");
			const omp: PiResponsesTextAlternatives = {};
			expect(piResponsesAssistantTexts(message, modelA, "omp", omp)).toEqual(
				storedTexts(message).map((text) => JSON.stringify([text, null])),
			);
			// Stock Pi has no inline-tag scanner, so it never builds this reply;
			// its check keeps the block texts.
			expect(omp.fallback).toBeDefined();
			expect(piResponsesAssistantTexts(message, modelA, "pi", {})).toEqual(
				omp.fallback,
			);
		});

	test("an item phase the check cannot read keeps the block texts", async () => {
		const message = await build(
			summaryHost,
			shapeNamed("unrelated-full"),
			"disk",
		);
		const plain: PiResponsesTextAlternatives = {};
		expect(piResponsesAssistantTexts(message, modelA, "omp", plain)).toEqual(
			storedTexts(message).map((text) => JSON.stringify([text, null])),
		);
		// The second item holds no text block, so `matchLiftedSpanAcrossItems`
		// does not compare its phase; the check must still refuse to send it
		// under that phase.
		messageItemsOf(message)[1].phase = "not-a-phase";
		expect(read(message)).toBeDefined();
		const odd: PiResponsesTextAlternatives = {};
		expect(piResponsesAssistantTexts(message, modelA, "omp", odd)).toEqual(
			plain.fallback,
		);
		expect(odd.fallback).toBeUndefined();
	});

	test("choices made for the block texts are not applied to the stored items", async () => {
		const message = await closedVisible();
		// Before 18.22.1 the host rebuilds a partial-answer block without its
		// phase, so the block texts carry a second choice for that block.
		rephase(message, "partial_answer");
		expect(read(message)).toBeDefined();
		const alternatives: PiResponsesTextAlternatives = {};
		expect(
			piResponsesAssistantTexts(message, modelA, "omp", alternatives),
		).toEqual(
			storedTexts(message).map((text) =>
				JSON.stringify([text, "partial_answer"]),
			),
		);
		// The choice is indexed by block, not by stored item: it belongs to the
		// rebuilt plan only.
		expect(alternatives.rebuiltChoices?.size).toBe(1);
		expect(alternatives.primaryChoices).toBeUndefined();
	});

	test("two replies with the same stored items are not told apart: nothing is stripped and the request stops", async () => {
		const original = await closedVisible();
		const duplicate = structuredClone(original);
		renameCalls(duplicate, "duplicate");
		const { prepared, outcome } = clearAll([original, duplicate]);
		expect(outcome.items).toBe(0);
		expect(outcome.skipped).toBeGreaterThan(0);
		expect(prepared.map(itemsOf)).toEqual([original, duplicate].map(itemsOf));
		expect(warmOf(prepared).mismatch).toBeDefined();
	});

	test("an item whose key two replies share never counts as rewritten", async () => {
		const original = await closedVisible();
		// The other reply shares only the second item (id, phase and text).
		const other = structuredClone(original);
		renameCalls(other, "other");
		rekey(other, "_other", true);
		const snapshot = snapshotLiftedNativeItems([original, other]);
		const prepared = structuredClone(original);
		const previous = structuredClone(original);
		prepared.content.find((block: any) => block.type === "text").text = VISIBLE;
		const rewritten = new Set<string>();
		rewriteNativeAssistantTexts(prepared, previous, undefined, {
			unsignedEdits: true,
			rewritten,
		});
		expect(rewritten.size).toBe(1);
		const otherPrepared = structuredClone(other);
		const outcome = stripEmptiedLiftedSpans(
			[prepared, otherPrepared],
			snapshot,
			rewritten,
		);
		// The other reply was not rewritten and keeps every stored item; the
		// rewritten one keeps its first item too, so its request stops.
		expect(outcome.items).toBe(0);
		expect(otherPrepared).toEqual(other);
		expect(storedTexts(prepared)).toEqual([`<thinking>${A}`, VISIBLE]);
		expect(warmOf([prepared, other]).mismatch).toBeDefined();
	});

	const clearedApart = async (change: (message: any) => void) => {
		const original = await closedVisible();
		const other = structuredClone(original);
		renameCalls(other, "other");
		change(other);
		const single = clearAll([original]).outcome;
		expect(single.items).toBeGreaterThan(0);
		const { prepared, outcome } = clearAll([original, other]);
		expect(outcome).toEqual({
			items: 2 * single.items,
			spans: 2 * single.spans,
			skipped: 0,
		});
		expect(warmOf(prepared).mismatch).toBeUndefined();
	};
	test("replies whose items differ only in id are cleared apart", () =>
		clearedApart((other) => rekey(other, "_other")));
	test("replies whose items differ only in phase are cleared apart", () =>
		clearedApart((other) => rephase(other, "commentary")));

	test("a rewrite records the stored item it replaces, signed or rewritten by the host's hook", () => {
		const keysOf = (signed: boolean) => {
			const message: any = {
				role: "assistant",
				api: modelA.api,
				provider: modelA.provider,
				model: modelA.id,
				content: [
					{
						type: "text",
						text: "Original answer.",
						...(signed
							? {
									textSignature: JSON.stringify({
										v: 1,
										id: "msg_hook",
										phase: "final_answer",
									}),
								}
							: {}),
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
							id: "msg_hook",
							phase: "final_answer",
							status: "completed",
							content: [{ type: "output_text", text: "Original answer." }],
						},
					],
				},
			};
			const previous = structuredClone(message);
			message.content[0].text = "Compressed answer.";
			const rewritten = new Set<string>();
			rewriteNativeAssistantTexts(message, previous, undefined, {
				unsignedEdits: true,
				rewritten,
			});
			expect(storedTexts(message)).toEqual(["Compressed answer."]);
			return [...rewritten];
		};
		const signed = keysOf(true);
		expect(signed).toHaveLength(1);
		expect(keysOf(false)).toEqual(signed);
	});

	test("a clear and a rewrite in one pass take each span out once", async () => {
		const message = await closedVisible();
		const rewritten = new Set<string>();
		const { prepared, outcome } = pass(
			message,
			(assistant) => {
				const previous = structuredClone(assistant);
				assistant.content.find((block: any) => block.type === "text").text =
					VISIBLE;
				clear(assistant);
				rewriteNativeAssistantTexts(assistant, previous, undefined, {
					unsignedEdits: true,
					rewritten,
				});
			},
			rewritten,
		);
		expect(outcome).toEqual({ items: 1, spans: 1, skipped: 0 });
		expect(storedTexts(prepared)).toEqual([VISIBLE]);
	});

	test("only a span that reaches a second item is recorded as crossing", async () => {
		const records = async (name: string) => [
			...(snapshotLiftedNativeItems([
				await build(summaryHost, shapeNamed(name), "disk"),
			])?.values() ?? []),
		];
		// A span open into the reasoning item only, and a fenced span, which
		// ends at the border: one piece each.
		for (const name of ["one-item-full", "fence"]) {
			const found = await records(name);
			expect(found.length).toBeGreaterThan(0);
			for (const record of found) expect(record?.crossings).toBeUndefined();
		}
		expect(
			(await records("unrelated-full")).some(
				(record) => (record?.crossings?.length ?? 0) > 0,
			),
		).toBe(true);
	});
});
