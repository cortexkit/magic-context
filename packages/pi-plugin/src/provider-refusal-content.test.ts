import { expect, jest, spyOn, test } from "bun:test";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { refusalHistoryDigest } from "@magic-context/core/hooks/magic-context/provider-refusal-count";
import { runMigrations } from "../../plugin/src/features/magic-context/migrations";
import { getTagsBySession } from "../../plugin/src/features/magic-context/storage";
import { openDatabase } from "../../plugin/src/features/magic-context/storage-db";
import {
	getOrCreateSessionMeta,
	updateSessionMeta,
} from "../../plugin/src/features/magic-context/storage-meta";
import { createTagger } from "../../plugin/src/features/magic-context/tagger";
import { preloadTokenizer } from "../../plugin/src/hooks/magic-context/read-session-formatting";
import {
	_resetHarnessForTesting,
	setHarness,
} from "../../plugin/src/shared/harness";
import { createTestTempDirFromPath } from "../../plugin/src/shared/test-temp-dir";
import { registerPiContextHandler } from "./context-handler";
import {
	assistantMessage,
	createFakePi,
	fakeContext,
	type PiMessage,
	toolResultMessage,
	userMessage,
} from "./test-utils.test";

type Edit = (messages: PiMessage[]) => PiMessage[];

/**
 * The registered Pi or Oh My Pi context handler over a session whose planner,
 * without a refusal count, drops nothing. One pass is served, its request is refused for its size
 * (when `refuse` is set), and the next pass gets fresh host messages, edited by
 * `edit`. Returns how many `bash` outputs the session has dropped by then.
 */
async function refuseThenServe(
	harness: "pi" | "omp",
	edit: Edit,
	refuse = true,
	between?: (run: {
		end: () => void;
		fail: () => void;
		counts: ReturnType<typeof registerPiContextHandler>;
		sessionId: string;
	}) => void,
): Promise<number> {
	await preloadTokenizer();
	setHarness(harness);
	const dir = createTestTempDirFromPath(join(tmpdir(), "refusal-content-pi-"));
	const db = openDatabase(join(dir, "context.db"))!;
	try {
		runMigrations(db);
		const sessionId = "content-turn";
		const model = {
			provider: "anthropic",
			id: "claude-fable-5-2",
			api: "anthropic-messages",
			contextWindow: 60_000,
		};
		getOrCreateSessionMeta(db, sessionId);
		updateSessionMeta(db, sessionId, { piStableIdScheme: 1 });
		const { pi, handlers } = createFakePi();
		const toolNames = ["bash", "ctx_reduce"];
		Object.assign(pi, {
			getAllTools: () =>
				toolNames.map((name) => ({
					name,
					description: name,
					parameters: { type: "object", properties: {} },
				})),
			getActiveTools: () => toolNames,
			getSystemPrompt: () => "System instructions for Pi.",
		});
		const counts = registerPiContextHandler(pi as never, {
			db,
			tagger: createTagger(),
			heuristics: {},
		});
		const messages = (): PiMessage[] => [
			userMessage("Investigate the build.", 1),
			...Array.from({ length: 5 }, (_, i) => [
				assistantMessage("", i * 10 + 2, {
					provider: model.provider,
					model: model.id,
					api: model.api,
					content: [
						{
							type: "toolCall" as const,
							id: `step-${i}`,
							name: "bash",
							arguments: { command: `step-${i}` },
						},
					],
				}),
				{
					...toolResultMessage(
						`step-${i}`,
						`${i}${" the".repeat(8_500)}`,
						i * 10 + 3,
					),
					toolName: "bash",
				} as PiMessage,
			]).flat(),
			userMessage(" the".repeat(2_000), 90),
		];
		const pass = async (input: PiMessage[]) => {
			const ids = input.map((_, i) => `entry-${i}`);
			const ctx = fakeContext(sessionId, dir, ids, input);
			const branch = ctx.sessionManager
				.getBranch()
				.map((entry, i) => ({ ...entry, parentId: i ? ids[i - 1]! : null }));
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
					model,
					getSystemPrompt: () => "System instructions for Pi.",
					getContextUsage: () => ({
						tokens: 10_000,
						percent: 16.7,
						contextWindow: 60_000,
					}),
				} as never,
			);
		};
		await pass(messages());
		const fail = () =>
			counts.refusal(
				sessionId,
				`${model.provider}/${model.id}`,
				counts.latest(sessionId),
				46_000,
			);
		if (refuse) fail();
		between?.({
			end: () =>
				handlers.get("agent_end")!(
					{ messages: [] } as never,
					fakeContext(sessionId, dir, [], []) as never,
				),
			fail,
			counts,
			sessionId,
		});
		await pass(edit(messages()));
		return getTagsBySession(db, sessionId).filter(
			(tag) => tag.toolName === "bash" && tag.status === "dropped",
		).length;
	} finally {
		db.close();
		_resetHarnessForTesting();
	}
}

/** Rewrite a message's text in place, whether the host gave it as a string or as parts. */
function editText(message: PiMessage, change: (text: string) => string): void {
	const record = message as { content: string | Array<{ text: string }> };
	if (typeof record.content === "string")
		record.content = change(record.content);
	else record.content[0]!.text = change(record.content[0]!.text);
}

// A count measures one request. The next pass may use it only if every message of
// that request opens the host's new input unchanged; content counts, not
// timestamps or lengths. Appending after them is the user sending again.
const CASES: Array<[string, Edit, boolean]> = [
	["unchanged history", (messages) => messages, true],
	[
		"a new prompt appended",
		(messages) => [...messages, userMessage("Continue.", 100)],
		true,
	],
	[
		"the newest prompt replaced in place by text of the same length",
		(messages) => {
			editText(messages.at(-1)!, (text) => "x".repeat(text.length));
			return messages;
		},
		false,
	],
	[
		"an older prompt edited",
		(messages) => {
			editText(messages[0]!, () => "Investigate the tests.");
			return messages;
		},
		false,
	],
	[
		"a tool result edited",
		(messages) => {
			editText(messages[2]!, (text) => `9${text.slice(1)}`);
			return messages;
		},
		false,
	],
];

test.each(
	(["pi", "omp"] as const).flatMap((harness) =>
		CASES.map(
			([name, edit, shouldDrop]) => [harness, name, edit, shouldDrop] as const,
		),
	),
)("%s uses a refused count only for the same request content: %s", async (harness, _, edit, shouldDrop) => {
	expect((await refuseThenServe(harness, edit)) > 0).toBe(shouldDrop);
});

test.each([
	"pi",
	"omp",
] as const)("%s: an ordinary pass never serializes or hashes its history", async (harness) => {
	const serialize = spyOn(refusalHistoryDigest, "serialize");
	const hash = spyOn(refusalHistoryDigest, "hash");
	try {
		expect(await refuseThenServe(harness, (messages) => messages, false)).toBe(
			0,
		);
		expect(serialize).not.toHaveBeenCalled();
		expect(hash).not.toHaveBeenCalled();
		// The same sequence with a refusal digests, so the spies would see it.
		expect(
			await refuseThenServe(harness, (messages) => messages),
		).toBeGreaterThan(0);
		expect(serialize.mock.calls.length).toBeGreaterThan(0);
		expect(hash.mock.calls.length).toBeGreaterThan(0);
	} finally {
		serialize.mockRestore();
		hash.mockRestore();
	}
});

test("Oh My Pi still counts the failed reply when agent_end arrives first", async () => {
	const dropped = await refuseThenServe(
		"omp",
		(messages) => messages,
		false,
		({ end, fail }) => {
			end();
			fail();
		},
	);
	expect(dropped).toBeGreaterThan(0);
});

test.each([
	"pi",
	"omp",
] as const)("%s: the run-end grace period releases the last request and keeps a pending count", async (harness) => {
	// No outcome from the provider: only the end of the run releases the request.
	await refuseThenServe(
		harness,
		(messages) => messages,
		false,
		({ end, counts, sessionId }) => {
			jest.useFakeTimers();
			try {
				end();
				expect(counts.retainsHistorySnapshot(sessionId)).toBe(true);
				expect(counts.retainsFrozenDraft(sessionId)).toBe(true);
				jest.advanceTimersByTime(5_100);
				expect(counts.retainsHistorySnapshot(sessionId)).toBe(false);
				expect(counts.retainsFrozenDraft(sessionId)).toBe(false);
			} finally {
				jest.useRealTimers();
			}
		},
	);
	// A size refusal: the run ends before the user sends again, and the count still recovers.
	const dropped = await refuseThenServe(
		harness,
		(messages) => messages,
		true,
		({ end }) => end(),
	);
	expect(dropped).toBeGreaterThan(0);
});
