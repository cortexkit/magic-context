import { afterAll, describe, expect, test } from "bun:test";
import {
	type GlyphHost,
	type GlyphRequest,
	glyphHosts,
	glyphModel,
	PLAIN_REQUEST,
} from "./__tests__/glyph-host";
import { guardedRequests } from "./__tests__/guarded-requests";
import { restoreKiroHostEnvironment } from "./__tests__/kiro-host";
import {
	type CustomHostApi,
	customHostModel,
	restoreOmpCustomHostEnvironment,
} from "./__tests__/omp-custom-host";
import { piNativeDropWireMismatch } from "./native-replay-pi";
import { preparePiDispatch } from "./pi-dispatch-structure";
import { piWithoutMarkupSpaces } from "./pi-dispatch-zero-width";

// Oh My Pi breaks tags in a request with zero-width spaces. Its own code makes
// every request here, and the plugin's check reads them through its hook.

afterAll(() => {
	restoreKiroHostEnvironment();
	restoreOmpCustomHostEnvironment();
});

// biome-ignore lint/suspicious/noExplicitAny: foreign wire shape
type Body = any;
type Message = Record<string, unknown>;
type Model = Record<string, unknown>;

const SPACE = "\u200b";
const ICON = String.fromCodePoint(0xf0297);
const TAGS = ["<think>", "</think>", "<thinking>", "<scratchpad>"];
const hosts = glyphHosts.filter(({ markup }) => markup);
const latest = hosts[hosts.length - 1];

const text = (value: string) => ({ type: "text", text: value });
const user = (value: string): Message => ({
	role: "user",
	content: [text(value)],
});
const answer = (model: Model, content: unknown[], extra: Message = {}) => ({
	role: "assistant",
	api: model.api,
	provider: model.provider,
	model: model.id,
	stopReason: content.some((part) => (part as Message).type === "toolCall")
		? "toolUse"
		: "stop",
	usage: {},
	content,
	...extra,
});
const result = (id: string, value: string): Message => ({
	role: "toolResult",
	toolCallId: id,
	toolName: "read",
	content: [text(value)],
	isError: false,
});
const notice = (value: string): Message => ({
	role: "custom",
	customType: "notice",
	content: value,
	display: true,
	attribution: "agent",
});
const stamp = (messages: Message[]) =>
	messages.map((message, index) => ({ ...message, timestamp: index + 1 }));

/** Models behind an endpoint that is not the official one of their API. */
const gateway = (api: CustomHostApi): Model =>
	api === "openai-responses" ? customHostModel(api) : glyphModel(api);
const official = (api: CustomHostApi): Model => {
	const model = customHostModel(api);
	return {
		...model,
		...(api === "anthropic-messages"
			? { baseUrl: "https://api.anthropic.com" }
			: {}),
		compat: { ...model.compat, officialEndpoint: true },
	};
};
const APIS = ["kiro-api", "anthropic-messages", "openai-responses"] as const;

/** Every kind of text the check compares on one of the three APIs. */
const conversation = (model: Model, value: string) =>
	stamp([
		user("<session-history>\nplain\n</session-history>"),
		user(`§1§ ${value}`),
		notice(`background ${value}`),
		answer(model, [
			text(`answer ${value}`),
			{
				type: "toolCall",
				id: "call_1",
				name: "read",
				arguments: { [`key ${value}`]: value },
			},
		]),
		result("call_1", `body ${value}`),
		result("gone", `orphan ${value}`),
		user(`§2§ ${value}`),
	]);
const send = async (
	host: GlyphHost,
	model: Model,
	messages: Message[],
	{
		request,
		change = (body: Body) => body,
		sent = messages,
		entries = messages,
	}: {
		request?: GlyphRequest;
		change?: (body: Body) => Body;
		sent?: Message[];
		entries?: Message[];
	} = {},
) => {
	const session = guardedRequests(host.version, model, entries);
	await session.pass(messages);
	const body = change(await host.request(sent, model as never, request));
	const refusal = session.send(body);
	return { body, session, refusal, difference: session.difference };
};
/** `body` with `change` on its JSON, which must change it. */
const edit = (from: string | RegExp, to: string) => (body: Body) => {
	const before = JSON.stringify(body);
	const after = before.replace(from, () => to);
	expect(after).not.toBe(before);
	return JSON.parse(after);
};

/** A request that continues the stored reply to the one before it. */
/** The provider's stored reply. */
const itemsOf = (words: string) => [
	{
		type: "message",
		role: "assistant",
		id: "msg_1",
		status: "completed",
		content: [{ type: "output_text", text: words, annotations: [] }],
	},
	{
		type: "function_call",
		id: "fc_1",
		call_id: "call_1",
		name: "read",
		arguments: "{}",
		status: "completed",
	},
];
const editTool = {
	...PLAIN_REQUEST.tools[1],
	name: "edit",
	editPayload: true,
};
const run = async (
	host: GlyphHost,
	model: Model,
	later: string,
	request?: GlyphRequest,
	change: (delta: Body) => Body = (delta) => delta,
	{
		earlier = [],
		calls = [],
		words = "Reading.",
	}: { earlier?: Message[]; calls?: Body[]; words?: string } = {},
) => {
	const items = itemsOf(words);
	const before = stamp([...earlier, user("§1§ read it")]);
	const time = before.length;
	const reply = {
		...answer(
			model,
			[
				text(words),
				{
					type: "toolCall",
					id: "call_1|fc_1",
					name: "read",
					arguments: {},
				},
				...calls,
			],
			{
				responseId: "resp_1",
				providerPayload: {
					type: "openaiResponsesHistory",
					provider: model.provider,
					dt: true,
					items,
				},
			},
		),
		timestamp: time + 1,
	};
	const after = [
		...before,
		reply,
		{ ...result("call_1|fc_1", later), timestamp: time + 2 },
		...calls.map(({ id }) => ({
			...result(id, later),
			timestamp: time + 3,
		})),
		{ ...user(`§2§ ${later}`), timestamp: time + 4 },
	];
	const session = guardedRequests(host.version, model, after);
	await session.pass(before);
	const first = await host.request(before, model as never, request);
	expect(session.send(first)).toBeUndefined();
	await session.answered(reply);
	await session.pass(after);
	const second = await host.request(after, model as never, request);
	const delta = host.delta(first, items, second);
	if (!delta) throw new Error("the host does not continue this request");
	const input = change(delta);
	const refusal = session.send({
		...second,
		input,
		previous_response_id: "resp_1",
	});
	return {
		input: JSON.stringify(input),
		refusal,
		difference: session.difference,
	};
};

for (const host of hosts)
	describe(`broken tags on Oh My Pi ${host.version}`, () => {
		// Goes red when the spaces are left in on either side, or in one of the
		// texts only: a user text, a reply, a developer row, a stale result.
		for (const api of APIS)
			test(`${api} behind a gateway: every text with a tag is sent`, async () => {
				const model = gateway(api);
				for (const tag of TAGS) {
					const messages = conversation(model, `the tag ${tag} is`);
					const { body, refusal } = await send(host, model, messages);
					expect(JSON.stringify(body)).toContain(
						`${tag[0]}${SPACE}${tag.slice(1)}`,
					);
					expect([tag, refusal]).toEqual([tag, undefined]);
				}
			});

		// Goes red when a prepared text keeps a space the request lost, or the
		// other way round.
		test("a text that holds such a space already is sent", async () => {
			for (const api of APIS)
				for (const model of [gateway(api), official(api)])
					for (const value of [
						`a${SPACE}b <think>`,
						`<${SPACE}think> <think>`,
						`${SPACE}start`,
						`end${SPACE}`,
						`line\n${SPACE}${SPACE}<think>`,
					]) {
						const { refusal } = await send(
							host,
							model,
							conversation(model, value),
						);
						expect([api, value, refusal]).toEqual([api, value, undefined]);
					}
		});

		// Goes red when the official endpoint is treated in another way.
		test("the official endpoint gets the text as it is", async () => {
			for (const api of ["anthropic-messages", "openai-responses"] as const) {
				const model = official(api);
				const { body, refusal } = await send(
					host,
					model,
					conversation(model, "the tag <think> is"),
				);
				expect(JSON.stringify(body)).not.toContain(SPACE);
				expect(refusal).toBeUndefined();
			}
		});

		// Goes red when the spaces are taken out before the icons are looked for,
		// so that text the host did not rewrite looks like one of its tokens.
		test("icons and tags in the same text are sent", async () => {
			for (const api of ["kiro-api", "anthropic-messages"] as const) {
				const model = glyphModel(api);
				for (const value of [
					`${ICON} <think> ⟦Uf0297⟧`,
					`<think> ⟦U${SPACE}f0297⟧`,
				]) {
					const messages = [
						...conversation(model, value),
						{ ...user(`§3§ ${ICON} </think>`), timestamp: 9 },
					];
					const { body, refusal } = await send(host, model, messages);
					expect(JSON.stringify(body)).toContain("⟦Uf0297⟧");
					expect([api, value, refusal]).toEqual([api, value, undefined]);
				}
			}
		});
	});

describe("text changes the exact comparison notices", () => {
	const value = "the tag <think> is";
	const removed = [..."secret words"].join(SPACE);
	const cases: [string, string][] = [
		// Goes red when a text that differs in more than such spaces passes.
		["removed text that comes back with spaces in it", ` ${removed} the`],
		// Goes red when other characters that show nothing are left out, too.
		["a zero-width non-joiner", "\u200c the"],
		["a soft hyphen", " t\u00adhe"],
		["a byte order mark", "\ufeff the"],
		["a visible character", ". the"],
		["a missing character", " he"],
	];
	for (const [name, changed] of cases)
		test(name, async () => {
			// The first text is compared on both APIs, the second on Kiro.
			for (const [api, own] of [
				["anthropic-messages", "orphan"],
				["openai-responses", "orphan"],
				["kiro-api", "background"],
			] as const) {
				const model = gateway(api);
				const messages = conversation(model, value);
				expect((await send(latest, model, messages)).refusal).toBeUndefined();
				const { difference, refusal } = await send(latest, model, messages, {
					change: edit(`${own} the`, own + changed),
				});
				expect([api, difference, refusal]).toEqual([
					api,
					expect.any(String),
					undefined,
				]);
			}
		});

	// Goes red when the identity of a repeated request is taken from the copy
	// without the spaces.
	test("a repeat with the spaces at other places", async () => {
		const model = gateway("openai-responses");
		const messages = conversation(model, value);
		const { session, body } = await send(latest, model, messages);
		expect(session.send(structuredClone(body))).toBeUndefined();
		expect(
			session.send(edit(`<${SPACE}think>`, "<think>")(body)),
		).toBeUndefined();
		expect(session.difference).toBeString();
	});
});

// Rows the host writes itself keep the message they come from under a symbol,
// and a Kiro text is compared with that. Goes red when only the fields with a
// name are read without the spaces.
test("such a space in a text the host writes itself is sent", async () => {
	const value = `a${SPACE}b <think>`;
	const written: Message[] = [
		{
			role: "bashExecution",
			command: `echo ${value}`,
			output: value,
			exitCode: 0,
			cancelled: false,
		},
		{ role: "branchSummary", summary: value, fromId: "a" },
		{ role: "fileMention", files: [{ path: "/tmp/a", content: value }] },
		{
			role: "custom",
			customType: "skill-prompt",
			content: "body",
			display: true,
			attribution: "user",
			details: {
				args: "x",
				argsRichText: [value, { type: "image", n: 1, ref: 1 }],
			},
		},
		{
			...user("not read"),
			richText: [value, { type: "image", n: 1, ref: 1 }, "."],
		},
	];
	const model = gateway("kiro-api");
	for (const row of written) {
		const messages = stamp([
			user("§1§ plain"),
			answer(model, [text("plain")]),
			row,
			answer(model, [text("plain")]),
			user("§2§ plain"),
		]);
		const { body, refusal } = await send(latest, model, messages);
		expect(JSON.stringify(body)).toContain(SPACE);
		expect([row.customType ?? row.role, refusal]).toEqual([
			row.customType ?? row.role,
			undefined,
		]);
	}
});

// Goes red when every such space is left out of a text: the message would be an
// empty one, for which the check expects no row.
test("a message that is nothing but such a space is still sent", async () => {
	for (const api of latest.apis) {
		const model = official(api);
		const messages = stamp([
			user("<session-history>\nplain\n</session-history>"),
			user("§1§ plain"),
			answer(model, [text("plain")]),
			user(SPACE),
			answer(model, [text("plain")]),
			user("§2§ plain"),
		]);
		const { refusal } = await send(latest, model, messages);
		expect([api, refusal]).toEqual([api, undefined]);
	}
});

// Goes red when the marker of a managed request keeps the spaces: a first text
// without a tag of ours is found by its first characters.
test("a first text that starts with a tag marks the request", async () => {
	for (const api of APIS)
		for (const first of ["<think> hello", `<${SPACE}think> hello`]) {
			const model = gateway(api);
			const { refusal } = await send(latest, model, stamp([user(first)]));
			expect([api, first, refusal]).toEqual([api, first, undefined]);
		}
});

// Goes red when text in the system prompt that only reads like a rewritten icon
// without its zero-width space is taken for one: the notice would then be
// expected there, and not behind the message.
test("a system prompt with a broken token leaves the notice to the messages", async () => {
	const system = [`Write ⟦U${SPACE}f0297⟧ for it.`];
	for (const api of ["kiro-api", "anthropic-messages"] as const) {
		const model = glyphModel(api);
		const { body, refusal } = await send(
			latest,
			model,
			conversation(model, ICON),
			{ request: { system } },
		);
		expect(JSON.stringify(body)).toContain("<glyph-tokens>");
		expect([api, refusal]).toEqual([api, undefined]);
	}
	const { input, refusal } = await run(
		latest,
		glyphModel("openai-responses"),
		ICON,
		{ system },
	);
	expect(input).toContain("<glyph-tokens>");
	expect(refusal).toBeUndefined();
});

// Goes red when the check changes the request it reads.
test("the request itself keeps its spaces", async () => {
	const model = gateway("openai-responses");
	const messages = conversation(model, "the tag <think> is");
	const session = guardedRequests(latest.version, model, messages);
	await session.pass(messages);
	const body = await latest.request(messages, model as never);
	const before = JSON.stringify(body);
	expect(session.send(body)).toBeUndefined();
	expect(JSON.stringify(body)).toBe(before);
	expect(before).toContain(`<${SPACE}think>`);
});

describe("a session message among the rows of another extension", () => {
	const words = "an old prompt about <think> in it";
	const sprinkled = [...words].join(SPACE);
	// Goes red when a copy is recognised only with exactly the saved spaces.
	for (const [name, saved, added] of [
		["with spaces added", words, sprinkled],
		["with its spaces taken out", sprinkled, words],
		["behind white space", words, words.replace("old", `${SPACE}old`)],
	] as const)
		test(`a short copy ${name} is noticed by the exact comparison`, async () => {
			for (const api of ["anthropic-messages", "openai-responses"] as const) {
				const model = gateway(api);
				const messages = conversation(model, "plain");
				for (const make of [
					(value: string) => user(value),
					// The host builds this one from the list, not from the content.
					(value: string) => ({
						...user("not read"),
						richText: [value, { type: "image", n: 1, ref: 1 }, "."],
					}),
				]) {
					const row = { ...make(added), timestamp: 99 };
					const { difference, refusal } = await send(latest, model, messages, {
						sent: [...messages, row],
						entries: [make(saved)],
					});
					expect(difference).toContain("reason=session-content");
					expect(refusal).toBeUndefined();
				}
			}
		});

	// Goes red when the added row is no longer taken out for such a space.
	test("another extension's own row with a tag is accepted", async () => {
		for (const api of ["anthropic-messages", "openai-responses"] as const) {
			const model = gateway(api);
			const messages = conversation(model, "plain");
			const row = { ...user("Hint: never write <think>."), timestamp: 99 };
			const { refusal } = await send(latest, model, messages, {
				sent: [...messages, row],
			});
			expect([api, refusal]).toEqual([api, undefined]);
		}
	});
});

// A continued request sends only what is new, and all of it is compared.
describe("a continued request", () => {
	for (const host of hosts) {
		// Goes red when the new messages, or what they are compared with, keep the
		// spaces.
		test(`${host.version}: a tool result with a tag is sent behind a gateway`, async () => {
			for (const tag of TAGS) {
				const { input, refusal } = await run(
					host,
					gateway("openai-responses"),
					`the tag ${tag} is`,
				);
				expect(input).toContain(SPACE);
				expect([tag, refusal]).toEqual([tag, undefined]);
			}
		});

		// An edit tool can take its edit as a text whose rows start like these. When
		// a request offers such a tool, the host breaks the rows on every endpoint,
		// the official one included. Goes red like the test above.
		test(`${host.version}: a Codex tool result that quotes the head of an edit is sent`, async () => {
			for (const row of ["@@:open", "@@:find", "@@:rep", "@@:after"]) {
				const model = official("openai-codex-responses");
				const { input, refusal } = await run(
					host,
					model,
					`12: ${row} src/a.ts`,
					{ tools: [PLAIN_REQUEST.tools[0], editTool] },
				);
				expect(input).toContain(`@@${SPACE}:`);
				expect([row, refusal]).toEqual([row, undefined]);
				const without = await run(host, model, `12: ${row} src/a.ts`);
				expect(without.input).not.toContain(SPACE);
				expect(without.refusal).toBeUndefined();
			}
		});
	}

	// Goes red when a new message keeps a space it was saved with.
	test("new messages that hold such a space already are sent", async () => {
		for (const model of [
			gateway("openai-responses"),
			official("openai-codex-responses"),
		]) {
			const { refusal } = await run(latest, model, `a${SPACE}b <think>`);
			expect(refusal).toBeUndefined();
		}
	});

	// Goes red when the part of the conversation the provider holds already is
	// compared with its spaces.
	test("an earlier message with a tag is compared without the spaces", async () => {
		const { refusal } = await run(
			latest,
			gateway("openai-responses"),
			"plain",
			undefined,
			undefined,
			{ earlier: [result("gone", "orphan <think>")] },
		);
		expect(refusal).toBeUndefined();
	});

	// Goes red when the stored reply is put in front of the new messages with the
	// spaces the model wrote: the check compares the whole conversation then.
	test("a reply that repeats a broken tag is continued", async () => {
		const { refusal } = await run(
			latest,
			gateway("openai-responses"),
			"plain",
			undefined,
			undefined,
			{ words: `The tag <${SPACE}think> is.` },
		);
		expect(refusal).toBeUndefined();
	});

	// For such an image the plugin asks the host for the whole request. The host
	// gives it only when it finds its own new items unchanged, and then sends what
	// the hook returned. Goes red when that is the copy without the spaces, or
	// when the whole request is compared with them.
	test("a request that has to be sent whole keeps its spaces", async () => {
		const model = {
			...glyphModel("openai-codex-responses"),
			input: ["text"],
			requiresGlyphTokenization: undefined,
		};
		const items = itemsOf("Reading.");
		const before = stamp([
			result("gone", "orphan <think>"),
			user("§1§ read it"),
		]);
		const reply = {
			...answer(
				model,
				[
					text("Reading."),
					{ type: "toolCall", id: "call_1|fc_1", name: "read", arguments: {} },
				],
				{
					responseId: "resp_1",
					providerPayload: {
						type: "openaiResponsesHistory",
						provider: model.provider,
						dt: true,
						items,
					},
				},
			),
			timestamp: 3,
		};
		const after = [
			...before,
			reply,
			{ ...result("call_1|fc_1", "body <think>"), timestamp: 4 },
			{
				...user("§2§ look"),
				content: [
					text("§2§ look"),
					{ type: "image", mimeType: "image/png", data: "iVBORw0KGgo=" },
				],
				timestamp: 5,
			},
		];
		const system = [`Never write <${SPACE}think>.`];
		const session = guardedRequests(latest.version, model, after);
		await session.pass(before);
		const first = await latest.request(before, model as never, { system });
		expect(session.send(first)).toBeUndefined();
		await session.answered(reply);
		await session.pass(after);
		const whole = await latest.request(after, model as never, { system });
		const delta = latest.delta(first, items, whole);
		expect(JSON.stringify(delta)).toContain(`<${SPACE}think>`);
		const frame = session.dispatch({
			...whole,
			input: delta,
			previous_response_id: "resp_1",
		});
		expect(frame.input).toBe(delta);
		frame.input = whole.input;
		expect(JSON.parse(JSON.stringify(frame))).toEqual(whole);
		expect(session.refusals).toEqual([]);
	});

	// The stored reply lacks a call that the message has, so the host writes the
	// call out again in front of the new messages. Goes red when its arguments
	// keep a space they were saved with.
	test("a call the host adds to the stored reply is sent", async () => {
		const { input, refusal } = await run(
			latest,
			gateway("openai-responses"),
			"plain",
			undefined,
			undefined,
			{
				// The id was used before, so the host renames the new call.
				earlier: [
					user("§0§ first"),
					answer(gateway("openai-responses"), [
						{
							type: "toolCall",
							id: "call_1|fc_0",
							name: "read",
							arguments: {},
						},
					]),
					result("call_1|fc_0", "plain"),
				],
				calls: [
					{
						type: "toolCall",
						id: "call_2|fc_2",
						name: "read",
						arguments: { [`a${SPACE}b`]: `<${SPACE}think>` },
					},
				],
			},
		);
		expect(input).toContain('"type":"function_call",');
		expect(input).toContain("think>");
		expect(refusal).toBeUndefined();
	});

	test("the exact comparison notices another added character", async () => {
		const model = gateway("openai-responses");
		for (const added of ["\u200c", ".", [..."secret"].join(SPACE)]) {
			const { difference } = await run(
				latest,
				model,
				"the tag <think> is",
				undefined,
				edit("the tag", `the${added} tag`),
			);
			expect(difference).toBeString();
		}
	});

	// Some models get a tool's output as JSON in a text. Goes red when the
	// spaces are looked for in the JSON's characters instead of its values: the
	// letter of an escaped line break is no visible character.
	test("a tool result inside JSON is sent, in either spelling of the space", async () => {
		const model = gateway("openai-responses");
		const wrapped = {
			...model,
			compat: {
				...(model.compat as Message),
				wrapToolResultJson: true,
			},
		};
		const later = `line\n${SPACE}next "<think>"`;
		const { input, refusal } = await run(latest, wrapped, later);
		expect(input).toContain('{\\"output\\":\\"line\\\\n');
		expect(refusal).toBeUndefined();
		const spelled = await run(latest, wrapped, later, undefined, (delta) =>
			delta.map((item: Body) =>
				item.type === "function_call_output"
					? {
							...item,
							output: item.output.replaceAll(SPACE, "\\u200b"),
						}
					: item,
			),
		);
		expect(spelled.input).toContain("<\\\\u200bthink>");
		expect(spelled.refusal).toBeUndefined();
	});
});

// The check rests on this: whatever the host breaks, for whichever model and
// tools, it only adds these spaces, each behind a visible character. Goes red
// with a host version that changes anything else.
test("the host does nothing to a text but add these spaces", () => {
	const names = [
		"anthropic",
		"deepseek",
		"gemini",
		"gemma",
		"glm",
		"harmony",
		"hermes",
		"kimi",
		"qwen3",
	];
	const pieces = [
		...TAGS,
		"```thinking\n",
		"<|channel|>analysis<|message|>",
		"<｜tool▁calls▁begin｜>",
		"<｜DSML｜tool_calls>",
		"<tool_call>",
		"<|tool_calls_section_begin|>",
		'<invoke name="a">',
		"@@:open a",
		"\n@@:find",
		"\\@@:rep",
		`<${SPACE}think>`,
		SPACE,
		"\n",
		" ",
		"text",
	];
	let state = 7;
	const pick = (count: number) => {
		state = (state * 1103515245 + 12345) & 0x7fffffff;
		return state % count;
	};
	const value = () =>
		Array.from({ length: 1 + pick(6) }, () => pieces[pick(pieces.length)]).join(
			"",
		);
	const compats = [
		{},
		{ streamMarkupHealingPattern: "dsml" },
		{ streamMarkupHealingPattern: "kimi" },
		{ streamMarkupHealingPattern: "qwen" },
		{ neutralizeDeepseekSpecialTokens: true },
		{ officialEndpoint: true },
	];
	const bare = (part: unknown) => JSON.stringify(part).replaceAll(SPACE, "");
	for (const host of hosts) {
		let changed = 0;
		for (let round = 0; round < 3000; round++) {
			const model = {
				...customHostModel("anthropic-messages"),
				compat: compats[round % compats.length],
			};
			const written = value();
			const restored = written.replace(`<${SPACE}think>`, "<think>");
			const messages = [
				user(value()),
				// A signed turn is sent as the model wrote it, spaces included.
				answer(model, [
					{ type: "thinking", thinking: value(), thinkingSignature: "sig" },
					{
						...text(restored),
						...(restored === written
							? {}
							: {
									restoredMarkup: {
										length: restored.length,
										offsets: [written.indexOf(`<${SPACE}think>`) + 1],
									},
								}),
					},
					{
						type: "toolCall",
						id: "call_1",
						name: round % 2 ? "edit" : "read",
						arguments: { [value()]: [value()] },
					},
				]),
				{ ...result("call_1", value()), toolName: round % 2 ? "edit" : "read" },
			];
			const tools =
				round % 3 ? [{ name: "edit", editPayload: true }] : undefined;
			const sent =
				host.markup.defuseToolMarkup?.(model, { messages, tools }).messages ??
				host.markup.defuseInbandMessages(
					messages,
					names[round % names.length],
					model,
					tools,
				);
			if (JSON.stringify(sent) !== JSON.stringify(messages)) changed++;
			expect(bare(sent)).toBe(bare(messages));
			expect(piWithoutMarkupSpaces(sent)).toEqual(
				piWithoutMarkupSpaces(messages) as never,
			);
		}
		expect(changed).toBeGreaterThan(1000);
		// The lists of the forms in which a model writes calls as text.
		for (const name of names)
			for (const { head } of host.dialect(name).markup)
				expect([name, head]).toEqual([name, expect.stringMatching(/\S$/)]);
	}
});

// Goes red when the text of a dropped reply is looked for with the spaces it was
// saved with, which the request read by the check no longer has.
test("a dropped reply that comes back in its stored form is refused", () => {
	const model = gateway("openai-responses");
	const stored = (value: string) => ({
		type: "message",
		role: "assistant",
		id: "msg_1",
		status: "completed",
		content: [{ type: "output_text", text: value, annotations: [] }],
	});
	const { nativeDrops } = preparePiDispatch(
		stamp([
			user("§1§ hello"),
			answer(
				model,
				[
					{
						...text("[dropped §3§]"),
						textSignature: JSON.stringify({ v: 1, id: "msg_1" }),
					},
				],
				{
					providerPayload: {
						type: "openaiResponsesHistory",
						provider: model.provider,
						dt: true,
						items: [stored(`old${SPACE} words`)],
					},
				},
			),
			user("§4§ go on"),
		]),
		model as never,
		true,
		undefined,
		latest.version,
	);
	const mismatch = (...texts: string[]) =>
		piNativeDropWireMismatch(
			piWithoutMarkupSpaces({ input: texts.map(stored) }),
			nativeDrops,
		);
	expect(nativeDrops).toHaveLength(1);
	expect(mismatch("[dropped §3§]")).toBeUndefined();
	for (const back of ["old words", `old${SPACE} words`, `o${SPACE}ld words`])
		expect(mismatch("[dropped §3§]", back)).toContain("native_drop");
});

test("values without such a space are not copied", () => {
	const value = { a: ["x", { b: '{"c":"\\n"}' }], bytes: new Uint8Array(2) };
	expect(piWithoutMarkupSpaces(value)).toBe(value);
	const other = { ...value, a: [...value.a, `<${SPACE}think>`] };
	const plain = piWithoutMarkupSpaces(other);
	expect(plain.a[2]).toBe("<think>");
	expect(plain.a[1]).toBe(value.a[1]);
	expect(plain.bytes).toBe(value.bytes);
	expect(other.a[2]).toBe(`<${SPACE}think>`);
});
