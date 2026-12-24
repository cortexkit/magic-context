import { afterAll, describe, expect, test } from "bun:test";
import {
	CUSTOM_HOST_APIS,
	type CustomHost,
	type CustomHostModel,
	customHostModel,
	customHosts,
	restoreOmpCustomHostEnvironment,
} from "./__tests__/omp-custom-host";
import { piOmpExcludedCustom } from "./pi-dispatch-agent-history";
import { piEncodeChainTail } from "./pi-dispatch-chain-tail";
import { piOmpSteeringCustom } from "./pi-dispatch-omp-user";
import { piOmpVoiceRows } from "./pi-dispatch-omp-voice";
import {
	type PiPreparedStructure,
	piPreparedStructureMismatch,
	preparePiDispatch,
} from "./pi-dispatch-structure";

// Every kind of custom message, as Oh My Pi 18.18.8, 18.18.9 and 19.8.10
// convert and serialize it, against the plugin's prediction of the same rows.

afterAll(restoreOmpCustomHostEnvironment);

type Message = Record<string, unknown>;
const text = (value: string) => ({ type: "text", text: value });
const png = {
	type: "image",
	mimeType: "image/png",
	data: "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAusB9Wl6n1IAAAAASUVORK5CYII=",
};
const user = (value: string, extra: Message = {}): Message => ({
	role: "user",
	content: [text(value)],
	...extra,
});
const custom = (
	customType: string,
	content: unknown,
	extra: Message = {},
): Message => ({
	role: "custom",
	customType,
	content,
	display: true,
	attribution: "agent",
	...extra,
});
const assistant = (model: CustomHostModel, content: unknown[]): Message => ({
	role: "assistant",
	api: model.api,
	provider: model.provider,
	model: model.id,
	stopReason: content.some((part) => (part as Message).type === "toolCall")
		? "toolUse"
		: "stop",
	usage: {},
	content,
});
const toolTurn = (model: CustomHostModel): Message[] => [
	user("prompt"),
	assistant(model, [
		{ type: "toolCall", id: "call_1", name: "read", arguments: {} },
	]),
	{
		role: "toolResult",
		toolCallId: "call_1",
		toolName: "read",
		content: [text("file body")],
		isError: false,
	},
];
const stamp = (messages: Message[]) =>
	messages.map((message, index) => ({ ...message, timestamp: index + 1 }));
const plan = (messages: Message[], model: CustomHostModel, version?: string) =>
	preparePiDispatch(messages, model as never, true, undefined, version)
		.structure as PiPreparedStructure;
/** Undefined when the plugin expects exactly what `host` sends. */
const difference = async (
	messages: Message[],
	model: CustomHostModel,
	host: CustomHost,
	version = host.version,
) => {
	const expected = plan(messages, model, version);
	if (!expected || expected.structuralSkipReason) return "no plan";
	return piPreparedStructureMismatch(
		await host.send(messages, model),
		expected,
	);
};
const tail = (messages: Message[], model: CustomHostModel, version?: string) =>
	piEncodeChainTail(
		piOmpVoiceRows(messages, version),
		assistant(model, []),
		[],
		model as never,
		version,
	);
const current = customHosts[2];

const conversationDetails = {
	whileBusy: true,
	conversation: [
		{ role: "user", text: "is it done" },
		{ role: "assistant", text: "almost" },
		{ role: "tool", text: "skipped" },
	],
};
const chip = { type: "image", n: 1, ref: 1 };
const kinds: [string, Message?][] = [
	["notice"],
	["irc:incoming"],
	["irc:relay"],
	["collab-prompt"],
	["btw-inject"],
	["skill-prompt"],
	["skill-prompt", { steering: true }],
	["skill-prompt", { args: "ARGS", argsRichText: ["look at ", chip] }],
	["skill-prompt", { steering: true, bodyRichText: ["the body"] }],
	["live-delegation"],
	["live-delegation", conversationDetails],
	["live-ended"],
	["interrupted-thinking"],
	["video-attachment", { index: 1, path: "/clip.mp4" }],
	["rewind-report"],
];
const shapes: Record<string, unknown> = {
	string: "FIXTURE BODY",
	"two texts": [text("FIXTURE"), text("BODY")],
	"text and image": [text("FIXTURE BODY"), png, text("tail")],
	image: [png],
	empty: "",
	blank: " \n",
	unreadable: { not: "content" },
};
function* rows(): Generator<[string, Message]> {
	for (const [customType, details] of kinds)
		for (const attribution of ["agent", "user", undefined])
			for (const [shape, content] of Object.entries(shapes))
				for (const extra of [
					{},
					{ excludeFromContext: true },
					{ role: "hookMessage" },
				] as Message[]) {
					if (Object.keys(extra).length && shape !== "string") continue;
					yield [
						`${customType} ${Object.keys(details ?? {})} ${attribution} ${shape} ${Object.keys(extra)}`,
						custom(customType, content, { attribution, details, ...extra }),
					];
				}
}
/** The host throws when the content of a steering custom message is unreadable. */
const hostThrows = (row: Message, host: CustomHost) =>
	row.content === shapes.unreadable && piOmpSteeringCustom(row, host.version);

for (const host of customHosts)
	describe(`every kind of custom message on Oh My Pi ${host.version}`, () => {
		for (const api of CUSTOM_HOST_APIS.filter(host.supports))
			test(`${api}: a full request is predicted`, async () => {
				const model = customHostModel(api);
				const differences: string[] = [];
				let compared = 0;
				for (const [name, row] of rows()) {
					if (hostThrows(row, host)) continue;
					for (const [place, history] of Object.entries({
						middle: [
							...toolTurn(model),
							row,
							assistant(model, [text("answer")]),
							user("next"),
						],
						start: [row, user("next")],
						end: [...toolTurn(model), row],
					})) {
						compared++;
						const mismatch = await difference(stamp(history), model, host);
						if (mismatch) differences.push(`${name} ${place}: ${mismatch}`);
					}
				}
				expect(differences).toEqual([]);
				expect(compared).toBeGreaterThan(1000);
			}, 60_000);

		for (const api of [
			"openai-codex-responses",
			"openai-responses",
			"azure-openai-responses",
		] as const)
			test(`${api}: a planned tail of a continued request is the host's`, () => {
				const model = customHostModel(api);
				const differences: string[] = [];
				const planned = new Set<string>();
				for (const [name, row] of rows()) {
					if (hostThrows(row, host)) continue;
					const messages = stamp([row, user("next")]);
					const items = tail(messages, model, host.version);
					// No plan means the continuation is stopped, never accepted.
					if (!items) continue;
					planned.add(`${row.customType} ${row.attribution}`);
					const sent = host.items(host.convert(messages, model), model);
					if (!Bun.deepEquals(items, sent, true)) differences.push(name);
				}
				expect(differences).toEqual([]);
				for (const kind of [
					"irc:incoming agent",
					"live-delegation agent",
					"collab-prompt user",
					"skill-prompt user",
					"notice undefined",
					...(host === current ? ["irc:incoming user", "btw-inject user"] : []),
				])
					expect(planned).toContain(kind);
			});
	});

describe("a request /btw passes to the main session (from 19.8.2)", () => {
	const inject = (content: unknown, extra: Message = {}) =>
		custom("btw-inject", content, { attribution: "user", ...extra });
	const NOTICE = "User interjection during work";

	test("is one user row with the interjection notice, images included", async () => {
		const model = customHostModel("openai-codex-responses");
		const messages = stamp([
			...toolTurn(model),
			inject([text("do this"), png]),
		]);
		const body = await current.send(messages, model);
		expect(body.input.at(-1).role).toBe("user");
		expect(JSON.stringify(body.input.at(-1))).toContain(NOTICE);
		for (const version of ["19.8.2", "19.8.10", undefined])
			expect(
				piPreparedStructureMismatch(body, plan(messages, model, version)),
			).toBeUndefined();
		// 19.8.1 splits it like any other custom message.
		expect(
			piPreparedStructureMismatch(body, plan(messages, model, "19.8.1")),
		).toContain("comparison=count");
	});

	test("is sent although it is marked excludeFromContext", async () => {
		for (const api of ["anthropic-messages", "ollama-chat"] as const) {
			const model = customHostModel(api);
			const messages = stamp([
				...toolTurn(model),
				inject("do this", { excludeFromContext: true }),
			]);
			expect(await difference(messages, model, current)).toBeUndefined();
			expect(await difference(messages, model, current, "19.8.1")).toContain(
				"comparison=count",
			);
		}
	});

	test("closes a voice call like a typed prompt", async () => {
		const model = customHostModel("openai-codex-responses");
		const messages = stamp([
			user("prompt"),
			custom("live-delegation", "spoken"),
			assistant(model, [text("answer")]),
			inject("do this"),
		]);
		expect(await difference(messages, model, current)).toBeUndefined();
		expect(await difference(messages, model, current, "19.8.1")).toContain(
			"comparison=count",
		);
	});
});

describe("the voice-request notice (rewritten in 19.7.0)", () => {
	const delegation = (request: string, details?: unknown) =>
		custom("live-delegation", request, { details, timestamp: 2 });
	const hostText = (message: Message) => {
		const [row] = current.convert(
			[message],
			customHostModel("anthropic-messages"),
		) as { content: { text: string }[] }[];
		return row.content[0].text;
	};
	const ours = (message: Message, version?: string) =>
		(piOmpVoiceRows([message], version)[0] as Message).content;

	test("is the host's text for every shape of its details", () => {
		for (const details of [
			undefined,
			null,
			"text",
			{},
			{ whileBusy: true },
			{ whileBusy: 1 },
			{ conversation: "text" },
			{ conversation: [] },
			{ conversation: [{ role: "x", text: "no" }] },
			{ conversation: [null, { role: "user" }, { role: "user", text: "a" }] },
			conversationDetails,
		])
			for (const request of ["spoken", "a  \n\n\nb", "\n \nbody\n", "", " "]) {
				const message = delegation(request, details);
				for (const version of ["19.7.0", "19.8.10", undefined])
					expect(ours(message, version)).toBe(hostText(message));
			}
	});

	test("lays out generated speech as the host's template engine does", () => {
		let state = 0x1181;
		const pick = <T>(values: readonly T[]): T => {
			// Park and Miller's generator: every bit of its state is usable.
			state = (state * 48_271) % 0x7fffffff;
			return values[state % values.length];
		};
		const pieces = [
			"word",
			" ",
			"\n",
			"\n\n",
			"\t",
			"\r\n",
			"</system-notice>",
			"# Title",
			"```",
			"{{request}}",
			"{% if x %}",
			"$&",
			"é",
		];
		const speech = () =>
			Array.from({ length: pick([0, 1, 2, 3, 5]) }, () => pick(pieces)).join(
				"",
			);
		for (let index = 0; index < 2000; index++) {
			const message = delegation(speech(), {
				whileBusy: pick([true, false]),
				conversation: Array.from({ length: pick([0, 1, 2, 4]) }, () => ({
					role: pick(["user", "assistant"]),
					text: speech(),
				})),
			});
			expect(ours(message, "19.8.10")).toBe(hostText(message));
		}
	});

	test("is compared word for word where Anthropic sends it as system", async () => {
		const model = customHostModel("anthropic-messages");
		const messages = stamp([
			...toolTurn(model),
			delegation("spoken", conversationDetails),
		]);
		const body = await current.send(messages, model);
		expect(body.messages.at(-1).role).toBe("system");
		expect(await difference(messages, model, current)).toBeUndefined();
		// The wording of 19.3.0 to 19.6.1 is another text.
		expect(await difference(messages, model, current, "19.6.1")).toContain(
			"comparison=content",
		);
	});
});

describe("a quote of interrupted thinking (left out for Claude from 19.2.0)", () => {
	const quote = custom("interrupted-thinking", "You were saying this", {
		display: false,
	});
	test("has no row for a Claude model and a row for any other", async () => {
		for (const [family, sent] of [
			["anthropic", false],
			["kimi", true],
		] as const) {
			const model = customHostModel("anthropic-messages", {
				...(sent ? { id: "kimi-k3", provider: "moonshot" } : {}),
				identity: { class: family },
			});
			const messages = stamp([
				...toolTurn(model),
				quote,
				assistant(model, [text("answer")]),
				user("next"),
			]);
			const body = await current.send(messages, model);
			expect(JSON.stringify(body).includes("You were saying")).toBe(sent);
			expect(await difference(messages, model, current)).toBeUndefined();
			// 19.1.1 and earlier send it to every model.
			const before = await difference(messages, model, current, "19.1.1");
			if (sent) expect(before).toBeUndefined();
			else expect(before).toBeDefined();
		}
	});

	test("follows the host's rule for every model of its catalogue", async () => {
		const { readerIncludesThinking } = await import(
			Bun.resolveSync("@oh-my-pi/snapcompact", current.agent)
		);
		const catalogue = await import(
			Bun.resolveSync("@oh-my-pi/pi-catalog/models", current.agent)
		);
		let left = 0;
		let kept = 0;
		for (const provider of catalogue.getBundledProviders())
			for (const model of catalogue.getBundledModels(provider)) {
				if (model.api === "kiro-api") continue;
				const reads = readerIncludesThinking(model);
				if (piOmpExcludedCustom(quote, "19.8.10", model) === reads)
					throw new Error(`${provider}/${model.id}: the host says ${reads}`);
				if (reads) kept++;
				else left++;
			}
		expect(left).toBeGreaterThan(50);
		expect(kept).toBeGreaterThan(500);
	});

	test("without a model class, or for Kiro, the row stays expected", () => {
		expect(piOmpExcludedCustom(quote, "19.8.10", { api: "x" })).toBe(false);
		expect(piOmpExcludedCustom(quote, "19.8.10")).toBe(false);
		expect(
			piOmpExcludedCustom(quote, "19.8.10", {
				api: "kiro-api",
				identity: { class: "anthropic" },
			}),
		).toBe(false);
	});
});

describe("a skill prompt the host builds from rich text (from 19.4.2)", () => {
	const skill = (content: string, details: Message) =>
		custom("skill-prompt", content, { attribution: "user", details });
	test("has a row although its content is empty", async () => {
		// A skill whose body holds a secret keeps its text only in the details.
		const row = skill("", { bodyRichText: ["the skill's body"] });
		for (const api of CUSTOM_HOST_APIS.filter(current.supports)) {
			const model = customHostModel(api);
			const messages = stamp([
				...toolTurn(model),
				row,
				assistant(model, [text("answer")]),
				user("next"),
			]);
			expect(await difference(messages, model, current)).toBeUndefined();
		}
		const model = customHostModel("anthropic-messages");
		const messages = stamp([...toolTurn(model), row]);
		expect(await difference(messages, model, current, "19.4.1")).toContain(
			"comparison=count",
		);
	});

	test("on Kiro its arguments are read from the details, and a changed text is refused", async () => {
		const model = customHostModel("kiro-api");
		const send = (args: unknown[]) =>
			stamp([
				...toolTurn(model),
				skill("the skill's body\n", { argsRichText: args }),
				assistant(model, [text("answer")]),
				user("next"),
			]);
		const messages = send(["look at ", chip, " closely"]);
		expect(await difference(messages, model, current)).toBeUndefined();
		expect(
			piPreparedStructureMismatch(
				await current.send(send(["look at ", chip, " again"]), model),
				plan(messages, model, current.version),
			),
		).toContain("comparison=content");
	});
});
