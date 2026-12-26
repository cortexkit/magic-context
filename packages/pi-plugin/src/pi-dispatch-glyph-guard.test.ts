import { afterAll, describe, expect, test } from "bun:test";
import { createRequire } from "node:module";
import {
	type GlyphRequest,
	glyphHosts,
	glyphModel,
	toolsWith,
} from "./__tests__/glyph-host";
import { guardedRequests } from "./__tests__/guarded-requests";
import {
	kiroHosts,
	kiroModel,
	kiroSession,
	restoreKiroHostEnvironment,
} from "./__tests__/kiro-host";
import {
	type CustomHostApi,
	type CustomHostModel,
	restoreOmpCustomHostEnvironment,
} from "./__tests__/omp-custom-host";

// The request check as Oh My Pi calls it, with requests in which the host
// rewrote icons: the marker of a managed request, the comparison of the
// messages, and rows that another extension adds.

afterAll(() => {
	restoreKiroHostEnvironment();
	restoreOmpCustomHostEnvironment();
});

type Message = Record<string, unknown>;

const ICON = String.fromCodePoint(0xf0297);
const user = (value: string): Message => ({
	role: "user",
	content: [{ type: "text", text: value }],
});
const answer = (model: Record<string, unknown>, value: string): Message => ({
	role: "assistant",
	api: model.api,
	provider: model.provider,
	model: model.id,
	stopReason: "stop",
	usage: {},
	content: [{ type: "text", text: value }],
});
const stamp = (messages: Message[]) =>
	messages.map((message, index) => ({ ...message, timestamp: index + 1 }));

const claude = {
	...kiroModel,
	id: "claude-sonnet-5.6",
	identity: { class: "anthropic" },
	requiresGlyphTokenization: true,
};
/** The three prompts of a live session on Kiro, the second and third with characters the host rewrites. */
const PROMPTS = [
	"control hello",
	`icon ${String.fromCodePoint(0xf0297)} hello`,
	`literal ${String.fromCodePoint(0x27e6)}Uf0297${String.fromCodePoint(0x27e7)} hello`,
];

for (const host of kiroHosts)
	describe(`Kiro on Oh My Pi ${host.version}`, () => {
		// Goes red when the check expects the icons themselves: the second and third
		// prompt are refused, and with an icon in the history every later one.
		test("one session with three prompts is sent", async () => {
			const session = kiroSession(host, claude);
			const history: Message[] = [];
			for (const prompt of [...PROMPTS, PROMPTS[0]]) {
				history.push(user(prompt));
				await session.pass(stamp(history));
				const { payload, sent } = await session.send();
				expect(session.notices).toEqual([]);
				expect(sent).toBe(true);
				expect(JSON.stringify(payload)).not.toContain(ICON);
				history.push(answer(claude, "Hello."));
			}
		});

		// Goes red when the history head of this plugin is left out of the
		// rewriting, or when the check stops reading the text around it.
		test("the plugin's own history holds the first icon", async () => {
			const messages = stamp([
				user(
					`<session-history>\n## 1-4 Prompt line\nThe prompt shows ${ICON} and ⟦Ue0a0⟧.\n</session-history>`,
				),
				user(
					`<session-history-since>\n- memory with ${ICON}\n</session-history-since>`,
				),
				user("§1§ go on"),
				answer(claude, `Done ${ICON}.`),
				user("§2§ thanks"),
			]);
			const session = kiroSession(host, claude);
			await session.pass(messages);
			expect((await session.send()).sent).toBe(true);
			// Changing an icon keeps the history, but differs in the exact comparison.
			expect((await session.send()).sent).toBe(true);
			const { sent, difference } = await session.send({
				payload: ({ conversationState: { history = [] } }) => {
					const [{ userInputMessage: first }] = history;
					first.content = first.content.replace("⟦Uf0297⟧", "⟦Uf0298⟧");
				},
			});
			expect(sent).toBe(true);
			expect(difference).toBeDefined();
			expect(session.notices).toEqual([]);
		});
	});

const require = createRequire(import.meta.url);
const latest = glyphHosts[glyphHosts.length - 1];

describe("the marker of a managed request", () => {
	// Goes red when the first text is searched for in the request with its icon.
	test("is found behind an icon in the first text, which has no tag of ours", async () => {
		for (const api of ["anthropic-messages", "openai-responses"] as const) {
			const model = glyphModel(api);
			const messages = stamp([user(`${ICON} hello`)]);
			const session = guardedRequests(latest.version, model);
			await session.pass(messages);
			expect(
				session.send(await latest.request(messages, model)),
			).toBeUndefined();
		}
	});
});

// The rows with the notice are predicted only when the request is there. Goes
// red when they are read from messages another extension has edited by then.
test("another extension's in-place edit stops only when it puts back removed text", async () => {
	type Block = { type: string; text: string };
	const orphan = (...texts: string[]): Message => ({
		role: "toolResult",
		toolCallId: "gone",
		toolName: "read",
		content: texts.map((text) => ({ type: "text", text })),
		isError: false,
	});
	const edits: [string, Message, (row: Message) => void][] = [
		["nothing", orphan("[dropped]"), () => {}],
		[
			"a block",
			orphan("[dropped]"),
			(row) => {
				(row.content as Block[])[0].text = "removed text";
			},
		],
		[
			"a block next to an icon",
			orphan(ICON, "[dropped]"),
			(row) => {
				(row.content as Block[])[1].text = "removed text";
			},
		],
		[
			"the content",
			orphan("[dropped]"),
			(row) => {
				row.content = orphan("removed text").content;
			},
		],
	];
	const removed =
		`The content of this old tool result was dropped from the conversation. ${ICON} `.repeat(
			8,
		);
	for (const api of ["openai-responses", "anthropic-messages"] as const)
		for (const [name, row, change] of [
			...edits,
			[
				"the original result",
				orphan("[dropped]"),
				(row: Message) => {
					row.content = orphan(removed).content;
				},
			],
		] as typeof edits) {
			const model = glyphModel(api);
			const prepared = stamp([
				user("<session-history>\nplain\n</session-history>"),
				user("§1§ first"),
				structuredClone(row),
				answer(model, "plain answer"),
				user(`§2§ last ${ICON}`),
			]);
			const original = structuredClone(prepared);
			original[2].content = orphan(removed).content;
			const session = guardedRequests(latest.version, model, original);
			const messages = await session.pass(prepared);
			change(messages[2]);
			const refusal = session.send(await latest.request(messages, model));
			expect([api, name, session.difference]).toEqual([
				api,
				name,
				name === "nothing" ? undefined : expect.any(String),
			]);
			expect([api, name, refusal]).toEqual([
				api,
				name,
				name === "the original result" ? expect.any(String) : undefined,
			]);
		}
});

describe("rows another extension adds behind the plugin", () => {
	const history = (model: CustomHostModel) =>
		stamp([
			user("<session-history>\nplain\n</session-history>"),
			user("§1§ first"),
			answer(model, `answer ${ICON}`),
			user("untagged words of ours"),
			answer(model, "second answer"),
			user(`§2§ last ${ICON}`),
		]);
	const run = async (
		api: CustomHostApi,
		insert: (messages: Message[]) => Message[],
		request?: GlyphRequest,
		entries?: Message[],
		readComparison = false,
	) => {
		const model = glyphModel(api);
		const messages = history(model);
		const session = guardedRequests(latest.version, model, entries ?? messages);
		await session.pass(messages);
		const refusal = session.send(
			await latest.request(insert(messages), model, request),
		);
		if (readComparison) {
			expect(refusal).toBeUndefined();
			return session.difference;
		}
		return refusal;
	};
	const at = (index: number, row: Message) => (messages: Message[]) => [
		...messages.slice(0, index),
		{ ...row, timestamp: 99 },
		...messages.slice(index),
	];

	for (const api of ["openai-responses", "anthropic-messages"] as const) {
		// Goes red when the prepared rows are bound by their text with the icon,
		// or when a notice behind the added row is expected behind one of ours.
		test(`${api}: such a row is accepted, wherever its icon stands`, async () => {
			const extra = user(`Hint of another extension ${ICON}`);
			for (const index of [2, 6])
				expect([index, await run(api, at(index, extra))]).toEqual([
					index,
					undefined,
				]);
			expect(
				await run(api, at(2, extra), { tools: toolsWith(`Writes ${ICON}`) }),
			).toBeUndefined();
		});

		// Goes red when a text the host writes is bound without the notice behind
		// it: next to the added row it is then taken for a copy of session content.
		test(`${api}: such a row is accepted next to our own row with the notice`, async () => {
			const model = glyphModel(api);
			for (const row of [
				user(`untagged words of ours ${ICON}`),
				{
					role: "bashExecution",
					command: "ls",
					output: ICON,
					exitCode: 0,
					cancelled: false,
				},
			]) {
				const messages = stamp([
					user("<session-history>\nplain\n</session-history>"),
					user("§1§ first"),
					answer(model, "plain answer"),
					row,
					answer(model, "second answer"),
					user("§2§ last"),
				]);
				const session = guardedRequests(latest.version, model, messages);
				await session.pass(messages);
				const sent = at(4, user("Hint of another extension"))(messages);
				expect([
					row.role,
					session.send(await latest.request(sent, model)),
				]).toEqual([row.role, undefined]);
			}
		});

		// Goes red when session content is recognised only by its text with the
		// icon: the copy would pass as another extension's row.
		test(`${api}: the exact comparison notices a short copy of a session message, with or without the notice`, async () => {
			const old = user(`an old prompt with ${ICON} in it`);
			// The host builds this one from the list, not from the content.
			const rich = {
				...user("not read"),
				richText: [`old ${ICON} at `, { type: "image", n: 1, ref: 1 }, "."],
			};
			for (const row of [old, rich])
				for (const index of [2, 6]) {
					const difference = await run(
						api,
						at(index, row),
						undefined,
						[row],
						true,
					);
					expect(difference).toContain("reason=session-content");
				}
		});
	}
});

// Cursor's request names its messages by the hash of their text.
describe("Cursor", async () => {
	const root = require
		.resolve("omp-pi-ai-19814/package.json")
		.slice(0, -"package.json".length);
	const { buildGrpcRequest } = await import(`${root}src/providers/cursor.ts`);
	const { applyGlyphCodec } = await import(`${root}src/utils/glyph-codec.ts`);
	const model = {
		...claude,
		api: "cursor-agent",
		provider: "cursor",
		id: "claude-sonnet-4.6",
		input: ["text"],
		compat: {},
	};
	const send = async (
		messages: Message[],
		system: string,
		own = messages,
		folder?: string,
	) => {
		const session = guardedRequests(latest.version, model, [], folder);
		await session.pass(own);
		let refusal: string | undefined = "no request";
		const converted = { messages, systemPrompt: [system] };
		const { context } = applyGlyphCodec(
			folder
				? latest
						.reminders()
						.transform(converted, new Date().toLocaleDateString("sv"), folder)
				: converted,
		);
		await buildGrpcRequest(
			model,
			context,
			{
				onPayload: async (payload: unknown) => {
					refusal = session.send(payload);
				},
			},
			{ conversationId: "fixture", blobStore: new Map() },
		).catch(() => undefined);
		return refusal;
	};
	const head = (value: string) =>
		stamp([
			user(`<session-history>\n${value}\n</session-history>`),
			user("active user"),
		]);

	// Goes red when the head is hashed with its icon, or only without the notice
	// or only with it.
	test("the history head holds the first icon, or the system prompt does", async () => {
		expect(await send(head("plain"), "plain")).toBeUndefined();
		expect(await send(head(`shows ${ICON}`), "plain")).toBeUndefined();
		expect(await send(head(`shows ${ICON}`), `Rules ${ICON}`)).toBeUndefined();
		expect(
			await send(head(`shows ${ICON}`), "plain", head("shows another")),
		).toContain("Cursor root hash did not match");
	});

	// The host breaks no tags for Cursor. Goes red when the marker of a managed
	// request is looked for in these texts without their zero-width spaces.
	test("a first text with a zero-width space in it is found", async () => {
		const messages = stamp([
			user("<\u200bthink> is a tag"),
			user("active user"),
		]);
		expect(await send(messages, "plain")).toBeUndefined();
	});

	// The reminder stands in front of the head, so it takes the notice. Goes red
	// when only the head is expected with it.
	test("the name of the project folder holds the first icon", async () => {
		for (const value of ["plain", `shows ${ICON}`])
			for (const system of ["plain", `Rules ${ICON}`])
				expect([
					value,
					system,
					await send(head(value), system, undefined, `/work/${ICON} app`),
				]).toEqual([value, system, undefined]);
	});
});
