import { afterAll, afterEach, expect, test } from "bun:test";
import { mkdirSync } from "node:fs";
import { createRequire } from "node:module";
import { tmpdir } from "node:os";
import { join } from "node:path";
import {
	cleanupTestTempDir,
	createTestTempDirFromPath,
} from "@magic-context/core/shared/test-temp-dir";
import { observePiComparison } from "./__tests__/dispatch-comparison-probe";
import {
	clearPiContextReceipt,
	piBlockedDispatches,
	registerPiGuardedContext,
} from "./__tests__/dispatch-probe";
import {
	exerciseOmpLoggerFiles,
	pinOmpLoggerFiles,
	reportOmpLogDescriptors,
} from "./__tests__/omp-log-files";
import {
	type PiChainAnchor,
	piChainResponse,
	piExpandChainedRequest,
	piPreparedHistory,
} from "./pi-dispatch-chain";
import { piChainDateReminders } from "./pi-dispatch-date-reminder";
import { __setPiHarnessKindForTesting } from "./pi-harness-kind";
import { fakeContext, userMessage } from "./test-utils.test";

// A Codex WebSocket continuation carries only what follows the last response.
// When the date changes while a tool runs, Oh My Pi appends its own date
// reminder behind the tool result, after Magic Context prepared the request.
// These tests build every request with the published host's own date injector,
// Codex converter and continuation builder.

const parent = join(tmpdir(), "magic-context", "codex-midnight");
mkdirSync(parent, { recursive: true });
const root = createTestTempDirFromPath(join(parent, "host-"));
const environment = Object.fromEntries(
	[
		"HOME",
		"XDG_CONFIG_HOME",
		"XDG_DATA_HOME",
		"XDG_CACHE_HOME",
		"XDG_STATE_HOME",
		"XDG_RUNTIME_DIR",
		"MAGIC_CONTEXT_STORAGE_DIR",
		"PI_CODING_AGENT_DIR",
	].map((key) => [key, join(root, key)]),
);
const previousEnvironment = Object.fromEntries(
	Object.keys(environment).map((key) => [key, process.env[key]]),
);
for (const [key, value] of Object.entries(environment)) {
	mkdirSync(value, { recursive: true });
	process.env[key] = value;
}
const require = createRequire(import.meta.url);
const aliases = [
	"omp-coding-agent-1812",
	"omp-coding-agent-18126",
	"omp-coding-agent-18132",
	"omp-coding-agent-18186",
	"omp-coding-agent-18190",
	"omp-coding-agent-18220",
	"omp-coding-agent-1988",
];
await pinOmpLoggerFiles(root, aliases);

interface Host {
	version: string;
	DateCwdReminderInjector: new () => {
		transform(
			context: { systemPrompt: string[]; messages: unknown[] },
			date: string,
			cwd: string,
		): { messages: unknown[] };
	};
	renderDateCwdReminder(date: string, cwd: string): string;
	normalizePromptPath(path: string): string;
	convert(target: unknown, context: unknown): unknown[];
	delta(
		previous: unknown,
		responseItems: unknown,
		current: unknown,
		exclude: Record<string, boolean>,
	): unknown[] | null;
}
const hosts: Host[] = await Promise.all(
	aliases.map(async (alias) => {
		const manifest = require.resolve(`${alias}/package.json`);
		const agent = manifest.slice(0, -12);
		// The pi-ai release this coding agent resolves for itself.
		const ai = createRequire(manifest)
			.resolve("@oh-my-pi/pi-ai/package.json")
			.slice(0, -12);
		return {
			version: require(manifest).version,
			...(await import(`${agent}src/session/date-cwd-reminder.ts`)),
			...(await import(`${agent}src/utils/prompt-path.ts`)),
			convert: (await import(`${ai}src/providers/openai-codex-responses.ts`))
				.convertCodexResponsesMessages,
			delta: (await import(`${ai}src/providers/openai-shared.ts`))
				.buildResponsesDeltaInput,
		};
	}),
);
await exerciseOmpLoggerFiles(aliases);
reportOmpLogDescriptors();
const newest = hosts[hosts.length - 1] as Host;

const session = "codex-midnight-continuation";
const cwd = "/work/project";
const model = {
	api: "openai-codex-responses",
	provider: "openai-codex",
	id: "gpt-6.1-sol",
	input: ["text"],
	identity: { class: "gpt" },
	compat: { supportsDeveloperRole: true, supportsImageDetailOriginal: false },
};

afterEach(() => {
	clearPiContextReceipt(session);
	__setPiHarnessKindForTesting(undefined);
});
afterAll(() => {
	for (const [key, value] of Object.entries(previousEnvironment)) {
		if (value === undefined) delete process.env[key];
		else process.env[key] = value;
	}
	cleanupTestTempDir(root);
});

/** A completed response that calls a tool, or a final answer without `call`. */
function answer(id: string, timestamp: number, call?: string) {
	const text = call ? "checking" : "done";
	const phase = call ? "commentary" : "final_answer";
	return {
		role: "assistant",
		api: model.api,
		provider: model.provider,
		model: model.id,
		stopReason: call ? "toolUse" : "stop",
		responseId: id,
		timestamp,
		content: [
			{
				type: "text",
				text,
				textSignature: JSON.stringify({ v: 1, id: `msg_${id}`, phase }),
			},
			...(call
				? [
						{
							type: "toolCall",
							id: `${call}|fc_${call}`,
							name: "read",
							arguments: {},
						},
					]
				: []),
		],
		providerPayload: {
			type: "openaiResponsesHistory",
			provider: model.provider,
			dt: true,
			items: [
				{
					type: "message",
					role: "assistant",
					id: `msg_${id}`,
					phase,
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
								arguments: "{}",
							},
						]
					: []),
			],
		},
	};
}
const result = (call: string, text: string, timestamp: number) => ({
	role: "toolResult",
	toolCallId: `${call}|fc_${call}`,
	toolName: "read",
	content: [{ type: "text", text }],
	timestamp,
});
const output = (call: string, text: string) => ({
	type: "function_call_output",
	call_id: call,
	output: text,
});

type Body = {
	input: unknown[];
	previous_response_id?: string;
	[key: string]: unknown;
};

/** Oh My Pi's side: date injection, conversion, and continuation of the last response. */
function hostSide(host: Host) {
	const injector = new host.DateCwdReminderInjector();
	let last: Body | undefined;
	let response: { id: string; items: unknown[] } | undefined;
	return {
		request(messages: unknown[], date: string, reconnect = false): Body {
			// 18.12.x knows a turn by object identity, later releases by its key.
			const { messages: sent } = injector.transform(
				{ systemPrompt: ["system"], messages },
				date,
				host.normalizePromptPath(cwd),
			);
			const body: Body = {
				type: "response.create",
				model: model.id,
				instructions: "system",
				stream: true,
				input: host.convert(model, { messages: sent }),
			};
			const appended =
				reconnect || !response
					? null
					: host.delta(last, response.items, body, { service_tier: true });
			last = body;
			return appended && response
				? { ...body, input: appended, previous_response_id: response.id }
				: body;
		},
		responded(message: ReturnType<typeof answer>) {
			response = {
				id: message.responseId,
				items: message.providerPayload.items,
			};
		},
	};
}

/** Magic Context's side: the registered hooks, fed what the host would emit. */
function guard() {
	__setPiHarnessKindForTesting("omp");
	const handlers = new Map<string, (event: unknown, ctx: unknown) => unknown>();
	const refusals: string[] = [];
	const differences: string[] = [];
	let prepared: unknown[] = [];
	let started = false;
	const ctx = {
		...fakeContext(session, cwd),
		model,
		abort: () => undefined,
	};
	registerPiGuardedContext(
		{
			on: (name: string, handler: (event: unknown, ctx: unknown) => unknown) =>
				handlers.set(name, handler),
			appendEntry: (_: string, data: { message: string }) =>
				refusals.push(data.message),
		} as never,
		async () => ({ messages: structuredClone(prepared) }) as never,
	);
	const emit = (name: string, event: unknown = {}) => {
		const handler = handlers.get(name);
		if (!handler) throw new Error(`missing handler ${name}`);
		return handler(event, ctx);
	};
	return {
		refusals,
		differences,
		get stops() {
			return piBlockedDispatches(ctx);
		},
		async pass(messages: unknown[]) {
			if (!started) emit("agent_start");
			started = true;
			prepared = messages;
			await emit("context", { messages: [userMessage("input", 99)] });
		},
		/** Admitted requests must reach the provider as the host built them. */
		send(body: Body) {
			const before = JSON.stringify(body);
			const { result, difference } = observePiComparison(() =>
				emit("before_provider_request", { payload: body }),
			);
			if (difference) differences.push(difference.detail);
			expect(result).toBeUndefined();
			expect(JSON.stringify(body)).toBe(before);
		},
		respond(message: unknown) {
			emit("assistant_message", { message: structuredClone(message) });
		},
	};
}

const first = [
	userMessage("<session-history>managed</session-history>", 1),
	userMessage("§1§ read the file", 2),
];
const call1 = answer("resp_1", 3, "call_1");
const result1 = result("call_1", "§3§ file body", 4);
const second = [...first, call1, result1];
const call2 = answer("resp_2", 5, "call_2");
const result2 = result("call_2", "§5§ other body", 6);
const third = [...second, call2, result2];
const call3 = answer("resp_3", 7, "call_3");
const result3 = result("call_3", "§7§ last body", 8);
const fourth = [...third, call3, result3];

const reminder = (date: string, folder = cwd) => ({
	role: "developer",
	content: [
		{
			type: "input_text",
			text: `<system-reminder>\nToday: ${date}; current working directory: '${folder}'. Do not repeat this information in your reply.\n</system-reminder>`,
		},
	],
});

/** One session whose first request went out on 2026-01-01. */
async function started(host: Host = newest, reply = call1) {
	const omp = hostSide(host);
	const mc = guard();
	const step = async (
		messages: unknown[],
		date: string,
		options: { reply?: ReturnType<typeof answer>; reconnect?: boolean } = {},
	) => {
		await mc.pass(messages);
		const body = omp.request(messages, date, options.reconnect);
		mc.send(body);
		if (options.reply) {
			mc.respond(options.reply);
			omp.responded(options.reply);
		}
		return body;
	};
	await step(first, "2026-01-01", { reply });
	return { omp, mc, step };
}

for (const host of hosts) {
	test(`Oh My Pi ${host.version}: a tool result past midnight and the requests after it are admitted`, async () => {
		const { mc, step } = await started(host);
		const midnight = await step(second, "2026-01-02", { reply: call2 });
		expect(midnight.previous_response_id).toBe("resp_1");
		expect(midnight.input).toEqual([
			output("call_1", "§3§ file body"),
			reminder("2026-01-02"),
		]);
		expect(mc.refusals).toEqual([]);
		// The host continues from the response that followed the reminder and
		// sends only the next result: nothing is resent.
		const next = await step(third, "2026-01-02", { reply: call3 });
		expect(next.previous_response_id).toBe("resp_2");
		expect(next.input).toEqual([output("call_2", "§5§ other body")]);
		expect(mc.refusals).toEqual([]);
		// The second midnight adds a second reminder at its own place.
		const later = await step(fourth, "2026-01-03");
		expect(later.previous_response_id).toBe("resp_3");
		expect(later.input).toEqual([
			output("call_3", "§7§ last body"),
			reminder("2026-01-03"),
		]);
		expect(mc.refusals).toEqual([]);
		expect(mc.stops).toBe(0);
	});

	test(`Oh My Pi ${host.version}: every folder spelling the host renders is recognized as this session's`, () => {
		for (const folder of [
			"/work/project",
			"/work/project/",
			"/home/o'neil/my app",
			"/home/ü/проект",
			"/home/user/~backup/{{date}}/$1",
			"C:\\work\\project",
			"C:/work/project",
			"\\\\server\\share\\project",
		]) {
			const item = {
				role: "developer",
				content: [
					{
						type: "input_text",
						text: host.renderDateCwdReminder(
							"2026-01-02",
							host.normalizePromptPath(folder),
						),
					},
				],
			};
			const frame = [output("call_1", "body"), item];
			const text = item.content[0].text;
			expect(piChainDateReminders(frame, folder)).toEqual([text]);
			// Without this session's folder, or with another one, the text differs.
			for (const other of ["/elsewhere", "", undefined])
				expect(piChainDateReminders(frame, other)).not.toContain(text);
		}
	});
}

test("a tool result that arrives two days later carries one reminder and is admitted", async () => {
	const { mc, step } = await started();
	const midnight = await step(second, "2026-01-03", { reply: call2 });
	expect(midnight.input.at(-1)).toEqual(reminder("2026-01-03"));
	expect(midnight.input).toHaveLength(2);
	expect((await step(third, "2026-01-03")).input).toHaveLength(1);
	expect(mc.refusals).toEqual([]);
	expect(mc.stops).toBe(0);
});

test("a date-only retry change is noticed without stopping the continuation", async () => {
	const { mc, step } = await started();
	const midnight = await step(second, "2026-01-02");
	mc.send(midnight);
	expect(mc.refusals).toEqual([]);
	mc.send({
		...midnight,
		input: [midnight.input[0], reminder("2026-01-03")],
	});
	expect(mc.differences).toHaveLength(1);
});

test("a full resend with the reminder is admitted in the same step and in the next one", async () => {
	const { omp, mc, step } = await started();
	await step(second, "2026-01-02");
	// The connection broke: the same step goes out again as a full request.
	const full = omp.request(second, "2026-01-02", true);
	expect(full.previous_response_id).toBeUndefined();
	expect(full.input.at(-1)).toEqual(reminder("2026-01-02"));
	mc.send(full);
	mc.respond(call2);
	omp.responded(call2);
	expect(mc.refusals).toEqual([]);
	// A new connection for the next step resends the reminder in its place.
	const resent = await step(third, "2026-01-02", {
		reply: call3,
		reconnect: true,
	});
	expect(resent.previous_response_id).toBeUndefined();
	expect(resent.input.slice(0, full.input.length)).toEqual(full.input);
	// And the step after it continues from that full request.
	const next = await step(fourth, "2026-01-02");
	expect(next.previous_response_id).toBe("resp_3");
	expect(next.input).toEqual([output("call_3", "§7§ last body")]);
	expect(mc.refusals).toEqual([]);
	expect(mc.stops).toBe(0);
});

test("the recorded provider history holds the reminder where it was sent", () => {
	const prepare = (messages: unknown[]) => {
		const prepared = piPreparedHistory(messages, model);
		if (!prepared) throw new Error("history was not prepared");
		return prepared;
	};
	const anchorOf = (
		input: readonly unknown[],
		messages: unknown[],
		reply: unknown,
	): PiChainAnchor => {
		const response = piChainResponse(reply);
		if (!response) throw new Error("no completed response");
		return { input, prepared: prepare(messages), ...response };
	};
	const pass = { current: undefined, resend: false, cwd };
	const opening = [{ role: "user", content: "opening" }];
	const midnight = piExpandChainedRequest(
		{ previous_response_id: "resp_1" },
		{
			previousResponseId: "resp_1",
			delta: [output("call_1", "§3§ file body"), reminder("2026-01-02")],
		},
		anchorOf(opening, first, call1),
		prepare(second),
		pass,
	);
	if ("refusal" in midnight) throw new Error(midnight.refusal);
	const next = piExpandChainedRequest(
		{ previous_response_id: "resp_2" },
		{
			previousResponseId: "resp_2",
			delta: [output("call_2", "§5§ other body")],
		},
		anchorOf(midnight.input, second, call2),
		prepare(third),
		pass,
	);
	if ("refusal" in next) throw new Error(next.refusal);
	expect(next.input).toEqual([
		...opening,
		...call1.providerPayload.items,
		output("call_1", "§3§ file body"),
		reminder("2026-01-02"),
		...call2.providerPayload.items,
		output("call_2", "§5§ other body"),
	]);
});

const sent = output("call_1", "§3§ file body");
const day = reminder("2026-01-02");
const dayText = day.content[0]?.text ?? "";
const withText = (text: string) => ({
	role: "developer",
	content: [{ type: "input_text", text }],
});
const refused: Record<string, unknown[]> = {
	"a changed tool result": [output("call_1", "§3§ edited body"), day],
	"a result for another call": [output("call_other", "§3§ file body"), day],
	"a missing tool result": [day],
	"the same reminder twice": [sent, day, day],
	"reminders for two days": [sent, day, reminder("2026-01-03")],
	"an extra row before the reminder": [
		sent,
		{ role: "user", content: [{ type: "input_text", text: "unmanaged" }] },
		day,
	],
	"an extra row after the reminder": [
		sent,
		day,
		{ role: "user", content: [{ type: "input_text", text: "unmanaged" }] },
	],
	"the reminder before the result": [day, sent],
	"other developer text": [sent, withText("Continue.")],
	"text before the reminder": [sent, withText(`note\n${dayText}`)],
	"text after the reminder": [sent, withText(`${dayText}\nnote`)],
	"a trailing newline": [sent, withText(`${dayText}\n`)],
	"text inside the reminder": [
		sent,
		withText(dayText.replace("in your reply.", "in your reply. Also note.")),
	],
	"another folder": [sent, reminder("2026-01-02", "/work/other")],
	"a subfolder": [sent, reminder("2026-01-02", `${cwd}/src`)],
	"a home-shortened folder": [sent, reminder("2026-01-02", "~/project")],
	"no folder": [sent, reminder("2026-01-02", "")],
	"February 30": [sent, reminder("2026-02-30")],
	"month 13": [sent, reminder("2026-13-01")],
	"a date in another format": [sent, reminder("2026-1-2")],
	"a type field on the item": [sent, { type: "message", ...day }],
	"an id on the item": [sent, { ...day, id: "msg_1" }],
	"another field on the text part": [
		sent,
		{
			role: "developer",
			content: [{ ...day.content[0], annotations: [] }],
		},
	],
	"a second content part": [
		sent,
		{
			role: "developer",
			content: [...day.content, { type: "input_text", text: "more" }],
		},
	],
	"string content": [sent, { role: "developer", content: dayText }],
	"another part type": [
		sent,
		{ role: "developer", content: [{ type: "text", text: dayText }] },
	],
	"the user role": [sent, { ...day, role: "user" }],
	"the system role": [sent, { ...day, role: "system" }],
};
for (const [name, input] of Object.entries(refused)) {
	test(`exact comparison notices a difference behind a tool result: ${name}`, async () => {
		const { mc } = await started();
		await mc.pass(second);
		mc.send({
			type: "response.create",
			model: model.id,
			instructions: "system",
			stream: true,
			input: structuredClone(input),
			previous_response_id: "resp_1",
		});
		expect(mc.differences).toHaveLength(1);
		expect(mc.differences[0]).toContain(
			"delta differs from the prepared provider input tail",
		);
	});
}

test("without a new prompt the reminder stands behind the last row, never behind a prompt", async () => {
	const done = answer("resp_1", 3);
	for (const [tail, row, accepted] of [
		[
			userMessage("§3§ next prompt", 4),
			{
				role: "user",
				content: [{ type: "input_text", text: "§3§ next prompt" }],
			},
			false,
		],
		[
			{ role: "developer", content: "Continue.", timestamp: 4 },
			withText("Continue."),
			true,
		],
	] as const) {
		const omp = hostSide(newest);
		const mc = guard();
		await mc.pass(first);
		mc.send(omp.request(first, "2026-01-01"));
		mc.respond(done);
		omp.responded(done);
		await mc.pass([...first, done, tail]);
		const frame = omp.request([...first, done, tail], "2026-01-02");
		const behind = [row, day];
		if (accepted) expect(frame.input).toEqual(behind);
		else expect(frame.input).not.toEqual(behind);
		mc.send({ ...frame, input: behind });
		expect(mc.differences).toHaveLength(accepted ? 0 : 1);
		if (!accepted)
			expect(mc.differences[0]).toContain(
				"delta differs from the prepared provider input tail",
			);
		clearPiContextReceipt(session);
	}
});

// When the first request after midnight carries a new prompt, the host makes
// the reminder the first text part of that prompt instead.
const done1 = answer("resp_1", 3);
const done2 = answer("resp_2", 5);
const done3 = answer("resp_3", 7);
const prompt = (text: string, timestamp: number) =>
	userMessage([{ type: "text", text }], timestamp);
const day2 = [...first, done1, prompt("§3§ second prompt", 4)];
const day2Next = [...day2, done2, prompt("§5§ third prompt", 6)];
const day3 = [...day2Next, done3, prompt("§7§ fourth prompt", 8)];
const inputText = (text: string) => ({ type: "input_text", text });
const line = (date: string, folder = cwd) =>
	inputText(reminder(date, folder).content[0]?.text ?? "");
const userRow = (...content: unknown[]) => ({ role: "user", content });

const promptStarted = (host?: Host) => started(host, done1);

for (const host of hosts) {
	test(`Oh My Pi ${host.version}: a prompt past midnight and the requests after it are admitted`, async () => {
		const { mc, step } = await promptStarted(host);
		const midnight = await step(day2, "2026-01-02", { reply: done2 });
		expect(midnight.previous_response_id).toBe("resp_1");
		expect(midnight.input).toEqual([
			userRow(line("2026-01-02"), inputText("§3§ second prompt")),
		]);
		const next = await step(day2Next, "2026-01-02", { reply: done3 });
		expect(next.previous_response_id).toBe("resp_2");
		expect(next.input).toEqual([userRow(inputText("§5§ third prompt"))]);
		const later = await step(day3, "2026-01-03");
		expect(later.previous_response_id).toBe("resp_3");
		expect(later.input).toEqual([
			userRow(line("2026-01-03"), inputText("§7§ fourth prompt")),
		]);
		expect(mc.refusals).toEqual([]);
		expect(mc.stops).toBe(0);
	});

	test(`Oh My Pi ${host.version}: prompts sent beside a tool result past midnight carry one reminder, in the newest`, async () => {
		const { mc, step } = await started(host);
		const queued = [
			...second,
			prompt("§4§ first steer", 5),
			prompt("§5§ second steer", 6),
		];
		const midnight = await step(queued, "2026-01-02");
		expect(midnight.input).toEqual([
			output("call_1", "§3§ file body"),
			userRow(inputText("§4§ first steer")),
			userRow(line("2026-01-02"), inputText("§5§ second steer")),
		]);
		expect(mc.refusals).toEqual([]);
		expect(mc.stops).toBe(0);
	});

	test(`Oh My Pi ${host.version}: a tool result past one midnight and a prompt past the next are admitted`, async () => {
		const { mc, step } = await started(host);
		await step(second, "2026-01-02", { reply: done2 });
		const later = await step([...second, done2, day2Next.at(-1)], "2026-01-03");
		expect(later.previous_response_id).toBe("resp_2");
		expect(later.input).toEqual([
			userRow(line("2026-01-03"), inputText("§5§ third prompt")),
		]);
		expect(mc.refusals).toEqual([]);
		expect(mc.stops).toBe(0);
	});
}

test("a retry and a full resend of a prompt past midnight are admitted, now and in the next step", async () => {
	const { omp, mc, step } = await promptStarted();
	mc.send(await step(day2, "2026-01-02"));
	const full = omp.request(day2, "2026-01-02", true);
	expect(full.previous_response_id).toBeUndefined();
	expect(full.input.at(-1)).toEqual(
		userRow(line("2026-01-02"), inputText("§3§ second prompt")),
	);
	mc.send(full);
	mc.respond(done2);
	omp.responded(done2);
	const resent = await step(day2Next, "2026-01-02", {
		reply: done3,
		reconnect: true,
	});
	expect(resent.previous_response_id).toBeUndefined();
	expect(resent.input.slice(0, full.input.length)).toEqual(full.input);
	const later = await step(day3, "2026-01-03");
	expect(later.previous_response_id).toBe("resp_3");
	expect(mc.refusals).toEqual([]);
	expect(mc.stops).toBe(0);
});

test("a reminder in a prompt is found behind it, never in a developer row", async () => {
	const notice = { role: "developer", content: "Continue.", timestamp: 5 };
	// The host skips the notice and writes into the prompt before it.
	const { mc, step } = await promptStarted();
	const midnight = await step([...day2, notice], "2026-01-02");
	expect(midnight.input).toEqual([
		userRow(line("2026-01-02"), inputText("§3§ second prompt")),
		withText("Continue."),
	]);
	expect(mc.refusals).toEqual([]);
	clearPiContextReceipt(session);
	const refusal = await sendPrompt(
		[...first, done1, notice],
		[
			{
				role: "developer",
				content: [line("2026-01-02"), inputText("Continue.")],
			},
		],
	);
	expect(refusal.differences).toHaveLength(1);
	expect(refusal.differences[0]).toContain(
		"delta differs from the prepared provider input tail",
	);
});

test("the recorded provider history holds the prompt with its reminder", () => {
	const response = piChainResponse(done1);
	const before = piPreparedHistory(first, model);
	if (!response || !before) throw new Error("history was not prepared");
	const row = userRow(line("2026-01-02"), inputText("§3§ second prompt"));
	const expanded = piExpandChainedRequest(
		{ previous_response_id: "resp_1" },
		{ previousResponseId: "resp_1", delta: [row] },
		{ input: ["opening"], prepared: before, ...response },
		piPreparedHistory(day2, model),
		{ current: undefined, resend: false, cwd },
	);
	if ("refusal" in expanded) throw new Error(expanded.refusal);
	expect(expanded.input).toEqual([
		"opening",
		...done1.providerPayload.items,
		row,
	]);
});

test("a prompt and its image past midnight are admitted together", async () => {
	const { mc, step } = await promptStarted();
	const picture = [
		...first,
		done1,
		userMessage(
			[
				{ type: "text", text: "§3§ look" },
				{ type: "image", data: "aW1hZ2U=", mimeType: "image/png" },
			],
			4,
		),
	];
	model.input = ["text", "image"];
	try {
		const midnight = await step(picture, "2026-01-02");
		expect(midnight.input).toEqual([
			userRow(line("2026-01-02"), inputText("§3§ look"), {
				type: "input_image",
				detail: "auto",
				image_url: "data:image/png;base64,aW1hZ2U=",
			}),
		]);
		expect(mc.refusals).toEqual([]);
	} finally {
		model.input = ["text"];
	}
});

/** Prepare `messages`, then send `input` as the continuation of the first response. */
async function sendPrompt(messages: unknown[], input: unknown[]) {
	const { mc } = await promptStarted();
	await mc.pass(messages);
	mc.send({
		type: "response.create",
		model: model.id,
		instructions: "system",
		stream: true,
		input: structuredClone(input),
		previous_response_id: "resp_1",
	});
	return mc;
}

test("a prompt that itself begins with the reminder's text is never shortened", async () => {
	const own = line("2026-01-02");
	const rest = inputText("what does this line mean?");
	const spoken = (...texts: string[]) => [
		...first,
		done1,
		userMessage(
			texts.map((text) => ({ type: "text" as const, text })),
			4,
		),
	];
	const asked = spoken(own.text, rest.text);
	const changed = "delta differs from the prepared provider input tail";
	// As written, and with the host's own reminder in front of it.
	for (const content of [
		[own, rest],
		[own, own, rest],
		[line("2026-01-03"), own, rest],
	]) {
		const mc = await sendPrompt(asked, [userRow(...content)]);
		expect(mc.refusals).toEqual([]);
		clearPiContextReceipt(session);
	}
	// The person's line went missing, was replaced, or came twice.
	for (const content of [
		[rest],
		[line("2026-01-03"), rest],
		[own, own, own, rest],
		[own, inputText("edited")],
	]) {
		const mc = await sendPrompt(asked, [userRow(...content)]);
		expect(mc.differences).toHaveLength(1);
		expect(mc.differences[0]).toContain(changed);
		clearPiContextReceipt(session);
	}
	// A prompt that is nothing but the line.
	const only = await sendPrompt(spoken(own.text), [userRow(own)]);
	expect(only.refusals).toEqual([]);
	clearPiContextReceipt(session);
	const emptied = await sendPrompt(spoken(own.text), [userRow()]);
	expect(emptied.differences[0]).toContain(changed);
});

const asked = inputText("§3§ second prompt");
const today = line("2026-01-02");
const refusedPrompt: Record<string, unknown[]> = {
	"changed text": [userRow(today, inputText("§3§ edited prompt"))],
	"a changed number": [userRow(today, inputText("§4§ second prompt"))],
	"missing text": [userRow(today)],
	"another part behind the text": [userRow(today, asked, inputText("more"))],
	"a part between the reminder and the text": [
		userRow(today, inputText("more"), asked),
	],
	"the reminder behind the text": [userRow(asked, today)],
	"the reminder and the text in one part": [
		userRow(inputText(`${today.text}\n\n${asked.text}`)),
	],
	"the reminder twice": [userRow(today, today, asked)],
	"the reminder in a row of its own": [userRow(today), userRow(asked)],
	"the reminder in the row and as an item behind it": [
		userRow(today, asked),
		day,
	],
	"the reminder in the row and as an item before it": [
		day,
		userRow(today, asked),
	],
	"the reminder only as an item before the row": [day, userRow(asked)],
	"another row behind it": [userRow(today, asked), userRow(asked)],
	"other text in the reminder": [
		userRow(inputText(`${today.text}\nAlso note.`), asked),
	],
	"another folder": [userRow(line("2026-01-02", "/work/other"), asked)],
	"February 30": [userRow(line("2026-02-30"), asked)],
	"another field on the reminder": [
		userRow({ ...today, annotations: [] }, asked),
	],
	"another field on the text": [userRow(today, { ...asked, annotations: [] })],
	"another part type for the reminder": [
		userRow({ ...today, type: "text" }, asked),
	],
	"another field on the row": [{ ...userRow(today, asked), id: "msg_1" }],
	"the developer role": [{ ...userRow(today, asked), role: "developer" }],
};
for (const [name, input] of Object.entries(refusedPrompt)) {
	test(`exact comparison notices a difference with a new prompt: ${name}`, async () => {
		const mc = await sendPrompt(day2, input);
		expect(mc.differences).toHaveLength(1);
		expect(mc.differences[0]).toContain(
			"delta differs from the prepared provider input tail",
		);
	});
}

test("a tool result and a prompt together admit one reminder, in the newest prompt only", async () => {
	const steer = [
		...second,
		prompt("§4§ first steer", 5),
		prompt("§5§ second steer", 6),
	];
	const one = inputText("§4§ first steer");
	const two = inputText("§5§ second steer");
	for (const input of [
		[sent, day, userRow(one), userRow(today, two)],
		[sent, day, userRow(one), userRow(two)],
		[sent, userRow(today, one), userRow(today, two)],
		[sent, userRow(today, one), userRow(two)],
		[sent, userRow(one), userRow(today, two), day],
		[output("call_1", "§3§ edited"), userRow(one), userRow(today, two)],
	]) {
		const { mc } = await started();
		await mc.pass(steer);
		mc.send({
			type: "response.create",
			model: model.id,
			instructions: "system",
			stream: true,
			input: structuredClone(input),
			previous_response_id: "resp_1",
		});
		expect(mc.differences).toHaveLength(1);
		expect(mc.differences[0]).toContain(
			"delta differs from the prepared provider input tail",
		);
		clearPiContextReceipt(session);
	}
});

test("a request that names many dates is searched for a bounded number of them", () => {
	const frame = Array.from({ length: 60 }, (_, day) =>
		reminder(new Date(Date.UTC(2026, 0, day + 1)).toISOString().slice(0, 10)),
	);
	expect(piChainDateReminders(frame, cwd)).toHaveLength(32);
});

test("without a session folder no reminder is expected in a prompt", () => {
	const row = [userRow(today, asked)];
	expect(piChainDateReminders(row, cwd)).toEqual([dayText]);
	for (const folder of [undefined, "", "/elsewhere"])
		expect(piChainDateReminders(row, folder)).not.toContain(dayText);
	// The sent row itself keeps the reminder.
	expect(row).toEqual([userRow(today, asked)]);
});

test("a reminder in a prompt is accepted on Codex and plain Responses, not on Azure", async () => {
	for (const api of [
		"openai-codex-responses",
		"openai-responses",
		"azure-openai-responses",
	]) {
		model.api = api;
		try {
			const reply = answer("resp_1", 3);
			const messages = [...first, reply, day2.at(-1)];
			for (const content of [[asked], [today, asked]]) {
				const { mc } = await started(newest, reply);
				await mc.pass(messages);
				mc.send({
					type: "response.create",
					model: model.id,
					instructions: "system",
					stream: true,
					input: [userRow(...content)],
					previous_response_id: "resp_1",
				});
				if (content.length === 1 || api !== "azure-openai-responses")
					expect(mc.refusals).toEqual([]);
				else
					expect(mc.differences[0]).toContain(
						"delta differs from the prepared provider input tail",
					);
				clearPiContextReceipt(session);
			}
		} finally {
			model.api = "openai-codex-responses";
		}
	}
});
