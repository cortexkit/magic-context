import { describe, expect, test } from "bun:test";
import { piPreparedHistory } from "./pi-dispatch-chain";
import {
	PI_OMP_LIVE_ENDED_TEXT,
	PI_OMP_VOICE_REQUEST_TEMPLATE,
	piOmpVoiceRows,
} from "./pi-dispatch-omp-voice";
import {
	type PiPreparedStructure,
	piPreparedStructureMismatch,
	preparePiDispatch,
} from "./pi-dispatch-structure";

// Oh My Pi Live voice rows. The expected rows were compared with the hosts'
// own conversion (convertToLlm after wrapSteeringForModel) and Responses
// serializers for 18.18.6, 19.3.0, 19.4.0, 19.4.2 and 19.4.3.

const VOICE_HEAD = PI_OMP_VOICE_REQUEST_TEMPLATE.slice(
	0,
	PI_OMP_VOICE_REQUEST_TEMPLATE.indexOf("{{request}}"),
);
const model = {
	api: "openai-codex-responses",
	id: "gpt-5",
	provider: "openai-codex",
	input: ["text", "image"],
};
const user = (text: string, extra: Record<string, unknown> = {}) => ({
	role: "user",
	content: [{ type: "text", text }],
	timestamp: 10,
	...extra,
});
const delegation = (text = "SPOKEN", extra: Record<string, unknown> = {}) => ({
	role: "custom",
	customType: "live-delegation",
	content: text,
	display: true,
	attribution: "agent",
	timestamp: 5,
	...extra,
});
const ended = (extra: Record<string, unknown> = {}) => ({
	role: "custom",
	customType: "live-ended",
	content: "SAVED NOTICE",
	display: false,
	attribution: "agent",
	timestamp: 6,
	...extra,
});
const noticeOf = (timestamp: number) => ({
	role: "custom",
	customType: "live-ended",
	content: PI_OMP_LIVE_ENDED_TEXT,
	display: false,
	attribution: "agent",
	timestamp,
});
const types = (messages: readonly unknown[]) =>
	messages.map((value) => {
		const message = value as Record<string, unknown>;
		return message.role === "custom"
			? String(message.customType)
			: String(message.role);
	});

describe("the voice rows Oh My Pi adds from 19.3.0", () => {
	test("nothing changes below 19.3.0 or without a voice message, and no copy is made", () => {
		const voice = [user("first"), delegation(), user("typed")];
		for (const version of ["18.18.6", "19.2.1"])
			expect(piOmpVoiceRows(voice, version)).toBe(voice);
		const plain = [
			user("first"),
			ended({ excludeFromContext: true }),
			user("typed"),
		];
		for (const version of ["19.3.0", "19.4.3", undefined])
			expect(piOmpVoiceRows(plain, version)).toBe(plain);
	});

	test("the spoken request is wrapped in the voice-request notice", () => {
		const [, wrapped] = piOmpVoiceRows(
			[user("first"), delegation("a  \n\n\nb")],
			"19.4.3",
		);
		expect((wrapped as Record<string, unknown>).content).toBe(
			`${VOICE_HEAD}a  \n\n\nb`,
		);
		const [, formatted] = piOmpVoiceRows(
			[user("first"), delegation("a  \n\n\nb")],
			"19.3.0",
		);
		expect((formatted as Record<string, unknown>).content).toBe(
			`${VOICE_HEAD}a\nb`,
		);
		// Array content keeps its row as it is.
		const array = delegation("x", { content: [{ type: "text", text: "x" }] });
		expect(piOmpVoiceRows([array], "19.4.3")[0]).toBe(array);
	});

	test("a prompt typed after the call gets the ended notice in front, on every later request", () => {
		const history = [
			user("first"),
			delegation(),
			{ role: "assistant", content: [{ type: "text", text: "spoken answer" }] },
			user("typed"),
			{ role: "assistant", content: [{ type: "text", text: "answer" }] },
			user("later"),
		];
		const voiced = piOmpVoiceRows(history, "19.4.3");
		expect(types(voiced)).toEqual([
			"user",
			"live-delegation",
			"assistant",
			"live-ended",
			"user",
			"assistant",
			"user",
		]);
		expect(voiced[3]).toEqual(noticeOf(10));
	});

	test("which messages open, keep and close the scope", () => {
		const v = "19.4.3";
		// A prompt written during the call keeps the scope open.
		expect(
			types(
				piOmpVoiceRows(
					[
						delegation(),
						user("in call", { duringLiveCall: true }),
						user("after"),
					],
					v,
				),
			),
		).toEqual(["live-delegation", "user", "live-ended", "user"]);
		// Agent-attributed and synthetic user messages are not written prompts.
		expect(
			types(
				piOmpVoiceRows(
					[
						delegation(),
						user("agent", { attribution: "agent" }),
						user("synthetic", { synthetic: true }),
					],
					v,
				),
			),
		).toEqual(["live-delegation", "user", "user"]);
		// A user-invoked skill prompt closes it; an excluded one does not.
		const skill = {
			role: "custom",
			customType: "skill-prompt",
			content: "S",
			attribution: "user",
			timestamp: 7,
		};
		expect(types(piOmpVoiceRows([delegation(), skill], v))).toEqual([
			"live-delegation",
			"live-ended",
			"skill-prompt",
		]);
		expect(
			types(
				piOmpVoiceRows(
					[delegation(), { ...skill, excludeFromContext: true }],
					v,
				),
			),
		).toEqual(["live-delegation", "skill-prompt"]);
		// The host turns a collaboration prompt into a user message first, so its
		// flag does not matter and its details decide whether it was in the call.
		const collab = {
			role: "custom",
			customType: "collab-prompt",
			content: "C",
			attribution: "user",
			timestamp: 8,
		};
		expect(
			types(
				piOmpVoiceRows(
					[delegation(), { ...collab, excludeFromContext: true }],
					v,
				),
			),
		).toEqual(["live-delegation", "live-ended", "collab-prompt"]);
		expect(
			types(
				piOmpVoiceRows(
					[delegation(), { ...collab, details: { duringLiveCall: true } }],
					v,
				),
			),
		).toEqual(["live-delegation", "collab-prompt"]);
		// An excluded delegation opens nothing.
		expect(
			types(
				piOmpVoiceRows(
					[delegation("x", { excludeFromContext: true }), user("after")],
					v,
				),
			),
		).toEqual(["live-delegation", "user"]);
	});

	test("agent-attributed prompts keep the scope; only a strict true marks a prompt as written in the call", () => {
		const v = "19.4.3";
		// isUserTurnInitiator needs user attribution (transcript/messages.ts
		// 19.4.3 :340-345), so agent skill and collaboration prompts are not
		// written prompts and close nothing.
		for (const customType of ["skill-prompt", "collab-prompt"]) {
			const agent = {
				role: "custom",
				customType,
				content: "A",
				attribution: "agent",
				timestamp: 7,
			};
			expect(types(piOmpVoiceRows([delegation(), agent], v))).toEqual([
				"live-delegation",
				customType,
			]);
		}
		// The host tests details.duringLiveCall === true (messages.ts :1396), so
		// a truthy value that is not true closes the scope.
		const skill = {
			role: "custom",
			customType: "skill-prompt",
			content: "S",
			attribution: "user",
			details: { duringLiveCall: 1 },
			timestamp: 7,
		};
		expect(types(piOmpVoiceRows([delegation(), skill], v))).toEqual([
			"live-delegation",
			"live-ended",
			"skill-prompt",
		]);
	});

	test("a saved ended notice is sent only when it closes an open scope", () => {
		expect(
			types(piOmpVoiceRows([user("a"), ended(), user("b")], "19.4.3")),
		).toEqual(["user", "user"]);
		const kept = piOmpVoiceRows([delegation(), ended(), user("b")], "19.4.3");
		expect(types(kept)).toEqual(["live-delegation", "live-ended", "user"]);
		expect((kept[1] as Record<string, unknown>).content).toBe("SAVED NOTICE");
	});

	test("a compaction summary carries the scope across the cut", () => {
		const summary = {
			role: "compactionSummary",
			summary: "S",
			liveVoiceOpen: true,
			timestamp: 1,
		};
		expect(types(piOmpVoiceRows([summary, user("after")], "19.4.3"))).toEqual([
			"compactionSummary",
			"live-ended",
			"user",
		]);
		// A summary that closes an open scope gets the notice in front of it.
		expect(
			types(
				piOmpVoiceRows(
					[delegation(), { ...summary, liveVoiceOpen: false }, user("after")],
					"19.4.3",
				),
			),
		).toEqual(["live-delegation", "live-ended", "compactionSummary", "user"]);
	});

	test("Magic Context's two history rows at the head close the scope like typed prompts", () => {
		const head = [
			{
				role: "user",
				content: [
					{ type: "text", text: "<session-history>h</session-history>" },
				],
				timestamp: 1,
			},
			{
				role: "user",
				content: [{ type: "text", text: "<session-history-since>s" }],
				timestamp: 2,
			},
		];
		const summary = {
			role: "compactionSummary",
			summary: "S",
			liveVoiceOpen: true,
			timestamp: 0,
		};
		expect(
			types(piOmpVoiceRows([summary, ...head, user("typed")], "19.4.3")),
		).toEqual(["compactionSummary", "live-ended", "user", "user", "user"]);
	});
});

describe("the request check expects the voice rows", () => {
	const developer = (text: string) => ({
		role: "developer",
		content: [{ type: "input_text", text }],
	});
	const wireUser = (text: string) => ({
		role: "user",
		content: [{ type: "input_text", text }],
	});
	const messages = [user("first"), delegation(), user("typed")];
	const plan = preparePiDispatch(messages, model, true, undefined, "19.4.3")
		.structure as PiPreparedStructure;
	const sent = [
		wireUser("first"),
		developer(`${VOICE_HEAD}SPOKEN`),
		developer(PI_OMP_LIVE_ENDED_TEXT),
		wireUser("typed"),
	];

	test("on a full request: the notice row is expected, a missing or extra one stops", () => {
		expect(piPreparedStructureMismatch({ input: sent }, plan)).toBeUndefined();
		expect(
			piPreparedStructureMismatch({ input: [sent[0], sent[1], sent[3]] }, plan),
		).toBeDefined();
		expect(
			piPreparedStructureMismatch(
				{ input: [...sent.slice(0, 3), sent[2], sent[3]] },
				plan,
			),
		).toBeDefined();
		// A full request compares these rows by place and count, not by text, and
		// reads a developer row like a user row; the chain tail below compares
		// the bytes.
		const old = preparePiDispatch(messages, model, true, undefined, "18.18.6")
			.structure as PiPreparedStructure;
		expect(piPreparedStructureMismatch({ input: sent }, old)).toBeDefined();
	});

	test("in a chain tail: the notice row and the wrapped request, byte for byte", () => {
		const assistant = {
			role: "assistant",
			api: model.api,
			provider: model.provider,
			model: model.id,
			stopReason: "stop",
			responseId: "resp_1",
			providerPayload: {
				type: "openaiResponsesHistory",
				dt: true,
				items: [
					{
						type: "message",
						role: "assistant",
						content: [{ type: "output_text", text: "spoken answer" }],
					},
				],
			},
			content: [{ type: "text", text: "spoken answer" }],
			timestamp: 7,
		};
		const delta = (history: unknown[], version?: string) =>
			piPreparedHistory(history, model, version)?.continuation?.delta;
		expect(
			delta([user("first"), delegation(), assistant, user("typed")], "19.4.3"),
		).toEqual([developer(PI_OMP_LIVE_ENDED_TEXT), wireUser("typed")]);
		expect(
			delta([user("first"), assistant, delegation("NOW")], "19.4.3"),
		).toEqual([developer(`${VOICE_HEAD}NOW`)]);
		expect(
			delta([user("first"), delegation(), assistant, user("typed")], "18.18.6"),
		).toEqual([wireUser("typed")]);
		// A notice row before the continued assistant shifts every later row by
		// one, so the tail must start after that assistant, wherever it now is.
		expect(
			delta(
				[
					user("first"),
					delegation(),
					user("typed after the call"),
					assistant,
					user("next"),
				],
				"19.4.3",
			),
		).toEqual([wireUser("next")]);
	});
});
