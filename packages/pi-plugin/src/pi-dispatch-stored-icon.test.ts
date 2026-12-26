import { afterAll, describe, expect, test } from "bun:test";
import { createRequire } from "node:module";
import { type GlyphHost, glyphHosts, glyphModel } from "./__tests__/glyph-host";
import { guardedRequests } from "./__tests__/guarded-requests";
import { restoreKiroHostEnvironment } from "./__tests__/kiro-host";
import { restoreOmpCustomHostEnvironment } from "./__tests__/omp-custom-host";

// On the Responses APIs Oh My Pi sends the provider's stored copy of a reply in
// place of the reply. It rewrites the icons in the reply, but never in that
// copy, which can hold the icon's token as the model wrote it, or the icon
// itself. The host's own code makes every request here.

afterAll(() => {
	restoreKiroHostEnvironment();
	restoreOmpCustomHostEnvironment();
});

// biome-ignore lint/suspicious/noExplicitAny: foreign wire shape
type Body = any;
type Message = Record<string, unknown>;
type Model = ReturnType<typeof glyphModel>;
/** One text of a reply: in the reply, and in the provider's copy. */
interface Piece {
	own: string;
	stored: string;
	phase?: string;
	/** The assistant-message hook changed the text, so the host dropped its signature. */
	unsigned?: true;
}

const ICON = String.fromCodePoint(0xf0297);
const TOKEN = "⟦Uf0297⟧";
const APIS = [
	"openai-responses",
	"openai-codex-responses",
	"azure-openai-responses",
] as const;
const latest = glyphHosts[glyphHosts.length - 1];
const require = createRequire(import.meta.url);

const text = (value: string) => ({ type: "text", text: value });
const user = (value: string): Message => ({
	role: "user",
	content: [text(value)],
});
const orphan = (value: string): Message => ({
	role: "toolResult",
	toolCallId: "gone",
	toolName: "read",
	content: [text(value)],
	isError: false,
});
const item = (index: number, value: string, phase?: string) => ({
	type: "message",
	role: "assistant",
	id: `msg_${index}`,
	status: "completed",
	...(phase ? { phase } : {}),
	content: [{ type: "output_text", text: value, annotations: [] }],
});
const reply = (model: Model, content: unknown[], items: unknown[]) => ({
	role: "assistant",
	api: model.api,
	provider: model.provider,
	model: model.id,
	stopReason: "stop",
	usage: {},
	content,
	responseId: "resp_1",
	providerPayload: {
		type: "openaiResponsesHistory",
		provider: model.provider,
		dt: true,
		items,
	},
});
const replyOf = (model: Model, ...pieces: Piece[]) =>
	reply(
		model,
		pieces.map(({ own, phase, unsigned }, index) => ({
			...text(own),
			...(unsigned
				? {}
				: {
						textSignature: JSON.stringify({
							v: 1,
							id: `msg_${index}`,
							...(phase ? { phase } : {}),
						}),
					}),
		})),
		pieces.map(({ stored, phase }, index) => item(index, stored, phase)),
	);
const around = (answer: Message, later = "plain") =>
	[
		user("<session-history>\nplain\n</session-history>"),
		user("§1§ go"),
		answer,
		orphan(`orphan ${later}`),
		user("§2§ go on"),
	].map((message, index) => ({ ...message, timestamp: index + 1 }));

/** The request for `messages`, and why the check refuses it, if it does. */
const send = async (
	host: GlyphHost,
	model: Model,
	messages: Message[],
	change: (body: Body) => Body = (body) => body,
) => {
	const session = guardedRequests(host.version, model, messages);
	await session.pass(messages);
	const body = change(await host.request(messages, model));
	const refusal = session.send(body);
	return {
		sent: JSON.stringify(body),
		refusal,
		difference: session.difference,
	};
};
const replaced = (from: string, to: string) => (body: Body) => {
	const before = JSON.stringify(body);
	expect(before).toContain(from);
	return JSON.parse(before.replace(from, to));
};

for (const host of glyphHosts)
	describe(`a stored reply on Oh My Pi ${host.version}`, () => {
		// Goes red when the copy is expected with rewritten icons, or only so.
		// Whichever it holds, no text has the notice: the host puts it behind the
		// reply, which is not sent, and does not put it anywhere else.
		for (const api of APIS)
			test(`${api}: is sent with the icon or with its token`, async () => {
				const model = glyphModel(api);
				for (const stored of [ICON, TOKEN])
					for (const unsigned of [undefined, true] as const)
						for (const later of ["plain", ICON]) {
							const { sent, refusal } = await send(
								host,
								model,
								around(
									replyOf(model, {
										own: `answer ${ICON}`,
										stored: `answer ${stored}`,
										unsigned,
									}),
									later,
								),
							);
							expect(sent).toContain(`"answer ${stored}"`);
							expect(sent).not.toContain("<glyph-tokens>");
							expect([stored, unsigned, later, refusal]).toEqual([
								stored,
								unsigned,
								later,
								undefined,
							]);
						}
			});
	});

describe("a stored reply", () => {
	const model = glyphModel("openai-responses");

	// This plugin takes copied message labels out of a reply, and the host then
	// writes the reply's texts into its copy, which so gets the icons. Goes red
	// like the tests above.
	test("into which the host wrote the cleaned reply is sent", async () => {
		const { syncOpenAIResponsesHistoryTexts } = await import(
			`${require.resolve("omp-pi-ai-19814/package.json").slice(0, -12)}src/utils.ts`
		);
		const answer = replyOf(
			model,
			{ own: `answer ${ICON}`, stored: `§9§ answer ${TOKEN}`, unsigned: true },
			{ own: `more ${ICON}`, stored: `more ${TOKEN}` },
		);
		const providerPayload = syncOpenAIResponsesHistoryTexts(
			answer.providerPayload,
			answer.content.map((block) => (block as { text: string }).text),
		);
		const { sent, refusal } = await send(
			latest,
			model,
			around({ ...answer, providerPayload }),
		);
		expect(sent).toContain(`"answer ${ICON}"`);
		expect(sent).toContain(`"more ${ICON}"`);
		expect(refusal).toBeUndefined();
	});

	// This plugin writes a changed text into its own item only. Goes red when all
	// items of a reply are taken for one kind, or when a phase is left out.
	test("with items of both kinds is sent, each under its own phase", async () => {
		for (const api of APIS) {
			const target = glyphModel(api);
			for (const [first, second] of [
				[ICON, TOKEN],
				[TOKEN, ICON],
			]) {
				const messages = around(
					replyOf(
						target,
						{
							own: `note ${ICON}`,
							stored: `note ${first}`,
							phase: "commentary",
						},
						{
							own: `answer ${ICON}`,
							stored: `answer ${second}`,
							phase: "final_answer",
						},
					),
				);
				const { refusal } = await send(latest, target, messages);
				expect([api, first, refusal]).toEqual([api, first, undefined]);
				const other = await send(
					latest,
					target,
					messages,
					replaced('"phase":"commentary"', '"phase":"final_answer"'),
				);
				expect(other.difference).toBeString();
				expect(other.refusal).toBeUndefined();
			}
		}
	});

	// Goes red when text that only looks like a token is read as the kind with
	// tokens: the reply's own text is escaped then, and equals neither.
	test("that quotes a token is sent", async () => {
		for (const quote of [TOKEN, "⟦E⟧", `${TOKEN} ${ICON}`]) {
			const { refusal } = await send(
				latest,
				model,
				around(
					replyOf(model, { own: `write ${quote}`, stored: `write ${quote}` }),
				),
			);
			expect([quote, refusal]).toEqual([quote, undefined]);
		}
	});

	// The host moves reasoning written inside a reply into blocks of its own and
	// leaves the icons there alone. Goes red when such a block is compared in
	// another form than the item it came from, or when the item's text is
	// expected with rewritten icons.
	test("with reasoning in its text is sent", async () => {
		const thinking = (value: string) => ({ type: "thinking", thinking: value });
		const signed = (index: number, value: string) => ({
			...text(value),
			textSignature: JSON.stringify({ v: 1, id: `msg_${index}` }),
		});
		for (const stored of [ICON, TOKEN]) {
			const replies: [string, unknown[], unknown[]][] = [
				[
					"in front of the text",
					[thinking(`plan ${stored}`), signed(0, `answer ${ICON}`)],
					[item(0, `<think>plan ${stored}</think>answer ${stored}`)],
				],
				[
					"between two texts",
					[
						signed(0, `first ${ICON}`),
						thinking(`plan ${stored}`),
						signed(0, `second ${ICON}`),
					],
					[
						item(
							0,
							`first ${stored}<think>plan ${stored}</think>second ${stored}`,
						),
					],
				],
				[
					"and nothing else",
					[thinking(`plan ${stored}`)],
					[item(0, `<think>plan ${stored}</think>`)],
				],
				[
					"that runs over two items",
					[
						thinking(`plan ${stored}`),
						thinking(`more ${stored}`),
						signed(1, `answer ${ICON}`),
					],
					[
						item(0, `<think>plan ${stored}`),
						item(1, `more ${stored}</think>answer ${stored}`),
					],
				],
			];
			for (const [name, content, items] of replies) {
				const { sent, refusal } = await send(
					latest,
					model,
					around(reply(model, content, items)),
				);
				expect(sent).toContain(`plan ${stored}`);
				expect([stored, name, refusal]).toEqual([stored, name, undefined]);
			}
		}
	});

	// Goes red when a copy passes that is not this reply's.
	test("that no longer matches the reply differs in the exact comparison", async () => {
		const long = `answer ${ICON} with old words`;
		for (const api of APIS) {
			const target = glyphModel(api);
			for (const stored of [ICON, TOKEN])
				for (const unsigned of [undefined, true] as const)
					for (const own of [
						"[dropped §3§]",
						`answer ${ICON}`,
						`answer ${ICON} with old word`,
						"answer with old words",
						`answer ${String.fromCodePoint(0xf0298)} with old words`,
						// The label of another message in front of the text.
						`answer §3§ ${ICON} with old words`,
					]) {
						const { difference } = await send(
							latest,
							target,
							around(
								replyOf(target, {
									own,
									stored: long.replace(ICON, stored),
									unsigned,
								}),
							),
						);
						expect([api, stored, unsigned, own, difference]).toEqual([
							api,
							stored,
							unsigned,
							own,
							expect.any(String),
						]);
					}
		}
	});

	// Goes red when a dropped part is looked for only in the reply.
	test("with a dropped part missing its placeholder is sent if the original text is not proven", async () => {
		const messages = around(
			replyOf(
				model,
				{ own: "[dropped §3§]", stored: "[dropped §3§]" },
				{ own: `answer ${ICON}`, stored: `answer ${ICON}` },
			),
		);
		expect((await send(latest, model, messages)).refusal).toBeUndefined();
		for (const back of [`old words ${ICON}`, `old words ${TOKEN}`]) {
			const { difference, refusal } = await send(
				latest,
				model,
				messages,
				replaced('"text":"[dropped §3§]"', `"text":"${back}"`),
			);
			expect(difference).toBeString();
			expect(refusal).toBeUndefined();
		}
	});

	// Goes red when one of the two forms is accepted for the other, or when the
	// check rewrites what it reads from the request.
	test("is expected as it is stored", async () => {
		for (const [stored, other] of [
			[ICON, "⟦E⟧Uf0297⟧"],
			[ICON, String.fromCodePoint(0xf0298)],
			[TOKEN, "⟦Uf0298⟧"],
		]) {
			const { difference, refusal } = await send(
				latest,
				model,
				around(
					replyOf(model, {
						own: `answer ${ICON}`,
						stored: `answer ${stored}`,
					}),
				),
				replaced(`"answer ${stored}"`, `"answer ${other}"`),
			);
			expect([stored, other, difference, refusal]).toEqual([
				stored,
				other,
				expect.any(String),
				undefined,
			]);
		}
	});

	// A provider that ties its copies to one connection gets none of them after a
	// restart: the host builds each reply from its own text. The system prompt
	// has the notice here, so nothing but the reply itself tells the two forms
	// apart. Goes red when the forms a reply can also have are not handed on.
	test("is sent rebuilt after a restart", async () => {
		const bound = glyphModel("openai-responses", {
			compat: { ...model.compat, connectionBoundNativeHistory: true },
		});
		const messages = around(
			replyOf(bound, { own: `answer ${ICON}`, stored: `answer ${ICON}` }),
		);
		for (const restarted of [undefined, true] as const) {
			const session = guardedRequests(latest.version, bound, messages);
			await session.pass(messages);
			const body = await latest.request(messages, bound, {
				system: [`Rules ${ICON}`],
				restarted,
			});
			expect(JSON.stringify(body)).toContain(
				`"answer ${restarted ? TOKEN : ICON}"`,
			);
			expect(session.send(body)).toBeUndefined();
		}
	});

	// From 19.8.2 the host takes the zero-width space out again when a model
	// repeats a broken tag, but only out of the reply, not out of the copy. With
	// reasoning in the copy the two differ in more than the space, so the copy has
	// to be read as this reply. Goes red when it is not searched for such spaces:
	// nothing else in this chat has one.
	test("that repeats a broken tag is sent", async () => {
		const { restoreReplyText } = await import(
			`${require.resolve("omp-pi-ai-19814/package.json").slice(0, -12)}src/utils/tool-markup-defuse.ts`
		);
		for (const api of APIS) {
			const target = glyphModel(api);
			const written = "the tag <\u200bthink> is";
			const stored = `<think>plan</think>${written}`;
			const answer = reply(
				target,
				[
					{ type: "thinking", thinking: "plan" },
					{
						...text(written),
						textSignature: JSON.stringify({ v: 1, id: "msg_0" }),
					},
				],
				[item(0, stored)],
			);
			restoreReplyText(answer, target);
			expect(answer.content[1]).toMatchObject({ text: "the tag <think> is" });
			const { sent, refusal } = await send(latest, target, around(answer));
			expect(sent).toContain(stored);
			expect([api, refusal]).toEqual([api, undefined]);
		}
	});

	// After a restart the host can build the reply from its own text again. Then
	// it is rewritten and has the notice. Goes red when only the copy is expected.
	test("that is not used is sent as the rewritten reply", async () => {
		const messages = around(
			replyOf(model, { own: `answer ${ICON}`, stored: `answer ${ICON}` }),
			ICON,
		);
		const session = guardedRequests(latest.version, model, messages);
		await session.pass(messages);
		const body = await latest.request(
			messages.map(
				({ providerPayload: _copy, ...message }: Message) => message,
			),
			model,
		);
		expect(JSON.stringify(body)).toContain(
			`answer ${TOKEN}\\n\\n<glyph-tokens>`,
		);
		expect(session.send(body)).toBeUndefined();
	});
});

// Goes red when the reply a continued request builds on is expected with
// rewritten icons only.
describe("a request that continues a stored reply with an icon", () => {
	for (const api of ["openai-responses", "openai-codex-responses"] as const)
		test(api, async () => {
			const model = glyphModel(api);
			const run = async (stored: string, own = `answer ${ICON}`) => {
				const answer = replyOf(model, {
					own: `answer ${ICON}`,
					stored: `answer ${stored}`,
				});
				const served = replyOf(model, { own, stored: `answer ${stored}` });
				const history = (middle: Message) => {
					const [head, first, , , last] = around(middle);
					return [head, first, { ...middle, timestamp: 3 }, last];
				};
				const early = history(answer).slice(0, 2);
				const session = guardedRequests(latest.version, model, history(answer));
				await session.pass(early);
				const before = await latest.request(early, model);
				expect(session.send(before)).toBeUndefined();
				await session.answered(answer);
				await session.pass(history(served));
				const whole = await latest.request(history(served), model);
				const input = latest.delta(before, answer.providerPayload.items, whole);
				if (!input) throw new Error("the host does not continue this request");
				const refusal = session.send({
					...whole,
					input,
					previous_response_id: "resp_1",
				});
				return { refusal, difference: session.difference };
			};
			for (const stored of [ICON, TOKEN]) {
				expect([stored, (await run(stored)).refusal]).toEqual([
					stored,
					undefined,
				]);
				expect((await run(stored, "[dropped §3§]")).refusal).toBeString();
				const shorter = await run(stored, "answer");
				expect(shorter.difference).toBeString();
				expect(shorter.refusal).toBeUndefined();
			}
		});
});
