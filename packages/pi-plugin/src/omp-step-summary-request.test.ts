import { afterEach, expect, test } from "bun:test";
import { readFileSync } from "node:fs";
import {
	clearPiContextReceipt,
	piBlockedDispatches,
	registerPiGuardedContext,
} from "./__tests__/dispatch-probe";
import { isOmpStepSummaryRequest } from "./omp-request-kind";
import { __setPiHarnessKindForTesting } from "./pi-harness-kind";
import { fakeContext, userMessage } from "./test-utils.test";

const system = readFileSync(
	new URL("./fixtures/omp-step-summary-prompt.txt", import.meta.url),
	"utf8",
).trim();
const digest = "## assistant\n\n→ read(seed.txt) ⇒ ok\n  Seed result";
const input = [
	{ role: "user", content: [{ type: "input_text", text: digest }] },
];
const summaryChat = {
	model: "synthetic-caption-model",
	max_completion_tokens: 512,
	messages: [
		{ role: "developer", content: system },
		{ role: "user", content: [{ type: "text", text: digest }] },
	],
	reasoning_effort: "none",
	stream: true,
	stream_options: { include_usage: true },
	temperature: 0,
};
const summaryAnthropic = {
	model: "synthetic-caption-model",
	max_tokens: 512,
	system: [{ type: "text", text: system }],
	messages: [{ role: "user", content: [{ type: "text", text: digest }] }],
	metadata: { user_id: "synthetic" },
	output_config: { effort: "low" },
	stream: true,
};
const googleContents = [{ role: "user", parts: [{ text: digest }] }];
const googleSystem = { parts: [{ text: system }] };

// Reconstructed from each release's published pi-ai provider builders. The
// stock prompt and the single-turn framing are shared; model names and the
// sample transcript are synthetic.
for (const version of ["19.4.11", "19.5.0", "19.5.1", "19.6.0"]) {
	const lanes = {
		"Anthropic Messages": summaryAnthropic,
		"Anthropic Messages OAuth": {
			...summaryAnthropic,
			system: [
				{
					type: "text",
					text: "x-anthropic-billing-header: cc_version=1.2.3.abc; cc_entrypoint=cli; cch=00000;",
				},
				{
					type: "text",
					text: "You are Claude Code, Anthropic's official CLI for Claude.",
				},
				...summaryAnthropic.system,
			],
		},
		"Chat Completions": summaryChat,
		"Ollama Chat": {
			messages: [
				{ role: "system", content: system },
				{ role: "user", content: digest },
			],
		},
		"OpenAI Responses": { input, instructions: system, max_output_tokens: 512 },
		"OpenAI Responses developer": {
			input: [
				{ role: "developer", content: system },
				...input,
				{
					role: "developer",
					content: [{ type: "input_text", text: "# Juice: 2 !important" }],
				},
			],
		},
		"OpenAI Codex Responses": {
			input: [
				{
					id: "msg_synthetic",
					type: "message",
					role: "developer",
					content: [{ type: "input_text", text: system }],
					internal_chat_message_metadata_passthrough: {
						content_item_kinds: ["model.base_instructions"],
					},
				},
				...input,
			],
			store: false,
		},
		"Gemini GenerateContent": {
			contents: googleContents,
			config: { systemInstruction: googleSystem, maxOutputTokens: 512 },
		},
		"Factory Gemini GenerateContent": {
			contents: googleContents,
			systemInstruction: googleSystem,
			generationConfig: { temperature: 0 },
		},
		"Gemini Interactions": {
			system_instruction: system,
			input: [
				{ type: "user_input", content: [{ type: "text", text: digest }] },
			],
		},
	};
	for (const [lane, payload] of Object.entries(lanes)) {
		test(`OMP ${version} recognizes the step-summary ${lane} envelope`, () => {
			expect(isOmpStepSummaryRequest(payload)).toBe(true);
		});
	}
}

const sessionId = "omp-step-summary";
const managedPrompt = userMessage("Managed synthetic user request", 1);

afterEach(() => {
	clearPiContextReceipt(sessionId);
	__setPiHarnessKindForTesting(undefined);
});

function fence() {
	__setPiHarnessKindForTesting("omp");
	const handlers = new Map<string, (event: unknown, ctx: unknown) => unknown>();
	const refusals: string[] = [];
	const ctx = fakeContext(sessionId);
	registerPiGuardedContext(
		{
			on: (name: string, handler: (event: unknown, ctx: unknown) => unknown) =>
				handlers.set(name, handler),
			appendEntry: (_type: string, data: { message: string }) =>
				refusals.push(data.message),
		} as never,
		async () => ({ messages: [managedPrompt] }),
	);
	function emit(name: string, event: unknown = {}) {
		const handler = handlers.get(name);
		if (!handler) throw new Error(`Missing ${name} hook`);
		return handler(event, ctx);
	}
	return {
		refusals,
		get stops() {
			return piBlockedDispatches(ctx);
		},
		async prepare() {
			emit("agent_start");
			await emit("context", { messages: [managedPrompt] });
		},
		dispatch: (payload: unknown) =>
			emit("before_provider_request", { payload }),
	};
}

test("OMP admits a step caption without changing the prepared main pass", async () => {
	const h = fence();
	await h.prepare();
	const caption = structuredClone(summaryAnthropic);
	expect(h.dispatch(caption)).toBeUndefined();
	expect(caption).toEqual(summaryAnthropic);
	// The next tiny candidate and the unchanged main request should both pass.
	h.dispatch(summaryChat);
	h.dispatch({ messages: [managedPrompt] });
	expect(h.stops).toBe(0);
	expect(h.refusals).toEqual([]);
});

test("OMP still refuses main dispatch with changed instructions and no receipt", async () => {
	const h = fence();
	await h.prepare();
	h.dispatch({
		...summaryChat,
		messages: [
			{ role: "developer", content: "Changed main system instructions" },
			...summaryChat.messages.slice(1),
		],
	});
	expect(h.stops).toBe(1);
	expect(h.refusals).toHaveLength(1);
	expect(h.refusals[0]).toContain("missing current receipt signature");
	// An existing main refusal must not block a real caption on the same session.
	h.dispatch(summaryChat);
	expect(h.stops).toBe(1);
});

test("OMP step-caption exemption requires stock instructions, one text turn and no tools", () => {
	const user = summaryAnthropic.messages[0];
	for (const payload of [
		{
			...summaryAnthropic,
			system: [{ type: "text", text: `${system}\nExtra instructions` }],
		},
		{
			...summaryAnthropic,
			system: [
				{ type: "text", text: "Other prompt" },
				...summaryAnthropic.system,
			],
		},
		{ ...summaryAnthropic, tools: [{ name: "synthetic_tool" }] },
		{
			...summaryAnthropic,
			messages: [user, { role: "assistant", content: "Conversation history" }],
		},
		{
			...summaryAnthropic,
			messages: [{ ...user, content: [...user.content, { type: "image" }] }],
		},
		{
			...summaryAnthropic,
			messages: [
				{ ...user, content: [{ type: "text", text: "Ordinary user prompt" }] },
			],
		},
		{
			...summaryChat,
			messages: [
				{ role: "user", content: system },
				...summaryChat.messages.slice(1),
			],
		},
		{ ...summaryChat, input },
		{ instructions: system, input, previous_response_id: "resp_synthetic" },
		{
			instructions: system,
			input: [...input, { role: "developer", content: "Extra instructions" }],
		},
		{
			contents: googleContents,
			config: {
				systemInstruction: googleSystem,
				tools: [{ functionDeclarations: [] }],
			},
		},
		{
			conversationState: { rootPromptMessagesJson: ["opaque-blob-id"] },
			action: { text: digest },
		},
	]) {
		expect(isOmpStepSummaryRequest(payload)).toBe(false);
	}
});
