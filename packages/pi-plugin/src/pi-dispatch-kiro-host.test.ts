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

const video = {
	type: "video",
	videoId: "clip",
	preview: png,
};
const audio = { type: "audio", mimeType: "audio/wav", data: "UklGRg==" };
const CONTINUATION = "Please proceed with the task.";
const IMAGE_FILLER = "(image omitted from history)";
const shell = (timestamp: number, extra: Message = {}): Message => ({
	role: "bashExecution",
	command: "ls",
	output: "a",
	exitCode: 0,
	cancelled: false,
	timestamp,
	...extra,
});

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
/** History entry 4 holds only a tool result and a message that is an image. */
const imageBesideResult = () => [
	...second(),
	assistant([call("call_a")], 6),
	result("call_a", "body", 7),
	user([png], 8),
	assistant([text("Seen.")], 9),
	user("§5§ go on", 10),
];
/** The host sends or leaves out the quote, depending on version and model. */
const withQuote = () => [
	...second(),
	{
		role: "custom",
		customType: "interrupted-thinking",
		content: "§3§ it was thinking about the parser",
		display: false,
		timestamp: 6,
	},
	user("§4§ go on", 7),
];
/** History entry 4 holds only a tool result, which is an image. */
const imageInResult = () => [
	...second(),
	assistant([call("call_a")], 6),
	result("call_a", [png], 7),
	assistant([text("Seen.")], 8),
	user("§5§ go on", 9),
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
/** The converted messages with every image as the note `value`. */
const imagesAs = (value: string) => (messages: Message[]) =>
	messages.map((message) =>
		Array.isArray(message.content)
			? {
					...message,
					content: (message.content as Message[]).map((part) =>
						part.type === "image" ? text(value) : part,
					),
				}
			: message,
	);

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
		harmful = false,
	) =>
		test(`exact comparison reports ${name}${harmful ? " and the request stops without its history" : " without stopping the request"}`, async () => {
			const untouched = await run(host, messages());
			expect(untouched.notices).toEqual([]);
			const reply = await run(host, messages(), options);
			expect(reply.difference?.detail).toContain(reason);
			expect(reply.sent).toBe(!harmful);
			expect(reply.notices).toHaveLength(harmful ? 1 : 0);
			if (harmful) expect(reply.notices[0]).toContain("provider API=kiro-api");
			// The comparison names a place and a kind, never conversation text.
			for (const secret of ["read the files", "Built the parser", "intruder"])
				expect(reply.difference?.detail).not.toContain(secret);
		});

	describe(`Oh My Pi ${host.version} Kiro converter`, () => {
		test("only conversation growth counts after a difference, not system instructions or tools", async () => {
			const instructions = "System instructions for the coding agent. ".repeat(
				500,
			);
			const catalog = Array.from({ length: 60 }, (_, index) => ({
				...tools[0],
				name: `read_${index}`,
				description: `Read a file with these directions. ${"Keep the source intact. ".repeat(15)}`,
			}));
			const options = { system: [instructions], tools: catalog };
			for (const prepared of [first(), second()]) {
				const sent = await run(host, prepared, {
					...options,
					payload: (payload) => {
						current(payload).content += "\nA small host note.";
					},
				});
				const leading =
					history(sent.payload)[0]?.userInputMessage ?? current(sent.payload);
				expect(leading.content).toContain(instructions.trim());
				expect(
					JSON.stringify(current(sent.payload).userInputMessageContext.tools)
						.length,
				).toBeGreaterThan(16_000);
				expect(sent.difference?.detail).toContain("Kiro user text");
				expect(sent.sent).toBe(true);
				expect(sent.notices).toEqual([]);
				const stopped = await run(host, prepared, {
					...options,
					payload: (payload) => {
						const first =
							history(payload)[0]?.userInputMessage ?? current(payload);
						// 24,000 conversation characters are 6,000 tokens, or 3% of the window.
						first.content += "\n" + "read output ".repeat(2_000);
					},
				});
				expect(stopped.difference?.detail).toContain("Kiro user text");
				expect(stopped.sent).toBe(false);
				expect(stopped.notices).toHaveLength(1);
			}
		});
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
			"a tool-result image the host replaced with a note in that result",
			() => [
				...second(),
				assistant([call("call_a")], 6),
				result("call_a", [text("shot:"), png], 7),
				user("§3§ and now?", 8),
			],
			(payload) => {
				expect(current(payload).images).toBeUndefined();
				expect(current(payload).content).not.toContain("omitted");
				expect(
					JSON.stringify(current(payload).userInputMessageContext.toolResults),
				).toContain("[image omitted: ");
			},
			{ converted: imagesAs("[image omitted: provider image limit]") },
		);
		accepts(
			"the filler of a current message that is only an image",
			() => [...second(), assistant([text("Where?")], 6), user([png], 7)],
			(payload) => {
				expect(current(payload).content).toBe(CONTINUATION);
				expect(current(payload).images).toHaveLength(1);
			},
		);
		accepts(
			"the filler of a request that ends with an answer",
			() => [...second(), assistant([text("Done.")], 6)],
			(payload) => expect(current(payload).content).toBe(CONTINUATION),
		);
		accepts(
			"the image filler beside a tool result",
			imageBesideResult,
			(payload) =>
				expect(history(payload)[4].userInputMessage.content).toBe(IMAGE_FILLER),
		);
		accepts(
			"a historical tool-result image, which has its filler in the result",
			imageInResult,
			(payload) => {
				expect(history(payload)[4].userInputMessage.content).toBe("");
				expect(JSON.stringify(history(payload)[4])).toContain(IMAGE_FILLER);
			},
		);
		accepts(
			"a historical image next to text that is only whitespace",
			() => {
				const messages = imageBesideResult();
				messages[7] = user([text(" "), png], 8);
				return messages;
			},
			(payload) =>
				expect(history(payload)[4].userInputMessage.content.trim()).toBe(""),
		);
		accepts(
			"a historical image next to an empty text",
			() => {
				const messages = imageBesideResult();
				messages[7] = user([text(""), png], 8);
				return messages;
			},
			(payload) =>
				expect(history(payload)[4].userInputMessage.content).toBe(IMAGE_FILLER),
		);
		accepts("a message whose content is a plain string", () => [
			...second(),
			{ ...user("", 6), content: "§3§ and this" },
		]);
		accepts(
			"an answer that is only the model's own thinking",
			() => [
				...second(),
				assistant([{ type: "thinking", thinking: "hm" }], 6),
				user("§4§ go on", 7),
			],
			(payload) => expect(history(payload)).toHaveLength(2),
		);
		accepts(
			"a quote of interrupted thinking the host leaves out for Claude",
			withQuote,
			(payload) =>
				expect(current(payload).content).not.toContain("thinking about"),
		);
		accepts(
			"a quote of interrupted thinking the host sends to another model",
			withQuote,
			(payload) => expect(current(payload).content).toContain("thinking about"),
			undefined,
			{ ...kiroModel, id: "deepseek-3.2" },
		);
		accepts(
			"video previews and audio in a message and in a tool result",
			() => [
				...second(),
				assistant([call("call_a")], 6),
				result("call_a", [text("clip"), video], 7),
				user([text("§3§ compare"), video, audio], 8),
			],
			(payload) => {
				const sent = host.version !== "18.22.2";
				expect(current(payload).images?.length).toBe(sent ? 2 : undefined);
				expect(current(payload).content.includes("[audio omitted: ")).toBe(
					sent,
				);
			},
		);
		accepts(
			"shell rows with their notes, in front of a dropped message",
			() => [
				...first(),
				shell(4, { exitCode: 3 }),
				user("[dropped §2§]", 5),
				shell(6, { exitCode: undefined, cancelled: true }),
				user("[dropped §3§]", 7),
				shell(8, {
					meta: { artifactError: "write" },
				}),
				user("[dropped §4§]", 9),
				{
					role: "pythonExecution",
					code: "1/0",
					output: "",
					exitCode: 1,
					cancelled: false,
					timestamp: 10,
				},
				user("[dropped §5§]", 11),
			],
			(payload) =>
				expect(current(payload).content).toContain("[Full output was not"),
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

		test("recognises a retry and notices changed result text without stopping a small edit", async () => {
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
			expect(other.sent).toBe(true);
			expect(session.notices).toEqual([]);
			expect(other.difference?.kind).toBe("retry");
		});

		refuses(
			"a request without our head",
			second,
			{ messages: (messages) => messages.slice(1) },
			"missing current receipt signature",
			true,
		);
		refuses(
			"a request whose head lost its second message",
			second,
			{ messages: (messages) => [messages[0], ...messages.slice(2)] },
			"comparison=content; Kiro user text: missing prepared text",
			true,
		);
		refuses(
			"an old head that keeps the marker but loses too much of the summary",
			second,
			{
				messages: (messages) => [
					user(HEAD.replace("Built the parser", "Older"), 1),
					...messages.slice(1),
				],
			},
			"comparison=content; Kiro user text",
			true,
		);
		refuses(
			"a small edit to a history head that keeps most of the summary",
			second,
			{
				messages: (messages) => [
					user(HEAD.replace("Earlier", "Recent"), 1),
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
			test(`exact comparison reports ${name}; no history loss is proven`, async () => {
				const reply = await run(host, [...second(), message]);
				expect(reply.sent).toBe(true);
				expect(reply.notices).toEqual([]);
				expect(reply.difference?.detail).toContain(reason);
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
		refuses(
			"a lost last message, for which the converter writes its filler",
			() => [...second(), assistant([text("Done.")], 6), user("§4§ go", 7)],
			{
				messages: (messages) => messages.slice(0, -1),
				payload: (payload) =>
					expect(current(payload).content).toBe(CONTINUATION),
			},
			"comparison=content; Kiro user text: missing prepared text",
		);
		refuses(
			"a lost message beside one the host may leave out",
			withQuote,
			{ messages: (messages) => messages.filter((m) => m.timestamp !== 5) },
			"comparison=content; Kiro user text: missing prepared text",
		);
		const notice = user("<system-notice>\nan intruder\n</system-notice>", 6);
		for (const [name, message] of [
			["a user message", { ...user("§4§ go on", 7), attribution: "user" }],
			[
				"a custom message",
				{
					role: "custom",
					customType: "job-done",
					content: "Job 3 finished.",
					display: true,
					timestamp: 7,
				},
			],
		] as const)
			refuses(
				`a foreign notice in front of ${name}`,
				() => [...second(), message],
				{
					messages: (messages) => [
						...messages.slice(0, -1),
						notice,
						...messages.slice(-1),
					],
				},
				"comparison=content; Kiro user text: unexplained text",
			);
		refuses(
			"a changed exit code of a shell row",
			() => [...second(), shell(6, { exitCode: 3 })],
			{
				payload: (payload) => {
					const before = current(payload).content;
					current(payload).content = before.replace(/code 3/, "code 0");
					expect(current(payload).content).not.toBe(before);
				},
			},
			"comparison=content; Kiro user text: missing host row",
		);
		refuses(
			"a text with so many hidden secrets that the search ends",
			() => [...second(), user(`§3§ ${"a".repeat(3000)}`, 6)],
			{
				payload: (payload) => {
					const tokens = Array.from(
						{ length: 12 },
						(_, n) => `$$SECRET${n}$$a`,
					);
					current(payload).content = current(payload).content.replace(
						/a{3000}/,
						() => `${tokens.join("")}b`,
					);
				},
			},
			"comparison=content; Kiro user text: search limit",
		);
		refuses(
			"an image that disappeared without a note",
			() => [...second(), user([text("§3§ look"), png], 6)],
			{
				payload: (payload) => {
					expect(current(payload).images).toHaveLength(1);
					delete current(payload).images;
				},
			},
			"comparison=images; Kiro images: expected=1 actual=0",
		);
		refuses(
			"one of two images that disappeared without a note",
			() => [
				...second(),
				assistant([call("call_a")], 6),
				result("call_a", [png], 7),
				user([text("§3§ look"), png], 8),
			],
			{ payload: (payload) => current(payload).images.pop() },
			"comparison=images; Kiro images: expected=2 actual=1",
		);
		const appended =
			(entry: (payload: KiroPayload) => { content: string }, value: string) =>
			(payload: KiroPayload) => {
				const target = entry(payload);
				target.content = target.content
					? `${target.content}\n\n${value}`
					: value;
			};
		const entry4 = (payload: KiroPayload) =>
			history(payload)[4].userInputMessage;
		refuses(
			"the converter's filler behind a prepared text",
			second,
			{ payload: appended(current, CONTINUATION) },
			"comparison=content; Kiro user text: unexplained text",
		);
		refuses(
			"the filler behind a prepared text beside tool results",
			() => [...parallel(), user("§6§ and now?", 10)],
			{ payload: appended(current, CONTINUATION) },
			"comparison=content; Kiro user text: unexplained text",
		);
		refuses(
			"the filler in an entry that has only tool results",
			parallel,
			{ payload: appended(current, CONTINUATION) },
			"comparison=content; Kiro user text: unexplained text",
		);
		refuses(
			"the image filler behind a prepared text",
			() => {
				const messages = imageBesideResult();
				messages[7] = user([text("§4§ look"), png], 8);
				return messages;
			},
			{ payload: appended(entry4, IMAGE_FILLER) },
			"comparison=content; Kiro user text: unexplained text",
		);
		refuses(
			"the image filler where only a tool result had an image",
			imageInResult,
			{ payload: appended(entry4, IMAGE_FILLER) },
			"comparison=content; Kiro user text: unexplained text",
		);
		refuses(
			"a historical message that is an image, lost beside a tool result",
			imageBesideResult,
			{ messages: (messages) => messages.filter((m) => m.timestamp !== 8) },
			"comparison=content; Kiro user text: missing host row",
		);
		refuses(
			"a foreign message in brackets behind a shell row",
			() => [...second(), shell(6), user("§4§ go on", 8)],
			{
				messages: (messages) => [
					...messages.slice(0, -1),
					user("[an intruder paragraph]", 7),
					...messages.slice(-1),
				],
			},
			"comparison=content; Kiro user text: unexplained text",
		);
		const reminder = {
			role: "developer",
			content: "<system-reminder>\nIt is Friday.\n</system-reminder>",
			timestamp: 5,
		};
		refuses(
			"a foreign message between two host reminders",
			() => [...second(), user("§3§ also the docs", 6)],
			{
				converted: (messages) => [
					...messages.slice(0, -1),
					reminder,
					user("an intruder paragraph", 5),
					reminder,
					...messages.slice(-1),
				],
			},
			"comparison=content; Kiro user text",
		);
		for (const [name, message] of [
			["branch summary", { role: "branchSummary", summary: "x", fromId: "a" }],
			["compaction summary", { role: "compactionSummary", summary: "x" }],
			[
				"file mention",
				{ role: "fileMention", files: [{ path: "a.md", content: "x" }] },
			],
			["stale result", result("call_gone", "late output", 6)],
			["shell row", shell(6)],
		] as const)
			refuses(
				`a lost ${name}`,
				() => [...second(), { ...message, timestamp: 6 }, user("§4§ go on", 7)],
				{ messages: (messages) => messages.filter((m) => m.timestamp !== 6) },
				"comparison=content; Kiro user text: missing",
			);
		if (host.version !== "18.22.2")
			refuses(
				"a lost message that is only audio",
				() => [...second(), user([audio], 6), user("§4§ go on", 7)],
				{ messages: (messages) => messages.filter((m) => m.timestamp !== 6) },
				"comparison=content; Kiro user text: missing host row",
			);
		refuses(
			"a removed user entry",
			() => [...parallel(), assistant([text("Read.")], 10), user("§7§ ok", 11)],
			{ payload: (payload) => history(payload).splice(2, 1) },
			"comparison=role; Kiro entry: user expected",
		);
		refuses(
			"a stand-in for the result of a cancelled turn",
			() => [
				...second(),
				assistant([call("call_a")], 6, { ...own, stopReason: "aborted" }),
				result("call_a", "partial output", 7, { isError: true }),
			],
			{ messages: (messages) => messages.slice(0, -1) },
			"was replaced by the host's stand-in for a missing result",
		);
		refuses(
			"a part of our text replaced by an attachment reference",
			() => [...second(), user("§3§ keep the parser and the tests", 6)],
			{
				payload: (payload) => {
					current(payload).content = current(payload).content.replace(
						"the parser and",
						"$$$$IMG1$$$$",
					);
					expect(current(payload).content).toContain("keep $$IMG1$$ the");
				},
			},
			"comparison=content; Kiro user text",
		);
		for (const [name, change, reason] of [
			[
				"a history entry with two messages",
				(payload: KiroPayload) => {
					history(payload)[1].userInputMessage = {
						content: "an intruder",
						modelId: kiroModel.id,
						origin: "KIRO_CLI",
					};
				},
				"history[1] is not exactly one message",
			],
			[
				"a second part in a tool result",
				(payload: KiroPayload) => {
					current(payload).userInputMessageContext.toolResults[0].content.push({
						text: "an intruder",
					});
				},
				"toolResults[0].content has not exactly one part",
			],
			[
				"an image in a history entry",
				(payload: KiroPayload) => {
					history(payload)[2].userInputMessage.images = [
						{ format: "png", source: { bytes: png.data } },
					];
				},
				"history[2].userInputMessage has an unknown field",
			],
			[
				"tools in a history entry",
				(payload: KiroPayload) => {
					history(payload)[2].userInputMessage.userInputMessageContext = {
						tools: [],
					};
				},
				"history[2].userInputMessage.userInputMessageContext has an unknown field",
			],
			[
				"an unknown trigger",
				(payload: KiroPayload) => {
					(payload.conversationState as Message).chatTriggerType = "INTRUDER";
				},
				"chatTriggerType has an unknown value",
			],
			[
				"a request without its task type",
				(payload: KiroPayload) => {
					delete (payload.conversationState as Message).agentTaskType;
				},
				"conversationState has no agentTaskType",
			],
			[
				"a tool result whose text is not text",
				(payload: KiroPayload) => {
					current(
						payload,
					).userInputMessageContext.toolResults[0].content[0].text = {
						intruder: 1,
					};
				},
				"toolResults[0].content[0].text is not text",
			],
			[
				"tool results that are not a list",
				(payload: KiroPayload) => {
					history(payload)[2].userInputMessage.userInputMessageContext = {
						toolResults: { intruder: 1 },
					};
				},
				"history[2].userInputMessage.toolResults is not a list",
			],
			[
				"a call whose input is not an object",
				(payload: KiroPayload) => {
					history(payload)[3].assistantResponseMessage.toolUses[0].input =
						"an intruder";
				},
				"history[3].assistantResponseMessage.toolUses[0].input is no object",
			],
		] as const)
			refuses(
				name,
				parallel,
				{ payload: change },
				`unreadable Kiro request: ${reason.startsWith("tool") ? "currentMessage.userInputMessage." : ""}${reason}`,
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
			test(`exact comparison reports an unknown field in ${place}; no removed text returns`, async () => {
				const reply = await run(host, parallel(), { payload: change });
				expect(reply.sent).toBe(true);
				expect(reply.notices).toEqual([]);
				expect(reply.difference?.detail).toContain(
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
	expect(reply.sent).toBe(true);
	expect(session.notices).toEqual([]);
	expect(reply.difference?.detail).toContain(
		"missing current receipt signature",
	);
});
