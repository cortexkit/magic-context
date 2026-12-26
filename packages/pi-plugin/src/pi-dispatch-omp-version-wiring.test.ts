import { afterEach, expect, test } from "bun:test";
import { createHash } from "node:crypto";
import { rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { createTestTempDirFromPath } from "../../plugin/src/shared/test-temp-dir";
import { observePiComparison } from "./__tests__/dispatch-comparison-probe";
import {
	clearPiContextReceipt,
	piBlockedDispatches,
	registerPiGuardedContext,
} from "./__tests__/dispatch-probe";
import { registerPiGuardedContext as registerRawFence } from "./pi-context-refusal";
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

function harness(
	api = model.api,
	input?: ("text" | "image")[],
	register = registerPiGuardedContext,
	compat?: Record<string, unknown>,
) {
	__setPiHarnessKindForTesting("omp");
	const handlers = new Map<string, (event: unknown, ctx: unknown) => unknown>();
	const refusals: string[] = [];
	const differences: string[] = [];
	let aborts = 0;
	let prepared: unknown[] = [];
	let started = false;
	const ctx = {
		...fakeContext(session),
		model: { ...model, api, input, ...(compat ? { compat } : {}) },
		abort: () => aborts++,
		ui: { notify: () => {} },
	};
	register(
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
		differences,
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
			const { result, difference } = observePiComparison(() =>
				emit("before_provider_request", {
					payload: structuredClone(body),
				}),
			);
			if (difference) differences.push(difference.detail);
			return result;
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

test("the host version decides the role of an incoming agent message on Anthropic (issue 1181)", async () => {
	const call = {
		role: "assistant",
		api: "anthropic-messages",
		provider: model.provider,
		model: model.id,
		stopReason: "toolUse",
		content: [{ type: "toolCall", id: "call_1", name: "read", arguments: {} }],
		timestamp: 3,
	};
	const incoming = {
		role: "custom",
		customType: "irc:incoming",
		content: "<irc>status</irc>",
		display: true,
		attribution: "agent",
		timestamp: 5,
	};
	const reply = {
		...call,
		stopReason: "stop",
		content: [{ type: "text", text: "answer" }],
		timestamp: 6,
	};
	const body = (role: string) => ({
		messages: [
			{ role: "user", content: [{ type: "text", text: HEAD }] },
			{ role: "user", content: [{ type: "text", text: "§1§ read the file" }] },
			{
				role: "assistant",
				content: [{ type: "tool_use", id: "call_1", name: "read", input: {} }],
			},
			{
				role: "user",
				content: [
					{ type: "tool_result", tool_use_id: "call_1", content: "body" },
				],
			},
			{ role, content: [{ type: "text", text: incoming.content }] },
			{ role: "assistant", content: [{ type: "text", text: "answer" }] },
			{ role: "user", content: [{ type: "text", text: "next" }] },
		],
	});
	for (const [version, sent, other] of [
		["18.18.8", "system", "user"],
		["18.18.9", "user", "system"],
		["19.8.10", "user", "system"],
	]) {
		const h = onHost(version, () =>
			harness("anthropic-messages", undefined, registerPiGuardedContext, {
				supportsMidConversationSystem: true,
			}),
		);
		const history = [
			head,
			u1,
			call,
			{ ...result, toolCallId: "call_1" },
			incoming,
			reply,
			userMessage("next", 7),
		];
		await h.pass(history);
		h.send(body(sent));
		expect(h.stops).toBe(0);
		await h.pass(history);
		h.send(body(other));
		expect(h.differences).toHaveLength(1);
		expect(h.stops).toBe(0);
		clearPiContextReceipt(session);
	}
});

test("the host version and the model's switch decide whether a steered message is sent inside the tool result", async () => {
	const call = {
		role: "assistant",
		api: "openai-completions",
		provider: model.provider,
		model: model.id,
		stopReason: "toolUse",
		content: [{ type: "toolCall", id: "call_1", name: "read", arguments: {} }],
		timestamp: 3,
	};
	const steered = { ...userMessage("stop", 5), steering: true };
	const history = [
		head,
		u1,
		call,
		{ ...result, toolCallId: "call_1" },
		steered,
	];
	const rows = (output: string) => [
		{ role: "user", content: HEAD },
		{ role: "user", content: "§1§ read the file" },
		{
			role: "assistant",
			content: "",
			tool_calls: [
				{
					id: "call_1",
					type: "function",
					function: { name: "read", arguments: "{}" },
				},
			],
		},
		{ role: "tool", tool_call_id: "call_1", content: output },
	];
	const separate = {
		messages: [
			...rows("§3§ file body"),
			{ role: "user", content: `${NOTICE}stop` },
		],
	};
	const folded = { messages: rows(`§3§ file body\n${NOTICE}stop`) };
	const lost = { messages: rows("§3§ file body") };
	for (const [version, compat, accepted, refused] of [
		["19.0.1", { foldUserAfterToolResult: true }, [separate], [folded, lost]],
		["19.1.0", { foldUserAfterToolResult: true }, [folded], [separate, lost]],
		["19.8.10", { foldUserAfterToolResult: true }, [folded], [separate, lost]],
		["19.8.10", {}, [separate], [folded, lost]],
	] as const) {
		const h = onHost(version, () =>
			harness(
				"openai-completions",
				undefined,
				registerPiGuardedContext,
				compat,
			),
		);
		for (const [bodies, stops] of [
			[accepted, 0],
			[refused, 1],
		] as const)
			for (const body of bodies) {
				const before = h.differences.length;
				await h.pass(history);
				h.send(body);
				expect(h.differences.length - before).toBe(stops);
			}
		clearPiContextReceipt(session);
	}
});

test("a continued request carries a steered message inside the tool output for a folding model", async () => {
	const h = onHost("19.8.10", () =>
		harness(undefined, undefined, registerPiGuardedContext, {
			foldUserAfterToolResult: true,
		}),
	);
	await h.pass([head, u1]);
	h.send(request([userItem(HEAD), userItem("§1§ read the file")]));
	expect(h.stops).toBe(0);
	h.respond(assistant("checking"));
	const steered = { ...userMessage("stop", 5), steering: true };
	const output = (text: string) => ({
		type: "function_call_output",
		call_id: "call_1",
		output: text,
	});
	const history = [head, u1, assistant("§2§ checking"), result, steered];
	await h.pass(history);
	h.send(request([output(`§3§ file body\n${NOTICE}stop`)], "resp_1"));
	expect(h.stops).toBe(0);
	await h.pass(history);
	h.send(request([output("§3§ file body")], "resp_1"));
	expect(h.stops).toBe(1);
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

const image = { type: "image", mimeType: "image/png", data: "cGl4ZWw=" };
const describedImage = `<image path="local://image.png">\n[Image description unavailable: the vision model returned no usable text. The image was saved for further analysis.]\n</image>`;
const imageRow = (text: string, ...blocks: Record<string, unknown>[]) => ({
	role: "user",
	content: [{ type: "input_text", text }, ...blocks],
});

async function imageContinuation(
	version: string,
	location: "tail" | "prefix" | "none",
	vision = false,
) {
	const h = onHost(version, () =>
		// OMP assigns the restored input before it serializes the replacement.
		harness(model.api, vision ? ["text", "image"] : ["text"], registerRawFence),
	);
	const withImage = (text: string, timestamp: number) => ({
		role: "user",
		content: [{ type: "text", text }, image],
		timestamp,
	});
	const early =
		location === "prefix" ? withImage("first", 2) : userMessage("first", 2);
	const late =
		location === "tail" ? withImage("next", 4) : userMessage("next", 4);
	const output = { ...items[1], status: "completed" };
	const turn = assistant("checking");
	const last = {
		...turn,
		stopReason: "stop",
		content: [turn.content[1]],
		providerPayload: { ...turn.providerPayload, items: [output] },
	};
	const prefix = [
		userItem(HEAD),
		location === "prefix"
			? imageRow("first", { type: "input_text", text: describedImage })
			: userItem("first"),
	];
	await h.pass([head, early]);
	expect(h.send(request(prefix))).toBeUndefined();
	h.respond(last);
	await h.pass([head, early, last, late]);
	return { h, prefix, output };
}

test("OMP 19.2 restores a full chained text-only image turn and records its full dispatch identity", async () => {
	const { h, prefix, output } = await imageContinuation("19.2.0", "tail");
	const delta = [
		imageRow("next", { type: "input_text", text: describedImage }),
	];
	const frame = h.send(request(delta, "resp_1")) as ReturnType<typeof request>;
	expect(frame.previous_response_id).toBeUndefined();
	expect(frame.input).toEqual(delta);
	// OMP ignores the output's lifecycle status when choosing whether to append.
	// The completed item it carried need not be byte-identical to the replay.
	const { status: _status, ...replayed } = output;
	const full = [...prefix, replayed, ...delta];
	frame.input = full;
	expect(JSON.parse(JSON.stringify(frame))).toEqual(request(full));
	expect(h.send(request(full))).toBeUndefined();
	expect(h.refusals).toEqual([]);
	expect(h.stops).toBe(0);
	const changed = h.send(request([...prefix, output, ...delta]));
	expect(changed).toBeUndefined();
	expect(h.differences.at(-1)).toContain(
		"does not match this pass's managed dispatch",
	);
});

test("the converted image frame refuses if OMP serializes it before restoring input", async () => {
	const { h } = await imageContinuation("19.4.4", "tail");
	const frame = h.send(request([userItem("next")], "resp_1"));
	expect(h.refusals).toEqual([]);
	expect(() => JSON.stringify(frame)).toThrow(
		"Codex did not restore the full input",
	);
	expect(h.refusals).toHaveLength(1);
});

test("the exact comparison notices missing rows in a restored image frame, which still has its history", async () => {
	const { h, prefix } = await imageContinuation("19.4.3", "tail");
	const frame = h.send(request([userItem("next")], "resp_1")) as ReturnType<
		typeof request
	>;
	const { difference } = observePiComparison(() => {
		frame.input = prefix;
	});
	expect(difference?.detail).toContain("prepared turn structure");
	expect(JSON.parse(JSON.stringify(frame))).toEqual(request(prefix));
	expect(h.refusals).toEqual([]);
});

test.each([
	[
		"a vision-capable model",
		"19.4.3",
		"tail",
		true,
		{
			type: "input_image",
			detail: "auto",
			image_url: "data:image/png;base64,cGl4ZWw=",
		},
	],
	["an image only in the carried prefix", "19.4.3", "prefix", false, undefined],
	[
		"a host older than 19.2.0",
		"19.1.1",
		"tail",
		false,
		{
			type: "input_text",
			text: "[image omitted: model does not support vision]",
		},
	],
	["no image", "19.4.3", "none", false, undefined],
] as const)("keeps exact chained comparison for %s", async (_label, version, location, vision, block) => {
	const { h } = await imageContinuation(version, location, vision);
	const exact = block ? imageRow("next", block) : userItem("next");
	expect(h.send(request([exact], "resp_1"))).toBeUndefined();
	const changed = {
		...exact,
		content: [
			{ type: "input_text", text: "changed" },
			...exact.content.slice(1),
		],
	};
	expect(h.send(request([changed], "resp_1"))).toBeUndefined();
	expect(h.differences.at(-1)).toContain("chained continuation");
	expect(h.refusals).toEqual([]);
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
