import { afterAll, describe, expect, test } from "bun:test";
import {
	type KiroPayload,
	kiroHosts,
	kiroModel,
	kiroSession,
	restoreKiroHostEnvironment,
} from "./__tests__/kiro-host";

afterAll(restoreKiroHostEnvironment);

type Message = Record<string, unknown>;
const user = (content: unknown, timestamp: number): Message => ({
	role: "user",
	content:
		typeof content === "string" ? [{ type: "text", text: content }] : content,
	timestamp,
});
const own = { api: "kiro-api", provider: "kiro", model: kiroModel.id };
const assistant = (
	content: unknown[],
	timestamp: number,
	extra: Message = own,
): Message => ({
	role: "assistant",
	content,
	stopReason: content.some((part) => (part as Message).type === "toolCall")
		? "toolUse"
		: "stop",
	usage: {},
	timestamp,
	...extra,
});
const text = (value: string) => ({ type: "text", text: value });
const call = (id: string, name = "read") => ({
	type: "toolCall",
	id,
	name,
	arguments: { path: `/${id}` },
});
const result = (
	id: string,
	content: unknown,
	timestamp: number,
	extra: Message = {},
): Message => ({
	role: "toolResult",
	toolCallId: id,
	toolName: "read",
	content: typeof content === "string" ? [text(content)] : content,
	isError: false,
	timestamp,
	...extra,
});
const png = {
	type: "image",
	mimeType: "image/png",
	data: "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==",
};

const HEAD =
	"<session-history>\n## 1-4 Earlier work\nBuilt the parser.\n\n| a | b |\n| --- | --- |\n| 1 | 2 |\n</session-history>";
const DELTA =
	"<session-history-since>(no new content since last materialization)</session-history-since>";
const head = () => [user(HEAD, 1), user(DELTA, 2)];
const first = () => [...head(), user("§1§ hi", 3)];
const second = () => [
	...first(),
	assistant([text("Hello. What next?")], 4),
	user("§2§ read the files", 5),
];
const parallel = () => [
	...second(),
	assistant(
		[text("Reading."), call("call_a"), call("call_b", "grep"), call("call_c")],
		6,
	),
	result("call_c", "body c", 7),
	result("call_a", "body a", 8),
	result("call_b", "body b", 9, { isError: true }),
];
const tools = [
	{
		name: "read",
		description: "Read a file",
		parameters: { type: "object", properties: { path: { type: "string" } } },
	},
];

type Options = Parameters<ReturnType<typeof kiroSession>["send"]>[0];
const run = async (
	host: (typeof kiroHosts)[number],
	messages: Message[],
	options?: Options,
	model?: Record<string, unknown>,
) => {
	const session = kiroSession(host, model);
	await session.pass(messages);
	const reply = await session.send({ tools, ...options });
	return { ...reply, notices: session.notices, session };
};
const history = (payload: KiroPayload) =>
	payload.conversationState.history ?? [];
const current = (payload: KiroPayload) =>
	payload.conversationState.currentMessage.userInputMessage;

for (const host of kiroHosts) {
	const accepts = (
		name: string,
		messages: () => Message[],
		check?: (payload: KiroPayload) => void,
		options?: Options,
		model?: Record<string, unknown>,
	) =>
		test(`accepts ${name}`, async () => {
			const reply = await run(host, messages(), options, model);
			// The case must reach the converter's behaviour it is about.
			check?.(reply.payload);
			expect(reply.notices).toEqual([]);
			expect(reply.sent).toBe(true);
		});
	const refuses = (
		name: string,
		messages: () => Message[],
		options: Options,
		reason: string,
	) =>
		test(`refuses ${name}`, async () => {
			const untouched = await run(host, messages());
			expect(untouched.notices).toEqual([]);
			const reply = await run(host, messages(), options);
			expect(reply.sent).toBe(false);
			expect(reply.notices).toHaveLength(1);
			expect(reply.notices[0]).toContain(reason);
			expect(reply.notices[0]).toContain("provider API=kiro-api");
			// The refusal names a place and a kind, never conversation text.
			for (const secret of ["read the files", "Built the parser", "intruder"])
				expect(reply.notices[0]).not.toContain(secret);
		});

	describe(`Oh My Pi ${host.version} Kiro converter`, () => {
		accepts("a first turn with a system prompt", first, (payload) => {
			expect(payload.conversationState.history).toBeUndefined();
			expect(current(payload).content).toStartWith("You are a coding agent.");
			expect(current(payload).content).toContain("<system-reminder>");
		});
		accepts("a first turn without a system prompt", first, undefined, {
			system: [],
		});
		accepts("a second turn", second, (payload) => {
			expect(history(payload)).toHaveLength(2);
			expect(history(payload)[0].userInputMessage.content).toContain(
				"<session-history>",
			);
		});
		accepts("one tool call", () => [
			...second(),
			assistant([call("call_a")], 6),
			result("call_a", "file body", 7),
		]);
		accepts(
			"parallel tool calls whose results came in another order",
			parallel,
			(payload) =>
				expect(
					current(payload).userInputMessageContext.toolResults.map(
						(entry: { toolUseId: string }) => entry.toolUseId,
					),
				).toEqual(["call_c", "call_a", "call_b"]),
		);
		accepts(
			"a long tool result the converter shortens",
			() => [
				...second(),
				assistant([call("call_a")], 6),
				result("call_a", "line of output\n".repeat(60_000), 7),
				assistant([call("call_b")], 8),
				result("call_b", "short", 9),
			],
			(payload) =>
				expect(
					history(payload)[4].userInputMessage.userInputMessageContext
						.toolResults[0].content[0].text,
				).toContain("[Tool result truncated: only the first"),
		);
		accepts(
			"an empty tool result",
			() => [
				...second(),
				assistant([call("call_a")], 6),
				result("call_a", [], 7),
			],
			(payload) =>
				expect(
					current(payload).userInputMessageContext.toolResults[0].content,
				).toEqual([{ text: "" }]),
		);
		accepts(
			"images in a user message and in a tool result",
			() => [
				...second(),
				assistant([call("call_a")], 6),
				result("call_a", [png], 7),
				user([text("§9§ compare"), png], 8),
			],
			(payload) => expect(current(payload).images).toHaveLength(2),
		);
		accepts(
			"historical images, which the converter leaves out",
			() => [
				...head(),
				user([text("§1§ look"), png], 3),
				assistant([text("Seen.")], 4),
				user([png], 5),
				assistant([text("Also seen.")], 6),
				user("§4§ go on", 7),
			],
			(payload) =>
				expect(history(payload)[2].userInputMessage.content).toContain(
					"(image omitted from history)",
				),
		);
		accepts(
			"images a text-only model gets as a note",
			() => [...first(), user([text("§2§ look"), png], 4)],
			(payload) => {
				expect(current(payload).images).toBeUndefined();
				expect(current(payload).content).toContain("[image omitted");
			},
			{
				converted: (messages) =>
					messages.map((message) => ({
						...message,
						content: (message.content as Message[]).map((part) =>
							part.type === "image"
								? text(
										"[image omitted: the active model does not support image input]",
									)
								: part,
						),
					})),
			},
		);
		accepts(
			"two user messages in a row",
			() => [...second(), user("§3§ and  \n\n\nthe tests", 6)],
			(payload) => {
				expect(current(payload).content).toContain("read the files");
				expect(current(payload).content).toContain("the tests");
			},
		);
		accepts("a subagent", () => [
			user("§1§ Find where retries are bounded.", 1),
			assistant([call("call_a", "grep")], 2),
			result("call_a", "§2§ src/a.ts:1", 3),
		]);
		accepts("a history with dropped and shortened parts", () => [
			...head(),
			user("[dropped §1§]", 3),
			assistant([text("[dropped §2§]"), call("call_a")], 4),
			result("call_a", "[dropped §3§]", 5),
			assistant([text("done, tests pass"), call("call_b")], 6),
			result("call_b", "§5§ first lines… [truncated]", 7),
			user("§6§ continue", 8),
		]);
		accepts(
			"calls without a result and a result without its call",
			() => [
				...head(),
				result("call_gone", "late output", 3),
				user("§1§ go", 4),
				assistant([call("call_a")], 5),
				user("§2§ never mind", 6),
			],
			(payload) => {
				expect(JSON.stringify(payload)).toContain("<stale-tool-result ");
				expect(JSON.stringify(payload)).toContain("No result provided");
			},
		);
		accepts("another model's turns with foreign ids and thinking", () => [
			...first(),
			assistant(
				[
					{ type: "thinking", thinking: "weigh both options" },
					text("Reading."),
					call("call:odd/1"),
				],
				4,
				{ api: "openai-completions", provider: "openai", model: "gpt-5" },
			),
			result("call:odd/1", "body", 5),
			assistant([{ type: "thinking", thinking: "only thoughts" }], 6, {
				api: "anthropic-messages",
				provider: "anthropic",
				model: "claude-opus-4-5",
			}),
			user("§3§ go on", 7),
			assistant([{ type: "thinking", thinking: "other thoughts" }], 8, {
				api: "openai-completions",
				provider: "openai",
				model: "gpt-5",
			}),
			user("§4§ and on", 9),
		]);
		accepts(
			"the model's own signed thinking, which the converter never sends",
			() => [
				...first(),
				assistant(
					[
						{
							type: "thinking",
							thinking: "private reasoning",
							thinkingSignature: "signed-by-the-model",
						},
						text("Hello."),
					],
					4,
				),
				user("§2§ go on", 5),
			],
			(payload) => {
				expect(JSON.stringify(payload)).not.toContain("private reasoning");
				expect(JSON.stringify(payload)).not.toContain("signed-by-the-model");
			},
		);
		accepts("the rows the host words itself", () => [
			...first(),
			{ ...user("§2§ faster please", 4), steering: true },
			{
				role: "custom",
				customType: "job-done",
				content: "Background job 3 finished.",
				display: true,
				timestamp: 5,
			},
			{
				role: "bashExecution",
				command: "ls -la",
				output: "a\nb",
				exitCode: 2,
				cancelled: false,
				timestamp: 6,
			},
			{
				role: "fileMention",
				files: [
					{ path: "a.md", content: "alpha" },
					{ path: "b.png", content: "", image: png },
				],
				timestamp: 7,
			},
			{
				role: "branchSummary",
				summary: "Tried another way.",
				fromId: "x",
				timestamp: 8,
			},
			{
				role: "compactionSummary",
				summary: "Earlier summary.",
				tokensBefore: 1,
				timestamp: 9,
			},
			{
				role: "custom",
				customType: "collab-prompt",
				attribution: "user",
				content: [text("§3§ a guest asks"), text("two things")],
				display: true,
				timestamp: 10,
			},
			{
				role: "custom",
				customType: "skill-prompt",
				attribution: "user",
				content: "§4§ the skill's text",
				details: { steering: true },
				display: true,
				timestamp: 11,
			},
			user("§5§ now this", 12),
		]);
		// Oh My Pi builds user text from `richText` from 19.4.2 on.
		if (host.version !== "18.22.2")
			accepts(
				"a message with attachments shown as elements",
				() => [
					...first(),
					{
						...user([text("§2§ see"), png], 4),
						richText: [
							"§2§ see ",
							{ type: "image", n: 1, dims: { w: 1, h: 1 } },
							" and ",
							{ type: "paste", n: 2, wrapped: true, content: "a\nb" },
							" now",
						],
					},
				],
				(payload) =>
					expect(current(payload).content).toContain('<ATT id="2">\na\nb'),
			);
		accepts(
			"a system prompt changed after the context hook",
			second,
			(payload) =>
				expect(history(payload)[0].userInputMessage.content).toStartWith(
					"Another extension wrote this.",
				),
			{ system: ["Another extension wrote this.\n\n<project-docs>", "More."] },
		);
		accepts(
			"a date reminder in the same frame with other wording",
			second,
			undefined,
			{
				converted: (messages) => [
					...messages.slice(0, 3),
					{
						role: "developer",
						content:
							"<system-reminder>\nIt is now Friday; you are in /srv.\n</system-reminder>",
						timestamp: 3,
					},
					...messages.slice(3),
				],
			},
		);

		const token = "ghp_abcdefghijABCDEFGHIJ0123456789abcdef";
		const withSecrets = () => [
			...head(),
			user(`§1§ use hunter2-prod-Key and ${token} here`, 3),
			assistant([text("I will use hunter2-prod-Key.")], 4),
			user("§2§ again hunter2-prod-Key", 5),
		];
		accepts(
			"a secret the host replaced with its own token",
			withSecrets,
			(payload) => {
				expect(JSON.stringify(payload)).not.toContain("hunter2");
				expect(JSON.stringify(payload)).toMatch(/\$\$[A-Z0-9_]+(:[ULCM])?\$\$/);
			},
			{ secrets: [{ content: "hunter2-prod-Key" }] },
		);
		if (host.withCredentialRedaction)
			accepts(
				"a credential pi-ai's own scan replaced with its fixed note",
				withSecrets,
				(payload) =>
					expect(JSON.stringify(payload)).toContain("[github_token_redacted]"),
				{ credentialRedaction: true },
			);
		refuses(
			"a custom replacement from the user's secrets file, with its own reason",
			withSecrets,
			{
				secrets: [
					{
						content: "hunter2-prod-Key",
						mode: "replace",
						replacement: "HIDDEN",
					},
				],
			},
			"Oh My Pi's secrets file has a custom replace entry",
		);
		refuses(
			"one secret token that stands for two different texts",
			() => [...withSecrets().slice(0, -1), user("§2§ now swordfish-Q7-x", 5)],
			{
				secrets: [
					{ content: "hunter2-prod-Key" },
					{ content: "swordfish-Q7-x" },
				],
				payload: (payload) => {
					const token = /\$\$[^$]+\$\$/;
					const entry = current(payload);
					const other = token.exec(
						history(payload)[0].userInputMessage.content,
					)?.[0];
					expect(entry.content).toMatch(token);
					entry.content = entry.content.replace(token, () => other);
				},
			},
			"comparison=content; Kiro user text",
		);

		test("recognises a retry and refuses another conversation as one", async () => {
			const session = kiroSession(host);
			await session.pass(parallel());
			const one = await session.send({ tools });
			const two = await session.send({ tools });
			// Without a session id the converter makes a new id for every build.
			expect(two.payload.conversationState.conversationId).not.toBe(
				one.payload.conversationState.conversationId,
			);
			expect(session.notices).toEqual([]);
			expect(two.sent).toBe(true);
			// The turn check cannot see this change: tool-result text is not
			// compared with the prepared history. The retry check must.
			const other = await session.send({
				tools,
				payload: (payload) => {
					current(
						payload,
					).userInputMessageContext.toolResults[0].content[0].text = "other";
				},
			});
			expect(other.sent).toBe(false);
			expect(session.notices).toHaveLength(1);
			expect(session.notices[0]).toContain(
				"provider request does not match this pass's managed dispatch;",
			);
		});

		refuses(
			"a request without our head",
			second,
			{ messages: (messages) => messages.slice(1) },
			"missing current receipt signature",
		);
		refuses(
			"a request whose head lost its second message",
			second,
			{ messages: (messages) => [messages[0], ...messages.slice(2)] },
			"comparison=content; Kiro user text: missing prepared text",
		);
		refuses(
			"an old head with the same marker",
			second,
			{
				messages: (messages) => [
					user(HEAD.replace("Built the parser", "Older"), 1),
					...messages.slice(1),
				],
			},
			"comparison=content; Kiro user text",
		);
		refuses(
			"a removed user message between two others",
			() => [...second(), user("§3§ also the docs", 6)],
			{
				messages: (messages) =>
					messages.filter((message) => message.timestamp !== 5),
			},
			"row=2 expectedRows=3 actualRows=3 expectedRole=user actualRole=user expectedCalls=0 actualCalls=0 expectedResults=0 actualResults=0 comparison=content; Kiro user text: missing prepared text",
		);
		refuses(
			"a tool result the host had to stand in for",
			parallel,
			{ messages: (messages) => messages.filter((m) => m.timestamp !== 8) },
			"comparison=result id; Kiro tool results",
		);
		refuses(
			"a stand-in at the place of the only result",
			() => [
				...second(),
				assistant([call("call_a")], 6),
				result("call_a", "body", 7, { isError: true }),
			],
			{ messages: (messages) => messages.slice(0, -1) },
			"was replaced by the host's stand-in for a missing result",
		);
		refuses(
			"a tool result missing from the request",
			parallel,
			{
				payload: (payload) =>
					current(payload).userInputMessageContext.toolResults.pop(),
			},
			"comparison=result count; Kiro tool results",
		);
		refuses(
			"two results with swapped ids",
			parallel,
			{
				payload: (payload) => {
					const [one, two] =
						current(payload).userInputMessageContext.toolResults;
					[one.toolUseId, two.toolUseId] = [two.toolUseId, one.toolUseId];
				},
			},
			"comparison=result id; Kiro tool results: result=0",
		);
		refuses(
			"a call with another id",
			parallel,
			{
				payload: (payload) => {
					history(payload)[3].assistantResponseMessage.toolUses[1].toolUseId =
						"call_x";
				},
			},
			"comparison=call id; Kiro tool calls: call=1",
		);
		refuses(
			"a removed call",
			parallel,
			{
				payload: (payload) => {
					history(payload)[3].assistantResponseMessage.toolUses.pop();
				},
			},
			"comparison=call count; Kiro tool calls",
		);
		refuses(
			"a call to another tool",
			parallel,
			{
				payload: (payload) => {
					history(payload)[3].assistantResponseMessage.toolUses[0].name = "rm";
				},
			},
			"comparison=name; Kiro tool calls: call=0",
		);
		refuses(
			"a result whose status changed",
			parallel,
			{
				payload: (payload) => {
					current(payload).userInputMessageContext.toolResults[2].status =
						"success";
				},
			},
			"comparison=content; Kiro tool results: status of result=2",
		);
		refuses(
			"a removed history entry",
			parallel,
			{ payload: (payload) => history(payload).splice(1, 1) },
			"comparison=role; Kiro entry: assistant expected",
		);
		for (const [name, message, reason] of [
			[
				"a prepared content block this reader does not know",
				user([text("§3§ see"), { type: "hologram" }], 6),
				"Kiro prepared history: unknown content block",
			],
			[
				"a prepared message this reader does not know",
				{ role: "hologram", content: "§3§ see", timestamp: 6 },
				"the prepared history has no Kiro plan",
			],
		] as const)
			test(`refuses ${name}`, async () => {
				const reply = await run(host, [...second(), message]);
				expect(reply.sent).toBe(false);
				expect(reply.notices).toHaveLength(1);
				expect(reply.notices[0]).toContain(reason);
			});
		refuses(
			"changed assistant text",
			parallel,
			{
				payload: (payload) => {
					history(payload)[1].assistantResponseMessage.content = "Bye.";
				},
			},
			"comparison=assistant text; Kiro assistant text",
		);
		refuses(
			"an unknown extra message between two of ours",
			() => [...second(), user("§3§ also the docs", 6)],
			{
				messages: (messages) => [
					...messages.slice(0, -1),
					user("an intruder paragraph", 5.5),
					...messages.slice(-1),
				],
			},
			"comparison=content; Kiro user text: unexplained text",
		);
		refuses(
			"an unknown extra message at the end",
			second,
			{
				messages: (messages) => [...messages, user("an intruder paragraph", 9)],
			},
			"comparison=content; Kiro user text: unexplained text",
		);
		refuses(
			"an extra turn",
			second,
			{
				messages: (messages) => [
					...messages,
					assistant([text("an intruder answer")], 9),
				],
			},
			"comparison=count; Kiro entries",
		);
		refuses(
			"an image that was not prepared",
			second,
			{
				payload: (payload) => {
					current(payload).images = [
						{ format: "png", source: { bytes: png.data } },
					];
				},
			},
			"comparison=images; Kiro images: expected=0 actual=1",
		);
		for (const [place, change, reason] of [
			[
				"the conversation",
				(payload: KiroPayload) => {
					(payload.conversationState as Message).intruder = "x";
				},
				"conversationState has an unknown field",
			],
			[
				"a history entry",
				(payload: KiroPayload) => {
					history(payload)[1].assistantResponseMessage.intruder = "x";
				},
				"history[1].assistantResponseMessage has an unknown field",
			],
			[
				"a tool result",
				(payload: KiroPayload) => {
					current(payload).userInputMessageContext.toolResults[0].intruder = 1;
				},
				"currentMessage.userInputMessage.toolResults[0] has an unknown field",
			],
			[
				"the request",
				(payload: KiroPayload) => {
					payload.intruder = "x";
				},
				"request has an unknown field",
			],
		] as const)
			test(`refuses an unknown field in ${place}`, async () => {
				const reply = await run(host, parallel(), { payload: change });
				expect(reply.sent).toBe(false);
				expect(reply.notices).toHaveLength(1);
				expect(reply.notices[0]).toContain(
					`unreadable Kiro request: ${reason}`,
				);
			});
	});
}

test("the Kiro shape stays unknown on any other provider", async () => {
	const host = kiroHosts[0];
	const { payload } = await run(host, second());
	const session = kiroSession(host, {
		...kiroModel,
		api: "openai-completions",
	});
	await session.pass(second());
	const reply = await session.send({ payload: () => {} });
	expect(reply.payload.conversationState.history).toHaveLength(
		payload.conversationState.history?.length ?? 0,
	);
	expect(reply.sent).toBe(false);
	expect(session.notices[0]).toContain("missing current receipt signature");
});
