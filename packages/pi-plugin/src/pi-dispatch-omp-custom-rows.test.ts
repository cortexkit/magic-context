import { describe, expect, test } from "bun:test";
import { piEncodeChainTail } from "./pi-dispatch-chain-tail";
import {
	PI_OMP_STEERING_TEMPLATE,
	piOmpRenderNotice,
	piOmpUserHistory,
} from "./pi-dispatch-omp-user";
import {
	type PiPreparedStructure,
	piPreparedStructureMismatch,
	preparePiDispatch,
} from "./pi-dispatch-structure";

// Rows Oh My Pi builds from custom messages, as its conversion
// (pi-coding-agent session/messages.ts, convertToLlm) sends them per host
// version. The expected texts were compared with the hosts' own conversion
// and Responses serializers for 18.2.6, 18.18.6, 19.3.0, 19.4.0, 19.4.2 and
// 19.4.3.

const model = {
	api: "openai-codex-responses",
	id: "gpt-5",
	provider: "openai-codex",
	input: ["text", "image"],
};
const assistant = {
	role: "assistant",
	api: model.api,
	model: model.id,
	provider: model.provider,
};
const HEAD =
	"<system-notice>\nUser interjection during work: priority; supersedes conflicting prior instructions. Re-read; ensure current work reflects user intent.\n</system-notice>\n";
const custom = (
	customType: string,
	content: unknown,
	extra: Record<string, unknown> = {},
) => ({
	role: "custom",
	customType,
	content,
	display: true,
	attribution: "agent",
	timestamp: 2,
	...extra,
});
const userRow = (text: string) => ({
	role: "user",
	content: [{ type: "input_text", text }],
});
const tail = (message: unknown, version?: string, api = model.api) =>
	piEncodeChainTail([message], assistant, [], { ...model, api }, version);
const image = { type: "image", mimeType: "image/png", data: "aW1hZ2U=" };

describe("a custom message marked excludeFromContext", () => {
	const excluded = custom("probe:excluded", "CHECK_EXCLUDED", {
		excludeFromContext: true,
	});
	const prompt = {
		role: "user",
		content: [{ type: "text", text: "CHECK_USER" }],
		timestamp: 1,
	};
	const prepare = (messages: unknown[], version?: string, api = model.api) =>
		preparePiDispatch(messages, { ...model, api }, true, undefined, version)
			.structure as PiPreparedStructure;

	for (const api of ["openai-codex-responses", "openai-responses"]) {
		test(`has no chain-tail row from 19.0.0 and an unreadable version on ${api}`, () => {
			for (const version of ["19.0.0", "19.4.3", undefined])
				expect(tail(excluded, version, api)).toEqual([]);
			expect(tail(excluded, "18.22.2", api)).toEqual([
				{
					role: api === "openai-codex-responses" ? "developer" : "user",
					content: [{ type: "input_text", text: "CHECK_EXCLUDED" }],
				},
			]);
		});

		test(`has no full-request row from 19.0.0 and an unreadable version on ${api}`, () => {
			const omitted = { input: [userRow("CHECK_USER")] };
			const sent = {
				input: [
					userRow("CHECK_USER"),
					{
						role: api === "openai-codex-responses" ? "developer" : "user",
						content: [{ type: "input_text", text: "CHECK_EXCLUDED" }],
					},
				],
			};
			for (const version of ["19.0.0", "19.4.3", undefined]) {
				const plan = prepare([prompt, excluded], version, api);
				expect(piPreparedStructureMismatch(omitted, plan)).toBeUndefined();
				// The host sending the row after all is a row the plan lacks.
				expect(piPreparedStructureMismatch(sent, plan)).toBeDefined();
			}
			const old = prepare([prompt, excluded], "18.22.2", api);
			expect(piPreparedStructureMismatch(sent, old)).toBeUndefined();
			expect(piPreparedStructureMismatch(omitted, old)).toBeDefined();
		});
	}

	test("does not close a tool call's window, as the host drops it before pairing", () => {
		const call = {
			role: "assistant",
			api: model.api,
			provider: model.provider,
			model: model.id,
			stopReason: "toolUse",
			content: [
				{ type: "toolCall", id: "call_1", name: "read", arguments: {} },
			],
			timestamp: 2,
		};
		const result = {
			role: "toolResult",
			toolCallId: "call_1",
			toolName: "read",
			content: [{ type: "text", text: "file body" }],
			timestamp: 4,
		};
		const plan = prepare([prompt, call, { ...excluded, timestamp: 3 }, result]);
		expect(
			piPreparedStructureMismatch(
				{
					input: [
						userRow("CHECK_USER"),
						{
							type: "function_call",
							call_id: "call_1",
							name: "read",
							arguments: "{}",
						},
						{
							type: "function_call_output",
							call_id: "call_1",
							output: "file body",
						},
					],
				},
				plan,
			),
		).toBeUndefined();
	});

	test("a collaboration prompt is sent anyway, as the host wraps it before the flag is read", () => {
		const collab = custom("collab-prompt", "CHECK_COLLAB", {
			attribution: "user",
			excludeFromContext: true,
		});
		expect(tail(collab, "19.4.3")).toEqual([userRow(`${HEAD}CHECK_COLLAB`)]);
		const plan = prepare([prompt, collab], "19.4.3");
		expect(
			piPreparedStructureMismatch(
				{ input: [userRow("CHECK_USER"), userRow(`${HEAD}CHECK_COLLAB`)] },
				plan,
			),
		).toBeUndefined();
		// A skill prompt is not wrapped first, so its flag applies, steered or not.
		for (const details of [undefined, { steering: true }])
			expect(
				tail(
					custom("skill-prompt", "CHECK_SKILL", {
						attribution: "user",
						excludeFromContext: true,
						...(details ? { details } : {}),
					}),
					"19.4.3",
				),
			).toEqual([]);
	});

	test("an agent-attributed collaboration prompt is not wrapped by the host, so its flag applies", () => {
		// Only a user-attributed collab-prompt is a steering message
		// (isSteeringUserMessage, session/messages.ts 19.4.3 :744-749).
		const agentCollab = custom("collab-prompt", "CHECK_AGENT_COLLAB", {
			excludeFromContext: true,
		});
		expect(tail(agentCollab, "19.4.3")).toEqual([]);
		const plan = prepare([prompt, agentCollab], "19.4.3");
		expect(
			piPreparedStructureMismatch({ input: [userRow("CHECK_USER")] }, plan),
		).toBeUndefined();
	});

	test("a flag that is truthy but not true keeps the row (a stated limit: the turn stops)", () => {
		// The host drops the row for any truthy flag; the plugin plans it only
		// for true, so such a row is expected and the request is stopped, never
		// accepted with a row the plugin did not prepare.
		const odd = { ...excluded, excludeFromContext: 1 };
		expect(tail(odd, "19.4.3")).toEqual([
			{
				role: "developer",
				content: [{ type: "input_text", text: "CHECK_EXCLUDED" }],
			},
		]);
	});

	test("hookMessage keeps its row: the host has no flag test there", () => {
		const hook = { ...excluded, role: "hookMessage" };
		expect(tail(hook, "19.4.3")).toEqual([
			{
				role: "developer",
				content: [{ type: "input_text", text: "CHECK_EXCLUDED" }],
			},
		]);
	});
});

describe("a skill prompt the user invoked, in a chain tail", () => {
	const skill = (content: unknown, details?: Record<string, unknown> | null) =>
		custom("skill-prompt", content, {
			attribution: "user",
			...(details !== undefined ? { details } : {}),
		});
	const plain = { name: "probe", prompt: "/skill:probe" };

	for (const api of ["openai-codex-responses", "openai-responses"])
		test(`is a user row with the message's text on ${api}`, () => {
			for (const version of ["18.18.6", "19.4.3", undefined]) {
				expect(tail(skill("CHECK_SKILL", plain), version, api)).toEqual([
					userRow("CHECK_SKILL"),
				]);
				expect(tail(skill("CHECK_SKILL"), version, api)).toEqual([
					userRow("CHECK_SKILL"),
				]);
				expect(
					tail(
						skill(
							[
								{ type: "text", text: "BODY" },
								{ type: "text", text: "ARGS" },
							],
							plain,
						),
						version,
						api,
					),
				).toEqual([
					{
						role: "user",
						content: [
							{ type: "input_text", text: "BODY" },
							{ type: "input_text", text: "ARGS" },
						],
					},
				]);
			}
		});

	test("sent while the agent works gets the interjection notice from 19.4.2", () => {
		const steered = skill("BODY\n\nARGS", { ...plain, steering: true });
		for (const version of ["19.4.2", "19.4.3", undefined])
			expect(tail(steered, version)).toEqual([userRow(`${HEAD}BODY\n\nARGS`)]);
		for (const version of ["18.18.6", "19.4.1"])
			expect(tail(steered, version)).toEqual([userRow("BODY\n\nARGS")]);
		// The host joins text blocks with a newline before it wraps them.
		expect(
			tail(
				skill(
					[
						{ type: "text", text: "BODY" },
						{ type: "text", text: "ARGS" },
					],
					{ ...plain, steering: true },
				),
				"19.4.3",
			),
		).toEqual([userRow(`${HEAD}BODY\nARGS`)]);
		expect(
			tail(skill("BODY", { ...plain, steering: false }), "19.4.3"),
		).toEqual([userRow("BODY")]);
	});

	test("has no plan with rich text, images or details the host reads another way", () => {
		for (const details of [
			{ ...plain, argsRichText: [] },
			{ ...plain, bodyRichText: [] },
			{ ...plain, steering: 1 },
			null,
		])
			expect(tail(skill("BODY", details), "19.4.3")).toBeUndefined();
		expect(
			tail(skill([{ type: "text", text: "BODY" }, image], plain), "19.4.3"),
		).toBeUndefined();
	});
});

describe("a collaboration guest's prompt, in a chain tail", () => {
	const collab = (content: unknown) =>
		custom("collab-prompt", content, { attribution: "user" });

	for (const api of ["openai-codex-responses", "openai-responses"])
		test(`is a steering user row on ${api}`, () => {
			for (const version of ["18.2.6", "18.18.6", "19.4.3", undefined])
				expect(tail(collab("CHECK_COLLAB"), version, api)).toEqual([
					userRow(`${HEAD}CHECK_COLLAB`),
				]);
		});

	test("has no plan with images", () => {
		expect(
			tail(collab([{ type: "text", text: "CHECK" }, image]), "19.4.3"),
		).toBeUndefined();
	});

	test("its notice follows the host's template engine", () => {
		// Below 19.4.0 the host formats the text (trailing spaces and the blank
		// run go); from 19.4.0 it sends the text as it is.
		const text = "first  \n\n\nsecond";
		expect(tail(collab(text), "18.18.6")).toEqual([
			userRow(`${HEAD}first\nsecond`),
		]);
		expect(tail(collab(text), "19.4.3")).toEqual([userRow(`${HEAD}${text}`)]);
	});
});

test("other user-attributed custom kinds are developer rows with their own text", () => {
	for (const message of [
		custom("probe:user", "CHECK", { attribution: "user" }),
		custom("audio-attachment", "CHECK", { attribution: "user" }),
		{
			...custom("skill-prompt", "CHECK", { attribution: "user" }),
			role: "hookMessage",
		},
	])
		expect(tail(message, "19.4.3")).toEqual([
			{ role: "developer", content: [{ type: "input_text", text: "CHECK" }] },
		]);
});

test("a changed text or role is not the planned tail", () => {
	const planned = tail(
		custom("skill-prompt", "BODY", { attribution: "user" }),
		"19.4.3",
	);
	expect(planned).toEqual([userRow("BODY")]);
	expect(planned).not.toEqual([userRow("BODY changed")]);
	expect(planned).not.toEqual([
		{ role: "developer", content: [{ type: "input_text", text: "BODY" }] },
	]);
});

describe("the interjection notice follows the host's template engine", () => {
	// Texts the two engines lay out differently.
	const cases: [string, string, string][] = [
		["plain", "redirect work", "redirect work"],
		["trailing spaces", "first  \nsecond\t", "first\nsecond"],
		["blank run", "one\n\n\nthree", "one\nthree"],
		["table", "| A | B |\n| :--- | ---: |", "|A|B|\n|:---|---:|"],
		["closing tag line", "<x>\nbody\n\n</x>", "<x>\nbody\n</x>"],
	];
	for (const [name, text, formatted] of cases)
		test(`${name}: formatted below 19.4.0, verbatim from 19.4.0`, () => {
			for (const version of ["18.12.6", "19.3.0"])
				expect(
					piOmpRenderNotice(
						PI_OMP_STEERING_TEMPLATE,
						"{{message}}",
						text,
						version,
					),
				).toBe(`${HEAD}${formatted}`);
			for (const version of ["19.4.0", "19.4.3", undefined])
				expect(
					piOmpRenderNotice(
						PI_OMP_STEERING_TEMPLATE,
						"{{message}}",
						text,
						version,
					),
				).toBe(`${HEAD}${text}`);
		});

	test("from 19.4.0 only whitespace-only lines at the edges are dropped", () => {
		const render = (text: string) =>
			piOmpRenderNotice(
				PI_OMP_STEERING_TEMPLATE,
				"{{message}}",
				text,
				"19.4.3",
			);
		expect(render("\n  \nbody  \n\n")).toBe(`${HEAD}body  `);
		expect(render("a\r\nb")).toBe(`${HEAD}a\r\nb`);
		expect(render("$& {{message}}")).toBe(`${HEAD}$& {{message}}`);
		expect(render(" \n\t")).toBe(HEAD.slice(0, -1));
	});

	test("an ordinary steering user message uses the same engine rule", () => {
		const message = { role: "user", steering: true, content: "a  \n\n\nb" };
		expect(piOmpUserHistory(message, "19.4.3").content).toBe(
			`${HEAD}a  \n\n\nb`,
		);
		expect(piOmpUserHistory(message, "19.3.0").content).toBe(`${HEAD}a\nb`);
	});
});
