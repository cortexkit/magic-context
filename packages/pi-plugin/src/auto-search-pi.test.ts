import {
	afterEach,
	beforeEach,
	describe,
	expect,
	it,
	jest,
	spyOn,
} from "bun:test";
import { createHash } from "node:crypto";
import * as embeddingModule from "@magic-context/core/features/magic-context/memory/embedding";
import type { UnifiedSearchResult } from "@magic-context/core/features/magic-context/search";
import {
	appendAutoSearchHintDecision,
	getAutoSearchHintDecisions,
	updateSessionMeta,
} from "@magic-context/core/features/magic-context/storage";
import { AUTO_SEARCH_TIMEOUT_MS } from "@magic-context/core/hooks/magic-context/auto-search-deadline";
import {
	createAutoSearchReplayFixture,
	replayHint,
	replayPrompt,
	replayScenarios,
} from "@magic-context/core/hooks/magic-context/auto-search-replay.fixture";
import { autoSearchTestSnapshot } from "@magic-context/core/hooks/magic-context/auto-search-snapshot.fixture";
import * as searchModule from "@magic-context/core/hooks/magic-context/auto-search-worker-client";
import { getUnpublishedAutoSearchNoHint } from "@magic-context/core/shared/auto-search-lifecycle";
import { closeQuietly } from "@magic-context/core/shared/sqlite-helpers";
import {
	clearSessionMetaFixtureFault,
	rejectSessionMetaCollectionWrites,
} from "../../plugin/src/features/magic-context/__tests__/session-meta-faults";
import {
	clearAutoSearchForPiSession,
	runAutoSearchHintForPi,
} from "./auto-search-pi";
import { injectM0M1Pi, materializeM0Pi } from "./inject-compartments-pi";
import { PiContextBudget, PiContextDeadlineError } from "./pi-context-budget";
import {
	assistantMessage,
	createTestDb,
	textOf,
	userMessage,
} from "./test-utils.test";

const baseOptions = {
	enabled: true,
	scoreThreshold: 0.6,
	minPromptChars: 12,
	projectPath: "git:test",
	memoryEnabled: true,
	embeddingEnabled: false,
	gitCommitsEnabled: false,
};

for (const owner of ["pj-SERVED", null]) {
	it(`automatic recall uses ${owner ?? "history-only scope for an unknown owner"} instead of pending memory`, async () => {
		const db = createTestDb();
		const sessionId = `pi-recall-owner-${owner}`;
		updateSessionMeta(db, sessionId, {
			cachedM0Bytes: Buffer.from("served prefix"),
			cachedM0ProjectIdentity: owner,
		});
		const snapshot = spyOn(
			embeddingModule,
			"getProjectEmbeddingSnapshot",
		).mockReturnValue(autoSearchTestSnapshot(owner ?? "pj-PENDING"));
		const search = spyOn(searchModule, "searchAutoHint").mockResolvedValue([]);
		try {
			await runAutoSearchHintForPi({
				db,
				sessionId,
				messages: [userMessage(replayPrompt, 1)],
				entryIds: ["new-user"],
				options: { ...baseOptions, projectPath: "pj-PENDING" },
			});
			expect(search).toHaveBeenCalledTimes(1);
			const [, , projectPath, , options] = search.mock.calls[0];
			expect(projectPath).toBe(owner ?? "pj-PENDING");
			expect(options.memoryEnabled).toBe(owner !== null);
			expect(options.sources).toEqual(
				owner ? ["memory", "message", "git_commit"] : ["message", "git_commit"],
			);
		} finally {
			clearAutoSearchForPiSession(sessionId);
			search.mockRestore();
			snapshot.mockRestore();
			closeQuietly(db);
		}
	});
}

function memoryResult(
	score = 0.9,
	content = "historian cache wiring details",
): UnifiedSearchResult {
	return {
		source: "memory",
		content,
		score,
		memoryId: 1,
		category: "WORKFLOW_RULES",
		matchType: "fts",
	};
}

it("review exception CAS failure still freezes served omission pi", async () => {
	const fixture = createAutoSearchReplayFixture("pi", "failed-omission-save");
	const { sessionId, projectPath } = fixture;
	const snapshot = spyOn(
		embeddingModule,
		"getProjectEmbeddingSnapshot",
	).mockReturnValue(autoSearchTestSnapshot(projectPath));
	const search = spyOn(searchModule, "searchAutoHint")
		.mockResolvedValue([replayHint])
		.mockImplementationOnce(async () => {
			throw new Error("transient search failure");
		});
	const invoke = async (database = fixture.db, id = "served") => {
		const messages = [userMessage(replayPrompt, 1)];
		await runAutoSearchHintForPi({
			db: database,
			sessionId,
			messages,
			entryIds: [id],
			options: { ...baseOptions, projectPath },
		});
		return JSON.stringify(messages[0]);
	};
	try {
		rejectSessionMetaCollectionWrites(
			fixture.db,
			"auto_search_hint_decisions",
			"review_fail_cas",
			{ ignore: true },
		);
		const first = await invoke();
		expect(first).not.toContain("<ctx-search-hint>");
		expect(getAutoSearchHintDecisions(fixture.db, sessionId)).toEqual([]);
		clearAutoSearchForPiSession(sessionId);
		clearSessionMetaFixtureFault(fixture.db, "review_fail_cas");
		fixture.reopen(true);
		expect(await invoke()).toBe(first);
		expect(search).toHaveBeenCalledTimes(1);
		expect(getAutoSearchHintDecisions(fixture.db, sessionId)).toEqual([
			{ messageId: "served", decision: "no-hint", reason: "error" },
		]);
		expect(getUnpublishedAutoSearchNoHint(sessionId, "served")).toBeUndefined();
		rejectSessionMetaCollectionWrites(
			fixture.db,
			"auto_search_hint_decisions",
			"review_fail_cas",
			{ ignore: true },
		);
		const failedHintSave = await invoke(fixture.db, "hint-save-failed");
		expect(failedHintSave).not.toContain("<ctx-search-hint>");
		expect(await invoke(fixture.db, "hint-save-failed")).toBe(failedHintSave);
		expect(search).toHaveBeenCalledTimes(2);
		expect(getUnpublishedAutoSearchNoHint(sessionId, "hint-save-failed")).toBe(
			"error",
		);
		clearSessionMetaFixtureFault(fixture.db, "review_fail_cas");
		expect(await invoke(fixture.db, "hint-save-failed")).toBe(failedHintSave);
		expect(
			getUnpublishedAutoSearchNoHint(sessionId, "hint-save-failed"),
		).toBeUndefined();
		expect(await invoke(fixture.db, "new-user")).toContain(
			"Independent search-only hint",
		);
		expect(search).toHaveBeenCalledTimes(3);
	} finally {
		search.mockRestore();
		snapshot.mockRestore();
		fixture.close();
	}
});

for (const scenario of replayScenarios) {
	it(`pi search exception preserves served user bytes after ${scenario}`, async () => {
		const fixture = createAutoSearchReplayFixture("pi", scenario);
		const { sessionId, projectPath } = fixture;
		const snapshot = spyOn(
			embeddingModule,
			"getProjectEmbeddingSnapshot",
		).mockReturnValue(autoSearchTestSnapshot(projectPath));
		const search = spyOn(searchModule, "searchAutoHint")
			.mockResolvedValue([replayHint])
			.mockImplementationOnce(async () => {
				throw new Error("transient search failure");
			});
		const state = (modelKey = "anthropic/claude") => ({
			sessionId,
			projectIdentity: projectPath,
			projectDirectory: fixture.directory,
			injectDocs: false,
			injectionBudgetTokens: 8000,
			historyBudgetTokens: 60000,
			hardSignals: fixture.renderOptions(modelKey).hardSignals,
		});
		const pair = () => {
			const messages: Parameters<typeof injectM0M1Pi>[2] = [];
			injectM0M1Pi(state(), fixture.db, messages, undefined, false);
			return messages.map(textOf);
		};
		const invoke = async (id: string, answered = false) => {
			const messages = [userMessage(replayPrompt, 1)];
			if (answered) messages.push(assistantMessage("Answer", 2));
			await runAutoSearchHintForPi({
				db: fixture.db,
				sessionId,
				messages,
				entryIds: answered ? [id, "answer"] : [id],
				options: { ...baseOptions, projectPath },
			});
			return JSON.stringify(messages[0]);
		};
		try {
			materializeM0Pi(state(), fixture.db);
			const baseline = pair();
			expect(baseline[0]).toContain("Pair baseline distinct from hint.");
			const served = await invoke("u1");
			expect(served).not.toContain("<ctx-search-hint>");
			expect(pair()).toEqual(baseline);
			if (scenario === "revert") expect(await invoke("u1", true)).toBe(served);
			if (scenario === "reopen") {
				clearAutoSearchForPiSession(sessionId);
				fixture.reopen();
			}
			if (scenario === "model fold") {
				const fold = materializeM0Pi(state("anthropic/other"), fixture.db);
				expect(fold.snapshotMarkers.modelKey).toBe("anthropic/other");
			}
			expect(await invoke("u1")).toBe(served);
			expect(search).toHaveBeenCalledTimes(1);
			expect(getAutoSearchHintDecisions(fixture.db, sessionId)).toEqual([
				{ messageId: "u1", decision: "no-hint", reason: "error" },
			]);
			expect(await invoke("u2")).toContain("Independent search-only hint");
			expect(search).toHaveBeenCalledTimes(2);
		} finally {
			search.mockRestore();
			snapshot.mockRestore();
			clearAutoSearchForPiSession(sessionId);
			fixture.close();
		}
	});
}

describe("runAutoSearchHintForPi", () => {
	let clock: ReturnType<typeof spyOn<typeof performance, "now">> | undefined;
	function useSearchClock() {
		jest.useFakeTimers({ doNotFake: ["setImmediate", "performance"] });
		const started = Date.now();
		clock = spyOn(performance, "now").mockImplementation(
			() => Date.now() - started,
		);
	}

	const flushSearch = () =>
		new Promise<void>((resolve) => setImmediate(resolve));

	let snapshotSpy: ReturnType<
		typeof spyOn<typeof embeddingModule, "getProjectEmbeddingSnapshot">
	>;
	beforeEach(() => {
		snapshotSpy = spyOn(
			embeddingModule,
			"getProjectEmbeddingSnapshot",
		).mockReturnValue(autoSearchTestSnapshot(baseOptions.projectPath));
	});
	afterEach(() => {
		clock?.mockRestore();
		clock = undefined;
		jest.useRealTimers();
		snapshotSpy.mockRestore();
		clearAutoSearchForPiSession("ses-auto");
		clearAutoSearchForPiSession("ses-auto-2");
	});

	it("coalesces concurrent Pi passes and replays into each caller's own array", async () => {
		const db = createTestDb();
		const spy = spyOn(searchModule, "searchAutoHint").mockResolvedValue([
			memoryResult(),
		]);
		try {
			const first = [userMessage("explain the historian cache wiring", 1)];
			const second = [userMessage("explain the historian cache wiring", 1)];
			const results = await Promise.all([
				runAutoSearchHintForPi({
					db,
					sessionId: "ses-auto",
					messages: first,
					entryIds: ["same-user"],
					decisions: [],
					options: baseOptions,
				}),
				runAutoSearchHintForPi({
					db,
					sessionId: "ses-auto",
					messages: second,
					entryIds: ["same-user"],
					decisions: [],
					options: baseOptions,
				}),
			]);
			expect(results[0]).toBe(first);
			expect(results[1]).toBe(second);
			expect(textOf(first[0])).toContain("<ctx-search-hint>");
			expect(textOf(second[0])).toBe(textOf(first[0]));
			expect(spy).toHaveBeenCalledTimes(1);
		} finally {
			spy.mockRestore();
			closeQuietly(db);
		}
	});

	it("does not publish a worker hint beyond the pass optional cutoff", async () => {
		const db = createTestDb();
		let now = 0;
		const budget = new PiContextBudget(0, () => now);
		const spy = spyOn(searchModule, "searchAutoHint").mockImplementation(
			async () => {
				now = 21_001;
				return [memoryResult()];
			},
		);
		const messages = [userMessage("explain the historian cache wiring", 1)];
		try {
			await expect(
				runAutoSearchHintForPi({
					db,
					sessionId: "ses-auto",
					messages,
					entryIds: ["cutoff-user"],
					options: baseOptions,
					passGuard: { assert: budget.assert, wait: budget.wait },
				}),
			).rejects.toBeInstanceOf(PiContextDeadlineError);
			expect(spy).toHaveBeenCalledTimes(1);
			expect(textOf(messages[0])).not.toContain("<ctx-search-hint>");
			expect(getAutoSearchHintDecisions(db, "ses-auto")).toEqual([]);
		} finally {
			spy.mockRestore();
			closeQuietly(db);
		}
	});

	it("does not replay a coalesced hint into an expired joining pass", async () => {
		const db = createTestDb();
		let now = 0;
		const budget = new PiContextBudget(0, () => now);
		const spy = spyOn(searchModule, "searchAutoHint").mockImplementation(
			async () => {
				now = 21_001;
				return [memoryResult()];
			},
		);
		const owner = [userMessage("explain the historian cache wiring", 1)];
		const joined = [userMessage("explain the historian cache wiring", 1)];
		try {
			const first = runAutoSearchHintForPi({
				db,
				sessionId: "ses-auto",
				messages: owner,
				entryIds: ["joined-user"],
				options: baseOptions,
			});
			const second = runAutoSearchHintForPi({
				db,
				sessionId: "ses-auto",
				messages: joined,
				entryIds: ["joined-user"],
				options: baseOptions,
				passGuard: { assert: budget.assert, wait: budget.wait },
			});
			await first;
			await expect(second).rejects.toBeInstanceOf(PiContextDeadlineError);
			expect(spy).toHaveBeenCalledTimes(1);
			expect(textOf(owner[0])).toContain("<ctx-search-hint>");
			expect(textOf(joined[0])).not.toContain("<ctx-search-hint>");
		} finally {
			spy.mockRestore();
			closeQuietly(db);
		}
	});

	it("reuses the per-turn cached hint for the same user message id", async () => {
		const db = createTestDb();
		const spy = spyOn(searchModule, "searchAutoHint").mockImplementation(
			async () => [memoryResult()],
		);
		try {
			const firstMessages = [
				userMessage("explain the historian cache wiring", 1),
			];
			await runAutoSearchHintForPi({
				sessionId: "ses-auto",
				db,
				messages: firstMessages,
				options: baseOptions,
			});

			const replayMessages = [
				userMessage("explain the historian cache wiring", 1),
			];
			await runAutoSearchHintForPi({
				sessionId: "ses-auto",
				db,
				messages: replayMessages,
				options: baseOptions,
			});

			expect(spy).toHaveBeenCalledTimes(1);
			expect(textOf(replayMessages[0])).toContain("<ctx-search-hint>");
		} finally {
			spy.mockRestore();
			closeQuietly(db);
		}
	});

	it("excludes Primers from transform-time auto-search hints", async () => {
		const db = createTestDb();
		const spy = spyOn(searchModule, "searchAutoHint").mockImplementation(
			async () => [],
		);
		try {
			await runAutoSearchHintForPi({
				sessionId: "ses-auto",
				db,
				messages: [
					userMessage("explain how durable primer questions are maintained", 1),
				],
				options: baseOptions,
			});

			const options = spy.mock.calls[0]?.[4];
			expect(options?.sources).toEqual(["memory", "message", "git_commit"]);
		} finally {
			spy.mockRestore();
			closeQuietly(db);
		}
	});

	it("replays persisted hints but skips fresh decisions when strict entry ids fail", async () => {
		const db = createTestDb();
		const spy = spyOn(searchModule, "searchAutoHint").mockImplementation(
			async () => [memoryResult()],
		);
		try {
			appendAutoSearchHintDecision(db, "ses-auto", {
				messageId: "entry-replay",
				decision: "hint",
				text: "\n\n<ctx-search-hint>stored hint</ctx-search-hint>",
			});
			const replay = [
				{ ...userMessage("explain cached hint", 1), id: "entry-replay" },
			];
			await runAutoSearchHintForPi({
				sessionId: "ses-auto",
				db,
				messages: replay as never,
				entryIds: null,
				options: baseOptions,
			});
			expect(textOf(replay[0] as never)).toContain("stored hint");

			const fresh = [
				{ ...userMessage("explain new hint", 2), id: "entry-fresh" },
			];
			await runAutoSearchHintForPi({
				sessionId: "ses-auto",
				db,
				messages: fresh as never,
				entryIds: null,
				options: baseOptions,
			});

			expect(spy).not.toHaveBeenCalled();
			expect(textOf(fresh[0] as never)).not.toContain("<ctx-search-hint>");
		} finally {
			spy.mockRestore();
			closeQuietly(db);
		}
	});

	it("resolves the anchor by reference when the positional entryIds is stale (post-splice)", async () => {
		// Simulates the runPipeline splice: `entryIds` was resolved against a
		// PRE-splice array where the latest user message sat at a higher index.
		// After the splice, the latest user message is at index 0 of the current
		// array, but the stale positional entryIds[0] points at a DIFFERENT,
		// now-removed message's id ("entry-OLD-WRONG"). The reference-keyed map
		// must win and anchor the hint to the real id ("entry-REAL").
		const db = createTestDb();
		const spy = spyOn(searchModule, "searchAutoHint").mockImplementation(
			async () => [memoryResult()],
		);
		try {
			const latest = userMessage("explain the historian cache wiring", 1);
			const currentMessages = [latest];
			// Stale positional array (wrong id at index 0).
			const stalePositionalEntryIds = ["entry-OLD-WRONG"];
			// Splice-safe reference map: the actual current message -> real id.
			const entryIdByRef = new Map<object, string>([
				[latest as object, "entry-REAL"],
			]);

			await runAutoSearchHintForPi({
				sessionId: "ses-auto",
				db,
				messages: currentMessages,
				entryIds: stalePositionalEntryIds,
				entryIdByRef,
				options: baseOptions,
			});

			// The hint was injected onto the latest message...
			expect(textOf(currentMessages[0])).toContain("<ctx-search-hint>");
			// ...and the persisted decision is keyed to the REAL id, not the stale
			// positional one — proving reference resolution took precedence.
			const decisions = getAutoSearchHintDecisions(db, "ses-auto");
			expect(decisions.some((d) => d.messageId === "entry-REAL")).toBe(true);
			expect(decisions.some((d) => d.messageId === "entry-OLD-WRONG")).toBe(
				false,
			);
		} finally {
			spy.mockRestore();
			closeQuietly(db);
		}
	});

	it("does NOT fall back to stale positional entryIds when the ref-map MISSES", async () => {
		// When a ref-map is supplied but the current latest user message is NOT in
		// it (e.g. an injection-cloned object, or a synthetic prepend), the resolver
		// must treat it as unresolved — NOT silently use the stale positional
		// entryIds[i], which after a splice points at a different message. A wrong
		// anchor would persist a decision against the wrong turn and replay the hint
		// onto the wrong message on later passes.
		const db = createTestDb();
		const spy = spyOn(searchModule, "searchAutoHint").mockImplementation(
			async () => [memoryResult()],
		);
		try {
			const latest = userMessage("explain the historian cache wiring", 1);
			const currentMessages = [latest];
			const stalePositionalEntryIds = ["entry-STALE-WRONG"];
			// Ref-map present but does NOT contain `latest` (simulates a clone/
			// synthetic the map was not built for).
			const entryIdByRef = new Map<object, string>([
				[{} as object, "entry-SOMETHING-ELSE"],
			]);

			await runAutoSearchHintForPi({
				sessionId: "ses-auto",
				db,
				messages: currentMessages,
				entryIds: stalePositionalEntryIds,
				entryIdByRef,
				options: baseOptions,
			});

			// No hint injected (unresolved → degraded, no fresh anchor)...
			expect(textOf(currentMessages[0])).not.toContain("<ctx-search-hint>");
			// ...and crucially NO decision was persisted to the stale positional id.
			const decisions = getAutoSearchHintDecisions(db, "ses-auto");
			expect(decisions.some((d) => d.messageId === "entry-STALE-WRONG")).toBe(
				false,
			);
		} finally {
			spy.mockRestore();
			closeQuietly(db);
		}
	});

	it("runs a fresh search for a new user message id", async () => {
		const db = createTestDb();
		const spy = spyOn(searchModule, "searchAutoHint").mockImplementation(
			async () => [memoryResult()],
		);
		try {
			await runAutoSearchHintForPi({
				sessionId: "ses-auto",
				db,
				messages: [userMessage("first long prompt", 1)],
				options: baseOptions,
			});
			await runAutoSearchHintForPi({
				sessionId: "ses-auto",
				db,
				messages: [userMessage("second long prompt", 2)],
				options: baseOptions,
			});

			expect(spy).toHaveBeenCalledTimes(2);
		} finally {
			spy.mockRestore();
			closeQuietly(db);
		}
	});

	it("skips a steer-only user message after the latest real prompt", async () => {
		const db = createTestDb();
		const spy = spyOn(searchModule, "searchAutoHint").mockResolvedValue([
			memoryResult(),
		]);
		try {
			const messages = [
				userMessage("explain the historian cache wiring", 1),
				userMessage(
					[
						"<system-reminder>",
						"[BACKGROUND BASH COMPLETED]",
						"</system-reminder>",
						"<!-- OMO_INTERNAL_INITIATOR -->",
						"<ctx-search-hint>injected hint</ctx-search-hint>",
						"<instruction>injected instruction</instruction>",
					].join("\n"),
					2,
				),
			];
			const before = JSON.stringify(messages);

			await runAutoSearchHintForPi({
				sessionId: "ses-auto",
				db,
				messages,
				entryIds: ["entry-real-prompt", "entry-steer"],
				decisions: [],
				options: baseOptions,
			});

			expect(spy).not.toHaveBeenCalled();
			expect(getAutoSearchHintDecisions(db, "ses-auto")).toEqual([]);
			expect(JSON.stringify(messages)).toBe(before);
		} finally {
			spy.mockRestore();
			closeQuietly(db);
		}
	});

	it("replays a persisted hint unchanged when a steer message follows it", async () => {
		const db = createTestDb();
		const spy = spyOn(searchModule, "searchAutoHint").mockResolvedValue([
			memoryResult(),
		]);
		try {
			const originalMessage = userMessage(
				"explain the historian cache wiring",
				1,
			);
			const original = [originalMessage];
			await runAutoSearchHintForPi({
				sessionId: "ses-auto",
				db,
				messages: original,
				entryIds: ["entry-real-prompt"],
				options: baseOptions,
			});
			const replay = [
				originalMessage,
				userMessage(
					"<system-reminder><channel-notice>continue</channel-notice></system-reminder>",
					2,
				),
			];
			const before = JSON.stringify(replay);

			await runAutoSearchHintForPi({
				sessionId: "ses-auto",
				db,
				messages: replay,
				entryIds: ["entry-real-prompt", "entry-steer"],
				decisions: getAutoSearchHintDecisions(db, "ses-auto"),
				options: baseOptions,
			});

			expect(spy).toHaveBeenCalledTimes(1);
			expect(JSON.stringify(replay)).toBe(before);
		} finally {
			spy.mockRestore();
			closeQuietly(db);
		}
	});

	it("does not append a hint when top score is below threshold", async () => {
		const db = createTestDb();
		const spy = spyOn(searchModule, "searchAutoHint").mockImplementation(
			async () => [memoryResult(0.2)],
		);
		try {
			const messages = [userMessage("long prompt with weak matches", 1)];

			await runAutoSearchHintForPi({
				sessionId: "ses-auto",
				db,
				messages,
				options: baseOptions,
			});

			expect(spy).toHaveBeenCalledTimes(1);
			expect(textOf(messages[0])).not.toContain("<ctx-search-hint>");
		} finally {
			spy.mockRestore();
			closeQuietly(db);
		}
	});

	it("skips empty user messages", async () => {
		const db = createTestDb();
		const spy = spyOn(searchModule, "searchAutoHint").mockImplementation(
			async () => [memoryResult()],
		);
		try {
			await runAutoSearchHintForPi({
				sessionId: "ses-auto",
				db,
				messages: [userMessage("   ", 1)],
				options: baseOptions,
			});

			expect(spy).toHaveBeenCalledTimes(0);
		} finally {
			spy.mockRestore();
			closeQuietly(db);
		}
	});

	it("skips stacked search augmentation without searching", async () => {
		const db = createTestDb();
		const spy = spyOn(searchModule, "searchAutoHint").mockImplementation(
			async () => [memoryResult()],
		);
		try {
			const messages = [
				userMessage(
					"Implement this\n\n<ctx-search-hint>context</ctx-search-hint>",
					1,
				),
			];

			await runAutoSearchHintForPi({
				sessionId: "ses-auto",
				db,
				messages,
				options: baseOptions,
			});

			expect(spy).toHaveBeenCalledTimes(0);
			expect(textOf(messages[0])).toBe(
				"Implement this\n\n<ctx-search-hint>context</ctx-search-hint>",
			);
		} finally {
			spy.mockRestore();
			closeQuietly(db);
		}
	});

	it("strips plugin markers from the prompt before searching", async () => {
		const db = createTestDb();
		let capturedPrompt = "";
		const spy = spyOn(searchModule, "searchAutoHint").mockImplementation(
			async (_db, _session, _project, prompt) => {
				capturedPrompt = prompt;
				return [];
			},
		);
		try {
			const messages = [
				userMessage(
					[
						"§42§ <!-- +5m -->",
						"<system-reminder>outer <system-reminder>inner</system-reminder> tail</system-reminder>",
						"</system-reminder>",
						'<instruction name="ctx_reduce_turn_cleanup">drop</instruction>',
						"<custom-tag>actual project prompt survives</custom-tag>",
						"<!-- arbitrary <tag> commented noise -->",
						"<!-- OMO_INTERNAL_INITIATOR -->",
						"<!-- ALFONSO_INTERNAL_INITIATOR -->",
					].join("\n"),
					1,
				),
			];

			await runAutoSearchHintForPi({
				sessionId: "ses-auto",
				db,
				messages,
				options: baseOptions,
			});

			expect(capturedPrompt).toBe("actual project prompt survives");
		} finally {
			spy.mockRestore();
			closeQuietly(db);
		}
	});

	it("does not append a recovered hint to a buried user message", async () => {
		const db = createTestDb();
		const spy = spyOn(searchModule, "searchAutoHint")
			.mockImplementationOnce(async () => {
				throw new Error("temporary search failure");
			})
			.mockImplementationOnce(async () => [memoryResult()]);
		try {
			const firstPass = [userMessage("explain the historian cache wiring", 1)];
			await runAutoSearchHintForPi({
				sessionId: "ses-auto",
				db,
				messages: firstPass,
				entryIds: ["entry-user"],
				options: baseOptions,
			});

			const secondPass = [
				userMessage("explain the historian cache wiring", 1),
				assistantMessage("already served answer", 2),
			];
			const beforeHash = createHash("sha256")
				.update(JSON.stringify(secondPass))
				.digest("hex");
			await runAutoSearchHintForPi({
				sessionId: "ses-auto",
				db,
				messages: secondPass,
				entryIds: ["entry-user", "entry-assistant"],
				options: baseOptions,
			});

			expect(spy).toHaveBeenCalledTimes(1);
			expect(
				createHash("sha256").update(JSON.stringify(secondPass)).digest("hex"),
			).toBe(beforeHash);
			expect(getAutoSearchHintDecisions(db, "ses-auto")).toEqual([
				{ messageId: "entry-user", decision: "no-hint", reason: "error" },
			]);
		} finally {
			spy.mockRestore();
			closeQuietly(db);
		}
	});

	it("freezes a no-hint decision when a search error serves the user message", async () => {
		const db = createTestDb();
		const spy = spyOn(searchModule, "searchAutoHint").mockImplementation(
			async () => {
				throw new Error("temporary search failure");
			},
		);
		try {
			const messages = [userMessage("explain the historian cache wiring", 1)];

			await runAutoSearchHintForPi({
				sessionId: "ses-auto",
				db,
				messages,
				options: baseOptions,
			});
			await runAutoSearchHintForPi({
				sessionId: "ses-auto",
				db,
				messages,
				options: baseOptions,
			});

			expect(spy).toHaveBeenCalledTimes(1);
			expect(getAutoSearchHintDecisions(db, "ses-auto")).toEqual([
				{
					messageId: "test-entry-0:1",
					decision: "no-hint",
					reason: "error",
				},
			]);
			expect(textOf(messages[0])).not.toContain("<ctx-search-hint>");
		} finally {
			spy.mockRestore();
			closeQuietly(db);
		}
	});

	it("persists a sticky no-hint decision after serving a deadline skip", async () => {
		const db = createTestDb();
		useSearchClock();
		const entered = Promise.withResolvers<void>();
		const spy = spyOn(searchModule, "searchAutoHint").mockImplementation(() => {
			entered.resolve();
			return new Promise<UnifiedSearchResult[]>(() => undefined);
		});
		try {
			const messages = [userMessage("explain the historian cache wiring", 1)];
			let done = false;
			const pending = runAutoSearchHintForPi({
				sessionId: "ses-auto",
				db,
				messages,
				options: baseOptions,
			}).then(() => {
				done = true;
			});
			await Promise.race([entered.promise, pending]);
			expect(spy).toHaveBeenCalledTimes(1);
			jest.advanceTimersByTime(999);
			await flushSearch();
			expect(done).toBe(false);
			jest.advanceTimersByTime(1);
			await flushSearch();
			expect(done).toBe(true);
			await pending;
			expect(getAutoSearchHintDecisions(db, "ses-auto")[0]?.reason).toBe(
				"timeout",
			);
			expect(textOf(messages[0])).not.toContain("<ctx-search-hint>");

			await runAutoSearchHintForPi({
				sessionId: "ses-auto",
				db,
				messages,
				options: baseOptions,
			});
			expect(spy).toHaveBeenCalledTimes(1);
		} finally {
			spy.mockRestore();
			closeQuietly(db);
		}
	}, 10_000);

	it("does not serve a synchronous search result after the whole-operation deadline", async () => {
		const db = createTestDb();
		useSearchClock();
		let searchSignal: AbortSignal | undefined;
		const spy = spyOn(searchModule, "searchAutoHint").mockImplementation(
			async (_db, _session, _project, _prompt, options) => {
				searchSignal = options?.signal;
				expect(searchSignal?.aborted).toBe(false);
				// A synchronous search can overrun without letting the timer callback run.
				jest.setSystemTime(Date.now() + 1_000);
				expect(searchSignal?.aborted).toBe(false);
				return [memoryResult()];
			},
		);
		try {
			const messages = [userMessage("What's the current status ?", 1)];
			const before = JSON.stringify(messages);
			await runAutoSearchHintForPi({
				sessionId: "ses-auto",
				db,
				messages,
				entryIds: ["user"],
				options: baseOptions,
			});
			expect(searchSignal?.aborted).toBe(true);
			expect(JSON.stringify(messages)).toBe(before);
			expect(getAutoSearchHintDecisions(db, "ses-auto")[0]?.reason).toBe(
				"timeout",
			);
			expect(spy).toHaveBeenCalledTimes(1);
		} finally {
			spy.mockRestore();
			closeQuietly(db);
		}
	}, 6000);

	it("aborts at the embedding checkpoint before an overdue search can scan vectors", async () => {
		const db = createTestDb();
		useSearchClock();
		let observedAborted = false;
		const embed = spyOn(
			embeddingModule,
			"embedTextForProject",
		).mockImplementation(async (_project, _text, signal) => {
			expect(signal?.aborted).toBe(false);
			// Simulate synchronous embedding reaching the original deadline without
			// running its timer; the checkpoint must abort before search resumes.
			jest.setSystemTime(Date.now() + 1);
			expect(signal?.aborted).toBe(false);
			return null;
		});
		const search = spyOn(searchModule, "searchAutoHint").mockImplementation(
			async (_db, _session, _project, prompt, options) => {
				jest.setSystemTime(Date.now() + AUTO_SEARCH_TIMEOUT_MS - 1);
				expect(options?.signal?.aborted).toBe(false);
				await options?.embedQuery?.(prompt, options.signal);
				observedAborted = options?.signal?.aborted ?? false;
				return [memoryResult()];
			},
		);
		try {
			const messages = [userMessage("What's the current status ?", 1)];
			const before = JSON.stringify(messages);
			await runAutoSearchHintForPi({
				sessionId: "ses-auto",
				db,
				messages,
				entryIds: ["user"],
				options: baseOptions,
			});
			expect(embed).toHaveBeenCalledTimes(1);
			expect(observedAborted).toBe(true);
			expect(JSON.stringify(messages)).toBe(before);
			expect(getAutoSearchHintDecisions(db, "ses-auto")[0]?.reason).toBe(
				"timeout",
			);
		} finally {
			embed.mockRestore();
			search.mockRestore();
			closeQuietly(db);
		}
	});

	it("cold preparation is deferred and a later registered turn can hint", async () => {
		snapshotSpy.mockReturnValue(null);
		const db = createTestDb();
		useSearchClock();
		const spy = spyOn(searchModule, "searchAutoHint").mockImplementation(
			async () => [memoryResult()],
		);
		const preparation = Promise.withResolvers<void>();
		const entered = Promise.withResolvers<void>();
		try {
			const messages = [userMessage("What's the current status ?", 1)];
			const before = JSON.stringify(messages);
			const pass = runAutoSearchHintForPi({
				sessionId: "ses-auto",
				db,
				messages,
				entryIds: ["user"],
				options: baseOptions,
				ensureProjectRegistered: () => {
					entered.resolve();
					return preparation.promise;
				},
			});
			const result = await Promise.race([
				pass.then(() => "served"),
				flushSearch().then(() => "still waiting for registration"),
			]);
			expect(result).toBe("served");
			expect(JSON.stringify(messages)).toBe(before);
			expect(getAutoSearchHintDecisions(db, "ses-auto")[0]?.reason).toBe(
				"empty",
			);
			jest.runOnlyPendingTimers();
			await entered.promise;
			preparation.resolve();
			await flushSearch();
			expect(spy).toHaveBeenCalledTimes(0);
			snapshotSpy.mockReturnValue(
				autoSearchTestSnapshot(baseOptions.projectPath),
			);
			const next = [
				...messages,
				assistantMessage("already served", 2),
				userMessage("Let's go with the implementation.", 3),
			];
			await runAutoSearchHintForPi({
				sessionId: "ses-auto",
				db,
				messages: next,
				entryIds: ["user", "assistant", "next-user"],
				options: baseOptions,
			});
			expect(JSON.stringify(next.slice(0, 1))).toBe(before);
			expect(textOf(next[2])).toContain("<ctx-search-hint>");
			expect(spy).toHaveBeenCalledTimes(1);
		} finally {
			preparation.resolve();
			spy.mockRestore();
			closeQuietly(db);
		}
	}, 6000);

	it("does not double-append an already present cached hint", async () => {
		const db = createTestDb();
		const spy = spyOn(searchModule, "searchAutoHint").mockImplementation(
			async () => [memoryResult()],
		);
		try {
			const messages = [userMessage("explain the historian cache wiring", 1)];

			await runAutoSearchHintForPi({
				sessionId: "ses-auto",
				db,
				messages,
				options: baseOptions,
			});
			await runAutoSearchHintForPi({
				sessionId: "ses-auto",
				db,
				messages,
				options: baseOptions,
			});

			expect(spy).toHaveBeenCalledTimes(1);
			expect(textOf(messages[0]).match(/<ctx-search-hint>/g)).toHaveLength(1);
		} finally {
			spy.mockRestore();
			closeQuietly(db);
		}
	});
});
