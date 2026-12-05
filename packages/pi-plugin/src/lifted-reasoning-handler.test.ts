import { afterAll, expect, test } from "bun:test";
import { mkdirSync } from "node:fs";
import { createRequire } from "node:module";
import { join } from "node:path";
import { updateSessionMeta } from "@magic-context/core/features/magic-context/storage";
import { createTestTempDir } from "@magic-context/core/shared/test-temp-dir";
import { ID, R, V } from "./__tests__/lifted-reasoning-rows";
import {
	exerciseOmpLoggerFiles,
	pinOmpLoggerFiles,
	reportOmpLogDescriptors,
} from "./__tests__/omp-log-files";
import { responsesModel as model } from "./__tests__/responses-signed-history";
import {
	clearContextHandlerSession,
	registerPiContextHandler,
} from "./context-handler";
import { drainPiTagSnapshotSession } from "./tag-snapshot-pi";
import { createFakePi, createTestDb, fakeContext } from "./test-utils.test";

// The whole context pass on a message whose reasoning Oh My Pi lifted out of
// the reply text, with the cleared-reasoning watermark already recorded, so
// every pass replays the clear (replayClearedReasoningPi). The pass returns
// the stored item without the cleared span, the dispatch check built from that
// output accepts the warm request, and a later pass that gets a fresh copy
// from the host returns the same bytes. The first clear, on a pass allowed
// to rewrite the cached prompt (clearOldReasoningPi), is exercised on real
// hosts, not here.
const { dir: root, cleanup } = createTestTempDir("mc-lifted-handler-");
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
	if (previousHarness === undefined) delete globals[harnessKey];
	else globals[harnessKey] = previousHarness;
	cleanup();
});

const STORED = `<thinking>${R}</thinking>${V}`;

function liftedTurn() {
	return {
		role: "assistant",
		api: model.api,
		provider: model.provider,
		model: model.id,
		stopReason: "toolUse",
		timestamp: 2,
		content: [
			{
				type: "thinking",
				thinking: "Provider summary",
				thinkingSignature: '{"type":"reasoning","id":"rs_1067_inline"}',
				summary: true,
			},
			{ type: "thinking", thinking: R, duration: 0 },
			{
				type: "text",
				text: V,
				textSignature: JSON.stringify({ v: 1, id: ID }),
			},
			{ type: "toolCall", id: "call_1|fc_1", name: "read", arguments: {} },
		],
		providerPayload: {
			type: "openaiResponsesHistory",
			provider: model.provider,
			dt: true,
			items: [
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
					content: [{ type: "output_text", text: STORED, annotations: [] }],
				},
				{
					type: "function_call",
					id: "fc_1",
					call_id: "call_1",
					name: "read",
					arguments: "{}",
					status: "completed",
				},
			],
		},
	};
}

function laterTurn() {
	return {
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
			items: [
				{
					type: "message",
					role: "assistant",
					id: "msg_later",
					status: "completed",
					content: [{ type: "output_text", text: "Done", annotations: [] }],
				},
			],
		},
	};
}

const raw = [
	{ role: "user", content: "question", timestamp: 1 },
	liftedTurn(),
	{
		role: "toolResult",
		toolCallId: "call_1|fc_1",
		toolName: "read",
		content: [{ type: "text", text: "ok" }],
		isError: false,
		timestamp: 3,
	},
	laterTurn(),
	{ role: "user", content: "next", timestamp: 5 },
];

test("replaying a recorded reasoning clear takes the lifted span out of the stored item, and the check accepts the warm request", async () => {
	globals[harnessKey] = { kind: "omp", via: "test-override" };
	const sessionId = "lifted-reasoning-handler";
	const db = createTestDb();
	const fake = createFakePi();
	let aborted = false;
	const pass = async () => {
		// The host hands every pass a fresh copy (Oh My Pi structuredClones the
		// messages for each context event).
		const messages = structuredClone(raw);
		const ctx = {
			...fakeContext(
				sessionId,
				root,
				raw.map((_, index) => `entry_${index}`),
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
		const input = buildResponsesInput({
			model,
			context: { systemPrompt: ["system"], messages: result.messages },
			strictResponsesPairing: false,
			supportsImageDetailOriginal: false,
			nativeHistory: { replay: true, filterReasoning: false },
		});
		// The plugin's before_provider_request handler compares the request with
		// what the pass prepared: undefined lets the request go; a refusal
		// returns a replacement payload.
		const verdict = await (fake.handlers.get("before_provider_request") as any)(
			{ payload: { input } },
			ctx,
		);
		const assistant = result.messages.find(
			(message: any) => message.timestamp === 2,
		);
		return {
			verdict,
			output: JSON.stringify(result.messages),
			stored: assistant.providerPayload.items[1].content[0].text as string,
			thinking: assistant.content
				.filter((block: any) => block.type === "thinking")
				.map((block: any) => block.thinking),
			wire: input
				.filter(
					(item: any) => item.type === "message" && item.role === "assistant",
				)
				.map((item: any) =>
					item.content.map((part: any) => part.text).join(""),
				),
		};
	};
	try {
		registerPiContextHandler(fake.pi as never, { db, protectedTags: 20 });
		const first = await pass();
		expect(first.verdict).toBeUndefined();
		expect(aborted).toBe(false);
		expect(first.stored).toBe(STORED);
		expect(first.wire).toContain(STORED);
		// Record the cleared-reasoning watermark directly, past every tag, as a
		// clear with keep_reasoning_tokens 0 would; each later pass replays it.
		updateSessionMeta(db, sessionId, { clearedReasoningThroughTag: 1_000 });
		const second = await pass();
		expect(second.thinking).toEqual(["", ""]);
		expect(second.stored).toBe(V);
		expect(second.wire).toContain(V);
		expect(second.wire).not.toContain(STORED);
		expect(second.verdict).toBeUndefined();
		expect(aborted).toBe(false);
		const third = await pass();
		expect(third.output).toBe(second.output);
		expect(third.verdict).toBeUndefined();
		expect(aborted).toBe(false);
		// The host's own messages are never changed.
		expect(raw[1]).toEqual(liftedTurn());
	} finally {
		clearContextHandlerSession(sessionId);
		await drainPiTagSnapshotSession(sessionId);
		db.close();
	}
});
