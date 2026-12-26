import { afterEach, expect, spyOn, test } from "bun:test";
import * as logger from "@magic-context/core/shared/logger";
import {
	clearPiContextReceipt,
	PI_OMP_CAPTURE_REFUSAL,
	registerPiGuardedContext,
} from "./pi-context-refusal";
import { __setPiHarnessKindForTesting } from "./pi-harness-kind";
import { fakeContext, toolResultMessage, userMessage } from "./test-utils.test";

const sessionId = "dispatch-harm-hook";
const headText =
	"<session-history>This is a complete summary of the research so far.</session-history>";
const deltaText =
	"<session-history-since>There is no new history to include.</session-history-since>";
const removed =
	"Confidential tool results never belong in the provider request after they were dropped.".repeat(
		4,
	);
const head = userMessage(headText, 1);
const delta = userMessage(deltaText, 2);
const prompt = userMessage("prompt", 3);
const original = toolResultMessage("call1", removed, 4);
const placeholder = toolResultMessage("call1", "[dropped §5§]", 4);
const ordinary = [head, delta, prompt];

type Handler = (event: unknown, ctx: unknown) => unknown;
function harness(api = "anthropic-messages") {
	__setPiHarnessKindForTesting("omp");
	const handlers = new Map<string, Handler>();
	const entries: string[] = [];
	const notices: string[] = [];
	const controller = new AbortController();
	const ctx = {
		...fakeContext(sessionId),
		model: {
			api,
			id: "test-model",
			provider: "test-provider",
			contextWindow: 100_000,
		},
		signal: controller.signal,
		abort: () => controller.abort(),
		ui: { notify: (message: string) => notices.push(message) },
	};
	let prepared: unknown[] = [];
	registerPiGuardedContext(
		{
			on: (name: string, handler: Handler) => handlers.set(name, handler),
			appendEntry: (_name: string, data: { message: string }) =>
				entries.push(data.message),
		} as never,
		async (event) => {
			event.messages.splice(
				0,
				event.messages.length,
				...(structuredClone(prepared) as never[]),
			);
			return { messages: event.messages };
		},
	);
	function emit(name: string, event: unknown = {}) {
		const handler = handlers.get(name);
		if (!handler) throw new Error(`Missing ${name}`);
		return handler(event, ctx);
	}
	return {
		emit,
		entries,
		notices,
		controller,
		async pass(input: unknown[], returned: unknown[]) {
			prepared = returned;
			return await emit("context", { messages: structuredClone(input) });
		},
		send(payload: unknown) {
			const replacement = emit("before_provider_request", { payload });
			return JSON.stringify(replacement ?? payload);
		},
	};
}

afterEach(() => {
	clearPiContextReceipt(sessionId);
	__setPiHarnessKindForTesting(undefined);
});

test("the request hook sends and logs a harmless difference once without showing it", async () => {
	const log = spyOn(logger, "log");
	try {
		const h = harness();
		h.emit("agent_start");
		await h.pass([prompt], ordinary);
		const changed = { messages: [head, delta] };
		expect(h.send(changed)).toBe(JSON.stringify(changed));
		expect(h.send(changed)).toBe(JSON.stringify(changed));
		const records = log.mock.calls.filter(([line]) =>
			line.includes("OMP request sent with a difference"),
		);
		expect(records).toHaveLength(1);
		expect(records[0][0]).toContain("kind=prepared rows");
		expect(records[0][0]).toContain("chars=");
		expect(records[0][0]).not.toContain(headText);
		expect(h.entries).toEqual([]);
		expect(h.notices).toEqual([]);
	} finally {
		log.mockRestore();
	}
});

test("an older managed request stops when the newer pass dropped a tool output it still carries", async () => {
	const log = spyOn(logger, "log");
	try {
		const h = harness();
		h.emit("agent_start");
		await h.pass([original, prompt], [...ordinary, original]);
		const older = { messages: [...ordinary, original] };
		expect(h.send(older)).toBe(JSON.stringify(older));
		const next = userMessage("next user turn", 5);
		await h.pass([original, prompt, next], [...ordinary, placeholder, next]);
		expect(() => h.send(older)).toThrow(
			"Magic Context could not safely prepare this turn; send your message again.",
		);
		expect(h.entries).toHaveLength(1);
		expect(h.notices).toEqual(h.entries);
		const refusal = log.mock.calls.find(([line]) =>
			line.includes("harm=removed-text"),
		);
		expect(refusal?.[0]).toContain("size=200");
		expect(refusal?.[0]).not.toContain(removed);
	} finally {
		log.mockRestore();
	}
});

test("retry differences are judged against the first sent conversation, not the most recent retry", async () => {
	const log = spyOn(logger, "log");
	try {
		const h = harness();
		h.emit("agent_start");
		await h.pass([prompt], ordinary);
		const first = { messages: ordinary };
		const retry = { messages: ordinary, system: "a changed instruction" };
		expect(h.send(first)).toBe(JSON.stringify(first));
		expect(h.send(retry)).toBe(JSON.stringify(retry));
		expect(h.send(first)).toBe(JSON.stringify(first));
		expect(
			log.mock.calls.filter(([line]) => line.includes("kind=retry")),
		).toHaveLength(1);
		expect(h.entries).toEqual([]);
	} finally {
		log.mockRestore();
	}
});

test("a follow-up uses what was actually sent after a difference", async () => {
	const h = harness("openai-responses");
	const landmark =
		"This is the actual request text added by the host, long enough to track when removed.".repeat(
			4,
		);
	const added = userMessage(landmark, 4);
	const replyItem = {
		type: "message",
		role: "assistant",
		content: [{ type: "output_text", text: "The response" }],
	};
	const reply = {
		role: "assistant",
		api: "openai-responses",
		model: "test-model",
		provider: "test-provider",
		stopReason: "stop",
		timestamp: 5,
		responseId: "resp_1",
		content: [{ type: "text", text: "The response" }],
		providerPayload: {
			type: "openaiResponsesHistory",
			dt: true,
			items: [replyItem],
		},
	};
	const next = userMessage("continue", 6);
	h.emit("agent_start");
	await h.pass([prompt], ordinary);
	const full = { input: [...ordinary, added] };
	expect(h.send(full)).toBe(JSON.stringify(full));
	h.emit("assistant_message", { message: reply });
	await h.pass([prompt, added, reply, next], [...ordinary, reply, next]);
	expect(() =>
		h.send({ previous_response_id: "resp_1", input: [next] }),
	).toThrow("could not safely prepare");
	// The removed text was in the recorded full request, not the follow-up frame.
	expect(h.entries[0]).toContain("chained continuation");
});

test("ownership checks still refuse a request without a pass, after an end, or after cancellation", async () => {
	const payload = { messages: ordinary };
	let h = harness();
	expect(() => h.send(payload)).toThrow(
		"no context pass ran for this operation",
	);
	clearPiContextReceipt(sessionId);
	h = harness();
	h.emit("agent_start");
	await h.pass([prompt], ordinary);
	h.emit("agent_end", { messages: [] });
	expect(() => h.send(payload)).toThrow("has ended");
	clearPiContextReceipt(sessionId);
	h = harness();
	h.emit("agent_start");
	await h.pass([prompt], ordinary);
	h.controller.abort();
	expect(() => h.send(payload)).toThrow("request cancelled");
	expect(h.notices).toEqual([]);
	expect(typeof PI_OMP_CAPTURE_REFUSAL).toBe("string");
});
