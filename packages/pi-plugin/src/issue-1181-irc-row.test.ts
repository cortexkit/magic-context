import { afterAll, describe, expect, test } from "bun:test";
import {
	CUSTOM_HOST_APIS,
	type CustomHost,
	type CustomHostApi,
	type CustomHostModel,
	customHostModel,
	customHosts,
	restoreOmpCustomHostEnvironment,
} from "./__tests__/omp-custom-host";
import {
	piAgentHistory,
	piIsDeveloperHistory,
} from "./pi-dispatch-agent-history";
import { piEncodeChainTail } from "./pi-dispatch-chain-tail";
import {
	type PiPreparedStructure,
	piPreparedStructureMismatch,
	preparePiDispatch,
} from "./pi-dispatch-structure";

// Oh My Pi 18.18.9 changed what it sends for an incoming agent message (a
// custom message with customType "irc:incoming"): a user row instead of a
// developer row. Every expected request here is built by the hosts' own
// conversion and provider serializers.

afterAll(restoreOmpCustomHostEnvironment);

type Message = Record<string, unknown>;
const text = (value: string) => ({ type: "text", text: value });
const png = {
	type: "image",
	mimeType: "image/png",
	data: "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAusB9Wl6n1IAAAAASUVORK5CYII=",
};
const user = (value: string): Message => ({
	role: "user",
	content: [text(value)],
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
const IRC = "<irc>\nIncoming IRC message from agent `peer`:\n\nstatus\n</irc>";
const irc = (content: unknown = IRC, extra: Message = {}) =>
	custom("irc:incoming", content, extra);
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
const stamp = (messages: Message[]) =>
	messages.map((message, index) => ({ ...message, timestamp: index + 1 }));

/** The places the message can have in a history. */
const places: Record<string, (model: CustomHostModel) => Message[]> = {
	"between a tool result and a reply": (model) => [
		...toolTurn(model),
		irc(),
		assistant(model, [text("answer")]),
		user("next"),
	],
	"at the start": (model) => [
		irc(),
		assistant(model, [text("answer")]),
		user("next"),
	],
	"at the end": (model) => [...toolTurn(model), irc()],
	"twice in a row": (model) => [
		...toolTurn(model),
		irc(),
		irc("<irc>second</irc>"),
		assistant(model, [text("answer")]),
		user("next"),
	],
	"with an image": (model) => [
		...toolTurn(model),
		irc([text(IRC), png, text("caption")]),
		assistant(model, [text("answer")]),
		user("next"),
	],
	"with an image and at the end": (model) => [
		...toolTurn(model),
		irc([png, text(IRC)]),
	],
	"directly before a user message": (model) => [
		...toolTurn(model),
		irc(),
		user("next"),
	],
	"attributed to the user": (model) => [
		...toolTurn(model),
		irc(IRC, { attribution: "user" }),
		assistant(model, [text("answer")]),
		user("next"),
	],
};
function toolTurn(model: CustomHostModel): Message[] {
	return [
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
}

const plan = (
	messages: Message[],
	model: CustomHostModel,
	version: string | undefined,
) => {
	const { structure } = preparePiDispatch(
		messages,
		model as never,
		true,
		undefined,
		version,
	);
	expect(structure).toBeDefined();
	// A skipped comparison would accept any request.
	expect(structure?.structuralSkipReason).toBeUndefined();
	return structure as PiPreparedStructure;
};
const conversation = (body: Record<string, any>): Message[] =>
	body.request?.contents ?? body.contents ?? body.input ?? body.messages;
/** The role the request gives the row that holds the message's text. */
const wireRole = (body: Record<string, any>) =>
	conversation(body).find((row) => JSON.stringify(row).includes("agent `peer`"))
		?.role;

/** What 18.18.8 makes of the row where 18.18.9 sends a user row. */
const olderRole: Partial<Record<CustomHostApi, string>> = {
	"anthropic-messages": "system",
	"openai-codex-responses": "developer",
	"ollama-chat": "system",
};

for (const host of customHosts)
	for (const api of CUSTOM_HOST_APIS.filter(host.supports)) {
		const model = customHostModel(api);
		describe(`an incoming agent message on Oh My Pi ${host.version}, ${api}`, () => {
			for (const [place, history] of Object.entries(places))
				test(`is predicted as the host sends it ${place}`, async () => {
					const messages = stamp(history(model));
					const body = await host.send(messages, model);
					const expected = plan(messages, model, host.version);
					expect(piPreparedStructureMismatch(body, expected)).toBeUndefined();
				});

			if (api === "kiro-api") return;
			test("is planned with the role the host's change gave it", async () => {
				const messages = stamp(
					places["between a tool result and a reply"](model),
				);
				const role = wireRole(await host.send(messages, model));
				expect(role).toBe(
					host.version === "18.18.8" ? (olderRole[api] ?? "user") : "user",
				);
				const rows = plan(messages, model, host.version).messages;
				expect(rows.map((row) => row.role)).toEqual([
					"user",
					"assistant",
					"toolResult",
					// The check reads a developer row as a user row.
					role === "system" ? "system" : "user",
					"assistant",
					"user",
				]);
			});

			test("a request without the row, or with another one, is refused", async () => {
				const messages = stamp(
					places["between a tool result and a reply"](model),
				);
				const expected = plan(messages, model, host.version);
				const without = messages.filter((message) => message.role !== "custom");
				expect(
					piPreparedStructureMismatch(
						await host.send(without, model),
						expected,
					),
				).toBeDefined();
				const doubled = stamp(places["twice in a row"](model));
				expect(
					piPreparedStructureMismatch(
						await host.send(doubled, model),
						expected,
					),
				).toBeDefined();
			});
		});
	}

describe("the other side of the version boundary is not accepted", () => {
	const [older, newer] = customHosts;
	for (const api of ["anthropic-messages", "ollama-chat"] as const)
		test(`${api}: a system row where the host sends user, and the reverse`, async () => {
			const model = customHostModel(api);
			const messages = stamp(
				places["between a tool result and a reply"](model),
			);
			for (const [sender, planned] of [
				[older, newer],
				[newer, older],
			] as [CustomHost, CustomHost][])
				expect(
					piPreparedStructureMismatch(
						await sender.send(messages, model),
						plan(messages, model, planned.version),
					),
				).toContain("comparison=role");
		});

	for (const api of CUSTOM_HOST_APIS.filter(
		(api) => api !== "kiro-api" && older.supports(api) && newer.supports(api),
	))
		test(`${api}: one row where the older host sends two, and the reverse`, async () => {
			const model = customHostModel(api);
			const messages = stamp(places["with an image"](model));
			for (const [sender, planned] of [
				[older, newer],
				[newer, older],
			] as [CustomHost, CustomHost][])
				expect(
					piPreparedStructureMismatch(
						await sender.send(messages, model),
						plan(messages, model, planned.version),
					),
				).toBeDefined();
		});

	test("the reported refusal: system planned, user sent", async () => {
		const model = customHostModel("anthropic-messages");
		const messages = stamp(places["between a tool result and a reply"](model));
		expect(
			piPreparedStructureMismatch(
				await newer.send(messages, model),
				plan(messages, model, older.version),
			),
		).toContain("expectedRole=system actualRole=user");
	});
});

describe("the prepared row", () => {
	const content = [text("before"), png, text("after")];
	test("is the host's own row from 18.18.9 and on an unreadable version", () => {
		for (const host of customHosts.slice(1)) {
			const message = irc(content, { timestamp: 4 });
			const [sent] = host.convert([message], customHostModel("ollama-chat"));
			for (const version of [host.version, undefined]) {
				const rows = piAgentHistory([message], "ollama-chat", version);
				expect(rows).toEqual([expect.objectContaining(sent as object)]);
				expect(piIsDeveloperHistory(rows[0] as Message)).toBe(false);
			}
		}
	});

	test("stays a developer row and a caption row up to 18.18.8", () => {
		const rows = piAgentHistory([irc(content)], "ollama-chat", "18.18.8");
		expect(rows).toEqual([
			expect.objectContaining({ role: "developer" }),
			expect.objectContaining({
				role: "user",
				content: [text("Images attached to irc:incoming."), png],
			}),
		]);
		expect(piIsDeveloperHistory(rows[0] as Message)).toBe(true);
	});

	test("only a custom message of this kind has the rule", () => {
		for (const message of [
			{ ...irc(), role: "hookMessage" },
			custom("irc:relay", IRC),
			custom("irc:workpool", IRC),
		])
			expect(
				piIsDeveloperHistory(
					piAgentHistory(
						[message],
						"anthropic-messages",
						"19.8.10",
					)[0] as Message,
				),
			).toBe(true);
	});

	test("an excluded or unreadable one has no row, as on the host", () => {
		const host = customHosts[2];
		for (const message of [
			irc(IRC, { excludeFromContext: true }),
			irc({ not: "content" }),
		]) {
			expect(
				host.convert([message], customHostModel("anthropic-messages")),
			).toEqual([]);
			expect(
				piAgentHistory([message], "anthropic-messages", host.version),
			).toEqual([]);
		}
	});
});

describe("in front of a Codex request", () => {
	const model = customHostModel("openai-codex-responses");
	const skill = (index: number) =>
		custom("skill-prompt", `skill body ${index}`, { display: false });
	for (const host of customHosts)
		test(`${host.version}: the session rows before and after it are counted exactly`, async () => {
			const older = host.version === "18.18.8";
			for (const [history, count] of [
				[[skill(1), skill(2), irc(), user("task")], older ? 3 : 2],
				[[skill(1), irc()], older ? 0 : 1],
				[[irc(), user("task")], older ? 1 : 0],
				[[irc(), skill(1), user("task")], older ? 2 : 0],
			] as [Message[], number][]) {
				const messages = stamp(history);
				const expected = plan(messages, model, host.version);
				expect(expected.leadingSessionRows ?? 0).toBe(count);
				// With developer rows only, the host adds a user row that copies the
				// last one (openai-codex/request-transformer.ts, 18.2.6 :434-487).
				// piLeadingSessionRows does not plan that copy.
				if (older && history.at(-1)?.role === "custom") continue;
				expect(
					piPreparedStructureMismatch(
						await host.send(messages, model),
						expected,
					),
				).toBeUndefined();
			}
		});
});

describe("in the tail of a continued Responses request", () => {
	for (const host of customHosts)
		for (const api of [
			"openai-codex-responses",
			"openai-responses",
			"azure-openai-responses",
		] as const)
			for (const input of [["text", "image"], ["text"]])
				test(`${host.version} ${api} ${input.join("+")}: is encoded as the host encodes it`, () => {
					const model = customHostModel(api, { input });
					const encode = (messages: Message[]) =>
						piEncodeChainTail(
							messages,
							assistant(model, []),
							[],
							model as never,
							host.version,
						);
					for (const messages of [
						[irc()],
						[irc(), irc("second")],
						[irc(IRC, { attribution: "user" }), user("next")],
						[irc([text("one"), text("two")])],
						[irc([text("before"), png, text("after")])],
						[irc([png])],
						[irc(" \n")],
					]) {
						const tail = stamp(messages);
						const planned = encode(tail);
						// An older host splits images into a second row, and wraps
						// nothing for a user-attributed custom row the plugin does not
						// model; both tails stay without a plan.
						if (
							host.version === "18.18.8" &&
							tail.some(
								(message) =>
									message.customType === "irc:incoming" &&
									(message.attribution === "user" ||
										JSON.stringify(message.content).includes('"image"')),
							)
						)
							expect(planned).toBeUndefined();
						else
							expect(planned).toEqual(
								host.items(host.convert(tail, model), model),
							);
					}
				});
});
