import { describe, expect, test } from "bun:test";
import { existsSync, readFileSync } from "node:fs";
import { createRequire } from "node:module";
import { dirname, join } from "node:path";
import { PI_HOST_ONLY_MESSAGE_FIELDS } from "../../pi-plugin/src/rich-text-first-pass-pi";
import { resolvePiPackageJson } from "../src/pi-runner/spawn";

// The first pass of a process compares the saved request with the request it
// is about to send, leaving out fields Oh My Pi keeps on a message object but
// never puts in a request (rich-text-first-pass-pi.ts). These checks run the
// installed host's OWN conversion and provider serializers, not a copy of
// them: for every field the plugin leaves out, a message with the field, with
// another value of it, and without it gives the same request bytes. A field
// added to that list without passing here is not proven.

const manifest = resolvePiPackageJson("omp");
const hostDir = dirname(manifest);
const hostVersion = JSON.parse(readFileSync(manifest, "utf8"))
	.version as string;
const richHost = existsSync(join(hostDir, "src/atoms/format.ts"));
const requireHost = createRequire(manifest);
const aiDir = dirname(requireHost.resolve("@oh-my-pi/pi-ai/package.json"));

const messagesModule = await import(join(hostDir, "src/session/messages.ts"));
const convertToLlm = messagesModule.convertToLlm as (
	messages: unknown[],
	model?: unknown,
) => unknown[];
const wrapSteering = (messagesModule.wrapSteeringForModel ??
	((m: unknown[]) => m)) as (m: unknown[]) => unknown[];
const { convertAnthropicMessages } = await import(
	join(aiDir, "src/providers/anthropic.ts")
);
const { convertMessages: convertGoogleMessages } = await import(
	join(aiDir, "src/providers/google-shared.ts")
);
const { buildResponsesInput } = await import(
	join(aiDir, "src/providers/openai-shared.ts")
);
const { convertCodexResponsesMessages } = await import(
	join(aiDir, "src/providers/openai-codex-responses.ts")
);

const anthropic = {
	api: "anthropic-messages",
	provider: "anthropic",
	id: "claude-opus-5-5",
	name: "Claude Opus 5.5",
	reasoning: true,
	input: ["text", "image"],
	contextWindow: 200_000,
	maxTokens: 32_000,
	compat: {},
};
const google = {
	api: "google-generative-ai",
	provider: "google",
	id: "gemini-3-pro",
	name: "Gemini 3 Pro",
	reasoning: true,
	input: ["text", "image"],
	contextWindow: 200_000,
	maxTokens: 32_000,
	compat: {},
};
const responses = {
	api: "openai-responses",
	provider: "openai",
	id: "gpt-5",
	identity: { class: "gpt", model: "gpt-5" },
	input: ["text", "image"],
	compat: { supportsDeveloperRole: true, supportsImageDetailOriginal: false },
	supportsComputerUse: false,
};
const codex = {
	...responses,
	api: "openai-codex-responses",
	provider: "openai-codex",
};

/** A session as the host holds it: two turns, one with a tool call. */
function session(): Record<string, unknown>[] {
	const reply = (model: { api: string; provider: string; id: string }) => ({
		role: "assistant",
		api: model.api,
		provider: model.provider,
		model: model.id,
		stopReason: "toolUse",
		timestamp: 2,
		content: [
			{ type: "thinking", thinking: "plan", thinkingSignature: "sig-1" },
			{ type: "text", text: "reading" },
			{
				type: "toolCall",
				id: "call_1",
				name: "read",
				arguments: { path: "a" },
			},
		],
	});
	return [
		{ role: "user", timestamp: 1, content: [{ type: "text", text: "first" }] },
		reply(anthropic),
		{
			role: "toolResult",
			timestamp: 3,
			toolCallId: "call_1",
			toolName: "read",
			isError: false,
			content: [{ type: "text", text: "file a" }],
		},
		{
			role: "assistant",
			api: anthropic.api,
			provider: anthropic.provider,
			model: anthropic.id,
			stopReason: "stop",
			timestamp: 4,
			content: [
				{ type: "thinking", thinking: "done", thinkingSignature: "sig-2" },
				{ type: "text", text: "answer" },
			],
		},
		{ role: "user", timestamp: 5, content: [{ type: "text", text: "second" }] },
	];
}

/** Every request body the host could build from `messages`, by provider. */
function requests(messages: unknown[]): Record<string, string> {
	const out: Record<string, string> = {};
	const forModel = (model: Record<string, unknown>) =>
		convertToLlm(wrapSteering(structuredClone(messages)), model);
	out.anthropic = JSON.stringify(
		convertAnthropicMessages(forModel(anthropic), anthropic, false),
	);
	out.google = JSON.stringify(
		convertGoogleMessages(google, {
			systemPrompt: ["SYSTEM"],
			messages: forModel(google),
		}),
	);
	out.responses = JSON.stringify(
		buildResponsesInput({
			model: responses,
			context: { systemPrompt: ["SYSTEM"], messages: forModel(responses) },
			strictResponsesPairing: false,
			supportsImageDetailOriginal: false,
			nativeHistory: { replay: true, filterReasoning: false },
		}),
	);
	out.codex = JSON.stringify(
		convertCodexResponsesMessages(codex, {
			systemPrompt: ["SYSTEM"],
			messages: forModel(codex),
		}),
	);
	return out;
}

// Values the host writes for these fields on a reply; any value must do.
const SAMPLES: Record<string, unknown[]> = {
	usage: [
		{ input: 100, output: 8, cacheRead: 0, cacheWrite: 0, totalTokens: 108 },
		{ input: 1, output: 2, cacheRead: 3, cacheWrite: 4, totalTokens: 10 },
	],
	duration: [62.021591999999146, 1],
	ttft: [57.010025999999925, 2],
	completedAt: [1_796_575_918_481, 1],
	contextSnapshot: [
		{
			promptTokens: 100,
			nonMessageTokens: 22_517,
			toolSchemaTokens: 15_376,
			compactionEpoch: 0,
		},
		{ promptTokens: 1 },
	],
};

describe(`Oh My Pi ${hostVersion}: fields the first-pass comparison leaves out`, () => {
	const base = requests(session());

	test("the list is the one this lane proves", () => {
		expect([...PI_HOST_ONLY_MESSAGE_FIELDS].sort() as string[]).toEqual(
			Object.keys(SAMPLES).sort(),
		);
	});

	for (const field of PI_HOST_ONLY_MESSAGE_FIELDS)
		test(`${field} on any message, with any value, leaves every request unchanged`, () => {
			for (const value of SAMPLES[field] ?? []) {
				const messages = session().map((message) => ({
					...message,
					[field]: value,
				}));
				expect(requests(messages)).toEqual(base);
			}
		});

	test("an error id of 0 on a successful reply leaves every request unchanged", () => {
		const messages = session().map((message) =>
			message.role === "assistant" ? { ...message, errorId: 0 } : message,
		);
		expect(requests(messages)).toEqual(base);
	});

	test("a control: one changed byte of what a request carries changes every request", () => {
		const messages = session();
		(messages[4]?.content as { text: string }[])[0].text = "secOnd";
		const changed = requests(messages);
		for (const provider of Object.keys(base))
			expect(changed[provider]).not.toBe(base[provider]);
		// The replies are in every request too, so a field on them could have
		// counted.
		const replies = session();
		(replies[3]?.content as { text?: string }[])[1].text = "Answer";
		const reply = requests(replies);
		for (const provider of Object.keys(base))
			expect(reply[provider]).not.toBe(base[provider]);
	});

	// A steered message is wrapped in the host's interjection notice, so the
	// flag is part of what the request carries for that row; the record of
	// sent bytes counts it (rich-text-sent-bytes-pi.ts).
	test.if(richHost)(
		"the steering flag changes the bytes sent for a row",
		() => {
			const messages = session();
			const steered = session();
			(steered[4] as Record<string, unknown>).steering = true;
			const plain = requests(messages);
			const wrapped = requests(steered);
			for (const provider of Object.keys(plain))
				expect(wrapped[provider]).not.toBe(plain[provider]);
		},
	);
});
