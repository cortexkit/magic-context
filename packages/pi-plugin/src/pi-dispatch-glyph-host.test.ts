import { afterAll, describe, expect, test } from "bun:test";
import {
	type GlyphHost,
	type GlyphRequest,
	glyphHosts,
	glyphModel,
	hostBeforeGlyphs,
	PLAIN_REQUEST,
	preparedFor,
	toolsWith,
} from "./__tests__/glyph-host";
import {
	type CustomHostApi,
	type CustomHostModel,
	customHostModel,
	restoreOmpCustomHostEnvironment,
} from "./__tests__/omp-custom-host";
import {
	piChainResponse,
	piExpandChainedRequest,
	piPreparedHistory,
} from "./pi-dispatch-chain";
import {
	PI_OMP_GLYPH_NOTICE,
	piEncodeGlyphText,
	piGlyphNoticeInMessages,
} from "./pi-dispatch-glyph";
import {
	type PiPreparedStructure,
	piPreparedStructureMismatch,
} from "./pi-dispatch-structure";

// The requests Oh My Pi builds for a Claude model when the conversation holds
// icons, against the plugin's prediction. The host's own rewriting and its own
// converters make every request here.

afterAll(restoreOmpCustomHostEnvironment);

// biome-ignore lint/suspicious/noExplicitAny: foreign wire shape
type Body = any;
type Message = Record<string, unknown>;

const ICON = String.fromCodePoint(0xf0297);
const text = (value: string) => ({ type: "text", text: value });
const user = (value: string, extra: Message = {}): Message => ({
	role: "user",
	content: [text(value)],
	...extra,
});
const assistant = (
	model: CustomHostModel,
	content: unknown[],
	extra: Message = {},
): Message => ({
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
const call = (id: string, args: Message = {}) => ({
	type: "toolCall",
	id,
	name: "read",
	arguments: args,
});
const result = (id: string, value: string): Message => ({
	role: "toolResult",
	toolCallId: id,
	toolName: "read",
	content: [text(value)],
	isError: false,
});
const custom = (value: string, extra: Message = {}): Message => ({
	role: "custom",
	customType: "notice",
	content: value,
	display: true,
	attribution: "agent",
	...extra,
});
const stamp = (messages: Message[]) =>
	messages.map((message, index) => ({ ...message, timestamp: index + 1 }));

const plan = (messages: Message[], model: CustomHostModel, version: string) => {
	const prepared = preparedFor(messages, model, version);
	if (!prepared || prepared.structuralSkipReason) throw new Error("no plan");
	return prepared;
};
const rowsOf = (body: Body): { rows: Body[]; row: Body } => {
	if (Array.isArray(body.messages))
		return {
			rows: body.messages,
			row: {
				role: "user",
				content: body.inferenceConfig ? [{ text: "FOREIGN" }] : "FOREIGN",
			},
		};
	if (Array.isArray(body.input))
		return {
			rows: body.input,
			row: { role: "user", content: [{ type: "input_text", text: "FOREIGN" }] },
		};
	return {
		rows: body.contents,
		row: { role: "user", parts: [{ text: "FOREIGN" }] },
	};
};
/** Every text of the request the check compares character by character. */
function* comparedTexts(body: Body): Generator<[Body, string]> {
	if (body.conversationState) {
		const { history = [], currentMessage } = body.conversationState;
		for (const entry of [...history, currentMessage])
			yield [
				entry.userInputMessage ?? entry.assistantResponseMessage,
				"content",
			];
		return;
	}
	for (const row of rowsOf(body).rows) {
		const content = row.content ?? row.parts;
		const parts = Array.isArray(content) ? content : [row];
		for (const part of parts) {
			const key = typeof part.text === "string" ? "text" : "content";
			if (
				typeof part[key] === "string" &&
				(part[key].startsWith("<stale-tool-result") ||
					part.type === "output_text")
			)
				yield [part, key];
		}
	}
}
/**
 * `value` with another icon in place of one of ours. Not in the notice, whose
 * wording is the host's, and in a merged Kiro user text only in a row that
 * starts with our tag: the system prompt and the rows Oh My Pi writes itself
 * are not compared there.
 */
const otherIcon = (value: string, merged: boolean) => {
	const [own] = value.split("\n\n<glyph-tokens>\n");
	const changed = own.replace(
		merged ? /(§\d+§ [^\n]*?)⟦U[0-9a-f]+⟧/ : /()⟦U[0-9a-f]+⟧/,
		"$1⟦Ue999⟧",
	);
	return changed + value.slice(own.length);
};
/** `body` with one change no host makes, one after the other. */
function* edited(body: Body): Generator<[string, Body]> {
	if (!body.conversationState) {
		const copy = structuredClone(body);
		const { rows, row } = rowsOf(copy);
		rows.push(row);
		yield ["a foreign row", copy];
	}
	const count = [...comparedTexts(body)].length;
	for (let index = 0; index < count; index++)
		for (const [name, change] of [
			["added text", (value: string) => `${value}\n\nFOREIGN`],
			[
				"a second notice",
				(value: string) => `${value}\n\n${PI_OMP_GLYPH_NOTICE}`,
			],
			["another icon", otherIcon],
		] as [string, (value: string, merged: boolean) => string][]) {
			const copy = structuredClone(body);
			const [holder, key] = [...comparedTexts(copy)][index];
			const changed = change(holder[key], "origin" in holder);
			if (changed === holder[key]) continue;
			holder[key] = changed;
			yield [`${name} in text ${index}`, copy];
		}
}

/** How the request differs from the prediction, and which edits went unnoticed. */
const compare = async (
	host: GlyphHost,
	messages: Message[],
	model: CustomHostModel,
	request?: GlyphRequest,
) => {
	const expected = plan(messages, model, host.version);
	const body = await host.request(messages, model, request);
	const mismatch = piPreparedStructureMismatch(body, expected);
	return {
		body,
		mismatch,
		unnoticed: mismatch
			? []
			: [...edited(body)]
					.filter(([, copy]) => !piPreparedStructureMismatch(copy, expected))
					.map(([name]) => name),
	};
};

/** A small seeded generator, so that a failure names a repeatable conversation. */
function random(seed: number) {
	let state = seed;
	const next = () => {
		state = (state + 0x6d2b79f5) | 0;
		let value = Math.imul(state ^ (state >>> 15), 1 | state);
		value = (value + Math.imul(value ^ (value >>> 7), 61 | value)) ^ value;
		return ((value ^ (value >>> 14)) >>> 0) / 4294967296;
	};
	return {
		chance: (share: number) => next() < share,
		pick: <T>(values: readonly T[]): T =>
			values[Math.floor(next() * values.length)],
	};
}
const FRAGMENTS = [
	"plain",
	"words of text",
	ICON,
	"\ue0a0",
	"\u{10fffd}",
	"⟦Uf0297⟧",
	"⟦E⟧",
	"⟦E⟧Ue0a0⟧",
	"⟦UE0A0⟧",
	"⟦⟦E⟧",
	"⟦U12",
	"⟦Uf02977777⟧",
	"⟦",
	"⟧",
	"<glyph-tokens>",
	"line\nbreak",
];
function conversation(seed: number, model: CustomHostModel) {
	const { chance, pick } = random(seed);
	// Icons are rare in some conversations, so that the first changed text is
	// not always near the start.
	const icons = pick([0.05, 0.3, 0.8]);
	const value = () =>
		[
			"text",
			...Array.from({ length: pick([1, 2, 3]) }, () =>
				chance(icons) ? pick(FRAGMENTS) : "plain",
			),
			"end",
		].join(" ");
	const messages: Message[] = [
		user(`<session-history>\n${value()}\n</session-history>`),
		user(`§1§ ${value()}`),
	];
	let id = 0;
	const turns = pick([2, 4, 7]);
	for (let turn = 0; turn < turns; turn++) {
		const content: unknown[] = [];
		if (chance(0.3)) content.push({ type: "thinking", thinking: value() });
		if (chance(0.8)) content.push(text(value()));
		const calls = chance(0.6) ? pick([1, 2]) : 0;
		const ids = Array.from({ length: calls }, () => `call_${++id}`);
		for (const name of ids)
			content.push(
				call(name, {
					path: value(),
					...(chance(0.3)
						? { [`key ${pick(FRAGMENTS)}`]: [value(), { deep: value(), n: 1 }] }
						: {}),
				}),
			);
		if (!content.length || (content.length === 1 && !calls))
			content.splice(0, 1, text(value()));
		messages.push(assistant(model, content));
		for (const name of ids) messages.push(result(name, value()));
		if (chance(0.25)) messages.push(result(`orphan_${turn}`, value()));
		if (chance(0.3)) messages.push(custom(value()));
		if (chance(0.15))
			messages.push({
				role: "bashExecution",
				command: `echo ${value()}`,
				output: value(),
				exitCode: 0,
				cancelled: false,
			});
		if (chance(0.15))
			messages.push({
				role: "fileMention",
				files: [{ path: `/tmp/${pick(FRAGMENTS)}`, content: value() }],
			});
		if (chance(0.1))
			messages.push({ role: "branchSummary", summary: value(), fromId: "a" });
		messages.push(
			user(`§${turn + 2}§ ${value()}`, chance(0.2) ? { steering: true } : {}),
		);
	}
	const place = pick(["none", "none", "none", "system", "tool", "both"]);
	const request: GlyphRequest = {
		...(place === "system" || place === "both"
			? { system: ["You are a coding agent.", `Rules ${ICON}.`] }
			: {}),
		...(place === "tool" || place === "both"
			? { tools: toolsWith(`Writes ${ICON}.`) }
			: {}),
	};
	return { messages: stamp(messages), request };
}

/** The same conversation without anything the host rewrites. */
const withoutGlyphs = <T>(value: T): T =>
	JSON.parse(
		JSON.stringify(value)
			.replace(/[\ue000-\uf8ff\u{f0000}-\u{10fffd}]/gu, "x")
			.replaceAll("⟦", "["),
	);

for (const host of glyphHosts)
	describe(`rewritten icons on Oh My Pi ${host.version}`, () => {
		// Goes red when a rule of the rewriting is missing or applied to the wrong
		// text (the escape, keys of arguments, thinking), when the notice is
		// expected at another text than the host's first, or when the system prompt
		// or the tools are not looked at first.
		for (const api of host.apis)
			test(`${api}: random conversations are predicted, and one edit is refused`, async () => {
				const model = glyphModel(api);
				const failures: string[] = [];
				let edits = 0;
				for (let seed = 1; seed <= 60; seed++) {
					const { messages, request } = conversation(seed, model);
					const { body, mismatch, unnoticed } = await compare(
						host,
						messages,
						model,
						request,
					);
					edits += [...edited(body)].length;
					if (mismatch) failures.push(`seed ${seed}: ${mismatch}`);
					failures.push(...unnoticed.map((name) => `seed ${seed}: ${name}`));
				}
				expect(failures).toEqual([]);
				expect(edits).toBeGreaterThan(50);
			}, 60_000);

		// Goes red when the rewriting is expected for a model without the flag.
		for (const api of host.apis)
			test(`${api}: nothing changes for a model without the flag`, async () => {
				const model = glyphModel(api, { requiresGlyphTokenization: undefined });
				for (let seed = 1; seed <= 10; seed++) {
					const { messages, request } = conversation(seed, model);
					const { mismatch } = await compare(host, messages, model, request);
					const plain = withoutGlyphs(messages) as Message[];
					expect([seed, mismatch]).toEqual([
						seed,
						(await compare(host, plain, model)).mismatch,
					]);
				}
			}, 60_000);
	});

const latest = glyphHosts[glyphHosts.length - 1];
const noticeCount = (value: unknown) =>
	JSON.stringify(value).split("<glyph-tokens>").length - 1;

describe("where the notice about rewritten icons stands", () => {
	const steps = (model: CustomHostModel) =>
		stamp([
			user("<session-history>\nplain\n</session-history>"),
			user("§1§ plain"),
			assistant(model, [text("answer"), call("call_1", { [ICON]: "plain" })]),
			result("call_1", "body"),
			result("gone", `orphan ${ICON}`),
			user(`§2§ ${ICON}`),
		]);

	// Goes red when an argument, or only its key, is not counted as the first
	// changed text: the orphan's note, whose text is compared, would then be
	// expected to hold the notice.
	test("behind a tool-call argument, and in no compared text", async () => {
		for (const api of ["openai-responses", "anthropic-messages"] as const) {
			const model = glyphModel(api);
			const { body, mismatch, unnoticed } = await compare(
				latest,
				steps(model),
				model,
			);
			expect(mismatch).toBeUndefined();
			expect(unnoticed).toEqual([]);
			expect(noticeCount(body)).toBe(1);
			const stale = [...comparedTexts(body)].filter(([holder, key]) =>
				holder[key].startsWith("<stale-tool-result"),
			);
			expect(stale).toHaveLength(1);
			expect(noticeCount(stale[0][0])).toBe(0);
		}
	});

	// Goes red when the notice is missing behind a text the plugin knows only by
	// its frame or its pieces, or stands behind the message's images there.
	const chip = { type: "image", n: 1, ref: 1 };
	const image = {
		type: "image",
		mimeType: "image/png",
		data: "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAusB9Wl6n1IAAAAASUVORK5CYII=",
	};
	const mine = (customType: string, extra: Message = {}) =>
		custom(`mine ${ICON}`, { customType, attribution: "user", ...extra });
	const written: Record<string, Message> = {
		"a shell run": {
			role: "bashExecution",
			command: "ls",
			output: ICON,
			exitCode: 1,
			cancelled: false,
			images: [image],
		},
		"a Python run": {
			role: "pythonExecution",
			code: `print("${ICON}")`,
			output: "",
			exitCode: 0,
			cancelled: false,
		},
		"a branch summary": {
			role: "branchSummary",
			summary: `was ${ICON}`,
			fromId: "a",
		},
		"mentioned files": {
			role: "fileMention",
			files: [
				{ path: `/tmp/${ICON}`, content: "plain" },
				{ path: "/tmp/plain", content: "plain" },
			],
		},
		"a prompt from rich text": {
			role: "user",
			content: [text("not read"), image],
			richText: [`look ${ICON} at `, chip, " there"],
		},
		"a guest's prompt": mine("collab-prompt", {
			content: [text("mine"), text(ICON), image],
		}),
		"a skill prompt": mine("skill-prompt", {
			content: [text(`mine ${ICON}`), text("more")],
		}),
		"a skill prompt during work": mine("skill-prompt", {
			details: { steering: true },
		}),
		"a voice request": custom("say it", {
			customType: "live-delegation",
			details: { conversation: [{ role: "user", text: `spoke of ${ICON}` }] },
		}),
		"a skill prompt with a chip": mine("skill-prompt", {
			content: "body",
			details: { args: "x", argsRichText: [`see ${ICON} `, chip] },
		}),
	};
	for (const [name, row] of Object.entries(written))
		test(`behind ${name}, in a row of its own and in a tool result`, async () => {
			const input = { input: ["text", "image"] };
			for (const model of [
				glyphModel("kiro-api", input),
				glyphModel("openai-completions", {
					...input,
					compat: {
						supportsDeveloperRole: true,
						foldUserAfterToolResult: true,
					},
				}),
			]) {
				const messages = stamp([
					user("§1§ plain"),
					assistant(model, [text("plain"), call("call_1")]),
					result("call_1", "body"),
					row,
					user(`§2§ ${ICON}`),
				]);
				const { body, mismatch, unnoticed } = await compare(
					latest,
					messages,
					model,
				);
				expect(noticeCount(body)).toBe(1);
				expect([model.api, mismatch, unnoticed]).toEqual([
					model.api,
					undefined,
					[],
				]);
			}
		});
	test("behind a summary at the start of the history", async () => {
		const model = glyphModel("kiro-api");
		for (const extra of [
			{},
			{ method: "handoff" },
			{ blocks: [text(`block ${ICON}`)] },
		]) {
			const messages = stamp([
				{ role: "compactionSummary", summary: `was ${ICON}`, ...extra },
				user(`§1§ ${ICON}`),
			]);
			const { mismatch, unnoticed } = await compare(latest, messages, model);
			expect([extra, mismatch, unnoticed]).toEqual([extra, undefined, []]);
		}
	});

	// The provider's own copy of a reply is sent in place of the reply, and the
	// notice behind it is gone then. Goes red when a message that quotes the
	// notice is taken for the one that has it.
	test("nowhere when a stored reply took its place, also next to a quote", async () => {
		const model = glyphModel("openai-responses");
		const messages = stamp([
			user("§1§ plain"),
			assistant(
				model,
				[
					{
						...text(`answer ${ICON}`),
						textSignature: JSON.stringify({ v: 1, id: "msg_1" }),
					},
				],
				{
					providerPayload: {
						type: "openaiResponsesHistory",
						provider: model.provider,
						dt: true,
						items: [
							{
								type: "message",
								role: "assistant",
								id: "msg_1",
								status: "completed",
								content: [
									{
										type: "output_text",
										text: "answer ⟦Uf0297⟧",
										annotations: [],
									},
								],
							},
						],
					},
				},
			),
			result("gone", `the file says\n\n${PI_OMP_GLYPH_NOTICE}`),
			user("§2§ plain"),
		]);
		const { body, mismatch } = await compare(latest, messages, model);
		expect(noticeCount(body)).toBe(1);
		expect(JSON.stringify(body)).not.toContain("like ⟦Ue0a0⟧");
		expect(mismatch).toBeUndefined();
	});

	// Goes red when our own row is taken for a part of the system prompt.
	test("behind a developer row that starts the conversation", async () => {
		for (const api of latest.apis) {
			const model = glyphModel(api);
			const messages = stamp([custom(`mine ${ICON}`), user(`§1§ ${ICON}`)]);
			const { mismatch } = await compare(latest, messages, model);
			expect([api, mismatch]).toEqual([api, undefined]);
		}
	});

	// Goes red when the content of a message that the host builds from its rich
	// text is looked at: a hint this plugin puts there never reaches the request.
	test("not behind an icon in text the host does not read", async () => {
		const input = { input: ["text", "image"] };
		for (const model of [
			glyphModel("kiro-api", input),
			glyphModel("openai-completions", {
				...input,
				compat: { supportsDeveloperRole: true, foldUserAfterToolResult: true },
			}),
		]) {
			const messages = stamp([
				user("§1§ plain"),
				assistant(model, [text("plain"), call("call_1")]),
				result("call_1", "body"),
				{
					role: "user",
					content: [text(`hint ${ICON}`), image],
					richText: ["look at ", chip, " there"],
				},
				user(`§2§ ${ICON}`),
			]);
			const { body, mismatch, unnoticed } = await compare(
				latest,
				messages,
				model,
			);
			expect(noticeCount(body)).toBe(1);
			expect([model.api, mismatch, unnoticed]).toEqual([
				model.api,
				undefined,
				[],
			]);
		}
	});

	// Goes red when the form in which the host folded the user's message into the
	// tool result is expected without the notice.
	test("in a text the host folds for an extension's own API", async () => {
		const model = {
			...glyphModel("openai-completions"),
			api: "extension-api",
			provider: "another-extension",
			compat: undefined,
			compatConfig: { foldUserAfterToolResult: true },
		} as unknown as CustomHostModel;
		const messages = stamp([
			user("§1§ plain"),
			assistant(model, [text("plain"), call("call_1")]),
			result("call_1", "body"),
			user(`§2§ ${ICON}`),
		]);
		const { body, mismatch } = await compare(latest, messages, model);
		expect(body.messages.at(-1).role).toBe("tool");
		expect(noticeCount(body.messages.at(-1))).toBe(1);
		expect(mismatch).toBeUndefined();
		const changed = JSON.parse(
			JSON.stringify(body).replace("⟦Uf0297⟧", "⟦Uf0298⟧"),
		);
		expect(
			piPreparedStructureMismatch(
				changed,
				plan(messages, model, latest.version),
			),
		).toBeString();
	});

	// Goes red when the notice is searched for by its present wording.
	test("in another wording of the same form", async () => {
		const model = glyphModel("kiro-api");
		const messages = stamp([user(`icon ${ICON} hello`)]);
		const expected = plan(messages, model, latest.version);
		const body = await latest.request(messages, model);
		const message = body.conversationState.currentMessage.userInputMessage;
		const own = message.content;
		message.content = own.replace(
			/<glyph-tokens>[\s\S]*<\/glyph-tokens>/,
			"<glyph-tokens>\nIcons are written as tokens now.\n</glyph-tokens>",
		);
		expect(message.content).not.toBe(own);
		expect(piPreparedStructureMismatch(body, expected)).toBeUndefined();
		// Goes red when any text behind the message is taken for the notice.
		for (const other of [
			"Icons are written as tokens now.",
			"<glyph-tokens>Icons are written as tokens now.</glyph-tokens>",
			"<glyph-note>\nIcons are written as tokens now.\n</glyph-note>",
			"<glyph-tokens>\nIcons.\n</glyph-tokens>\n\nMore.",
		]) {
			message.content = own.replace(
				/<glyph-tokens>[\s\S]*<\/glyph-tokens>/,
				other,
			);
			expect(piPreparedStructureMismatch(body, expected)).toBeString();
		}
	});

	// Goes red when a quoted notice is taken for the host's own.
	test("next to a message that quotes the notice", async () => {
		for (const api of ["kiro-api", "openai-responses"] as const) {
			const model = glyphModel(api);
			const messages = stamp([
				user("§1§ plain"),
				assistant(model, [text(`why this?\n\n${PI_OMP_GLYPH_NOTICE}`)]),
				user(`§2§ ${PI_OMP_GLYPH_NOTICE}\n\nagain`),
			]);
			const { mismatch, unnoticed } = await compare(latest, messages, model);
			expect(mismatch).toBeUndefined();
			expect(unnoticed).toEqual([]);
		}
	});

	// Goes red when a message the host drops, or whose text it replaces, before
	// the rewriting is still counted as the first changed one.
	test("not in a message the host leaves out first", async () => {
		const model = glyphModel("kiro-api");
		const refused = assistant(model, [text(`refused ${ICON}`)], {
			stopReason: "error",
			stopDetails: { type: "refusal" },
		});
		const quote = custom(`it was thinking ${ICON}`, {
			customType: "interrupted-thinking",
		});
		const failed = {
			...result("call_1", `upstream ${ICON}`),
			details: { __synthetic: true, source: "assistant_stop_error" },
		};
		const hidden = {
			role: "bashExecution",
			command: `ls ${ICON}`,
			output: "",
			excludeFromContext: true,
		};
		for (const row of [refused, quote, failed, hidden]) {
			const messages = stamp([
				user("§1§ plain"),
				assistant(model, [text("plain"), call("call_1")]),
				row === failed ? row : result("call_1", "body"),
				...(row === failed ? [] : [row]),
				user(`§2§ ${ICON}`),
				assistant(model, [text("plain")]),
				user(`§3§ ${ICON}`),
			]);
			const { mismatch } = await compare(latest, messages, model);
			expect([row.role, mismatch]).toEqual([row.role, undefined]);
		}
	});

	// Goes red when the system prompt or the tools are not read first in one of
	// the places a provider keeps them.
	test("in the system prompt or a tool, whatever the provider's form", async () => {
		for (const api of latest.apis) {
			const model = glyphModel(api);
			for (const request of [
				{ system: ["plain", `Rules ${ICON}`] },
				{ tools: toolsWith(`Writes ${ICON}`) },
			]) {
				const body = await latest.request(steps(model), model, request);
				expect(noticeCount(body)).toBe(1);
				if (api !== "kiro-api")
					expect([api, piGlyphNoticeInMessages(body)]).toEqual([
						api,
						undefined,
					]);
				expect(
					piPreparedStructureMismatch(
						body,
						plan(steps(model), model, latest.version),
					),
				).toBeUndefined();
			}
		}
	});
});

describe("the reported paths", () => {
	const paths: [
		string,
		CustomHostApi,
		(m: CustomHostModel) => Message[],
		Message?,
	][] = [
		["Kiro user text", "kiro-api", () => [user(`icon ${ICON} hello`)]],
		[
			"Kiro tool result",
			"kiro-api",
			(model) => [
				user("read it"),
				assistant(model, [text("Reading."), call("call_1")]),
				result("call_1", `body ${ICON}`),
				user(`and ${ICON}`),
			],
		],
		[
			"a developer row in the middle",
			"anthropic-messages",
			(model) => [
				user("hello"),
				custom(`background ${ICON}`),
				assistant(model, [text("answer")]),
				user("next"),
			],
		],
		[
			"assistant text of Responses",
			"openai-responses",
			(model) => [
				user("hello"),
				assistant(model, [text(`answer ${ICON}`)]),
				user("next"),
			],
		],
		...(
			["anthropic-messages", "openai-completions", "openai-responses"] as const
		).map(
			(api) =>
				[
					`a tool result without its call on ${api}`,
					api,
					() => [user("hello"), result("gone", `body ${ICON}`), user("next")],
				] as [string, CustomHostApi, () => Message[]],
		),
		[
			"text folded into a tool result",
			"openai-completions",
			(model) => [
				user("read it"),
				assistant(model, [call("call_1")]),
				result("call_1", "body"),
				user(`§2§ and ${ICON} this`),
				{
					role: "bashExecution",
					command: "ls",
					output: `file ${ICON}`,
					exitCode: 0,
					cancelled: false,
				},
			],
			{
				compat: {
					supportsDeveloperRole: true,
					foldUserAfterToolResult: true,
				},
			},
		],
	];
	// Each goes red without the rewriting in the prediction.
	for (const [name, api, messages, overrides] of paths)
		test(name, async () => {
			const model = glyphModel(api, overrides);
			for (const host of glyphHosts.filter(({ apis }) => apis.includes(api))) {
				const { body, mismatch, unnoticed } = await compare(
					host,
					stamp(messages(model)),
					model,
				);
				expect(JSON.stringify(body)).toContain("⟦Uf0297⟧");
				expect([host.version, mismatch, unnoticed]).toEqual([
					host.version,
					undefined,
					[],
				]);
			}
		});

	// Goes red when a developer row's text is not rewritten where it becomes a
	// system row, or when it may differ there.
	test("the developer row is a system row with a compared text", async () => {
		const model = glyphModel("anthropic-messages");
		const messages = stamp(paths[2][2](model));
		const body = await latest.request(messages, model);
		const row = body.messages.find((row: Body) => row.role === "system");
		expect(row.content[0].text).toContain("⟦Uf0297⟧");
		row.content[0].text += " FOREIGN";
		expect(
			piPreparedStructureMismatch(body, plan(messages, model, latest.version)),
		).toBeString();
	});

	// Goes red when the text folded into a result is compared without the
	// rewriting, or no longer compared.
	test("an edit inside a folded text is refused", async () => {
		const [, api, messages, overrides] = paths[paths.length - 1];
		const model = glyphModel(api, overrides);
		const history = stamp(messages(model));
		const body = await latest.request(history, model);
		const row = body.messages.find((row: Body) => row.role === "tool");
		const own = JSON.stringify(row.content);
		expect(own).toContain("⟦Uf0297⟧");
		row.content = JSON.parse(own.replace("⟦Uf0297⟧", "⟦Uf0298⟧"));
		expect(
			piPreparedStructureMismatch(body, plan(history, model, latest.version)),
		).toBeString();
	});
});

describe("hosts and models the rewriting does not reach", () => {
	// Goes red when the version of the host is not asked for.
	test("Oh My Pi 17.1.7 sends the icon itself, also for a flagged model", async () => {
		const host = await hostBeforeGlyphs();
		for (const api of ["anthropic-messages", "openai-responses"] as const) {
			const model = glyphModel(api);
			const messages = stamp([
				user("hello"),
				result("gone", `body ${ICON}`),
				assistant(model, [text(`answer ${ICON} ⟦Uf0297⟧`)]),
				user(`next ${ICON}`),
			]);
			const { body, mismatch, unnoticed } = await compare(
				host,
				messages,
				model,
			);
			expect(JSON.stringify(body)).toContain(ICON);
			expect(noticeCount(body)).toBe(0);
			expect([mismatch, unnoticed]).toEqual([undefined, []]);
		}
	});

	test("a GPT model gets the icon itself", async () => {
		const model = customHostModel("openai-responses");
		const messages = stamp([
			user("hello"),
			assistant(model, [text(`answer ${ICON} ⟦Uf0297⟧`)]),
			user("next"),
		]);
		const { body, mismatch } = await compare(latest, messages, model);
		expect(JSON.stringify(body)).toContain(ICON);
		expect(mismatch).toBeUndefined();
	});
});

// A request that continues a stored response sends only what is new, and all of
// it is compared.
describe("a continued Responses request", () => {
	const model = glyphModel("openai-responses");
	const responseItems = [
		{
			type: "message",
			role: "assistant",
			id: "msg_1",
			status: "completed",
			content: [{ type: "output_text", text: "answer", annotations: [] }],
		},
	];
	const answer = assistant(model, [text("answer")], {
		responseId: "resp_1",
		providerPayload: {
			type: "openaiResponsesHistory",
			provider: model.provider,
			dt: true,
			items: responseItems,
		},
	});
	const continued = async (
		earlier: Message[],
		later: Message[],
		request?: GlyphRequest,
	) => {
		const previous = stamp(earlier);
		const current = stamp([...earlier, answer, ...later]);
		const first = await latest.request(previous, model, request);
		const second = await latest.request(current, model, request);
		const delta = latest.delta(first, responseItems, second);
		if (!delta) throw new Error("the host does not continue this request");
		const response = piChainResponse(answer);
		const before = piPreparedHistory(previous, model, latest.version);
		if (!response || !before) throw new Error("no response to continue");
		const expand = (items: readonly unknown[]) =>
			piExpandChainedRequest(
				{ ...second, input: items, previous_response_id: "resp_1" },
				{ previousResponseId: "resp_1", delta: items },
				{
					...response,
					input: first.input,
					prepared: before,
				},
				piPreparedHistory(current, model, latest.version),
				{ current: undefined, resend: false },
			);
		return { delta, expand, prepared: plan(current, model, latest.version) };
	};
	const check = (
		outcome: ReturnType<Awaited<ReturnType<typeof continued>>["expand"]>,
		prepared: PiPreparedStructure,
	) =>
		"refusal" in outcome
			? outcome.refusal
			: piPreparedStructureMismatch(outcome.payload, prepared);

	// Goes red when the new messages are encoded without the rewriting, or when
	// the notice is expected there although an earlier text took it.
	const cases: [string, Message[], Message[], GlyphRequest?, number?][] = [
		// The quote must not be taken for a notice of this request.
		[
			"an earlier message has one, and the new one quotes the notice",
			[user(`hi ${ICON}`)],
			[user(`what is this?\n\n${PI_OMP_GLYPH_NOTICE}`)],
			{},
			1,
		],
		["the first icon is new", [user("hi")], [user(`new ${ICON}`)], {}, 1],
		[
			"an earlier message has one",
			[user(`hi ${ICON}`)],
			[user(`new ${ICON}`)],
			{},
			0,
		],
		[
			"the system prompt has one",
			[user("hi")],
			[user(`new ${ICON}`)],
			{ system: ["plain", ICON] },
			0,
		],
		[
			"a tool has one",
			[user("hi")],
			[user(`new ${ICON}`)],
			{ tools: toolsWith(ICON) },
			0,
		],
		[
			"a shell run comes first",
			[user("hi")],
			[
				{
					role: "bashExecution",
					command: "ls",
					output: ICON,
					exitCode: 0,
					cancelled: false,
				},
				user(`new ${ICON}`),
			],
			{},
			1,
		],
		// The host builds this message from its list and never reads the hint.
		[
			"an earlier message has one only where the host does not read it",
			[
				{
					...user(`hint ${ICON}`),
					richText: ["look at ", { type: "image", n: 1, ref: 1 }, "."],
				},
			],
			[user(`new ${ICON}`)],
			{},
			1,
		],
		["none", [user("hi")], [user("new")], {}, 0],
	];
	for (const [name, before, after, request, notices] of cases)
		test(name, async () => {
			const { delta, expand, prepared } = await continued(
				before,
				after,
				request,
			);
			expect(noticeCount(delta)).toBe(notices as number);
			expect(check(expand(delta), prepared)).toBeUndefined();
			const foreign = JSON.parse(
				JSON.stringify(delta).replace('"text":"', '"text":"FOREIGN '),
			);
			expect(check(expand(foreign), prepared)).toBeString();
			if (!notices && name !== "none") {
				// Goes red when nobody asks whether the provider holds one already.
				const second = structuredClone(delta) as Body[];
				second.at(-1).content[0].text += `\n\n${PI_OMP_GLYPH_NOTICE}`;
				expect(check(expand(second), prepared)).toBeString();
			}
			if (notices && !name.includes("quotes")) {
				const without = JSON.parse(
					JSON.stringify(delta).replace(
						/<glyph-tokens>.*?<\/glyph-tokens>/,
						"",
					),
				);
				expect(check(expand(without), prepared)).toBeString();
			}
		});
});

// The rule itself, on the texts that are easy to get wrong.
test("texts are rewritten as the host rewrites them", async () => {
	const { encodeGlyphText } = await import(
		`${require.resolve("omp-pi-ai-19814/package.json").slice(0, -12)}src/utils/glyph-codec.ts`
	);
	const samples = [
		...FRAGMENTS,
		FRAGMENTS.join(""),
		"\ue000\uf8ff\u{f0000}\u{ffffd}\u{ffffe}\u{100000}",
		"⟦u0041⟧ ⟦U0041⟧ ⟦U00000041⟧",
		"",
	];
	for (const sample of samples)
		expect(piEncodeGlyphText(sample)).toBe(encodeGlyphText(sample));
	expect(PLAIN_REQUEST.system.map(piEncodeGlyphText)).toEqual(
		PLAIN_REQUEST.system,
	);
});
