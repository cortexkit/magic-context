import { afterAll, describe, expect, test } from "bun:test";
import { glyphHosts, glyphModel } from "./__tests__/glyph-host";
import { guardedRequests } from "./__tests__/guarded-requests";
import { restoreKiroHostEnvironment } from "./__tests__/kiro-host";
import {
	type CustomHostApi,
	restoreOmpCustomHostEnvironment,
} from "./__tests__/omp-custom-host";
import { PI_OMP_GLYPH_NOTICE } from "./pi-dispatch-glyph";

// Oh My Pi names the session's folder in a reminder that it adds to a request
// after the context hook: in front of the first user message, and in a row of
// its own when the date or the folder changes while the agent works. It then
// rewrites the reminder like any other text. The host's own code adds the
// reminder and makes every request here.

afterAll(() => {
	restoreKiroHostEnvironment();
	restoreOmpCustomHostEnvironment();
});

// biome-ignore lint/suspicious/noExplicitAny: foreign wire shape
type Body = any;
type Message = Record<string, unknown>;
type Model = Record<string, unknown>;

const ICON = String.fromCodePoint(0xf0297);
const SPACE = "\u200b";
const FOLDERS = {
	plain: "/work/app",
	icon: `/work/${ICON} app`,
	space: `/work/a${SPACE}b`,
};
const latest = glyphHosts[glyphHosts.length - 1];
const rows = (body: Body): Body[] =>
	body.messages ?? body.input ?? body.contents ?? [];
const notices = (body: Body) =>
	JSON.stringify(body).split("<glyph-tokens>").length - 1;

const text = (value: string) => ({ type: "text", text: value });
const user = (value: string): Message => ({
	role: "user",
	content: [text(value)],
});
const step = (model: Model, id: string, value: string): Message[] => [
	{
		role: "assistant",
		api: model.api,
		provider: model.provider,
		model: model.id,
		stopReason: "toolUse",
		usage: {},
		content: [
			{
				...text(value),
				textSignature: JSON.stringify({ v: 1, id: `msg_${id}` }),
			},
			{ type: "toolCall", id: `${id}|fc_${id}`, name: "read", arguments: {} },
		],
		responseId: `resp_${id}`,
		providerPayload: {
			type: "openaiResponsesHistory",
			provider: model.provider,
			dt: true,
			items: items(id, value),
		},
	},
	{
		role: "toolResult",
		toolCallId: `${id}|fc_${id}`,
		toolName: "read",
		content: [text("body")],
		isError: false,
	},
];
/** The reply as the provider stores it, with tokens where the model wrote icons. */
const items = (id: string, value: string) => [
	{
		type: "message",
		role: "assistant",
		id: `msg_${id}`,
		status: "completed",
		content: [
			{
				type: "output_text",
				text: value.replaceAll(ICON, "⟦Uf0297⟧"),
				annotations: [],
			},
		],
	},
	{
		type: "function_call",
		id: `fc_${id}`,
		call_id: id,
		name: "read",
		arguments: "{}",
		status: "completed",
	},
];

/**
 * Two requests of one turn, between which midnight passes, so that the second
 * holds a reminder in a row of its own. `named` is the folder that reminder
 * names, and `moved` the one the session is in by then. With `third` there is
 * one more request, with that answer behind the reminder.
 */
const twoRequests = async (
	api: CustomHostApi,
	folder: string,
	{
		first = "plain",
		second = "plain",
		moved = folder,
		named = moved,
		continues = false,
		third,
		quote,
		model: overrides,
	}: {
		first?: string;
		second?: string;
		moved?: string;
		named?: string;
		continues?: boolean;
		third?: string;
		/** A message between the two answers. */
		quote?: Message;
		model?: Message;
	} = {},
) => {
	const model = glyphModel(api, overrides);
	const history = [
		user("<session-history>\nplain\n</session-history>"),
		user("§1§ go"),
		...(quote ? [quote] : []),
		...step(model, "call_1", first),
		...step(model, "call_2", second),
	].map((message, index) => ({ ...message, timestamp: index + 1 }));
	const injector = latest.reminders();
	const remind = (date: string, cwd: string) => ({
		remind: (context: Body) => injector.transform(context, date, cwd),
	});
	const session = guardedRequests(latest.version, model, history, folder);
	const early = history.slice(0, -2);
	await session.pass(early);
	const before = await latest.request(
		early,
		model,
		remind("2026-01-01", folder),
	);
	const refusals = [session.send(before)];
	const differences = [session.difference];
	await session.answered(history[early.length]);
	session.move(moved);
	await session.pass(history);
	const whole = await latest.request(
		history,
		model,
		remind("2026-01-02", named),
	);
	let after = whole;
	if (continues) {
		const input = latest.delta(before, items("call_2", second), whole);
		if (!input) throw new Error("the host does not continue this request");
		after = { ...whole, input, previous_response_id: "resp_call_2" };
	}
	refusals.push(session.send(after));
	differences.push(session.difference);
	if (third !== undefined) {
		const later = [
			...history,
			...step(model, "call_3", third).map((message, index) => ({
				...message,
				timestamp: history.length + index + 1,
			})),
		];
		await session.pass(later);
		const last = await latest.request(
			later,
			model,
			remind("2026-01-02", named),
		);
		refusals.push(session.send(last));
		differences.push(session.difference);
	}
	return { before, after, refusals, differences };
};
const CHAINED = ["openai-responses", "openai-codex-responses"] as const;

describe("a project folder whose name the host rewrites", () => {
	// Goes red when the reminder is compared with the folder's own name, for an
	// icon as for a zero-width space, or when the notice that stands behind the
	// reminder is expected behind a message.
	for (const api of latest.apis)
		test(`${api}: its reminders are sent`, async () => {
			for (const [name, folder] of Object.entries(FOLDERS))
				for (const [first, second] of [
					["plain", "plain"],
					[`answer ${ICON}`, "plain"],
					["plain", `answer ${ICON}`],
				]) {
					const { after, refusals } = await twoRequests(api, folder, {
						first,
						second,
					});
					expect(JSON.stringify(after).split("Today: ")).toHaveLength(3);
					expect([name, first, second, refusals]).toEqual([
						name,
						first,
						second,
						[undefined, undefined],
					]);
				}
		});

	// Goes red when the reminder of a continued request is written with the
	// folder's name in another form than the request has it in.
	for (const api of CHAINED)
		test(`${api}: its reminder is sent in a continued request`, async () => {
			for (const [name, folder] of Object.entries(FOLDERS))
				for (const first of ["plain", `answer ${ICON}`]) {
					const { after, refusals } = await twoRequests(api, folder, {
						first,
						continues: true,
					});
					expect(rows(after)).toHaveLength(2);
					expect([name, first, refusals]).toEqual([
						name,
						first,
						[undefined, undefined],
					]);
				}
		});

	// Goes red when a reminder with the notice behind it is not recognised.
	test("the session moves there, and the reminder is the first text with an icon", async () => {
		for (const [api, continues] of [
			...latest.apis.map((api) => [api, false] as const),
			...CHAINED.map((api) => [api, true] as const),
		]) {
			const { before, after, refusals } = await twoRequests(
				api,
				FOLDERS.plain,
				{ moved: FOLDERS.icon, continues, third: `answer ${ICON}` },
			);
			expect([notices(before), notices(after)]).toEqual([0, 1]);
			expect([api, continues, refusals]).toEqual([
				api,
				continues,
				[undefined, undefined, undefined],
			]);
		}
	});
});

// An extension's message can quote both. Goes red when that is taken for the
// host's own reminder, which has the notice only when it names an icon: the
// message would be left out of the comparison together with the real reminder.
test("a message that quotes the reminder and the notice is not a reminder", async () => {
	const quote: Message = {
		role: "custom",
		customType: "notice",
		content: `<system-reminder>\nToday: 2025-12-31; current working directory: '${FOLDERS.plain}'. Do not repeat this information in your reply.\n</system-reminder>\n\n${PI_OMP_GLYPH_NOTICE}`,
		display: true,
		attribution: "agent",
	};
	for (const api of latest.apis) {
		const { refusals } = await twoRequests(api, FOLDERS.plain, {
			quote,
			model: { requiresGlyphTokenization: undefined },
		});
		expect([api, refusals]).toEqual([api, [undefined, undefined]]);
	}
});

// Goes red when the structure that expects the notice behind a message does not
// know the session's folder: a reminder with any folder would pass.
test("the exact comparison notices that a reminder names another folder, also next to an icon notice", async () => {
	for (const api of latest.apis) {
		// The rows Oh My Pi adds to a Kiro request are not compared.
		if (api === "kiro-api") continue;
		for (const second of ["plain", `answer ${ICON}`])
			for (const folder of Object.values(FOLDERS)) {
				const { differences } = await twoRequests(api, folder, {
					second,
					named: "/work/other",
				});
				expect([api, second, folder, differences]).toEqual([
					api,
					second,
					folder,
					[undefined, expect.any(String)],
				]);
			}
	}
	for (const api of CHAINED) {
		const { differences } = await twoRequests(api, FOLDERS.icon, {
			named: "/work/other",
			continues: true,
		});
		expect(differences).toEqual([undefined, expect.any(String)]);
	}
});
