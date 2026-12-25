import { afterEach, describe, expect, test } from "bun:test";
import { readFileSync } from "node:fs";
import { createRequire } from "node:module";
import { registerPiGuardedContext } from "./__tests__/dispatch-probe";
import {
	fixture,
	type Message,
	router,
	runCleanups,
} from "./__tests__/kept-call-fixture";
import { isOmpSideContext } from "./omp-request-kind";
import { __setPiHarnessKindForTesting } from "./pi-harness-kind";
import { assistantMessage, fakeContext, userMessage } from "./test-utils.test";

// Oh My Pi runs /btw, and from 19.8.12 what a person types while the agent
// works, as a side turn beside the main one: the conversation, a reminder, and
// the question. From 19.8.2 such a turn may use read-only tools, which its
// reminder names.

afterEach(() => {
	__setPiHarnessKindForTesting(undefined);
	runCleanups();
});

const agent = createRequire(import.meta.url)
	.resolve("omp-coding-agent-1988/package.json")
	.replace(/package\.json$/, "");
const template = readFileSync(
	`${agent}src/prompts/system/side-channel-read-tools.md`,
	"utf8",
);
const { render } = (await import(
	createRequire(`${agent}package.json`).resolve("@oh-my-pi/pi-utils/prompt.js")
)) as { render(source: string, context: Record<string, unknown>): string };
/** The reminder as #runEphemeralTurn of the installed host renders it. */
const reading = (tools: string[], rounds?: number) =>
	render(template, { tools: tools.join(", "), rounds });

const developer = (content: unknown, extra: Message = {}): Message => ({
	role: "developer",
	attribution: "agent",
	content,
	timestamp: 90,
	...extra,
});
const block = (text: string) => [{ type: "text", text }];
const question = (extra: Message = {}): Message => ({
	role: "user",
	attribution: "agent",
	content: block("what does the parser do?"),
	timestamp: 91,
	...extra,
});
const isSide = (...rows: unknown[]) =>
	isOmpSideContext({
		messages: [userMessage("build the parser", 1), ...rows],
	} as never);

describe("the reminder of a side turn that may read", () => {
	const plain = reading(["read", "grep", "glob"]);

	test("is known in every form the host renders", () => {
		for (const text of [
			plain,
			reading(["read"]),
			reading(["web_search", "ast-grep"]),
			reading(["read", "grep", "glob"], 3),
			reading(["read"], 12),
		]) {
			expect(isSide(developer(block(text)), question())).toBe(true);
			expect(isSide(developer(text), question())).toBe(true);
		}
		expect(plain).toContain("read-only: read, grep, glob. Every");
		expect(reading(["read"], 3)).toContain("; at most 3 rounds of calls, then");
	});

	test("stands in front of earlier side messages", () => {
		expect(
			isSide(
				developer(block(plain)),
				question({ timestamp: 80 }),
				assistantMessage("it reads tokens", 81),
				question(),
			),
		).toBe(true);
	});

	test("is nothing else than that text", () => {
		const names = "read, grep, glob";
		for (const text of [
			`Note: ${plain}`,
			`${plain.trim()}\nNow go on.`,
			`${plain.trim()}\n${plain}`,
			plain.replace("Ephemeral", "Another"),
			plain.replace(names, ""),
			plain.replace(names, "read,grep"),
			plain.replace(names, "read, "),
			plain.replace(names, "read. Every tool runs"),
			plain.replace(names, "read\nand all others"),
			plain.replace(", then reply", "; at most  rounds of calls, then reply"),
			plain.replace(
				", then reply",
				"; at most many rounds of calls, then reply",
			),
			plain.replace(", then reply", ", for long, then reply"),
			template,
		])
			expect(isSide(developer(block(text)), question())).toBe(false);
		expect(
			isSide(developer([...block(plain), ...block("and more")]), question()),
		).toBe(false);
	});

	test("counts only from the host, with the host's question at the end", () => {
		const reminder = developer(block(plain));
		expect(isSide(userMessage(plain, 90), question())).toBe(false);
		expect(isSide({ ...reminder, role: "user" }, question())).toBe(false);
		expect(isSide({ ...reminder, role: "custom" }, question())).toBe(false);
		expect(isSide({ ...reminder, attribution: "user" }, question())).toBe(
			false,
		);
		expect(isSide({ ...reminder, attribution: undefined }, question())).toBe(
			false,
		);
		expect(isSide(reminder, question({ attribution: "user" }))).toBe(false);
		expect(isSide(reminder, userMessage("a typed message", 91))).toBe(false);
		expect(isSide(reminder)).toBe(false);
	});
});

const sides = {
	"without tools": readFileSync(
		`${agent}src/prompts/system/side-channel-no-tools.md`,
		"utf8",
	),
	"that may read": reading(["read", "grep", "glob"]),
	"that may read for some rounds": reading(["read"], 3),
};
for (const [name, reminder] of Object.entries(sides))
	describe(`a side turn ${name}, beside a running main turn`, () => {
		const main = [userMessage("build the parser", 1)];
		const side = [...main, developer(block(reminder)), question()];

		/** The guarded context hook with each pass held until it is released. */
		const harness = () => {
			__setPiHarnessKindForTesting("omp");
			const handlers = new Map<
				string,
				(event: unknown, ctx: unknown) => unknown
			>();
			const passes: { sideTurn: boolean; release(): void }[] = [];
			const refusals: string[] = [];
			let aborts = 0;
			const ctx = {
				...fakeContext(`side-turn-${name}`),
				abort: () => aborts++,
			};
			registerPiGuardedContext(
				{
					on: (
						event: string,
						handler: (event: unknown, ctx: unknown) => unknown,
					) => handlers.set(event, handler),
					appendEntry: (_type: string, data: { message: string }) =>
						refusals.push(data.message),
				} as never,
				async (event, _ctx, budget) => {
					const held = Promise.withResolvers<void>();
					passes.push({ sideTurn: budget.sideTurn, release: held.resolve });
					await held.promise;
					return { messages: structuredClone(event.messages) };
				},
			);
			const emit = (event: string, value: unknown = {}) => {
				const handler = handlers.get(event);
				if (!handler) throw new Error(`missing ${event}`);
				return handler(value, ctx);
			};
			emit("agent_start");
			return {
				passes,
				refusals,
				get aborts() {
					return aborts;
				},
				pass: (messages: unknown[]) =>
					Promise.resolve(emit("context", { messages })).then(
						(value) => (value as { messages: unknown[] }).messages,
					),
				send: (messages: unknown[]) =>
					emit("before_provider_request", { payload: { messages } }),
			};
		};

		for (const sideEndsFirst of [true, false])
			test(`leaves the main turn its operation when it ends ${sideEndsFirst ? "first" : "last"}`, async () => {
				const h = harness();
				const mainPass = h.pass(main);
				const sidePass = h.pass(side);
				expect(h.passes.map((pass) => pass.sideTurn)).toEqual([false, true]);
				const order = [h.passes[0], h.passes[1]];
				if (sideEndsFirst) order.reverse();
				order[0].release();
				await (sideEndsFirst ? sidePass : mainPass);
				order[1].release();
				// A pass that lost its operation throws instead.
				expect(await mainPass).toEqual(main);
				expect(await sidePass).toEqual(side);
				expect(h.send(main)).toBeUndefined();
				expect(h.send(side)).toBeUndefined();
				// A later round of the side turn's tool calls has no pass of its own.
				expect(
					h.send([
						...side,
						assistantMessage("", 92),
						userMessage("result", 93),
					]),
				).toBeUndefined();
				expect(h.refusals).toEqual([]);
				expect(h.aborts).toBe(0);
			});

		test("leaves the tags and state of the main turn, and its next request, as they were", async () => {
			const history = [
				userMessage("build the parser", 1),
				{
					...assistantMessage("", 2, {
						api: router.api,
						provider: router.provider,
						model: router.id,
						stopReason: "toolUse",
					} as never),
					content: [
						{
							type: "toolCall",
							id: "call_1",
							name: "read",
							arguments: { path: "a.ts" },
						},
					],
				},
				{
					role: "toolResult",
					toolCallId: "call_1",
					toolName: "read",
					content: block("file body"),
					isError: false,
					timestamp: 3,
				},
			] as Message[];
			const f = fixture(`side-store-${name}`, history, router, {}, true);
			const rows = (table: string) =>
				(f.db.prepare(`SELECT * FROM ${table}`).all() as Message[]).map((row) =>
					JSON.stringify(row),
				);
			const meta = () =>
				Object.fromEntries(
					Object.entries(
						f.db.prepare("SELECT * FROM session_meta").get() as Message,
					).map(([key, value]) => [key, JSON.stringify(value)]),
				);
			const request = await f.pass(0);
			const tags = rows("tags");
			const state = meta();
			const asked = await f.pass(
				0,
				[...history, developer(block(reminder)), question()],
				router,
				undefined,
				// The host keeps the reminder and the question out of the session.
				{ onBranch: (message) => message.attribution !== "agent" },
			);
			expect(JSON.stringify(asked)).toContain("what does the parser do?");
			// The question gets a tag of its own behind those of the session. It
			// moves the counters below; everything else stays.
			expect(rows("tags").slice(0, tags.length)).toEqual(tags);
			expect(rows("tags")).toHaveLength(tags.length + 1);
			const after = meta();
			expect(
				Object.keys(after).filter((key) => after[key] !== state[key]),
			).toEqual(expect.arrayContaining(["conversation_tokens", "counter"]));
			for (const key of [
				"conversation_tokens",
				"counter",
				"tags_version",
				// Written by the fixture in front of every pass.
				"last_response_time",
			]) {
				delete after[key];
				delete state[key];
			}
			expect(after).toEqual(state);
			expect(await f.pass(0)).toEqual(request);
		});
	});
