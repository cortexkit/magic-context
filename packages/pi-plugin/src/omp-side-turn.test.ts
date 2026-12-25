import { afterEach, describe, expect, setSystemTime, test } from "bun:test";
import { readFileSync } from "node:fs";
import { createRequire } from "node:module";
import { getProtectionWindowForSession } from "@magic-context/core/features/magic-context/protection-window";
import { registerPiGuardedContext } from "./__tests__/dispatch-probe";
import {
	fixture,
	type Message,
	router,
	runCleanups,
} from "./__tests__/kept-call-fixture";
import { __test } from "./context-handler";
import { getPiChannel1Baseline } from "./ctx-reduce-nudge-pi";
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
	});

describe("what a side turn stores", () => {
	const words = (name: string) =>
		Array.from({ length: 900 }, (_, index) => `${name}${index}`).join(" ");
	const MINUTE = 60_000;
	const START = Date.UTC(2026, 0, 5, 9);
	const reply = (at: number, content: Message[]) =>
		({
			...assistantMessage("", START + at * MINUTE, {
				api: router.api,
				provider: router.provider,
				model: router.id,
				stopReason: "toolUse",
			} as never),
			content,
		}) as Message;
	const lookup = (id: string, at: number): Message[] => [
		reply(at, [
			{ type: "toolCall", id, name: "read", arguments: { path: `${id}.ts` } },
		]),
		{
			role: "toolResult",
			toolCallId: id,
			toolName: "read",
			content: block(words(id)),
			isError: false,
			timestamp: START + at * MINUTE + 1,
		},
	];
	const typed = (text: string, at: number) =>
		userMessage(text, START + at * MINUTE) as unknown as Message;
	const asked = (text: string, at: number) =>
		question({ content: block(text), timestamp: START + at * MINUTE });

	const history = [
		typed("build the parser", 1),
		...[1, 2, 3, 4].flatMap((step) => lookup(`main_${step}`, step + 1)),
	];
	// Stored in the session while the main turn runs, so a side turn sends it
	// before any main request does.
	const waiting = typed("and test it", 7);
	const next = [
		...history,
		waiting,
		...lookup("main_5", 60),
		typed("and be quick", 90),
	];
	// The main turn is streaming this answer, so it has not been sent yet.
	const streaming = reply(8, block("the parser now"));
	const first = [asked("what does it read?", 40), ...lookup("side_1", 41)];
	const second = [
		...lookup("side_2", 42),
		...lookup("side_3", 43),
		...lookup("side_4", 44),
		reply(45, block("it reads tokens")),
		asked("which ones?", 50),
	];
	const third = [reply(51, block("all of them")), asked("thanks", 52)];
	// None of these is an entry of the session.
	const sideRows = new Set(
		[streaming, ...first, ...second, ...third].map(
			(message) => message.timestamp,
		),
	);
	const reminded = developer(block(sides["that may read"]), {
		timestamp: START + 39 * MINUTE,
	});

	let runs = 0;
	/** With `usage`, a drop is queued and the context that full, so a rebuild is due. */
	const run = async (
		asides: Message[][],
		temporalAwareness: boolean,
		usage = 0,
	) => {
		setSystemTime(new Date(START + 100 * MINUTE));
		// The numbers served to a session outlive its fixture, so each run is
		// another session.
		const session = `side-turn-store-${++runs}`;
		const f = fixture(
			session,
			history,
			router,
			{ injection: { injectionBudgetTokens: 10_000, temporalAwareness } },
			true,
		);
		const onBranch = (message: Message) =>
			message.role !== "developer" && !sideRows.has(message.timestamp);
		// A time marker's row without a marker only says that the message was seen.
		// The session's next request writes the same row.
		const decided = (table: string) =>
			table === "temporal_decisions" ? "marker IS NOT NULL" : "TRUE";
		// What the session's next request finds: a side turn must not even change
		// what that request would write anew.
		const recorded = () => {
			const tables = (
				f.db
					.prepare(
						// The search index fills in the background and reads the session's own
						// entries, not the request.
						"SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'message_%' AND name NOT LIKE '%_fts%' AND name NOT LIKE 'sqlite_stat%' ORDER BY name",
					)
					.all() as { name: string }[]
			).map(({ name }) => [
				name,
				JSON.stringify(
					f.db.prepare(`SELECT * FROM "${name}" WHERE ${decided(name)}`).all(),
				).replaceAll(session, "session"),
			]);
			return {
				tables: Object.fromEntries(tables),
				reminder: structuredClone(getPiChannel1Baseline(session)),
				known: [...__test.getTaggedStableMessageIdsForTests(session)],
			};
		};
		const send = (messages: Message[], percent = 0) =>
			f.pass(percent, messages, router, undefined, { onBranch });
		await send(history);
		const sent = await send(history);
		if (usage)
			f.db
				.prepare(
					"INSERT INTO pending_ops (session_id, tag_id, operation, queued_at) VALUES (?, ?, 'drop', ?)",
				)
				.run(session, f.tag("main_1").tagNumber, Date.now());
		const requests: Message[][] = [];
		for (const aside of asides) requests.push(await send(aside, usage));
		const between = recorded();
		const request = await send(next, usage);
		const state = {
			request,
			between,
			after: recorded(),
			offered: getPiChannel1Baseline(session)?.oldestReclaimableToolTags,
			protected: [
				...getProtectionWindowForSession(f.db, session).protectedTagNumbers,
			],
			numbers: f.db
				.prepare("SELECT tag_number, message_id FROM tags ORDER BY tag_number")
				.all() as { tag_number: number; message_id: string }[],
		};
		runCleanups();
		return { state, sent, requests };
	};
	afterEach(() => setSystemTime());

	for (const temporalAwareness of [false, true])
		test(`is nothing, ${temporalAwareness ? "with" : "without"} time markers`, async () => {
			const asides = [
				[...history, waiting, streaming, reminded, ...first.slice(0, 1)],
				[...history, waiting, streaming, reminded, ...first, ...second],
				[
					...history,
					waiting,
					streaming,
					reminded,
					...first,
					...second,
					...third,
				],
			];
			const plain = await run([], temporalAwareness);
			const { state, sent, requests } = await run(asides, temporalAwareness);
			expect(state).toEqual(plain.state);
			// The comparison is about something: numbers, a list and a protection.
			expect(state.numbers.map((row) => row.message_id)).toContain("main_5");
			expect(state.protected).toHaveLength(3);
			expect(state.offered?.length).toBeGreaterThan(0);
			expect(state.between.known).toHaveLength(history.length);

			for (const [index, request] of requests.entries()) {
				// The conversation goes out exactly as the main turn sent it, for the
				// provider's cache, and everything behind it without a number.
				expect(request.slice(0, sent.length)).toEqual(sent);
				const behind = request.slice(sent.length);
				expect(behind).toHaveLength(asides[index].length - history.length);
				expect(JSON.stringify(behind)).not.toContain("§");
				expect(JSON.stringify(behind)).toContain("what does it read?");
			}
			expect(JSON.stringify(sent)).toContain("§5§ ");
			// A later question of the same aside repeats the earlier rows.
			expect(requests[2].slice(0, requests[1].length)).toEqual(requests[1]);
		});

	test("is only what the next request would do as well, when a rebuild is due", async () => {
		const aside = [
			...history,
			waiting,
			streaming,
			reminded,
			...first,
			...second,
		];
		const plain = await run([], false, 90);
		const { state, sent, requests } = await run([aside], false, 90);
		const outcome = ({ after, ...rest }: typeof state) => {
			const [meta] = JSON.parse(after.tables.session_meta);
			return {
				request: rest.request,
				numbers: rest.numbers,
				offered: rest.offered,
				protected: rest.protected,
				tags: after.tables.tags,
				// Up to this number, old tool results are due for dropping.
				reclaimedThrough: meta.tool_reclaim_watermark,
			};
		};
		expect(outcome(state)).toEqual(outcome(plain.state));
		// The side turn did the rebuild: main_1 is gone from its request.
		expect(JSON.stringify(sent)).toContain("main_1500");
		expect(JSON.stringify(requests[0])).not.toContain("main_1500");
		expect(state.between.tables.pending_ops).toBe("[]");
	});
});
