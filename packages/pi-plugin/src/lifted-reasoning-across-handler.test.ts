import { afterAll, expect, test } from "bun:test";
import { mkdirSync } from "node:fs";
import { createRequire } from "node:module";
import { join } from "node:path";
import {
	getTagsBySession,
	queuePendingOp,
	updateCavemanDepth,
	updateSessionMeta,
} from "@magic-context/core/features/magic-context/storage";
import { createTestTempDir } from "@magic-context/core/shared/test-temp-dir";
import {
	callItem,
	diskForm,
	hostReply,
	loadOmpHost,
	MODEL_A,
	messageItem,
	reasoningItem,
} from "./__tests__/omp-host-reply";
import {
	exerciseOmpLoggerFiles,
	pinOmpLoggerFiles,
	reportOmpLogDescriptors,
} from "./__tests__/omp-log-files";
import {
	clearContextHandlerSession,
	registerPiContextHandler,
	signalPiPendingMaterialization,
} from "./context-handler";
import { matchLiftedSpanAcrossItems } from "./lifted-reasoning-pi";
import { drainPiTagSnapshotSession } from "./tag-snapshot-pi";
import { createFakePi, createTestDb, fakeContext } from "./test-utils.test";

// The whole context pass on a reply whose inline reasoning span runs over
// stored message items, with its visible text rewritten by a
// drop or by old-text compression. The rewrite replaces the whole text of
// the item that holds the visible block; the pass then takes every other
// piece of the span out of the stored copy, so the request carries neither
// the replaced text nor any of the span, the check accepts it, and every
// later pass (a fresh host copy each time) returns the same bytes.
const { dir: root, cleanup } = createTestTempDir("mc-lifted-across-handler-");
const environment = {
	HOME: join(root, "home"),
	XDG_CONFIG_HOME: join(root, "config"),
	XDG_DATA_HOME: join(root, "data"),
	XDG_CACHE_HOME: join(root, "cache"),
	XDG_STATE_HOME: join(root, "state"),
	PI_CODING_AGENT_DIR: join(root, "agent"),
	MAGIC_CONTEXT_STORAGE_DIR: join(root, "storage"),
};
const previous = Object.fromEntries(
	Object.keys(environment).map((key) => [key, process.env[key]]),
);
for (const [key, value] of Object.entries(environment)) {
	mkdirSync(value, { recursive: true });
	process.env[key] = value;
}
const harnessKey = Symbol.for("magic-context.pi.harness-detection");
const globals = globalThis as unknown as Record<symbol, unknown>;
const previousHarness = globals[harnessKey];
const alias = "omp-pi-ai-18190";
await pinOmpLoggerFiles(root, [alias]);
const require = createRequire(import.meta.url);
const host = await loadOmpHost(
	alias,
	require.resolve(`${alias}/package.json`).slice(0, -12),
);
await exerciseOmpLoggerFiles([alias]);
reportOmpLogDescriptors();
afterAll(() => {
	for (const [key, value] of Object.entries(previous)) {
		if (value === undefined) delete process.env[key];
		else process.env[key] = value;
	}
	if (previousHarness === undefined) delete globals[harnessKey];
	else globals[harnessKey] = previousHarness;
	cleanup();
});

const model = MODEL_A;
const A = "Plan: list the fixture files, then pick the largest one.";
const S = "Summary: listing fixtures first.";
const B = "Next: read four fixtures to compare their sizes.";
const C = "Third item: still inside the open span.";
const D = "Then compare sizes.";
// Long and full of filler words, so old-text compression changes it.
const V =
	"Basically, I will really just simply go ahead and compare all of the sizes of the fixtures that I have actually read.";

const SHAPES = [
	{
		name: "last item",
		texts: [`<thinking>${A}`, null, `${B}</thinking>${V}`],
	},
	{ name: "first item", texts: [`${V}<thinking>${A}`, null, B] },
	{
		name: "middle item",
		texts: [`<thinking>${A}`, null, `${B}</thinking>${V}<thinking>${D}`, C],
	},
] as const;

async function reply(texts: readonly (string | null)[]) {
	let messages = 0;
	const output = texts.map((text) =>
		text === null
			? reasoningItem("rs_probe_0", [S])
			: messageItem(`msg_probe_${messages++}`, text),
	);
	output.push(callItem(0));
	return hostReply(host, output, "full");
}

function history(assistant: any): any[] {
	const call = assistant.content.find(
		(block: any) => block.type === "toolCall",
	);
	return [
		{ role: "user", content: "question", timestamp: 1 },
		{ ...assistant, timestamp: 2 },
		{
			role: "toolResult",
			toolCallId: call.id,
			toolName: "read",
			content: [{ type: "text", text: "ok" }],
			isError: false,
			timestamp: 3,
		},
		{
			role: "assistant",
			api: model.api,
			provider: model.provider,
			model: model.id,
			stopReason: "stop",
			timestamp: 4,
			content: [
				{
					type: "text",
					text: "Done",
					textSignature: JSON.stringify({ v: 1, id: "msg_later" }),
				},
			],
			providerPayload: {
				type: "openaiResponsesHistory",
				provider: model.provider,
				dt: true,
				items: [messageItem("msg_later", "Done")],
			},
		},
		{ role: "user", content: "next", timestamp: 5 },
	];
}

for (const form of ["live", "disk"] as const)
	for (const shape of SHAPES)
		for (const edit of ["drop", "compression"] as const)
			test(`${form}, visible text in the ${shape.name}, ${edit}: the span leaves with it, on every pass`, async () => {
				globals[harnessKey] = { kind: "omp", via: "test-override" };
				const live = await reply(shape.texts);
				const assistant = form === "live" ? live : diskForm(live);
				const reading = matchLiftedSpanAcrossItems(
					assistant.content,
					assistant.providerPayload.items,
				);
				expect(reading?.crossings.length).toBeGreaterThan(0);
				const pieces = reading!.matches.flatMap((match) =>
					[...match.spans.values()]
						.flat()
						.map(([start, end]) => match.itemText.slice(start, end)),
				);
				const stored = assistant.providerPayload.items
					.filter((item: any) => item.type === "message")
					.map((item: any) => item.content[0].text);
				const raw = history(assistant);
				const sessionId = `lifted-across-${form}-${shape.name}-${edit}`.replace(
					/ /g,
					"-",
				);
				const db = createTestDb();
				const fake = createFakePi();
				let aborted = false;
				const pass = async () => {
					const messages = structuredClone(raw);
					const ctx = {
						...fakeContext(
							sessionId,
							root,
							raw.map((_, index) => `e${index}`),
							messages as never,
						),
						model,
						abort: () => {
							aborted = true;
						},
					};
					const result = await (fake.handlers.get("context") as any)(
						{ messages },
						ctx,
					);
					expect(result?.messages).toBeDefined();
					const input = host.encode({
						model,
						context: { systemPrompt: ["system"], messages: result.messages },
						strictResponsesPairing: false,
						supportsImageDetailOriginal: false,
						nativeHistory: { replay: true, filterReasoning: false },
					});
					const verdict = await (
						fake.handlers.get("before_provider_request") as any
					)({ payload: { input } }, ctx);
					const turn = result.messages.find(
						(message: any) => message.timestamp === 2,
					);
					return {
						verdict,
						output: JSON.stringify(result.messages),
						items: JSON.stringify(turn.providerPayload.items),
						thinking: turn.content
							.filter((block: any) => block.type === "thinking")
							.map((block: any) => block.thinking),
						wire: input
							.filter(
								(item: any) =>
									item.type === "message" && item.role === "assistant",
							)
							.map((item: any) =>
								item.content.map((part: any) => part.text).join(""),
							) as string[],
					};
				};
				try {
					registerPiContextHandler(fake.pi as never, {
						db,
						protectedTags: 0,
						...(edit === "compression"
							? // Fresh compression never picks this text by itself (the
								// minimum is out of reach); the depth set below is replayed
								// on every pass, as after an earlier execute pass.
								{
									heuristics: {
										caveman: { enabled: true, minChars: 1_000_000 },
									},
								}
							: {}),
					});
					const first = await pass();
					expect(first.verdict).toBeUndefined();
					expect(first.wire).toEqual([...stored, "Done"]);
					const tag = getTagsBySession(db, sessionId).find(
						(entry) =>
							entry.type === "message" && entry.messageId.startsWith("e1"),
					);
					expect(tag).toBeDefined();
					if (edit === "drop") {
						queuePendingOp(db, sessionId, tag!.tagNumber, "drop");
						signalPiPendingMaterialization(sessionId, "user_flush");
					} else {
						updateCavemanDepth(db, sessionId, tag!.tagNumber, 1);
						db.prepare(
							"INSERT OR REPLACE INTO source_contents (session_id, tag_id, content, created_at, harness) VALUES (?, ?, ?, ?, 'pi')",
						).run(sessionId, tag!.tagNumber, V, Date.now());
					}
					const second = await pass();
					expect(second.verdict).toBeUndefined();
					expect(aborted).toBe(false);
					expect(second.wire).toHaveLength(2);
					const [rewritten] = second.wire;
					expect(rewritten).not.toBe(V);
					if (edit === "drop")
						expect(rewritten).toMatch(/^\[dropped §\d+§\]$/u);
					for (const piece of pieces)
						expect(second.wire.join("\n")).not.toContain(piece);
					expect(second.wire.join("\n")).not.toContain(V);
					// Two later passes from fresh host copies: the same bytes.
					const third = await pass();
					const fourth = await pass();
					expect(third.output).toBe(second.output);
					expect(fourth.output).toBe(third.output);
					expect(third.verdict).toBeUndefined();
					expect(fourth.verdict).toBeUndefined();
					// A later clear has nothing left to take out of the stored items.
					updateSessionMeta(db, sessionId, {
						clearedReasoningThroughTag: 1_000,
					});
					const cleared = await pass();
					expect(cleared.thinking.every((text: string) => text === "")).toBe(
						true,
					);
					expect(cleared.items).toBe(fourth.items);
					expect(cleared.verdict).toBeUndefined();
					expect(aborted).toBe(false);
					// The host's own messages are never changed.
					expect(raw[1].providerPayload).toEqual(assistant.providerPayload);
				} finally {
					clearContextHandlerSession(sessionId);
					await drainPiTagSnapshotSession(sessionId);
					db.close();
				}
			});
