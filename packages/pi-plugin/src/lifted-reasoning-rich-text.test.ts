import { afterAll, expect, test } from "bun:test";
import { mkdirSync } from "node:fs";
import { createRequire } from "node:module";
import { join } from "node:path";
import {
	getTagsBySession,
	queuePendingOp,
} from "@magic-context/core/features/magic-context/storage";
import { createTestTempDir } from "@magic-context/core/shared/test-temp-dir";
import {
	callItem,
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

// One Oh My Pi Responses request that holds both a reply whose inline
// reasoning span runs over two stored message items (its visible text is
// dropped, so the pass takes the span out of the stored items it rewrote) and
// user messages with a rich-text copy (one whose copy the pass removes, one
// whose copy it keeps and puts the tag in front of). The two steps read
// different messages: the lifted-span strip reads the assistant reply's
// stored items and the transcript's record of the items it rewrote; the
// rich-text step reads the user messages as the host handed them over. So the
// request must be byte for byte the one the same session sends without rich
// text, apart from the rich copies themselves.
const { dir: root, cleanup } = createTestTempDir("mc-lifted-rich-text-");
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
const V = "I will compare the sizes of the fixtures I read.";
const mention = {
	type: "mention",
	url: "issue://7",
	category: "vcs",
	label: "#7",
};
const image = { type: "image", n: 1, ref: 1, dims: { w: 1, h: 1 } };

function history(assistant: any, rich: boolean): any[] {
	const call = assistant.content.find(
		(block: any) => block.type === "toolCall",
	);
	return [
		{
			role: "user",
			content: [{ type: "text", text: "question issue://7" }],
			...(rich ? { richText: ["question ", mention] } : {}),
			timestamp: 1,
		},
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
		{
			role: "user",
			content: [{ type: "text", text: "next  please" }],
			...(rich ? { richText: ["next ", image, " please"] } : {}),
			timestamp: 5,
		},
	];
}

async function session(sessionId: string, raw: any[]) {
	const db = createTestDb();
	const fake = createFakePi();
	let aborted = false;
	registerPiContextHandler(fake.pi as never, { db, protectedTags: 0 });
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
		const verdict = await (fake.handlers.get("before_provider_request") as any)(
			{ payload: { input } },
			ctx,
		);
		return { verdict, messages: result.messages as any[], input };
	};
	const dropReply = () => {
		const tag = getTagsBySession(db, sessionId).find(
			(entry) => entry.type === "message" && entry.messageId.startsWith("e1"),
		);
		expect(tag).toBeDefined();
		queuePendingOp(db, sessionId, tag!.tagNumber, "drop");
		signalPiPendingMaterialization(sessionId, "user_flush");
	};
	const close = async () => {
		clearContextHandlerSession(sessionId);
		await drainPiTagSnapshotSession(sessionId);
		db.close();
	};
	return { pass, dropReply, close, aborted: () => aborted };
}

const withoutRichText = (messages: any[]) =>
	messages.map(({ richText: _richText, ...rest }) => rest);

test("a span read over two stored items and rich user rows in one request stay independent", async () => {
	globals[harnessKey] = { kind: "omp", via: "test-override" };
	const assistant = await hostReply(
		host,
		[
			messageItem("msg_probe_0", `<thinking>${A}`),
			reasoningItem("rs_probe_0", [S]),
			messageItem("msg_probe_1", `${B}</thinking>${V}`),
			callItem(0),
		],
		"full",
	);
	const reading = matchLiftedSpanAcrossItems(
		assistant.content,
		assistant.providerPayload.items,
	);
	expect(reading?.crossings.length).toBeGreaterThan(0);
	const rich = await session("lifted-rich-text", history(assistant, true));
	const control = await session(
		"lifted-rich-text-control",
		history(assistant, false),
	);
	try {
		for (const step of ["first", "drop"] as const) {
			if (step === "drop") {
				rich.dropReply();
				control.dropReply();
			}
			const withRich = await rich.pass();
			const without = await control.pass();
			expect(withRich.verdict).toBeUndefined();
			expect(without.verdict).toBeUndefined();
			// The rich copies: the plain one is removed, the one with an image
			// is kept with the tag in front.
			const [question, next] = [1, 5].map((time) =>
				withRich.messages.find((message) => message.timestamp === time),
			);
			expect("richText" in question).toBe(false);
			expect(next.richText).toEqual([
				expect.stringMatching(/^§\d+§ $/u),
				"next ",
				image,
				" please",
			]);
			// Everything else, the reply's stored items and the encoded request
			// included, is what the session sends without rich text.
			expect(JSON.stringify(withoutRichText(withRich.messages))).toBe(
				JSON.stringify(without.messages),
			);
			expect(JSON.stringify(withRich.input)).toBe(
				JSON.stringify(without.input),
			);
			if (step === "drop") {
				const assistants = withRich.input
					.filter(
						(item: any) => item.type === "message" && item.role === "assistant",
					)
					.map((item: any) =>
						item.content.map((part: any) => part.text).join(""),
					);
				expect(assistants[0]).toMatch(/^\[dropped §\d+§\]$/u);
				expect(assistants.join("\n")).not.toContain(A);
				expect(assistants.join("\n")).not.toContain(B);
			}
		}
		expect(rich.aborted()).toBe(false);
		expect(control.aborted()).toBe(false);
	} finally {
		await rich.close();
		await control.close();
	}
});
