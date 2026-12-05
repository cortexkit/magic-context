import { afterEach, expect, test } from "bun:test";
import { createHash } from "node:crypto";
import { rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { createTestTempDirFromPath } from "../../plugin/src/shared/test-temp-dir";
import {
	clearPiContextReceipt,
	piBlockedDispatches,
	registerPiGuardedContext,
} from "./__tests__/dispatch-probe";
import { piCursorManagedRoots } from "./pi-dispatch-cursor";
import { __setPiHarnessKindForTesting } from "./pi-harness-kind";
import { fakeContext, userMessage } from "./test-utils.test";

// The running Oh My Pi's version must reach every place that models a row
// whose conversion changed between host versions. These tests run the
// guarded context hook with an 18.18.8 host (read from the host package the
// process was started from, as resolveOmpHostVersion reads it) and send the
// request that host sends. Each one stops if the version is lost on the way,
// because the plugin then models a current host.

const session = "omp-version-wiring";
const model = {
	api: "openai-codex-responses",
	provider: "openai-codex",
	id: "gpt-6.1-sol",
};
const own = { api: model.api, provider: model.provider, model: model.id };
// Oh My Pi's interjection notice, as both of its template engines lay it out.
const NOTICE =
	"<system-notice>\nUser interjection during work: priority; supersedes conflicting prior instructions. Re-read; ensure current work reflects user intent.\n</system-notice>\n";
// Text the two engines lay out differently: up to 19.3.0 the host formats it
// (trailing spaces and the blank run removed), from 19.4.0 it is sent as is.
const FORMAT_SENSITIVE = "first  \n\n\nsecond";
const FORMATTED = "first\nsecond";

const HEAD = "<session-history>managed</session-history>";
const userItem = (text: string) => ({
	role: "user",
	content: [{ type: "input_text", text }],
});
const developerItem = (text: string) => ({
	role: "developer",
	content: [{ type: "input_text", text }],
});
const reasoning = {
	type: "reasoning",
	id: "rs_1",
	summary: [],
	encrypted_content: "opaque-rs_1",
};
const items = [
	reasoning,
	{
		type: "message",
		role: "assistant",
		id: "msg_1",
		phase: "commentary",
		status: "completed",
		content: [{ type: "output_text", text: "checking", annotations: [] }],
	},
	{
		type: "function_call",
		id: "fc_call_1",
		call_id: "call_1",
		name: "read",
		arguments: "{}",
	},
];
const assistant = (text: string) => ({
	role: "assistant",
	...own,
	stopReason: "toolUse",
	responseId: "resp_1",
	timestamp: 3,
	content: [
		{
			type: "thinking",
			thinking: "",
			thinkingSignature: JSON.stringify(reasoning),
			summary: false,
		},
		{
			type: "text",
			text,
			textSignature: JSON.stringify({ v: 1, id: "msg_1", phase: "commentary" }),
		},
		{ type: "toolCall", id: "call_1|fc_call_1", name: "read", arguments: {} },
	],
	providerPayload: {
		type: "openaiResponsesHistory",
		provider: model.provider,
		dt: true,
		items,
	},
});
const result = {
	role: "toolResult",
	toolCallId: "call_1|fc_call_1",
	toolName: "read",
	content: [{ type: "text", text: "§3§ file body" }],
	timestamp: 4,
};
const head = userMessage(HEAD, 1);
const u1 = userMessage("§1§ read the file", 2);
const request = (input: unknown[], previous?: string) => ({
	type: "response.create",
	model: model.id,
	instructions: "system",
	input,
	stream: true,
	...(previous ? { previous_response_id: previous } : {}),
});

/** Runs `create` while the process looks started from an Oh My Pi host package of `version`. */
function onHost<T>(version: string, create: () => T): T {
	const root = createTestTempDirFromPath(join(tmpdir(), "mc-omp-wiring-"));
	const entry = join(root, "omp.js");
	writeFileSync(entry, "// Fixture for the running Oh My Pi entrypoint.");
	writeFileSync(
		join(root, "package.json"),
		JSON.stringify({ name: "@oh-my-pi/pi-coding-agent", version }),
	);
	const argv1 = process.argv[1];
	process.argv[1] = entry;
	try {
		return create();
	} finally {
		process.argv[1] = argv1;
		rmSync(root, { recursive: true, force: true });
	}
}

function harness(api = model.api) {
	__setPiHarnessKindForTesting("omp");
	const handlers = new Map<string, (event: unknown, ctx: unknown) => unknown>();
	const refusals: string[] = [];
	let aborts = 0;
	let prepared: unknown[] = [];
	let started = false;
	const ctx = {
		...fakeContext(session),
		model: { ...model, api },
		abort: () => aborts++,
		ui: { notify: () => {} },
	};
	registerPiGuardedContext(
		{
			on: (name: string, handler: (event: unknown, ctx: unknown) => unknown) =>
				handlers.set(name, handler),
			appendEntry: (_: string, data: { message: string }) =>
				refusals.push(data.message),
		} as never,
		async () => ({ messages: structuredClone(prepared) }) as never,
	);
	const emit = (name: string, event: unknown = {}) => {
		const handler = handlers.get(name);
		if (!handler) throw new Error(`missing handler ${name}`);
		return handler(event, ctx);
	};
	return {
		refusals,
		get stops() {
			return aborts + piBlockedDispatches(ctx);
		},
		async pass(messages: unknown[]) {
			if (!started) emit("agent_start");
			started = true;
			prepared = messages;
			await emit("context", { messages: [userMessage("input", 99)] });
		},
		send(body: unknown) {
			return emit("before_provider_request", {
				payload: structuredClone(body),
			});
		},
		respond(message: unknown) {
			emit("assistant_message", { message: structuredClone(message) });
		},
	};
}

afterEach(() => {
	clearPiContextReceipt(session);
	__setPiHarnessKindForTesting(undefined);
});

test("the host version reaches the full-request projection: an excluded row an 18.x host sends is expected", async () => {
	const h = onHost("18.18.8", () => harness());
	const excluded = {
		role: "custom",
		customType: "probe:excluded",
		content: "HIDDEN BREADCRUMB",
		display: true,
		attribution: "agent",
		excludeFromContext: true,
		timestamp: 3,
	};
	await h.pass([head, u1, excluded]);
	h.send(
		request([
			userItem(HEAD),
			userItem("§1§ read the file"),
			developerItem("HIDDEN BREADCRUMB"),
		]),
	);
	expect(h.refusals).toEqual([]);
	expect(h.stops).toBe(0);
});

test("the host version reaches the chain tail: an 18.x host formats a steered message's text", async () => {
	const h = onHost("18.18.8", () => harness());
	await h.pass([head, u1]);
	h.send(request([userItem(HEAD), userItem("§1§ read the file")]));
	h.respond(assistant("checking"));
	const steered = {
		role: "user",
		content: [{ type: "text", text: FORMAT_SENSITIVE }],
		steering: true,
		timestamp: 5,
	};
	await h.pass([head, u1, assistant("§2§ checking"), result, steered]);
	h.send(
		request(
			[
				{
					type: "function_call_output",
					call_id: "call_1",
					output: "§3§ file body",
				},
				userItem(`${NOTICE}${FORMATTED}`),
			],
			"resp_1",
		),
	);
	expect(h.refusals).toEqual([]);
	expect(h.stops).toBe(0);
});

test("the host version reaches the Cursor managed roots: an 18.x host formats a steered managed row", async () => {
	// A steered row only so that the two template engines give different
	// bytes; the root hash is computed here from the host's formatted text.
	const managed = {
		role: "user",
		content: [{ type: "text", text: `<session-history>managed  \n\n\nrest` }],
		steering: true,
		timestamp: 1,
	};
	const expectedRoot = createHash("sha256")
		.update(
			JSON.stringify({
				role: "user",
				content: [
					{
						type: "text",
						text: `${NOTICE}<session-history>managed\nrest`,
					},
				],
			}),
		)
		.digest("hex");
	expect(
		piCursorManagedRoots([managed], "<session-history>", undefined, "18.18.8"),
	).toEqual([expectedRoot]);
	const h = onHost("18.18.8", () => harness("cursor-agent"));
	await h.pass([managed, userMessage("active user", 2)]);
	const outcome = h.send({
		conversationState: {
			rootPromptMessagesJson: [
				Uint8Array.from(Buffer.from(expectedRoot, "hex")),
			],
			turns: [new Uint8Array(32)],
		},
		action: {
			action: {
				case: "userMessageAction",
				value: { userMessage: { text: "active user", messageId: "random" } },
			},
		},
	});
	expect(outcome).toBeUndefined();
	expect(h.refusals).toEqual([]);
	expect(h.stops).toBe(0);
});
