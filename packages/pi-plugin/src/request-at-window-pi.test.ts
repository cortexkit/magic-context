import { afterEach, describe, expect, spyOn, test } from "bun:test";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { appendCompartments } from "@magic-context/core/features/magic-context/compartment-storage";
import {
	getOrCreateSessionMeta,
	updateSessionMeta,
} from "@magic-context/core/features/magic-context/storage-meta";
import { recordOverflowDetected } from "@magic-context/core/features/magic-context/storage-meta-persisted";
import { getTagsBySession } from "@magic-context/core/features/magic-context/storage-tags";
import { createTagger } from "@magic-context/core/features/magic-context/tagger";
import { preloadTokenizer } from "@magic-context/core/hooks/magic-context/read-session-formatting";
import { recordUsageRefusal } from "@magic-context/core/hooks/magic-context/transform-context-state";
import {
	_resetHarnessForTesting,
	setHarness,
} from "@magic-context/core/shared/harness";
import * as logger from "@magic-context/core/shared/logger";
import { closeQuietly } from "@magic-context/core/shared/sqlite-helpers";
import { createTestTempDirFromPath } from "@magic-context/core/shared/test-temp-dir";
import {
	__test,
	clearContextHandlerSession,
	registerPiContextHandler,
} from "./context-handler";
import { lastPiProviderReading } from "./pi-proven-floor";
import {
	assistantMessage,
	createFakePi,
	createTestDb,
	fakeContext,
	type PiMessage,
	toolResultMessage,
	userMessage,
} from "./test-utils.test";

/** Tokens the request may hold; `maxTokens` keeps no more than this for a reply. */
const WINDOW = 60_000;
const USABLE = WINDOW - 1_000;
const model = {
	provider: "anthropic",
	id: "claude-fable-5-2",
	api: "anthropic-messages",
	contextWindow: WINDOW,
	maxTokens: 1_000,
};

let cleanup: (() => void) | undefined;
afterEach(() => cleanup?.());

/**
 * A Pi or Oh My Pi session whose system prompt alone is above the execute
 * threshold, with two old tool outputs of about 7,800 provider tokens each.
 */
async function openSession(
	harness: "pi" | "omp",
	options: {
		reading?: number;
		/** The host's own usage figure, read on every pass. */
		live?: number;
		subagent?: boolean;
		systemWords?: number;
	} = {},
) {
	await preloadTokenizer();
	const dir = createTestTempDirFromPath(join(tmpdir(), "request-at-window-"));
	const db = createTestDb();
	_resetHarnessForTesting();
	setHarness(harness);
	const sessionId = `at-window-${harness}`;
	cleanup = () => {
		cleanup = undefined;
		clearContextHandlerSession(sessionId);
		closeQuietly(db);
		_resetHarnessForTesting();
		setHarness("pi");
	};
	getOrCreateSessionMeta(db, sessionId);
	updateSessionMeta(db, sessionId, {
		piStableIdScheme: 1,
		isSubagent: options.subagent === true,
	});
	const system = " the".repeat(options.systemWords ?? 28_000);
	const { pi, handlers } = createFakePi();
	Object.assign(pi, {
		getAllTools: () => [
			{
				name: "bash",
				description: "bash",
				parameters: { type: "object", properties: {} },
			},
		],
		getActiveTools: () => ["bash"],
		getSystemPrompt: () => system,
	});
	const counts = registerPiContextHandler(pi as never, {
		db,
		tagger: createTagger(),
		heuristics: {},
	});
	const step = (index: number, usage?: number): PiMessage[] => [
		assistantMessage("", index * 10 + 2, {
			provider: model.provider,
			model: model.id,
			api: model.api,
			...(usage === undefined
				? {}
				: { stopReason: "toolUse", usage: { input: usage, output: 1 } }),
			content: [
				{
					type: "toolCall" as const,
					id: `step-${index}`,
					name: "bash",
					arguments: { command: `step-${index}` },
				},
			],
		} as never),
		{
			...toolResultMessage(
				`step-${index}`,
				`${index}${" the".repeat(5_000)}`,
				index * 10 + 3,
			),
			toolName: "bash",
		} as PiMessage,
	];
	const messages: PiMessage[] = [
		userMessage("Investigate the build.", 1),
		...step(0),
		...step(1, options.reading),
	];
	let requestModel = model;
	let compacted = false;
	const pass = async () => {
		const input = structuredClone(messages);
		const ids = input.map((_, i) => `entry-${i}`);
		const ctx = fakeContext(sessionId, dir, ids, input);
		const branch: Array<{ id: string; parentId: string | null }> =
			ctx.sessionManager
				.getBranch()
				.map((entry, i) => ({ ...entry, parentId: i ? ids[i - 1]! : null }));
		if (compacted) {
			// Pi wrote a compaction after the last reply and keeps every message.
			const at = branch.length - 1;
			branch.splice(at, 0, {
				type: "compaction",
				id: "compaction-1",
				parentId: ids[at - 1]!,
				summary: "Earlier work.",
				firstKeptEntryId: ids[0]!,
				tokensBefore: 57_500,
			} as never);
			branch[at + 1]!.parentId = "compaction-1";
		}
		const live = options.live ?? 10_000;
		const lines: string[] = [];
		const spy = spyOn(logger, "sessionLog").mockImplementation(
			(_id, ...rest) => {
				lines.push(rest.map(String).join(" "));
			},
		);
		let refused = false;
		try {
			await handlers.get("context")!(
				{ messages: input } as never,
				{
					...ctx,
					sessionManager: {
						...ctx.sessionManager,
						getBranch: () => branch,
						getEntry: (id: string) => branch.find((entry) => entry.id === id),
						getLeafId: () => branch.at(-1)?.id,
					},
					model: requestModel,
					getSystemPrompt: () => system,
					getContextUsage: () => ({
						tokens: live,
						percent: (live / WINDOW) * 100,
						contextWindow: WINDOW,
					}),
				} as never,
			);
		} catch {
			refused = true;
		} finally {
			spy.mockRestore();
		}
		return {
			refused,
			planner: lines
				.filter((line) => line.startsWith("emergency tiered drop"))
				.join("\n"),
		};
	};
	return {
		db,
		sessionId,
		pass,
		refuse: (tokens: number) =>
			counts.refusal(
				sessionId,
				`${model.provider}/${model.id}`,
				counts.latest(sessionId),
				tokens,
			),
		/** Overflow recovery is armed, as after a refusal whose size is not known. */
		refuseUnmeasured: () =>
			recordOverflowDetected(
				db,
				sessionId,
				undefined,
				`${model.provider}/${model.id}`,
				"provider_overflow",
			),
		/** Pi compacts the session, and the person sends the next message. */
		compact: () => {
			compacted = true;
			messages.push(userMessage("Continue.", 100 + messages.length));
		},
		/** A reply from another model, to a much smaller request. */
		replyFrom: (id: string) =>
			messages.push(
				assistantMessage("Done.", 100 + messages.length, {
					provider: model.provider,
					model: id,
					api: model.api,
					stopReason: "stop",
					usage: { input: 12_000, output: 1 },
				} as never),
			),
		say: (text: string) =>
			messages.push(userMessage(text, 100 + messages.length)),
		switchModel: (id: string) => {
			requestModel = { ...model, id };
		},
		dropped: () =>
			getTagsBySession(db, sessionId).filter(
				(tag) => tag.toolName === "bash" && tag.status === "dropped",
			).length,
	};
}

describe.each([
	"pi",
	"omp",
] as const)("%s: a request at the window whose fixed part is above the ceiling", (harness) => {
	test("drops all old tool output at 95% of the window by the provider's own reading", async () => {
		// Oh My Pi's live figure is that reading plus its own estimate of the
		// newest output, so only the reply itself proves the provider's count.
		for (const live of [57_500, 59_500]) {
			const s = await openSession(harness, { reading: 57_500, live });
			const { planner } = await s.pass();
			expect(planner).toContain("drop at the window: all 2 tags");
			expect(s.dropped()).toBe(2);
			cleanup?.();
		}
	});

	test("drops nothing when only the host's own estimate is at 95%", async () => {
		const s = await openSession(harness, { reading: 50_000, live: 58_500 });
		const { planner } = await s.pass();
		expect(planner).toContain("already exceeds ceiling");
		expect(planner).not.toContain("drop at the window");
		expect(s.dropped()).toBe(0);
	});

	test("drops nothing between 85% and 95%", async () => {
		const s = await openSession(harness, { reading: 55_900, live: 55_900 });
		const { planner } = await s.pass();
		expect(planner).not.toContain("drop at the window");
		expect(s.dropped()).toBe(0);
	});

	test("drops all old tool output right after a size refusal, whatever the reading says", async () => {
		const s = await openSession(harness, { subagent: harness === "omp" });
		await s.pass();
		s.refuse(USABLE + 200);
		s.say("Continue.");
		const { planner } = await s.pass();
		expect(planner).toContain("provider size refusal");
		expect(planner).toContain("drop at the window: all 2 tags");
		expect(s.dropped()).toBe(2);
	});

	test("after a refusal, drops and sends without waiting for a running historian", async () => {
		// With the fixed part above the ceiling and below it.
		for (const systemWords of [28_000, 2_000]) {
			const s = await openSession(harness, { systemWords });
			await s.pass();
			s.refuse(USABLE + 200);
			s.refuseUnmeasured();
			s.say("Continue.");
			let finish!: () => void;
			const restore = __test.setInFlightHistorianForTests(
				s.sessionId,
				new Promise<void>((resolve) => {
					finish = resolve;
				}),
			);
			try {
				// A pass that waited would use up its time budget and be refused.
				const { planner, refused } = await s.pass();
				expect(planner).toContain("provider size refusal");
				expect(s.dropped()).toBe(2);
				expect(refused).toBe(false);
			} finally {
				finish();
				restore();
				cleanup?.();
			}
		}
	});

	test("drops nothing after a refusal when the request would still not fit", async () => {
		for (const [refusedTokens, next] of [
			[USABLE + 20_000, "Continue."],
			// Without the next message the drop would leave 52,000 tokens.
			[USABLE + 3_000, " the".repeat(10_000)],
		] as const) {
			const s = await openSession(harness);
			await s.pass();
			s.refuse(refusedTokens);
			s.say(next);
			const { planner } = await s.pass();
			expect(planner).toContain("dropping all 2 tags would not make it fit");
			expect(s.dropped()).toBe(0);
			cleanup?.();
		}
	});

	test("a long message after a refusal does not hide a fixed part that is too large", async () => {
		// The message is larger than what the fixed part exceeds the ceiling by, so
		// taking it off the refused size, which never held it, would look repairable.
		const s = await openSession(harness, { subagent: true });
		await s.pass();
		s.refuse(USABLE + 200);
		s.say(" the".repeat(13_000));
		const { planner } = await s.pass();
		expect(planner).toContain("dropping all 2 tags would not make it fit");
		expect(s.dropped()).toBe(0);
	});

	test("when no drop can make it fit after a refusal, only a subagent tries one", async () => {
		// In a chat a summary can still make room. After a subagent's pass nothing
		// does, and the refused size is a local count that may be wrong.
		for (const [systemWords, refusedTokens, live, next] of [
			// The fixed part leaves room, but the message fills the window alone.
			[2_000, 35_000, 40_000, 45_000],
			// The fixed part is above the ceiling, but the host's figure holds less of it.
			[28_000, USABLE + 200, 56_000, 13_000],
		] as const)
			for (const subagent of [false, true]) {
				const options = { subagent, systemWords, reading: live, live };
				const s = await openSession(harness, options);
				await s.pass();
				s.refuse(refusedTokens);
				s.refuseUnmeasured();
				s.say(" the".repeat(next));
				// Both hosts add their estimate of the newest messages to the reading.
				options.live = live + next;
				const { planner } = await s.pass();
				expect(s.dropped()).toBe(subagent ? 2 : 0);
				if (!subagent)
					expect(planner).toContain(
						"dropping all 2 tags would not make it fit",
					);
				cleanup?.();
			}
	});

	test("a reading from before another model's reply proves nothing", async () => {
		const s = await openSession(harness, { reading: 57_500, live: 58_500 });
		s.replyFrom("claude-fable-5-3");
		s.say("Continue.");
		// The first pass sees the switch back; the second only sees the replies.
		for (let n = 0; n < 2; n++) {
			const { planner } = await s.pass();
			expect(planner).toContain("already exceeds ceiling");
			expect(planner).not.toContain("drop at the window");
		}
		expect(s.dropped()).toBe(0);
	});

	test("a reading from before a switch to another model and back proves nothing", async () => {
		const s = await openSession(harness, { reading: 57_500, live: 58_500 });
		s.switchModel("claude-fable-5-3");
		await s.pass();
		s.switchModel(model.id);
		const { planner } = await s.pass();
		expect(planner).toContain("already exceeds ceiling");
		expect(planner).not.toContain("drop at the window");
		expect(s.dropped()).toBe(0);
	});

	test("a reading from before a refused turn and a newer summary proves nothing", async () => {
		const s = await openSession(harness, {
			reading: 57_500,
			live: 58_500,
			systemWords: 49_500,
		});
		s.refuseUnmeasured();
		recordUsageRefusal(s.db, s.sessionId, Date.now() - 2_000);
		appendCompartments(s.db, s.sessionId, [
			{
				sequence: 0,
				startMessage: 1,
				endMessage: 1,
				startMessageId: "entry-0",
				endMessageId: "entry-0",
				title: "Start",
				content: "The build is investigated.",
				p1: "The build is investigated.",
				p2: "The build is investigated.",
				p3: "Build investigated.",
				p4: "Build.",
			},
		]);
		const { planner } = await s.pass();
		expect(planner).toContain("already exceeds ceiling");
		expect(planner).not.toContain("drop at the window");
		expect(s.dropped()).toBe(0);
	});

	test("a refusal on one model does not count after a switch to another", async () => {
		const s = await openSession(harness);
		await s.pass();
		s.refuse(USABLE + 200);
		s.switchModel("claude-fable-5-3");
		s.say("Continue.");
		const { planner } = await s.pass();
		expect(planner).not.toContain("drop at the window");
		expect(s.dropped()).toBe(0);
	});
});

test("pi: a reading from before a compaction proves nothing", async () => {
	// Oh My Pi has no count for a pass after a compaction, so its planner does
	// not run there.
	const s = await openSession("pi", {
		reading: 57_500,
		live: 58_500,
		systemWords: 22_000,
	});
	s.refuseUnmeasured();
	s.compact();
	const { planner } = await s.pass();
	expect(planner).toContain("already exceeds ceiling");
	expect(planner).not.toContain("drop at the window");
	expect(s.dropped()).toBe(0);
});

describe("lastPiProviderReading", () => {
	const reply = (input: number, id = model.id, stopReason = "stop") => ({
		type: "message",
		message: assistantMessage("Done.", 1, {
			provider: model.provider,
			model: id,
			stopReason,
			usage: { input, output: 1 },
		} as never),
	});
	const compaction = { type: "compaction", summary: "Earlier work." };
	const read = (...entries: unknown[]) =>
		lastPiProviderReading(entries, `${model.provider}/${model.id}`, USABLE);

	test("is the newest accepted reply's own count", () => {
		expect(read(reply(10_000), reply(20_000))).toBe(20_000);
		expect(read(reply(10_000), reply(0, model.id, "error"))).toBe(10_000);
	});

	test("is unknown once a compaction or another model's reply is newer", () => {
		expect(read(reply(20_000), compaction)).toBeUndefined();
		expect(read(compaction, reply(20_000))).toBe(20_000);
		expect(read(reply(20_000), reply(5_000, "other-model"))).toBeUndefined();
	});
});
