// A tool result that is only a `<system-reminder>` is something the model must
// read, so it is sent whole on every pass, as on OpenCode. Releases up to
// 0.49.155 sent it without its text and saved nothing about it. A session they
// wrote keeps those bytes until a pass that rebuilds the cached prefix anyway.
import { afterEach, describe, expect, spyOn, test } from "bun:test";
import {
	getPiContentDecisions,
	readToolReminderCutoff,
} from "@magic-context/core/features/magic-context/pi-content-decisions";
import { getTagsBySession } from "@magic-context/core/features/magic-context/storage";
import { getEmergencyInputSample } from "@magic-context/core/features/magic-context/storage-meta-persisted";
import { saveNativeToolInputs } from "@magic-context/core/features/magic-context/storage-native-replay";
import { readUnservedRewrite } from "@magic-context/core/features/magic-context/storage-unserved-rewrite";
import { dropSlot } from "@magic-context/core/hooks/magic-context/lkg-slot";
import * as logger from "@magic-context/core/shared/logger";
import {
	argsOf,
	codex,
	fixture,
	type Message,
	type Model,
	nativeItem,
	opus,
	resultOf,
	router,
	runCleanups,
} from "./__tests__/kept-call-fixture";
import { applyNativeToolInputReplayPi } from "./native-replay-state-pi";
import { assistantMessage, heavyReasoningUsage } from "./test-utils.test";

afterEach(runCleanups);

const REMINDER =
	"<system-reminder>\nThe file is empty. Do not read it again.\n</system-reminder>";
const SIGNED = "SIGNED REASONING";
let clock = Date.now() - 1_000_000;
const t = () => clock++;

const user = (text: string): Message => ({
	role: "user",
	timestamp: t(),
	content: [{ type: "text", text }],
});
const assistant = (model: Model, content: Message[], extra: Message = {}) =>
	assistantMessage("", t(), {
		api: model.api,
		provider: model.provider,
		model: model.id,
		content,
		...extra,
	} as never) as Message;
const say = (model: Model, text: string) =>
	assistant(model, [{ type: "text", text }]);
function toolArc(model: Model, id: string, ...blocks: string[]): Message[] {
	return [
		assistant(
			model,
			[{ type: "toolCall", id, name: "read", arguments: { path: `${id}.ts` } }],
			{ stopReason: "toolUse" },
		),
		{
			role: "toolResult",
			toolCallId: id,
			toolName: "read",
			content: blocks.map((text) => ({ type: "text", text })),
			isError: false,
			timestamp: t(),
		},
	];
}
const signedReply = () =>
	assistant(
		opus,
		[
			{ type: "thinking", thinking: SIGNED, thinkingSignature: "sig" },
			{ type: "text", text: "answer" },
		],
		{ usage: heavyReasoningUsage() },
	);

type Fixture = ReturnType<typeof fixture>;
const textsOf = (messages: Message[], id: string) =>
	(resultOf(messages, id) as { text: string }[] | undefined)?.map(
		(block) => block.text,
	);
const whole = (f: Fixture, id: string, text = REMINDER) => [
	`§${f.tag(id).tagNumber}§ ${text}`,
];
const emptied = (f: Fixture, id: string) => [`§${f.tag(id).tagNumber}§`];
const replaced = (label: string) => ({ __magic_context_replacement__: label });
const permitted = (f: Fixture) => f.permitted();
const cutoffOf = (f: Fixture, session: string) =>
	readToolReminderCutoff(getPiContentDecisions(f.db, session));

/**
 * `messages` as a release up to 0.49.155 sent them: the label alone stands in
 * for every text of these results and for the arguments of their calls.
 */
function asOldRelease(f: Fixture, messages: Message[], ids: string[]) {
	const sent = structuredClone(messages);
	for (const id of ids) {
		const [label] = emptied(f, id);
		for (const block of resultOf(sent, id) as { text: string }[])
			block.text = label as string;
		for (const message of sent)
			for (const part of Array.isArray(message.content)
				? (message.content as Message[])
				: [])
				if (part.type === "toolCall" && part.id === id)
					part.arguments = replaced(label as string);
	}
	return sent;
}

/**
 * Turn the session into one an old release wrote and served: the same rows
 * without the cutoff records, which that release never wrote. Returns the
 * request that release sent last.
 */
async function writtenByOldRelease(
	f: Fixture,
	session: string,
	messages: Message[],
	ids: string[],
	/** How many messages the first request carried; the signed reply came later. */
	first = messages.length,
) {
	await f.pass(0, messages.slice(0, first));
	const last = await f.pass(0, messages);
	const { decisions } = f.db
		.prepare(
			"SELECT merged_reasoning_stripped_ids AS decisions FROM session_meta WHERE session_id = ?",
		)
		.get(session) as { decisions: string };
	const left = (JSON.parse(decisions) as string[]).filter(
		(entry) => !entry.includes("tool-reminder-cutoff"),
	);
	f.db
		.prepare(
			"UPDATE session_meta SET merged_reasoning_stripped_ids = ? WHERE session_id = ?",
		)
		.run(left.length ? JSON.stringify(left) : null, session);
	expect(cutoffOf(f, session)).toBeUndefined();
	dropSlot(session, "the old release's saved request held other bytes");
	f.restart();
	return asOldRelease(f, last, ids);
}

for (const omp of [false, true]) {
	const host = omp ? "Oh My Pi" : "Pi";
	const key = omp ? "omp" : "pi";

	describe(`reminder-only tool results on ${host}`, () => {
		test("whole on the first request, a cached one, a recent and an old rebuild", async () => {
			const session = `reminder-phases-${key}`;
			const history = [
				user("read it"),
				...toolArc(router, "only", REMINDER),
				...toolArc(router, "mixed", `body\n${REMINDER}`),
			];
			const f = fixture(session, history, router, { heuristics: {} }, omp);
			const expectWhole = (messages: Message[]) => {
				expect(textsOf(messages, "only")).toEqual(whole(f, "only"));
				expect(textsOf(messages, "mixed")).toEqual(
					whole(f, "mixed", `body\n${REMINDER}`),
				);
			};
			const first = await f.pass(0);
			expectWhole(first);
			const cached = await f.pass(0);
			expect(permitted(f)).toBe(false);
			expect(cached).toEqual(first);
			await f.flush();
			const recent = await f.pass(0);
			expect(permitted(f)).toBe(true);
			expectWhole(recent);
			const later = [...history, say(router, "done"), user("go on")];
			await f.pass(0, later);
			await f.flush();
			const old = await f.pass(0, later);
			expect(permitted(f)).toBe(true);
			expectWhole(old);
			expect(getTagsBySession(f.db, session).map((tag) => tag.status)).toEqual(
				getTagsBySession(f.db, session).map(() => "active"),
			);
		});

		test("old reminders in user and assistant text still go on a later rebuild", async () => {
			const session = `reminder-text-${key}`;
			const history = [
				user(`keep this\n${REMINDER}`),
				say(router, `and this\n${REMINDER}`),
				...toolArc(router, "only", REMINDER),
				say(router, "done"),
				user("go on"),
			];
			const f = fixture(session, history, router, { heuristics: {} }, omp);
			await f.pass(0);
			await f.flush();
			const rebuilt = await f.pass(0);
			expect(textsOf(rebuilt, "only")).toEqual(whole(f, "only"));
			const others = JSON.stringify(
				rebuilt.filter((message) => message.toolCallId !== "only"),
			);
			expect(others).toContain("keep this");
			expect(others).toContain("and this");
			expect(others).not.toContain("system-reminder");
			expect(await f.pass(0)).toEqual(rebuilt);
		});

		test("a session an old release wrote: unchanged without a rebuild, whole after one", async () => {
			const session = `reminder-upgrade-${key}`;
			const history = [
				user("read it"),
				...toolArc(router, "old", REMINDER),
				// Two blocks: the old release overwrote the real output as well.
				...toolArc(router, "blocks", REMINDER, "real output"),
				say(router, "done"),
				user("go on"),
			];
			const f = fixture(session, history, router, {}, omp);
			const sent = await writtenByOldRelease(f, session, history, [
				"old",
				"blocks",
			]);
			const highest = Math.max(
				...getTagsBySession(f.db, session).map((tag) => tag.tagNumber),
			);
			for (let pass = 0; pass < 2; pass++) {
				const cached = await f.pass(0);
				expect(permitted(f)).toBe(false);
				expect(JSON.stringify(cached)).toBe(JSON.stringify(sent));
				expect(cutoffOf(f, session)).toBe(highest);
			}
			// A result this release sees first was never sent without its text.
			const longer = [...history, ...toolArc(router, "new", REMINDER)];
			const appended = await f.pass(0, longer);
			expect(permitted(f)).toBe(false);
			expect(JSON.stringify(appended.slice(0, sent.length))).toBe(
				JSON.stringify(sent),
			);
			expect(textsOf(appended, "new")).toEqual(whole(f, "new"));
			f.restart();
			expect(await f.pass(0, longer)).toEqual(appended);

			await f.flush();
			const rebuilt = await f.pass(0, longer);
			expect(permitted(f)).toBe(true);
			expect(textsOf(rebuilt, "old")).toEqual(whole(f, "old"));
			expect(argsOf(rebuilt, "old")).toEqual({ path: "old.ts" });
			expect(argsOf(rebuilt, "blocks")).toEqual({ path: "blocks.ts" });
			expect(textsOf(rebuilt, "blocks")).toEqual([
				...whole(f, "blocks"),
				...whole(f, "blocks", "real output"),
			]);
			expect(cutoffOf(f, session)).toBe(0);
			f.restart();
			const after = await f.pass(0, longer);
			expect(permitted(f)).toBe(false);
			expect(after).toEqual(rebuilt);
		});

		test("the first request after the update already carries a new result: only the older one stays as sent", async () => {
			const session = `reminder-first-${key}`;
			const history = [
				user("read it"),
				...toolArc(router, "old", REMINDER),
				say(router, "done"),
				user("go on"),
			];
			const f = fixture(session, history, router, {}, omp);
			const sent = await writtenByOldRelease(f, session, history, ["old"]);
			const longer = [...history, ...toolArc(router, "new", REMINDER)];
			const first = await f.pass(0, longer);
			expect(permitted(f)).toBe(false);
			expect(JSON.stringify(first.slice(0, sent.length))).toBe(
				JSON.stringify(sent),
			);
			expect(textsOf(first, "new")).toEqual(whole(f, "new"));
			expect(await f.pass(0, longer)).toEqual(first);
		});

		test("a store that refuses the record keeps the sent bytes until it accepts", async () => {
			const session = `reminder-busy-${key}`;
			const history = [
				user("read it"),
				...toolArc(router, "old", REMINDER),
				say(router, "done"),
				user("go on"),
			];
			const f = fixture(session, history, router, {}, omp);
			const sent = await writtenByOldRelease(f, session, history, ["old"]);
			// Nothing can be saved yet: a new result is sent as the next pass would
			// derive it from the store alone.
			f.db.exec(`CREATE TRIGGER refuse_all BEFORE UPDATE OF merged_reasoning_stripped_ids ON session_meta
				BEGIN SELECT RAISE(ABORT, 'database is locked'); END`);
			const longer = [...history, ...toolArc(router, "new", REMINDER)];
			const unsaved = await f.pass(0, longer);
			expect(textsOf(unsaved, "new")).toEqual(emptied(f, "new"));
			expect(cutoffOf(f, session)).toBeUndefined();
			f.db.exec("DROP TRIGGER refuse_all");
			expect(await f.pass(0, longer)).toEqual(unsaved);
			const saved = cutoffOf(f, session);
			expect(saved).toBeGreaterThan(0);
			f.db.exec(`CREATE TRIGGER refuse_cutoff BEFORE UPDATE OF merged_reasoning_stripped_ids ON session_meta
				WHEN instr(NEW.merged_reasoning_stripped_ids, 'tool-reminder-cutoff\\",\\"0') > 0
				BEGIN SELECT RAISE(ABORT, 'database is locked'); END`);
			await f.flush();
			const refused = await f.pass(0, longer);
			expect(permitted(f)).toBe(true);
			expect(textsOf(refused, "old")).toEqual(textsOf(sent, "old"));
			expect(cutoffOf(f, session)).toBe(saved);
			f.db.exec("DROP TRIGGER refuse_cutoff");
			await f.flush();
			const accepted = await f.pass(0, longer);
			expect(textsOf(accepted, "old")).toEqual(whole(f, "old"));
			expect(textsOf(accepted, "new")).toEqual(whole(f, "new"));
		});

		for (const outcome of ["refused", "replayed"] as const)
			test(`the text's return is saved but the request is ${outcome}: the next pass sends it, without the older signed thinking`, async () => {
				const session = `reminder-${outcome}-${key}`;
				const history = [
					user("read it"),
					...toolArc(opus, "old", REMINDER),
					signedReply(),
					user("go on"),
				];
				const f = fixture(session, history, opus, {}, omp);
				await writtenByOldRelease(f, session, history, ["old"], 3);
				const sent = await f.pass(0);
				expect(textsOf(sent, "old")).toEqual(emptied(f, "old"));
				expect(JSON.stringify(sent)).toContain(SIGNED);

				if (outcome === "refused") dropSlot(session, "nothing to replay");
				f.failNextAfterPipeline();
				if (outcome === "refused")
					await expect(f.pass(90)).rejects.toThrow("forced failure");
				// The last good request goes out again exactly as it was sent.
				else
					expect(JSON.stringify(await f.pass(90))).toBe(JSON.stringify(sent));
				expect(cutoffOf(f, session)).toBe(0);
				expect(readUnservedRewrite(f.db, session).owed).toBe(true);

				const next = await f.pass(0);
				expect(permitted(f)).toBe(true);
				expect(textsOf(next, "old")).toEqual(whole(f, "old"));
				expect(JSON.stringify(next)).not.toContain(SIGNED);
				expect(readUnservedRewrite(f.db, session).owed).toBe(false);
				expect(JSON.stringify(await f.pass(0))).toBe(JSON.stringify(next));
				expect(permitted(f)).toBe(false);
			});

		test("a rebuild whose only change is the returned text removes the signed thinking behind it", async () => {
			const session = `reminder-signed-${key}`;
			const history = [
				user("read it"),
				...toolArc(opus, "old", REMINDER),
				signedReply(),
				user("go on"),
			];
			const f = fixture(session, history, opus, {}, omp);
			await writtenByOldRelease(f, session, history, ["old"], 3);
			expect(JSON.stringify(await f.pass(0))).toContain(SIGNED);
			const rebuilt = await f.pass(90);
			expect(textsOf(rebuilt, "old")).toEqual(whole(f, "old"));
			expect(JSON.stringify(rebuilt)).not.toContain(SIGNED);
			// The pass reclaimed nothing, so the emergency drop is still available.
			expect(getEmergencyInputSample(f.db, session)).toBe(0);
		});

		test("a result that was always sent whole is no change in front of signed thinking", async () => {
			const session = `reminder-unchanged-${key}`;
			const history = [
				user("read it"),
				...toolArc(opus, "only", REMINDER),
				signedReply(),
				user("go on"),
			];
			const f = fixture(session, history, opus, {}, omp);
			await f.pass(0, history.slice(0, 3));
			const sent = await f.pass(0);
			expect(textsOf(sent, "only")).toEqual(whole(f, "only"));
			const rebuilt = await f.pass(90);
			expect(permitted(f)).toBe(true);
			expect(textsOf(rebuilt, "only")).toEqual(whole(f, "only"));
			expect(JSON.stringify(rebuilt)).toContain(SIGNED);
		});

		test("signed thinking that is still held keeps the sent bytes in front of it", async () => {
			const session = `reminder-held-${key}`;
			const step = signedReply();
			step.stopReason = "toolUse";
			step.content = [
				{ type: "thinking", thinking: SIGNED, thinkingSignature: "sig" },
				{ type: "toolCall", id: "open", name: "bash", arguments: { c: "ls" } },
			];
			const history = [
				user("read it"),
				...toolArc(opus, "old", REMINDER),
				step,
				{
					role: "toolResult",
					toolCallId: "open",
					toolName: "bash",
					content: [{ type: "text", text: "a.ts" }],
					isError: false,
					timestamp: t(),
				},
			];
			const f = fixture(session, history, opus, {}, omp);
			await writtenByOldRelease(f, session, history, ["old"], 3);
			const sent = await f.pass(0);
			// The injected history messages are rendered again with the same bytes,
			// so this pass may rebuild although its signed thinking stays.
			f.forceFold();
			const held = await f.pass(0);
			expect(permitted(f)).toBe(true);
			expect(JSON.stringify(held)).toContain(SIGNED);
			expect(textsOf(held, "old")).toEqual(textsOf(sent, "old"));
			expect(cutoffOf(f, session)).toBeGreaterThan(0);
		});
	});
}

test("an Oh My Pi side turn doesn't settle the session's sent results", async () => {
	const session = "reminder-side-turn";
	const history = [
		user("read it"),
		...toolArc(router, "old", REMINDER),
		say(router, "done"),
		user("go on"),
	];
	const f = fixture(session, history, router, {}, true);
	await writtenByOldRelease(f, session, history, ["old"]);
	await f.pass(0);
	const saved = cutoffOf(f, session);
	await f.flush();
	const side = await f.pass(0, [
		...history,
		{
			role: "developer",
			attribution: "agent",
			content:
				"<system-reminder>\nEphemeral side-channel turn; reuses current conversation context.\nTool catalog attached only to keep prompt cache warm; tools NOT available this turn.\nDo NOT emit tool calls; reply plain text only. Tool calls discarded without execution.\n</system-reminder>",
			timestamp: t(),
		},
		{ ...user("a quick side question"), attribution: "agent" },
	]);
	expect(permitted(f)).toBe(true);
	expect(textsOf(side, "old")).toEqual(emptied(f, "old"));
	expect(cutoffOf(f, session)).toBe(saved);
});

describe("Codex turns with stored native items on Oh My Pi", () => {
	const reasoning = (id: string) => ({
		type: "reasoning",
		id,
		summary: [],
		encrypted_content: `opaque-${id}`,
	});
	/** A completed Codex reply as the host stores it. */
	const reply = (id: string, text: string, call?: string): Message => {
		const items = [
			reasoning(`rs_${id}`),
			{
				type: "message",
				role: "assistant",
				id: `msg_${id}`,
				phase: call ? "commentary" : "final_answer",
				status: "completed",
				content: [{ type: "output_text", text, annotations: [] }],
			},
			...(call
				? [
						{
							type: "function_call",
							id: `fc_${call}`,
							call_id: call,
							name: "read",
							arguments: JSON.stringify({ path: "a.ts" }),
						},
					]
				: []),
		];
		return assistant(
			codex,
			[
				{
					type: "thinking",
					thinking: "",
					thinkingSignature: JSON.stringify(reasoning(`rs_${id}`)),
				},
				{
					type: "text",
					text,
					textSignature: JSON.stringify({
						v: 1,
						id: `msg_${id}`,
						phase: call ? "commentary" : "final_answer",
					}),
				},
				...(call
					? [
							{
								type: "toolCall",
								id: `${call}|fc_${call}`,
								name: "read",
								arguments: { path: "a.ts" },
							},
						]
					: []),
			],
			{
				stopReason: call ? "toolUse" : "stop",
				responseId: id,
				providerPayload: {
					type: "openaiResponsesHistory",
					provider: codex.provider,
					dt: true,
					items,
				},
			},
		);
	};
	const result = (call: string, text: string): Message => ({
		role: "toolResult",
		toolCallId: `${call}|fc_${call}`,
		toolName: "read",
		content: [{ type: "text", text }],
		isError: false,
		timestamp: t(),
	});
	const nativeArguments = (messages: Message[], call: string) =>
		nativeItem(messages, call)?.arguments;

	const sanitized = (items: Message[]) =>
		items.map(({ id: _id, status: _status, ...item }) => item);
	/** The full input Oh My Pi builds from prepared messages. */
	const inputOf = (messages: Message[]): Message[] =>
		messages.flatMap((message) => {
			if (message.role === "assistant")
				return sanitized(
					(message.providerPayload as { items: Message[] }).items,
				);
			const text = (message.content as { text: string }[])[0]?.text;
			return message.role === "toolResult"
				? [
						{
							type: "function_call_output",
							call_id: String(message.toolCallId).split("|")[0],
							output: text,
						},
					]
				: [{ role: "user", content: [{ type: "input_text", text }] }];
		});
	/**
	 * What Oh My Pi sends over the WebSocket: only the items appended after the
	 * previous request and its response, or the full input when any earlier item
	 * differs (buildResponsesDeltaInput in @oh-my-pi/pi-ai, the same from 18.12.3
	 * to 19.8.9).
	 */
	const frameFor = (
		previous: { input: Message[]; response: Message } | undefined,
		input: Message[],
	) => {
		const body = {
			type: "response.create",
			model: codex.id,
			instructions: "complete synthetic system",
			stream: true,
		};
		const held = previous && [
			...previous.input,
			...sanitized(
				(previous.response.providerPayload as { items: Message[] }).items,
			),
		];
		const extended =
			held &&
			input.length > held.length &&
			JSON.stringify(input.slice(0, held.length)) === JSON.stringify(held);
		return extended
			? {
					...body,
					input: input.slice(held.length),
					previous_response_id: previous.response.responseId,
				}
			: { ...body, input };
	};
	const send = async (f: Fixture, payload: unknown) => {
		const answer = await f.emit("before_provider_request", { payload });
		// A refusal comes back as a payload that throws when it is serialized.
		return JSON.stringify(answer ?? payload);
	};

	/** A session an old release wrote: one emptied pair, its arguments saved. */
	async function oldSession(session: string) {
		const history = [
			user("read it"),
			reply("resp_1", "checking", "call_1"),
			result("call_1", REMINDER),
		];
		const id = "call_1|fc_call_1";
		const f = fixture(session, history, codex, {}, true);
		await writtenByOldRelease(f, session, history, [id]);
		const label = `§${f.tag(id).tagNumber}§`;
		saveNativeToolInputs(
			f.db,
			session,
			new Map([[id, JSON.stringify(replaced(label))]]),
		);
		return { f, history, id, label };
	}

	test("the call's arguments return with the text, in the native item too", async () => {
		const session = "reminder-native";
		const { f, history, id, label } = await oldSession(session);
		for (let pass = 0; pass < 2; pass++) {
			const cached = await f.pass(0);
			expect(permitted(f)).toBe(false);
			expect(textsOf(cached, id)).toEqual([label]);
			expect(argsOf(cached, id)).toEqual(replaced(label));
			expect(nativeArguments(cached, id)).toBe(JSON.stringify(replaced(label)));
		}
		await f.flush();
		const rebuilt = await f.pass(0);
		expect(textsOf(rebuilt, id)).toEqual(whole(f, id));
		expect(argsOf(rebuilt, id)).toEqual({ path: "a.ts" });
		expect(nativeArguments(rebuilt, id)).toBe('{"path":"a.ts"}');
		f.restart();
		expect(await f.pass(0, history)).toEqual(rebuilt);
	});

	test("a later call that reuses the id is whole while the old pair stays as it was sent", async () => {
		const session = "reminder-native-reused";
		const { f, history, id, label } = await oldSession(session);
		const sent = await f.pass(0);
		const reused = await f.pass(0, [
			...history,
			reply("resp_2", "again", "call_1"),
			result("call_1", REMINDER),
		]);
		expect(permitted(f)).toBe(false);
		expect(JSON.stringify(reused.slice(0, sent.length))).toBe(
			JSON.stringify(sent),
		);
		const later = reused.slice(sent.length);
		expect(textsOf(later, id)?.[0]).toEndWith(REMINDER);
		expect(argsOf(later, id)).toEqual({ path: "a.ts" });
		expect(nativeArguments(later, id)).toBe('{"path":"a.ts"}');
		expect(nativeArguments(reused, id)).toBe(JSON.stringify(replaced(label)));
	});

	test("only replaced arguments are ignored for a whole result, no other saved input", () => {
		const message = reply("resp_1", "checking", "call_1");
		const id = "call_1|fc_call_1";
		const messages: Message[] = [message];
		applyNativeToolInputReplayPi(
			{
				db: undefined as never,
				sessionId: "reminder-native-other",
				messages,
				changes: new Map(),
				canApply: false,
				wholeReminderCalls: new Set([id]),
			},
			new Map([[id, '{"path":"saved"}']]),
		);
		expect(nativeArguments(messages, id)).toBe('{"path":"saved"}');
	});

	test("a WebSocket session is not refused on the pass where the text returns, nor after it", async () => {
		const session = "reminder-websocket";
		const { f, history, id, label } = await oldSession(session);
		const second = reply("resp_2", "it is empty");
		const third = reply("resp_3", "moving on");
		const sentKinds: string[] = [];
		let previous: { input: Message[]; response: Message } | undefined;
		const step = async (messages: Message[], response: Message) => {
			const served = await f.pass(0, messages);
			// The two injected history messages are part of every request.
			const input = inputOf(served);
			const frame = frameFor(previous, input);
			sentKinds.push("previous_response_id" in frame ? "continued" : "full");
			await send(f, frame);
			await f.emit("assistant_message", { message: structuredClone(response) });
			previous = { input, response };
			return served;
		};
		expect(textsOf(await step(history, second), id)).toEqual([label]);
		const longer = [...history, second, user("go on")];
		await f.flush();
		expect(textsOf(await step(longer, third), id)).toEqual(whole(f, id));
		const last = [...longer, third, user("and then")];
		await step(last, reply("resp_4", "done"));
		// The third reply's new native label also differs from the provider's raw
		// response, so the host sends the whole history even after the result returns.
		expect(sentKinds).toEqual(["full", "full", "full"]);
	});

	test("a delta that continues the emptied history sends and logs the still-missing result", async () => {
		const session = "reminder-websocket-stale";
		const { f, history } = await oldSession(session);
		const second = reply("resp_2", "it is empty");
		const input = inputOf(await f.pass(0));
		await send(f, frameFor(undefined, input));
		await f.emit("assistant_message", { message: structuredClone(second) });
		await f.flush();
		const served = await f.pass(0, [...history, second, user("go on")]);
		// The provider still has the short placeholder. No removed text came back.
		const log = spyOn(logger, "log");
		try {
			await send(f, {
				...frameFor(undefined, inputOf(served).slice(-1)),
				previous_response_id: "resp_2",
			});
			expect(
				log.mock.calls.some(([line]) =>
					line.includes(
						"OMP request sent with a difference: kind=chained continuation",
					),
				),
			).toBe(true);
		} finally {
			log.mockRestore();
		}
	});
});
